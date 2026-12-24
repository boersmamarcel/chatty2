use super::*;

/// The one way the edge's HTTP client is built.
pub(super) fn edge_http(
    lookup: Arc<dyn HostLookup>,
    policy: AddressPolicy,
    timeouts: impl FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
) -> reqwest::Client {
    timeouts(reqwest::Client::builder())
        .user_agent(crate::services::http_client::USER_AGENT)
        .redirect(reqwest::redirect::Policy::none())
        // A proxy would resolve the target itself, out of the guard's sight.
        .no_proxy()
        .dns_resolver(Arc::new(GuardedResolver::new(lookup, policy)))
        .build()
        .expect("Failed to initialize HTTP client (TLS backend error)")
}

pub(super) fn delegation_timeouts(
    read: Duration,
) -> impl FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    move |builder| {
        builder
            .connect_timeout(DELEGATION_CONNECT_TIMEOUT)
            .read_timeout(read)
    }
}

/// Refuse a URL the edge must not call before anything is sent: plain HTTP
/// off the local network (AGE-756, unchanged) and an IP literal the
/// [`a2a_peer`] policy refuses (a literal never reaches the resolver).
pub(super) fn ensure_callable(url: &str) -> Result<()> {
    hive_client::ensure_secure_url(url).map_err(|e| anyhow::anyhow!(e))?;
    check_a2a_url_without_lookup(url).map_err(|e| anyhow::anyhow!(e))
}

/// Attach the agent's own credential, and nothing else.
pub(super) fn authorized(
    req: reqwest::RequestBuilder,
    config: &A2aAgentConfig,
) -> reqwest::RequestBuilder {
    match config.api_key.as_deref().filter(|k| !k.is_empty()) {
        Some(key) => req.bearer_auth(key),
        None => req,
    }
}

/// Send `req` and accept only a direct success: a redirect is an error,
/// never followed, so neither the request nor the credential goes anywhere
/// but the configured agent.
pub(super) async fn send_checked(
    req: reqwest::RequestBuilder,
    url: &str,
    operation: &str,
) -> Result<reqwest::Response> {
    let resp = req
        .send()
        .await
        .with_context(|| format!("Failed to reach A2A agent at {}", url))?;
    let status = resp.status();
    if status.is_redirection() {
        let location = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("nowhere");
        bail!(
            "A2A {operation} to {url} was redirected ({status}) to {location}; \
             A2A requests do not follow redirects"
        );
    }
    if !status.is_success() {
        bail!("{}", detailed_http_error(operation, resp).await);
    }
    Ok(resp)
}

/// Read a whole response body, refusing one larger than `max` bytes.
async fn read_capped(resp: reqwest::Response, max: usize, what: &str) -> Result<Vec<u8>> {
    use hive_client::net::{CappedReadError, Overflow};

    match hive_client::net::read_capped(resp.bytes_stream(), max, Overflow::Error, |_| {}).await {
        Ok(body) => Ok(body.bytes),
        Err(CappedReadError::Overflow) => {
            bail!("the A2A {what} exceeds the {max}-byte cap; refusing it")
        }
        Err(CappedReadError::Stream(e)) => {
            Err(anyhow::Error::new(e).context(format!("Failed to read the A2A {what}")))
        }
    }
}

pub(super) async fn read_json_capped(
    resp: reqwest::Response,
    max: usize,
    what: &str,
) -> Result<Value> {
    let body = read_capped(resp, max, what).await?;
    serde_json::from_slice(&body).with_context(|| format!("Failed to parse the A2A {what} as JSON"))
}

async fn detailed_http_error(operation: &str, mut resp: reqwest::Response) -> String {
    let status = resp.status();
    let mut prefix = Vec::new();
    while prefix.len() < ERROR_BODY_BYTES
        && let Ok(Some(chunk)) = resp.chunk().await
    {
        prefix.extend_from_slice(&chunk);
    }
    prefix.truncate(ERROR_BODY_BYTES);
    let body = String::from_utf8_lossy(&prefix);
    let body = body.trim();

    let mismatch_hint = if status == reqwest::StatusCode::UNPROCESSABLE_ENTITY
        && (body.contains("missing field `task`")
            || body.contains("missing field `taskId`")
            || body.contains("Failed to deserialize"))
    {
        " (runner likely still uses the old non-JSON-RPC A2A handler; rebuild/restart hive-runner)"
    } else {
        ""
    };

    if body.is_empty() {
        format!(
            "A2A {} failed with status {}{}",
            operation, status, mismatch_hint
        )
    } else {
        format!(
            "A2A {} failed with status {}: {}{}",
            operation, status, body, mismatch_hint
        )
    }
}

/// What a finished `message/send` task amounts to: its text, or an error
/// carrying why it failed.
///
/// A task that failed used to come back as `Ok("")` — the state was never
/// read, so every failure reached the caller as an empty success. That is
/// silence in place of a reason, and under AGE-321 it is specifically the
/// reason a worker's unanswerable question would never be seen: the broker
/// puts the question in the failure's message, and this is what carries it
/// out.
pub(super) fn task_outcome(value: &Value) -> Result<String> {
    let state = value
        .pointer("/result/status/state")
        .and_then(|v| v.as_str())
        .unwrap_or_default();

    if matches!(state, "failed" | "canceled" | "rejected") {
        let reason = value
            .pointer("/result/status/message/parts")
            .map(parts_text)
            .unwrap_or_default();
        let reason = Some(reason.trim())
            .filter(|text| !text.is_empty())
            .unwrap_or("the agent gave no reason");
        bail!("the agent's task {state}: {reason}");
    }

    let text = value.get("result").map(artifacts_text).unwrap_or_default();
    if !text.is_empty() {
        return Ok(text);
    }
    Ok(value
        .pointer("/result/artifacts/0/parts/0")
        .and_then(|v| v.as_str())
        .or_else(|| value.pointer("/result/output").and_then(|v| v.as_str()))
        .or_else(|| value.pointer("/result").and_then(|v| v.as_str()))
        .unwrap_or("")
        .to_string())
}

/// The `text` of every part that has one, in order, joined without a separator.
pub(super) fn parts_text(parts: &Value) -> String {
    parts
        .as_array()
        .map(|parts| {
            parts
                .iter()
                .filter_map(|part| part.get("text").and_then(|t| t.as_str()))
                .collect::<String>()
        })
        .unwrap_or_default()
}

/// The text of each artifact of a task result, the non-empty ones joined by a
/// newline.
pub(super) fn artifacts_text(result: &Value) -> String {
    result
        .get("artifacts")
        .and_then(|a| a.as_array())
        .map(|artifacts| {
            artifacts
                .iter()
                .filter_map(|artifact| artifact.get("parts").map(parts_text))
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}
