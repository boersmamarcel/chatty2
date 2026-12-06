use rig_core::completion::Message;
use rig_core::message::UserContent;
use tracing::info;

/// Text portions of user contents, filtering out non-text content (images, PDFs).
fn user_text_parts(contents: &[UserContent]) -> impl Iterator<Item = &str> {
    contents.iter().filter_map(|c| match c {
        UserContent::Text(t) => Some(t.text.as_str()),
        _ => None,
    })
}

/// Extract the text portion of user contents for memory query, joining fragments with a space.
///
/// Shared between GPUI (which had this in token_budget/manager.rs) and TUI.
pub fn extract_user_text(contents: &[UserContent]) -> String {
    user_text_parts(contents).collect::<Vec<_>>().join(" ")
}

/// Extract the text portion of user contents, joining fragments with a newline.
///
/// Used where paragraph breaks in the original text should be preserved (e.g. exported
/// training data), unlike `extract_user_text`'s single-line join.
pub fn extract_user_text_lines(contents: &[UserContent]) -> String {
    user_text_parts(contents).collect::<Vec<_>>().join("\n")
}

pub use crate::models::tool_round_trips::*;

/// Number of completed exchanges: a user text message answered by an
/// assistant text message, whatever tool round-trips sit between them.
///
/// The "first exchange" checks that used to count messages read this instead,
/// since a turn with tool calls persists more than two messages. An injected
/// protocol follow-up (the loop guard's nudge, say) and its answer are part of
/// the exchange before it, not one of their own (AGE-2124): a first turn the
/// guard nudged is still the first, for the title and the account's create.
pub fn exchange_count<'a>(messages: impl IntoIterator<Item = &'a Message>) -> usize {
    let mut awaiting_answer = false;
    let mut exchanges = 0;
    for message in messages {
        if is_tool_message(message) {
            continue;
        }
        match message {
            Message::User { content }
                if content.iter().any(|part| {
                    matches!(part, UserContent::Text(text)
                        if super::agent_task_controller::is_protocol_follow_up_text(&text.text))
                }) => {}
            Message::User { .. } => awaiting_answer = true,
            Message::Assistant(_) if awaiting_answer => {
                exchanges += 1;
                awaiting_answer = false;
            }
            _ => {}
        }
    }
    exchanges
}

/// Gather MCP tools from the service, returning `None` when no tools are available.
///
/// This wraps the common pattern used by both frontends:
/// - Call `get_all_tools_with_sinks()`
/// - Log the count
/// - Return `None` for empty tool sets or errors
pub async fn gather_mcp_tools(
    mcp_service: &crate::services::mcp_service::McpService,
) -> Option<Vec<(String, Vec<rmcp::model::Tool>, rmcp::service::ServerSink)>> {
    match mcp_service.get_all_tools_with_sinks().await {
        Ok(tools) if !tools.is_empty() => {
            info!(count = tools.len(), "MCP tools loaded");
            Some(tools)
        }
        Ok(_) => None,
        Err(e) => {
            tracing::warn!(error = ?e, "Failed to load MCP tools");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rig_core::completion::message::{AssistantContent, CallId, ToolResultContent};

    #[test]
    fn extract_user_text_joins_fragments() {
        let contents = vec![UserContent::text("hello"), UserContent::text("world")];
        assert_eq!(extract_user_text(&contents), "hello world");
    }

    #[test]
    fn extract_user_text_empty_for_no_text() {
        let contents: Vec<UserContent> = vec![];
        assert_eq!(extract_user_text(&contents), "");
    }

    #[test]
    fn extract_user_text_lines_joins_with_newline() {
        let contents = vec![UserContent::text("hello"), UserContent::text("world")];
        assert_eq!(extract_user_text_lines(&contents), "hello\nworld");
    }

    fn tool_call() -> Message {
        Message::Assistant(rig_core::message::AssistantMessage::new(vec![
            AssistantContent::text("Let me look."),
            AssistantContent::tool_call(
                "call-1",
                crate::testing::tool_name("read_file"),
                serde_json::json!({}),
            ),
        ]))
    }

    /// One assistant message with `n` parallel tool calls, `call-1`..`call-n`
    /// — the shape a provider that supports parallel tool calls sends back
    /// in one turn, and the shape AGE-485's malformed-history bug is about.
    fn parallel_tool_calls(n: usize) -> Message {
        Message::Assistant(rig_core::message::AssistantMessage::new(
            (1..=n)
                .map(|i| {
                    AssistantContent::tool_call(
                        format!("call-{i}"),
                        crate::testing::tool_name("read_file"),
                        serde_json::json!({ "path": format!("/tmp/{i}") }),
                    )
                })
                .collect(),
        ))
    }

    #[test]
    fn tool_messages_are_recognised_on_both_sides_of_the_round_trip() {
        assert!(is_tool_call_message(&tool_call()));
        assert!(is_tool_result_message(&Message::tool_result(
            rig_core::message::CallId::from_wire("call-1"),
            crate::testing::tool_name("read_file"),
            "contents"
        )));

        assert!(!is_tool_message(&Message::user("hi")));
        assert!(!is_tool_message(&Message::assistant("hello")));
        assert!(!is_tool_message(&Message::User {
            content: Vec::new()
        }));
    }

    #[test]
    fn persisted_round_trips_need_the_result_behind_the_call() {
        let history = vec![
            Message::user("read it"),
            tool_call(),
            Message::tool_result(
                rig_core::message::CallId::from_wire("call-1"),
                crate::testing::tool_name("read_file"),
                "a",
            ),
            Message::assistant("done"),
            // A call with nothing after it: a single-step shape, not a round-trip.
            tool_call(),
        ];
        assert!(!is_persisted_tool_round_trip(&history, 0));
        assert!(is_persisted_tool_round_trip(&history, 1));
        assert!(is_persisted_tool_round_trip(&history, 2));
        assert!(!is_persisted_tool_round_trip(&history, 3));
        assert!(!is_persisted_tool_round_trip(&history, 4));
        assert!(!is_persisted_tool_round_trip(&history, 5));
    }

    #[test]
    fn a_protocol_follow_up_is_not_an_exchange_of_its_own() {
        let nudged = [
            Message::user("count to 300 in words"),
            Message::assistant("one, two, three, …"),
            Message::user(crate::session::BREVITY_FOLLOW_UP),
            Message::assistant("That is the full count."),
        ];
        assert_eq!(exchange_count(&nudged), 1);
    }

    #[test]
    fn exchange_count_ignores_tool_round_trips_and_unanswered_prompts() {
        assert_eq!(exchange_count(&[]), 0);
        assert_eq!(exchange_count(&[Message::user("hi")]), 0);
        assert_eq!(
            exchange_count(&[Message::user("hi"), Message::assistant("hello")]),
            1
        );
        // A first turn with two tool calls persists five messages, one exchange.
        assert_eq!(
            exchange_count(&[
                Message::user("read it"),
                tool_call(),
                Message::tool_result(
                    rig_core::message::CallId::from_wire("call-1"),
                    crate::testing::tool_name("read_file"),
                    "a"
                ),
                tool_call(),
                Message::tool_result(
                    rig_core::message::CallId::from_wire("call-1"),
                    crate::testing::tool_name("read_file"),
                    "b"
                ),
                Message::assistant("done"),
            ]),
            1
        );
        assert_eq!(
            exchange_count(&[
                Message::user("one"),
                Message::assistant("1"),
                Message::user("two"),
                Message::assistant("2"),
                Message::user("three"),
            ]),
            2
        );
    }

    /// AGE-485: a batch cut short mid-way (loop-guard pivot, or a user
    /// cancel) leaves later calls in the same assistant message unanswered.
    /// The repair must synthesize a placeholder for every missing id and
    /// leave the answered ones untouched.
    #[test]
    fn a_call_nothing_answers_gets_a_placeholder_behind_the_batch() {
        let messages = vec![
            Message::user("read three files"),
            parallel_tool_calls(3),
            Message::tool_result(
                rig_core::message::CallId::from_wire("call-1"),
                crate::testing::tool_name("read_file"),
                "a",
            ),
            // call-2 and call-3 never got a result before the turn ended.
        ];

        let repaired = enforce_tool_round_trips(messages, &[]);

        assert!(tool_round_trips_intact(&repaired, &[]));
        assert_eq!(repaired.len(), 5);
        let answered: Vec<String> = repaired
            .iter()
            .filter_map(|m| match m {
                Message::User { content } => content.iter().find_map(|c| match c {
                    UserContent::ToolResult(r) => Some(r.call.to_string()),
                    _ => None,
                }),
                _ => None,
            })
            .collect();
        assert_eq!(answered, vec!["call-1", "call-2", "call-3"]);
    }

    /// A fully-answered batch is left exactly as it was — no placeholders,
    /// same message count.
    #[test]
    fn an_intact_history_is_returned_unchanged() {
        let messages = vec![
            Message::user("read it"),
            tool_call(),
            Message::tool_result(
                rig_core::message::CallId::from_wire("call-1"),
                crate::testing::tool_name("read_file"),
                "a",
            ),
            Message::assistant("done"),
        ];

        assert!(tool_round_trips_intact(&messages, &[]));
        let repaired = enforce_tool_round_trips(messages.clone(), &[]);
        assert_eq!(repaired, messages);
    }

    /// AGE-512's half: a cut that drops the call but keeps its answer. The
    /// orphan is dropped — it answers a question the model never asked.
    #[test]
    fn a_result_answering_no_call_is_dropped() {
        let messages = vec![
            Message::user("[CONTEXT SHAPER: 4 messages snipped]"),
            Message::tool_result(
                rig_core::message::CallId::from_wire("call-1"),
                crate::testing::tool_name("read_file"),
                "a",
            ),
            Message::assistant("done"),
        ];

        assert!(!tool_round_trips_intact(&messages, &[]));
        let repaired = enforce_tool_round_trips(messages, &[]);

        assert!(tool_round_trips_intact(&repaired, &[]));
        assert_eq!(repaired.len(), 2, "the orphaned result's message is gone");
        assert!(matches!(&repaired[1], Message::Assistant(_)));
    }

    /// An orphaned result sharing its message with real content costs only
    /// the result: the text the user wrote stays.
    #[test]
    fn an_orphaned_result_beside_text_costs_only_the_result() {
        let messages = vec![Message::User {
            content: vec![
                UserContent::text("and this too"),
                UserContent::tool_result(
                    CallId::from_wire("call-1"),
                    crate::testing::tool_name("read_file"),
                    vec![ToolResultContent::text("a")],
                ),
            ],
        }];

        let repaired = enforce_tool_round_trips(messages, &[]);

        assert_eq!(repaired.len(), 1);
        let Message::User { content } = &repaired[0] else {
            panic!("expected a user message");
        };
        assert_eq!(content.len(), 1);
        assert!(matches!(content[0], UserContent::Text(_)));
    }

    /// The trap the hook has to avoid: rig hands the completion-call hook the
    /// prompt separately from the history, and mid-tool-loop that prompt is
    /// the result answering the history's last call. Synthesizing a second
    /// answer for it would be its own 400.
    #[test]
    fn a_call_the_prompt_answers_is_left_alone() {
        let messages = vec![Message::user("read it"), tool_call()];
        let answered_by_prompt = [CallId::from_wire("call-1")];

        assert!(
            !tool_round_trips_intact(&messages, &[]),
            "without the prompt the call looks unanswered"
        );
        assert!(tool_round_trips_intact(&messages, &answered_by_prompt));
        assert_eq!(
            enforce_tool_round_trips(messages.clone(), &answered_by_prompt),
            messages
        );
    }

    /// A result that arrives before the call it names is an orphan too —
    /// order, not mere presence, is what the providers check.
    #[test]
    fn a_result_before_its_call_is_an_orphan() {
        let messages = vec![
            Message::tool_result(
                rig_core::message::CallId::from_wire("call-1"),
                crate::testing::tool_name("read_file"),
                "a",
            ),
            tool_call(),
        ];

        assert!(!tool_round_trips_intact(&messages, &[]));
        let repaired = enforce_tool_round_trips(messages, &[]);

        // The early result is dropped, and the call it should have answered
        // is given a placeholder behind it.
        assert!(tool_round_trips_intact(&repaired, &[]));
        assert_eq!(repaired.len(), 2);
        assert!(is_tool_call_message(&repaired[0]));
        assert!(is_tool_result_message(&repaired[1]));
    }
}
