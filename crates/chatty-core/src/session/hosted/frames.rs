use super::*;

/// One frame off a hosted turn's wire (HX-2).
///
/// Most are a [`SessionEvent`]; the rest are the server's own, which a client
/// that only knew session events used to turn into an error.
///
/// `Debug` shows a [`BrokerInput`](Self::BrokerInput)'s nonce as
/// `<redacted>`, so a frame can be logged as it is.
#[derive(Clone)]
pub enum HostedFrame {
    Session(SessionEvent),
    /// First frame of a re-attach: when the turn started and how many of its
    /// earliest frames the server's attach buffer no longer holds.
    Attached {
        started_at_ms: u64,
        dropped: u64,
    },
    /// An approval or question the root must answer, with the `nonce` its
    /// answer has to carry.
    BrokerInput {
        id: String,
        nonce: String,
        request: BrokerRequest,
    },
    /// The input `id` was answered (here or elsewhere) or withdrawn.
    BrokerInputSettled {
        id: String,
        outcome: InputOutcome,
    },
    ConnectorNeedsSignIn {
        connector: String,
    },
    /// Never on the wire: this client's answer to input `id` was refused as
    /// stale (`409`) — it was settled already, here or elsewhere.
    InputStale {
        id: String,
    },
    /// The server could not serialize an event; its message.
    StreamError(String),
    /// A frame name this build does not know. Skipped, never an error.
    Unknown(String),
}

impl std::fmt::Debug for HostedFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Session(event) => f.debug_tuple("Session").field(event).finish(),
            Self::Attached {
                started_at_ms,
                dropped,
            } => f
                .debug_struct("Attached")
                .field("started_at_ms", started_at_ms)
                .field("dropped", dropped)
                .finish(),
            Self::BrokerInput { id, request, .. } => f
                .debug_struct("BrokerInput")
                .field("id", id)
                .field("nonce", &REDACTED)
                .field("request", request)
                .finish(),
            Self::BrokerInputSettled { id, outcome } => f
                .debug_struct("BrokerInputSettled")
                .field("id", id)
                .field("outcome", outcome)
                .finish(),
            Self::ConnectorNeedsSignIn { connector } => f
                .debug_struct("ConnectorNeedsSignIn")
                .field("connector", connector)
                .finish(),
            Self::InputStale { id } => f.debug_struct("InputStale").field("id", id).finish(),
            Self::StreamError(message) => f.debug_tuple("StreamError").field(message).finish(),
            Self::Unknown(name) => f.debug_tuple("Unknown").field(name).finish(),
        }
    }
}

/// `409 {"error":"held_elsewhere","message":…}`: another device holds the
/// conversation. The message is written for the user and is shown as is.
pub(super) fn held_elsewhere_message(status: reqwest::StatusCode, body: &str) -> Option<String> {
    if status != reqwest::StatusCode::CONFLICT {
        return None;
    }
    let body: serde_json::Value = serde_json::from_str(body).ok()?;
    if body.get("error")?.as_str()? != "held_elsewhere" {
        return None;
    }
    body.get("message")?.as_str().map(str::to_string)
}

/// What a [`HostedFrame::BrokerInput`] asks. The live frames carry the request
/// untagged (the frame name says which), so the kind is chosen at decode.
#[derive(Debug, Clone, PartialEq)]
pub enum BrokerRequest {
    Approval(ApprovalRequest),
    Question(AskRequest),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputOutcome {
    Approved,
    Denied,
    Answered,
    Withdrawn,
    /// An outcome this build does not know (a newer server's): the input is
    /// settled all the same.
    #[serde(other)]
    Unknown,
}

/// One `event:`/`data:` frame off the wire.
///
/// `Err` is a frame of a known kind that does not decode. A name this build
/// does not know, carrying well-formed JSON, is [`HostedFrame::Unknown`].
pub(super) fn decode_frame(name: &str, data: &str) -> std::result::Result<HostedFrame, String> {
    use serde::Deserialize;
    use serde::de::DeserializeOwned;

    fn parse<T: DeserializeOwned>(name: &str, data: &str) -> std::result::Result<T, String> {
        serde_json::from_str(data)
            .map_err(|error| format!("could not decode a {name} event: {error}"))
    }
    #[derive(Deserialize)]
    struct Attached {
        started_at_ms: u64,
        dropped: u64,
    }
    #[derive(Deserialize)]
    struct Input<R> {
        id: String,
        nonce: String,
        request: R,
    }
    #[derive(Deserialize)]
    struct Settled {
        id: String,
        outcome: InputOutcome,
    }
    #[derive(Deserialize)]
    struct Connector {
        connector: String,
    }

    Ok(match name {
        "stream_error" => HostedFrame::StreamError(
            serde_json::from_str::<serde_json::Value>(data)
                .ok()
                .and_then(|value| value.get("message")?.as_str().map(str::to_string))
                .unwrap_or_else(|| "the server could not serialize an event".to_string()),
        ),
        "turn_attached" => {
            let a: Attached = parse(name, data)?;
            HostedFrame::Attached {
                started_at_ms: a.started_at_ms,
                dropped: a.dropped,
            }
        }
        "broker_approval" => {
            let i: Input<ApprovalRequest> = parse(name, data)?;
            HostedFrame::BrokerInput {
                id: i.id,
                nonce: i.nonce,
                request: BrokerRequest::Approval(i.request),
            }
        }
        "broker_question" => {
            let i: Input<AskRequest> = parse(name, data)?;
            HostedFrame::BrokerInput {
                id: i.id,
                nonce: i.nonce,
                request: BrokerRequest::Question(i.request),
            }
        }
        "broker_input_settled" => {
            let s: Settled = parse(name, data)?;
            HostedFrame::BrokerInputSettled {
                id: s.id,
                outcome: s.outcome,
            }
        }
        "connector_needs_sign_in" => {
            let c: Connector = parse(name, data)?;
            HostedFrame::ConnectorNeedsSignIn {
                connector: c.connector,
            }
        }
        _ => match serde_json::from_str::<SessionEvent>(data) {
            Ok(event) => HostedFrame::Session(event),
            // Well-formed JSON that is no session event is a frame from a
            // newer server; garbage is still reported.
            Err(_) if serde_json::from_str::<serde_json::Value>(data).is_ok() => {
                HostedFrame::Unknown(name.to_string())
            }
            Err(error) => return Err(format!("could not decode a {name} event: {error}")),
        },
    })
}

/// An incremental SSE parser: bytes in, complete `(event, data)` pairs out.
///
/// Only the two fields the server sends are recognised. Frames are separated
/// by a blank line and a `data:` field may repeat, which is why this
/// accumulates rather than reading one line at a time.
///
/// Bytes are buffered and only complete lines are decoded, so a multi-byte
/// character split across two chunks arrives intact.
///
/// One line, and one frame's data, may be at most `max_bytes`
/// ([`MAX_SSE_FRAME_BYTES`]); past it [`push`](Self::push) fails with
/// [`SseTooLarge`], so a stream that never sends a newline cannot grow memory
/// without end (AGE-2156).
pub(super) struct SseFrames {
    buffer: Vec<u8>,
    event: Option<String>,
    data: Vec<String>,
    /// The bytes of `data`, joined.
    data_len: usize,
    max_bytes: usize,
}

/// The most one SSE line, or one frame's data, may be (AGE-2156). A frame is
/// one session event as JSON, usually one `data:` line; the largest is a
/// tool result, which is far smaller than this.
pub(super) const MAX_SSE_FRAME_BYTES: usize = 32 * 1024 * 1024;

/// An SSE line or frame went past [`SseFrames`]' limit, in bytes.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "the server sent an event larger than {}, the most this app reads",
    crate::services::hive_sync::limit_text(*.0)
)]
pub(super) struct SseTooLarge(pub(super) usize);

impl Default for SseFrames {
    fn default() -> Self {
        Self::with_max_bytes(MAX_SSE_FRAME_BYTES)
    }
}

impl SseFrames {
    pub(super) fn with_max_bytes(max_bytes: usize) -> Self {
        Self {
            buffer: Vec::new(),
            event: None,
            data: Vec::new(),
            data_len: 0,
            max_bytes,
        }
    }

    pub(super) fn push(&mut self, chunk: &[u8]) -> Result<Vec<(String, String)>, SseTooLarge> {
        self.buffer.extend_from_slice(chunk);
        let mut out = Vec::new();

        while let Some(newline) = self.buffer.iter().position(|&b| b == b'\n') {
            if newline > self.max_bytes {
                return Err(SseTooLarge(self.max_bytes));
            }
            let raw: Vec<u8> = self.buffer.drain(..=newline).collect();
            let line = String::from_utf8_lossy(&raw[..newline]);
            let line = line.trim_end_matches('\r');

            if line.is_empty() {
                if let Some(event) = self.event.take()
                    && !self.data.is_empty()
                {
                    out.push((event, self.data.join("\n")));
                }
                self.data.clear();
                self.data_len = 0;
            } else if let Some(value) = line.strip_prefix("event:") {
                self.event = Some(value.trim().to_string());
            } else if let Some(value) = line.strip_prefix("data:") {
                let value = value.strip_prefix(' ').unwrap_or(value);
                // The joining newline counts too.
                self.data_len += value.len() + usize::from(!self.data.is_empty());
                if self.data_len > self.max_bytes {
                    return Err(SseTooLarge(self.max_bytes));
                }
                self.data.push(value.to_string());
            }
            // `:` comments and any other field are ignored, per the SSE spec.
        }
        // What is left is a line still waiting for its newline.
        if self.buffer.len() > self.max_bytes {
            return Err(SseTooLarge(self.max_bytes));
        }
        Ok(out)
    }
}
