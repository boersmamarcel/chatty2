/// AGE-917: a request denied the moment it is raised puts its request
/// and its resolution on the two channels back to back; whichever the
/// stream's `select!` picks, the request must be emitted first.
#[test]
fn a_resolution_is_preceded_by_the_requests_already_queued() {
    use crate::models::execution_approval_store::{
        ApprovalDetail, ApprovalNotification, ApprovalResolution,
    };
    use crate::services::StreamChunk;

    let (approval_tx, mut approval_rx) = tokio::sync::mpsc::unbounded_channel();
    approval_tx
        .send(ApprovalNotification {
            id: "a1".into(),
            command: "[shell] echo hi".into(),
            is_sandboxed: false,
            detail: ApprovalDetail::exec("[shell] echo hi"),
        })
        .unwrap();
    let chunks = super::requests_before_resolution(
        &mut approval_rx,
        ApprovalResolution {
            id: "a1".into(),
            approved: false,
        },
    );
    assert!(matches!(
        chunks.as_slice(),
        [
            StreamChunk::ApprovalRequested { id: requested, .. },
            StreamChunk::ApprovalResolved { id: resolved, approved: false },
        ] if requested == "a1" && resolved == "a1"
    ));
}

use rig_agent::agent::CompletionCall;
use rig_core::ProviderResponseError;
use rig_core::completion::message::{
    CallId, ToolCall, ToolFunction, ToolResult, ToolResultContent,
};
use rig_core::error::ProviderError;
use rig_core::streaming::{Item, Part, PartKind, StreamEvent};
use std::sync::Arc;

use super::{
    BUDGET_SPENT_NOTE, IMAGE_UNSUPPORTED_NOTE, Message, MultiTurnStreamItem, PromptError,
    RequestRecorder, StreamChunk, StreamErrorKind, UsageClock, UsageSemantics,
    WRAP_UP_TOOL_CALL_STOP, budget_spent_end, classify_streaming_error, failed_run_messages,
    map_item, map_stream_result, normalize_usage, streamed_tool_result_to_text,
    strip_unsupported_images, tool_result_looks_like_error,
};

/// The usage rig 0.46 reads off an OpenRouter chat completion whose
/// `usage` block is `usage`, through chatty's own OpenRouter client.
async fn openrouter_usage(usage: serde_json::Value) -> rig_core::completion::Usage {
    use crate::settings::models::models_store::ModelConfig;
    use crate::settings::models::providers_store::{ProviderConfig, ProviderType};
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "gen-1",
            "object": "chat.completion",
            "created": 0,
            "model": "m",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "hi"},
                "finish_reason": "stop",
            }],
            "usage": usage,
        })))
        .mount(&server)
        .await;
    let model = ModelConfig::new("m".into(), "m".into(), ProviderType::OpenRouter, "m".into());
    let provider = ProviderConfig::new("or".into(), ProviderType::OpenRouter)
        .with_api_key("k".into())
        .with_base_url(format!("{}/v1", server.uri()));
    crate::factories::agent_factory::completion_model(&model, &provider)
        .unwrap()
        .for_request(false)
        .call(rig_core::completion::CompletionRequest::new(Message::user(
            "hi",
        )))
        .await
        .expect("the fake server answers")
        .usage
}

fn status_error(code: u16) -> PromptError {
    PromptError::Provider(ProviderError::ProviderResponse(ProviderResponseError::new(
        reqwest::StatusCode::from_u16(code).unwrap(),
        "{}",
    )))
}

fn response_error(message: &str) -> PromptError {
    PromptError::Provider(ProviderError::Response(message.to_string()))
}
use rig_core::message::{Image, UserContent};

// ── AGE image-input-on-text-only-model guard ─────────────────────────────

#[test]
fn supported_model_passes_images_through_unchanged() {
    let contents = vec![UserContent::Image(Image::default())];
    let history = vec![Message::User {
        content: vec![UserContent::Image(Image::default())],
    }];

    let (history, contents) = strip_unsupported_images(history, contents, true);

    assert!(matches!(contents[0], UserContent::Image(_)));
    let Message::User { content } = &history[0] else {
        panic!("expected a user message");
    };
    assert!(matches!(content[0], UserContent::Image(_)));
}

#[test]
fn unsupported_model_replaces_a_new_message_image_with_a_note() {
    let contents = vec![UserContent::Image(Image::default())];

    let (_, contents) = strip_unsupported_images(Vec::new(), contents, false);

    match &contents[0] {
        UserContent::Text(text) => assert_eq!(text.text, IMAGE_UNSUPPORTED_NOTE),
        other => panic!("expected the image to become a text note, got {other:?}"),
    }
}

#[test]
fn unsupported_model_replaces_a_history_image_with_a_note() {
    let history = vec![Message::User {
        content: vec![UserContent::Image(Image::default())],
    }];

    let (history, _) = strip_unsupported_images(history, Vec::new(), false);

    let Message::User { content } = &history[0] else {
        panic!("expected a user message");
    };
    match &content[0] {
        UserContent::Text(text) => assert_eq!(text.text, IMAGE_UNSUPPORTED_NOTE),
        other => panic!("expected the image to become a text note, got {other:?}"),
    }
}

#[test]
fn unsupported_model_replaces_a_tool_result_image_with_a_note() {
    let tool_result = ToolResult {
        call: CallId::from_wire("call-1"),
        name: crate::testing::tool_name("pdf_to_image"),
        content: vec![ToolResultContent::Image(Image::default())],
        is_error: false,
    };
    let history = vec![Message::User {
        content: vec![UserContent::ToolResult(tool_result)],
    }];

    let (history, _) = strip_unsupported_images(history, Vec::new(), false);

    let Message::User { content } = &history[0] else {
        panic!("expected a user message");
    };
    let UserContent::ToolResult(result) = &content[0] else {
        panic!("expected a tool result");
    };
    match &result.content[0] {
        ToolResultContent::Text(text) => assert_eq!(text.text, IMAGE_UNSUPPORTED_NOTE),
        other => panic!("expected the image to become a text note, got {other:?}"),
    }
}

/// Anthropic reports `input_tokens` without the cached share; OpenAI-style
/// usage reports it inside `prompt_tokens`. The same activity must yield
/// the same normalised record either way, or the hit rate would mean
/// something different per provider.
#[test]
fn usage_normalisation_agrees_across_provider_conventions() {
    let mut anthropic = rig_core::completion::Usage::new();
    anthropic.input_tokens = Some(200);
    anthropic.cached_input_tokens = Some(9_000);
    anthropic.cache_creation_input_tokens = Some(800);
    anthropic.output_tokens = Some(30);

    let mut openai_style = rig_core::completion::Usage::new();
    openai_style.input_tokens = Some(200 + 9_000 + 800);
    openai_style.cached_input_tokens = Some(9_000);
    openai_style.cache_creation_input_tokens = Some(800);
    openai_style.output_tokens = Some(30);

    let a = normalize_usage(UsageSemantics::InputExcludesCache, 2, &anthropic);
    let o = normalize_usage(UsageSemantics::InputIncludesCache, 2, &openai_style);
    assert_eq!(a, o);
    assert_eq!(a.input_tokens, 200);
    assert_eq!(a.cache_read_tokens, 9_000);
    assert_eq!(a.cache_write_tokens, 800);
    assert_eq!(a.prompt_tokens(), 10_000);
    assert_eq!(a.cache_hit_rate(), Some(0.9));
    assert_eq!(a.turn, 2);
}

/// The wire field the hit rate actually comes from. The two tests above
/// start from an already-parsed `Usage`, so neither would notice
/// OpenRouter (or rig's mapping of it) moving `cached_tokens` — and a
/// silently-zero cache read is indistinguishable from a cache that is not
/// working, which is the thing ADR-0010's threshold is measured against
/// (AGE-278).
#[tokio::test]
async fn openrouter_cached_tokens_reach_the_normalised_record() {
    let reported = openrouter_usage(
        serde_json::from_str(
            r#"{"prompt_tokens":5000,"completion_tokens":120,"total_tokens":5120,
            "prompt_tokens_details":{"cached_tokens":1200,"cache_write_tokens":300}}"#,
        )
        .unwrap(),
    )
    .await;
    let call = normalize_usage(UsageSemantics::InputIncludesCache, 1, &reported);
    assert_eq!(call.cache_read_tokens, 1_200);
    assert_eq!(call.cache_write_tokens, 300);
    // OpenRouter counts both inside `prompt_tokens`; chatty stores the
    // uncached share, so the three still add back to the whole prompt.
    assert_eq!(call.input_tokens, 3_500);
    assert_eq!(call.prompt_tokens(), 5_000);

    let uncached = openrouter_usage(
        serde_json::from_str(
            r#"{"prompt_tokens":5000,"completion_tokens":120,"total_tokens":5120}"#,
        )
        .unwrap(),
    )
    .await;
    let call = normalize_usage(UsageSemantics::InputIncludesCache, 1, &uncached);
    assert_eq!(call.cache_read_tokens, 0);
    assert_eq!(call.input_tokens, 5_000);
    assert_eq!(call.cache_hit_rate(), Some(0.0));
}

/// Reasoning tokens reach the per-call record, where the headless usage
/// file sums them (they are part of `output_tokens`, not on top of it).
#[tokio::test]
async fn reasoning_tokens_reach_the_normalised_record() {
    let reported = openrouter_usage(
        serde_json::from_str(
            r#"{"prompt_tokens":50,"completion_tokens":40,"total_tokens":90,
            "completion_tokens_details":{"reasoning_tokens":25}}"#,
        )
        .unwrap(),
    )
    .await;
    let call = normalize_usage(UsageSemantics::InputIncludesCache, 1, &reported);
    assert_eq!(call.reasoning_tokens, 25);
    assert_eq!(call.output_tokens, 40);
}

/// AGE-1151: rig 0.46 reports a counter the provider left out as
/// `None`, where rig 0.42 reported zero; chatty's record still counts it
/// as zero.
#[test]
fn an_unreported_counter_counts_as_zero() {
    let mut partial = rig_core::completion::Usage::new();
    partial.input_tokens = Some(120);
    assert_eq!(partial.output_tokens, None);
    let call = normalize_usage(UsageSemantics::InputIncludesCache, 1, &partial);
    assert_eq!(
        (
            call.input_tokens,
            call.output_tokens,
            call.cache_read_tokens,
            call.cache_write_tokens,
            call.reasoning_tokens
        ),
        (120, 0, 0, 0, 0)
    );
    let none = normalize_usage(
        UsageSemantics::InputExcludesCache,
        0,
        &rig_core::completion::Usage::new(),
    );
    assert_eq!(
        none,
        normalize_usage(UsageSemantics::InputExcludesCache, 0, &{
            let mut zero = rig_core::completion::Usage::new();
            zero.input_tokens = Some(0);
            zero.output_tokens = Some(0);
            zero
        })
    );
}

#[test]
fn usage_normalisation_never_underflows_on_inconsistent_counts() {
    let mut odd = rig_core::completion::Usage::new();
    odd.input_tokens = Some(10);
    odd.cached_input_tokens = Some(50);
    let n = normalize_usage(UsageSemantics::InputIncludesCache, 1, &odd);
    assert_eq!(n.input_tokens, 0);
    assert_eq!(n.cache_read_tokens, 50);
}

#[test]
fn tool_result_looks_like_error_detects_rig_redacted_failures() {
    assert!(tool_result_looks_like_error("the tool failed"));
    assert!(tool_result_looks_like_error(
        "Error: Data array must not be empty"
    ));
    assert!(!tool_result_looks_like_error(
        r#"{"saved_path":"charts/sales.png"}"#
    ));
}

#[test]
fn streamed_tool_result_serializes_json_payload_for_ui() {
    let tool_result = ToolResult {
        call: CallId::from_wire("call-1"),
        name: crate::testing::tool_name("query_data"),
        content: vec![ToolResultContent::json(serde_json::json!({
            "markdown_table": "| a |\n| --- |\n| 1 |",
            "preview": {
                "title": "query_data",
                "columns": [{"name": "a", "data_type": "INTEGER"}],
                "rows": [["1"]],
                "row_count": 1,
                "truncated": false,
                "source": {"kind": "query", "sql": "SELECT 1"}
            }
        }))],
        is_error: false,
    };

    let text = streamed_tool_result_to_text(&tool_result);
    assert!(text.contains("\"preview\""));
    assert!(text.contains("\"rows\""));
    assert!(!text.contains("[JSON result]"));
}

// -----------------------------------------------------------------
// map_item (AGE-210 / finding B6)
// -----------------------------------------------------------------

#[test]
fn map_item_maps_text() {
    let item = MultiTurnStreamItem::StreamAssistantItem(Item::Event(StreamEvent::Text {
        part: Part::new(0),
        text: "hello".into(),
    }));
    let chunks = map_item(item, UsageSemantics::InputIncludesCache);
    assert_eq!(chunks.len(), 1);
    assert!(matches!(&chunks[0], StreamChunk::Text(t) if t == "hello"));
}

/// AGE-453: a thinking model streams `reasoning_content` deltas for
/// minutes before its first answer token. Each must reach the stream
/// loop as a chunk, or the stall watchdog ends the turn as "stopped
/// responding" while the provider is busy the whole time.
#[test]
fn map_item_maps_reasoning_delta_to_a_chunk() {
    let item = MultiTurnStreamItem::StreamAssistantItem(Item::Event(StreamEvent::Reasoning {
        part: Part::new(0),
        text: "Let me think".into(),
    }));
    let chunks = map_item(item, UsageSemantics::InputIncludesCache);
    assert_eq!(chunks.len(), 1);
    assert!(matches!(&chunks[0], StreamChunk::Reasoning(t) if t == "Let me think"));
}

/// AGE-453: the arguments of a long tool call (a whole file for
/// `write_file`) stream for as long as the model takes to write them;
/// the completed `ToolCall` only arrives at the end. The deltas must
/// count as activity in the meantime.
#[test]
fn map_item_maps_tool_call_delta_to_a_chunk() {
    for event in [
        StreamEvent::Start {
            part: Part::new(0),
            kind: PartKind::ToolCall,
            name: Some(crate::testing::tool_name("write_file")),
        },
        StreamEvent::Arguments {
            part: Part::new(0),
            json: "{\"path\": \"src/".into(),
        },
    ] {
        let item = MultiTurnStreamItem::StreamAssistantItem(Item::Event(event));
        let chunks = map_item(item, UsageSemantics::InputIncludesCache);
        assert_eq!(chunks.len(), 1);
        assert!(matches!(&chunks[0], StreamChunk::ToolCallDelta));
    }
}

/// rig 0.46 reports a call once history holds it (a projection of
/// committed history, AGE-1151); its one id is the provider's.
#[test]
fn map_item_tool_call_uses_the_provider_call_id() {
    let tool_call = ToolCall::from_wire(
        "call-99",
        ToolFunction::new(
            crate::testing::tool_name("read_file"),
            serde_json::json!({"path": "README.md"}),
        ),
    );
    let item = MultiTurnStreamItem::ToolCall { tool_call };
    let chunks = map_item(item, UsageSemantics::InputIncludesCache);
    assert_eq!(chunks.len(), 2);
    assert!(matches!(
        &chunks[0],
        StreamChunk::ToolCallStarted { id, name }
            if id == "call-99" && name == "read_file"
    ));
    assert!(matches!(
        &chunks[1],
        StreamChunk::ToolCallInput { id, arguments }
            if id == "call-99" && arguments.contains("README.md")
    ));
}

#[test]
fn map_item_tool_call_without_a_provider_id_uses_rigs_own() {
    let local = rig_core::message::LocalCallId::new();
    let tool_call = ToolCall::new(
        CallId::Local(local),
        ToolFunction::new(
            crate::testing::tool_name("search_code"),
            serde_json::json!({}),
        ),
    );
    let item = MultiTurnStreamItem::ToolCall { tool_call };
    let chunks = map_item(item, UsageSemantics::InputIncludesCache);
    assert!(matches!(
        &chunks[0],
        StreamChunk::ToolCallStarted { id, .. } if *id == local.to_string()
    ));
}

#[test]
fn map_item_tool_result_text_is_success() {
    let tool_result = ToolResult {
        call: CallId::from_wire("call-1"),
        name: crate::testing::tool_name("read_file"),
        content: vec![ToolResultContent::text("# Chatty")],
        is_error: false,
    };
    let item = MultiTurnStreamItem::ToolResult { tool_result };
    let chunks = map_item(item, UsageSemantics::InputIncludesCache);
    assert_eq!(chunks.len(), 1);
    assert!(matches!(
        &chunks[0],
        StreamChunk::ToolCallResult { id, result }
            if id == "call-1" && result == "# Chatty"
    ));
}

#[test]
fn map_item_tool_result_error_prefix_becomes_tool_call_error() {
    let tool_result = ToolResult {
        call: CallId::from_wire("call-1"),
        name: crate::testing::tool_name("run_shell"),
        content: vec![ToolResultContent::text(
            "Error: run_shell: exited with status 1",
        )],
        is_error: false,
    };
    let item = MultiTurnStreamItem::ToolResult { tool_result };
    let chunks = map_item(item, UsageSemantics::InputIncludesCache);
    assert_eq!(chunks.len(), 1);
    assert!(matches!(
        &chunks[0],
        StreamChunk::ToolCallError { id, error }
            if id == "call-1" && error.starts_with("Error:")
    ));
}

#[test]
fn map_item_tool_result_json_is_serialised_to_text() {
    let tool_result = ToolResult {
        call: CallId::from_wire("call-1"),
        name: crate::testing::tool_name("query_data"),
        content: vec![ToolResultContent::json(serde_json::json!({"rows": 1}))],
        is_error: false,
    };
    let item = MultiTurnStreamItem::ToolResult { tool_result };
    let chunks = map_item(item, UsageSemantics::InputIncludesCache);
    assert!(matches!(
        &chunks[0],
        StreamChunk::ToolCallResult { result, .. } if result.contains("\"rows\"")
    ));
}

#[test]
fn map_item_completion_call_turn_is_one_based() {
    let item = MultiTurnStreamItem::CompletionCall(CompletionCall::new(
        1,
        rig_core::completion::Usage::new(),
        serde_json::Value::Null,
    ));
    let chunks = map_item(item, UsageSemantics::InputIncludesCache);
    assert_eq!(chunks.len(), 1);
    assert!(matches!(
        &chunks[0],
        StreamChunk::ApiCallUsage(usage) if usage.turn == 2
    ));
}

#[test]
fn map_item_final_response_yields_turn_usage() {
    let mut usage = rig_core::completion::Usage::new();
    usage.input_tokens = Some(100);
    usage.output_tokens = Some(20);
    let item = MultiTurnStreamItem::final_response(Vec::new(), usage);
    let chunks = map_item(item, UsageSemantics::InputIncludesCache);
    assert_eq!(chunks.len(), 1);
    assert!(matches!(
        &chunks[0],
        StreamChunk::TurnUsage(usage) if usage.input_tokens == 100 && usage.output_tokens == 20
    ));
}

#[test]
fn map_stream_result_err_yields_error_and_ends_the_stream() {
    let err = response_error("boom");
    let (chunks, stop) = map_stream_result(Err(err), UsageSemantics::InputIncludesCache);
    assert_eq!(chunks.len(), 1);
    assert!(matches!(
        &chunks[0],
        StreamChunk::Error(e) if e.message.contains("boom") && e.kind == StreamErrorKind::Transport
    ));
    assert!(stop, "a transport error must stop the stream");
}

#[test]
fn a_truncated_stream_says_the_connection_closed() {
    let err = PromptError::Provider(ProviderError::Truncated);
    let (chunks, _) = map_stream_result(Err(err), UsageSemantics::InputIncludesCache);
    assert!(matches!(
        &chunks[0],
        StreamChunk::Error(e) if e.kind == StreamErrorKind::Transport
            && e.message.starts_with("The connection to the model provider closed")
            && e.message.contains("the reply ended before the provider ended it")
    ));
}

// -------------------------------------------------------------------
// Error classification (AGE-244 / D5): one rig error per kind maps
// correctly to a StreamErrorKind.
// -------------------------------------------------------------------

#[test]
fn classifies_401_as_auth() {
    assert_eq!(
        classify_streaming_error(&status_error(401)),
        StreamErrorKind::Auth
    );
}

#[test]
fn classifies_403_as_auth() {
    assert_eq!(
        classify_streaming_error(&status_error(403)),
        StreamErrorKind::Auth
    );
}

#[test]
fn classifies_429_as_rate_limited() {
    assert_eq!(
        classify_streaming_error(&status_error(429)),
        StreamErrorKind::RateLimited
    );
}

#[test]
fn classifies_5xx_as_provider_status() {
    assert_eq!(
        classify_streaming_error(&status_error(503)),
        StreamErrorKind::ProviderStatus(503)
    );
}

#[test]
fn classifies_json_error_as_malformed_tool_call() {
    let json_err = serde_json::from_str::<serde_json::Value>("{not json").unwrap_err();
    assert_eq!(
        classify_streaming_error(&PromptError::Provider(ProviderError::Json(Arc::new(
            json_err
        )))),
        StreamErrorKind::MalformedToolCall
    );
}

#[test]
fn classifies_response_error_with_no_status_as_transport() {
    assert_eq!(
        classify_streaming_error(&response_error("boom")),
        StreamErrorKind::Transport
    );
}

/// AGE-936: a run rig ended because its last turn was cut off with no
/// answer is an empty completion, which every surface stops on, not a
/// transport failure headless would re-run five times into the same cap.
#[test]
fn classifies_a_cut_off_turn_with_no_answer_as_empty() {
    let err = response_error(&rig_core::completion::FinishReason::Length.no_answer_message());
    assert_eq!(
        classify_streaming_error(&err),
        StreamErrorKind::EmptyCompletion
    );
    assert_eq!(
        crate::services::decide_recovery(
            StreamErrorKind::EmptyCompletion,
            crate::services::StreamSurface::Headless,
            0
        ),
        crate::services::RecoveryAction::Stop
    );
}

#[test]
fn classifies_max_turns_as_other() {
    let err = PromptError::MaxTurns {
        max_turns: 10,
        chat_history: Vec::new(),
        prompt: Message::user("hi"),
    };
    assert_eq!(classify_streaming_error(&err), StreamErrorKind::Other);
}

/// AGE-497: a hallucinated tool name is worth a nudge, not the same
/// outright `Stop` as max-turns/cancellation/memory errors.
#[test]
fn classifies_unknown_tool_call_distinctly_from_other() {
    let err = PromptError::UnknownToolCall {
        tool_name: "web_search".to_string(),
        available_tools: vec!["search_web".to_string()],
        allowed_tools: vec!["search_web".to_string()],
        chat_history: Vec::new(),
    };
    assert_eq!(
        classify_streaming_error(&err),
        StreamErrorKind::UnknownToolCall
    );
}

/// A provider failure relayed as an effect report keeps its status.
#[test]
fn classifies_a_relayed_report_by_its_status() {
    let report = rig_core::ErrorReport::from(ProviderError::ProviderResponse(
        ProviderResponseError::new(reqwest::StatusCode::UNAUTHORIZED, "{}"),
    ));
    let err = PromptError::Report(report);
    assert_eq!(classify_streaming_error(&err), StreamErrorKind::Auth);
}

fn chunk_names(chunks: &[StreamChunk]) -> Vec<String> {
    chunks
        .iter()
        .map(|c| match c {
            StreamChunk::TurnMessages(m) => format!("TurnMessages({})", m.len()),
            StreamChunk::Text(t) => format!("Text({t})"),
            StreamChunk::Done => "Done".to_string(),
            other => format!("{other:?}"),
        })
        .collect()
}

/// "MaxTurnsError: reached max turns limit: 51" ended a
/// `--max-agent-turns 50` run as a failure when its tool-free last call
/// asked for a tool anyway. It now ends the run normally, with the
/// run's own messages (not the history it started with) and the
/// model's text, or a note when there was none.
#[test]
fn a_budget_spent_on_a_tool_call_ends_the_run_normally() {
    let history = vec![
        Message::user("earlier question"),
        Message::assistant("earlier answer"),
        Message::user("the task"),
        Message::assistant("partial work"),
    ];
    let max_turns = PromptError::MaxTurns {
        max_turns: 51,
        chat_history: history.clone(),
        prompt: Message::user("tool results"),
    };
    assert_eq!(
        chunk_names(&budget_spent_end(&max_turns, 2, true).unwrap()),
        vec!["TurnMessages(2)", "Done"]
    );
    assert_eq!(
        chunk_names(&budget_spent_end(&max_turns, 2, false).unwrap()),
        vec![
            "TurnMessages(2)".to_string(),
            format!("Text({BUDGET_SPENT_NOTE})"),
            "Done".to_string()
        ]
    );

    let stopped = PromptError::Cancelled {
        chat_history: history,
        reason: WRAP_UP_TOOL_CALL_STOP.to_string(),
    };
    assert_eq!(
        chunk_names(&budget_spent_end(&stopped, 4, true).unwrap()),
        vec!["Done"]
    );
}

/// Any other error, a user's cancel included, is still an error.
#[test]
fn other_errors_are_not_budget_ends() {
    let cancelled = PromptError::Cancelled {
        chat_history: Vec::new(),
        reason: "user stop".to_string(),
    };
    assert!(budget_spent_end(&cancelled, 0, true).is_none());
    let transport = PromptError::Provider(ProviderError::Provider("boom".into()));
    assert!(budget_spent_end(&transport, 0, true).is_none());
}

/// A run that failed on the wire hands on the round-trips its last
/// request carried, past the history it started with; an error that
/// ends a run on purpose does not.
#[test]
fn a_failed_run_hands_on_what_its_last_call_was_sending() {
    let earlier = Message::user("an earlier turn");
    let prompt = Message::user("the task");
    let call = Message::Assistant(rig_core::message::AssistantMessage::new(vec![
        rig_core::message::AssistantContent::ToolCall(ToolCall::new(
            CallId::from_wire("call_1"),
            ToolFunction::new(
                crate::testing::tool_name("read_file"),
                serde_json::json!({"path": "a"}),
            ),
        )),
    ]));
    let result = Message::User {
        content: vec![rig_core::message::UserContent::ToolResult(ToolResult {
            call: CallId::from_wire("call_1"),
            name: crate::testing::tool_name("read_file"),
            content: vec![ToolResultContent::text("contents")],
            is_error: false,
        })],
    };
    let recorder = RequestRecorder::default();
    let transport = PromptError::Provider(ProviderError::Provider(
        "Http client error: error sending request for url".into(),
    ));

    recorder.record(
        [&earlier, &prompt, &call, &result]
            .map(|m| Arc::new(m.clone()))
            .to_vec(),
    );
    match failed_run_messages(&transport, &recorder, 1) {
        Some(StreamChunk::TurnMessages(messages)) => {
            assert_eq!(messages, vec![prompt.clone(), call.clone(), result.clone()]);
        }
        other => panic!("expected the run's messages, got {other:?}"),
    }
    assert!(
        failed_run_messages(&transport, &recorder, 1).is_none(),
        "the record is handed on once"
    );

    recorder.record([earlier, prompt, call, result].map(Arc::new).to_vec());
    let cancelled = PromptError::Cancelled {
        chat_history: Vec::new(),
        reason: "stop".into(),
    };
    assert!(failed_run_messages(&cancelled, &recorder, 1).is_none());
}

/// AGE-683: a compaction's summary call is timed on its own record, so
/// the model call whose window it ran in is not charged for it too.
#[test]
fn a_compaction_is_not_counted_inside_the_next_call() {
    use crate::models::token_usage::{ApiCallUsage, ModelRef};
    use crate::settings::models::providers_store::ProviderType;
    use std::time::{Duration, Instant};

    let mut clock = UsageClock::new(ModelRef {
        provider: ProviderType::Ollama,
        model_id: "m".into(),
    });
    clock.call_started = Instant::now() - Duration::from_millis(200);
    clock.exclude(&ApiCallUsage {
        duration_ms: 150,
        ..ApiCallUsage::default()
    });

    let mut chunk = StreamChunk::ApiCallUsage(ApiCallUsage {
        turn: 1,
        ..ApiCallUsage::default()
    });
    clock.stamp(&mut chunk);
    let StreamChunk::ApiCallUsage(call) = chunk else {
        unreachable!()
    };
    assert!(
        (50..150).contains(&call.duration_ms),
        "the model call keeps only its own ~50ms: {}",
        call.duration_ms
    );
}

/// A tool-result message rig merged a steered prompt into (AGE-2329)
/// is split back: the results, then the user's text; every other
/// message is left as it was.
#[test]
fn a_merged_steer_is_split_from_its_tool_results() {
    use rig_core::message::{ToolResultContent, UserContent};
    let result = UserContent::tool_result(
        rig_core::message::CallId::from(
            rig_core::message::ProviderCallId::new("call_0".to_string()).unwrap(),
        ),
        rig_core::message::ToolName::new("calculate").unwrap(),
        vec![ToolResultContent::text("2")],
    );
    let merged = Message::User {
        content: vec![result.clone(), UserContent::text("steer one")],
    };
    let split = super::split_steered(vec![
        Message::user("task"),
        merged,
        Message::assistant("done"),
    ]);
    assert_eq!(split.len(), 4);
    assert!(crate::services::is_tool_result_message(&split[1]));
    assert_eq!(split[2], Message::user("steer one"));
    assert_eq!(split[0], Message::user("task"));
}

/// rig 0.46's stream semantics chatty depends on (AGE-1151), against rig's
/// scripted model.
#[cfg(test)]
mod rig_046_stream_pins {
    use futures::StreamExt;
    use rig_agent::agent::{
        AgentBuilder, AgentHook, HookContext, InvalidToolCallAction, InvalidToolCallContext,
    };
    use rig_agent::test_utils::MockAddTool;
    use rig_core::completion::Message;
    use rig_core::test_utils::{MockCompletionModel, MockStreamEvent};

    use super::{StreamChunk, UsageSemantics, map_item};

    /// Skips every call to a tool the agent lacks.
    struct SkipUnknown;

    impl AgentHook for SkipUnknown {
        async fn on_invalid_tool_call(
            &self,
            _ctx: &HookContext,
            _event: &InvalidToolCallContext,
        ) -> Option<InvalidToolCallAction> {
            Some(InvalidToolCallAction::skip("no such tool"))
        }
    }

    async fn run(model: MockCompletionModel) -> Vec<StreamChunk> {
        let agent = AgentBuilder::new(model)
            .tool(MockAddTool)
            .add_hook(SkipUnknown)
            .build();
        let mut stream = agent.prompt("add").max_turns(4).stream();
        let mut chunks = Vec::new();
        while let Some(item) = stream.next().await {
            chunks.extend(map_item(
                item.expect("the run ends without an error"),
                UsageSemantics::InputIncludesCache,
            ));
        }
        chunks
    }

    /// Tool items are a projection of committed history: a call a hook
    /// answered without running it (here a skipped unknown tool) is reported
    /// with its result too. rig 0.42 reported only the calls it routed to
    /// execution, so the transcript now shows such a call.
    #[tokio::test]
    async fn a_skipped_call_is_reported_with_its_result() {
        let model = MockCompletionModel::from_stream_turns([
            vec![
                MockStreamEvent::tool_call("t1", "lookup", serde_json::json!({}))
                    .with_call_id("call_1"),
                MockStreamEvent::final_response_with_total_tokens(4),
            ],
            vec![
                MockStreamEvent::text("done"),
                MockStreamEvent::final_response_with_total_tokens(4),
            ],
        ]);

        let chunks = run(model).await;

        assert!(
            chunks.iter().any(|chunk| matches!(chunk,
            StreamChunk::ToolCallStarted { id, name } if id == "call_1" && name == "lookup")),
            "{chunks:?}"
        );
        assert!(
        chunks.iter().any(|chunk| matches!(chunk,
            StreamChunk::ToolCallError { id, error } if id == "call_1" && error.contains("no such tool"))),
        "{chunks:?}"
    );
    }

    /// A call is reported before its tool runs, and its result after, in
    /// call order; the run's record is item-shaped (assistant turns carry
    /// their origin) and survives chatty's persistence round trip.
    #[tokio::test]
    async fn the_turn_record_is_item_shaped_and_persists() {
        let model = MockCompletionModel::from_stream_turns([
            vec![
                MockStreamEvent::tool_call("t1", "add", serde_json::json!({"x": 1, "y": 2}))
                    .with_call_id("call_1"),
                MockStreamEvent::final_response_with_total_tokens(4),
            ],
            vec![
                MockStreamEvent::text("3"),
                MockStreamEvent::final_response_with_total_tokens(4),
            ],
        ]);

        let chunks = run(model).await;

        let position = |want: fn(&StreamChunk) -> bool| chunks.iter().position(want).unwrap();
        let started = position(|c| matches!(c, StreamChunk::ToolCallStarted { .. }));
        let result =
            position(|c| matches!(c, StreamChunk::ToolCallResult { result, .. } if result == "3"));
        let answer = position(|c| matches!(c, StreamChunk::Text(t) if t == "3"));
        assert!(started < result && result < answer, "{chunks:?}");

        let Some(StreamChunk::TurnMessages(messages)) = chunks
            .iter()
            .find(|c| matches!(c, StreamChunk::TurnMessages(_)))
        else {
            panic!("the run hands back its record: {chunks:?}")
        };
        assert_eq!(
            messages.len(),
            4,
            "prompt, call, result, answer: {messages:?}"
        );
        let Message::Assistant(call) = &messages[1] else {
            panic!("the call turn")
        };
        assert!(call.origin.is_some(), "a generated turn names its origin");
        let saved = serde_json::to_string(messages).unwrap();
        assert_eq!(
            &crate::models::history_compat::parse_history(&saved).unwrap(),
            messages
        );
    }
}
