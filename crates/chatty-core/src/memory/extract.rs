//! Automatic memory extraction (AGE-2547), on whenever memory is.
//!
//! The memory bench of 2026-12-04 showed that the model almost never calls
//! `remember` on its own: replayed as real conversations, about fifty earlier
//! conversations per question left the store empty. Told to save what was
//! worth remembering, the same model filled it and memory answered 85 % of
//! the questions. This module is that instruction, run by the system: after a
//! completed root turn, one tool-free model call reads the part of the
//! conversation not yet extracted and lists the facts worth keeping, and each
//! goes through the same store (and secret scan) as `remember`.

use std::collections::BTreeMap;

use rig_core::completion::Message;
use rig_core::completion::message::AssistantContent;
use rig_core::message::UserContent;

use super::{MemoryStore, NewMemory, SearchQuery};
use crate::services::message_helpers::{is_tool_call_message, is_tool_result_message};

/// The newest characters of conversation one extraction reads.
pub const WINDOW_MAX_CHARS: usize = 60_000;
/// Facts kept from one extraction.
pub const MAX_FACTS: usize = 15;
/// The longest fact kept, in characters.
pub const FACT_MAX_CHARS: usize = 300;

/// The extraction instruction. Kept word for word: the bench compares runs
/// against it.
pub const PROMPT: &str = "You keep long-term memory for an assistant. Read the conversation below and list the facts worth remembering for later conversations with this user: who they are, their preferences, plans, decisions, events with their dates, things they own or use, and anything the assistant recommended or created that the user may ask about again. Leave out small talk and general knowledge. Write each fact as one self-contained sentence of at most 300 characters, with the date when the conversation gives one. Answer with a JSON array of strings only, at most 15 items; answer [] if nothing is worth keeping.";

/// One line per message of `earlier` (text only: tool calls and tool results
/// left out), then the turn's own user text and final answer. Messages before
/// the first user message are skipped: they are the tail of a turn already
/// extracted. Keeps the newest [`WINDOW_MAX_CHARS`] characters.
pub fn window(earlier: &[Message], user_text: &str, answer: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    let first_user = earlier
        .iter()
        .position(|m| matches!(m, Message::User { .. }) && !is_tool_result_message(m));
    for message in first_user.map_or(&[][..], |i| &earlier[i..]) {
        if is_tool_call_message(message) || is_tool_result_message(message) {
            continue;
        }
        match message {
            Message::User { content } => {
                let text: Vec<&str> = content
                    .iter()
                    .filter_map(|c| match c {
                        UserContent::Text(t) => Some(t.text.as_str()),
                        _ => None,
                    })
                    .collect();
                if !text.is_empty() {
                    lines.push(format!("User: {}", text.join(" ")));
                }
            }
            Message::Assistant(a) => {
                let text: Vec<&str> = a
                    .content
                    .iter()
                    .filter_map(|c| match c {
                        AssistantContent::Text(t) => Some(t.text.as_str()),
                        _ => None,
                    })
                    .collect();
                if !text.is_empty() {
                    lines.push(format!("Assistant: {}", text.join(" ")));
                }
            }
            // A system message is the harness's, not the conversation's.
            _ => {}
        }
    }
    if !user_text.trim().is_empty() {
        lines.push(format!("User: {user_text}"));
    }
    if !answer.trim().is_empty() {
        lines.push(format!("Assistant: {answer}"));
    }
    let full = lines.join("\n");
    let chars = full.chars().count();
    if chars <= WINDOW_MAX_CHARS {
        return full;
    }
    tracing::info!(
        chars,
        kept = WINDOW_MAX_CHARS,
        "memory extraction window cut to its newest part"
    );
    full.chars().skip(chars - WINDOW_MAX_CHARS).collect()
}

/// The whole request text for one extraction.
pub fn prompt(window: &str) -> String {
    format!("{PROMPT}\n\nConversation:\n{window}")
}

/// The facts in a reply: a JSON array of strings, bare or in a fenced code
/// block. `None` when the reply is not one. Empty and over-long items are
/// dropped; at most [`MAX_FACTS`] are kept.
pub fn parse_facts(reply: &str) -> Option<Vec<String>> {
    let start = reply.find('[')?;
    let end = reply.rfind(']')?;
    if end < start {
        return None;
    }
    let items: Vec<serde_json::Value> = serde_json::from_str(&reply[start..=end]).ok()?;
    let facts = items
        .into_iter()
        .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
        .filter(|s| !s.is_empty() && s.chars().count() <= FACT_MAX_CHARS)
        .take(MAX_FACTS)
        .collect();
    Some(facts)
}

/// Store `facts` from `conversation_id`, skipping any whose text (trimmed,
/// case-insensitive) the store already holds. Returns how many were stored.
/// A refused write (the secret scan) or a store error is logged and skipped.
pub async fn store_facts(
    store: &dyn MemoryStore,
    conversation_id: &str,
    facts: &[String],
) -> usize {
    let mut stored = 0;
    for fact in facts {
        let key = fact.trim().to_lowercase();
        let query = SearchQuery {
            text: fact.clone(),
            embedding: None,
            limit: 5,
        };
        let known = match store.search(&query).await {
            Ok(hits) => hits
                .iter()
                .any(|h| h.entry.text.trim().to_lowercase() == key),
            Err(e) => {
                tracing::info!(error = %e, "memory extraction: duplicate check failed; storing anyway");
                false
            }
        };
        if known {
            continue;
        }
        let memory = NewMemory {
            tags: BTreeMap::from([("kind".to_string(), "extracted".to_string())]),
            source_conversation: Some(conversation_id.to_string()),
            author: Some("extract".to_string()),
            ..NewMemory::new(fact.clone())
        };
        match store.remember(memory).await {
            Ok(_) => stored += 1,
            Err(e) => tracing::info!(error = %e, "memory extraction: a fact was not stored"),
        }
    }
    stored
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::recall::word_store::WordStore;

    fn user(text: &str) -> Message {
        Message::user(text)
    }

    fn assistant(text: &str) -> Message {
        Message::assistant(text)
    }

    fn tool_call() -> Message {
        Message::Assistant(rig_core::message::AssistantMessage::new(vec![
            AssistantContent::tool_call(
                "call-1",
                crate::testing::tool_name("fetch"),
                serde_json::json!({"url": "SECRET-TOOL-INPUT"}),
            ),
        ]))
    }

    fn tool_result() -> Message {
        Message::tool_result(
            rig_core::message::CallId::from_wire("call-1"),
            crate::testing::tool_name("fetch"),
            "SECRET-TOOL-OUTPUT",
        )
    }

    #[test]
    fn the_window_has_text_only_and_the_turn_itself() {
        let earlier = [user("hi"), tool_call(), tool_result(), assistant("hello")];
        let w = window(&earlier, "my bike is blue", "Nice.");
        assert_eq!(
            w,
            "User: hi\nAssistant: hello\nUser: my bike is blue\nAssistant: Nice."
        );
        assert!(!w.contains("SECRET-TOOL"));
    }

    #[test]
    fn the_tail_of_an_extracted_turn_is_skipped() {
        let earlier = [assistant("old answer"), user("next"), assistant("reply")];
        assert_eq!(
            window(&earlier, "now", "ok"),
            "User: next\nAssistant: reply\nUser: now\nAssistant: ok"
        );
        assert_eq!(
            window(&[assistant("old")], "now", "ok"),
            "User: now\nAssistant: ok"
        );
    }

    #[test]
    fn a_long_window_keeps_its_newest_part() {
        let big = "x".repeat(WINDOW_MAX_CHARS);
        let w = window(&[user(&big)], "the newest line", "end");
        assert_eq!(w.chars().count(), WINDOW_MAX_CHARS);
        assert!(w.ends_with("User: the newest line\nAssistant: end"));
    }

    #[test]
    fn replies_parse_bare_fenced_or_not_at_all() {
        assert_eq!(parse_facts("[\"a\", \"b\"]").unwrap(), ["a", "b"]);
        assert_eq!(parse_facts("```json\n[\"a\"]\n```").unwrap(), ["a"]);
        assert_eq!(parse_facts("[]").unwrap(), Vec::<String>::new());
        assert!(parse_facts("no facts here").is_none());
        assert!(parse_facts("[not json").is_none());
        let long = "y".repeat(FACT_MAX_CHARS + 1);
        let many: Vec<String> = (0..20).map(|i| format!("fact {i}")).collect();
        let reply = serde_json::to_string(&[vec![String::new(), long], many].concat()).unwrap();
        let facts = parse_facts(&reply).unwrap();
        assert_eq!(facts.len(), MAX_FACTS);
        assert_eq!(facts[0], "fact 0");
    }

    #[tokio::test]
    async fn facts_are_stored_once_with_their_provenance() {
        let store = WordStore::default();
        let facts = vec!["The user's bike is a blue Gazelle.".to_string()];
        assert_eq!(store_facts(&store, "c1", &facts).await, 1);
        let again = vec!["  the user's bike is a blue gazelle. ".to_string()];
        assert_eq!(store_facts(&store, "c1", &again).await, 0);
        let entries = store.export().await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].tags.get("kind").map(String::as_str),
            Some("extracted")
        );
        assert_eq!(entries[0].provenance.author, "extract");
        assert_eq!(
            entries[0].provenance.source_conversation.as_deref(),
            Some("c1")
        );
    }
}
