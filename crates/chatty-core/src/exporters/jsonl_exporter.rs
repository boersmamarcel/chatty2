use std::collections::HashMap;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use rig_core::completion::Message;
use rig_core::completion::message::AssistantContent;
#[cfg(test)]
use rig_core::completion::message::UserContent;

use crate::models::conversation::RegenerationRecord;
use crate::models::message_types::{SystemTrace, TraceItem};
use crate::repositories::ConversationData;
use crate::services::{
    extract_user_text_lines, is_persisted_tool_round_trip, is_tool_result_message,
};
use crate::settings::models::models_store::ModelConfig;

/// Configuration options for SFT JSONL export
#[derive(Clone, Debug)]
pub struct SftExportOptions {
    /// If true and ModelConfig.preamble is non-empty, prepend a system message
    pub include_system_prompt: bool,
    /// If true, include tool_call and tool messages in ChatML format
    pub include_tool_calls: bool,
    /// Skip conversations with fewer messages than this threshold
    pub min_messages: usize,
}

impl Default for SftExportOptions {
    fn default() -> Self {
        Self {
            include_system_prompt: true,
            include_tool_calls: false,
            min_messages: 2,
        }
    }
}

/// Convert a persisted conversation into SFT (Supervised Fine-Tuning) JSONL format.
///
/// Returns `Ok(None)` if the conversation is filtered out (too few messages, etc.)
/// or `Ok(Some(value))` with a ChatML-format JSON object.
///
/// This is a pure function with no side effects.
///
/// Phases:
/// 1. Deserialize parallel arrays from ConversationData
/// 2. Apply min_messages filter
/// 3. Build ChatML messages array (text-only, stripping multimodal content)
/// 4. Return JSON object with messages and _conversation_id
pub fn conversation_to_sft_jsonl(
    conversation: &ConversationData,
    model_config: Option<&ModelConfig>,
    options: &SftExportOptions,
) -> Result<Option<serde_json::Value>> {
    // PHASE 1: Deserialize parallel arrays
    let history: Vec<Message> = serde_json::from_str(&conversation.message_history)
        .context("Failed to parse message_history")?;
    let traces: Vec<Option<serde_json::Value>> =
        serde_json::from_str(&conversation.system_traces).unwrap_or_default();

    // PHASE 2: Apply filters
    if history.len() < options.min_messages {
        return Ok(None);
    }

    // PHASE 3: Build ChatML messages array
    let mut messages: Vec<serde_json::Value> = Vec::new();

    // Optionally prepend system prompt
    if options.include_system_prompt
        && let Some(cfg) = model_config
        && !cfg.preamble.is_empty()
    {
        messages.push(serde_json::json!({
            "role": "system",
            "content": cfg.preamble
        }));
    }

    for (idx, message) in history.iter().enumerate() {
        // Tool round-trips are persisted in history (AGE-247). The ChatML
        // tool messages below are derived from the trace on the final text
        // message, so the raw ones are skipped rather than emitted twice.
        if is_persisted_tool_round_trip(&history, idx) {
            continue;
        }
        match message {
            Message::User { content } => {
                let text = extract_user_text_lines(content);
                if !text.is_empty() {
                    messages.push(serde_json::json!({
                        "role": "user",
                        "content": text
                    }));
                }
            }
            Message::Assistant(rig_core::message::AssistantMessage { content, .. }) => {
                if options.include_tool_calls {
                    // Collect tool calls and text separately
                    let tool_calls: Vec<serde_json::Value> = content
                        .iter()
                        .filter_map(|ac| match ac {
                            AssistantContent::ToolCall(tc) => {
                                let id = tc.id.to_string();
                                Some(serde_json::json!({
                                    "id": id,
                                    "type": "function",
                                    "function": {
                                        "name": tc.function.name,
                                        "arguments": serde_json::to_string(&tc.function.arguments).unwrap_or_default()
                                    }
                                }))
                            }
                            _ => None,
                        })
                        .collect();

                    let text = extract_assistant_text(content);

                    // Emit assistant message with tool_calls if present
                    if !tool_calls.is_empty() {
                        let mut msg = serde_json::json!({
                            "role": "assistant",
                            "tool_calls": tool_calls
                        });
                        if !text.is_empty() {
                            msg["content"] = serde_json::Value::String(text.clone());
                        }
                        messages.push(msg);

                        // Emit tool result messages from trace data
                        let trace_outputs = traces
                            .get(idx)
                            .cloned()
                            .flatten()
                            .map(parse_trace_outputs)
                            .unwrap_or_default();

                        for ac in content.iter() {
                            if let AssistantContent::ToolCall(tc) = ac {
                                let call_id = tc.id.to_string();
                                let output = trace_outputs
                                    .get(tc.id.to_string().as_str())
                                    .cloned()
                                    .unwrap_or_default();
                                messages.push(serde_json::json!({
                                    "role": "tool",
                                    "tool_call_id": call_id,
                                    "content": output
                                }));
                            }
                        }
                    } else if !text.is_empty() {
                        messages.push(serde_json::json!({
                            "role": "assistant",
                            "content": text
                        }));
                    }
                } else {
                    let text = extract_assistant_text(content);
                    if !text.is_empty() {
                        messages.push(serde_json::json!({
                            "role": "assistant",
                            "content": text
                        }));
                    }
                }
            }
            Message::System { content } => {
                if !content.is_empty() {
                    messages.push(serde_json::json!({
                        "role": "system",
                        "content": content
                    }));
                }
            }
        }
    }

    // PHASE 4: Return result
    Ok(Some(serde_json::json!({
        "messages": messages,
        "_conversation_id": conversation.id
    })))
}

/// Convert a persisted conversation into DPO (Direct Preference Optimization) JSONL lines.
///
/// Produces one preference pair per `RegenerationRecord`. Returns an empty vec
/// if no regeneration records exist.
///
/// This is a pure function with no side effects.
///
/// Phases:
/// 1. Deserialize message history and regeneration records
/// 2. For each record, build prompt prefix + chosen/rejected pair
pub fn conversation_to_dpo_jsonl(
    conversation: &ConversationData,
    model_config: Option<&ModelConfig>,
) -> Result<Vec<serde_json::Value>> {
    // PHASE 1: Deserialize
    let history: Vec<Message> = serde_json::from_str(&conversation.message_history)
        .context("Failed to parse message_history")?;
    let regeneration_records: Vec<RegenerationRecord> =
        serde_json::from_str(&conversation.regeneration_records).unwrap_or_default();

    if regeneration_records.is_empty() {
        return Ok(Vec::new());
    }

    // PHASE 2: Build preference pairs
    let mut results = Vec::with_capacity(regeneration_records.len());

    for record in &regeneration_records {
        let (prompt, chosen) = match record.turn_user_index {
            Some(u) if history.get(u).is_some_and(is_user_text) => {
                // Prompt: the history up to and including the user message
                // that started the regenerated turn.
                let prompt = messages_to_chatml_prefix(&history, u + 1, model_config);
                // Chosen: the turn's final answer, the last assistant text
                // before the next user text message. A turn that produced no
                // text (a failed or stopped regeneration) gives no pair.
                let turn_end = history[u + 1..]
                    .iter()
                    .position(is_user_text)
                    .map_or(history.len(), |i| u + 1 + i);
                let Some(chosen) =
                    history[u + 1..turn_end]
                        .iter()
                        .rev()
                        .find_map(|msg| match msg {
                            Message::Assistant(rig_core::message::AssistantMessage {
                                content,
                                ..
                            }) => Some(extract_assistant_text(content)).filter(|t| !t.is_empty()),
                            _ => None,
                        })
                else {
                    continue;
                };
                (prompt, chosen)
            }
            _ => legacy_dpo_prompt_and_chosen(&history, record, model_config),
        };

        // Rejected: the original text before regeneration
        let rejected = &record.original_text;

        results.push(serde_json::json!({
            "prompt": prompt,
            "chosen": chosen,
            "rejected": rejected,
            "_conversation_id": conversation.id
        }));
    }

    Ok(results)
}

/// The pair of a record written before `turn_user_index` existed: the
/// prompt is everything before `message_index`, chosen is whatever sits there
/// now.
fn legacy_dpo_prompt_and_chosen(
    history: &[Message],
    record: &RegenerationRecord,
    model_config: Option<&ModelConfig>,
) -> (Vec<serde_json::Value>, String) {
    let prompt = messages_to_chatml_prefix(history, record.message_index, model_config);
    let chosen = history
        .get(record.message_index)
        .map(|msg| match msg {
            Message::Assistant(rig_core::message::AssistantMessage { content, .. }) => {
                extract_assistant_text(content)
            }
            Message::User { content } => extract_user_text_lines(content),
            Message::System { content } => content.clone(),
        })
        .unwrap_or_default();
    (prompt, chosen)
}

/// A user message a person wrote, not a tool result: the same test as the
/// conversation model's `is_user_text_message`.
fn is_user_text(message: &Message) -> bool {
    matches!(message, Message::User { .. }) && !is_tool_result_message(message)
}

/// Extract text-only content from assistant message, stripping tool calls.
fn extract_assistant_text(content: &[AssistantContent]) -> String {
    content
        .iter()
        .filter_map(|ac| match ac {
            AssistantContent::Text(t) => Some(t.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

/// Convert a slice of message history into ChatML-format JSON array.
fn messages_to_chatml_prefix(
    history: &[Message],
    up_to: usize,
    model_config: Option<&ModelConfig>,
) -> Vec<serde_json::Value> {
    let mut messages = Vec::new();

    // Optionally prepend system prompt
    if let Some(cfg) = model_config
        && !cfg.preamble.is_empty()
    {
        messages.push(serde_json::json!({
            "role": "system",
            "content": cfg.preamble
        }));
    }

    for (idx, msg) in history.iter().enumerate().take(up_to) {
        if is_persisted_tool_round_trip(history, idx) {
            continue;
        }
        match msg {
            Message::User { content } => {
                let text = extract_user_text_lines(content);
                if !text.is_empty() {
                    messages.push(serde_json::json!({
                        "role": "user",
                        "content": text
                    }));
                }
            }
            Message::Assistant(rig_core::message::AssistantMessage { content, .. }) => {
                let text = extract_assistant_text(content);
                if !text.is_empty() {
                    messages.push(serde_json::json!({
                        "role": "assistant",
                        "content": text
                    }));
                }
            }
            Message::System { content } => {
                if !content.is_empty() {
                    messages.push(serde_json::json!({
                        "role": "system",
                        "content": content
                    }));
                }
            }
        }
    }

    messages
}

/// Parse trace JSON to extract tool call outputs keyed by tool call ID.
fn parse_trace_outputs(trace_json: serde_json::Value) -> HashMap<String, String> {
    let mut outputs = HashMap::new();

    let trace: SystemTrace = match serde_json::from_value(trace_json) {
        Ok(t) => t,
        Err(_) => return outputs,
    };

    for item in &trace.items {
        if let TraceItem::ToolCall(tc) = item
            && let Some(output) = &tc.output
        {
            outputs.insert(tc.id.clone(), output.clone());
        }
    }

    outputs
}

/// Serializes every [`append_jsonl_with_dedup`] in the process: each save
/// spawns a detached task that rewrites the same files, and a read-filter-write
/// that overlaps another loses its update or mixes their lines.
static APPEND_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

/// Gives each temp file of [`append_jsonl_with_dedup`] its own name.
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Append JSONL lines to a file, replacing any existing lines with the same `_conversation_id`.
///
/// Strategy:
/// 1. Read existing file (if any)
/// 2. Filter out lines matching the conversation_id
/// 3. Append new lines
/// 4. Write atomically (temp file + rename)
pub async fn append_jsonl_with_dedup(
    path: &std::path::Path,
    new_lines: &[serde_json::Value],
    conversation_id: &str,
) -> anyhow::Result<()> {
    // Held until after the rename, so no other call reads the file between
    // this call's read and its write.
    let _guard = APPEND_LOCK.lock().await;

    // Read existing content
    let existing = match tokio::fs::read_to_string(path).await {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };

    // Filter out old lines for this conversation_id
    let mut output_lines: Vec<String> = existing
        .lines()
        .filter(|line| {
            if line.trim().is_empty() {
                return false;
            }
            match serde_json::from_str::<serde_json::Value>(line) {
                Ok(val) => {
                    val.get("_conversation_id").and_then(|v| v.as_str()) != Some(conversation_id)
                }
                Err(_) => true, // Keep unparseable lines
            }
        })
        .map(|s| s.to_string())
        .collect();

    // Append new lines
    for val in new_lines {
        output_lines.push(serde_json::to_string(val)?);
    }

    // Write atomically
    let temp_path = path.with_extension(format!(
        "jsonl.{}.{}.tmp",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let content = if output_lines.is_empty() {
        String::new()
    } else {
        output_lines.join("\n") + "\n"
    };
    tokio::fs::write(&temp_path, &content).await?;
    tokio::fs::rename(&temp_path, path).await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::conversation::{MessageFeedback, RegenerationRecord};
    use crate::models::message_types::{ToolCallBlock, ToolCallState, ToolSource};
    use crate::settings::models::models_store::ModelSource;
    use crate::settings::models::providers_store::ProviderType;
    use rig_core::completion::message::Text;
    use std::collections::HashMap;

    fn make_conversation_data(
        id: &str,
        model_id: &str,
        history: Vec<Message>,
        traces: Vec<Option<serde_json::Value>>,
        feedback: Vec<Option<MessageFeedback>>,
        regeneration_records: Vec<RegenerationRecord>,
    ) -> ConversationData {
        ConversationData {
            id: id.to_string(),
            title: "Test".to_string(),
            model_id: model_id.to_string(),
            message_history: serde_json::to_string(&history).unwrap(),
            system_traces: serde_json::to_string(&traces).unwrap(),
            token_usage: "{}".to_string(),
            attachment_paths: "[]".to_string(),
            message_timestamps: "[]".to_string(),
            message_feedback: serde_json::to_string(&feedback).unwrap(),
            regeneration_records: serde_json::to_string(&regeneration_records).unwrap(),
            created_at: 1700000000,
            updated_at: 1700000100,
            working_dir: None,
            agent_task_snapshot: None,
            sync: None,
            placement: None,
            remote_version: None,
            last_synced_at: None,
            tool_call_count: 0,
            context_tokens: 0,
        }
    }

    fn make_model_config(preamble: &str) -> ModelConfig {
        ModelConfig {
            id: "test-id".to_string(),
            name: "Test Model".to_string(),
            provider_type: ProviderType::OpenRouter,
            model_identifier: "claude-sonnet-4-20250514".to_string(),
            temperature: 0.7,
            preamble: preamble.to_string(),
            max_tokens: None,
            top_p: None,
            extra_params: HashMap::new(),
            cost_per_million_input_tokens: None,
            cost_per_million_output_tokens: None,
            cost_per_million_cache_read_tokens: None,
            cost_per_million_cache_write_tokens: None,
            supports_images: true,
            supports_pdf: true,
            supports_temperature: true,
            max_context_window: None,
            source: ModelSource::User,
            is_favorite: false,
            is_default: false,
        }
    }

    fn user_message(text: &str) -> Message {
        Message::User {
            content: vec![UserContent::Text(Text::new(text.to_string()))],
        }
    }

    fn assistant_message(text: &str) -> Message {
        Message::Assistant(rig_core::message::AssistantMessage::new(vec![
            AssistantContent::Text(Text::new(text.to_string())),
        ]))
    }

    // ── SFT tests ─────────────────────────────────────────────────────

    #[test]
    fn sft_basic_conversation() {
        let conv = make_conversation_data(
            "conv-1",
            "m",
            vec![user_message("Hello!"), assistant_message("Hi there!")],
            vec![None, None],
            vec![None, None],
            vec![],
        );
        let opts = SftExportOptions::default();
        let result = conversation_to_sft_jsonl(&conv, None, &opts).unwrap();
        let val = result.unwrap();

        assert_eq!(val["_conversation_id"], "conv-1");
        let messages = val["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["content"], "Hello!");
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["content"], "Hi there!");
    }

    #[test]
    fn sft_with_system_prompt() {
        let conv = make_conversation_data(
            "conv-1",
            "m",
            vec![user_message("Hello!"), assistant_message("Hi!")],
            vec![None, None],
            vec![None, None],
            vec![],
        );
        let cfg = make_model_config("You are a helpful assistant.");
        let opts = SftExportOptions {
            include_system_prompt: true,
            ..Default::default()
        };
        let result = conversation_to_sft_jsonl(&conv, Some(&cfg), &opts).unwrap();
        let val = result.unwrap();

        let messages = val["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[0]["content"], "You are a helpful assistant.");
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(messages[2]["role"], "assistant");
    }

    #[test]
    fn sft_without_system_prompt_when_disabled() {
        let conv = make_conversation_data(
            "conv-1",
            "m",
            vec![user_message("Hello!"), assistant_message("Hi!")],
            vec![None, None],
            vec![None, None],
            vec![],
        );
        let cfg = make_model_config("You are a helpful assistant.");
        let opts = SftExportOptions {
            include_system_prompt: false,
            ..Default::default()
        };
        let result = conversation_to_sft_jsonl(&conv, Some(&cfg), &opts).unwrap();
        let val = result.unwrap();

        let messages = val["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "user");
    }

    #[test]
    fn sft_no_system_prompt_when_preamble_empty() {
        let conv = make_conversation_data(
            "conv-1",
            "m",
            vec![user_message("Hello!"), assistant_message("Hi!")],
            vec![None, None],
            vec![None, None],
            vec![],
        );
        let cfg = make_model_config("");
        let opts = SftExportOptions {
            include_system_prompt: true,
            ..Default::default()
        };
        let result = conversation_to_sft_jsonl(&conv, Some(&cfg), &opts).unwrap();
        let val = result.unwrap();

        let messages = val["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "user");
    }

    #[test]
    fn sft_min_messages_filter() {
        let conv = make_conversation_data(
            "conv-1",
            "m",
            vec![user_message("Hi")],
            vec![None],
            vec![None],
            vec![],
        );
        let opts = SftExportOptions {
            min_messages: 2,
            ..Default::default()
        };
        let result = conversation_to_sft_jsonl(&conv, None, &opts).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn sft_strips_multimodal_content() {
        use rig_core::completion::message::{DocumentSourceKind, Image, ImageMediaType};

        let user_content = vec![
            UserContent::Text(Text::new("Look at this")),
            UserContent::Image(Image {
                data: DocumentSourceKind::Base64("fake-base64".to_string()),
                media_type: Some(ImageMediaType::JPEG),
                detail: None,
                ..Default::default()
            }),
        ];

        let history = vec![
            Message::User {
                content: user_content,
            },
            assistant_message("I see the image"),
        ];

        let conv = make_conversation_data(
            "conv-1",
            "m",
            history,
            vec![None, None],
            vec![None, None],
            vec![],
        );
        let opts = SftExportOptions::default();
        let result = conversation_to_sft_jsonl(&conv, None, &opts).unwrap();
        let val = result.unwrap();

        let messages = val["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["content"], "Look at this");
    }

    #[test]
    fn sft_includes_tool_calls() {
        use rig_core::completion::message::{CallId, ToolCall, ToolFunction};

        let trace = crate::models::message_types::SystemTrace {
            items: vec![TraceItem::ToolCall(ToolCallBlock {
                id: "call_abc".to_string(),
                tool_name: "read_file".to_string(),
                display_name: "read_file".to_string(),
                input: "{}".to_string(),
                output: Some("file contents".to_string()),
                output_preview: None,
                state: ToolCallState::Success,
                duration: None,
                text_before: String::new(),
                source: ToolSource::Local,
                execution_engine: None,
            })],
            total_duration: None,
            active_tool_index: None,
        };

        let history = vec![
            user_message("Read the file"),
            Message::Assistant(rig_core::message::AssistantMessage::new(vec![
                AssistantContent::ToolCall(ToolCall::new(
                    CallId::from_wire("call_abc"),
                    ToolFunction::new(
                        crate::testing::tool_name("read_file"),
                        serde_json::json!({"path": "/tmp/file.txt"}),
                    ),
                )),
                AssistantContent::Text(Text::new("Here is the file")),
            ])),
        ];

        let conv = make_conversation_data(
            "conv-1",
            "m",
            history,
            vec![None, Some(serde_json::to_value(&trace).unwrap())],
            vec![None, None],
            vec![],
        );
        let opts = SftExportOptions {
            include_tool_calls: true,
            ..Default::default()
        };
        let result = conversation_to_sft_jsonl(&conv, None, &opts).unwrap();
        let val = result.unwrap();

        let messages = val["messages"].as_array().unwrap();
        // user + assistant (with tool_calls) + tool result = 3
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["tool_calls"][0]["id"], "call_abc");
        assert_eq!(messages[1]["content"], "Here is the file");
        assert_eq!(messages[2]["role"], "tool");
        assert_eq!(messages[2]["tool_call_id"], "call_abc");
        assert_eq!(messages[2]["content"], "file contents");
    }

    /// Tool round-trips persisted with the turn (AGE-247) are not ChatML
    /// turns: the tool messages come from the trace, and the text an
    /// assistant wrote before calling a tool must not become its own turn.
    #[test]
    fn sft_skips_persisted_tool_round_trips() {
        let history = vec![
            user_message("Read the file"),
            Message::Assistant(rig_core::message::AssistantMessage::new(vec![
                AssistantContent::text("Let me look."),
                AssistantContent::tool_call(
                    "call-1",
                    crate::testing::tool_name("read_file"),
                    serde_json::json!({}),
                ),
            ])),
            Message::tool_result(
                rig_core::message::CallId::from_wire("call-1"),
                crate::testing::tool_name("read_file"),
                "file contents",
            ),
            assistant_message("Let me look.\n\nHere is the file"),
        ];
        let conv = make_conversation_data(
            "conv-1",
            "m",
            history,
            vec![None, None, None, None],
            vec![None, None, None, None],
            vec![RegenerationRecord {
                message_index: 3,
                original_text: "Old".to_string(),
                original_timestamp: 1700000000,
                regeneration_timestamp: 1700000010,
                turn_user_index: None,
            }],
        );

        let sft = conversation_to_sft_jsonl(&conv, None, &SftExportOptions::default())
            .unwrap()
            .unwrap();
        let messages = sft["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[1]["content"], "Let me look.\n\nHere is the file");

        let dpo = conversation_to_dpo_jsonl(&conv, None).unwrap();
        let prompt = dpo[0]["prompt"].as_array().unwrap();
        assert_eq!(prompt.len(), 1);
        assert_eq!(prompt[0]["role"], "user");
    }

    #[test]
    fn sft_empty_conversation_returns_none() {
        let conv = make_conversation_data("conv-1", "m", vec![], vec![], vec![], vec![]);
        let opts = SftExportOptions::default();
        let result = conversation_to_sft_jsonl(&conv, None, &opts).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn sft_conversation_id_present() {
        let conv = make_conversation_data(
            "my-unique-id",
            "m",
            vec![user_message("Hi"), assistant_message("Hello")],
            vec![None, None],
            vec![None, None],
            vec![],
        );
        let opts = SftExportOptions::default();
        let result = conversation_to_sft_jsonl(&conv, None, &opts).unwrap();
        let val = result.unwrap();
        assert_eq!(val["_conversation_id"], "my-unique-id");
    }

    // ── DPO tests ─────────────────────────────────────────────────────

    #[test]
    fn dpo_no_regenerations_returns_empty() {
        let conv = make_conversation_data(
            "conv-1",
            "m",
            vec![user_message("Hi"), assistant_message("Hello")],
            vec![None, None],
            vec![None, None],
            vec![],
        );
        let result = conversation_to_dpo_jsonl(&conv, None).unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn dpo_produces_preference_pair() {
        let conv = make_conversation_data(
            "conv-1",
            "m",
            vec![user_message("Hi"), assistant_message("New response")],
            vec![None, None],
            vec![None, None],
            vec![RegenerationRecord {
                message_index: 1,
                original_text: "Old response".to_string(),
                original_timestamp: 1700000000,
                regeneration_timestamp: 1700000010,
                turn_user_index: None,
            }],
        );
        let result = conversation_to_dpo_jsonl(&conv, None).unwrap();
        assert_eq!(result.len(), 1);

        let pair = &result[0];
        assert_eq!(pair["chosen"], "New response");
        assert_eq!(pair["rejected"], "Old response");
        assert_eq!(pair["_conversation_id"], "conv-1");

        let prompt = pair["prompt"].as_array().unwrap();
        assert_eq!(prompt.len(), 1);
        assert_eq!(prompt[0]["role"], "user");
        assert_eq!(prompt[0]["content"], "Hi");
    }

    #[test]
    fn dpo_with_system_prompt() {
        let conv = make_conversation_data(
            "conv-1",
            "m",
            vec![user_message("Hi"), assistant_message("New response")],
            vec![None, None],
            vec![None, None],
            vec![RegenerationRecord {
                message_index: 1,
                original_text: "Old response".to_string(),
                original_timestamp: 1700000000,
                regeneration_timestamp: 1700000010,
                turn_user_index: None,
            }],
        );
        let cfg = make_model_config("Be helpful.");
        let result = conversation_to_dpo_jsonl(&conv, Some(&cfg)).unwrap();
        assert_eq!(result.len(), 1);

        let prompt = result[0]["prompt"].as_array().unwrap();
        assert_eq!(prompt.len(), 2);
        assert_eq!(prompt[0]["role"], "system");
        assert_eq!(prompt[0]["content"], "Be helpful.");
        assert_eq!(prompt[1]["role"], "user");
    }

    #[test]
    fn dpo_multiple_regenerations() {
        let conv = make_conversation_data(
            "conv-1",
            "m",
            vec![
                user_message("Hi"),
                assistant_message("Response v3"),
                user_message("Follow up"),
                assistant_message("Another response"),
            ],
            vec![None, None, None, None],
            vec![None, None, None, None],
            vec![
                RegenerationRecord {
                    message_index: 1,
                    original_text: "Response v1".to_string(),
                    original_timestamp: 1700000000,
                    regeneration_timestamp: 1700000010,
                    turn_user_index: None,
                },
                RegenerationRecord {
                    message_index: 1,
                    original_text: "Response v2".to_string(),
                    original_timestamp: 1700000010,
                    regeneration_timestamp: 1700000020,
                    turn_user_index: None,
                },
            ],
        );
        let result = conversation_to_dpo_jsonl(&conv, None).unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0]["rejected"], "Response v1");
        assert_eq!(result[0]["chosen"], "Response v3");
        assert_eq!(result[1]["rejected"], "Response v2");
        assert_eq!(result[1]["chosen"], "Response v3");
    }

    #[test]
    fn dpo_conversation_id_present() {
        let conv = make_conversation_data(
            "my-dpo-id",
            "m",
            vec![user_message("Hi"), assistant_message("New")],
            vec![None, None],
            vec![None, None],
            vec![RegenerationRecord {
                message_index: 1,
                original_text: "Old".to_string(),
                original_timestamp: 1700000000,
                regeneration_timestamp: 1700000010,
                turn_user_index: None,
            }],
        );
        let result = conversation_to_dpo_jsonl(&conv, None).unwrap();
        assert_eq!(result[0]["_conversation_id"], "my-dpo-id");
    }

    #[test]
    fn malformed_message_history_returns_err() {
        let conv = ConversationData {
            id: "id".to_string(),
            title: "Test".to_string(),
            model_id: "m".to_string(),
            message_history: "not json".to_string(),
            system_traces: "[]".to_string(),
            token_usage: "{}".to_string(),
            attachment_paths: "[]".to_string(),
            message_timestamps: "[]".to_string(),
            message_feedback: "[]".to_string(),
            regeneration_records: "[]".to_string(),
            created_at: 0,
            updated_at: 0,
            working_dir: None,
            agent_task_snapshot: None,
            sync: None,
            placement: None,
            remote_version: None,
            last_synced_at: None,
            tool_call_count: 0,
            context_tokens: 0,
        };
        let opts = SftExportOptions::default();
        assert!(conversation_to_sft_jsonl(&conv, None, &opts).is_err());
        assert!(conversation_to_dpo_jsonl(&conv, None).is_err());
    }

    // -------------------------------------------------------------------
    // DPO pairs read the regenerated turn, not a fixed index (AGE-3591)
    // -------------------------------------------------------------------

    fn tool_call_message(id: &str) -> Message {
        Message::Assistant(rig_core::message::AssistantMessage::new(vec![
            AssistantContent::tool_call(
                id,
                crate::testing::tool_name("read_file"),
                serde_json::json!({}),
            ),
        ]))
    }

    fn tool_result_message(id: &str) -> Message {
        Message::tool_result(
            rig_core::message::CallId::from_wire(id),
            crate::testing::tool_name("read_file"),
            "file contents",
        )
    }

    fn turn_record(message_index: usize, turn_user_index: Option<usize>) -> RegenerationRecord {
        RegenerationRecord {
            message_index,
            original_text: "old".to_string(),
            original_timestamp: 1700000000,
            regeneration_timestamp: 1700000010,
            turn_user_index,
        }
    }

    fn dpo_of(history: Vec<Message>, record: RegenerationRecord) -> Vec<serde_json::Value> {
        let n = history.len();
        let conv = make_conversation_data(
            "conv-1",
            "m",
            history,
            vec![None; n],
            vec![None; n],
            vec![record],
        );
        conversation_to_dpo_jsonl(&conv, None).unwrap()
    }

    #[test]
    fn dpo_chosen_is_the_turn_answer_after_tool_round_trips() {
        let history = vec![
            user_message("Question"),
            tool_call_message("call-1"),
            tool_result_message("call-1"),
            assistant_message("new"),
            user_message("thanks"),
            assistant_message("welcome"),
        ];
        let rows = dpo_of(history, turn_record(1, Some(0)));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["chosen"], "new");
        assert_eq!(rows[0]["rejected"], "old");
        let prompt = rows[0]["prompt"].as_array().unwrap();
        let last = prompt.last().unwrap();
        assert_eq!(last["role"], "user");
        assert_eq!(last["content"], "Question");
        assert!(!serde_json::to_string(prompt).unwrap().contains("new"));
    }

    #[test]
    fn dpo_chosen_is_not_a_later_turn_when_the_new_turn_is_shorter() {
        // The old turn had a tool round-trip (record index 3); the new one
        // answered directly, and the user went on.
        let history = vec![
            user_message("Question"),
            assistant_message("new"),
            user_message("thanks"),
            assistant_message("welcome"),
        ];
        let rows = dpo_of(history, turn_record(3, Some(0)));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["chosen"], "new");
        let prompt = rows[0]["prompt"].as_array().unwrap();
        assert_eq!(prompt.len(), 1);
        assert_eq!(prompt[0]["content"], "Question");
    }

    #[test]
    fn dpo_turn_without_assistant_text_gives_no_row() {
        // A stopped or failed regeneration: nothing after the user message.
        let rows = dpo_of(vec![user_message("Question")], turn_record(1, Some(0)));
        assert!(rows.is_empty());

        // Only an empty answer before the next user message.
        let rows = dpo_of(
            vec![
                user_message("Question"),
                assistant_message(""),
                user_message("hello?"),
                assistant_message("hi"),
            ],
            turn_record(1, Some(0)),
        );
        assert!(rows.is_empty());
    }

    #[test]
    fn dpo_record_without_turn_user_index_exports_as_before() {
        let json = r#"[{"message_index":1,"original_text":"old","original_timestamp":1700000000,"regeneration_timestamp":1700000010}]"#;
        let records: Vec<RegenerationRecord> = serde_json::from_str(json).unwrap();
        assert_eq!(records[0].turn_user_index, None);

        let rows = dpo_of(
            vec![user_message("Question"), assistant_message("new")],
            records[0].clone(),
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["chosen"], "new");
        assert_eq!(rows[0]["rejected"], "old");
        assert_eq!(rows[0]["prompt"].as_array().unwrap().len(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn concurrent_appends_keep_every_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sft.jsonl");
        let payload = "x".repeat(1024 * 1024);

        let calls = (0..50).map(|i| {
            let path = path.clone();
            let payload = payload.clone();
            tokio::spawn(async move {
                let id = format!("conv-{i}");
                let line = serde_json::json!({ "_conversation_id": id, "payload": payload });
                append_jsonl_with_dedup(&path, &[line], &id).await
            })
        });
        for result in futures::future::join_all(calls).await {
            result.unwrap().unwrap();
        }

        let content = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 50);
        let mut ids: Vec<String> = lines
            .iter()
            .map(|line| {
                let val: serde_json::Value = serde_json::from_str(line).unwrap();
                val["_conversation_id"].as_str().unwrap().to_string()
            })
            .collect();
        ids.sort();
        let mut expected: Vec<String> = (0..50).map(|i| format!("conv-{i}")).collect();
        expected.sort();
        assert_eq!(ids, expected);
    }
}
