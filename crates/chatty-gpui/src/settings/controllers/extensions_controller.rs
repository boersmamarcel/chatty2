use crate::chatty::services::mcp_service::McpService;
use crate::settings::controllers::module_settings_controller;
use crate::settings::models::AgentConfigNotifier;
use crate::settings::models::marketplace_state::MarketplaceState;
use chatty_core::hive::{
    ClientError, HiveRegistryClient, HiveSession, ServerVersion, SessionState, TokenPair,
};
use chatty_core::install;
use chatty_core::services::A2aClient;
use chatty_core::settings::models::a2a_store::A2aAgentStatus;
use chatty_core::settings::models::extensions_store::{
    ExtensionKind, ExtensionSource, ExtensionsModel, InstalledExtension,
};
use chatty_core::settings::models::hive_settings::HiveSettingsModel;
use chatty_core::settings::models::mcp_store::{McpAuthStatus, McpServerConfig};
use chatty_core::settings::models::module_settings::ModuleSettingsModel;
use gpui::{App, AsyncApp, Global};
use std::path::PathBuf;
use std::sync::Arc;
use tracing::{error, info, warn};

// ── Default Hive MCP ──────────────────────────────────────────────────────

/// Ensure the Hive registry MCP server is present in the Extensions store.
/// Thin GPUI wrapper around [`chatty_core::install::ensure_default_hive_mcp`].
///
/// Returns `true` if a new entry was added (caller should persist).
pub fn ensure_default_hive_mcp(cx: &mut App) -> bool {
    let registry_url = cx.global::<HiveSettingsModel>().registry_url().to_string();

    let extensions = cx.global_mut::<ExtensionsModel>();
    let added = install::ensure_default_hive_mcp(&registry_url, extensions);

    if added {
        info!("Added default Hive MCP server extension (disabled)");
    }

    added
}

/// Seed entries from the curated external MCP catalog (Notion, etc.) into the
/// Extensions store. Thin GPUI wrapper around
/// [`chatty_core::install::ensure_curated_mcp_servers`].
///
/// New entries are added disabled so the user must opt in. Returns `true` if
/// at least one new entry was added (caller should persist).
pub fn ensure_curated_mcp_servers(cx: &mut App) -> bool {
    let extensions = cx.global_mut::<ExtensionsModel>();
    let added = install::ensure_curated_mcp_servers(extensions);

    if added {
        info!("Seeded curated MCP catalog entries (disabled)");
    }

    added
}

// ── Authentication ─────────────────────────────────────────────────────────

/// The process's one [`HiveSession`]. Every authenticated Hive client shares
/// it, since two holders of one rotating refresh token would trip the
/// registry's reuse detection and sign the user out.
struct GlobalHiveSession(Arc<HiveSession>);

impl Global for GlobalHiveSession {}

/// The Hive session, once [`install_hive_session`] has run.
pub fn hive_session(cx: &App) -> Option<Arc<HiveSession>> {
    cx.try_global::<GlobalHiveSession>().map(|g| g.0.clone())
}

/// Start the Hive session from the persisted token pair (once; later calls
/// return the running one) and mirror every change it makes — a refreshed
/// pair, a rejected refresh token — back into [`HiveSettingsModel`].
pub fn install_hive_session(cx: &mut App) -> Arc<HiveSession> {
    if let Some(session) = hive_session(cx) {
        return session;
    }
    let settings = cx.global::<HiveSettingsModel>();
    let pair = settings.token_pair();
    let session = Arc::new(HiveSession::new(settings.hive_url.clone(), pair.clone()));
    if pair.is_none() && settings.token.is_some() {
        // An access token with no refresh token can't be kept alive: treat
        // the session as ended rather than showing a signed-in user whose
        // calls all 401 within the hour.
        apply_session_state(SessionState::Revoked, cx);
    }
    cx.set_global(GlobalHiveSession(session.clone()));
    if pair.is_some() {
        refresh_hive_server(cx);
    }
    // A chatty-server checks the same login session (AGE-835), so hosted
    // conversations authenticate with this one too. The store may not exist
    // yet; `ChattyApp::new` hands it the session when it creates it.
    if cx.has_global::<chatty_core::session::ConversationsStore>() {
        cx.global_mut::<chatty_core::session::ConversationsStore>()
            .set_hosted_auth(Some(session.clone()));
    }

    let mut states = session.subscribe();
    cx.spawn(async move |cx| {
        while states.changed().await.is_ok() {
            let state = states.borrow_and_update().clone();
            cx.update(|cx| apply_session_state(state, cx))
                .map_err(|e| warn!(error = ?e, "Failed to apply Hive session change"))
                .ok();
        }
    })
    .detach();
    session
}

/// This device's id is the login session's (`GET /api/auth/sessions`), so it
/// ends with the sign-in: a later sign-in is a new session with a new id, and
/// pushing or continuing under the old one would claim a placement for a
/// session that no longer exists.
fn forget_this_device(cx: &mut App) {
    if cx.has_global::<chatty_core::session::ConversationsStore>() {
        cx.global_mut::<chatty_core::session::ConversationsStore>()
            .set_this_device(None);
    }
}

fn apply_session_state(state: SessionState, cx: &mut App) {
    match state {
        SessionState::SignedIn(pair) => {
            let settings = cx.global_mut::<HiveSettingsModel>();
            if settings.token_pair().as_ref() == Some(&pair) {
                return;
            }
            settings.set_token_pair(Some(&pair));
            save_hive_settings_async(settings.clone(), cx);
            // A refresh rotates the token; the "hive" MCP server must follow.
            sync_hive_token_to_mcp(Some(pair.token.clone()), cx);
        }
        SessionState::Revoked => {
            forget_this_device(cx);
            let settings = cx.global_mut::<HiveSettingsModel>();
            settings.set_token_pair(None);
            settings.username = None;
            save_hive_settings_async(settings.clone(), cx);
            sync_hive_token_to_mcp(None, cx);
            cx.global_mut::<MarketplaceState>().signed_out_of_hive = true;
            cx.refresh_windows();
        }
        SessionState::SignedOut => {}
    }
}

/// Persist a pair from login/registration and hand it to the session.
async fn sign_in(pair: TokenPair, username: String, email: String, cx: &mut AsyncApp) {
    let session = cx.update(|cx| {
        forget_this_device(cx);
        let settings = cx.global_mut::<HiveSettingsModel>();
        settings.set_token_pair(Some(&pair));
        settings.username = Some(username);
        settings.email = Some(email);
        save_hive_settings_async(settings.clone(), cx);
        sync_hive_token_to_mcp(Some(pair.token.clone()), cx);
        cx.global_mut::<MarketplaceState>().signed_out_of_hive = false;
        cx.global_mut::<MarketplaceState>().account_error = None;
        cx.refresh_windows();
        install_hive_session(cx)
    });
    match session {
        Ok(session) => session.sign_in(pair).await,
        Err(e) => warn!(error = ?e, "Failed to update UI after Hive sign-in"),
    }
}

/// What the user is told when sign-in or registration fails: plain words and
/// the next step. The technical error goes to the log.
fn sign_in_error(error: &ClientError, hive_url: &str) -> String {
    match error {
        ClientError::NotHive => {
            format!("{hive_url} is not a Hive server. Check the Hive address, then try again.")
        }
        ClientError::Offline(_) => format!(
            "Could not reach {hive_url}. Check your connection and the Hive address, \
             then try again."
        ),
        ClientError::InsecureUrl(_) => format!(
            "{hive_url} must start with https:// unless it is on this computer or \
             your own network. Change the Hive address in your settings file \
             (hive_settings.json), then try again."
        ),
        ClientError::Unauthorized => {
            "The email or password was not accepted. Check them and try again.".to_string()
        }
        ClientError::Http { status, .. } if *status == 401 || *status == 400 => {
            "The email or password was not accepted. Check them and try again.".to_string()
        }
        ClientError::Http { status: 409, .. } => {
            "That username or email is already registered. Sign in instead, or use a \
             different one."
                .to_string()
        }
        _ => format!("Could not finish signing in to {hive_url}. Try again in a moment."),
    }
}

/// Record a sign-in failure where the Hive account panel shows it.
fn show_sign_in_error(message: String, cx: &mut AsyncApp) {
    cx.update(|cx| {
        cx.global_mut::<MarketplaceState>().account_error = Some(message);
        cx.refresh_windows();
    })
    .map_err(|e| warn!(error = ?e, "Failed to show the sign-in error"))
    .ok();
}

/// A client for the account's Hive, after checking that the address really is
/// a Hive server (`GET /api/version`). The version is kept for the account
/// panel.
async fn checked_hive_client(
    hive_url: &str,
    cx: &mut AsyncApp,
) -> Result<HiveRegistryClient, ClientError> {
    // The session is a desktop one, named for this machine (HX-7): a web
    // session cannot hold a conversation on the device.
    let client = HiveRegistryClient::new(hive_url).with_device(
        chatty_core::hive::ClientKind::Desktop,
        chatty_core::hive_device::device_name(),
    );
    let version = client.server_version().await?;
    cx.update(|cx| record_hive_server(Some(version), cx))
        .map_err(|e| warn!(error = ?e, "Failed to record the Hive server version"))
        .ok();
    Ok(client)
}

/// Use `url` as the Hive address (AGE-2129): it was only settable in
/// `hive_settings.json`. A blank or unchanged address changes nothing; a new
/// one is saved, and the panel asks the new server for its version.
pub fn set_hive_url(url: &str, cx: &mut App) {
    let url = url.trim().trim_end_matches('/').to_string();
    if url.is_empty() || cx.global::<HiveSettingsModel>().hive_url == url {
        return;
    }
    let model = {
        let settings = cx.global_mut::<HiveSettingsModel>();
        settings.hive_url = url;
        settings.clone()
    };
    record_hive_server(None, cx);
    save_hive_settings_async(model, cx);
    refresh_hive_server(cx);
}

/// Keep what the Hive server said about itself for the account panel: its
/// version, and whether it still serves this version of Chatty.
fn record_hive_server(version: Option<ServerVersion>, cx: &mut App) {
    let state = cx.global_mut::<MarketplaceState>();
    state.client_too_old = version
        .as_ref()
        .and_then(|version| version.client_too_old(env!("CARGO_PKG_VERSION")));
    state.hive_server = version.map(|version| version.server);
    cx.refresh_windows();
}

/// Look up the Hive server's version for the account panel; a server that
/// cannot be asked just leaves the line out.
fn refresh_hive_server(cx: &mut App) {
    let hive_url = cx.global::<HiveSettingsModel>().hive_url.clone();
    cx.spawn(async move |cx| {
        let version = HiveRegistryClient::new(&hive_url).server_version().await;
        cx.update(|cx| record_hive_server(version.ok(), cx))
            .map_err(|e| warn!(error = ?e, "Failed to record the Hive server version"))
            .ok();
    })
    .detach();
}

/// Log in to the account's Hive and persist credentials.
pub fn login(email: String, password: String, cx: &mut App) {
    let hive_url = cx.global::<HiveSettingsModel>().hive_url.clone();
    cx.global_mut::<MarketplaceState>().account_error = None;

    cx.spawn(async move |cx| {
        let result = match checked_hive_client(&hive_url, cx).await {
            Ok(client) => client.login(&email, &password).await,
            Err(e) => Err(e),
        };
        match result {
            Ok(pair) => {
                let username = pair.username().unwrap_or_default();
                info!(username = %username, "Logged in to Hive");
                sign_in(pair, username, email, cx).await;
            }
            Err(e) => {
                error!(error = ?e, "Hive login failed");
                show_sign_in_error(sign_in_error(&e, &hive_url), cx);
            }
        }
    })
    .detach();
}

/// Register a new account on the account's Hive.
pub fn register(username: String, email: String, password: String, cx: &mut App) {
    let hive_url = cx.global::<HiveSettingsModel>().hive_url.clone();
    cx.global_mut::<MarketplaceState>().account_error = None;

    cx.spawn(async move |cx| {
        let result = match checked_hive_client(&hive_url, cx).await {
            Ok(client) => client.register(&username, &email, &password).await,
            Err(e) => Err(e),
        };
        match result {
            Ok(pair) => {
                info!(username = %username, "Registered with Hive");
                sign_in(pair, username, email, cx).await;
            }
            Err(e) => {
                error!(error = ?e, "Hive registration failed");
                show_sign_in_error(sign_in_error(&e, &hive_url), cx);
            }
        }
    })
    .detach();
}

/// Turn "Sync new conversations" on or off. Only the off state is written to
/// the settings file (AGE-2096).
pub fn set_sync_new_conversations(on: bool, cx: &mut App) {
    let settings = cx.global_mut::<HiveSettingsModel>();
    settings.sync_new_conversations = on;
    save_hive_settings_async(settings.clone(), cx);
    cx.refresh_windows();
}

/// Log out: clear persisted credentials and revoke the refresh token.
pub fn logout(cx: &mut App) {
    forget_this_device(cx);
    if let Some(session) = hive_session(cx) {
        cx.spawn(async move |_cx: &mut AsyncApp| session.sign_out().await)
            .detach();
    }
    let settings = cx.global_mut::<HiveSettingsModel>();
    settings.set_token_pair(None);
    settings.username = None;
    settings.email = None;
    save_hive_settings_async(settings.clone(), cx);
    sync_hive_token_to_mcp(None, cx);
    cx.global_mut::<MarketplaceState>().hive_server = None;
    cx.refresh_windows();
    info!("Logged out from Hive");
}

// ── Marketplace browsing ───────────────────────────────────────────────────

/// Search the marketplace for extensions matching `query`.
pub fn search_marketplace(query: String, cx: &mut App) {
    let registry_url = cx.global::<HiveSettingsModel>().registry_url().to_string();
    let client = HiveRegistryClient::new(&registry_url);

    {
        let state = cx.global_mut::<MarketplaceState>();
        state.search_query = query.clone();
        state.set_loading();
    }
    cx.refresh_windows();

    cx.spawn(async move |cx| {
        let result = if query.is_empty() {
            client.list_modules(&Default::default()).await
        } else {
            client.search(&query).await
        };

        cx.update(|cx| {
            let state = cx.global_mut::<MarketplaceState>();
            match result {
                Ok(list) => state.set_results(list.items, list.total, list.page),
                Err(e) => state.set_error(format!("Search failed: {e}")),
            }
            cx.refresh_windows();
        })
        .map_err(|e| warn!(error = ?e, "Failed to update UI after marketplace search"))
        .ok();
    })
    .detach();
}

// ── Install / Uninstall ────────────────────────────────────────────────────

/// The configured module directory (Settings → Modules), where installs,
/// uninstalls and mode switches act.
fn configured_module_dir(cx: &App) -> PathBuf {
    PathBuf::from(&cx.global::<ModuleSettingsModel>().module_dir)
}

/// Install a WASM module from the Hive registry
/// into the configured module directory.
///
/// A module with `execution_mode = "remote"` / `"remote_only"` is refused
/// (PL-H8b). Otherwise the `.wasm` is downloaded through [`install::download_wasm_module`] (name and version
/// validated first, body capped while it streams, hash and signature
/// checked) and written with its install record.
pub fn install_extension(
    name: String,
    version: String,
    display_name: String,
    description: String,
    pricing_model: String,
    execution_mode: String,
    cx: &mut App,
) {
    // Refuse a bad registry-supplied name or version before any network or
    // filesystem work (PL-H5a).
    if let Err(e) = install::validate_module_name(&name).and(install::validate_version(&version)) {
        error!(error = %e, "Refusing to install");
        cx.global_mut::<MarketplaceState>()
            .set_error(format!("Install failed: {e}"));
        cx.refresh_windows();
        return;
    }

    let registry_url = cx.global::<HiveSettingsModel>().registry_url().to_string();
    let module_dir = configured_module_dir(cx);
    let mut client = HiveRegistryClient::new(&registry_url);
    if let Some(session) = hive_session(cx) {
        client = client.with_session(session);
    }

    // A remote module has no WASM to install and nothing serves it any more
    // (PL-H8b): refuse it instead of writing a marker nothing routes.
    if matches!(execution_mode.as_str(), "remote" | "remote_only") {
        warn!(name = %name, execution_mode = %execution_mode, "Refusing to install a remote module");
        cx.global_mut::<MarketplaceState>().set_error(format!(
            "Install failed: {name} runs on a remote runner, which chatty no longer supports"
        ));
        cx.refresh_windows();
        return;
    }

    cx.spawn(async move |cx| {
        // Signal download start so the UI can show the progress bar.
        cx.update(|cx| {
            cx.global_mut::<MarketplaceState>()
                .set_download_progress(&name, 0.0);
            cx.refresh_windows();
        })
        .map_err(|e| warn!(error = ?e, "Failed to signal download start in UI"))
        .ok();

        let downloaded = install::download_wasm_module(&client, &name, &version, |read, total| {
            if total > 0 {
                let progress = (read as f32 / total as f32).min(0.99);
                cx.update(|cx| {
                    cx.global_mut::<MarketplaceState>()
                        .set_download_progress(&name, progress);
                    cx.refresh_windows();
                })
                .map_err(|e| warn!(error = ?e, "Failed to update download progress in UI"))
                .ok();
            }
        })
        .await;

        cx.update(|cx| {
            cx.global_mut::<MarketplaceState>()
                .clear_download_progress(&name);
            let download = match downloaded {
                Ok(download) => download,
                Err(install::InstallError::Client(
                    chatty_core::hive::ClientError::Unauthorized,
                )) => {
                    warn!(name = %name, "Download requires authentication");
                    cx.global_mut::<MarketplaceState>().set_error(
                        "Login required to download modules. Please sign in first.".to_string(),
                    );
                    cx.refresh_windows();
                    return;
                }
                Err(e) => {
                    error!(error = ?e, name = %name, "Module download failed");
                    cx.global_mut::<MarketplaceState>()
                        .set_error(format!("Download failed: {e}"));
                    cx.refresh_windows();
                    return;
                }
            };

            let extensions = cx.global_mut::<ExtensionsModel>();
            match install::install_wasm_module(
                &download,
                &name,
                &version,
                &display_name,
                &description,
                &pricing_model,
                &module_dir,
                extensions,
            ) {
                Ok(ext) => {
                    info!(id = %ext.id, "Installed extension from Hive");
                    save_extensions_async(extensions.clone(), cx);
                    module_settings_controller::refresh_runtime(cx);
                }
                Err(e) => {
                    error!(error = ?e, "Failed to install extension");
                    let state = cx.global_mut::<MarketplaceState>();
                    state.set_error(format!("Install failed: {e}"));
                }
            }
            cx.refresh_windows();
        })
        .map_err(|e| warn!(error = ?e, "Failed to update UI after install"))
        .ok();
    })
    .detach();
}

/// Uninstall an extension by ID (a WASM module's files go from the
/// configured module directory).
pub fn uninstall_extension(id: String, cx: &mut App) {
    let module_dir = configured_module_dir(cx);
    let extensions = cx.global_mut::<ExtensionsModel>();
    // An MCP server must also leave mcp_servers.json and its live connection.
    let mcp_name = match extensions.find(&id).map(|ext| &ext.kind) {
        Some(ExtensionKind::McpServer(config)) => Some(config.name.clone()),
        _ => None,
    };
    match install::uninstall_extension(&id, &module_dir, extensions) {
        Ok(()) => {
            info!(id = %id, "Uninstalled extension");
            save_extensions_async(extensions.clone(), cx);
            if let Some(name) = mcp_name {
                save_servers_async(persisted_mcp_servers(cx), cx);
                let service = cx.global::<McpService>().clone();
                cx.spawn(async move |cx| {
                    if let Err(e) = service.disconnect_server(&name).await {
                        warn!(server = %name, error = ?e, "Failed to disconnect removed MCP server");
                    }
                    cx.update(emit_rebuild_required)
                        .map_err(|e| warn!(error = ?e, "Failed to emit rebuild after MCP removal"))
                        .ok();
                })
                .detach();
            }
            module_settings_controller::refresh_runtime(cx);
        }
        Err(e) => {
            error!(error = ?e, id = %id, "Failed to uninstall extension");
            let state = cx.global_mut::<MarketplaceState>();
            state.set_error(format!("Uninstall failed: {e}"));
        }
    }
    cx.refresh_windows();
}

/// Switch a WASM module's execution mode between `"local"` and `"remote"`.
/// After updating `module.toml` on disk, triggers a module re-scan so the new
/// mode is reflected immediately in the UI.
pub fn set_execution_mode(id: String, mode: String, cx: &mut App) {
    match install::set_module_execution_mode(&id, &mode, &configured_module_dir(cx)) {
        Ok(()) => {
            info!(id = %id, mode = %mode, "Updated module execution mode");
            module_settings_controller::refresh_runtime(cx);
        }
        Err(e) => {
            error!(error = ?e, id = %id, mode = %mode, "Failed to set execution mode");
            let state = cx.global_mut::<MarketplaceState>();
            state.set_error(format!("Could not change execution mode: {e}"));
        }
    }
    cx.refresh_windows();
}

/// Toggle the enabled state of an extension.
pub fn toggle_extension(id: String, cx: &mut App) {
    let extensions = cx.global_mut::<ExtensionsModel>();
    let Some(ext) = extensions.find_mut(&id) else {
        return;
    };
    ext.enabled = !ext.enabled;
    let is_enabled = ext.enabled;
    let kind = ext.kind.clone();
    info!(id = %id, enabled = is_enabled, "Toggled extension");

    save_extensions_async(extensions.clone(), cx);
    cx.refresh_windows();

    match kind {
        ExtensionKind::McpServer(config) => {
            let servers = persisted_mcp_servers(cx);
            let config = connect_config(&servers, config);
            save_servers_async(servers, cx);
            handle_mcp_toggle(config, is_enabled, cx);
        }
        ExtensionKind::A2aAgent(config) => {
            if is_enabled {
                handle_a2a_probe(id, config, cx);
            }
            emit_rebuild_required(cx);
        }
        ExtensionKind::WasmModule => {
            emit_rebuild_required(cx);
        }
    }
}

/// Sign in to an enabled MCP server whose OAuth sign-in the app's start
/// skipped (AGE-2129): the browser opens only on this request, never by
/// itself at start.
pub fn sign_in_mcp(id: String, cx: &mut App) {
    let Some(ext) = cx.global::<ExtensionsModel>().find(&id) else {
        return;
    };
    let ExtensionKind::McpServer(config) = ext.kind.clone() else {
        return;
    };
    if !ext.enabled {
        return;
    }
    info!(id = %id, "Signing in to an MCP server");
    let config = connect_config(&persisted_mcp_servers(cx), config);
    handle_mcp_toggle(config, true, cx);
}

/// AGE-806: flip an A2A agent's per-agent `allow_private_network` opt-in.
/// Only this agent is affected — the A2A edge's `GuardedResolver` reads the
/// flag off the agent config it is given for every call, not a global
/// setting.
pub fn toggle_a2a_private_network(id: String, cx: &mut App) {
    let extensions = cx.global_mut::<ExtensionsModel>();
    let Some(ext) = extensions.find_mut(&id) else {
        return;
    };
    let ExtensionKind::A2aAgent(ref mut config) = ext.kind else {
        return;
    };
    config.allow_private_network = !config.allow_private_network;
    let allow_private_network = config.allow_private_network;
    info!(id = %id, allow_private_network, "Toggled A2A agent private-network opt-in");

    save_extensions_async(extensions.clone(), cx);
    cx.refresh_windows();
}

/// The config to connect with: the persisted entry of the same name, which
/// carries the Hive token the extension's own config lacks by design.
fn connect_config(persisted: &[McpServerConfig], fallback: McpServerConfig) -> McpServerConfig {
    persisted
        .iter()
        .find(|s| s.name == fallback.name)
        .cloned()
        .unwrap_or(fallback)
}

/// Handle MCP server connect/disconnect after toggling.
fn handle_mcp_toggle(config: McpServerConfig, is_enabled: bool, cx: &mut App) {
    let service = cx.global::<McpService>().clone();
    let name = config.name.clone();

    if is_enabled {
        #[cfg(test)]
        tests::CONNECTED_CONFIGS
            .lock()
            .unwrap()
            .push(config.clone());
        cx.global_mut::<ExtensionsModel>()
            .set_mcp_auth_status(name.clone(), McpAuthStatus::Connecting);
        cx.refresh_windows();
    }

    cx.spawn(async move |cx| {
        if is_enabled {
            match service.connect_server(config).await {
                Ok(()) => {
                    cx.update(|cx| {
                        cx.global_mut::<ExtensionsModel>()
                            .set_mcp_auth_status(name.clone(), McpAuthStatus::Authenticated);
                        cx.refresh_windows();
                    })
                    .map_err(|e| warn!(error = ?e, "Failed to update UI after MCP connect"))
                    .ok();
                }
                Err(e) => {
                    let err_msg = format!("{e:#}");
                    error!(server = %name, error = ?e, "Failed to connect to MCP server");
                    cx.update(|cx| {
                        let status = if err_msg.contains("Auth required")
                            || err_msg.contains("AuthRequired")
                        {
                            McpAuthStatus::NeedsAuth
                        } else {
                            McpAuthStatus::Failed(err_msg)
                        };
                        cx.global_mut::<ExtensionsModel>()
                            .set_mcp_auth_status(name.clone(), status);
                        cx.refresh_windows();
                    })
                    .map_err(|e| warn!(error = ?e, "Failed to update UI after MCP connect error"))
                    .ok();
                    return;
                }
            }
        } else {
            if let Err(e) = service.disconnect_server(&name).await {
                error!(server = %name, error = ?e, "Failed to disconnect from MCP server");
            }
            cx.update(|cx| {
                cx.global_mut::<ExtensionsModel>()
                    .set_mcp_auth_status(name.clone(), McpAuthStatus::NotRequired);
                cx.refresh_windows();
            })
            .map_err(|e| warn!(error = ?e, "Failed to update UI after MCP disconnect"))
            .ok();
        }

        cx.update(|cx| {
            emit_rebuild_required(cx);
        })
        .map_err(|e| warn!(error = ?e, "Failed to emit rebuild after MCP toggle"))
        .ok();
    })
    .detach();
}

/// Probe an A2A agent card after enabling and update cached skills.
fn handle_a2a_probe(
    ext_id: String,
    config: chatty_core::settings::models::a2a_store::A2aAgentConfig,
    cx: &mut App,
) {
    let agent_name = config.name.clone();
    cx.global_mut::<ExtensionsModel>()
        .set_a2a_status(agent_name.clone(), A2aAgentStatus::Connecting);
    cx.refresh_windows();

    let client = A2aClient::new();

    cx.spawn(async move |cx| {
        match client.fetch_agent_card(&config).await {
            Ok(card) => {
                let skills = card.skills.clone();
                cx.update(|cx| {
                    let model = cx.global_mut::<ExtensionsModel>();
                    model.set_a2a_status(agent_name.clone(), A2aAgentStatus::Connected);
                    // Update cached skills in the extension's inner config
                    if let Some(ext) = model.find_mut(&ext_id)
                        && let ExtensionKind::A2aAgent(ref mut cfg) = ext.kind
                    {
                        cfg.skills = skills;
                    }
                    cx.refresh_windows();
                })
                .map_err(|e| warn!(error = ?e, "Failed to update UI after A2A probe"))
                .ok();
                cx.update(|cx| {
                    let model = cx.global::<ExtensionsModel>().clone();
                    save_extensions_async(model, cx);
                })
                .map_err(|e| warn!(error = ?e, "Failed to persist extensions after A2A probe"))
                .ok();
            }
            Err(e) => {
                let err_msg = format!("{e:#}");
                error!(agent = %agent_name, error = %err_msg, "Failed to fetch A2A agent card");
                cx.update(|cx| {
                    cx.global_mut::<ExtensionsModel>()
                        .set_a2a_status(agent_name, A2aAgentStatus::Failed(err_msg));
                    cx.refresh_windows();
                })
                .map_err(|e| warn!(error = ?e, "Failed to update UI after A2A probe error"))
                .ok();
            }
        }
    })
    .detach();
}

/// Add a custom MCP server extension (user-configured, not from Hive).
pub fn add_custom_mcp(name: String, url: String, api_key: Option<String>, cx: &mut App) {
    let config = McpServerConfig {
        name: name.clone(),
        url,
        api_key,
        enabled: true,
        is_module: false,
    };

    // Add to the extensions store, then derive mcp_servers.json from it
    let extensions = cx.global_mut::<ExtensionsModel>();
    let id = format!("mcp-{name}");
    extensions.add(InstalledExtension {
        id,
        display_name: name.clone(),
        description: String::new(),
        kind: ExtensionKind::McpServer(config.clone()),
        source: ExtensionSource::Custom,
        pricing_model: None,
        enabled: true,
    });
    save_extensions_async(extensions.clone(), cx);
    save_servers_async(persisted_mcp_servers(cx), cx);

    cx.refresh_windows();
    info!(server = %name, "Created custom MCP server extension");
}

/// Add a remote A2A agent by hand (AGE-2129): the "Add Custom Extension"
/// group promised one, and the Agents page sends people there for it, but
/// only an MCP server could be added. Enabled at once, and its agent card
/// fetched, as when an A2A extension is switched on.
pub fn add_custom_a2a(name: String, url: String, api_key: Option<String>, cx: &mut App) {
    let config = chatty_core::settings::models::a2a_store::A2aAgentConfig {
        name: name.clone(),
        url,
        api_key,
        enabled: true,
        skills: Vec::new(),
        allow_private_network: false,
    };
    let id = format!("a2a-{name}");
    let extensions = cx.global_mut::<ExtensionsModel>();
    extensions.add(InstalledExtension {
        id: id.clone(),
        display_name: name.clone(),
        description: String::new(),
        kind: ExtensionKind::A2aAgent(config.clone()),
        source: ExtensionSource::Custom,
        pricing_model: None,
        enabled: true,
    });
    save_extensions_async(extensions.clone(), cx);
    handle_a2a_probe(id, config, cx);
    emit_rebuild_required(cx);
    cx.refresh_windows();
    info!(agent = %name, "Created custom A2A agent extension");
}

// ── Hive ↔ MCP token sync ──────────────────────────────────────────────────

/// Propagate the Hive JWT token into the "hive" MCP server's `api_key` so
/// that MCP tool calls include the `Authorization: Bearer <token>` header.
///
/// Pass `None` to clear the token (e.g. on logout).
/// If the server is currently enabled and connected, it is reconnected so
/// the new credentials take effect immediately.
fn sync_hive_token_to_mcp(token: Option<String>, cx: &mut App) {
    #[cfg(test)]
    tests::SYNCED_TOKENS.lock().unwrap().push(token.clone());
    // The token goes into the persisted/connect list only, never into
    // ExtensionsModel (which is saved to extensions.json).
    let updated_servers = cx
        .global::<ExtensionsModel>()
        .mcp_server_configs_with_hive_token(token.as_deref());
    let Some(config) = updated_servers.iter().find(|s| s.name == "hive").cloned() else {
        return;
    };
    let was_enabled = config.enabled;

    save_servers_async(updated_servers, cx);

    if was_enabled {
        let service = cx.global::<McpService>().clone();
        let name = config.name.clone();

        cx.spawn(async move |cx| {
                if let Err(e) = service.disconnect_server(&name).await {
                    warn!(server = %name, error = ?e, "Failed to disconnect hive MCP for token update");
                }
                if let Err(e) = service.connect_server(config).await {
                    error!(server = %name, error = ?e, "Failed to reconnect hive MCP with updated token");
                }
                cx.update(|cx| {
                    emit_rebuild_required(cx);
                })
                .map_err(|e| warn!(error = ?e, "Failed to emit rebuild-required after hive token update"))
                .ok();
            })
            .detach();
    }
}

// ── Persistence helpers ────────────────────────────────────────────────────

fn save_extensions_async(model: ExtensionsModel, cx: &mut App) {
    // Unit tests have no repository registry.
    if cfg!(test) {
        return;
    }
    cx.spawn(|_cx: &mut AsyncApp| async move {
        let repo = chatty_core::extensions_repository();
        if let Err(e) = repo.save(model).await {
            error!(error = ?e, "Failed to save extensions");
        }
    })
    .detach();
}

pub(crate) fn save_hive_settings_async(model: HiveSettingsModel, cx: &mut App) {
    // Unit tests have no repository registry; they only observe the sync.
    if cfg!(test) {
        return;
    }
    cx.spawn(|_cx: &mut AsyncApp| async move {
        let repo = chatty_core::hive_settings_repository();
        if let Err(e) = repo.save(model).await {
            error!(error = ?e, "Failed to save Hive settings");
        }
    })
    .detach();
}

/// The MCP server list to write to `mcp_servers.json`: derived from
/// [`ExtensionsModel`], with the stored Hive token injected into the "hive"
/// entry (as that file has always held it). Use this for every save of that
/// file.
pub fn persisted_mcp_servers(cx: &App) -> Vec<McpServerConfig> {
    cx.global::<ExtensionsModel>()
        .mcp_server_configs_with_hive_token(cx.global::<HiveSettingsModel>().token.as_deref())
}

fn save_servers_async(servers: Vec<McpServerConfig>, cx: &mut App) {
    #[cfg(test)]
    tests::SAVED_MCP_LISTS.lock().unwrap().push(servers.clone());
    // Unit tests have no repository registry; they only observe the list.
    if cfg!(test) {
        return;
    }
    cx.spawn(|_cx: &mut AsyncApp| async move {
        let repo = chatty_core::mcp_repository();
        if let Err(e) = repo.save_all(servers).await {
            error!(error = ?e, "Failed to save MCP servers after token sync");
        }
    })
    .detach();
}

fn emit_rebuild_required(cx: &mut App) {
    AgentConfigNotifier::request_rebuild(cx);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    pub(super) static SYNCED_TOKENS: Mutex<Vec<Option<String>>> = Mutex::new(Vec::new());
    pub(super) static CONNECTED_CONFIGS: Mutex<Vec<McpServerConfig>> = Mutex::new(Vec::new());
    pub(super) static SAVED_MCP_LISTS: Mutex<Vec<Vec<McpServerConfig>>> = Mutex::new(Vec::new());

    fn mcp_ext(name: &str) -> InstalledExtension {
        InstalledExtension {
            id: format!("mcp-{name}"),
            display_name: name.to_string(),
            description: String::new(),
            kind: ExtensionKind::McpServer(McpServerConfig {
                name: name.to_string(),
                url: "http://127.0.0.1:9/mcp".to_string(),
                api_key: None,
                enabled: true,
                is_module: false,
            }),
            source: ExtensionSource::Custom,
            pricing_model: None,
            enabled: true,
        }
    }

    fn other_ext(id: &str, kind: ExtensionKind) -> InstalledExtension {
        InstalledExtension {
            id: id.to_string(),
            display_name: id.to_string(),
            description: String::new(),
            kind,
            source: ExtensionSource::Custom,
            pricing_model: None,
            enabled: true,
        }
    }

    fn a2a_kind(name: &str) -> ExtensionKind {
        ExtensionKind::A2aAgent(chatty_core::settings::models::a2a_store::A2aAgentConfig {
            name: name.to_string(),
            url: "http://127.0.0.1:9".to_string(),
            api_key: None,
            enabled: true,
            skills: Vec::new(),
            allow_private_network: false,
        })
    }

    fn set_globals(extensions: Vec<InstalledExtension>, cx: &mut App) {
        let mut model = ExtensionsModel::default();
        for ext in extensions {
            model.add(ext);
        }
        cx.set_global(model);
        cx.set_global(HiveSettingsModel::default());
        cx.set_global(MarketplaceState::default());
        cx.set_global(ModuleSettingsModel::default());
        cx.set_global(crate::settings::models::DiscoveredModulesModel::default());
        cx.set_global(McpService::new());
    }

    /// Lists saved since `from` (other tests in this module save in parallel,
    /// so each test uses its own server names).
    fn saved_since(from: usize) -> Vec<Vec<McpServerConfig>> {
        SAVED_MCP_LISTS.lock().unwrap()[from..].to_vec()
    }

    fn saved_len() -> usize {
        SAVED_MCP_LISTS.lock().unwrap().len()
    }

    /// The desktop polls its tasks inside a Tokio runtime (`main`); the
    /// tasks these controllers spawn (module rescan, MCP connect) need one.
    fn tokio_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Runtime::new().expect("failed to create a Tokio runtime")
    }

    #[gpui::test]
    async fn removing_an_mcp_server_drops_it_from_mcp_servers_json(cx: &mut gpui::TestAppContext) {
        use crate::settings::models::{AgentConfigEvent, GlobalAgentConfigNotifier};
        use gpui::AppContext as _;
        let runtime = tokio_runtime();
        let _guard = runtime.enter();
        let rebuilds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let from = saved_len();
        let notifier = cx.update(|cx| {
            set_globals(vec![mcp_ext("demo"), mcp_ext("demo-sibling")], cx);
            let notifier = cx.new(|_| AgentConfigNotifier::new());
            cx.set_global(GlobalAgentConfigNotifier::new(notifier.downgrade()));
            let counter = rebuilds.clone();
            cx.subscribe(&notifier, move |_, event: &AgentConfigEvent, _| {
                if matches!(event, AgentConfigEvent::RebuildRequired) {
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            })
            .detach();
            uninstall_extension("mcp-demo".to_string(), cx);
            assert!(cx.global::<ExtensionsModel>().find("mcp-demo").is_none());
            notifier
        });
        cx.run_until_parked();

        let lists = saved_since(from);
        let ours: Vec<_> = lists
            .iter()
            .filter(|l| l.iter().any(|s| s.name == "demo-sibling"))
            .collect();
        assert!(!ours.is_empty(), "no mcp_servers.json save after Remove");
        assert!(
            ours.iter().all(|l| l.iter().all(|s| s.name != "demo")),
            "removed server still in the saved list: {ours:?}"
        );
        // The disconnect task ran to its end: it asks for the rebuild last.
        assert!(rebuilds.load(std::sync::atomic::Ordering::SeqCst) >= 1);
        drop(notifier);
    }

    #[gpui::test]
    async fn removing_a_non_mcp_extension_does_not_write_mcp_servers_json(
        cx: &mut gpui::TestAppContext,
    ) {
        let runtime = tokio_runtime();
        let _guard = runtime.enter();
        let from = saved_len();
        cx.update(|cx| {
            set_globals(
                vec![
                    mcp_ext("marker-remove-other"),
                    other_ext("a2a-remove-agent", a2a_kind("remove-agent")),
                ],
                cx,
            );
            uninstall_extension("a2a-remove-agent".to_string(), cx);
            assert!(
                cx.global::<ExtensionsModel>()
                    .find("a2a-remove-agent")
                    .is_none()
            );
        });
        cx.run_until_parked();
        assert!(
            saved_since(from)
                .iter()
                .all(|l| l.iter().all(|s| s.name != "marker-remove-other")),
            "removing an A2A agent wrote mcp_servers.json"
        );
    }

    #[gpui::test]
    async fn toggling_an_mcp_server_saves_its_enabled_flag(cx: &mut gpui::TestAppContext) {
        let runtime = tokio_runtime();
        let _guard = runtime.enter();
        let enabled_in_saves = |from: usize| -> Vec<bool> {
            saved_since(from)
                .iter()
                .flat_map(|l| l.iter().filter(|s| s.name == "toggle-demo").cloned())
                .map(|s| s.enabled)
                .collect()
        };
        let from = saved_len();
        cx.update(|cx| {
            set_globals(vec![mcp_ext("toggle-demo")], cx);
            toggle_extension("mcp-toggle-demo".to_string(), cx);
        });
        assert_eq!(enabled_in_saves(from), vec![false]);

        let from = saved_len();
        cx.update(|cx| toggle_extension("mcp-toggle-demo".to_string(), cx));
        assert_eq!(enabled_in_saves(from), vec![true]);
        // Let the connect attempt (to a closed local port) end while the
        // runtime is still alive, or it is polled after the runtime is gone.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            cx.run_until_parked();
            // The first toggle's disconnect task may still reset the status
            // to `NotRequired`; wait for the connect's own outcome.
            let settled = cx.update(|cx| {
                matches!(
                    cx.global::<ExtensionsModel>()
                        .mcp_auth_status("toggle-demo"),
                    Some(
                        McpAuthStatus::Failed(_)
                            | McpAuthStatus::NeedsAuth
                            | McpAuthStatus::Authenticated
                    )
                )
            });
            if settled || std::time::Instant::now() > deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// Let a connect attempt (to a closed local port) end while the runtime
    /// is still alive.
    fn wait_for_connect(cx: &mut gpui::TestAppContext, name: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            cx.run_until_parked();
            let settled = cx.update(|cx| {
                matches!(
                    cx.global::<ExtensionsModel>().mcp_auth_status(name),
                    Some(
                        McpAuthStatus::Failed(_)
                            | McpAuthStatus::NeedsAuth
                            | McpAuthStatus::Authenticated
                    )
                )
            });
            if settled || std::time::Instant::now() > deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    fn hive_ext(enabled: bool) -> InstalledExtension {
        let mut ext = mcp_ext("hive");
        ext.id = "mcp-hive".to_string();
        ext.enabled = enabled;
        ext
    }

    fn connected_with(token: &str) -> bool {
        CONNECTED_CONFIGS
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.name == "hive" && c.api_key.as_deref() == Some(token))
    }

    #[gpui::test]
    async fn enabling_hive_mcp_connects_with_the_hive_token(cx: &mut gpui::TestAppContext) {
        let runtime = tokio_runtime();
        let _guard = runtime.enter();
        cx.update(|cx| {
            set_globals(vec![hive_ext(false)], cx);
            cx.global_mut::<HiveSettingsModel>().token = Some("tok-toggle".to_string());
            toggle_extension("mcp-hive".to_string(), cx);
        });
        assert!(connected_with("tok-toggle"));
        wait_for_connect(cx, "hive");
    }

    #[gpui::test]
    async fn signing_in_to_hive_mcp_connects_with_the_hive_token(cx: &mut gpui::TestAppContext) {
        let runtime = tokio_runtime();
        let _guard = runtime.enter();
        cx.update(|cx| {
            set_globals(vec![hive_ext(true)], cx);
            cx.global_mut::<HiveSettingsModel>().token = Some("tok-signin".to_string());
            sign_in_mcp("mcp-hive".to_string(), cx);
        });
        assert!(connected_with("tok-signin"));
        wait_for_connect(cx, "hive");
    }

    #[gpui::test]
    async fn toggling_a_non_mcp_extension_does_not_write_mcp_servers_json(
        cx: &mut gpui::TestAppContext,
    ) {
        let runtime = tokio_runtime();
        let _guard = runtime.enter();
        let from = saved_len();
        cx.update(|cx| {
            set_globals(
                vec![
                    mcp_ext("marker-toggle-other"),
                    other_ext("wasm-toggle-module", ExtensionKind::WasmModule),
                    other_ext("a2a-toggle-agent", a2a_kind("toggle-agent")),
                ],
                cx,
            );
            toggle_extension("wasm-toggle-module".to_string(), cx);
            toggle_extension("a2a-toggle-agent".to_string(), cx);
        });
        cx.run_until_parked();
        assert!(
            saved_since(from)
                .iter()
                .all(|l| l.iter().all(|s| s.name != "marker-toggle-other")),
            "toggling a non-MCP extension wrote mcp_servers.json"
        );
    }

    #[gpui::test]
    fn refreshed_session_token_is_synced_to_hive_mcp(cx: &mut gpui::TestAppContext) {
        let pair: TokenPair = serde_json::from_value(serde_json::json!({
            "token": "fresh-token",
            "refresh_token": "fresh-refresh",
            "expires_at": "2030-01-01T00:00:00Z",
        }))
        .unwrap();
        cx.update(|cx| {
            cx.set_global(HiveSettingsModel::default());
            cx.set_global(ExtensionsModel::default());
            apply_session_state(SessionState::SignedIn(pair), cx);
        });
        // Other tests in this module sync tokens too, in parallel.
        assert!(
            SYNCED_TOKENS
                .lock()
                .unwrap()
                .contains(&Some("fresh-token".to_string()))
        );
    }

    /// A revoked or ended sign-in forgets this device's id: the next sign-in
    /// is a new login session, and the old id must not be pushed under.
    #[gpui::test]
    fn an_ended_sign_in_forgets_this_devices_id(cx: &mut gpui::TestAppContext) {
        use chatty_core::session::ConversationsStore;
        cx.update(|cx| {
            cx.set_global(HiveSettingsModel::default());
            cx.set_global(ExtensionsModel::default());
            cx.set_global(MarketplaceState::default());
            let mut store = ConversationsStore::new();
            store.set_this_device(Some("session-1".into()));
            cx.set_global(store);

            apply_session_state(SessionState::Revoked, cx);
            assert_eq!(cx.global::<ConversationsStore>().this_device(), None);

            cx.global_mut::<ConversationsStore>()
                .set_this_device(Some("session-2".into()));
            logout(cx);
            assert_eq!(cx.global::<ConversationsStore>().this_device(), None);
        });
    }
}
