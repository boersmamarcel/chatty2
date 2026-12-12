use super::*;

/// The key under a status's `metadata` that carries what an
/// `input-required` task is waiting for, and under an answering message's
/// `metadata` that carries the answers. The broker's spelling
/// (`chatty_protocol_gateway::handlers`), repeated here because this crate
/// is below the gateway.
pub const CLARIFICATION_METADATA_KEY: &str = "clarification";

/// What an A2A peer's task parked in `input-required` is waiting for: its
/// questions, with the request id its answer must name.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct A2aClarificationRequest {
    pub id: String,
    pub questions: Vec<ClarifyingQuestion>,
}

impl A2aClarificationRequest {
    /// The request behind an `input-required` status, if the status carries
    /// one. A parked task without it — an approval, say — cannot be answered
    /// from here.
    pub fn from_status_metadata(metadata: Option<&Value>) -> Option<Self> {
        let value = metadata?.get(CLARIFICATION_METADATA_KEY)?.clone();
        serde_json::from_value(value).ok()
    }
}

/// The key under a terminal status's `metadata` that carries the worker's
/// token usage, as the broker's worker mapper writes it
/// (`chatty_protocol_gateway::worker::mapper`). A2A has no notion of usage;
/// this is the one place it rides (ADR-0011).
pub const USAGE_METADATA_KEY: &str = "usage";

/// `metadata.usage` for a terminal status, as the wire carries it
/// ([`WireUsage`]): the four token totals, and `lines`, one per agent and
/// model (AGE-682, AGE-665). Nothing on it is a price.
pub fn wire_usage(lines: &[TokenUsage]) -> WireUsage {
    WireUsage::from_lines(lines.iter().map(WireUsageLine::from).collect())
}

/// The lines of a usage report off the wire, one [`TokenUsage`] each. A
/// line naming a provider this build does not know is logged and skipped,
/// not the whole report.
pub fn usage_from_wire(usage: &WireUsage) -> Vec<TokenUsage> {
    usage.lines.iter().cloned().filter_map(usage_line).collect()
}

fn usage_line(line: WireUsageLine) -> Option<TokenUsage> {
    TokenUsage::try_from(line)
        .map_err(|e| warn!(error = %e, "Skipping a usage line that does not parse"))
        .ok()
}

impl From<&TokenUsage> for WireUsageLine {
    fn from(line: &TokenUsage) -> Self {
        Self {
            agent: line.delegated_to.clone(),
            model: line.model.as_ref().map(WireModelRef::from),
            input_tokens: line.input_tokens,
            output_tokens: line.output_tokens,
            cache_read_tokens: line.cache_read_tokens,
            cache_write_tokens: line.cache_write_tokens,
            at: line
                .at
                .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
                .map(|since| since.as_millis() as u64),
            duration_ms: line.duration_ms,
        }
    }
}

/// An error for a line whose provider this build does not know.
impl TryFrom<WireUsageLine> for TokenUsage {
    type Error = serde_json::Error;

    fn try_from(line: WireUsageLine) -> Result<Self, Self::Error> {
        Ok(Self {
            input_tokens: line.input_tokens,
            output_tokens: line.output_tokens,
            cache_read_tokens: line.cache_read_tokens,
            cache_write_tokens: line.cache_write_tokens,
            model: line.model.as_ref().map(ModelRef::from_wire).transpose()?,
            at: line.at.map(|ms| UNIX_EPOCH + Duration::from_millis(ms)),
            duration_ms: line.duration_ms,
            delegated_to: line.agent,
            ..TokenUsage::default()
        })
    }
}

/// The usage a delegated task reports on its terminal status:
/// `metadata.usage.lines`, one [`TokenUsage`] per agent and model, each
/// naming its model (AGE-682). Whatever the worker itself delegated is
/// forwarded by its mapper as lines of their own, `delegated_to` the path
/// below the worker (AGE-665), so this is the whole subtree (AGE-415); the
/// worker's own lines name no agent. A line that does
/// not parse is logged and skipped, not the whole report; a report with the
/// four totals but no `lines` is one line naming no model, so it counts,
/// unpriced. Empty when the status carries no usage.
pub fn usage_from_status_metadata(metadata: Option<&Value>) -> Vec<TokenUsage> {
    let Some(usage) = metadata.and_then(|m| m.get(USAGE_METADATA_KEY)) else {
        return Vec::new();
    };
    let Some(lines) = usage.get("lines").and_then(Value::as_array) else {
        let count = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0) as u32;
        let totals = TokenUsage {
            input_tokens: count("inputTokens"),
            output_tokens: count("outputTokens"),
            cache_read_tokens: count("cacheReadTokens"),
            cache_write_tokens: count("cacheWriteTokens"),
            ..TokenUsage::default()
        };
        let spent = totals.input_tokens
            + totals.output_tokens
            + totals.cache_read_tokens
            + totals.cache_write_tokens;
        return if spent == 0 { Vec::new() } else { vec![totals] };
    };
    lines
        .iter()
        .filter_map(|line| {
            serde_json::from_value::<WireUsageLine>(line.clone())
                .map_err(|e| warn!(error = %e, "Skipping a usage line that does not parse"))
                .ok()
        })
        .filter_map(usage_line)
        .collect()
}

/// The key under a terminal status's `metadata` that carries the worker's
/// compacted tool-call trace, as the broker's worker mapper writes it
/// (`chatty_protocol_gateway::worker::mapper`). Rides next to `usage`
/// (AGE-467): a leader that wants to judge a worker's derivation, not just
/// its answer, asks `invoke_agent` for it with `include_trace`.
pub const TRACE_METADATA_KEY: &str = "trace";

/// The trace a delegated task's terminal status carries, if any: the
/// compacted string the worker's mapper wrote under
/// [`TRACE_METADATA_KEY`]. `None` when the metadata carries no trace — every
/// delegation that did not ask for one, and any task that made no tool
/// calls.
pub fn trace_from_status_metadata(metadata: Option<&Value>) -> Option<String> {
    metadata?
        .get(TRACE_METADATA_KEY)?
        .as_str()
        .map(str::to_string)
}

/// The key under a terminal status's `metadata` that carries the worker's
/// captured conversation (RC-0, AGE-649): the messages of every turn the
/// task ran, in order, as the broker's worker mapper writes them
/// (`chatty_protocol_gateway::worker::mapper`). Opt-in per task; absent when
/// the task never asked for it.
pub const CONVERSATION_METADATA_KEY: &str = "conversation";

/// The key a terminal status carries instead of [`CONVERSATION_METADATA_KEY`]
/// when the captured conversation is over the spec's 32 MB cap: the byte
/// count of what was not sent, so a caller sees why rather than getting a
/// silently truncated conversation.
pub const CONVERSATION_TOO_LARGE_METADATA_KEY: &str = "conversationTooLarge";

/// The conversation a delegated task's terminal status carries, if any: the
/// JSON array of messages the worker's mapper wrote under
/// [`CONVERSATION_METADATA_KEY`]. `None` when the task did not capture one,
/// or when it was too large ([`conversation_too_large_from_status_metadata`]).
pub fn conversation_from_status_metadata(metadata: Option<&Value>) -> Option<Value> {
    metadata?.get(CONVERSATION_METADATA_KEY).cloned()
}

/// The captured conversation a terminal status carries, whole or as the
/// size of what was over the cap (AGE-859).
pub fn captured_from_status_metadata(
    metadata: Option<&Value>,
) -> Option<chatty_fabric::CapturedConversation> {
    conversation_from_status_metadata(metadata)
        .map(|messages| chatty_fabric::CapturedConversation::Messages { messages })
        .or_else(|| {
            conversation_too_large_from_status_metadata(metadata)
                .map(|bytes| chatty_fabric::CapturedConversation::TooLarge { bytes })
        })
}

/// The byte count a delegated task's terminal status carries under
/// [`CONVERSATION_TOO_LARGE_METADATA_KEY`], if its captured conversation
/// went over the cap.
pub fn conversation_too_large_from_status_metadata(metadata: Option<&Value>) -> Option<u64> {
    metadata?.get(CONVERSATION_TOO_LARGE_METADATA_KEY)?.as_u64()
}
