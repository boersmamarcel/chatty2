//! Automatic memory extraction after a completed turn (AGE-2547), opt-in.
//!
//! [`conversation_lines`] turns a conversation into one text line per
//! message (tool calls and tool results left out), [`prompt`] asks the model
//! for the facts worth keeping, [`parse_facts`] reads its answer, and
//! [`store_facts`] writes them through the same store the `remember` tool
//! uses, so the secret scan applies. Nothing here fails the turn.

use std::collections::BTreeMap;

use rig_core::completion::Message;
use rig_core::message::{AssistantContent, UserContent};

use super::{MemoryStore, NewMemory, SearchQuery};
use crate::services::message_helpers::{is_tool_call_message, is_tool_result_message};

/// The newest characters of the conversation sent to the model.
pub const WINDOW_MAX_CHARS: usize = 60_000;
/// The longest fact kept, in characters.
pub const FACT_MAX_CHARS: usize = 300;
/// The most facts kept from one answer.
pub const MAX_FACTS: usize = 15;
/// Candidates fetched when looking for a stored copy of a fact.
const DUPLICATE_CANDIDATES: usize = 5;

const INSTRUCTIONS: &str = "You keep long-term memory for an assistant. Read the conversation below and list the facts worth remembering for later conversations with this user: who they are, their preferences, plans, decisions, events with their dates, things they own or use, and anything the assistant recommended or created that the user may ask about again. Leave out small talk and general knowledge. Write each fact as one self-contained sentence of at most 300 characters, with the date when the conversation gives one. Answer with a JSON array of strings only, at most 15 items; answer [] if nothing is worth keeping.";

/// One line, `User: …` or `Assistant: …`, for a text part of a message.
fn line(who: &str, parts: Vec<&str>) -> Option<String> {
    let text = parts.join(" ");
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    (!text.is_empty()).then(|| format!("{who}: {text}"))
}

/// The conversation as text lines, oldest first: the user's and the
/// assistant's text, then the turn's own question and final answer. Tool
/// calls, tool results and the assistant text that rides with a tool call
/// are left out.
pub fn conversation_lines(history: &[Message], user: &str, assistant: &str) -> Vec<String> {
    let mut lines = Vec::new();
    for message in history {
        match message {
            Message::User { content } if !is_tool_result_message(message) => {
                let parts = content
                    .iter()
                    .filter_map(|c| match c {
                        UserContent::Text(t) => Some(t.text.as_str()),
                        _ => None,
                    })
                    .collect();
                lines.extend(line("User", parts));
            }
            Message::Assistant(a) if !is_tool_call_message(message) => {
                let parts = a
                    .content
                    .iter()
                    .filter_map(|c| match c {
                        AssistantContent::Text(t) => Some(t.text.as_str()),
                        _ => None,
                    })
                    .collect();
                lines.extend(line("Assistant", parts));
            }
            _ => {}
        }
    }
    lines.extend(line("User", vec![user]));
    lines.extend(line("Assistant", vec![assistant]));
    lines
}

/// The lines as one block, cut to the newest [`WINDOW_MAX_CHARS`]
/// characters; a cut is logged.
pub fn window(lines: &[String]) -> String {
    let text = lines.join("\n");
    let total = text.chars().count();
    if total <= WINDOW_MAX_CHARS {
        return text;
    }
    tracing::info!(
        total,
        kept = WINDOW_MAX_CHARS,
        "memory extraction window cut to the newest characters"
    );
    let skip = total - WINDOW_MAX_CHARS;
    let at = text
        .char_indices()
        .nth(skip)
        .map_or(text.len(), |(at, _)| at);
    text[at..].to_string()
}

/// The extraction prompt for a window.
pub fn prompt(window: &str) -> String {
    format!("{INSTRUCTIONS}\n\nConversation:\n{window}")
}

/// The facts in a model answer: a JSON array of strings, bare or inside a
/// fenced code block. Anything else is `None` (logged at `info`). Items that
/// are empty or longer than [`FACT_MAX_CHARS`] are dropped; at most
/// [`MAX_FACTS`] are kept.
pub fn parse_facts(answer: &str) -> Option<Vec<String>> {
    let mut body = answer.trim();
    if let Some(start) = body.find("```") {
        let after = &body[start + 3..];
        let after = after.split_once('\n').map_or("", |(_, rest)| rest);
        body = after.split("```").next().unwrap_or(after).trim();
    }
    match serde_json::from_str::<Vec<String>>(body) {
        Ok(items) => Some(
            items
                .into_iter()
                .map(|item| item.trim().to_string())
                .filter(|item| !item.is_empty() && item.chars().count() <= FACT_MAX_CHARS)
                .take(MAX_FACTS)
                .collect(),
        ),
        Err(e) => {
            tracing::info!(error = %e, "memory extraction answer is not a JSON array of strings; nothing stored");
            None
        }
    }
}

/// Store each fact unless the store already holds that text (compared
/// trimmed and case-insensitively). A refused write or a store error is
/// logged and ignored.
pub async fn store_facts(store: &dyn MemoryStore, conversation_id: &str, facts: &[String]) {
    for fact in facts {
        let wanted = fact.trim().to_lowercase();
        let query = SearchQuery {
            text: fact.clone(),
            embedding: None,
            limit: DUPLICATE_CANDIDATES,
        };
        match store.search(&query).await {
            Ok(hits) if hits.iter().any(|h| h.entry.text.trim().to_lowercase() == wanted) => {
                continue;
            }
            Ok(_) => {}
            Err(e) => tracing::info!(error = %e, "memory extraction duplicate check failed"),
        }
        let memory = NewMemory {
            tags: BTreeMap::from([("kind".to_string(), "extracted".to_string())]),
            source_conversation: Some(conversation_id.to_string()),
            author: Some("extract".to_string()),
            ..NewMemory::new(fact.clone())
        };
        if let Err(e) = store.remember(memory).await {
            tracing::info!(error = %e, "extracted fact not stored");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::recall::word_store::WordStore;
    use rig_core::OneOrMany;
    use rig_core::message::{AssistantMessage, ToolCall, ToolFunction, ToolResult, ToolResultContent};

    fn user(text: &str) -> Message {
        Message::user(text)
    }

    fn assistant(text: &str) -> Message {
        Message::assistant(text)
    }

    #[test]
    fn prompt_is_the_instructions_then_the_window() {
        let p = prompt("User: hi");
        assert!(p.starts_with("You keep long-term memory for an assistant."));
        assert!(p.ends_with("answer [] if nothing is worth keeping.\n\nConversation:\nUser: hi"));
    }

    #[test]
    fn lines_hold_text_only() {
        let call = Message::Assistant(AssistantMessage {
            id: None,
            content: OneOrMany::one(AssistantContent::ToolCall(ToolCall::new(
                "t1".into(),
                ToolFunction::new("shell".into(), serde_json::json!({"cmd": "SECRETARGS"})),
            ))),
        });
        let result = Message::User {
            content: OneOrMany::one(UserContent::ToolResult(ToolResult {
                id: "t1".into(),
                call_id: None,
                content: OneOrMany::one(ToolResultContent::text("TOOLOUTPUT")),
            })),
        };
        let history = [user("my bike\nis blue"), call, result, assistant("Noted.")];
        let lines = conversation_lines(&history, "and red", "Ok.");
        assert_eq!(
            lines,
            [
                "User: my bike is blue",
                "Assistant: Noted.",
                "User: and red",
                "Assistant: Ok."
            ]
        );
        let all = lines.join("\n");
        assert!(!all.contains("TOOLOUTPUT") && !all.contains("SECRETARGS"));
    }

    #[test]
    fn a_long_window_keeps_the_newest_characters() {
        let lines = vec!["é".repeat(WINDOW_MAX_CHARS), "tail".to_string()];
        let w = window(&lines);
        assert_eq!(w.chars().count(), WINDOW_MAX_CHARS);
        assert!(w.ends_with("\ntail"));
        assert_eq!(window(&["a".into()]), "a");
    }

    #[test]
    fn parses_bare_and_fenced_arrays_and_nothing_else() {
        assert_eq!(parse_facts(" [\"a\", \"b\"] ").unwrap(), ["a", "b"]);
        assert_eq!(
            parse_facts("Here:\n```json\n[\"a\"]\n```\nDone").unwrap(),
            ["a"]
        );
        assert_eq!(parse_facts("```\n[]\n```").unwrap(), Vec::<String>::new());
        assert!(parse_facts("The user has a bike.").is_none());
        assert!(parse_facts("{\"a\": 1}").is_none());
        assert!(parse_facts("[1, 2]").is_none());
    }

    #[test]
    fn drops_empty_and_long_items_and_caps_the_count() {
        let long = "x".repeat(FACT_MAX_CHARS + 1);
        let ok = "y".repeat(FACT_MAX_CHARS);
        let items = serde_json::json!(["", "  ", long, ok]);
        assert_eq!(parse_facts(&items.to_string()).unwrap(), [ok]);
        let many: Vec<String> = (0..20).map(|i| format!("fact {i}")).collect();
        let kept = parse_facts(&serde_json::to_string(&many).unwrap()).unwrap();
        assert_eq!(kept.len(), MAX_FACTS);
        assert_eq!(kept[0], "fact 0");
    }

    #[tokio::test]
    async fn a_fact_is_stored_once_with_its_provenance() {
        let store = WordStore::default();
        let fact = "The user's bike is a blue Gazelle.".to_string();
        store_facts(&store, "c1", std::slice::from_ref(&fact)).await;
        store_facts(&store, "c2", &[format!("  {}  ", fact.to_uppercase())]).await;
        let entries = store.export().await.unwrap();
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry.text, fact);
        assert_eq!(entry.title, None);
        assert_eq!(entry.tags.get("kind").map(String::as_str), Some("extracted"));
        assert_eq!(entry.provenance.source_conversation.as_deref(), Some("c1"));
        assert_eq!(entry.provenance.author, "extract");
    }

    #[tokio::test]
    async fn a_secret_shaped_fact_is_refused() {
        let store = WordStore::default();
        let secret = format!("The key is sk-{}", "a1B2c3D4".repeat(5));
        store_facts(&store, "c1", &[secret, "The user likes tea.".to_string()]).await;
        let entries = store.export().await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].text, "The user likes tea.");
    }
}
