use super::http::parts_text;
use super::*;

// ---------------------------------------------------------------------------
// SSE parsing helper
// ---------------------------------------------------------------------------

/// Parse a single SSE event block into an [`A2aStreamEvent`].
///
/// An SSE event block looks like:
/// ```text
/// data: {"jsonrpc":"2.0","id":1,"result":{"id":"task-123","status":{"state":"working"},"final":false}}
/// ```
pub(super) fn parse_sse_event(block: &str) -> Option<A2aStreamEvent> {
    let json = sse_json(block)?;
    parse_sse_json(&json)
}

/// The JSON-RPC error `message` of an SSE block that carries an `error` and
/// no `result`; `None` for any other block.
pub(super) fn parse_sse_error(block: &str) -> Option<String> {
    let json = sse_json(block)?;
    if json.get("result").is_some() {
        return None;
    }
    let err = json.get("error")?;
    Some(
        err.get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown error")
            .to_string(),
    )
}

fn sse_json(block: &str) -> Option<Value> {
    // Extract the `data:` line(s).
    let data: String = block
        .lines()
        .filter_map(|line| {
            line.strip_prefix("data:")
                .or_else(|| line.strip_prefix("data: "))
        })
        .collect::<Vec<_>>()
        .join("\n");

    if data.is_empty() {
        return None;
    }

    serde_json::from_str(&data).ok()
}

fn parse_sse_json(json: &Value) -> Option<A2aStreamEvent> {
    let result = json.get("result")?;
    let task_id = result
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();
    let is_final = result
        .get("final")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    // Artifact update?
    if let Some(artifact) = result.get("artifact") {
        let text = artifact.get("parts").map(parts_text).unwrap_or_default();
        let last_chunk = artifact
            .get("lastChunk")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        return Some(A2aStreamEvent::ArtifactUpdate {
            task_id,
            text,
            last_chunk,
        });
    }

    // Status update?
    if let Some(status) = result.get("status") {
        let state = status
            .get("state")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string();
        let message = status
            .pointer("/message/parts")
            .map(parts_text)
            .filter(|s| !s.is_empty());
        if matches!(state.as_str(), "rejected" | "canceled") {
            let reason = message
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("the agent gave no reason");
            return Some(A2aStreamEvent::StatusUpdate {
                task_id,
                message: Some(format!("the agent's task {state}: {reason}")),
                state: "failed".to_string(),
                is_final: true,
                metadata: status.get("metadata").cloned(),
            });
        }
        let metadata = status.get("metadata").cloned();
        return Some(A2aStreamEvent::StatusUpdate {
            task_id,
            state,
            is_final,
            message,
            metadata,
        });
    }

    None
}
