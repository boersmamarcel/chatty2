use anyhow::{Context, Result};
use rmcp::service::ServiceExt;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{debug, error, info, warn};

use crate::services::mcp_token_store::FileCredentialStore;
use crate::settings::models::mcp_store::McpServerConfig;

/// Largest OAuth metadata document chatty reads, as rmcp's own OAuth
/// client caps its responses (AGE-1101).
const MAX_OAUTH_METADATA_BYTES: usize = 1024 * 1024;

/// A JSON body of at most [`MAX_OAUTH_METADATA_BYTES`]; `None` when it is
/// larger, cannot be read, or does not parse.
/// The error of a connect that needed an OAuth sign-in and was not allowed to
/// open a browser. Contains "Auth required", which the app reads as
/// [`McpAuthStatus::NeedsAuth`](crate::settings::models::mcp_store::McpAuthStatus::NeedsAuth).
pub const SIGN_IN_NEEDED: &str = "Auth required: sign in from Settings → Extensions";

/// How long a connect (the MCP handshake after the transport is up) may take.
/// A server that accepts the connection and never answers used to hold the
/// connect for ever (AGE-3467).
const MCP_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// How long reading one server's whole tool list (all pages) may take.
const MCP_LIST_TOOLS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Most pages of a tool list that are read from one server.
const MAX_TOOL_PAGES: usize = 100;

/// Why `().serve(transport)` gave no connection.
#[derive(Debug)]
enum ServeError {
    /// The server did not answer within the limit.
    TimedOut(std::time::Duration),
    Failed(Box<rmcp::service::ClientInitializeError>),
}

impl std::fmt::Display for ServeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TimedOut(limit) => {
                write!(
                    f,
                    "MCP server did not answer in time ({}s)",
                    limit.as_secs_f32()
                )
            }
            Self::Failed(e) => std::fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for ServeError {}

/// `().serve(transport)` with a limit. The derived `Debug` of [`ServeError`]
/// keeps the inner error's text, which `connect_with` reads; a timeout matches
/// none of its retry or OAuth patterns, so it is never retried.
async fn serve_within<T, E, A>(
    transport: T,
    limit: std::time::Duration,
) -> Result<rmcp::service::RunningService<rmcp::RoleClient, ()>, ServeError>
where
    T: rmcp::transport::IntoTransport<rmcp::RoleClient, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    match tokio::time::timeout(limit, ().serve(transport)).await {
        Ok(Ok(service)) => Ok(service),
        Ok(Err(e)) => Err(ServeError::Failed(Box::new(e))),
        Err(_) => Err(ServeError::TimedOut(limit)),
    }
}

/// Every tool of one server: follows `next_cursor` page after page, in the
/// order the server gives them. Fails on a cursor it has used already, or
/// when `max_pages` pages did not reach the end, so a faulty server cannot
/// keep it busy (rmcp's `list_all_tools` has neither guard).
async fn list_all_tool_pages(
    sink: &rmcp::service::ServerSink,
    max_pages: usize,
) -> Result<Vec<rmcp::model::Tool>> {
    let mut tools = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut cursor: Option<String> = None;
    for _ in 0..max_pages {
        let params = cursor
            .take()
            .map(|c| rmcp::model::PaginatedRequestParams::default().with_cursor(Some(c)));
        let page = sink.list_tools(params).await?;
        tools.extend(page.tools);
        match page.next_cursor {
            None => return Ok(tools),
            Some(next) => {
                if !seen.insert(next.clone()) {
                    anyhow::bail!("MCP server repeated a page cursor ({next:?})");
                }
                cursor = Some(next);
            }
        }
    }
    anyhow::bail!("MCP server tool list is longer than {max_pages} pages")
}

async fn read_json_capped<T: serde::de::DeserializeOwned>(
    mut resp: reqwest::Response,
) -> Option<T> {
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.ok()? {
        if body.len() + chunk.len() > MAX_OAUTH_METADATA_BYTES {
            warn!(url = %resp.url(), "OAuth metadata exceeds {MAX_OAUTH_METADATA_BYTES} bytes, refusing it");
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).ok()
}

/// OAuth metadata the server publishes, as rmcp 2's `discover_metadata`
/// found it: rmcp 3's `resolve_metadata` instead synthesizes default
/// endpoints when nothing is published, which is still "no OAuth" here.
async fn discover_metadata(
    auth_manager: &rmcp::transport::auth::AuthorizationManager,
) -> Result<rmcp::transport::auth::AuthorizationMetadata, rmcp::transport::auth::AuthError> {
    use rmcp::transport::auth::{AuthError, AuthorizationMetadataSource};
    let resolution = auth_manager.resolve_metadata().await?;
    if resolution.source == AuthorizationMetadataSource::LegacyEndpointFallback {
        return Err(AuthError::NoAuthorizationSupport);
    }
    Ok(resolution.metadata)
}

/// Whether the configured server is on the LAN, by IP literal or by what
/// its name resolves to; see [`super::ssrf_guard::mcp_server_on_lan`].
async fn server_on_lan(url: &str) -> bool {
    super::ssrf_guard::mcp_server_on_lan(url, &super::ssrf_guard::SystemLookup).await
}

/// rmcp's OAuth manager for the server at `url`. A server on the LAN may
/// name OAuth endpoints on the LAN (`new_allowing_private_addresses`);
/// loopback still needs a loopback server URL and link-local stays refused
/// either way (AGE-1101).
async fn oauth_manager(
    url: &str,
    server_on_lan: bool,
) -> Result<rmcp::transport::auth::AuthorizationManager, rmcp::transport::auth::AuthError> {
    use rmcp::transport::auth::AuthorizationManager;
    if server_on_lan {
        AuthorizationManager::new_allowing_private_addresses(url).await
    } else {
        AuthorizationManager::new(url).await
    }
}

/// Run `check` on `error` and on everything under it, including the errors
/// rmcp keeps in a field that is not its `source()`.
fn any_cause(
    error: &(dyn std::error::Error + 'static),
    check: &dyn Fn(&(dyn std::error::Error + 'static)) -> bool,
) -> bool {
    use rmcp::service::ClientInitializeError;
    if check(error) {
        return true;
    }
    if let Some(ServeError::Failed(inner)) = error.downcast_ref::<ServeError>()
        && any_cause(inner.as_ref(), check)
    {
        return true;
    }
    if let Some(ClientInitializeError::TransportError { error: inner, .. }) =
        error.downcast_ref::<ClientInitializeError>()
        && any_cause(inner, check)
    {
        return true;
    }
    error
        .source()
        .is_some_and(|source| any_cause(source, check))
}

/// Whether the error of a connect with saved tokens means the server refused
/// this sign-in: it asks to sign in again, rejected the refresh token, or the
/// token has expired and there is no way to refresh it (rmcp reports that as
/// `AuthorizationRequired`). `TokenRefreshFailed` is not one of them: it is a
/// temporary failure.
fn sign_in_refused(error: &anyhow::Error) -> bool {
    use rmcp::transport::auth::AuthError;
    any_cause(error.as_ref(), &|e| {
        matches!(
            e.downcast_ref::<AuthError>(),
            Some(AuthError::AuthorizationRequired | AuthError::TokenRefreshRejected(_))
        ) || e
            .downcast_ref::<rmcp::transport::streamable_http_client::HttpStatusError>()
            .is_some_and(|s| s.status == 401 || s.status == 403)
            || {
                let text = e.to_string();
                text.contains("Auth required")
                    || text.contains("HTTP 401")
                    || text.contains("HTTP 403")
            }
    })
}

/// Whether the error of a connect with saved tokens says the server could not
/// be reached or answered badly for now: no connection, a timeout, a 5xx (or
/// 429) answer, or a refresh that failed without a refusal.
fn is_temporary_failure(error: &anyhow::Error) -> bool {
    use rmcp::service::ClientInitializeError;
    use rmcp::transport::auth::AuthError;
    use rmcp::transport::streamable_http_client::HttpStatusError;
    any_cause(error.as_ref(), &|e| {
        matches!(
            e.downcast_ref::<ServeError>(),
            Some(ServeError::TimedOut(_))
        ) || matches!(
            e.downcast_ref::<AuthError>(),
            Some(AuthError::TokenRefreshFailed(_) | AuthError::DiscoveryRequestFailed { .. })
        ) || matches!(
            e.downcast_ref::<ClientInitializeError>(),
            Some(ClientInitializeError::ConnectionClosed(_))
        ) || e
            .downcast_ref::<HttpStatusError>()
            .is_some_and(|s| s.status == 429 || (500..600).contains(&s.status))
            || e.downcast_ref::<std::io::Error>().is_some()
            || e.downcast_ref::<reqwest::Error>()
                .is_some_and(|r| r.is_connect() || r.is_timeout() || r.is_request())
    })
}

/// Represents an active MCP server connection
pub struct McpConnection {
    /// Server name
    pub name: String,

    /// The rmcp service for communicating with the server
    pub service: rmcp::service::RunningService<rmcp::RoleClient, ()>,

    /// Cached tool list, populated on first fetch and invalidated on reconnect
    cached_tools: Option<Vec<rmcp::model::Tool>>,
}

impl McpConnection {
    /// Connect to an already-running MCP server via its HTTP endpoint.
    ///
    /// If the server requires OAuth authentication, an interactive browser-based
    /// flow is initiated automatically.
    pub async fn connect(config: McpServerConfig) -> Result<Self> {
        Self::connect_with(config, true).await
    }

    /// [`connect`](Self::connect), but with `browser` false a server that needs
    /// an OAuth sign-in this device has no tokens for fails with
    /// [`SIGN_IN_NEEDED`] instead of opening a browser tab. The app's start
    /// connects this way: a sign-in nobody finished opened a tab on every
    /// start (AGE-2129).
    pub async fn connect_with(config: McpServerConfig, browser: bool) -> Result<Self> {
        Self::connect_within(config, browser, MCP_CONNECT_TIMEOUT).await
    }

    /// [`connect_with`](Self::connect_with) with the limit of each handshake
    /// given, so a test can use a short one.
    async fn connect_within(
        config: McpServerConfig,
        browser: bool,
        limit: std::time::Duration,
    ) -> Result<Self> {
        hive_client::ensure_secure_url(&config.url).map_err(anyhow::Error::msg)?;

        let name = config.name.clone();
        let url = config.url.clone();

        info!(
            server = %name,
            url = %url,
            has_api_key = config.has_api_key(),
            "Connecting to MCP server"
        );

        // Probe: check if the server advertises OAuth via the MCP resource metadata
        // endpoint. This catches servers that return 401 without WWW-Authenticate
        // headers (e.g. Homey), which rmcp can't auto-detect as AuthRequired.
        // Also catches servers where GET returns 200 HTML (e.g. HuggingFace),
        // which causes rmcp's discover_metadata() to fail on JSON parsing.
        if config.api_key.as_ref().is_none_or(|k| k.is_empty())
            && let Some(auth_servers) = Self::probe_oauth_metadata(&url).await
        {
            info!(
                server = %name,
                "Server advertises OAuth via resource metadata, using OAuth flow"
            );
            return Self::connect_with_oauth(&name, &url, Some(auth_servers), browser).await;
        }

        // Try connecting with retries for transient transport errors (e.g.
        // local gateway not yet listening at startup).
        const MAX_RETRIES: u32 = 3;
        const RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(2);

        let mut transport_config = StreamableHttpClientTransportConfig::with_uri(url.as_str());
        if let Some(key) = config.api_key.filter(|k| !k.is_empty()) {
            transport_config = transport_config.auth_header(key);
        }

        let mut last_err: Option<anyhow::Error> = None;
        for attempt in 0..=MAX_RETRIES {
            if attempt > 0 {
                info!(
                    server = %name,
                    attempt,
                    "Retrying MCP connection after transport error"
                );
                tokio::time::sleep(RETRY_DELAY).await;
            }

            let transport = StreamableHttpClientTransport::from_config(transport_config.clone());

            match serve_within(transport, limit).await {
                Ok(service) => {
                    let server_info = service.peer_info();
                    info!(
                        server = %name,
                        info = ?server_info,
                        "MCP server connected"
                    );
                    return Ok(Self {
                        name,
                        service,
                        cached_tools: None,
                    });
                }
                Err(e) => {
                    let err_str = format!("{e:?}");
                    if err_str.contains("Auth required")
                        || err_str.contains("AuthRequired")
                        || err_str.contains("error decoding response body")
                    {
                        info!(
                            server = %name,
                            "Server requires OAuth, starting browser authorization flow"
                        );
                        last_err = None;
                        break;
                    }

                    // Retry on transport/connection errors
                    let is_transport_error = err_str.contains("error sending request")
                        || err_str.contains("connection refused")
                        || err_str.contains("Connection refused")
                        || err_str.contains("Client error");

                    if is_transport_error && attempt < MAX_RETRIES {
                        warn!(
                            server = %name,
                            attempt,
                            "Transport error, will retry: {e}"
                        );
                        last_err = Some(e.into());
                        continue;
                    }

                    return Err(e)
                        .with_context(|| format!("Failed to connect to MCP server: {}", name));
                }
            }
        }

        if let Some(e) = last_err {
            return Err(e).with_context(|| format!("Failed to connect to MCP server: {}", name));
        }

        // Second attempt: OAuth 2.0 browser-based authorization
        Self::connect_with_oauth(&name, &url, None, browser).await
    }

    /// Probe whether the MCP server advertises OAuth-protected resource metadata.
    ///
    /// Returns `Some(authorization_servers)` if the server has a
    /// `.well-known/oauth-protected-resource` endpoint, `None` otherwise.
    ///
    /// The probe goes through the same guarded client as OAuth discovery
    /// (AGE-1101): no redirects, and the address it connects to must pass
    /// [`mcp_oauth_endpoint`](super::ssrf_guard::mcp_oauth_endpoint), so a
    /// public server cannot redirect it into the LAN or to loopback.
    async fn probe_oauth_metadata(url: &str) -> Option<Vec<String>> {
        let server_on_lan = server_on_lan(url).await;
        let client = super::http_client::mcp_oauth_client(5, url, server_on_lan);
        Self::probe_oauth_metadata_with(&client, url, server_on_lan).await
    }

    async fn probe_oauth_metadata_with(
        client: &reqwest::Client,
        url: &str,
        server_on_lan: bool,
    ) -> Option<Vec<String>> {
        let base = url.trim_end_matches('/');
        let origin = if let Ok(parsed) = reqwest::Url::parse(base) {
            format!("{}://{}", parsed.scheme(), parsed.authority())
        } else {
            return None;
        };

        let metadata_url = format!("{origin}/.well-known/oauth-protected-resource");
        super::ssrf_guard::check_mcp_oauth_url_without_lookup(url, server_on_lan, &metadata_url)
            .ok()?;

        let resp = client.get(&metadata_url).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }

        #[derive(serde::Deserialize)]
        struct ResourceMetadata {
            authorization_servers: Option<Vec<String>>,
        }

        let meta: ResourceMetadata = read_json_capped(resp).await?;
        let servers = meta.authorization_servers.filter(|s| !s.is_empty());
        if servers.is_some() {
            debug!(url = %metadata_url, "Found OAuth resource metadata");
        }
        servers
    }

    /// Manually discover OAuth authorization server metadata by fetching the
    /// `.well-known/oauth-authorization-server` endpoint from each candidate.
    ///
    /// This bypasses rmcp's `discover_metadata()` which fails when the MCP
    /// endpoint returns 200 HTML for GET requests (e.g. HuggingFace serves an
    /// HTML page at `/mcp`), causing rmcp to treat it as resource metadata
    /// and fail on JSON parsing.
    ///
    /// The server names those hosts, so they are fetched through
    /// [`mcp_oauth_client`](super::http_client::mcp_oauth_client): no
    /// loopback, private or link-local address unless `server_url` itself is
    /// local (or, for private-LAN addresses, on the LAN), no redirects, and a
    /// capped body (AGE-1101).
    async fn discover_auth_metadata_manually(
        server_url: &str,
        server_on_lan: bool,
        auth_servers: &[String],
    ) -> Option<rmcp::transport::auth::AuthorizationMetadata> {
        let client = super::http_client::mcp_oauth_client(10, server_url, server_on_lan);
        Self::discover_auth_metadata_with(&client, server_url, server_on_lan, auth_servers).await
    }

    async fn discover_auth_metadata_with(
        client: &reqwest::Client,
        server_url: &str,
        server_on_lan: bool,
        auth_servers: &[String],
    ) -> Option<rmcp::transport::auth::AuthorizationMetadata> {
        let get = |url: String| async move {
            if let Err(e) = super::ssrf_guard::check_mcp_oauth_url_without_lookup(
                server_url,
                server_on_lan,
                &url,
            ) {
                warn!(url = %url, error = %e, "Refusing OAuth metadata URL");
                return None;
            }
            match client.get(&url).send().await {
                Ok(r) if r.status().is_success() => Some(r),
                Ok(_) => None,
                Err(e) => {
                    debug!(url = %url, error = %e, "OAuth metadata request failed");
                    None
                }
            }
        };

        for server in auth_servers {
            let server = server.trim_end_matches('/');
            let metadata_url = format!("{server}/.well-known/oauth-authorization-server");

            debug!(url = %metadata_url, "Trying manual auth metadata discovery");

            let resp = match get(metadata_url).await {
                Some(r) => r,
                // Also try openid-configuration as fallback
                None => match get(format!("{server}/.well-known/openid-configuration")).await {
                    Some(r) => r,
                    None => continue,
                },
            };

            match read_json_capped::<rmcp::transport::auth::AuthorizationMetadata>(resp).await {
                Some(metadata) => {
                    debug!(server = %server, "Found authorization metadata");
                    return Some(metadata);
                }
                None => {
                    warn!(server = %server, "Failed to read authorization metadata");
                }
            }
        }

        None
    }

    /// Perform the full OAuth 2.0 authorization code flow with PKCE:
    /// 1. Discover OAuth metadata from the server
    /// 2. Dynamically register the client
    /// 3. Start a local HTTP callback server
    /// 4. Open the user's browser for authorization
    /// 5. Exchange the authorization code for an access token
    /// 6. Connect using the authorized client
    ///
    /// Tokens are persisted via `FileCredentialStore` so subsequent connections
    /// can skip the browser flow.
    ///
    /// `probed_auth_servers`: if our probe already found the authorization servers
    /// via `.well-known/oauth-protected-resource`, pass them here to bypass
    /// rmcp's `discover_metadata()` which fails on some servers (e.g. HuggingFace
    /// returns 200 HTML for GET to the MCP endpoint, confusing rmcp's discovery).
    async fn connect_with_oauth(
        name: &str,
        url: &str,
        probed_auth_servers: Option<Vec<String>>,
        browser: bool,
    ) -> Result<Self> {
        use rmcp::transport::auth::{AuthClient, CredentialStore};

        let credential_store = FileCredentialStore::for_server(name);

        // Fast path: try connecting with cached tokens first
        if let Some(creds) = credential_store.load().await.unwrap_or(None)
            && creds.token_response.is_some()
        {
            info!(server = %name, "Found cached OAuth tokens, attempting reconnection");
            match Self::connect_with_cached_oauth(
                name,
                url,
                credential_store.clone(),
                probed_auth_servers.clone(),
            )
            .await
            {
                Ok(conn) => return Ok(conn),
                Err(e) if sign_in_refused(&e) => {
                    warn!(
                        server = %name,
                        error = ?e,
                        "The server refused the saved sign-in, clearing the tokens"
                    );
                    credential_store.clear().await.ok();
                }
                Err(e) if is_temporary_failure(&e) => {
                    // The tokens may well be fine: keep them, open no browser.
                    warn!(
                        server = %name,
                        error = ?e,
                        "Server unavailable with saved sign-in, keeping the tokens"
                    );
                    return Err(e.context(format!(
                        "MCP server {name} is unavailable; its saved sign-in is kept"
                    )));
                }
                Err(e) if !browser => {
                    warn!(server = %name, error = ?e, "Saved sign-in failed, keeping the tokens");
                    return Err(e);
                }
                Err(e) => {
                    // New tokens from the browser sign-in replace the old ones.
                    warn!(
                        server = %name,
                        error = ?e,
                        "Saved sign-in failed, falling back to browser flow"
                    );
                }
            }
        }

        if !browser {
            info!(server = %name, "OAuth sign-in needed; not opening a browser without a request");
            anyhow::bail!("{SIGN_IN_NEEDED}");
        }

        // Full browser-based OAuth flow
        let server_on_lan = server_on_lan(url).await;
        let mut auth_manager = oauth_manager(url, server_on_lan)
            .await
            .with_context(|| format!("Failed to create OAuth manager for {name}"))?;

        // rmcp's own OAuth client: discovery does not follow redirects (some
        // servers, e.g. Homey, redirect their root URL to a marketing page), it
        // refuses loopback, private and link-local addresses unless the server
        // URL is itself local, and it caps response bodies. `with_client` would
        // drop the address check (RUSTSEC-2026-0457, AGE-1101).

        // Set file-backed credential store so tokens are auto-persisted
        auth_manager.set_credential_store(credential_store);

        // Discover authorization server metadata.
        // When our probe already identified the auth servers, do manual discovery
        // to bypass rmcp's discover_metadata() which fails when the MCP endpoint
        // returns 200 HTML for GET requests (e.g. HuggingFace).
        let metadata = if let Some(ref servers) = probed_auth_servers {
            if let Some(meta) =
                Self::discover_auth_metadata_manually(url, server_on_lan, servers).await
            {
                meta
            } else {
                // Manual discovery failed; fall back to rmcp's built-in discovery
                warn!(server = %name, "Manual metadata discovery failed, trying rmcp discovery");
                discover_metadata(&auth_manager)
                    .await
                    .with_context(|| format!("Failed to discover OAuth metadata for {name}"))?
            }
        } else {
            discover_metadata(&auth_manager)
                .await
                .with_context(|| format!("Failed to discover OAuth metadata for {name}"))?
        };

        // Check if the server requires form_post response mode (e.g. Homey)
        let needs_form_post = metadata
            .additional_fields
            .get("response_modes_supported")
            .and_then(|v| v.as_array())
            .map(|modes| {
                modes.iter().any(|m| m.as_str() == Some("form_post"))
                    && !modes.iter().any(|m| m.as_str() == Some("query"))
            })
            .unwrap_or(false);

        auth_manager.set_metadata(metadata);

        // Pick a random port for the local callback server
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .context("Failed to bind local OAuth callback server")?;
        let port = listener.local_addr()?.port();
        let redirect_uri = format!("http://localhost:{port}/callback");

        info!(server = %name, redirect_uri = %redirect_uri, "Starting OAuth callback server");

        // Register the client dynamically and get the authorization URL
        let scopes = auth_manager.select_scopes(None, &[]);
        let scope_refs: Vec<&str> = scopes.iter().map(|s| s.as_str()).collect();

        let oauth_config = match auth_manager
            .register_client("Chatty", &redirect_uri, &scope_refs)
            .await
        {
            Ok(config) => config,
            Err(e) => {
                let err_str = format!("{e:?}");
                if err_str.contains("403") || err_str.contains("Forbidden") {
                    return Err(anyhow::anyhow!(
                        "OAuth client registration was rejected by {name}. \
                         This server only allows pre-approved MCP clients. \
                         Try using the server's local/desktop MCP option instead."
                    ));
                }
                if err_str.contains("Dynamic client registration not supported") {
                    return Err(anyhow::anyhow!(
                        "{name} does not support browser sign-in (OAuth dynamic client \
                         registration). Add an access token as this server's API key in \
                         Settings → Extensions, then enable it again."
                    ));
                }
                return Err(anyhow::anyhow!(e))
                    .with_context(|| format!("Failed to register OAuth client for {name}"));
            }
        };
        auth_manager.configure_client(oauth_config)?;

        let mut auth_url = auth_manager
            .get_authorization_url(&scope_refs)
            .await
            .with_context(|| format!("Failed to get OAuth authorization URL for {name}"))?;

        // Append response_mode=form_post when the server requires it
        if needs_form_post {
            let separator = if auth_url.contains('?') { "&" } else { "?" };
            auth_url = format!("{auth_url}{separator}response_mode=form_post");
            info!(server = %name, "Using form_post response mode for OAuth callback");
        }

        // Open the browser
        info!(server = %name, "Opening browser for OAuth authorization");
        if let Err(e) = Self::open_browser(&auth_url) {
            warn!(
                server = %name,
                error = ?e,
                url = %auth_url,
                "Failed to open browser — please open this URL manually"
            );
        }

        // Wait for the OAuth callback
        let (code, state, issuer) =
            super::mcp_oauth_callback::wait_for_oauth_callback(listener).await?;

        // Exchange the authorization code for an access token
        // (FileCredentialStore automatically persists the token via CredentialStore::save)
        info!(server = %name, "Exchanging OAuth code for token");
        auth_manager
            .exchange_code_for_token_with_issuer(&code, &state, issuer.as_deref())
            .await
            .with_context(|| format!("Failed to exchange OAuth code for {name}"))?;

        // Build an authorized transport and connect
        let auth_client = AuthClient::new(super::http_client::default_client(30), auth_manager);

        let transport = StreamableHttpClientTransport::with_client(
            auth_client,
            StreamableHttpClientTransportConfig::with_uri(url),
        );

        let service = serve_within(transport, MCP_CONNECT_TIMEOUT)
            .await
            .with_context(|| format!("Failed to connect to MCP server after OAuth: {name}"))?;

        let server_info = service.peer_info();
        info!(
            server = %name,
            info = ?server_info,
            "MCP server connected via OAuth"
        );

        Ok(Self {
            name: name.to_string(),
            service,
            cached_tools: None,
        })
    }

    /// Connect using previously cached OAuth credentials.
    ///
    /// Creates an `AuthorizationManager` with the file-backed credential store,
    /// discovers metadata, and lets `AuthClient` handle token injection/refresh.
    async fn connect_with_cached_oauth(
        name: &str,
        url: &str,
        credential_store: FileCredentialStore,
        probed_auth_servers: Option<Vec<String>>,
    ) -> Result<Self> {
        use rmcp::transport::auth::AuthClient;

        let server_on_lan = server_on_lan(url).await;
        let mut auth_manager = oauth_manager(url, server_on_lan)
            .await
            .with_context(|| format!("Failed to create OAuth manager for {name}"))?;

        // rmcp's own OAuth client (same rationale as connect_with_oauth)
        auth_manager.set_credential_store(credential_store);

        // Use manual discovery when probed_auth_servers is available (same as connect_with_oauth)
        let metadata = if let Some(ref servers) = probed_auth_servers {
            if let Some(meta) =
                Self::discover_auth_metadata_manually(url, server_on_lan, servers).await
            {
                meta
            } else {
                discover_metadata(&auth_manager)
                    .await
                    .with_context(|| format!("Failed to discover OAuth metadata for {name}"))?
            }
        } else {
            discover_metadata(&auth_manager)
                .await
                .with_context(|| format!("Failed to discover OAuth metadata for {name}"))?
        };
        auth_manager.set_metadata(metadata);

        let auth_client = AuthClient::new(super::http_client::default_client(30), auth_manager);

        let transport = StreamableHttpClientTransport::with_client(
            auth_client,
            StreamableHttpClientTransportConfig::with_uri(url),
        );

        let service = serve_within(transport, MCP_CONNECT_TIMEOUT)
            .await
            .with_context(|| format!("Failed to connect with cached OAuth tokens: {name}"))?;

        let server_info = service.peer_info();
        info!(
            server = %name,
            info = ?server_info,
            "MCP server connected via cached OAuth tokens"
        );

        Ok(Self {
            name: name.to_string(),
            service,
            cached_tools: None,
        })
    }

    /// Open a URL in the user's default browser.
    fn open_browser(url: &str) -> Result<()> {
        let platform = if cfg!(target_os = "windows") {
            BrowserPlatform::Windows
        } else if cfg!(target_os = "macos") {
            BrowserPlatform::MacOs
        } else {
            BrowserPlatform::Other
        };
        let (program, args) = browser_launch_argv(platform, url)?;
        chatty_guard::process::command(program).args(args).spawn()?;
        Ok(())
    }

    /// Gracefully disconnect from the server
    pub async fn disconnect(self) -> Result<()> {
        info!(server = %self.name, "Disconnecting from MCP server");

        self.service
            .cancel()
            .await
            .with_context(|| format!("Failed to cancel MCP service: {}", self.name))?;

        Ok(())
    }
}

/// Global service for managing MCP server connections
#[derive(Clone)]
pub struct McpService {
    /// Active connections keyed by server name.
    ///
    /// A `BTreeMap` so every enumeration (tool gathering, disconnect) is in
    /// server-name order. With a `HashMap` the tool-definition block sent to
    /// the model was ordered by the process's random hasher seed, so it
    /// differed across restarts and invalidated the provider's prompt cache
    /// on every launch (AGE-206).
    connections: Arc<RwLock<BTreeMap<String, McpConnection>>>,
}

impl McpService {
    /// Create a new MCP service
    pub fn new() -> Self {
        Self {
            connections: Arc::new(RwLock::new(BTreeMap::new())),
        }
    }

    /// Connect to a single MCP server by URL.
    pub async fn connect_server(&self, config: McpServerConfig) -> Result<()> {
        self.connect_server_with(config, true).await
    }

    /// [`connect_server`](Self::connect_server); `browser` as in
    /// [`McpConnection::connect_with`].
    pub async fn connect_server_with(&self, config: McpServerConfig, browser: bool) -> Result<()> {
        let name = config.name.clone();

        // Check if already connected
        {
            let connections = self.connections.read().await;
            if connections.contains_key(&name) {
                warn!(server = %name, "MCP server already connected");
                return Ok(());
            }
        }

        let connection = McpConnection::connect_with(config, browser).await?;

        {
            let mut connections = self.connections.write().await;
            connections.insert(name.clone(), connection);
        }

        info!(server = %name, "MCP server connected successfully");
        Ok(())
    }

    /// Disconnect from a single MCP server.
    pub async fn disconnect_server(&self, name: &str) -> Result<()> {
        let connection = {
            let mut connections = self.connections.write().await;
            connections.remove(name)
        };

        if let Some(connection) = connection {
            connection.disconnect().await?;
            info!(server = %name, "MCP server disconnected");
        } else {
            warn!(server = %name, "MCP server not found");
        }

        Ok(())
    }

    /// Connect to all enabled servers from the given configurations concurrently.
    pub async fn connect_all(&self, configs: Vec<McpServerConfig>) -> Result<()> {
        let _ = self.connect_all_with_status(configs).await;
        Ok(())
    }

    /// Connect to all enabled servers, returning per-server results.
    /// Returns a list of (server_name, success: bool, error_message: Option).
    /// Never opens a browser: a server that needs a sign-in reports
    /// [`SIGN_IN_NEEDED`], and the person signs in from Settings.
    pub async fn connect_all_with_status(
        &self,
        configs: Vec<McpServerConfig>,
    ) -> Vec<(String, bool, Option<String>)> {
        info!(count = configs.len(), "Connecting to MCP servers");

        let mut join_set = tokio::task::JoinSet::new();

        for config in configs {
            if !config.enabled {
                debug!(server = %config.name, "Skipping disabled MCP server");
                continue;
            }

            let svc = self.clone();
            join_set.spawn(async move {
                let name = config.name.clone();
                match svc.connect_server_with(config, false).await {
                    Ok(()) => (name, true, None),
                    Err(e) => {
                        let err_msg = format!("{e:#}");
                        // A sign-in the person has not done yet is a state
                        // Settings shows, not an error for the error count.
                        if err_msg.contains(SIGN_IN_NEEDED) {
                            info!(server = %name, "MCP server waits for a sign-in");
                        } else {
                            error!(server = %name, error = ?e, "Failed to connect to MCP server");
                        }
                        (name, false, Some(err_msg))
                    }
                }
            });
        }

        let mut results = Vec::new();
        while let Some(join_result) = join_set.join_next().await {
            match join_result {
                Ok(result) => results.push(result),
                Err(e) => warn!(error = ?e, "MCP server connect task panicked"),
            }
        }

        let error_count = results.iter().filter(|(_, ok, _)| !ok).count();
        if error_count > 0 {
            warn!(failed = error_count, "Some MCP servers failed to connect");
        }

        results
    }

    /// Disconnect from all connected servers
    pub async fn disconnect_all(&self) -> Result<()> {
        let server_names: Vec<String> = {
            let connections = self.connections.read().await;
            connections.keys().cloned().collect()
        };

        info!(
            count = server_names.len(),
            "Disconnecting from all MCP servers"
        );

        for name in server_names {
            if let Err(e) = self.disconnect_server(&name).await {
                error!(
                    server = %name,
                    error = ?e,
                    "Failed to disconnect from MCP server"
                );
            }
        }

        Ok(())
    }

    /// Get all tools from all active servers, grouped by server with their ServerSinks.
    ///
    /// Tool lists are cached after the first successful fetch per server.
    ///
    /// Takes only a read lock to snapshot each connection's peer and cached
    /// state, in `BTreeMap` order (AGE-206); the cold caches are listed, all
    /// servers at the same time under a limit, via the cloned peers outside any
    /// lock, and each result is written back with a brief write lock. No `.await` runs while a write guard is held
    /// (AGE-228) — previously a cold cache serialised every concurrent
    /// conversation open behind the network round trip.
    pub async fn get_all_tools_with_sinks(
        &self,
    ) -> Result<Vec<(String, Vec<rmcp::model::Tool>, rmcp::service::ServerSink)>> {
        self.get_all_tools_within(MCP_LIST_TOOLS_TIMEOUT, MAX_TOOL_PAGES)
            .await
    }

    /// [`get_all_tools_with_sinks`](Self::get_all_tools_with_sinks) with the
    /// limits given, so a test can use short ones.
    ///
    /// The servers whose list is not cached are read at the same time, each
    /// whole list (all pages) under `limit`. A server that fails or runs out
    /// of time is logged and left out, and nothing is cached for it.
    async fn get_all_tools_within(
        &self,
        limit: std::time::Duration,
        max_pages: usize,
    ) -> Result<Vec<(String, Vec<rmcp::model::Tool>, rmcp::service::ServerSink)>> {
        let snapshot: Vec<(
            String,
            rmcp::service::ServerSink,
            Option<Vec<rmcp::model::Tool>>,
        )> = {
            let connections = self.connections.read().await;
            connections
                .iter()
                .map(|(name, connection)| {
                    (
                        name.clone(),
                        connection.service.peer().clone(),
                        connection.cached_tools.clone(),
                    )
                })
                .collect()
        };

        // `join_all` keeps the snapshot's (server-name) order.
        let fetched = futures::future::join_all(snapshot.into_iter().map(
            |(name, server_sink, cached)| async move {
                if let Some(tools) = cached {
                    debug!(server = %name, "Returning cached tool list");
                    return (name, server_sink, Ok(tools), false);
                }
                let listed =
                    match tokio::time::timeout(limit, list_all_tool_pages(&server_sink, max_pages))
                        .await
                    {
                        Ok(listed) => listed,
                        Err(_) => Err(anyhow::anyhow!(
                            "MCP server did not list its tools within {}s",
                            limit.as_secs_f32()
                        )),
                    };
                (name, server_sink, listed, true)
            },
        ))
        .await;

        let mut result = Vec::with_capacity(fetched.len());

        for (name, server_sink, listed, fresh) in fetched {
            let tools = match listed {
                Ok(tools) => tools,
                Err(e) => {
                    error!(
                        server = %name,
                        error = ?e,
                        "Failed to list tools from MCP server"
                    );
                    continue;
                }
            };
            if fresh {
                // A brief write lock, no `.await` while it is held (AGE-228).
                let mut connections = self.connections.write().await;
                if let Some(connection) = connections.get_mut(&name) {
                    connection.cached_tools = Some(tools.clone());
                }
            }

            let tool_count = tools.len();
            for tool in &tools {
                debug!(
                    server = %name,
                    tool_name = %tool.name,
                    "Retrieved tool from MCP server"
                );
            }

            result.push((name.clone(), tools, server_sink));
            info!(
                server = %name,
                tool_count = tool_count,
                "Retrieved tools with ServerSink"
            );
        }

        Ok(result)
    }
}

impl Default for McpService {
    fn default() -> Self {
        Self::new()
    }
}

/// Platform families that launch the default browser differently.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BrowserPlatform {
    Windows,
    MacOs,
    Other,
}

/// Build the program and argv that open `url` in the default browser.
///
/// The URL is always a single argument and never passes through a shell:
/// on Windows `cmd /C start` would re-parse `&` (the authorization URL is
/// partly server-controlled, so that was command injection), hence
/// `rundll32 url.dll,FileProtocolHandler`. Only http(s) URLs are accepted.
fn browser_launch_argv(
    platform: BrowserPlatform,
    url: &str,
) -> Result<(&'static str, Vec<String>)> {
    let lower = url.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        anyhow::bail!("refusing to open a non-http(s) URL in the browser");
    }
    Ok(match platform {
        BrowserPlatform::Windows => (
            "rundll32",
            vec!["url.dll,FileProtocolHandler".to_string(), url.to_string()],
        ),
        BrowserPlatform::MacOs => ("open", vec![url.to_string()]),
        BrowserPlatform::Other => ("xdg-open", vec![url.to_string()]),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::models::mcp_store::McpServerConfig;

    fn disabled_config(name: &str) -> McpServerConfig {
        McpServerConfig {
            name: name.to_string(),
            url: "http://localhost:3000/mcp".to_string(),
            api_key: None,
            enabled: false,
            is_module: false,
        }
    }

    // --- McpService::new / Default ---

    #[test]
    fn test_new_service_has_no_connections() {
        let svc = McpService::new();
        // A freshly created service should have no active connections
        // (verified by get_all_tools_with_sinks returning empty in async tests)
        let _ = svc.connections.try_read().is_ok();
    }

    #[test]
    fn test_default_equals_new() {
        let _svc = McpService::default();
        // Default constructor delegates to new() — just verify it doesn't panic
    }

    // --- disconnect_server on unknown name ---

    #[tokio::test]
    async fn a_sign_in_without_a_request_never_opens_a_browser() {
        // No tokens are stored for this name: a quiet connect stops before
        // discovery and the browser, with the error the app reads as
        // "needs sign-in" (AGE-2129).
        let name = format!("age-2129-{}", uuid::Uuid::new_v4());
        let error =
            McpConnection::connect_with_oauth(&name, "https://mcp.invalid/mcp", None, false)
                .await
                .err()
                .expect("no tokens and no browser");
        assert!(format!("{error:#}").contains("Auth required"), "{error:#}");
    }

    fn transport_error(inner: impl std::error::Error + Send + Sync + 'static) -> anyhow::Error {
        anyhow::Error::new(rmcp::service::ClientInitializeError::TransportError {
            error: rmcp::transport::DynamicTransportError::from_parts(
                "test",
                std::any::TypeId::of::<()>(),
                Box::new(inner),
            ),
            context: "send initialize".into(),
        })
    }

    #[test]
    fn a_failed_connect_with_saved_tokens_is_sorted_by_what_the_server_said() {
        use rmcp::transport::auth::AuthError;
        use rmcp::transport::streamable_http_client::HttpStatusError;
        use std::io::{Error as Io, ErrorKind};

        // (error, server refused the sign-in, temporary failure)
        let cases: Vec<(&str, anyhow::Error, bool, bool)> = vec![
            (
                "sign-in needed text",
                anyhow::anyhow!(SIGN_IN_NEEDED),
                true,
                false,
            ),
            (
                "AuthorizationRequired",
                AuthError::AuthorizationRequired.into(),
                true,
                false,
            ),
            (
                "AuthorizationRequired in a transport",
                transport_error(AuthError::AuthorizationRequired),
                true,
                false,
            ),
            (
                "TokenRefreshRejected",
                AuthError::TokenRefreshRejected("invalid_grant".into()).into(),
                true,
                false,
            ),
            (
                "TokenRefreshRejected with context",
                anyhow::Error::new(AuthError::TokenRefreshRejected("x".into()))
                    .context("Failed to connect with cached OAuth tokens: s"),
                true,
                false,
            ),
            (
                "TokenRefreshFailed",
                AuthError::TokenRefreshFailed("503".into()).into(),
                false,
                true,
            ),
            (
                "TokenRefreshFailed in a transport",
                transport_error(AuthError::TokenRefreshFailed("timeout".into())),
                false,
                true,
            ),
            (
                "connection refused",
                transport_error(Io::new(ErrorKind::ConnectionRefused, "refused")),
                false,
                true,
            ),
            (
                "HTTP 503",
                transport_error(HttpStatusError::new(503, None)),
                false,
                true,
            ),
            (
                "HTTP 401",
                transport_error(HttpStatusError::new(401, None)),
                true,
                false,
            ),
            (
                "HTTP 401 as text",
                anyhow::anyhow!(
                    "unexpected server response: HTTP 401 Unauthorized: , when send initialize request"
                ),
                true,
                false,
            ),
            (
                "HTTP 403",
                transport_error(HttpStatusError::new(403, None)),
                true,
                false,
            ),
            (
                "HTTP 400",
                transport_error(HttpStatusError::new(400, None)),
                false,
                false,
            ),
            (
                "timed out",
                anyhow::Error::new(ServeError::TimedOut(std::time::Duration::from_secs(30))),
                false,
                true,
            ),
            (
                "another auth error",
                AuthError::PkceUnsupported.into(),
                false,
                false,
            ),
            ("plain text", anyhow::anyhow!("something odd"), false, false),
        ];
        for (name, error, refused, temporary) in cases {
            assert_eq!(sign_in_refused(&error), refused, "refused: {name}");
            assert_eq!(is_temporary_failure(&error), temporary, "temporary: {name}");
        }
    }

    /// A loopback server that serves OAuth metadata and answers every other
    /// request with `status`. Returns its URL.
    async fn server_answering(status: u16) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut request = [0u8; 4096];
                    let n = socket.read(&mut request).await.unwrap_or(0);
                    let first = String::from_utf8_lossy(&request[..n]).into_owned();
                    let response = if first
                        .starts_with("GET /.well-known/oauth-authorization-server")
                    {
                        let body = format!(
                            r#"{{"issuer":"http://127.0.0.1:{port}/mcp","authorization_endpoint":"https://auth.example.com/authorize","token_endpoint":"https://auth.example.com/token"}}"#
                        );
                        format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    } else {
                        format!(
                            "HTTP/1.1 {status} X\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        )
                    };
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        format!("http://127.0.0.1:{port}/mcp")
    }

    /// Saved tokens for a name no real server has; the caller removes the file.
    fn save_tokens(name: &str) -> std::path::PathBuf {
        let path = FileCredentialStore::for_server(name).path().to_path_buf();
        std::fs::write(
            &path,
            r#"{"client_id":"c","token_response":{"access_token":"a","token_type":"bearer"}}"#,
        )
        .unwrap();
        path
    }

    #[tokio::test]
    async fn a_server_that_answers_503_keeps_the_saved_sign_in() {
        let url = server_answering(503).await;
        let name = format!("chatty-age-3474-503-{}", std::process::id());
        let path = save_tokens(&name);
        let result =
            McpConnection::connect_with_oauth(&name, &url, Some(vec![url.clone()]), false).await;
        let kept = path.exists();
        let _ = std::fs::remove_file(&path);
        let error = result.err().expect("the server is down");
        let text = format!("{error:#}");
        assert!(!text.contains("Auth required"), "{text}");
        assert!(text.contains(&name), "{text}");
        assert!(kept, "the tokens were thrown away: {text}");
    }

    #[tokio::test]
    async fn a_server_that_answers_401_clears_the_saved_sign_in() {
        let url = server_answering(401).await;
        let name = format!("chatty-age-3474-401-{}", std::process::id());
        let path = save_tokens(&name);
        let result =
            McpConnection::connect_with_oauth(&name, &url, Some(vec![url.clone()]), false).await;
        let kept = path.exists();
        let _ = std::fs::remove_file(&path);
        let error = result.err().expect("the server refuses");
        assert_eq!(error.to_string(), SIGN_IN_NEEDED, "{error:#}");
        assert!(!kept, "the refused tokens are still there");
    }

    #[tokio::test]
    async fn test_disconnect_server_unknown_is_ok() {
        let svc = McpService::new();
        let result = svc.disconnect_server("nonexistent").await;
        assert!(result.is_ok());
    }

    // --- connect_all skips disabled servers ---

    #[tokio::test]
    async fn test_connect_all_skips_disabled_servers() {
        let svc = McpService::new();
        let configs = vec![disabled_config("disabled-a"), disabled_config("disabled-b")];
        let result = svc.connect_all(configs).await;
        assert!(result.is_ok());

        // No connections should have been registered for disabled servers
        let connections = svc.connections.read().await;
        assert!(connections.is_empty());
    }

    #[tokio::test]
    async fn test_connect_all_empty_list_is_ok() {
        let svc = McpService::new();
        let result = svc.connect_all(vec![]).await;
        assert!(result.is_ok());
    }

    // --- get_all_tools_with_sinks with no connections ---

    #[tokio::test]
    async fn test_get_all_tools_no_connections_returns_empty() {
        let svc = McpService::new();
        let result = svc.get_all_tools_with_sinks().await;
        assert!(result.is_ok());
        assert!(result.unwrap().is_empty());
    }

    // --- disconnect_all with no connections ---

    #[tokio::test]
    async fn test_disconnect_all_empty_is_ok() {
        let svc = McpService::new();
        let result = svc.disconnect_all().await;
        assert!(result.is_ok());
    }

    // --- connect_all: bad URL returns Ok (non-fatal, errors are logged) ---

    #[tokio::test]
    async fn test_connect_all_bad_url_returns_ok() {
        let svc = McpService::new();
        let configs = vec![
            McpServerConfig {
                name: "bad-1".to_string(),
                url: "http://127.0.0.1:1/mcp".to_string(),
                api_key: None,
                enabled: true,
                is_module: false,
            },
            McpServerConfig {
                name: "bad-2".to_string(),
                url: "http://127.0.0.1:2/mcp".to_string(),
                api_key: None,
                enabled: true,
                is_module: false,
            },
        ];

        let result = svc.connect_all(configs).await;
        // connect_all returns Ok even when all servers fail to connect
        assert!(result.is_ok());
    }

    /// SEC-16 / AGE-756: an MCP server configured over plain `http://` to a
    /// real host is refused before any request is dialed — its bearer token
    /// never has the chance to cross the wire in clear text.
    #[tokio::test]
    async fn mcp_server_over_plain_http_is_refused() {
        let config = McpServerConfig {
            name: "remote".to_string(),
            url: "http://mcp.example.com/mcp".to_string(),
            api_key: None,
            enabled: true,
            is_module: false,
        };
        let result = McpConnection::connect(config).await;
        match result {
            Ok(_) => panic!("a plain-http remote MCP server must be refused"),
            Err(err) => assert!(format!("{err:#}").contains("https"), "{err:#}"),
        }
    }

    // --- Tool cache: get_all_tools idempotent with no connections ---

    #[tokio::test]
    async fn test_get_all_tools_idempotent_no_connections() {
        let svc = McpService::new();
        let r1 = svc.get_all_tools_with_sinks().await.unwrap();
        let r2 = svc.get_all_tools_with_sinks().await.unwrap();
        assert_eq!(r1.len(), r2.len());
    }

    #[test]
    fn browser_argv_keeps_full_url_as_one_argument() {
        let url = "https://x/auth?client_id=a&state=b&calc.exe&";
        let (prog, args) = browser_launch_argv(BrowserPlatform::Windows, url).unwrap();
        assert_eq!(prog, "rundll32");
        assert_eq!(args, vec!["url.dll,FileProtocolHandler", url]);
        assert_eq!(
            browser_launch_argv(BrowserPlatform::MacOs, url).unwrap(),
            ("open", vec![url.to_string()])
        );
        assert_eq!(
            browser_launch_argv(BrowserPlatform::Other, url).unwrap(),
            ("xdg-open", vec![url.to_string()])
        );
    }

    #[test]
    fn browser_argv_refuses_non_http_schemes() {
        for url in [
            "file:///C:/Windows/System32/calc.exe",
            "javascript:alert(1)",
            "calc.exe",
            "ms-msdt:/id",
            "",
        ] {
            assert!(browser_launch_argv(BrowserPlatform::Windows, url).is_err());
        }
        assert!(browser_launch_argv(BrowserPlatform::Windows, "HTTP://x/?a=1").is_ok());
    }

    /// A one-route HTTP server on loopback answering every request with an
    /// OAuth metadata document; the counter is the requests it received.
    async fn metadata_server() -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = hits.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut request = [0u8; 4096];
                let _ = socket.read(&mut request).await;
                let body = r#"{"authorization_endpoint":"https://auth.example.com/authorize","token_endpoint":"https://auth.example.com/token"}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        (port, hits)
    }

    /// Resolves every name to loopback: a public-looking authorization
    /// server name that the MCP server's DNS points at this machine.
    struct ResolvesToLoopback;

    impl crate::services::ssrf_guard::HostLookup for ResolvesToLoopback {
        fn lookup(
            &self,
            _host: &str,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = std::io::Result<Vec<std::net::IpAddr>>> + Send>,
        > {
            Box::pin(async { Ok(vec!["127.0.0.1".parse().unwrap()]) })
        }
    }

    async fn discover(server_url: &str, auth_server: String) -> Option<String> {
        discover_via(server_url, false, Arc::new(ResolvesToLoopback), auth_server).await
    }

    async fn discover_via(
        server_url: &str,
        server_on_lan: bool,
        lookup: Arc<dyn crate::services::ssrf_guard::HostLookup>,
        auth_server: String,
    ) -> Option<String> {
        let client =
            super::super::http_client::mcp_oauth_client_with(5, server_url, server_on_lan, lookup);
        McpConnection::discover_auth_metadata_with(
            &client,
            server_url,
            server_on_lan,
            &[auth_server],
        )
        .await
        .map(|metadata| metadata.token_endpoint)
    }

    /// AGE-1101 / RUSTSEC-2026-0457: a public MCP server cannot steer
    /// chatty's OAuth discovery at loopback, by name or by IP literal.
    #[tokio::test]
    async fn oauth_discovery_refuses_loopback_for_a_public_server() {
        let (port, hits) = metadata_server().await;

        let public = "https://mcp.example.com/mcp";
        assert_eq!(
            discover(public, format!("http://auth.example.com:{port}")).await,
            None
        );
        assert_eq!(
            discover(public, format!("http://127.0.0.1:{port}")).await,
            None
        );
        assert_eq!(
            discover(public, format!("http://[::ffff:127.0.0.1]:{port}")).await,
            None
        );
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// A server the user runs on this machine may keep its authorization
    /// server on this machine too.
    #[tokio::test]
    async fn oauth_discovery_reaches_loopback_for_a_loopback_server() {
        let (port, hits) = metadata_server().await;

        let local = "http://localhost:3000/mcp";
        assert_eq!(
            discover(local, format!("http://auth.example.com:{port}")).await,
            Some("https://auth.example.com/token".to_string())
        );
        assert_eq!(
            discover(local, format!("http://127.0.0.1:{port}")).await,
            Some("https://auth.example.com/token".to_string())
        );
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// A server that answers every request with a redirect to `location`.
    async fn redirecting_server(location: String) -> u16 {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut buf).await;
                let response = format!(
                    "HTTP/1.1 302 Found\r\nlocation: {location}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        port
    }

    /// AGE-1101: the well-known probe follows no redirect, and a public
    /// server's probe never connects to loopback, even when its name
    /// resolves there.
    #[tokio::test]
    async fn oauth_probe_follows_no_redirect_and_refuses_loopback_for_a_public_server() {
        let (target, hits) = metadata_server().await;

        // A local server redirecting its well-known document elsewhere: the
        // redirect is not followed.
        let redirect = redirecting_server(format!(
            "http://127.0.0.1:{target}/.well-known/oauth-protected-resource"
        ))
        .await;
        let local = format!("http://127.0.0.1:{redirect}/mcp");
        let client = super::super::http_client::mcp_oauth_client_with(
            5,
            &local,
            false,
            Arc::new(ResolvesToLoopback),
        );
        assert_eq!(
            McpConnection::probe_oauth_metadata_with(&client, &local, false).await,
            None
        );

        // A public name that resolves to loopback is refused before connecting.
        let public = format!("http://mcp.example.com:{target}/mcp");
        let client = super::super::http_client::mcp_oauth_client_with(
            5,
            &public,
            false,
            Arc::new(ResolvesToLoopback),
        );
        assert_eq!(
            McpConnection::probe_oauth_metadata_with(&client, &public, false).await,
            None
        );
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// Resolves every name to a fixed address.
    struct ResolvesTo(std::net::IpAddr);

    impl crate::services::ssrf_guard::HostLookup for ResolvesTo {
        fn lookup(
            &self,
            _host: &str,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = std::io::Result<Vec<std::net::IpAddr>>> + Send>,
        > {
            let ip = self.0;
            Box::pin(async move { Ok(vec![ip]) })
        }
    }

    /// A server configured by a name that resolves to the LAN may keep its
    /// authorization server on the LAN; a public server may not, and
    /// neither may reach loopback (AGE-1101).
    #[tokio::test]
    async fn oauth_discovery_allows_lan_only_for_a_server_on_the_lan() {
        use crate::services::ssrf_guard::mcp_server_on_lan;
        let lan: std::net::IpAddr = "192.168.1.5".parse().unwrap();

        let lan_server = "https://homey.local/mcp";
        assert!(mcp_server_on_lan(lan_server, &ResolvesTo(lan)).await);
        let public_server = "https://mcp.example.com/mcp";
        let public: std::net::IpAddr = "93.184.216.34".parse().unwrap();
        assert!(!mcp_server_on_lan(public_server, &ResolvesTo(public)).await);

        // Nothing listens on a LAN address in a test, so the policy that
        // the client's resolver and literal check share is checked directly.
        use crate::services::ssrf_guard::check_mcp_oauth_url_without_lookup;
        assert!(
            check_mcp_oauth_url_without_lookup(lan_server, true, "http://192.168.1.7/").is_ok()
        );
        assert!(
            check_mcp_oauth_url_without_lookup(public_server, false, "http://192.168.1.7/")
                .is_err()
        );
        assert!(check_mcp_oauth_url_without_lookup(lan_server, true, "http://127.0.0.1/").is_err());

        // Loopback stays refused for a LAN server, by name too.
        let (port, hits) = metadata_server().await;
        assert_eq!(
            discover_via(
                lan_server,
                true,
                Arc::new(ResolvesToLoopback),
                format!("http://auth.example.com:{port}")
            )
            .await,
            None
        );
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    // --- tool listing over an in-process server (AGE-3467) ---

    mod listing {
        use super::*;
        use rmcp::model::{ErrorData, ListToolsResult, PaginatedRequestParams, ServerCapabilities};
        use rmcp::model::{ServerConfig, Tool};
        use rmcp::service::{MaybeSendFuture, RequestContext};
        use rmcp::{RoleServer, ServerHandler};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::{Duration, Instant};

        #[derive(Clone)]
        enum Mode {
            /// One page per entry, linked by cursors "1", "2", ...
            Pages(Vec<Vec<&'static str>>),
            /// Every page names the same next cursor.
            SameCursor,
            /// Every page names a new next cursor, for ever.
            Endless,
            /// Never answers `tools/list`.
            Silent,
            /// Answers one page with `tool` after the delay.
            Slow(Duration, &'static str),
        }

        struct TestServer {
            mode: Mode,
            calls: Arc<AtomicUsize>,
        }

        fn tool(name: &str) -> Tool {
            Tool::new(name.to_string(), "test tool", Arc::new(Default::default()))
        }

        impl ServerHandler for TestServer {
            fn get_info(&self) -> ServerConfig {
                ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            }

            fn list_tools(
                &self,
                request: Option<PaginatedRequestParams>,
                _context: RequestContext<RoleServer>,
            ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> + MaybeSendFuture + '_
            {
                let call = self.calls.fetch_add(1, Ordering::SeqCst);
                let cursor = request.and_then(|r| r.cursor);
                let mode = self.mode.clone();
                async move {
                    let (tools, next) = match mode {
                        Mode::Pages(pages) => {
                            let index: usize = cursor.map_or(0, |c| c.parse().unwrap());
                            let next = (index + 1 < pages.len()).then(|| (index + 1).to_string());
                            (pages[index].clone(), next)
                        }
                        Mode::SameCursor => (vec!["t"], Some("same".to_string())),
                        Mode::Endless => (vec!["t"], Some(format!("c{call}"))),
                        Mode::Silent => {
                            tokio::time::sleep(Duration::from_secs(3600)).await;
                            (vec![], None)
                        }
                        Mode::Slow(delay, name) => {
                            tokio::time::sleep(delay).await;
                            (vec![name], None)
                        }
                    };
                    let mut result =
                        ListToolsResult::with_all_items(tools.into_iter().map(tool).collect());
                    result.next_cursor = next;
                    Ok(result)
                }
            }
        }

        /// A service connected to one in-process server per entry, and how
        /// often each was asked for a page.
        async fn service_with(servers: Vec<(&str, Mode)>) -> (McpService, Vec<Arc<AtomicUsize>>) {
            let svc = McpService::new();
            let mut counters = Vec::new();
            for (name, mode) in servers {
                let calls = Arc::new(AtomicUsize::new(0));
                counters.push(calls.clone());
                let (server_io, client_io) = tokio::io::duplex(64 * 1024);
                tokio::spawn(async move {
                    let server = TestServer { mode, calls }
                        .serve(server_io)
                        .await
                        .expect("server starts");
                    let _ = server.waiting().await;
                });
                let service = ().serve(client_io).await.expect("client connects");
                svc.connections.write().await.insert(
                    name.to_string(),
                    McpConnection {
                        name: name.to_string(),
                        service,
                        cached_tools: None,
                    },
                );
            }
            (svc, counters)
        }

        fn names(tools: &[Tool]) -> Vec<String> {
            tools.iter().map(|t| t.name.to_string()).collect()
        }

        const LONG: Duration = Duration::from_secs(10);

        #[tokio::test]
        async fn reads_every_page_in_order_and_caches() {
            let pages = vec![vec!["a", "b"], vec!["c"], vec!["d", "e"]];
            let (svc, calls) = service_with(vec![("s", Mode::Pages(pages))]).await;

            let first = svc
                .get_all_tools_within(LONG, MAX_TOOL_PAGES)
                .await
                .unwrap();
            assert_eq!(first.len(), 1);
            assert_eq!(names(&first[0].1), ["a", "b", "c", "d", "e"]);
            assert_eq!(calls[0].load(Ordering::SeqCst), 3);

            let second = svc
                .get_all_tools_within(LONG, MAX_TOOL_PAGES)
                .await
                .unwrap();
            assert_eq!(names(&second[0].1), ["a", "b", "c", "d", "e"]);
            assert_eq!(calls[0].load(Ordering::SeqCst), 3, "second call is cached");
        }

        #[tokio::test]
        async fn a_repeated_cursor_leaves_the_server_out_and_caches_nothing() {
            let (svc, calls) = service_with(vec![("s", Mode::SameCursor)]).await;

            let result = tokio::time::timeout(LONG, svc.get_all_tools_within(LONG, MAX_TOOL_PAGES))
                .await
                .expect("no endless loop")
                .unwrap();
            assert!(result.is_empty());
            assert_eq!(calls[0].load(Ordering::SeqCst), 2);
            assert!(svc.connections.read().await["s"].cached_tools.is_none());
        }

        #[tokio::test]
        async fn too_many_pages_leave_the_server_out() {
            let (svc, calls) = service_with(vec![("s", Mode::Endless)]).await;

            let result = svc.get_all_tools_within(LONG, 5).await.unwrap();
            assert!(result.is_empty());
            assert_eq!(calls[0].load(Ordering::SeqCst), 5);
            assert!(svc.connections.read().await["s"].cached_tools.is_none());
        }

        #[tokio::test]
        async fn a_silent_server_does_not_hold_up_the_others() {
            // The silent one sorts first: read one after another it would
            // block "b" for the whole outer limit.
            let (svc, calls) = service_with(vec![
                ("a_silent", Mode::Silent),
                ("b", Mode::Pages(vec![vec!["x"]])),
            ])
            .await;
            let short = Duration::from_millis(300);

            let started = Instant::now();
            let result = tokio::time::timeout(
                Duration::from_secs(5),
                svc.get_all_tools_within(short, MAX_TOOL_PAGES),
            )
            .await
            .expect("the silent server is cut off by the limit")
            .unwrap();
            assert!(started.elapsed() < Duration::from_secs(3));
            assert_eq!(result.len(), 1);
            assert_eq!(result[0].0, "b");
            assert_eq!(names(&result[0].1), ["x"]);
            assert!(
                svc.connections.read().await["a_silent"]
                    .cached_tools
                    .is_none()
            );

            // Nothing was cached for the silent one: it is asked again.
            let again = svc
                .get_all_tools_within(short, MAX_TOOL_PAGES)
                .await
                .unwrap();
            assert_eq!(again.len(), 1);
            assert_eq!(calls[0].load(Ordering::SeqCst), 2);
            assert_eq!(calls[1].load(Ordering::SeqCst), 1, "b came from the cache");
        }

        #[tokio::test]
        async fn results_are_in_server_name_order_when_the_first_is_slowest() {
            let (svc, _) = service_with(vec![
                ("a", Mode::Slow(Duration::from_millis(400), "from_a")),
                ("b", Mode::Pages(vec![vec!["from_b"]])),
                ("c", Mode::Slow(Duration::from_millis(100), "from_c")),
            ])
            .await;

            let started = Instant::now();
            let result = svc
                .get_all_tools_within(LONG, MAX_TOOL_PAGES)
                .await
                .unwrap();
            let order: Vec<&str> = result.iter().map(|(n, _, _)| n.as_str()).collect();
            assert_eq!(order, ["a", "b", "c"]);
            assert_eq!(names(&result[0].1), ["from_a"]);
            assert!(
                started.elapsed() < Duration::from_millis(480),
                "the servers are read at the same time"
            );
        }

        #[tokio::test]
        async fn a_server_that_never_answers_a_connect_fails_once_after_the_limit() {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let accepted = Arc::new(AtomicUsize::new(0));
            let counter = accepted.clone();
            tokio::spawn(async move {
                let mut held = Vec::new();
                while let Ok((socket, _)) = listener.accept().await {
                    counter.fetch_add(1, Ordering::SeqCst);
                    held.push(socket); // accepted, never answered
                }
            });
            let config = McpServerConfig {
                name: "mute".to_string(),
                url: format!("http://127.0.0.1:{port}/mcp"),
                // A key skips the OAuth probe, so only the connect is tested.
                api_key: Some("k".to_string()),
                enabled: true,
                is_module: false,
            };

            let started = Instant::now();
            let err = McpConnection::connect_within(config, false, Duration::from_millis(300))
                .await
                .err()
                .expect("connect fails");
            // A retry would wait 2 s before the second attempt.
            assert!(started.elapsed() < Duration::from_millis(1500));
            assert!(
                format!("{err:#}").contains("did not answer in time"),
                "{err:#}"
            );
            assert_eq!(accepted.load(Ordering::SeqCst), 1, "tried once");
        }
    }
}
