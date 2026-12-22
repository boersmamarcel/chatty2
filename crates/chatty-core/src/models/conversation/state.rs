use super::*;

/// Are two messages the same one? Compared through serde, which is how they
/// are persisted, so a message is "the same" exactly when its row would be.
pub(super) fn same_message(a: &Message, b: &Message) -> bool {
    serde_json::to_value(a).ok() == serde_json::to_value(b).ok()
}

/// A user message that a human (or a summary) wrote, as opposed to tool results.
pub(super) fn is_user_text_message(message: &Message) -> bool {
    matches!(message, Message::User { .. }) && !is_tool_result_message(message)
}

/// The tool round-trips out of rig's record of a turn.
///
/// rig's list is the prompt, then alternating assistant tool-call and user
/// tool-result messages, then the final assistant text. The prompt is already
/// persisted and the final text is persisted from the streamed response, so
/// only what lies between them is taken. The cut is made after the last tool
/// result: an assistant tool-call message with no result behind it (a run cut
/// off at its turn limit) would be an orphan the OpenAI-compatible endpoints
/// reject, and the text entry that follows closes the turn either way. A
/// user message the turn took in after a tool round (AGE-2329), which
/// directly follows that round's results, is kept with them.
fn turn_tool_messages(messages: Vec<Message>) -> Vec<Message> {
    let start = messages
        .iter()
        .position(|m| matches!(m, Message::Assistant(_)))
        .unwrap_or(messages.len());
    let steered = |i: usize| {
        i > 0 && is_user_text_message(&messages[i]) && is_tool_result_message(&messages[i - 1])
    };
    let end = (0..messages.len())
        .rev()
        .find(|&i| is_tool_result_message(&messages[i]) || steered(i))
        .map(|i| i + 1)
        .unwrap_or(start)
        .max(start);
    messages.into_iter().take(end).skip(start).collect()
}

/// Persist a finished turn: its tool round-trips (when rig's record of the
/// turn is available), then the final text entry carrying trace and
/// attachments. See [`Conversation::finalize_response`].
pub(super) fn finalize_response_state(
    entries: &mut Vec<MessageEntry>,
    turn_messages: Option<Vec<Message>>,
    response_text: String,
    attachments: Vec<PathBuf>,
    trace: Option<serde_json::Value>,
    timestamp: i64,
) {
    // AGE-485: a turn a loop-guard pivot or a user cancel ended mid-batch can
    // hand back a slice whose assistant `tool_calls` entry outran its
    // sibling results; repair it before it is ever persisted, since every
    // OpenAI-compatible provider rejects the mismatch on the *next* request.
    let tool_messages = turn_messages
        .map(turn_tool_messages)
        .map(|messages| enforce_tool_round_trips(messages, &[]))
        .unwrap_or_default();
    entries.extend(tool_messages.into_iter().map(|message| MessageEntry {
        message,
        system_trace: None,
        attachment_paths: Vec::new(),
        timestamp: Some(timestamp),
        feedback: None,
    }));

    entries.push(MessageEntry {
        message: Message::Assistant(rig_core::message::AssistantMessage::new(vec![
            AssistantContent::Text(Text::new(response_text)),
        ])),
        system_trace: trace,
        attachment_paths: attachments,
        timestamp: Some(timestamp),
        feedback: None,
    });
}

/// Drop the last turn — the final assistant entry and the tool round-trips
/// before it, back to the user text message that started it — returning the
/// removed answer's (text, timestamp). See
/// [`Conversation::remove_last_assistant_message`].
pub(super) fn remove_last_turn_state(
    entries: &mut Vec<MessageEntry>,
) -> Option<(String, Option<i64>)> {
    if entries.len() < 2 {
        return None;
    }
    let last = entries.last()?;
    let Message::Assistant(rig_core::message::AssistantMessage { content, .. }) = &last.message
    else {
        return None;
    };
    let text = content
        .iter()
        .filter_map(|ac| match ac {
            AssistantContent::Text(t) => Some(t.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("");
    let timestamp = last.timestamp;

    let turn_start = entries
        .iter()
        .rposition(|e| is_user_text_message(&e.message))
        .map(|i| i + 1)
        .unwrap_or(entries.len() - 1);
    entries.truncate(turn_start);
    Some((text, timestamp))
}

/// Swap the entries before `tail_start` for the summary at `new_history[0]`.
/// Entries from `tail_start` on stay as they are, so ones added after the
/// summary's copy was taken are kept. An empty `new_history` clears them all.
pub(super) fn replace_history_state(
    entries: &mut Vec<MessageEntry>,
    new_history: Vec<Message>,
    tail_start: usize,
) {
    let Some(summary) = new_history.into_iter().next() else {
        entries.clear();
        return;
    };
    let tail_start = tail_start.min(entries.len());
    let tail = entries.split_off(tail_start);
    entries.clear();
    entries.push(MessageEntry {
        message: summary,
        system_trace: None,
        attachment_paths: vec![],
        timestamp: None,
        feedback: None,
    });
    entries.extend(tail);
}

/// Push `item` onto the persisted trace of the last assistant entry,
/// creating the trace when the message had none.
pub(super) fn append_trace_item_state(entries: &mut [MessageEntry], item: TraceItem) -> bool {
    let Some(entry) = entries
        .iter_mut()
        .rev()
        .find(|e| matches!(e.message, Message::Assistant(_)))
    else {
        return false;
    };
    // Never `take()` the stored trace first: a trace that fails to parse
    // or re-serialize must stay exactly as it was rather than be replaced
    // by one holding only the new item.
    let mut trace = match entry.system_trace.as_ref() {
        Some(value) => match serde_json::from_value::<SystemTrace>(value.clone()) {
            Ok(trace) => trace,
            Err(e) => {
                tracing::warn!(error = ?e, "Failed to parse stored trace; not appending item");
                return false;
            }
        },
        None => SystemTrace::new(),
    };
    trace.items.push(item);
    match serde_json::to_value(&trace) {
        Ok(value) => {
            entry.system_trace = Some(value);
            true
        }
        Err(e) => {
            tracing::warn!(error = ?e, "Failed to serialize trace after appending item");
            false
        }
    }
}

/// The call key of delegation progress from a source that tags none.
pub const UNTAGGED_CALL: u64 = 0;

pub(super) fn start_delegation_progress_state(
    traces: &mut Vec<(u64, SystemTrace)>,
    call: u64,
    prompt: &str,
    source: ToolSource,
) {
    let trace = SystemTrace::new_delegation(prompt, source);
    match traces.iter_mut().find(|(open, _)| *open == call) {
        Some((_, slot)) => *slot = trace,
        None => traces.push((call, trace)),
    }
}

pub(super) fn append_delegation_progress_state(
    traces: &mut [(u64, SystemTrace)],
    call: u64,
    line: &str,
) {
    if let Some((_, trace)) = traces.iter_mut().find(|(open, _)| *open == call) {
        trace.append_delegation_progress(line);
    }
}

pub(super) fn finalize_delegation_progress_state(
    traces: &mut [(u64, SystemTrace)],
    call: u64,
    success: bool,
    result: Option<String>,
) {
    if let Some((_, trace)) = traces.iter_mut().find(|(open, _)| *open == call) {
        trace.finalize_delegation_progress(success, result);
    }
}

/// The logic behind `Conversation::finalize_turn`, extracted for direct unit
/// testing (mirrors `append_trace_item_state` et al.): persist an assistant
/// entry when there's text or a trace, otherwise pop the last (user) entry
/// and return its text so the caller can restore it to the composer/input.
pub(super) fn finalize_turn_state(
    entries: &mut Vec<MessageEntry>,
    turn_messages: Option<Vec<Message>>,
    text: String,
    artifacts: Vec<PathBuf>,
    trace: Option<serde_json::Value>,
) -> TurnOutcome {
    if !text.trim().is_empty() || trace.is_some() {
        let now = SystemTime::now();
        let timestamp = unix_seconds(now);
        // Delegate to the same helper `finalize_response` uses, so the turn's
        // tool round-trips are persisted ahead of the final text entry
        // (AGE-247) by exactly one code path rather than two that can drift.
        finalize_response_state(entries, turn_messages, text, artifacts, trace, timestamp);
        return TurnOutcome::Persisted;
    }

    let rolled_back_text = entries
        .last()
        .map(|e| user_message_text(&e.message))
        .unwrap_or_default();
    if matches!(
        entries.last().map(|e| &e.message),
        Some(Message::User { .. })
    ) {
        entries.pop();
    }
    TurnOutcome::DroppedAndRolledBack(rolled_back_text)
}

/// The logic behind `Conversation::finalize_failed_turn`: a failed turn
/// with no text is persisted with `note` as its text,
/// whenever there is something to keep — its round-trips, its trace, or the
/// user message that started it. The rest is `finalize_turn_state`'s.
pub(super) fn finalize_failed_turn_state(
    entries: &mut Vec<MessageEntry>,
    turn_messages: Option<Vec<Message>>,
    text: String,
    artifacts: Vec<PathBuf>,
    trace: Option<serde_json::Value>,
    note: &str,
) -> TurnOutcome {
    let something_to_keep = trace.is_some()
        || turn_messages.is_some()
        || matches!(
            entries.last().map(|e| &e.message),
            Some(Message::User { .. })
        );
    let text = if text.trim().is_empty() && something_to_keep {
        note.to_string()
    } else {
        text
    };
    finalize_turn_state(entries, turn_messages, text, artifacts, trace)
}

/// The plain-text parts of a user message, joined with blank lines between
/// parts. Non-text content (images, documents, tool results) is dropped —
/// used to restore what the user typed into the composer/input, not what
/// they attached.
fn user_message_text(message: &Message) -> String {
    match message {
        Message::User { content } => content
            .iter()
            .filter_map(|c| match c {
                UserContent::Text(t) => Some(t.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => String::new(),
    }
}

/// A model identifier as a person reads it, as the Hive server names its
/// models (hive#822): "claude-sonnet-5-5" is "Claude Sonnet 5.5",
/// "anthropic/claude-opus-5-5" is "Claude Opus 5.5", "qwen3-27b" is
/// "Qwen3 27B". A name that is not an identifier (it has a space) is kept.
pub fn readable_model_name(identifier: &str) -> String {
    if identifier.contains(' ') {
        return identifier.to_string();
    }
    let base = identifier.rsplit('/').next().unwrap_or(identifier);
    let parts: Vec<&str> = base
        .split(['-', '_'])
        .filter(|part| !part.is_empty())
        .collect();
    let numeric = |part: &&str| part.chars().all(|c| c.is_ascii_digit());
    let version_at = parts
        .iter()
        .rposition(|part| !numeric(part))
        .map_or(0, |last_word| last_word + 1);
    let mut words: Vec<String> = parts[..version_at]
        .iter()
        .map(|part| {
            let lower = part.to_ascii_lowercase();
            let acronym = ["gpt", "glm", "llm"].contains(&lower.as_str());
            let size = lower.len() > 1
                && lower.ends_with(['b', 'k', 'm'])
                && lower[..lower.len() - 1]
                    .chars()
                    .all(|c| c.is_ascii_digit() || c == '.');
            if acronym || size {
                lower.to_ascii_uppercase()
            } else {
                let mut chars = lower.chars();
                chars
                    .next()
                    .map(|first| first.to_ascii_uppercase().to_string() + chars.as_str())
                    .unwrap_or_default()
            }
        })
        .collect();
    if version_at < parts.len() {
        words.push(parts[version_at..].join("."));
    }
    if words.is_empty() {
        identifier.to_string()
    } else {
        words.join(" ")
    }
}
