use super::*;

/// Where a user signs in to a connector the cloud run needs (HX-11): the
/// Hive settings page. `None` unless `hive_url` is `http(s)`, since this is
/// opened through the system's opener.
pub fn connector_settings_url(hive_url: &str) -> Option<String> {
    let base = hive_url.trim().trim_end_matches('/');
    let lower = base.to_ascii_lowercase();
    (lower.starts_with("https://") || lower.starts_with("http://"))
        .then(|| format!("{base}/settings/connectors"))
}

/// What a 401 from a `chatty-server` means to the user: the server checks
/// the Hive sign-in, and this process has none it would accept.
pub const SIGN_IN_TO_HIVE: &str = "The server needs you signed in to Hive (Settings → Extensions → \
     Hive, against the registry this server uses). Sign in, then try again.";

/// Send one request to a `chatty-server` as the user signed in to `auth`.
///
/// Every hosted request goes through here, so none can forget the bearer.
/// The URL must be `https://`, or `http://` to a loopback or private-LAN
/// address ([`hive_client::ensure_secure_url`]): the request carries the
/// user's Hive token and the conversation's history, and neither may cross
/// a network in clear text. The 401 retry with a refreshed token is
/// [`hive_client::send_authed`]'s, shared with the registry client, so a
/// hosted turn and a registry call never race each other into the
/// registry's refresh-token reuse detection.
pub(crate) async fn send_to_server(
    auth: Option<&HiveSession>,
    url: &str,
    build: impl Fn() -> reqwest::RequestBuilder,
) -> Result<reqwest::Response> {
    hive_client::ensure_secure_url(url).map_err(anyhow::Error::msg)?;
    hive_client::send_authed(auth, build)
        .await
        .with_context(|| format!("could not reach the server at {url}"))
}

/// The `tracing` target of every Hive sync, push, hand-off, reattach and
/// file-transfer failure line, so `RUST_LOG=chatty::hive=debug` (or one
/// grep for a `remote_id`) follows a conversation across all of them.
pub const LOG_TARGET: &str = "chatty::hive";

/// The `error` code of a Hive JSON error body (`{"error": "held_elsewhere",
/// "message": …}`), for a log line. Only the code: the message can quote
/// user content. `None` when the body is not such an object or the code is
/// not a short identifier.
pub fn error_code(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let code = value.get("error")?.as_str()?;
    (!code.is_empty()
        && code.len() <= 64
        && code
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'))
    .then(|| code.to_string())
}

/// Read a refused response's body once and log one line for it: the request
/// path (it names the conversation, `/api/conversations/<remote id>/…`), the
/// status and the server's error code — never the body itself. Returns the
/// status and the body for the caller to map.
pub(crate) async fn refused_body(
    what: &str,
    url: &str,
    response: reqwest::Response,
) -> (reqwest::StatusCode, String) {
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    let request = reqwest::Url::parse(url)
        .map(|url| url.path().to_string())
        .unwrap_or_default();
    tracing::warn!(
        target: LOG_TARGET,
        request,
        status = status.as_u16(),
        error_code = error_code(&body).as_deref(),
        "The server refused {what}"
    );
    (status, body)
}

/// Log a refused hosted request (any non-2xx answer) with the conversation's
/// remote id, the status and the server's error code, reading the body for
/// the code only.
pub(super) async fn log_refused(what: &str, remote_id: &str, response: reqwest::Response) {
    let status = response.status().as_u16();
    let body = response.text().await.unwrap_or_default();
    tracing::warn!(
        target: LOG_TARGET,
        remote_id,
        status,
        error_code = error_code(&body).as_deref(),
        "The server refused {what}"
    );
}
