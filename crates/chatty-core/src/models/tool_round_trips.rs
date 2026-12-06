//! Tool round-trip rules over `rig` messages: which messages belong to one,
//! and the repair that makes a history acceptable to every provider.

use std::collections::HashSet;

use rig_core::completion::Message;
use rig_core::completion::message::{AssistantContent, CallId, ToolCall, ToolResultContent};
use rig_core::message::UserContent;

/// Whether `message` is an assistant message that calls tools — the first half
/// of a tool round-trip, persisted with the turn since AGE-247.
pub fn is_tool_call_message(message: &Message) -> bool {
    matches!(
        message,
        Message::Assistant(rig_core::message::AssistantMessage { content, .. })
            if content.iter().any(|c| matches!(c, AssistantContent::ToolCall(_)))
    )
}

/// Whether `message` is a user message made only of tool results — the
/// second half of a tool round-trip.
pub fn is_tool_result_message(message: &Message) -> bool {
    matches!(
        message,
        Message::User { content }
            if !content.is_empty()
                && content.iter().all(|c| matches!(c, UserContent::ToolResult(_)))
    )
}

/// Whether `message` belongs to a tool round-trip rather than being a human
/// or assistant text turn. Readers that render, export or count turns skip
/// these; the model sees them.
pub fn is_tool_message(message: &Message) -> bool {
    is_tool_call_message(message) || is_tool_result_message(message)
}

/// Whether `history[index]` is one half of a persisted tool round-trip
/// (AGE-247): a tool-result message, or a tool-call message whose result
/// follows it. An assistant message that carries tool calls with no result
/// behind it is not one — that is a single step with its calls and
/// observations attached, the shape the exporters read from the trace.
pub fn is_persisted_tool_round_trip(history: &[Message], index: usize) -> bool {
    let Some(message) = history.get(index) else {
        return false;
    };
    is_tool_result_message(message)
        || (is_tool_call_message(message)
            && history.get(index + 1).is_some_and(is_tool_result_message))
}

/// The ids of the tool calls `message` makes.
pub fn call_ids(message: &Message) -> impl Iterator<Item = &CallId> {
    tool_calls(message).map(|call| &call.id)
}

/// The ids of the tool calls `message` answers.
pub fn result_ids(message: &Message) -> impl Iterator<Item = &CallId> {
    let content = match message {
        Message::User { content } => Some(content.iter()),
        _ => None,
    };
    content.into_iter().flatten().filter_map(|item| match item {
        UserContent::ToolResult(result) => Some(&result.call),
        _ => None,
    })
}

/// The tool calls `message` makes.
fn tool_calls(message: &Message) -> impl Iterator<Item = &ToolCall> {
    let content = match message {
        Message::Assistant(rig_core::message::AssistantMessage { content, .. }) => {
            Some(content.iter())
        }
        _ => None,
    };
    content.into_iter().flatten().filter_map(|item| match item {
        AssistantContent::ToolCall(call) => Some(call),
        _ => None,
    })
}

/// Whether `messages` is a history every OpenAI-compatible provider accepts:
/// every tool result answers a call made before it, and every call is
/// answered. See [`enforce_tool_round_trips`] for `answered_outside` and for
/// what a violation costs.
///
/// Worth checking before repairing: a history that is already intact is sent
/// byte for byte as recorded, which is what keeps the append-only prefix
/// property (AGE-277) — and so the provider's prompt cache — intact.
pub fn tool_round_trips_intact(messages: &[Message], answered_outside: &[CallId]) -> bool {
    let mut called: HashSet<&CallId> = HashSet::new();
    for message in messages {
        if result_ids(message).any(|id| !called.contains(id)) {
            return false;
        }
        called.extend(call_ids(message));
    }
    let answered: HashSet<&CallId> = messages.iter().flat_map(result_ids).collect();
    messages
        .iter()
        .flat_map(call_ids)
        .all(|id| answered.contains(id) || answered_outside.contains(id))
}

/// Repair `messages` into a history every OpenAI-compatible provider accepts:
/// a tool result answering no earlier call is dropped, and an assistant
/// `tool_calls` entry nothing answers gets a placeholder result directly
/// after the message that made it.
///
/// This is the one place that knows the rule, because the same 400 has
/// reached production from both directions: a mid-batch cancellation leaving
/// a call unanswered in the persisted conversation (AGE-485), and the context
/// guard's snip cutting a round-trip in half in the history it builds for one
/// request (AGE-512). Both halves are checked here so the next place that
/// cuts into a history cannot reintroduce either.
///
/// `answered_outside` carries ids answered by a message that is not part of
/// `messages`. rig's completion-call hook passes the request's `prompt`
/// separately from its history, and mid-tool-loop that prompt *is* the result
/// answering the history's last call: synthesizing a second answer for it
/// would be its own 400.
pub fn enforce_tool_round_trips(
    messages: Vec<Message>,
    answered_outside: &[CallId],
) -> Vec<Message> {
    if tool_round_trips_intact(&messages, answered_outside) {
        return messages;
    }
    // In this order: dropping an orphan can leave the call it named
    // unanswered, and that call then needs a placeholder of its own.
    answer_dangling_calls(drop_orphan_results(messages), answered_outside)
}

/// Drop every tool result that answers no call made before it.
fn drop_orphan_results(messages: Vec<Message>) -> Vec<Message> {
    let mut called: HashSet<CallId> = HashSet::new();
    let mut kept_messages: Vec<Message> = Vec::with_capacity(messages.len());
    for message in messages {
        let message = match message {
            Message::User { content } => {
                let kept: Vec<UserContent> = content
                    .into_iter()
                    .filter(|item| match item {
                        UserContent::ToolResult(result) if !called.contains(&result.call) => {
                            tracing::warn!(
                                tool_call_id = %result.call,
                                tool_name = %result.name,
                                "History carries a tool result answering no preceding tool call; dropping it"
                            );
                            false
                        }
                        _ => true,
                    })
                    .collect();
                // A message that was nothing but orphaned results is gone.
                if kept.is_empty() {
                    continue;
                }
                Message::User { content: kept }
            }
            other => other,
        };
        called.extend(call_ids(&message).cloned());
        kept_messages.push(message);
    }
    kept_messages
}

/// Give every unanswered tool call a placeholder result, behind the batch it
/// belongs to so the results that did arrive keep their place.
fn answer_dangling_calls(messages: Vec<Message>, answered_outside: &[CallId]) -> Vec<Message> {
    let answered: HashSet<CallId> = messages
        .iter()
        .flat_map(result_ids)
        .chain(answered_outside)
        .cloned()
        .collect();

    let mut repaired: Vec<Message> = Vec::with_capacity(messages.len());
    let mut pending: Vec<Message> = Vec::new();
    for message in messages {
        // A batch ends at the first message that is not a tool result.
        if !is_tool_result_message(&message) {
            repaired.append(&mut pending);
        }
        pending.extend(
            tool_calls(&message)
                .filter(|call| !answered.contains(&call.id))
                .map(placeholder_result)
                .collect::<Vec<_>>(),
        );
        repaired.push(message);
    }
    repaired.append(&mut pending);
    repaired
}

/// A stand-in for a result that never arrived.
fn placeholder_result(call: &ToolCall) -> Message {
    tracing::warn!(
        tool_call_id = %call.id,
        tool_name = %call.function.name,
        "History carries a tool call nothing answers; synthesizing a placeholder result"
    );
    Message::User {
        content: vec![UserContent::tool_result(
            call.id.clone(),
            call.function.name.clone(),
            vec![ToolResultContent::text(
                "Cancelled: the turn ended before this tool call's result arrived.",
            )],
        )],
    }
}
