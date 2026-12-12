use anyhow::Result;
use futures::StreamExt;
use futures::stream::BoxStream;
use rig_agent::agent::MultiTurnStreamItem;
use rig_agent::completion::PromptError;
use rig_core::ErrorKind;
use rig_core::completion::Message;
use rig_core::error::ProviderError;
use rig_core::message::{Text, ToolResultContent, UserContent};
use rig_core::streaming::{Item, PartKind, StreamEvent};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::factories::AgentClient;
use crate::factories::agent_factory::RequestRecorder;
use crate::models::clarification_store::{ClarificationNotification, ClarifyingQuestion};
use crate::models::execution_approval_store::{ApprovalNotification, ApprovalResolution};
use crate::models::token_usage::{ApiCallUsage, ModelRef};
use crate::services::agent_task_controller::TodoReminder;
use crate::services::budget_stop::{BUDGET_STOP, StopOnBudgetExhausted, endpoint_refusal};
use crate::services::cut_off_tool_call::{ArgumentTail, CutOffCalls, MAX_CUT_OFF_RECOVERIES};
use crate::services::round_limit::RoundLimit;
use crate::services::steer::{STEER_STOP, Steer, SteerHook};
use crate::services::stream_processor::{StreamError, StreamErrorKind};
use crate::services::turn_budget::{TurnBudget, WRAP_UP_TOOL_CALL_STOP};
use crate::services::worker_start::{StopOnWorkerStartFailure, WORKER_START_STOP};

/// Stream chunks emitted during responses
#[derive(Debug, Clone)]
pub enum StreamChunk {
    Text(String),
    /// A fragment of the model's reasoning, streamed ahead of its answer
    /// (`reasoning_content` on OpenAI-compatible wires, `<think>` blocks
    /// Ollama and vLLM split out). No frontend renders it today; it exists
    /// so the stall watchdog counts a thinking model as active — a model
    /// that reasons for longer than `STALL_TIMEOUT` used to be cut off as
    /// "stopped responding" while streaming the whole time (AGE-453).
    Reasoning(String),
    /// A fragment of a tool call's arguments still being streamed. The call
    /// arrives complete as `ToolCallStarted`/`ToolCallInput` once its
    /// arguments parse; this only marks the stream as live while a long
    /// argument — a whole file for `write_file`, say — is written (AGE-453).
    ToolCallDelta,
    ToolCallStarted {
        id: String,
        name: String,
    },
    ToolCallInput {
        id: String,
        arguments: String,
    },
    ToolCallResult {
        id: String,
        result: String,
    },
    ToolCallError {
        id: String,
        error: String,
    },
    ApprovalRequested {
        id: String,
        command: String,
        is_sandboxed: bool,
        /// What the approval is for, as it goes up a call chain (AGE-646).
        detail: crate::models::execution_approval_store::ApprovalDetail,
    },
    ApprovalResolved {
        id: String,
        approved: bool,
    },
    ClarificationRequested {
        id: String,
        questions: Vec<ClarifyingQuestion>,
    },
    /// Usage for one completed provider request within the turn. Emitted once
    /// per request, so a turn with two tool calls yields three of these.
    ApiCallUsage(ApiCallUsage),
    /// Usage for a call the turn made outside the model loop: a context
    /// compaction's summary call (AGE-683), on the model that served it.
    /// Counted with the turn, but not one of the requests the provider's
    /// aggregate covers.
    CompactionUsage(ApiCallUsage),
    /// Usage for one `llm::complete` call a plugin tool made during the turn
    /// (PL-U2, AGE-616), on the model that served it. Not one of the
    /// requests the provider's aggregate covers.
    PluginUsage {
        plugin: String,
        call: ApiCallUsage,
    },
    /// Usage aggregated over every request in the turn, from the provider's
    /// final response. Arrives after the per-call chunks. `turn` is always 0
    /// (see [`normalize_usage`]'s aggregate convention).
    TurnUsage(ApiCallUsage),
    /// rig's own record of the turn, in order: the prompt, each assistant
    /// tool-call message, each tool-result message, the final text. Arrives
    /// with the final response, before `Done`, so the frontends can persist
    /// the tool round-trips behind the final text (AGE-247). A run that
    /// fails with a provider error sends it too, just before its `Error`,
    /// holding what its last model call was sending (see
    /// `failed_run_messages`).
    TurnMessages(Vec<Message>),
    /// A message the user sent while the turn ran, delivered to the model
    /// at this point of the turn, as a user message (AGE-2329).
    SteerDelivered(String),
    Done,
    Error(crate::services::stream_processor::StreamError),
}

// `UsageSemantics` lives with `ProviderType` in settings (AGE-2578); same path here.
pub use crate::settings::models::providers_store::UsageSemantics;

/// Convert rig's per-provider usage into chatty's normalised per-call record.
///
/// `turn` is one-based; the aggregate built from a final response passes 0.
/// A counter the provider did not report (rig 0.46's `None`) counts as zero,
/// as rig 0.42's zero did.
pub fn normalize_usage(
    semantics: UsageSemantics,
    turn: u32,
    usage: &rig_core::completion::Usage,
) -> ApiCallUsage {
    let cache_read = usage.cached_input_tokens.unwrap_or(0);
    let cache_write = usage.cache_creation_input_tokens.unwrap_or(0);
    let reported_input = usage.input_tokens.unwrap_or(0);
    let input = match semantics {
        UsageSemantics::InputExcludesCache => reported_input,
        UsageSemantics::InputIncludesCache => reported_input
            .saturating_sub(cache_read)
            .saturating_sub(cache_write),
    };
    let clamp = |v: u64| u32::try_from(v).unwrap_or(u32::MAX);
    ApiCallUsage {
        turn,
        input_tokens: clamp(input),
        cache_read_tokens: clamp(cache_read),
        cache_write_tokens: clamp(cache_write),
        output_tokens: clamp(usage.output_tokens.unwrap_or(0)),
        reasoning_tokens: clamp(usage.reasoning_tokens.unwrap_or(0)),
        ..Default::default()
    }
}

/// Stamps the stream's usage records with the facts only the stream knows
/// (AGE-682): the model that served them, when they finished and how long
/// they took.
struct UsageClock {
    model: ModelRef,
    stream_started: Instant,
    call_started: Instant,
}

impl UsageClock {
    fn new(model: ModelRef) -> Self {
        let now = Instant::now();
        Self {
            model,
            stream_started: now,
            call_started: now,
        }
    }

    fn stamp(&mut self, chunk: &mut StreamChunk) {
        let (usage, started) = match chunk {
            StreamChunk::ApiCallUsage(call) => (call, self.call_started),
            StreamChunk::TurnUsage(aggregate) => (aggregate, self.stream_started),
            // The next request goes out once the tool results are in.
            StreamChunk::ToolCallResult { .. } | StreamChunk::ToolCallError { .. } => {
                self.call_started = Instant::now();
                return;
            }
            _ => return,
        };
        usage.model = Some(self.model.clone());
        usage.at = Some(SystemTime::now());
        usage.duration_ms = started.elapsed().as_millis() as u64;
        if usage.turn > 0 {
            self.call_started = Instant::now();
        }
    }

    /// A compaction's summary call ran inside the next model call's window
    /// and is timed on its own record, so that window starts after it.
    fn exclude(&mut self, compaction: &ApiCallUsage) {
        let shifted = self.call_started + Duration::from_millis(compaction.duration_ms);
        self.call_started = shifted.min(Instant::now());
    }
}

/// Log one completed provider request's usage. This is the diagnostic for
/// prompt caching: a hit rate that stays low on the second request onwards
/// means the prompt prefix is changing between requests.
fn log_call_usage(call: &ApiCallUsage) {
    tracing::info!(
        turn = call.turn,
        input = call.input_tokens,
        cache_read = call.cache_read_tokens,
        cache_write = call.cache_write_tokens,
        output = call.output_tokens,
        hit_rate = call.cache_hit_rate().map(|r| (r * 100.0).round() as u32),
        "LLM completion call usage"
    );
}

/// Type alias for response streams
pub type ResponseStream = BoxStream<'static, Result<StreamChunk>>;

/// Whether a streamed tool result's text is reporting a failure.
///
/// rig 0.46's streamed `ToolResult` carries `is_error` for a tool that
/// failed, was refused or never ran; a tool that reports its own failure as
/// text does not set it, so the text stays a signal too.
/// [`crate::tools::map_tool_error`] writes the `Error:` prefix this reads.
pub(crate) fn tool_result_looks_like_error(content_text: &str) -> bool {
    let trimmed = content_text.trim_start();
    trimmed.starts_with("Error:")
        || trimmed.starts_with("ERROR:")
        || trimmed.starts_with("error:")
        // Rig redacts many typed tool errors to this generic feedback.
        || trimmed.eq_ignore_ascii_case("the tool failed")
        || trimmed.contains("malformed JSON")
}

fn tool_result_content_to_text(
    content: &rig_core::completion::message::ToolResultContent,
) -> Option<String> {
    use rig_core::completion::message::ToolResultContent;

    match content {
        ToolResultContent::Text(text) => Some(text.text.clone()),
        ToolResultContent::Image(_) => Some("[Image result]".to_string()),
        ToolResultContent::Json { value } => serde_json::to_string(value).ok(),
    }
}

fn streamed_tool_result_to_text(tool_result: &rig_core::completion::message::ToolResult) -> String {
    tool_result
        .content
        .iter()
        .filter_map(tool_result_content_to_text)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Map one item from the agent's multi-turn stream into the [`StreamChunk`]s
/// it produces.
///
/// A tool call yields two chunks (`ToolCallStarted` then `ToolCallInput`); a
/// tool result yields one (`ToolCallResult` or `ToolCallError`, depending on
/// [`tool_result_looks_like_error`]); a `CompletionCall` yields one
/// (`ApiCallUsage`); a `FinalResponse` yields the turn's usage aggregate
/// (`TurnUsage`) and, when rig recorded the turn, its messages
/// (`TurnMessages`). A reasoning delta yields `Reasoning` and a tool-call
/// delta yields `ToolCallDelta`: neither is rendered, but each is one
/// `stream.next()` for the stall watchdog, which otherwise sees a model
/// thinking or writing a long tool argument as silence (AGE-453). An item
/// this stream does not render and that carries no liveness of its own
/// (e.g. `ToolExecutionCommitted`, `ModelTurnRetried`, the completed
/// `Reasoning` block that repeats its deltas) yields none.
fn map_item(item: MultiTurnStreamItem, semantics: UsageSemantics) -> Vec<StreamChunk> {
    match item {
        MultiTurnStreamItem::StreamAssistantItem(Item::Event(event)) => match event {
            StreamEvent::Text { text, .. } => vec![StreamChunk::Text(text)],
            StreamEvent::Reasoning { text, .. } => vec![StreamChunk::Reasoning(text)],
            StreamEvent::Start {
                kind: PartKind::ToolCall,
                ..
            }
            | StreamEvent::Arguments { .. } => vec![StreamChunk::ToolCallDelta],
            _ => Vec::new(),
        },
        MultiTurnStreamItem::ToolCall { tool_call } => {
            let tool_id = tool_call.id.to_string();
            info!(
                tool_id = %tool_id,
                tool_name = %tool_call.function.name,
                "ToolCall detected in stream"
            );
            vec![
                StreamChunk::ToolCallStarted {
                    id: tool_id.clone(),
                    name: tool_call.function.name.to_string(),
                },
                StreamChunk::ToolCallInput {
                    id: tool_id,
                    arguments: tool_call.function.arguments_json(),
                },
            ]
        }
        MultiTurnStreamItem::ToolResult { tool_result } => {
            let content_text = streamed_tool_result_to_text(&tool_result);
            let call_id = tool_result.call.to_string();

            if tool_result.is_error || tool_result_looks_like_error(&content_text) {
                warn!(
                    tool_id = %call_id,
                    error = %content_text,
                    "ToolResult: Error detected"
                );
                vec![StreamChunk::ToolCallError {
                    id: call_id,
                    error: content_text,
                }]
            } else {
                info!(
                    tool_id = %call_id,
                    result_length = content_text.len(),
                    "ToolResult: Success"
                );
                vec![StreamChunk::ToolCallResult {
                    id: call_id,
                    result: content_text,
                }]
            }
        }
        MultiTurnStreamItem::CompletionCall(call) => {
            let api_call_usage =
                normalize_usage(semantics, call.call_index as u32 + 1, &call.usage);
            log_call_usage(&api_call_usage);
            vec![StreamChunk::ApiCallUsage(api_call_usage)]
        }
        MultiTurnStreamItem::FinalResponse(final_response) => {
            let usage = normalize_usage(semantics, 0, &final_response.usage());
            let mut chunks = vec![StreamChunk::TurnUsage(usage)];
            // rig's record of the turn: the prompt, each assistant tool-call
            // message, each tool-result message, the final text. The
            // frontends persist its tool round-trips behind the final text
            // entry (AGE-247). After the usage aggregate, before `Done`.
            // `map_item` is the single mapping path, so this one arm replaces
            // the two duplicated macro sites AGE-247 originally had.
            if !final_response.messages.is_empty() {
                chunks.push(StreamChunk::TurnMessages(final_response.messages));
            }
            chunks
        }
        _ => Vec::new(),
    }
}

mod history;
mod outcome;
mod stream;
#[cfg(test)]
mod tests;

pub(crate) use history::IMAGE_UNSUPPORTED_NOTE;
pub use outcome::{
    BUDGET_SPENT_NOTE, TRUNCATION_NOTE, WINDOW_EXHAUSTED_ERROR, is_cut_off_without_answer,
};
pub use stream::{stream_prompt, stream_prompt_steered};

use history::{
    MAX_IMAGE_REFUSAL_RECOVERIES, failed_run_messages, is_image_refusal, split_steered,
    strip_unsupported_images, without_images,
};
use outcome::{
    budget_spent_end, budget_stop_end, classify_streaming_error, map_stream_result, start_run,
    worker_start_end,
};
#[cfg(test)]
use stream::requests_before_resolution;
