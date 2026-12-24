use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rig_core::completion::Message;
use rig_core::completion::message::{AssistantContent, Text, UserContent};

use crate::models::agent_task::AgentTaskSnapshot;
use crate::models::history_compat;
use crate::models::message_types::{SystemTrace, ToolSource, TraceItem};
use crate::models::stream_error_kind::is_kept_failed_turn_note;
use crate::models::token_usage::{ConversationTokenUsage, ModelRef, TokenPricing, TokenUsage};
use crate::models::tool_round_trips::{enforce_tool_round_trips, is_tool_result_message};
use crate::repositories::ConversationData;
use crate::settings::models::models_store::{ModelConfig, ollama_think};
use chatty_tool_api::PendingArtifacts;

/// User feedback signal for an individual assistant message
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum MessageFeedback {
    ThumbsUp,
    ThumbsDown,
}

/// Outcome of `Conversation::finalize_turn` (AGE-243 / D4).
#[derive(Clone, Debug, PartialEq)]
pub enum TurnOutcome {
    /// The turn produced response text or a trace and was persisted to
    /// history, along with its tool round-trips when rig recorded any
    /// (AGE-247).
    Persisted,
    /// The turn produced neither, so it was dropped: the pending user message
    /// that triggered it was rolled back rather than left dangling with no
    /// response. Carries that message's text so the caller can put it back
    /// into the composer/input.
    DroppedAndRolledBack(String),
}

/// Record of a regenerated assistant response, capturing the original text
/// for DPO (Direct Preference Optimization) preference pair training data.
/// The original text is the "rejected" response; the replacement is the "chosen" response.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RegenerationRecord {
    /// Index into the conversation history identifying which assistant message was regenerated
    pub message_index: usize,
    /// The full text of the original (rejected) assistant response before replacement
    pub original_text: String,
    /// Unix timestamp (seconds) when the original response was generated
    pub original_timestamp: i64,
    /// Unix timestamp (seconds) when the regeneration was requested
    pub regeneration_timestamp: i64,
    /// History index of the user text message that started the regenerated
    /// turn. Regenerate removes the whole turn, tool round-trips included, so
    /// the replacement answer need not land at `message_index`; the DPO
    /// export reads the turn after this message instead. `None` on records
    /// written before it existed, which keep the `message_index` reading.
    #[serde(default)]
    pub turn_user_index: Option<usize>,
}

/// Per-message metadata stored alongside the rig `Message`.
///
/// This replaces the previous parallel-arrays design where separate Vecs for
/// traces, attachments, timestamps, and feedback had to be kept manually
/// synchronized. With `MessageEntry`, all per-message data is collocated and
/// impossible to desynchronize.
#[derive(Clone, Debug)]
pub struct MessageEntry {
    pub message: Message,
    pub system_trace: Option<serde_json::Value>,
    pub attachment_paths: Vec<PathBuf>,
    pub timestamp: Option<i64>,
    pub feedback: Option<MessageFeedback>,
}

/// A value whose concrete type lives above `models` (the agent client, the
/// shell session, the invoke_agent progress slot). `factories` downcasts it
/// back in the typed accessors of `Conversation` (ADR-0122).
pub(crate) type ErasedArc = Arc<dyn std::any::Any + Send + Sync>;

/// The type-erased products of building an agent for a conversation.
pub(crate) struct ErasedAgent {
    pub(crate) agent: ErasedArc,
    pub(crate) shell_session: Option<ErasedArc>,
    pub(crate) invoke_agent_progress_slot: ErasedArc,
}

/// A single conversation with an AI agent
pub struct Conversation {
    id: String,
    title: String,
    model_id: String,
    agent: ErasedArc,
    /// All messages with their metadata, in chronological order.
    entries: Vec<MessageEntry>,
    /// Regeneration records capturing original responses before replacement (DPO preference pairs)
    regeneration_records: Vec<RegenerationRecord>,
    token_usage: ConversationTokenUsage,
    /// Tool calls made over the conversation's lifetime, accumulated at the
    /// turn barrier (AGE-351).
    tool_call_count: u32,
    /// Prompt size of the last completed API call (AGE-351).
    context_tokens: u32,
    /// What a turn on the bound model is costed at; `None` when the model
    /// has no prices, in which case turns carry no cost (AGE-351). Bound
    /// with the agent, so it follows a model switch.
    pricing: Option<TokenPricing>,
    /// The bound model, which a turn's own usage lines are spent on
    /// (AGE-682). Bound with the agent, like `pricing`.
    model_ref: ModelRef,
    /// Whether the bound model's `extra_params.think` is `"false"`: picks
    /// the empty-completion error text (AGE-404). Bound with the agent.
    think_disabled: bool,
    created_at: SystemTime,
    updated_at: SystemTime,
    /// Partial streaming message being composed (None if no active stream)
    streaming_message: Option<String>,
    /// Partial streaming trace being composed (None if no active stream)
    streaming_trace: Option<SystemTrace>,
    /// Transient sub-agent progress traces, each shown as a separate
    /// in-progress UI message, in the order they opened and keyed by the
    /// `invoke_agent` call that made them ([`UNTAGGED_CALL`] when the source
    /// names none). Kept in-memory so switching conversations during an
    /// active sub-agent run can restore the traces and their source badges.
    streaming_delegation_traces: Vec<(u64, SystemTrace)>,
    /// rig's record of the turn in flight — its tool-call and tool-result
    /// messages are persisted behind the final text (AGE-247). Set from the
    /// stream's `TurnMessages` chunk, consumed by `finalize_response`.
    streaming_turn_messages: Option<Vec<Message>>,
    /// Shared state for artifacts queued by AddAttachmentTool during a stream
    pending_artifacts: PendingArtifacts,
    /// Persistent shell session for this conversation (lazily initialized)
    shell_session: Option<ErasedArc>,
    /// Per-conversation working directory override (overrides the global workspace_dir setting)
    working_dir: Option<PathBuf>,
    /// Latest persisted agent todo panel snapshot for this conversation.
    agent_task_snapshot: Option<AgentTaskSnapshot>,
    /// Whether the conversation is kept on the Hive account, and where its
    /// turns run (AGE-2088). `LocalOnly` for every conversation that never
    /// synced.
    sync: ConversationSync,
    /// Effective workspace directory the current agent was built with.
    agent_workspace_dir: Option<PathBuf>,
    /// Progress slot for the invoke_agent tool in this conversation's agent.
    invoke_agent_progress_slot: ErasedArc,
    /// How many of this conversation's messages automatic memory extraction
    /// has read (AGE-2547). Starts at 0, so a conversation restored or
    /// reloaded extracts its whole history on its first completed turn.
    memory_extract_mark: Arc<std::sync::atomic::AtomicUsize>,
}

mod lifecycle;
mod persistence;
mod snapshot;
mod state;
mod streaming;
mod sync;
#[cfg(test)]
mod tests;

pub use snapshot::ConversationSnapshot;
pub use state::{UNTAGGED_CALL, readable_model_name};
pub use sync::{ConversationSync, Placement, SyncColumns, SyncedConversation};

use snapshot::{entries_of, unix_seconds};
#[cfg(test)]
use snapshot::{
    serialize_attachment_paths_of, serialize_history_of, serialize_message_feedback_of,
    serialize_message_timestamps_of, serialize_traces_of,
};
#[cfg(test)]
use state::is_user_text_message;
use state::{
    append_delegation_progress_state, append_trace_item_state, finalize_delegation_progress_state,
    finalize_failed_turn_state, finalize_response_state, finalize_turn_state,
    remove_last_turn_state, replace_history_state, same_message, start_delegation_progress_state,
};
