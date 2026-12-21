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
        let text = artifact_text(artifact);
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
        let mut state = status
            .get("state")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string();
        let mut message = status
            .get("message")
            .map(artifact_text)
            .filter(|text| !text.is_empty());
        let mut is_final = is_final;
        // The caller knows `failed` and `completed`. A task the agent
        // refused or that was canceled ended without an answer: report it
        // as a failure that names the real state.
        if matches!(state.as_str(), "rejected" | "canceled") {
            let reason = message
                .as_deref()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .unwrap_or("the agent gave no reason");
            message = Some(format!("the agent's task {state}: {reason}"));
            state = "failed".to_string();
            is_final = true;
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

/// The text of an artifact: all its text parts, in order, without a
/// separator. A part that is itself a string counts as text; any other part
/// (a file, data) is skipped and counted in the log.
pub(super) fn artifact_text(artifact: &Value) -> String {
    let Some(parts) = artifact.get("parts").and_then(|v| v.as_array()) else {
        return String::new();
    };
    let mut text = String::new();
    let mut skipped = 0usize;
    for part in parts {
        match part
            .get("text")
            .and_then(|v| v.as_str())
            .or_else(|| part.as_str())
        {
            Some(piece) => text.push_str(piece),
            None => skipped += 1,
        }
    }
    if skipped > 0 {
        debug!(skipped, "A2A artifact has parts that are not text; skipped");
    }
    text
}

/// The bytes of an SSE stream, cut into events at blank lines (`\n\n` or
/// `\r\n\r\n`, also when split over network pieces). Bytes become text only
/// once an event is complete, so a character split over two pieces survives.
/// Each search goes on where the last one ended.
#[derive(Default)]
pub(super) struct EventBuffer {
    bytes: Vec<u8>,
    scanned: usize,
}

impl EventBuffer {
    pub(super) fn push(&mut self, piece: &[u8]) {
        self.bytes.extend_from_slice(piece);
    }

    /// Bytes held that do not yet make a complete event.
    pub(super) fn pending(&self) -> usize {
        self.bytes.len()
    }

    /// The next complete event, without its terminating blank line.
    pub(super) fn next_event(&mut self) -> Option<Vec<u8>> {
        let mut i = self.scanned;
        while i < self.bytes.len() {
            if self.bytes[i] == b'\n' {
                let sep = match (self.bytes.get(i + 1), self.bytes.get(i + 2)) {
                    (Some(b'\n'), _) => Some(2),
                    (Some(b'\r'), Some(b'\n')) => Some(3),
                    (Some(b'\r'), None) | (None, _) => {
                        // Not decidable yet: look here again with more bytes.
                        self.scanned = i;
                        return None;
                    }
                    _ => None,
                };
                if let Some(sep) = sep {
                    let mut event: Vec<u8> = self.bytes.drain(..i + sep).collect();
                    event.truncate(i);
                    // The `\r` of a `\r\n` that ended the event's last line.
                    if event.last() == Some(&b'\r') {
                        event.pop();
                    }
                    self.scanned = 0;
                    return Some(event);
                }
            }
            i += 1;
        }
        self.scanned = i;
        None
    }

    /// Whatever is left when the stream ends.
    pub(super) fn into_rest(self) -> Vec<u8> {
        self.bytes
    }
}

/// An event's bytes as text, line ends normalised to `\n`.
pub(super) fn event_text(raw: &[u8]) -> String {
    String::from_utf8_lossy(raw).replace("\r\n", "\n")
}
