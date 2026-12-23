use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result};
use chatty_core::agent_spec::AgentSpec;
use chatty_core::factories::agent_factory::{AgentBuildContext, AgentServices};
use chatty_core::hive::{HiveSession, ModuleMeter};
use chatty_core::models::Conversation;
use chatty_core::models::TurnOutcome;
use chatty_core::models::clarification_store::{ClarificationAnswer, ClarifyingQuestion};
use chatty_core::models::conversation::UNTAGGED_CALL;
use chatty_core::models::message_types::{ExecutionEngine, ToolSource};
use chatty_core::paste::PasteStore;
use chatty_core::services::github_pr_service::{PullRequestSummary, resolve_pull_request};
use chatty_core::services::lazy_broker::LazyBroker;
use chatty_core::services::team::Team;
use chatty_core::services::{
    AgentTaskSnapshot, McpService, MemoryService, StreamSurface, is_agent_todo_tool,
};
use chatty_core::session::{
    AgentSession, AgentSessionConfig, Delegation, HostedSession, TurnInput, TurnKind,
    turn_transport,
};
use chatty_core::session::{Arrival, Decision, Mailbox, TurnEnd};
use chatty_core::settings::models::a2a_store::A2aAgentConfig;
use chatty_core::settings::models::models_store::ModelConfig;
use chatty_core::settings::models::module_settings::ModuleSettingsModel;
use chatty_core::settings::models::providers_store::ProviderConfig;
use chatty_core::settings::models::{ExecutionSettingsModel, ModelsModel};
use chatty_core::tools::plugin_tool::{PluginHost, session_meter};

use tokio::sync::mpsc;
use tracing::{error, info, warn};

use crate::events::AppEvent;

#[cfg(test)]
mod characterization;
mod cloud;
#[cfg(test)]
mod cloud_tests;
mod commands;
mod handoff;
#[cfg(test)]
mod handoff_tests;
pub mod helpers;
mod transcript;

pub use commands::{Command, MSG_USAGE};
pub(crate) use helpers::sanitize_progress_line;
pub use transcript::Transcript;

/// Tool call status tracked during streaming
#[derive(Debug, Clone)]
pub struct ToolCallInfo {
    pub id: String,
    pub name: String,
    pub input: String,
    pub output: Option<String>,
    pub state: ToolCallState,
    pub source: ToolSource,
    pub execution_engine: Option<ExecutionEngine>,
}

/// A clickable tool header as the chat last drew it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolHit {
    /// The header's first row, counted in wrapped rows from the top of the
    /// chat content.
    pub row: u16,
    /// What `ChatEngine::expanded_tools` holds when it is open.
    pub key: String,
}

#[derive(Debug, Clone)]
pub enum ToolCallState {
    Running,
    Success,
    Error,
}

/// Pending approval waiting for user decision
#[derive(Debug, Clone)]
pub struct PendingApproval {
    pub id: String,
    pub command: String,
    pub is_sandboxed: bool,
    pub asker: Option<chatty_tool_api::execution_approval_store::ApprovalAsker>,
    /// When the prompt appeared. Keys in the first [`APPROVAL_ARM_DELAY`]
    /// are ignored, so a `y` typed into a draft before the prompt showed up
    /// cannot approve it (AGE-1277).
    pub shown_at: std::time::Instant,
}

/// How long an approval prompt ignores y/n after it appears (AGE-1277).
pub const APPROVAL_ARM_DELAY: std::time::Duration = std::time::Duration::from_millis(600);

impl PendingApproval {
    /// Whether the prompt has been on screen long enough to take an answer.
    pub fn is_armed(&self) -> bool {
        self.shown_at.elapsed() >= APPROVAL_ARM_DELAY
    }
}

/// Clarifying questions the agent is blocked on, answered one at a time.
#[derive(Debug, Clone)]
pub struct PendingClarification {
    pub id: String,
    pub questions: Vec<ClarifyingQuestion>,
    /// Which question the user is answering now.
    pub current: usize,
    /// Answers gathered so far, in question order.
    pub answers: Vec<ClarificationAnswer>,
    /// Buffer for a typed answer; `None` unless the user chose to type one.
    pub custom: Option<String>,
}

impl PendingClarification {
    pub fn current_question(&self) -> Option<&ClarifyingQuestion> {
        self.questions.get(self.current)
    }
}

/// A message for display in the TUI
#[derive(Debug, Clone)]
pub enum MessageRole {
    User,
    Assistant,
    System,
}

/// A single block within an assistant/user/system message. Blocks appear in
/// the order they were produced — text arrives, then a tool call fires, then
/// more text, etc. — so the UI can render the timeline accurately.
#[derive(Debug, Clone)]
pub enum MessageBlock {
    Text(String),
    ToolCall(ToolCallInfo),
    /// A run of consecutive, successfully settled tool calls folded into one
    /// counted sentence once the turn moved on (AGE-136).
    Activity(Vec<ToolCallInfo>),
    /// A command approval, shown inline where it happened in the stream —
    /// the input slot still takes the y/n.
    Approval(ApprovalInfo),
    /// The todo plan as one card, rewritten in place as it advances.
    Plan(AgentTaskSnapshot),
    /// A stream-ending error.
    Error(String),
    /// An edit's stat row, after the edit that made it: `path +a −r`.
    Diff(DiffStat),
}

/// An approval as it appears in the transcript. `decision` is `None` while
/// the prompt is waiting on the user.
#[derive(Debug, Clone)]
pub struct ApprovalInfo {
    pub id: String,
    pub command: String,
    pub is_sandboxed: bool,
    pub decision: Option<bool>,
    pub asker: Option<chatty_tool_api::execution_approval_store::ApprovalAsker>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffStat {
    pub path: String,
    pub added: usize,
    pub removed: usize,
}

#[derive(Debug, Clone)]
pub struct DisplayMessage {
    pub role: MessageRole,
    pub blocks: Vec<MessageBlock>,
    pub is_streaming: bool,
}

impl DisplayMessage {
    pub fn new(role: MessageRole, is_streaming: bool) -> Self {
        Self {
            role,
            blocks: Vec::new(),
            is_streaming,
        }
    }

    pub fn with_text(role: MessageRole, text: String) -> Self {
        let mut msg = Self::new(role, false);
        if !text.is_empty() {
            msg.blocks.push(MessageBlock::Text(text));
        }
        msg
    }

    /// Concatenated text across all Text blocks (tool calls excluded).
    /// Used by `/copy` and headless stdout output.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for block in &self.blocks {
            if let MessageBlock::Text(t) = block {
                out.push_str(t);
            }
        }
        out
    }

    /// Append to the trailing Text block, or create a new one if the last block
    /// is a tool call (so the tool's output stays above the subsequent text).
    pub fn push_text(&mut self, text: &str) {
        if let Some(MessageBlock::Text(last)) = self.blocks.last_mut() {
            last.push_str(text);
        } else {
            self.blocks.push(MessageBlock::Text(text.to_string()));
        }
    }

    pub fn push_tool_call(&mut self, info: ToolCallInfo) {
        self.blocks.push(MessageBlock::ToolCall(info));
    }

    pub fn tool_call_mut(&mut self, id: &str) -> Option<&mut ToolCallInfo> {
        self.blocks.iter_mut().find_map(|b| match b {
            MessageBlock::ToolCall(tc) if tc.id == id => Some(tc),
            _ => None,
        })
    }

    /// Every tool call, folded ones included, in transcript order.
    pub fn tool_calls(&self) -> impl Iterator<Item = &ToolCallInfo> {
        self.blocks.iter().flat_map(|b| match b {
            MessageBlock::ToolCall(tc) => std::slice::from_ref(tc),
            MessageBlock::Activity(tools) => tools.as_slice(),
            _ => &[],
        })
    }

    pub fn approval_mut(&mut self, id: &str) -> Option<&mut ApprovalInfo> {
        self.blocks.iter_mut().find_map(|b| match b {
            MessageBlock::Approval(a) if a.id == id => Some(a),
            _ => None,
        })
    }

    /// Rewrite the plan card in place, or open it where the plan was first
    /// written.
    pub fn set_plan(&mut self, snapshot: AgentTaskSnapshot) {
        if let Some(MessageBlock::Plan(existing)) = self
            .blocks
            .iter_mut()
            .find(|b| matches!(b, MessageBlock::Plan(_)))
        {
            *existing = snapshot;
        } else {
            self.blocks.push(MessageBlock::Plan(snapshot));
        }
    }

    /// Fold every run of two or more consecutive, successfully settled tool
    /// calls into one `Activity` block. A running or failed call, a todo call
    /// (that is the plan's) or any other block ends a run.
    pub fn fold_settled_tools(&mut self) {
        let mut folded = Vec::with_capacity(self.blocks.len());
        let mut run: Vec<ToolCallInfo> = Vec::new();
        let flush = |run: &mut Vec<ToolCallInfo>, folded: &mut Vec<MessageBlock>| {
            if run.len() >= 2 {
                folded.push(MessageBlock::Activity(std::mem::take(run)));
            } else {
                folded.extend(run.drain(..).map(MessageBlock::ToolCall));
            }
        };
        for block in self.blocks.drain(..) {
            match block {
                MessageBlock::ToolCall(tc)
                    if matches!(tc.state, ToolCallState::Success)
                        && !is_agent_todo_tool(&tc.name) =>
                {
                    run.push(tc);
                }
                other => {
                    flush(&mut run, &mut folded);
                    folded.push(other);
                }
            }
        }
        flush(&mut run, &mut folded);
        self.blocks = folded;
    }
}

/// Shared navigation behaviour for picker lists.
pub trait NavigableList {
    fn item_count(&self) -> usize;
    fn selected_mut(&mut self) -> &mut usize;

    fn move_up(&mut self) {
        let sel = self.selected_mut();
        if *sel > 0 {
            *sel -= 1;
        }
    }

    fn move_down(&mut self) {
        let count = self.item_count();
        let sel = self.selected_mut();
        if *sel + 1 < count {
            *sel += 1;
        }
    }
}

/// Interactive model picker state
pub struct ModelPicker {
    pub items: Vec<ModelPickerItem>,
    pub selected: usize,
}

pub struct ModelPickerItem {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub is_active: bool,
}

impl NavigableList for ModelPicker {
    fn item_count(&self) -> usize {
        self.items.len()
    }
    fn selected_mut(&mut self) -> &mut usize {
        &mut self.selected
    }
}

impl ModelPicker {
    pub fn selected_id(&self) -> Option<&str> {
        self.items.get(self.selected).map(|i| i.id.as_str())
    }
}

/// Interactive tool picker state
pub struct ToolPicker {
    pub items: Vec<ToolPickerItem>,
    pub selected: usize,
}

pub struct ToolPickerItem {
    pub key: String,
    pub label: String,
    pub enabled: bool,
}

impl NavigableList for ToolPicker {
    fn item_count(&self) -> usize {
        self.items.len()
    }
    fn selected_mut(&mut self) -> &mut usize {
        &mut self.selected
    }
}

impl ToolPicker {
    pub fn toggle_selected(&mut self) {
        if let Some(item) = self.items.get_mut(self.selected) {
            item.enabled = !item.enabled;
        }
    }
}

/// The result of handling an event — tells the main loop what to do next.
pub enum EngineAction {
    None,
    Redraw,
}

/// What the mailbox queues for a send: the display text, and — for
/// `/agent <name> <prompt>` — the delegation to hand the turn to through the
/// conversation's own broker instead of asking the model (AGE-747, mirrors
/// the desktop's `QueuedSend`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QueuedSend {
    pub message: String,
    pub delegation: Option<Delegation>,
}

impl QueuedSend {
    fn message(message: String) -> Self {
        Self {
            message,
            delegation: None,
        }
    }
}

/// The TUI's presentation state over one conversation. The conversation
/// itself, the approval stores and the turn live in `session` (AGE-195);
/// this type keeps what a terminal renders and translates the session's
/// events into display updates. Used by the TUI and by the headless runner.
pub struct ChatEngine {
    pub session: AgentSession,
    /// Set when this conversation's turns run on a `chatty-server` (AGE-298).
    /// The session above stays either way: it owns the local conversation,
    /// applies every event to it and finishes the turn, so a hosted
    /// conversation keeps a local row to bring back.
    pub hosted: Option<HostedSession>,
    pub model_config: ModelConfig,
    pub provider_config: ProviderConfig,
    pub execution_settings: ExecutionSettingsModel,
    pub module_settings: ModuleSettingsModel,
    /// The `--broker`/`--team` leader's own gateway, not started yet (BI-2,
    /// AGE-634): `list_agents`/`invoke_agent` start it on first use.
    pub broker: Option<Arc<dyn LazyBroker>>,
    pub models: ModelsModel,
    pub providers: Vec<ProviderConfig>,
    pub mcp_service: Option<McpService>,
    pub memory_service: Option<MemoryService>,
    pub search_settings:
        Option<chatty_core::settings::models::search_settings::SearchSettingsModel>,
    pub embedding_service: Option<chatty_core::services::EmbeddingService>,
    pub skill_service: chatty_core::services::SkillService,
    pub user_secrets: Vec<(String, String)>,
    /// Configured remote A2A agents available for `invoke_agent` and `/agent`.
    pub remote_agents: Vec<A2aAgentConfig>,
    /// The local roster's specs, as `/agent` resolves a name and the splash
    /// counts them (PL-U5): the team's, else what module settings declare,
    /// else every exposed spec. Re-read on `/agents` and when the workspace
    /// changes.
    pub agent_roster: Vec<AgentSpec>,
    /// The agent spec this process runs as (AGE-614): `--agent`, a
    /// worker's `--agent-json`, a `--team` leader's, or a bare one, with
    /// the command line's overrides applied.
    pub spec: AgentSpec,
    /// The team this process leads under `--team` (AGE-407): its roster is
    /// the broker's, its skill is served by `read_skill`. `None` otherwise.
    team: Option<Team>,
    /// "read_skill <skill> and follow it", prepended to the first human turn
    /// of a `--team` run and then gone.
    pending_first_turn: Option<String>,
    /// See [`ChatEngineConfig::runs_as_spec`] (AGE-998).
    runs_as_spec: bool,
    /// When `true`, this engine is itself a delegated worker: `/agent` is
    /// refused, so a worker cannot fan out further from the chat box.
    pub is_sub_agent: bool,
    /// This conversation's swarm tree, folded live from the turn's events
    /// (TB-1/TB-2) so `/swarm` always has the latest one (TB-5, AGE-667).
    pub swarm_trace: chatty_core::services::swarm_trace::SwarmTrace,

    // Display state
    pub transcript: Transcript,
    pub is_streaming: bool,
    pub pending_approval: Option<PendingApproval>,
    /// Approvals raised while another is on screen, in arrival order.
    pub approval_backlog: std::collections::VecDeque<PendingApproval>,
    pub pending_clarification: Option<PendingClarification>,
    /// Set when `finalize_turn` rolled back the pending user message
    /// (`TurnOutcome::DroppedAndRolledBack`); the caller restores this into
    /// the input so the user doesn't lose what they typed (AGE-243).
    pub pending_restore_text: Option<String>,
    /// Messages that arrived while a turn was streaming — the user's, and
    /// the loop's own follow-ups (AGE-242 / D3) — sent one turn at a time
    /// once the in-flight turn ends (AGE-482).
    mailbox: Mailbox<QueuedSend>,
    /// Whether the turn in flight takes a message in at its next step
    /// (AGE-2329): a local turn that asks a model, with the settings'
    /// `mid_turn_messages` on. Otherwise a message waits for the turn.
    steering: bool,
    /// Whether the agent's shell commands may run in the background
    /// (AGE-2363): on in the interactive TUI only, which delivers their
    /// notes; headless, `--pipe` and worker runs stay foreground-only.
    background_tasks: bool,
    /// The shell session whose background events reach this engine.
    background_shell: Option<std::sync::Weak<chatty_core::services::shell_service::ShellSession>>,
    /// How the turn in flight ended, when it ended by `Cancelled` or `Error`.
    /// Those are always followed by the turn's `TurnEnded`, and only that one
    /// tells the mailbox the turn is over: one `TurnEnd` per turn, so a
    /// trailing `TurnEnded` can never finalize the turn an interrupt started
    /// (AGE-522).
    ended_as: Option<TurnEnd>,
    pub total_input_tokens: u32,
    pub total_output_tokens: u32,
    pub total_cache_read_tokens: u32,
    pub total_cache_write_tokens: u32,
    /// The active response's most recent provider round-trip
    /// (`ApiCallUsage::turn`) and when it started, for the status bar's live
    /// run indicator (turn count + elapsed) now that there is no turn cap.
    /// `None` when not streaming.
    pub current_turn: Option<u32>,
    turn_started_at: Option<std::time::Instant>,
    /// The most recently completed turn's per-request usage. Its last call's
    /// prompt size is the model's actual current context fill — summing every
    /// request in the turn over-states it by the tool-call count (AGE-223).
    pub last_turn_usage: Option<chatty_core::models::token_usage::TokenUsage>,
    pub title: String,
    pub is_ready: bool,
    /// Whether deferred background services (MCP, memory, embedding, etc.) have
    /// finished loading. `false` during the brief window after the TUI appears but
    /// before `ServicesReady` is received.
    pub services_loaded: bool,
    pub git_branch: Option<String>,
    /// GitHub pull request for the workspace branch, when one exists.
    pub pull_request: Option<PullRequestSummary>,
    pub model_picker: Option<ModelPicker>,
    pub tool_picker: Option<ToolPicker>,
    /// Lines scrolled up from the bottom of the chat transcript.
    /// `0` + `pinned_to_bottom` means the viewport follows new content.
    pub scroll_offset: u16,
    /// When true, incoming content keeps the view pinned to the bottom.
    /// Flipped to `false` whenever the user scrolls up.
    pub pinned_to_bottom: bool,
    /// Total wrapped-line count recorded on the last render. Used to preserve
    /// the user's visible window when new lines are appended while unpinned.
    pub last_content_height: u16,
    /// Bounding rectangle of the chat transcript as of the last render.
    /// Used to route mouse wheel events only when the pointer is over the chat area.
    pub last_chat_area: ratatui::layout::Rect,
    /// When true, tool calls render their full input/output payloads instead of
    /// the collapsed one-line summary. Toggled with `Ctrl+R` or `/verbose`.
    pub verbose_tools: bool,
    /// Tool calls (and folded activity groups) the reader opened with a
    /// click, by [`ToolHit::key`]. A settled call is one line until then.
    pub expanded_tools: std::collections::HashSet<String>,
    /// Where each clickable tool header sat on the last render, so a click
    /// can find the call it landed on.
    pub tool_hits: Vec<ToolHit>,
    /// First content row (counted in wrapped rows) the chat showed on the last
    /// render, and the inner rectangle it was drawn in: with `tool_hits`, what
    /// turns a click's screen row into a header.
    pub chat_scroll_top: u16,
    pub chat_inner: ratatui::layout::Rect,
    /// Long pastes elided out of the input box, kept so they can be expanded
    /// on send and re-read with `/paste <n>` (AGE-341).
    pastes: PasteStore,

    event_tx: mpsc::UnboundedSender<AppEvent>,
    /// Monotonically increasing counter to discard stale background init results.
    init_generation: u64,
    /// What the cloud commands keep between calls (HX-19).
    cloud: cloud::CloudState,
}

/// Does a finished turn have anything to send to the account? A conversation
/// that runs in the cloud is the server's; a local one is sent only on its
/// first turn; one already synced is pushed.
fn should_sync_to_account(
    sync: &chatty_core::models::conversation::ConversationSync,
    first_turn: bool,
) -> bool {
    use chatty_core::models::conversation::ConversationSync;
    match sync {
        ConversationSync::LocalOnly => first_turn,
        ConversationSync::Synced(_) => !sync.runs_in_cloud(),
    }
}

/// This process's device id on the server, for the turn push (a free task with
/// no engine). It is the current login session's id, so a sign-in or sign-out
/// forgets it ([`forget_this_device`]), as it does the engine's own copy.
static DEVICE_ID: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// This device's id on `server` (its current login session), asked once per
/// sign-in.
pub(crate) async fn this_device(
    server: &chatty_core::session::HandoffServer,
) -> Result<String, chatty_core::session::HandoffError> {
    if let Some(id) = cached_device_id() {
        return Ok(id);
    }
    let id = chatty_core::session::this_device_id(server).await?;
    *DEVICE_ID.lock().unwrap_or_else(|e| e.into_inner()) = Some(id.clone());
    Ok(id)
}

pub(super) fn cached_device_id() -> Option<String> {
    DEVICE_ID.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The sign-in changed: the next turn push asks for this device's id
/// again instead of using the old login session's.
pub(crate) fn forget_this_device() {
    *DEVICE_ID.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// What a turn's push to the account came to.
#[derive(Debug)]
enum AccountSync {
    /// The sync state to record (created, or a newer version).
    Updated(chatty_core::models::conversation::ConversationSync),
    /// 410: deleted on the account. Local-only from now on, the local copy
    /// kept; the server's message is shown once.
    Deleted(String),
    /// 413 (AGE-2156): too large for the server. It stays synced, but is not
    /// syncing, and the user is told so, with the next step.
    TooLarge,
}

impl AccountSync {
    /// The events that carry this outcome into the engine.
    fn into_events(self) -> Vec<AppEvent> {
        use chatty_core::models::conversation::ConversationSync;
        match self {
            Self::Updated(sync) => vec![AppEvent::SyncUpdated(sync)],
            Self::Deleted(message) => vec![
                AppEvent::SyncUpdated(ConversationSync::LocalOnly),
                AppEvent::Notice(message),
            ],
            Self::TooLarge => vec![AppEvent::Notice(format!(
                "{} Type /new to start one.",
                chatty_core::services::hive_sync::TOO_LARGE_TO_SYNC
            ))],
        }
    }
}

/// Send a finished turn to the account (see [`ChatEngine::sync_to_account`]).
/// `None` when the user is not signed in, has new-conversation sync off for a
/// new conversation, or the server could not be reached.
async fn push_turn_to_account(
    snapshot: chatty_core::models::conversation::ConversationSnapshot,
    sync: chatty_core::models::conversation::ConversationSync,
    first_turn: bool,
) -> Option<AccountSync> {
    use chatty_core::models::conversation::ConversationSync;
    use chatty_core::services::hive_sync::{HttpHiveHistoryApi, sync_after_turn};

    // Unit tests never reach for the real sign-in.
    if cfg!(test) {
        return None;
    }
    let session = crate::hive_auth::signed_in_session().await?;
    let desktop = chatty_core::hive_settings_repository().load().await.ok()?;
    if matches!(sync, ConversationSync::LocalOnly) && !desktop.sync_new_conversations {
        return None;
    }
    let server_url = chatty_core::tui_hive::hive_url(&desktop)
        .trim_end_matches('/')
        .to_string();
    let device = this_device(&chatty_core::session::HandoffServer::new(
        &server_url,
        Some(session.clone()),
    ))
    .await
    .map_err(|error| tracing::debug!(%error, "No Hive device id; not syncing"))
    .ok()?;
    let body = snapshot
        .to_data()
        .map_err(|error| tracing::warn!(?error, "Could not build the conversation for Hive"))
        .ok()?;
    let api = HttpHiveHistoryApi::new(&server_url, Some(session.clone()));
    let retry_body = body.clone();
    match sync_after_turn(
        &api,
        &server_url,
        &device,
        &snapshot.id,
        &sync,
        first_turn,
        body,
    )
    .await
    {
        Ok(updated) => updated.map(AccountSync::Updated),
        // Deleted on the account: local-only from now on, the local copy
        // kept, and the server's message shown once.
        Err(chatty_core::services::hive_sync::PushError::Deleted(message)) => {
            Some(AccountSync::Deleted(message))
        }
        Err(chatty_core::services::hive_sync::PushError::TooLarge) => Some(AccountSync::TooLarge),
        // 412: the account's copy moved on (a rename on the web). Only the
        // holder writes the history, so what changed is metadata: take the
        // server's version and title, and push once more (AGE-2122).
        Err(chatty_core::services::hive_sync::PushError::Stale) => {
            push_after_stale(
                &api,
                &server_url,
                session,
                &device,
                &snapshot.id,
                &sync,
                retry_body,
            )
            .await
        }
        Err(error) => {
            tracing::debug!(%error, "Could not sync the conversation to Hive");
            None
        }
    }
}

/// [`push_turn_to_account`] after a 412 (AGE-2122): see
/// [`chatty_core::services::hive_sync::sync_after_stale`].
async fn push_after_stale(
    api: &chatty_core::services::hive_sync::HttpHiveHistoryApi,
    server_url: &str,
    session: std::sync::Arc<chatty_core::hive::HiveSession>,
    device: &str,
    local_id: &str,
    sync: &chatty_core::models::conversation::ConversationSync,
    body: chatty_core::repositories::ConversationData,
) -> Option<AccountSync> {
    use chatty_core::services::hive_sync::{HttpHiveConversationsApi, PushError, sync_after_stale};

    let conversations = HttpHiveConversationsApi::new(server_url, Some(session));
    match sync_after_stale(
        api,
        &conversations,
        server_url,
        device,
        local_id,
        sync,
        body,
    )
    .await
    {
        Ok(Some(updated)) => Some(AccountSync::Updated(updated)),
        Err(PushError::TooLarge) => Some(AccountSync::TooLarge),
        Ok(None) => {
            tracing::info!(target: "chatty::hive", conv_id = %local_id, "Not pushing after a 412: another device holds it now");
            None
        }
        Err(error) => {
            tracing::info!(target: "chatty::hive", conv_id = %local_id, %error, attempt = 2, "Could not sync the conversation to Hive after a 412");
            None
        }
    }
}

/// This process's plugin meter, installed once at start-up.
static PLUGIN_METER: OnceLock<Arc<ModuleMeter>> = OnceLock::new();

/// Build this process's plugin meter from the installed extensions and the
/// Hive sign-in (AGE-837): a spec's paid plugin is admitted and reported
/// exactly like a call through the desktop's gateway. Later calls are
/// no-ops.
pub(crate) async fn install_plugin_meter(own_session: bool) {
    if PLUGIN_METER.get().is_some() {
        return;
    }
    let (extensions, hive) = tokio::join!(
        chatty_core::extensions_repository().load(),
        chatty_core::hive_settings_repository().load(),
    );
    // The root process owns the sign-in and refreshes it. A participant
    // worker borrows the root's pair and never refreshes: a second process
    // spending the refresh token would be reuse (AGE-2084).
    let registry_url = hive.unwrap_or_default().registry_url().to_string();
    let session = if own_session {
        Some(crate::hive_auth::session().await)
    } else {
        Some(Arc::new(HiveSession::borrowed(
            registry_url.clone(),
            owner_pair().await,
        )))
    };
    let meter = session_meter(&extensions.unwrap_or_default(), &registry_url, session).await;
    let _ = PLUGIN_METER.set(Arc::new(meter));
}

/// The pair of the process that owns the login: the TUI's when one is
/// stored, else the desktop's.
async fn owner_pair() -> Option<chatty_core::hive::TokenPair> {
    if let Ok(tui) = chatty_core::hive_tui_settings_repository().load().await
        && let Some(pair) = tui.token_pair()
    {
        return Some(pair);
    }
    chatty_core::hive_settings_repository()
        .load()
        .await
        .ok()
        .and_then(|desktop| desktop.token_pair())
}

/// Where a spec's plugins are found (PL-U2, AGE-616): the module
/// directory, the configured models their `llm::complete` may name, and the
/// meter their calls go through.
pub(crate) fn plugin_host(
    module_settings: &ModuleSettingsModel,
    models: &ModelsModel,
    providers: &[ProviderConfig],
) -> PluginHost {
    PluginHost {
        module_roots: vec![PathBuf::from(&module_settings.module_dir)],
        models: models.models().to_vec(),
        providers: providers.to_vec(),
        meter: PLUGIN_METER.get().cloned().unwrap_or_default(),
    }
}

/// The local roster's specs (PL-U5): a `--team`'s agents, else the specs
/// module settings declare, else every exposed spec the workspace reaches.
/// A declared spec that does not load leaves it empty, with a warning.
pub(crate) fn load_agent_roster(
    team: Option<&Team>,
    module_settings: &ModuleSettingsModel,
    workspace: Option<&str>,
) -> Vec<AgentSpec> {
    if let Some(team) = team {
        return team.agents.clone();
    }
    chatty_core::agent_spec::load_roster(&module_settings.virtual_agents, workspace.map(Path::new))
        .unwrap_or_else(|error| {
            warn!(
                error = format!("{error:#}"),
                "The declared agent roster does not load"
            );
            Vec::new()
        })
}

/// The first line of a background task's note, for the transcript.
fn notice_line(note: &str) -> String {
    note.lines().next().unwrap_or(note).to_string()
}

/// Said when a background task's note waits for the user (AGE-2363).
fn notice_waiting_line() -> String {
    format!(
        "Waiting for your next message: background commands already started {} replies in \
         a row on their own, so their results reach the agent when you send something.",
        chatty_core::session::MAX_NOTICE_TURNS
    )
}

/// One background task as `/bg` lists it.
fn task_line(task: &chatty_core::services::shell_service::TaskInfo) -> String {
    use chatty_core::services::shell_service::TaskStatus;
    let status = match task.status {
        TaskStatus::Running => "running".to_string(),
        TaskStatus::Exited { exit_code } => format!("exited {exit_code}"),
        TaskStatus::Stopped => "stopped".to_string(),
    };
    format!(
        "  {} · {status} · {} · {}",
        task.id,
        format_seconds(task.seconds),
        task.command
    )
}

/// `m:ss`, or `h:mm:ss` past an hour.
pub fn format_seconds(seconds: u64) -> String {
    let (h, m, s) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// `event` reconstructed as the [`SessionEvent`](chatty_core::session::SessionEvent)
/// [`SwarmTrace::apply`](chatty_core::services::swarm_trace::SwarmTrace::apply)
/// acts on, so the tree `/swarm` renders stays live (TB-1/TB-5, AGE-667).
/// `AppEvent` is `SessionEvent`'s own stream projection (see
/// `events.rs`'s `From` impl), so every variant `apply` cares about has an
/// `AppEvent` counterpart to rebuild from; the rest fold into `None`.
fn swarm_session_event(event: &AppEvent) -> Option<chatty_core::session::SessionEvent> {
    use chatty_core::session::SessionEvent;
    Some(match event {
        AppEvent::StreamStarted => SessionEvent::TurnStarted,
        AppEvent::TextChunk(text) => SessionEvent::Text(text.clone()),
        AppEvent::ToolCallStarted { id, name } => SessionEvent::ToolCallStarted {
            id: id.clone(),
            name: name.clone(),
        },
        AppEvent::ToolCallInput { id, arguments } => SessionEvent::ToolCallInput {
            id: id.clone(),
            arguments: arguments.clone(),
        },
        AppEvent::ToolCallResult { id, result } => SessionEvent::ToolCallResult {
            id: id.clone(),
            result: result.clone(),
        },
        AppEvent::ToolCallError { id, error } => SessionEvent::ToolCallError {
            id: id.clone(),
            error: error.clone(),
        },
        AppEvent::TokenUsage(usage) => SessionEvent::TokenUsage(usage.clone()),
        AppEvent::PluginUsage(usage) => SessionEvent::PluginUsage(usage.clone()),
        AppEvent::Delegation(progress) => SessionEvent::Delegation(progress.clone()),
        AppEvent::SwarmEvent(batch) => SessionEvent::SwarmEvent(batch.clone()),
        AppEvent::StreamError(error) => SessionEvent::Error(error.clone()),
        AppEvent::StreamCancelled => SessionEvent::Cancelled,
        AppEvent::StreamCompleted => SessionEvent::TurnEnded,
        _ => return None,
    })
}

/// Configuration for constructing a new `ChatEngine`.
pub struct ChatEngineConfig {
    pub model_config: ModelConfig,
    pub provider_config: ProviderConfig,
    pub execution_settings: ExecutionSettingsModel,
    pub module_settings: ModuleSettingsModel,
    /// The `--broker`/`--team` leader's own gateway, not started yet (BI-2,
    /// AGE-634): `list_agents`/`invoke_agent` start it on first use.
    pub broker: Option<Arc<dyn LazyBroker>>,
    pub models: ModelsModel,
    pub providers: Vec<ProviderConfig>,
    pub mcp_service: Option<McpService>,
    pub memory_service: Option<MemoryService>,
    pub search_settings:
        Option<chatty_core::settings::models::search_settings::SearchSettingsModel>,
    pub embedding_service: Option<chatty_core::services::EmbeddingService>,
    pub user_secrets: Vec<(String, String)>,
    pub remote_agents: Vec<A2aAgentConfig>,
    /// The agent spec this process runs as (AGE-614), validated at
    /// start-up: its role, disabled tool groups, skills and budgets reach
    /// the agent through `AgentBuildContext::from_spec`.
    pub spec: AgentSpec,
    /// The team directory this process leads under `--team` (ADR-0011 C13,
    /// AGE-407): its skill is served by `read_skill`, and its first-turn
    /// instruction opens the first human turn. `None` for everything else.
    pub team: Option<Team>,
    /// Whether `spec` is a named spec (`--agent <spec>`, a delegated
    /// worker's `--agent-json`) rather than the bare root: without a team,
    /// a named spec is offered its callers-only members too, and the
    /// broker's delegation policy decides (AGE-998).
    pub runs_as_spec: bool,
    pub is_sub_agent: bool,
    /// Set to `true` when all services were loaded eagerly (headless mode).
    /// Set to `false` when services are deferred to background (interactive mode).
    pub services_loaded: bool,
    /// Which recovery table applies to a stream-ending error (AGE-244 / D5).
    pub surface: StreamSurface,
}

impl ChatEngine {
    pub fn new(config: ChatEngineConfig, event_tx: mpsc::UnboundedSender<AppEvent>) -> Self {
        let skill_service =
            chatty_core::services::SkillService::new(config.embedding_service.clone());
        let mut session = AgentSession::new(AgentSessionConfig {
            execution_settings: config.execution_settings.clone(),
            surface: config.surface,
            // The interactive TUI never ran the loop guard; headless keeps its
            // own over `AppEvent`s until AGE-196 decides whether it folds in.
            loop_guard: false,
        });
        // Delegated lines are priced at the model they name (AGE-682).
        session.set_price_book(config.models.price_book());
        let agent_roster = load_agent_roster(
            config.team.as_ref(),
            &config.module_settings,
            config.execution_settings.workspace_dir.as_deref(),
        );
        Self {
            session,
            hosted: None,
            model_config: config.model_config,
            provider_config: config.provider_config,
            execution_settings: config.execution_settings,
            module_settings: config.module_settings,
            broker: config.broker,
            models: config.models,
            providers: config.providers,
            mcp_service: config.mcp_service,
            memory_service: config.memory_service,
            search_settings: config.search_settings,
            embedding_service: config.embedding_service,
            skill_service,
            pending_clarification: None,
            user_secrets: config.user_secrets,
            agent_roster,
            remote_agents: config.remote_agents,
            spec: config.spec,
            pending_first_turn: config.team.as_ref().and_then(Team::first_turn_instruction),
            team: config.team,
            runs_as_spec: config.runs_as_spec,
            is_sub_agent: config.is_sub_agent,
            transcript: Transcript::new(),
            is_streaming: false,
            pending_approval: None,
            approval_backlog: std::collections::VecDeque::new(),
            pending_restore_text: None,
            swarm_trace: chatty_core::services::swarm_trace::SwarmTrace::new(),
            mailbox: Mailbox::new(),
            steering: false,
            background_tasks: false,
            background_shell: None,
            ended_as: None,
            total_input_tokens: 0,
            total_output_tokens: 0,
            total_cache_read_tokens: 0,
            total_cache_write_tokens: 0,
            current_turn: None,
            turn_started_at: None,
            last_turn_usage: None,
            title: "New Chat".to_string(),
            is_ready: false,
            services_loaded: config.services_loaded,
            git_branch: None,
            pull_request: None,
            model_picker: None,
            tool_picker: None,
            scroll_offset: 0,
            pinned_to_bottom: true,
            last_content_height: 0,
            last_chat_area: ratatui::layout::Rect::default(),
            verbose_tools: false,
            expanded_tools: Default::default(),
            tool_hits: Vec::new(),
            chat_scroll_top: 0,
            chat_inner: ratatui::layout::Rect::default(),
            pastes: PasteStore::default(),
            event_tx,
            init_generation: 0,
            cloud: Default::default(),
        }
    }

    /// Record a clipboard paste and return the text to insert into the input
    /// box: the paste itself when it is short, otherwise a reference.
    pub fn record_paste(&mut self, text: &str) -> String {
        self.pastes.insert(text)
    }

    /// Replace every paste reference in `input` with the text it stands for.
    pub fn expand_pastes(&self, input: &str) -> String {
        self.pastes.expand(input)
    }

    /// The full text of paste `id`, for `/paste <n>`.
    pub fn paste_text(&self, id: usize) -> Option<&str> {
        self.pastes.get(id)
    }

    /// Flip between the folded tool-call summary and the full payloads.
    /// Returns the new state so the caller can report it.
    pub fn toggle_verbose_tools(&mut self) -> bool {
        self.verbose_tools = !self.verbose_tools;
        self.verbose_tools
    }

    pub fn refresh_workspace_context(&mut self) {
        // Specs live under the workspace, so the roster moves with it.
        self.refresh_agent_roster();
        let workspace_dir = self.execution_settings.workspace_dir.clone();
        let event_tx = self.event_tx.clone();
        tokio::task::spawn_blocking({
            let workspace_dir = workspace_dir.clone();
            let event_tx = event_tx.clone();
            move || {
                let branch = detect_git_branch(workspace_dir.as_deref());
                let _ = event_tx.send(AppEvent::GitBranchDetected(branch));
            }
        });

        // The pull-request lookup shells out to `gh` / the GitHub API, so it
        // runs on its own and reports separately; the branch must never wait
        // on it.
        if !self.execution_settings.git_enabled {
            let _ = event_tx.send(AppEvent::PullRequestDetected(None));
            return;
        }
        tokio::spawn(async move {
            let Some(workspace) = workspace_dir
                .map(PathBuf::from)
                .or_else(|| std::env::current_dir().ok())
            else {
                return;
            };
            let summary = resolve_pull_request(&workspace).await;
            let _ = event_tx.send(AppEvent::PullRequestDetected(summary.map(Box::new)));
        });
    }

    /// Pin the chat viewport to the bottom so new content is auto-followed.
    pub fn pin_to_bottom(&mut self) {
        self.scroll_offset = 0;
        self.pinned_to_bottom = true;
    }

    /// Scroll the chat up by `lines`. Unpins auto-follow so the view stays put
    /// when new streaming content arrives.
    /// A click at screen cell (`column`, `row`): open or close the tool
    /// header under it. Returns whether it landed on one.
    pub fn click_tool(&mut self, column: u16, row: u16) -> bool {
        let inner = self.chat_inner;
        let inside = inner.width > 0
            && inner.height > 0
            && column >= inner.x
            && column < inner.x.saturating_add(inner.width)
            && row >= inner.y
            && row < inner.y.saturating_add(inner.height);
        if !inside {
            return false;
        }
        let content_row = self.chat_scroll_top.saturating_add(row - inner.y);
        let Some(hit) = self.tool_hits.iter().find(|hit| hit.row == content_row) else {
            return false;
        };
        let key = hit.key.clone();
        if !self.expanded_tools.remove(&key) {
            self.expanded_tools.insert(key);
        }
        true
    }

    pub fn scroll_up(&mut self, lines: u16) {
        if lines == 0 {
            return;
        }
        self.scroll_offset = self.scroll_offset.saturating_add(lines);
        self.pinned_to_bottom = false;
    }

    /// Scroll the chat down by `lines`. Re-pins to the bottom once we land at 0.
    pub fn scroll_down(&mut self, lines: u16) {
        if lines == 0 {
            return;
        }
        self.scroll_offset = self.scroll_offset.saturating_sub(lines);
        if self.scroll_offset == 0 {
            self.pinned_to_bottom = true;
        }
    }

    /// The broker's virtual agents by name: the `--team` roster when this
    /// process leads a team (held apart from `module_settings`, which
    /// `/modules` saves to disk; AGE-382/AGE-407), else what module settings
    /// declare, else every exposed spec (PL-U5); a named spec's include the
    /// callers-only members (AGE-998).
    pub(crate) fn local_agents(&self) -> Vec<String> {
        match self.team.as_ref() {
            Some(team) => team.agent_names(),
            None => self.module_settings.local_agent_names(
                self.execution_settings
                    .workspace_dir
                    .as_deref()
                    .map(std::path::Path::new),
                self.runs_as_spec,
            ),
        }
    }

    /// Re-read the local roster's specs from the workspace (PL-U5).
    pub(crate) fn refresh_agent_roster(&mut self) {
        self.agent_roster = load_agent_roster(
            self.team.as_ref(),
            &self.module_settings,
            self.execution_settings.workspace_dir.as_deref(),
        );
    }

    /// Build the `AgentBuildContext` shared by `init_conversation` and
    /// `spawn_init_conversation`. `mcp_tools` is left `None`; both callers set
    /// it themselves after gathering it, since that gathering is async and,
    /// for the background path, must happen inside the spawned task rather
    /// than while still borrowing `&self` (AGE-224).
    fn build_agent_context(&self) -> AgentBuildContext {
        let built = AgentBuildContext::from_spec(
            &self.spec,
            AgentServices {
                // Ungated: `from_spec` narrows them by the spec, then gates.
                exec_settings: Some(self.execution_settings.clone()),
                user_secrets: self.user_secrets.clone(),
                memory_service: self.memory_service.clone(),
                skill_service: Some(self.skill_service.clone()),
                search_settings: self.search_settings.clone(),
                embedding_service: self.embedding_service.clone(),
                lazy_broker: self.broker.clone(),
                local_agents: self.local_agents(),
                remote_agents: self.remote_agents.clone(),
                plugin_host: plugin_host(&self.module_settings, &self.models, &self.providers),
            },
        )
        .expect("the run's agent spec was validated at start-up");
        AgentBuildContext {
            team_skill: self.team.as_ref().and_then(Team::skill),
            ..built.context
        }
    }

    /// Initialize the conversation (async — creates agent with tools)
    pub async fn init_conversation(&mut self) -> Result<()> {
        // Bump generation so any in-flight background init is ignored
        self.init_generation += 1;

        let id = uuid::Uuid::new_v4().to_string();

        // Gather MCP tools if service is available
        let mcp_tools = match self.mcp_service {
            Some(ref svc) => chatty_core::services::gather_mcp_tools(svc).await,
            None => None,
        };

        let mut ctx = self.build_agent_context();
        ctx.mcp_tools = mcp_tools;

        self.session
            .create_conversation(
                id,
                "New Chat".to_string(),
                &self.model_config,
                &self.provider_config,
                ctx,
            )
            .await
            .context("Failed to create conversation")?;

        self.is_ready = true;
        Ok(())
    }

    /// Spawn conversation initialization as a background task.
    ///
    /// The result is delivered via `AppEvent::ConversationInitialized` so the
    /// TUI can render immediately while the agent is being built. Each call
    /// increments an internal generation counter; if `init_conversation()` or
    /// another `spawn_init_conversation()` runs before the background task
    /// finishes, the stale result is silently discarded by the event handler.
    pub fn spawn_init_conversation(&mut self) {
        self.init_generation += 1;
        let generation = self.init_generation;

        let id = uuid::Uuid::new_v4().to_string();
        let model_config = self.model_config.clone();
        let provider_config = self.provider_config.clone();
        let mcp_service = self.mcp_service.clone();
        // Built off the session (its stores go into the tools) but outside
        // it: the task cannot hold the engine, so the conversation comes
        // back through `ConversationInitialized`.
        let mut ctx = self.session.build_context(self.build_agent_context());
        let event_tx = self.event_tx.clone();

        tokio::spawn(async move {
            // Gather MCP tools
            ctx.mcp_tools = match mcp_service {
                Some(ref svc) => chatty_core::services::gather_mcp_tools(svc).await,
                None => None,
            };

            let result = Conversation::new(
                id,
                "New Chat".to_string(),
                &model_config,
                &provider_config,
                ctx,
            )
            .await;

            match result {
                Ok(conversation) => {
                    if event_tx
                        .send(AppEvent::ConversationInitialized {
                            conversation: Box::new(conversation),
                            generation,
                        })
                        .is_err()
                    {
                        warn!(
                            generation,
                            "Failed to send ConversationInitialized event (receiver dropped)"
                        );
                    }
                }
                Err(e) => {
                    if event_tx
                        .send(AppEvent::ConversationInitFailed(format!("{:#}", e)))
                        .is_err()
                    {
                        warn!("Failed to send ConversationInitFailed event (receiver dropped)");
                    }
                }
            }
        });
    }

    /// Send a message and start streaming the response — or, while a turn
    /// is streaming, queue it in the mailbox to run once that turn ends
    /// (AGE-482).
    ///
    /// A message sent while a turn that can take it runs is delivered at
    /// that turn's next step, after the tool call running then (AGE-2329);
    /// if the turn ends first it runs on its own, in the order sent.
    pub fn send_message(&mut self, message: String) {
        let arrival = if self.is_streaming && self.steering {
            Arrival::Steer {
                text: self.pastes.expand(&message),
                message: QueuedSend::message(message.clone()),
            }
        } else {
            Arrival::Message(QueuedSend::message(message.clone()))
        };
        let decision = self.mailbox.arrive(arrival, self.is_streaming);
        self.act_on(decision, &message);
    }

    /// Send `message` after the running turn only, never into it (Ctrl+X
    /// Enter, AGE-2329).
    pub fn send_after_turn(&mut self, message: String) {
        let decision = self.mailbox.arrive(
            Arrival::Message(QueuedSend::message(message.clone())),
            self.is_streaming,
        );
        self.act_on(decision, &message);
    }

    /// Interrupt the running turn, keeping what it did, and send what is
    /// queued right away (Esc, and Ctrl+Enter on an empty input; AGE-2329).
    pub fn send_queued_now(&mut self) {
        let decision = self.mailbox.arrive(Arrival::Flush, self.is_streaming);
        match decision {
            Decision::Cancel => {
                // A running shell command goes on in the background rather
                // than being cut off (AGE-2363).
                self.move_running_command_to_background();
                let what = if self.mailbox.is_empty() {
                    "Interrupting the turn.".to_string()
                } else {
                    format!(
                        "Interrupting the turn; sending {} queued now.",
                        self.mailbox.len()
                    )
                };
                self.add_system_message(what);
                self.cancel_turn();
            }
            other => self.act_on(other, ""),
        }
    }

    /// Take every queued message that has not reached the agent back for
    /// editing (Up on an empty input, AGE-2329): their texts, oldest first,
    /// one per paragraph. `None` when nothing could be taken back.
    pub fn take_back_queued(&mut self) -> Option<String> {
        let waiting: Vec<_> = self
            .mailbox
            .pending()
            .filter(|q| !q.follow_up && !q.notice)
            .map(|q| (q.id, q.message.message.clone()))
            .collect();
        let mut texts = Vec::new();
        for (id, text) in waiting {
            if let Decision::Withdrawn(_) = self
                .mailbox
                .arrive(Arrival::Withdraw(id), self.is_streaming)
            {
                texts.push(text);
            }
        }
        (!texts.is_empty()).then(|| texts.join("\n\n"))
    }

    /// How many queued messages wait for the running turn's next step
    /// rather than for the turn to end.
    pub fn steering_count(&self) -> usize {
        self.mailbox
            .pending()
            .filter(|q| self.mailbox.is_steering(q.id))
            .count()
    }

    /// `/agent <name> <prompt>`: a turn of the active conversation handed to
    /// `delegation`'s agent through the conversation's own broker (ADR-0020),
    /// so the delegation reaches it exactly as a model-issued `invoke_agent`
    /// would (AGE-747). Queued like any message while a turn streams.
    pub fn send_delegation(&mut self, delegation: Delegation) {
        let text = delegation.user_text();
        let send = QueuedSend {
            message: text.clone(),
            delegation: Some(delegation),
        };
        let decision = self
            .mailbox
            .arrive(Arrival::Message(send), self.is_streaming);
        self.act_on(decision, &text);
    }

    /// Run `message` *instead of* the turn in flight: the turn is cancelled
    /// and this message goes next, ahead of anything queued (`/now`).
    pub fn interrupt(&mut self, message: String) {
        let decision = self.mailbox.arrive(
            Arrival::Interrupt(QueuedSend::message(message.clone())),
            self.is_streaming,
        );
        self.act_on(decision, &message);
    }

    /// Take back the message queued last (`/unqueue`).
    pub fn unqueue(&mut self) {
        let Some(id) = self.mailbox.last_queued() else {
            self.add_system_message("Nothing is queued.".to_string());
            return;
        };
        match self
            .mailbox
            .arrive(Arrival::Withdraw(id), self.is_streaming)
        {
            Decision::Withdrawn(_) => self.add_system_message(format!(
                "Took back the last queued message ({} left).",
                self.mailbox.len()
            )),
            Decision::Refused(refusal) => {
                self.add_system_message(format!("Cannot take it back: {refusal}."))
            }
            _ => {}
        }
    }

    /// How many messages wait for the turn to end.
    pub fn queued_count(&self) -> usize {
        self.mailbox.len()
    }

    fn act_on(&mut self, decision: Decision<QueuedSend>, text: &str) {
        match decision {
            Decision::Dispatch(next) => self.dispatch(next),
            Decision::Queued { id, position } => {
                let when = if self.mailbox.is_steering(id) {
                    " (will be sent after the next tool call)"
                } else {
                    ""
                };
                self.add_system_message(format!("Queued #{position}: {text}{when}"));
            }
            Decision::Cancel => {
                self.move_running_command_to_background();
                self.add_system_message(format!("Interrupting the turn; next: {text}"));
                self.cancel_turn();
            }
            Decision::Refused(refusal) => {
                self.add_system_message(format!("Not sent: {refusal}."));
            }
            Decision::Withdrawn(_) | Decision::Nothing => {}
        }
    }

    /// The turn ended; run whatever the mailbox says is next.
    fn drain_mailbox(&mut self, end: TurnEnd) {
        match self.mailbox.turn_ended(end) {
            Some(next) => self.dispatch(next),
            None if self.mailbox.notice_waits_for_user() => {
                self.add_system_message(notice_waiting_line())
            }
            None => {}
        }
    }

    /// Start the turn a queued entry asks for: a background task's note
    /// (AGE-2363) as a line of its own, the user's message as their bubble.
    fn dispatch(&mut self, next: chatty_core::session::Queued<QueuedSend>) {
        if next.notice {
            self.add_system_message(notice_line(&next.message.message));
        }
        let kind = next.turn_kind();
        self.send_message_inner(next.message, kind, !next.follow_up && !next.notice);
    }

    // ── Background shell commands (AGE-2363) ─────────────────────────────

    /// Let the agent run shell commands in the background: the interactive
    /// TUI delivers their notes. Headless and worker runs never call this.
    pub fn enable_background_tasks(&mut self) {
        self.background_tasks = true;
    }

    /// The conversation's shell, when its background events reach this
    /// engine.
    fn background_shell(&self) -> Option<Arc<chatty_core::services::shell_service::ShellSession>> {
        let wired = self.background_shell.as_ref()?.upgrade()?;
        let current = self.session.conversation()?.shell_session()?;
        Arc::ptr_eq(&wired, &current).then_some(current)
    }

    /// Have the conversation's shell report its background tasks here.
    fn wire_background(&mut self) {
        if !self.background_tasks || self.hosted.is_some() || self.background_shell().is_some() {
            return;
        }
        let Some(shell) = self
            .session
            .conversation()
            .and_then(|conversation| conversation.shell_session())
        else {
            return;
        };
        let mut events = shell.enable_background();
        let event_tx = self.event_tx.clone();
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                if event_tx.send(AppEvent::Background(event)).is_err() {
                    break;
                }
            }
        });
        self.background_shell = Some(Arc::downgrade(&shell));
    }

    /// The background tasks still running, for the status bar.
    pub fn running_background_tasks(&self) -> Vec<chatty_core::services::shell_service::TaskInfo> {
        self.background_shell()
            .map(|shell| {
                shell
                    .background_tasks()
                    .into_iter()
                    .filter(|t| {
                        t.status == chatty_core::services::shell_service::TaskStatus::Running
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Ctrl+B: move the agent's running shell command to the background.
    pub fn move_to_background(&mut self) {
        if !self.move_running_command_to_background() {
            self.add_system_message(
                "No shell command of the agent's is running in the foreground.".to_string(),
            );
        }
    }

    /// Move the agent's running foreground command, if any, to the
    /// background instead of letting a cancel cut it off ("send now").
    /// Whether one moved.
    fn move_running_command_to_background(&mut self) -> bool {
        let Some(task) = self
            .background_shell()
            .and_then(|shell| shell.detach_foreground())
        else {
            return false;
        };
        self.add_system_message(format!(
            "Moved `{}` to the background as {}; its result reaches the agent when it ends \
             (/bg lists the tasks, /bg stop {} stops it).",
            task.command, task.id, task.id
        ));
        true
    }

    /// `/bg`: list the background tasks; `/bg stop <id>`: stop one.
    pub fn background_command(&mut self, arg: Option<&str>) {
        let Some(shell) = self.background_shell() else {
            self.add_system_message("No background tasks in this conversation.".to_string());
            return;
        };
        let words: Vec<&str> = arg.unwrap_or_default().split_whitespace().collect();
        match words.as_slice() {
            [] | ["list"] => {
                let tasks = shell.background_tasks();
                if tasks.is_empty() {
                    self.add_system_message(
                        "No background tasks in this conversation.".to_string(),
                    );
                    return;
                }
                let lines: Vec<String> = tasks.iter().map(task_line).collect();
                self.add_system_message(format!("Background tasks:\n{}", lines.join("\n")));
            }
            ["stop", id] => {
                match shell.stop_background(id, chatty_core::services::shell_service::StopBy::User)
                {
                    Ok(task) => self.add_system_message(format!("Stopped {}.", task.id)),
                    Err(e) => self.add_system_message(format!("Cannot stop it: {e}.")),
                }
            }
            _ => self.add_system_message("Usage: /bg [list] | /bg stop <id>".to_string()),
        }
    }

    /// A background task's event: a note goes to the mailbox, which lands it
    /// at the running turn's next step or starts a turn with it.
    fn on_background_event(
        &mut self,
        event: chatty_core::services::shell_service::BackgroundEvent,
    ) {
        let chatty_core::services::shell_service::BackgroundEvent::Finished { note, .. } = event
        else {
            return;
        };
        let decision = self.mailbox.arrive(
            Arrival::Notice {
                message: QueuedSend::message(note.clone()),
                text: note.clone(),
            },
            self.is_streaming,
        );
        match decision {
            Decision::Dispatch(next) => self.dispatch(next),
            Decision::Queued { .. } if self.mailbox.notice_waits_for_user() => {
                self.add_system_message(format!(
                    "{} — {}",
                    notice_line(&note),
                    notice_waiting_line()
                ));
            }
            Decision::Queued { id, .. } => {
                // The mailbox offers it to every running turn; only a turn
                // that takes messages in mid-turn reads it at its next step.
                let when = if self.steering && self.mailbox.is_steering(id) {
                    "the agent reads it at its next step"
                } else {
                    "the agent reads it when it can"
                };
                self.add_system_message(format!("{} — {when}.", notice_line(&note)));
            }
            _ => {}
        }
    }

    /// Inject an agent-protocol / loop-guard follow-up without pushing a user
    /// bubble — the earlier system line (`Agent protocol follow-up: …`, or
    /// the loop-guard/deadline `eprintln!` in headless) is the only visible
    /// signal (AGE-242 / D3, mirrors the desktop's `send_protocol_follow_up`).
    pub fn send_protocol_follow_up(&mut self, message: String) {
        self.send_message_inner(
            QueuedSend::message(message),
            TurnKind::ProtocolFollowUp,
            false,
        );
    }

    fn send_message_inner(&mut self, send: QueuedSend, kind: TurnKind, show_in_transcript: bool) {
        let Some(input) = self.prepare_send(send, kind, show_in_transcript) else {
            return;
        };
        let event_tx = self.event_tx.clone();
        // The one line that differs between a local and a hosted conversation:
        // who opens the stream. Everything downstream — the events, the
        // display, the finalize — is identical, because the wire is a
        // serialization of `SessionEvent` and nothing else (AGE-298).
        match turn_transport::begin_turn(
            &mut self.session,
            self.hosted.as_mut(),
            input,
            Arc::new(AtomicBool::new(false)),
            move |event| {
                let _ = event_tx.send(AppEvent::from(event));
            },
        ) {
            Ok(turn) => {
                tokio::spawn(turn);
            }
            Err(e) => {
                warn!(error = ?e, "Failed to start the turn");
                self.is_streaming = false;
            }
        }
    }

    /// The display side of a send: the user bubble, the assistant
    /// placeholder, and the `TurnInput` the session gets. `None` when the
    /// engine is not ready or a turn is already streaming.
    fn prepare_send(
        &mut self,
        send: QueuedSend,
        kind: TurnKind,
        show_in_transcript: bool,
    ) -> Option<TurnInput> {
        if !self.is_ready || self.is_streaming || self.session.conversation().is_none() {
            return None;
        }
        let QueuedSend {
            message,
            delegation,
        } = send;

        // The sender says what the turn is; only a real human turn resets
        // the todo protocol state (AGE-150). A delegation is always a human
        // turn: `/agent` names its own target, it is never the loop's own
        // follow-up text.
        let kind = if delegation.is_some() {
            TurnKind::Human
        } else {
            kind
        };

        // A `--team` leader's first human turn opens with the skill to
        // follow (AGE-407); shown in the transcript too, since it is what
        // the model was asked. Taken only by a human turn that is not a
        // delegation, so a protocol follow-up or `/agent` arriving first
        // leaves it for the human turn after.
        let message = match (&kind, &delegation) {
            (TurnKind::Human, None) => match self.pending_first_turn.take() {
                Some(instruction) => format!("{instruction}\n\n{message}"),
                None => message,
            },
            _ => message,
        };

        // Reset scroll to bottom when sending
        self.pin_to_bottom();
        self.transcript.reset_delegation_row();

        // Add user message to display, unless this is a protocol follow-up
        // that already rendered its own system line (AGE-242 / D3).
        if show_in_transcript {
            self.transcript.push_user(message.clone());
        }

        // Start assistant placeholder
        self.transcript.start_assistant();
        self.is_streaming = true;

        // Settings are the engine's (slash commands and headless recovery
        // change them); the session reads its copy at the start of a turn.
        self.session.set_config(AgentSessionConfig {
            execution_settings: self.execution_settings.clone(),
            ..self.session.config().clone()
        });

        // The transcript keeps the `[Pasted text #N …]` reference the user
        // sees; the model gets the paste in full (AGE-341). A delegation's
        // text is already just `/agent <name> <prompt>`, with nothing to
        // expand.
        let expanded = self.pastes.expand(&message);
        let mut input = TurnInput::text(expanded.clone());
        // A local turn that asks a model takes in what the user sends
        // meanwhile at its next step (AGE-2329); the session also checks
        // the setting. A cloud turn and a delegation queue it.
        self.steering = delegation.is_none()
            && self.hosted.is_none()
            && self.execution_settings.mid_turn_messages;
        if self.steering {
            input.steer = Some(self.mailbox.steer_inbox());
        }
        // A command the agent runs in the background reports back through
        // this engine (AGE-2363).
        self.wire_background();
        // A small text file the typed text `@`-mentions goes along as its
        // own `<file_context>` part, as in the desktop app (AGE-2192).
        if kind == TurnKind::Human && delegation.is_none() {
            let cwd = self.current_working_directory();
            input.contents.extend(
                chatty_core::at_mention::mention_blocks(&expanded, Path::new(&cwd), &[])
                    .into_iter()
                    .map(|block| rig_core::message::UserContent::text(block.block)),
            );
        }
        Some(TurnInput {
            kind,
            delegation,
            ..input
        })
    }

    /// Process an AppEvent and return what the main loop should do
    pub fn handle_event(&mut self, event: AppEvent) -> EngineAction {
        if let Some(session_event) = swarm_session_event(&event) {
            self.swarm_trace.apply(&session_event);
        }
        match event {
            AppEvent::StreamStarted => {
                self.is_streaming = true;
                self.current_turn = None;
                self.turn_started_at = Some(std::time::Instant::now());
                self.pin_to_bottom();
                EngineAction::Redraw
            }
            AppEvent::TextChunk(text) => {
                self.session.append_streaming_text(&text);
                self.transcript.push_text(&text);
                EngineAction::Redraw
            }
            AppEvent::ToolCallStarted { id, name } => {
                self.session.note_tool_started(&id, &name);
                self.transcript.tool_started(id, name);
                EngineAction::Redraw
            }
            AppEvent::ToolCallInput { id, arguments } => {
                self.session.note_tool_input(&id, &arguments);
                self.transcript.tool_input(&id, &arguments);
                EngineAction::Redraw
            }
            AppEvent::ToolCallResult { id, result } => {
                self.session.note_tool_result(&id, &result);
                self.transcript.tool_result(&id, result);
                EngineAction::Redraw
            }
            AppEvent::ToolCallError { id, error } => {
                self.session.note_tool_error(&id, &error);
                self.transcript.tool_error(&id, error);
                EngineAction::Redraw
            }
            AppEvent::ApprovalRequested {
                id,
                command,
                is_sandboxed,
                asker,
            } => {
                self.session
                    .note_approval_requested(&id, &command, is_sandboxed, asker.clone());
                self.transcript.approval_requested(
                    id.clone(),
                    command.clone(),
                    is_sandboxed,
                    asker.clone(),
                );
                let approval = PendingApproval {
                    id,
                    command,
                    is_sandboxed,
                    asker,
                    shown_at: std::time::Instant::now(),
                };
                if self.pending_approval.is_none() {
                    self.pending_approval = Some(approval);
                } else {
                    self.approval_backlog.push_back(approval);
                }
                EngineAction::Redraw
            }
            AppEvent::ApprovalResolved { id, approved } => {
                self.session.note_approval_resolved(&id, approved);
                self.transcript.approval_resolved(&id, approved);
                if self.pending_approval.as_ref().is_some_and(|a| a.id == id) {
                    self.promote_next_approval();
                } else {
                    self.approval_backlog.retain(|a| a.id != id);
                }
                EngineAction::Redraw
            }
            AppEvent::ClarificationRequested { id, questions } => {
                self.session.note_clarification_requested(&id, &questions);
                self.pending_clarification = Some(PendingClarification {
                    id,
                    questions,
                    current: 0,
                    answers: Vec::new(),
                    custom: None,
                });
                EngineAction::Redraw
            }
            // The aggregate is folded into `TokenUsage` by the session; the
            // per-request `turn` index itself is only used live, here, for
            // the status bar's running turn count.
            AppEvent::ApiCallUsage(call) => {
                self.current_turn = Some(call.turn);
                EngineAction::Redraw
            }
            AppEvent::TokenUsage(usage) => {
                self.total_input_tokens =
                    self.total_input_tokens.saturating_add(usage.input_tokens);
                self.total_output_tokens =
                    self.total_output_tokens.saturating_add(usage.output_tokens);
                self.total_cache_read_tokens = self
                    .total_cache_read_tokens
                    .saturating_add(usage.cache_read_tokens);
                self.total_cache_write_tokens = self
                    .total_cache_write_tokens
                    .saturating_add(usage.cache_write_tokens);
                self.session.record_turn_usage(usage.clone());
                self.last_turn_usage = Some(usage);
                EngineAction::Redraw
            }
            // A plugin's spend counts in the totals, not in the context fill.
            AppEvent::PluginUsage(usage) => {
                self.total_input_tokens =
                    self.total_input_tokens.saturating_add(usage.input_tokens);
                self.total_output_tokens =
                    self.total_output_tokens.saturating_add(usage.output_tokens);
                self.total_cache_read_tokens = self
                    .total_cache_read_tokens
                    .saturating_add(usage.cache_read_tokens);
                self.total_cache_write_tokens = self
                    .total_cache_write_tokens
                    .saturating_add(usage.cache_write_tokens);
                self.session.note_plugin_usage(usage);
                EngineAction::Redraw
            }
            // The server's own record of a followed turn is replaced by its
            // copy of the conversation, not parked for a local finalize.
            AppEvent::TurnMessages(_) if self.is_following_cloud() => EngineAction::None,
            AppEvent::TurnMessages(messages) => {
                self.session.set_turn_messages(messages);
                EngineAction::None
            }
            // A message sent mid-turn reached the model (AGE-2329): it
            // shows where it landed, and leaves the queue.
            AppEvent::SteerDelivered(text) => {
                let landed = self.mailbox.take_landed();
                if landed.is_empty() {
                    self.transcript.steer_delivered(text);
                }
                for queued in landed {
                    if queued.notice {
                        // A background task's note (AGE-2363) is not the
                        // user's message.
                        self.add_system_message(format!(
                            "{} — delivered to the agent.",
                            notice_line(&queued.message.message)
                        ));
                    } else {
                        self.transcript.steer_delivered(queued.message.message);
                    }
                }
                EngineAction::Redraw
            }
            AppEvent::Background(event) => {
                self.on_background_event(event);
                EngineAction::Redraw
            }
            AppEvent::StreamCompleted => {
                let end = self.ended_as.take().unwrap_or(TurnEnd::Completed);
                let was_following = self.is_following_cloud();
                self.finalize_stream();
                if was_following {
                    self.mark_followed_turn_ended();
                }
                self.drain_mailbox(end);
                EngineAction::Redraw
            }
            // `Error` and `Cancelled` are always followed by the turn's
            // `TurnEnded`. The partial response is committed now, but the
            // turn stays in flight — nothing new starts and the mailbox is
            // not drained — until that `TurnEnded` arrives (AGE-522).
            AppEvent::StreamError(error) => {
                error!(error = %error, "Stream error");
                self.transcript.mark_error(&error.to_string());
                self.session.note_turn_error(&error);
                self.finalize_partial_response();
                self.ended_as = Some(TurnEnd::Error);
                EngineAction::Redraw
            }
            AppEvent::AgentProtocolFollowUp(prompt) => {
                self.add_system_message(format!("Agent protocol follow-up: {}", prompt));
                // Queued rather than dropped while a turn streams (AGE-242 /
                // D3); the mailbox keeps the loop's one-slot rule.
                match self.mailbox.arrive(
                    Arrival::FollowUp(QueuedSend::message(prompt)),
                    self.is_streaming,
                ) {
                    Decision::Dispatch(next) => self.send_protocol_follow_up(next.message.message),
                    Decision::Refused(refusal) => {
                        warn!(%refusal, "Dropping a later agent protocol follow-up");
                    }
                    _ => {}
                }
                EngineAction::Redraw
            }
            AppEvent::StreamCancelled => {
                self.transcript.mark_cancelled();
                self.finalize_partial_response();
                self.ended_as = Some(TurnEnd::Cancelled);
                EngineAction::Redraw
            }
            AppEvent::SyncUpdated(sync) => {
                if let Some(conv) = self.session.conversation_mut() {
                    conv.set_sync(sync);
                }
                // The new state (created, or a newer version) is saved too.
                self.persist_synced();
                EngineAction::None
            }
            AppEvent::TitleGenerated(title) => {
                if let Some(conv) = self.session.conversation_mut() {
                    conv.set_title(title.clone());
                }
                self.title = title;
                EngineAction::Redraw
            }
            AppEvent::ConversationInitialized {
                conversation,
                generation,
            } => {
                // Only accept if this is still the latest init generation.
                // A newer init_conversation() or spawn_init_conversation() call
                // may have started since this background task was launched.
                if generation == self.init_generation {
                    self.session.set_conversation(Some(*conversation));
                    self.is_ready = true;
                    info!("Background conversation initialization completed");
                }
                EngineAction::Redraw
            }
            AppEvent::ConversationInitFailed(error) => {
                error!(error = %error, "Background conversation initialization failed");
                self.add_system_message(format!("Failed to initialize: {}", error));
                EngineAction::Redraw
            }
            AppEvent::ServicesReady(services) => {
                info!("Deferred services loaded, patching engine state");
                self.user_secrets = services.user_secrets;
                self.mcp_service = services.mcp_service;
                self.memory_service = services.memory_service;
                self.search_settings = services.search_settings;
                self.skill_service =
                    chatty_core::services::SkillService::new(services.embedding_service.clone());
                self.embedding_service = services.embedding_service;
                self.services_loaded = true;
                // Re-initialize conversation only if the user hasn't sent any messages yet.
                // This gives the agent access to MCP tools, memory, etc. without losing context.
                if self.transcript.messages.is_empty() && !self.is_streaming {
                    self.spawn_init_conversation();
                }
                EngineAction::Redraw
            }
            AppEvent::GitBranchDetected(branch) => {
                self.git_branch = branch;
                EngineAction::Redraw
            }
            AppEvent::PullRequestDetected(pull_request) => {
                self.pull_request = pull_request.map(|pr| *pr);
                EngineAction::Redraw
            }
            AppEvent::Notice(notice) => {
                self.add_system_message(notice);
                EngineAction::Redraw
            }
            AppEvent::DelegationProgress(line) => {
                let line = sanitize_progress_line(&line);
                if line.is_empty() {
                    return EngineAction::None;
                }
                self.transcript.delegation_progress(UNTAGGED_CALL, line);
                EngineAction::Redraw
            }
            // The swarm tree's input (TB-1): `SwarmTrace::apply` folds it
            // with the turn's other events (TB-2); `/swarm` renders it (TB-5).
            AppEvent::SwarmEvent(_) => EngineAction::None,
            AppEvent::CloudFrame(frame) => {
                self.handle_cloud_frame(frame);
                EngineAction::Redraw
            }
            AppEvent::CloudAttachEnded(outcome) => {
                self.finish_cloud_attach(outcome);
                EngineAction::Redraw
            }
            AppEvent::CloudDetail(result) => {
                self.finish_cloud_detail(*result);
                EngineAction::Redraw
            }
            AppEvent::Delegation(progress) => {
                self.session.note_delegation(&progress);
                let call = self.session.delegation_call();
                let line = helpers::delegation_line(&progress);
                if matches!(
                    progress,
                    chatty_core::tools::invoke_agent_tool::InvokeAgentProgress::Finished { .. }
                ) {
                    self.transcript.delegation_finished(call, line);
                } else {
                    let line = sanitize_progress_line(&line);
                    if line.is_empty() {
                        return EngineAction::None;
                    }
                    self.transcript.delegation_progress(call, line);
                }
                EngineAction::Redraw
            }
            AppEvent::DelegationFinished(message) => {
                self.transcript.delegation_finished(UNTAGGED_CALL, message);
                EngineAction::Redraw
            }
        }
    }

    /// Stop the active stream. Queued messages stay queued: Stop means "be
    /// quiet", not "run the next one" (AGE-482).
    pub fn stop_stream(&mut self) {
        let _ = self.mailbox.arrive(Arrival::Stop, self.is_streaming);
        self.cancel_turn();
    }

    fn cancel_turn(&mut self) {
        // A hosted turn is stopped by a POST, so the cancel has to be spawned;
        // the local flag is already set by the time this returns either way.
        tokio::spawn(turn_transport::cancel(&self.session, self.hosted.as_ref()));
        // A blocked `ask_user` call never reaches the stream loop's cancel-flag
        // check, so drop the pending request too. Without this, stopping does
        // nothing visible until the tool's five-minute timeout expires.
        self.pending_clarification = None;
        self.session.clarifications().cancel_all();
    }

    /// Approve a pending tool execution (checks both execution and write stores)
    pub fn approve(&mut self) {
        self.resolve_pending_approval(true);
    }

    /// Deny a pending tool execution (checks both execution and write stores)
    pub fn deny(&mut self) {
        self.resolve_pending_approval(false);
    }

    /// Both answers take the same route: to this session's stores, or over the
    /// wire to the stores of the server session that raised the request. The
    /// id space is shared between execution and write approvals on both sides.
    /// Show the next waiting approval, or none, with a fresh `shown_at`.
    fn promote_next_approval(&mut self) {
        self.pending_approval = self.approval_backlog.pop_front().map(|mut a| {
            a.shown_at = std::time::Instant::now();
            a
        });
    }

    fn resolve_pending_approval(&mut self, approved: bool) {
        let Some(approval) = self.pending_approval.take() else {
            return;
        };
        self.promote_next_approval();
        if let Some(answer) = self.answer_cloud_approval(&approval.id, approved) {
            tokio::spawn(answer);
            return;
        }
        tokio::spawn(turn_transport::resolve_approval(
            &self.session,
            self.hosted.as_ref(),
            &approval.id,
            approved,
        ));
    }

    /// Record the user's pick for the current clarifying question and move on.
    pub fn answer_clarification_option(&mut self, option_ix: usize) {
        let Some(pending) = self.pending_clarification.as_mut() else {
            return;
        };
        let Some(question) = pending.questions.get(pending.current) else {
            return;
        };
        let Some(option) = question.options.get(option_ix) else {
            return;
        };

        pending.answers.push(ClarificationAnswer {
            id: question.id.clone(),
            answer: option.clone(),
            custom: false,
        });
        pending.custom = None;
        pending.current += 1;
        self.finish_clarification_if_complete();
    }

    /// Start typing a free-text answer to the current question.
    pub fn start_clarification_custom(&mut self) {
        if let Some(pending) = self.pending_clarification.as_mut() {
            pending.custom = Some(String::new());
        }
    }

    /// Abandon the free-text answer and go back to the options.
    pub fn cancel_clarification_custom(&mut self) {
        if let Some(pending) = self.pending_clarification.as_mut() {
            pending.custom = None;
        }
    }

    pub fn push_clarification_char(&mut self, c: char) {
        if let Some(pending) = self.pending_clarification.as_mut()
            && let Some(buf) = pending.custom.as_mut()
        {
            buf.push(c);
        }
    }

    pub fn pop_clarification_char(&mut self) {
        if let Some(pending) = self.pending_clarification.as_mut()
            && let Some(buf) = pending.custom.as_mut()
        {
            buf.pop();
        }
    }

    /// Commit the typed answer for the current question and move on.
    pub fn commit_clarification_custom(&mut self) {
        let Some(pending) = self.pending_clarification.as_mut() else {
            return;
        };
        let typed = pending
            .custom
            .as_ref()
            .map(|b| b.trim().to_string())
            .unwrap_or_default();
        if typed.is_empty() {
            return;
        }
        let Some(question) = pending.questions.get(pending.current) else {
            return;
        };

        pending.answers.push(ClarificationAnswer {
            id: question.id.clone(),
            answer: typed,
            custom: true,
        });
        pending.custom = None;
        pending.current += 1;
        self.finish_clarification_if_complete();
    }

    /// Send the answers back once every question has one.
    fn finish_clarification_if_complete(&mut self) {
        let done = self
            .pending_clarification
            .as_ref()
            .is_some_and(|p| p.current >= p.questions.len());
        if !done {
            return;
        }
        if let Some(pending) = self.pending_clarification.take() {
            if let Some(answer) = self.answer_cloud_questions(&pending.id, pending.answers.clone())
            {
                tokio::spawn(answer);
                return;
            }
            tokio::spawn(turn_transport::resolve_clarification(
                &self.session,
                self.hosted.as_ref(),
                &pending.id,
                pending.answers,
            ));
        }
    }

    /// `/export [path]` (AGE-860): export as ATIF; the reply to show.
    pub fn export_command(&self, arg: &str) -> String {
        let path = arg.split_whitespace().next().map(std::path::PathBuf::from);
        let Some(conversation) = self.session.conversation() else {
            return "Nothing to export yet.".to_string();
        };
        let secrets = crate::export::secret_values(
            &self.providers,
            &self.provider_config,
            &self.user_secrets,
        );
        let result = conversation.to_conversation_data().and_then(|data| {
            let path = match path {
                Some(p) => p,
                None => crate::export::default_path(&data.id)?,
            };
            let text = crate::export::render(&data, Some(&self.model_config), &secrets)?;
            crate::export::write(&path, &text)
        });
        match result {
            Ok(wrote) => format!("Exported conversation to {wrote}"),
            Err(error) => format!("Export failed: {error:#}"),
        }
    }

    /// Add a system message to the display
    pub fn add_system_message(&mut self, text: String) {
        self.transcript.add_system(text);
    }

    /// Whether the first exchange just completed and a title should be
    /// generated. Counts *exchanges* in the conversation history, not display
    /// messages: a system line (slash-command notice, protocol follow-up)
    /// inflates `self.messages.len()` without adding a real exchange, which
    /// used to defeat this check (AGE-223), and a turn with tool calls
    /// persists its tool round-trips too, so the message count is no longer
    /// two after one exchange (AGE-247).
    fn should_generate_title(&self) -> bool {
        self.title == "New Chat" && self.session.should_generate_title()
    }

    fn finalize_stream(&mut self) {
        self.transcript.finish_streaming();

        // A followed cloud turn is the server's to finalize: its copy of the
        // conversation replaces this one when the turn ends (HX-19).
        if self.is_following_cloud() {
            self.reset_stream_state();
            return;
        }

        self.finalize_partial_response();
        self.reset_stream_state();
        self.persist_synced();
        self.sync_to_account();

        // Generate title after the first exchange. Counted on the persisted
        // history, not on display rows: a turn with tool calls persists its
        // tool round-trips too (AGE-247).
        if self.should_generate_title()
            && let Some(conv) = self.session.conversation()
        {
            let event_tx = self.event_tx.clone();
            let agent = conv.agent().clone();
            let history = conv.messages();
            tokio::spawn(async move {
                match chatty_core::services::generate_title(&agent, &history).await {
                    Ok(title) => {
                        let _ = event_tx.send(AppEvent::TitleGenerated(title));
                    }
                    Err(e) => {
                        warn!(error = ?e, "Failed to generate title");
                    }
                }
            });
        }
    }

    /// After a turn: save the conversation to the Hive account, when the user
    /// is signed in. A conversation this device holds is pushed; a new one is
    /// created on its first turn while "Sync new conversations" is on; any
    /// other local one sends nothing. Best-effort and off the turn: a failure
    /// is logged and the next turn tries again.
    fn sync_to_account(&self) {
        let Some(conversation) = self.session.conversation() else {
            return;
        };
        let sync = conversation.sync().clone();
        let first_turn = chatty_core::services::exchange_count(conversation.messages().iter()) == 1;
        if !should_sync_to_account(&sync, first_turn) {
            return;
        }
        let snapshot = conversation.snapshot();
        let tx = self.event_tx.clone();
        tokio::spawn(async move {
            if let Some(outcome) = push_turn_to_account(snapshot, sync, first_turn).await {
                for event in outcome.into_events() {
                    let _ = tx.send(event);
                }
            }
        });
    }

    /// Commit the streamed response to conversation history using the one
    /// shared empty-turn rule (AGE-243 / D4): persist when there is response
    /// text, otherwise the turn is empty — committing it would write an empty
    /// assistant message that goes back to the provider on the next request
    /// (AGE-222/AGE-151). The pending user message that triggered it is
    /// rolled back so history is left exactly as it was before the send, and
    /// its text is queued in `pending_restore_text` so the caller can put it
    /// back into the input.
    fn finalize_partial_response(&mut self) {
        if self.is_following_cloud() {
            return;
        }
        // The TUI has no trace of its own and no artifact queue: the session
        // commits the streamed text as-is. A second call for the same turn
        // (cancelled, then completed) is a no-op inside the session.
        if let Some(TurnOutcome::DroppedAndRolledBack(text)) =
            self.session.finish_turn(None, vec![])
        {
            self.pending_restore_text = Some(text);
        }
    }

    fn reset_stream_state(&mut self) {
        self.is_streaming = false;
        self.steering = false;
        self.current_turn = None;
        self.turn_started_at = None;
        self.pending_approval = None;
        self.approval_backlog.clear();
        // Drop the popover and unblock any `ask_user` call still waiting, so a
        // cancelled stream cannot leave a tool parked until its timeout.
        self.pending_clarification = None;
        self.session.clarifications().cancel_all();
    }

    /// How long the active response has been running, when one is in flight.
    pub fn turn_elapsed(&self) -> Option<std::time::Duration> {
        self.turn_started_at.map(|start| start.elapsed())
    }
}

pub fn detect_git_branch(workspace_dir: Option<&str>) -> Option<String> {
    let working_dir = workspace_dir
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())?;

    let output = ProcessCommand::new("git")
        .args(["branch", "--show-current"])
        .current_dir(&working_dir)
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let branch = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !branch.is_empty() {
        return Some(branch);
    }

    let detached_head = ProcessCommand::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .current_dir(&working_dir)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .filter(|sha| !sha.is_empty());

    detached_head
        .map(|sha| format!("HEAD ({sha})"))
        .or_else(|| Some("HEAD (detached)".to_string()))
}

#[cfg(test)]
mod tests {
    /// AGE-2096: what a finished turn sends to the account. A local
    /// conversation is created on its first turn only, a synced one is
    /// pushed, and a cloud one is the server's.
    #[test]
    fn a_turn_syncs_only_what_this_device_may_send() {
        use chatty_core::models::conversation::{ConversationSync, Placement, SyncedConversation};
        let device = ConversationSync::Synced(SyncedConversation {
            server_url: "http://localhost".into(),
            remote_id: "r-1".into(),
            version: 1,
            placement: Placement::Device {
                device_id: "s-1".into(),
            },
            last_synced_at: None,
        });
        assert!(should_sync_to_account(&ConversationSync::LocalOnly, true));
        assert!(!should_sync_to_account(&ConversationSync::LocalOnly, false));
        assert!(should_sync_to_account(&device, false));
        let cloud = ConversationSync::cloud("http://localhost", "r-1", None);
        assert!(!should_sync_to_account(&cloud, false));
    }

    /// AGE-2156: a conversation too large for the server is not recorded as
    /// synced anew and not turned local; the user is told it is not syncing,
    /// and what to do. A 410 still turns it local with the server's words.
    #[test]
    fn a_conversation_too_large_to_sync_says_so_with_the_next_step() {
        use chatty_core::models::conversation::ConversationSync;
        let events = super::AccountSync::TooLarge.into_events();
        match events.as_slice() {
            [AppEvent::Notice(notice)] => {
                assert!(
                    notice.starts_with(chatty_core::services::hive_sync::TOO_LARGE_TO_SYNC),
                    "{notice}"
                );
                assert!(notice.contains("/new"), "{notice}");
            }
            other => panic!("{other:?}"),
        }
        match super::AccountSync::Deleted("gone".into())
            .into_events()
            .as_slice()
        {
            [
                AppEvent::SyncUpdated(ConversationSync::LocalOnly),
                AppEvent::Notice(message),
            ] => assert_eq!(message, "gone"),
            other => panic!("{other:?}"),
        }
    }

    /// AGE-1277: a fresh approval prompt is not armed; one shown longer
    /// than the delay is.
    #[test]
    fn approval_prompt_arms_only_after_the_delay() {
        let mut pending = super::PendingApproval {
            id: "a1".into(),
            command: "rm -rf build".into(),
            is_sandboxed: false,
            asker: None,
            shown_at: std::time::Instant::now(),
        };
        assert!(!pending.is_armed());
        pending.shown_at = std::time::Instant::now() - super::APPROVAL_ARM_DELAY;
        assert!(pending.is_armed());
    }

    use super::*;
    use rig_core::message::UserContent;

    /// Builds a real `Conversation` with no tools enabled. Ollama client
    /// construction is purely local (no network access), so this is safe to
    /// run in unit tests.
    async fn test_conversation() -> Conversation {
        use chatty_core::settings::models::providers_store::ProviderType;

        // Agent construction unconditionally resolves the MCP repository (for
        // the always-on list_mcp tool), which panics unless the process-global
        // registry has been set up. `init_repositories()` only resolves the
        // config directory path here — it does not touch disk — and repeat
        // calls are a harmless no-op (`OnceLock::set` after the first).
        let _ = chatty_core::init_repositories();

        let model_config = ModelConfig::new(
            "m1".to_string(),
            "Test Model".to_string(),
            ProviderType::Ollama,
            "llama3.2".to_string(),
        );
        let provider_config = ProviderConfig::new("Ollama".to_string(), ProviderType::Ollama);
        Conversation::new(
            "c1".to_string(),
            "New Chat".to_string(),
            &model_config,
            &provider_config,
            AgentBuildContext::from_services(AgentServices::default()),
        )
        .await
        .expect("conversation should build without network access")
    }

    fn approval_event(id: &str) -> AppEvent {
        AppEvent::ApprovalRequested {
            id: id.to_string(),
            command: format!("cmd {id}"),
            is_sandboxed: false,
            asker: None,
        }
    }

    fn approval_id(engine: &ChatEngine) -> Option<&str> {
        engine.pending_approval.as_ref().map(|a| a.id.as_str())
    }

    #[tokio::test]
    async fn resolving_a_waiting_approval_keeps_the_one_on_screen() {
        let (mut engine, _rx) = test_engine().await;
        engine.handle_event(approval_event("a"));
        engine.handle_event(approval_event("b"));
        engine.handle_event(AppEvent::ApprovalResolved {
            id: "b".into(),
            approved: true,
        });
        assert_eq!(approval_id(&engine), Some("a"));
        assert!(engine.approval_backlog.is_empty());
    }

    #[tokio::test]
    async fn resolving_the_shown_approval_promotes_the_next() {
        let (mut engine, _rx) = test_engine().await;
        engine.handle_event(approval_event("a"));
        engine.handle_event(approval_event("b"));
        engine.handle_event(AppEvent::ApprovalResolved {
            id: "a".into(),
            approved: true,
        });
        assert_eq!(approval_id(&engine), Some("b"));
    }

    #[tokio::test]
    async fn answering_an_approval_promotes_the_next() {
        let (mut engine, _rx) = test_engine().await;
        engine.handle_event(approval_event("a"));
        engine.handle_event(approval_event("b"));
        engine.approve();
        assert_eq!(approval_id(&engine), Some("b"));
    }

    #[tokio::test]
    async fn a_click_on_a_tool_header_opens_and_closes_it() {
        let (mut engine, _rx) = test_engine().await;
        engine.chat_inner = ratatui::layout::Rect::new(1, 1, 60, 10);
        engine.chat_scroll_top = 5;
        engine.tool_hits = vec![ToolHit {
            row: 7,
            key: "0/a".into(),
        }];
        // Screen row 3 is content row 5 + (3 - 1) = 7.
        assert!(engine.click_tool(10, 3));
        assert!(engine.expanded_tools.contains("0/a"));
        assert!(engine.click_tool(10, 3));
        assert!(
            !engine.expanded_tools.contains("0/a"),
            "a second click closes it"
        );
        assert!(
            !engine.click_tool(10, 4),
            "a row with no header opens nothing"
        );
        assert!(!engine.click_tool(0, 3), "the border is not the chat");
    }

    /// A `ChatEngine` wrapping a real (network-free) `Conversation`, for tests
    /// that exercise conversation-history side effects of engine methods.
    pub(super) async fn test_engine() -> (ChatEngine, mpsc::UnboundedReceiver<AppEvent>) {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let mut engine = ChatEngine::new(
            ChatEngineConfig {
                model_config: ModelConfig::new(
                    "m1".to_string(),
                    "Test Model".to_string(),
                    chatty_core::settings::models::providers_store::ProviderType::Ollama,
                    "llama3.2".to_string(),
                ),
                provider_config: ProviderConfig::new(
                    "Ollama".to_string(),
                    chatty_core::settings::models::providers_store::ProviderType::Ollama,
                ),
                execution_settings: ExecutionSettingsModel::default(),
                module_settings: ModuleSettingsModel::default(),
                broker: None,
                models: ModelsModel::default(),
                providers: Vec::new(),
                mcp_service: None,
                memory_service: None,
                search_settings: None,
                embedding_service: None,
                user_secrets: Vec::new(),
                remote_agents: Vec::new(),
                spec: AgentSpec::named("chatty"),
                team: None,
                runs_as_spec: false,
                is_sub_agent: false,
                services_loaded: true,
                surface: StreamSurface::InteractiveTui,
            },
            event_tx,
        );
        engine
            .session
            .set_conversation(Some(test_conversation().await));
        engine.is_ready = true;
        (engine, event_rx)
    }

    /// Send a message through the engine against a scripted stream, and feed
    /// every resulting event back through `handle_event`, the way the main
    /// loop does. Returns the engine's history afterwards.
    async fn send_scripted(
        engine: &mut ChatEngine,
        event_rx: &mut mpsc::UnboundedReceiver<AppEvent>,
        message: &str,
        scenario: chatty_core::services::Scenario,
    ) {
        let input = engine
            .prepare_send(
                QueuedSend::message(message.to_string()),
                TurnKind::Human,
                true,
            )
            .expect("engine is ready and idle");
        let event_tx = engine.event_tx.clone();
        let turn = engine
            .session
            .begin_scripted_turn(input, scenario, move |event| {
                let _ = event_tx.send(AppEvent::from(event));
            })
            .expect("turn starts");
        turn.await;
        while let Ok(event) = event_rx.try_recv() {
            engine.handle_event(event);
        }
    }

    fn scenario(name: &str) -> chatty_core::services::Scenario {
        chatty_core::services::scenarios()
            .into_iter()
            .find(|s| s.name == name)
            .expect("scenario exists")
    }

    /// AGE-407: in the interactive TUI too, a `--team` leader's first human
    /// turn opens with "read_skill <skill> and follow it" — the persisted
    /// user message carries it — and the second turn does not.
    #[tokio::test]
    async fn a_team_leaders_first_turn_opens_with_the_skill_instruction() {
        let (mut engine, mut event_rx) = test_engine().await;
        let team = crate::team_fixture::load();
        engine.pending_first_turn = team.first_turn_instruction();

        send_scripted(&mut engine, &mut event_rx, "hi", scenario("text_only")).await;
        send_scripted(&mut engine, &mut event_rx, "more", scenario("text_only")).await;

        let user_texts: Vec<String> = engine
            .session
            .conversation()
            .unwrap()
            .messages()
            .iter()
            .filter_map(|m| match m {
                rig_core::completion::Message::User { content } => Some(
                    content
                        .iter()
                        .filter_map(|c| match c {
                            UserContent::Text(t) => Some(t.text.clone()),
                            _ => None,
                        })
                        .collect::<String>(),
                ),
                _ => None,
            })
            .collect();
        assert_eq!(
            user_texts,
            ["read_skill coder-reviewer and follow it.\n\nhi", "more"]
        );
    }

    fn user_texts(engine: &ChatEngine) -> Vec<String> {
        engine
            .session
            .conversation()
            .unwrap()
            .messages()
            .iter()
            .filter_map(|m| match m {
                rig_core::completion::Message::User { content } => Some(
                    content
                        .iter()
                        .filter_map(|c| match c {
                            UserContent::Text(t) => Some(t.text.clone()),
                            _ => None,
                        })
                        .collect::<String>(),
                ),
                _ => None,
            })
            .collect()
    }

    /// AGE-482: a message sent while a turn streams waits in the mailbox —
    /// the transcript says so — and is sent as its own turn once that turn
    /// completes.
    #[tokio::test]
    async fn a_message_sent_mid_turn_is_queued_and_runs_after_the_turn() {
        let (mut engine, mut event_rx) = test_engine().await;
        let input = engine
            .prepare_send(
                QueuedSend::message("first".to_string()),
                TurnKind::Human,
                true,
            )
            .expect("engine is ready and idle");
        assert!(engine.is_streaming);

        engine.send_message("second".to_string());
        assert_eq!(engine.queued_count(), 1);
        assert_eq!(
            user_texts(&engine),
            Vec::<String>::new(),
            "queued, not committed (the first turn commits on start)"
        );
        let last = engine.transcript.messages.last().unwrap();
        assert!(
            last.text().contains("Queued #1: second"),
            "{:?}",
            last.text()
        );

        let event_tx = engine.event_tx.clone();
        let turn = engine
            .session
            .begin_scripted_turn(input, scenario("text_only"), move |event| {
                let _ = event_tx.send(AppEvent::from(event));
            })
            .expect("turn starts");
        turn.await;
        while let Ok(event) = event_rx.try_recv() {
            engine.handle_event(event);
        }

        // `StreamCompleted` drained the mailbox: the second message is now a
        // committed user turn of its own.
        assert_eq!(engine.queued_count(), 0);
        assert_eq!(user_texts(&engine), ["first", "second"]);
        assert!(engine.is_streaming, "the queued message's turn is running");
    }

    /// AGE-2329: a message sent mid-turn is offered to the running turn,
    /// shows where the turn took it in, and leaves the queue; from then on
    /// it cannot be taken back.
    #[tokio::test]
    async fn a_message_sent_mid_turn_lands_where_the_turn_took_it_in() {
        let (mut engine, _event_rx) = test_engine().await;
        let input = engine
            .prepare_send(
                QueuedSend::message("first".to_string()),
                TurnKind::Human,
                true,
            )
            .expect("engine is ready and idle");
        let inbox = input.steer.clone().expect("a local turn takes messages in");

        engine.send_message("second".to_string());
        assert_eq!(engine.steering_count(), 1);
        let last = engine.transcript.messages.last().unwrap();
        assert!(
            last.text()
                .contains("Queued #1: second (will be sent after the next tool call)"),
            "{:?}",
            last.text()
        );

        // The turn takes it in at its next step.
        assert_eq!(inbox.claim(false), ["second"]);
        engine.handle_event(AppEvent::TextChunk("Working on it.".to_string()));
        engine.handle_event(AppEvent::SteerDelivered("second".to_string()));
        assert_eq!(engine.queued_count(), 0);
        let rows: Vec<(String, String)> = engine
            .transcript
            .messages
            .iter()
            .filter(|m| !matches!(m.role, MessageRole::System))
            .map(|m| (format!("{:?}", m.role), m.text()))
            .collect();
        let n = rows.len();
        assert_eq!(
            rows[n - 3..],
            [
                ("Assistant".to_string(), "Working on it.".to_string()),
                ("User".to_string(), "second".to_string()),
                ("Assistant".to_string(), String::new()),
            ],
            "{rows:?}"
        );
        assert!(engine.transcript.messages.last().unwrap().is_streaming);
        assert_eq!(engine.take_back_queued(), None, "nothing left to take back");
    }

    fn background_note(id: &str) -> AppEvent {
        AppEvent::Background(
            chatty_core::services::shell_service::BackgroundEvent::Finished {
                task_id: id.to_string(),
                note: format!("[Background task {id} exited with code 0 after 3s]\nOutput:\nok"),
            },
        )
    }

    /// AGE-2363: a background task's note that arrives mid-turn is offered
    /// to the turn and shows as a line of its own where it landed, never as
    /// the user's bubble.
    #[tokio::test]
    async fn a_background_note_mid_turn_lands_at_the_next_step_as_a_note() {
        let (mut engine, _event_rx) = test_engine().await;
        let input = engine
            .prepare_send(
                QueuedSend::message("build it".to_string()),
                TurnKind::Human,
                true,
            )
            .unwrap();
        let inbox = input.steer.clone().expect("a local turn takes notes in");

        engine.handle_event(background_note("bg-1"));
        assert_eq!(engine.steering_count(), 1);
        assert!(
            engine.transcript.messages.last().unwrap().text().contains(
                "bg-1 exited with code 0 after 3s] — the agent reads it at its next step"
            ),
        );
        assert_eq!(
            engine.take_back_queued(),
            None,
            "a note is not the user's to take back"
        );

        let claimed = inbox.claim(false);
        assert_eq!(claimed.len(), 1);
        engine.handle_event(AppEvent::SteerDelivered(claimed[0].clone()));
        assert_eq!(engine.queued_count(), 0);
        assert!(
            !engine.transcript.messages.iter().any(
                |m| matches!(m.role, MessageRole::User) && m.text().contains("Background task")
            ),
            "the note is not shown as the user's message"
        );
        assert!(
            engine
                .transcript
                .messages
                .iter()
                .any(|m| m.text().contains("delivered to the agent"))
        );
    }

    /// AGE-2363: a note that arrives after the turn ended starts a
    /// continuation turn, again without a user bubble.
    #[tokio::test]
    async fn a_background_note_while_idle_starts_a_turn() {
        let (mut engine, _event_rx) = test_engine().await;
        assert!(!engine.is_streaming);
        engine.handle_event(background_note("bg-2"));
        assert!(engine.is_streaming, "a continuation turn runs");
        assert!(
            !engine
                .transcript
                .messages
                .iter()
                .any(|m| matches!(m.role, MessageRole::User)),
            "no user bubble"
        );
        assert!(
            engine
                .transcript
                .messages
                .iter()
                .any(|m| m.text().contains("bg-2 exited"))
        );
    }

    /// AGE-2363: "send now" (Ctrl+Enter, Esc) moves the agent's running
    /// shell command to the background instead of cutting it off.
    #[tokio::test]
    async fn send_now_moves_a_running_command_to_the_background() {
        use chatty_core::services::shell_service::ShellSession;
        let (mut engine, _event_rx) = test_engine().await;
        let shell = Arc::new(ShellSession::with_secrets(None, 60, 51_200, false, vec![]));
        engine
            .session
            .conversation_mut()
            .unwrap()
            .set_shell_session(Some(Arc::clone(&shell)));
        engine.enable_background_tasks();
        let _ = engine
            .prepare_send(
                QueuedSend::message("run the tests".to_string()),
                TurnKind::Human,
                true,
            )
            .unwrap();
        assert!(
            shell.background_available(),
            "the interactive engine listens"
        );

        let running = {
            let shell = Arc::clone(&shell);
            tokio::spawn(async move { shell.execute("sleep 30; echo late").await })
        };
        for _ in 0..100 {
            if shell.foreground_command().is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(shell.foreground_command().is_some(), "the command runs");

        engine.send_queued_now();
        let output = tokio::time::timeout(std::time::Duration::from_secs(5), running)
            .await
            .expect("the call returns at once")
            .unwrap()
            .unwrap();
        assert_eq!(output.background_task.as_deref(), Some("bg-1"));
        assert_eq!(engine.running_background_tasks().len(), 1);
        assert!(engine.transcript.messages.iter().any(|m| {
            m.text()
                .contains("Moved `sleep 30; echo late` to the background as bg-1")
        }));
        shell.shutdown().await;
    }

    /// AGE-2363: `/unqueue` takes back the user's message, never a
    /// background task's note.
    #[tokio::test]
    async fn unqueue_never_takes_back_a_background_note() {
        let (mut engine, _event_rx) = test_engine().await;
        let _ = engine
            .prepare_send(
                QueuedSend::message("build it".to_string()),
                TurnKind::Human,
                true,
            )
            .unwrap();
        engine.handle_event(background_note("bg-1"));
        assert_eq!(engine.queued_count(), 1);
        engine.unqueue();
        assert_eq!(engine.queued_count(), 1, "the note stays queued");
        assert!(
            engine
                .transcript
                .messages
                .last()
                .unwrap()
                .text()
                .contains("Nothing is queued")
        );
    }

    /// AGE-2363: notes start at most `MAX_NOTICE_TURNS` replies in a row
    /// with nobody sending; the next one waits and the transcript says so.
    #[tokio::test]
    async fn background_notes_start_a_few_replies_in_a_row_then_wait() {
        let (mut engine, _event_rx) = test_engine().await;
        for n in 1..=chatty_core::session::MAX_NOTICE_TURNS {
            engine.handle_event(background_note(&format!("bg-{n}")));
            assert!(engine.is_streaming, "note {n} starts a reply");
            engine.handle_event(AppEvent::StreamCompleted);
            assert!(!engine.is_streaming);
        }
        engine.handle_event(background_note("bg-9"));
        assert!(!engine.is_streaming, "this note waits for the user");
        assert_eq!(engine.queued_count(), 1);
        assert!(
            engine
                .transcript
                .messages
                .last()
                .unwrap()
                .text()
                .contains("Waiting for your next message")
        );
    }

    /// AGE-2363: Ctrl+B with no agent command running says so; `/bg` with
    /// no tasks too.
    #[tokio::test]
    async fn moving_nothing_to_the_background_says_so() {
        let (mut engine, _event_rx) = test_engine().await;
        engine.move_to_background();
        assert!(
            engine
                .transcript
                .messages
                .last()
                .unwrap()
                .text()
                .contains("No shell command")
        );
        engine.background_command(None);
        assert!(
            engine
                .transcript
                .messages
                .last()
                .unwrap()
                .text()
                .contains("No background tasks")
        );
        assert!(engine.running_background_tasks().is_empty());
    }

    /// AGE-2329: Ctrl+X Enter sends after the turn only; Up takes the queue
    /// back for editing; with the setting off nothing is offered.
    #[tokio::test]
    async fn after_turn_sends_and_taking_the_queue_back() {
        let (mut engine, _event_rx) = test_engine().await;
        let _ = engine
            .prepare_send(
                QueuedSend::message("first".to_string()),
                TurnKind::Human,
                true,
            )
            .unwrap();
        engine.send_after_turn("later".to_string());
        engine.send_message("steer".to_string());
        assert_eq!(engine.queued_count(), 2);
        assert_eq!(engine.steering_count(), 1);
        assert_eq!(engine.take_back_queued().as_deref(), Some("later\n\nsteer"));
        assert_eq!(engine.queued_count(), 0);

        let (mut engine, _event_rx) = test_engine().await;
        engine.execution_settings.mid_turn_messages = false;
        let input = engine
            .prepare_send(
                QueuedSend::message("first".to_string()),
                TurnKind::Human,
                true,
            )
            .unwrap();
        assert!(input.steer.is_none());
        engine.send_message("second".to_string());
        assert_eq!(engine.steering_count(), 0);
        assert_eq!(engine.queued_count(), 1);
    }

    /// AGE-1316: the sender says what a turn is; the text does not.
    #[tokio::test]
    async fn typed_text_that_starts_like_a_follow_up_is_the_persons_turn() {
        // Only a human turn takes the team's first-turn instruction, so
        // whether it was taken shows the kind the send path gave the turn.
        let (mut engine, _event_rx) = test_engine().await;
        engine.pending_first_turn = Some("read_skill x and follow it.".to_string());
        engine.send_message("DEADLINE: Friday, fix the login".to_string());
        assert!(
            engine.pending_first_turn.is_none(),
            "typed text is the person's turn, whatever it starts with"
        );
        let bubble = engine
            .transcript
            .messages
            .iter()
            .find(|m| matches!(m.role, MessageRole::User))
            .expect("the person's bubble")
            .text();
        assert_eq!(
            bubble,
            "read_skill x and follow it.\n\nDEADLINE: Friday, fix the login"
        );

        let (mut engine, _event_rx) = test_engine().await;
        engine.pending_first_turn = Some("read_skill x and follow it.".to_string());
        engine.send_protocol_follow_up("keep going".to_string());
        assert!(engine.is_streaming, "the follow-up started a turn");
        assert!(
            engine.pending_first_turn.is_some(),
            "a follow-up leaves the instruction for the person's turn"
        );
    }

    /// AGE-482: Stop keeps the queue; the turn's cancelled end fires nothing.
    #[tokio::test]
    async fn stop_holds_the_queue_until_the_user_sends_again() {
        let (mut engine, mut event_rx) = test_engine().await;
        let _ = engine
            .prepare_send(
                QueuedSend::message("first".to_string()),
                TurnKind::Human,
                true,
            )
            .unwrap();
        engine.send_message("second".to_string());
        engine.stop_stream();
        // The cancelled end arrives, then the turn's `TurnEnded`; nothing runs.
        engine.handle_event(AppEvent::StreamCancelled);
        engine.handle_event(AppEvent::StreamCompleted);
        assert_eq!(engine.queued_count(), 1);
        assert!(!engine.is_streaming);
        assert_eq!(
            user_texts(&engine),
            Vec::<String>::new(),
            "rolled back on empty"
        );
        let _ = event_rx.try_recv();

        // Sending again resumes: the older message goes first.
        engine.send_message("third".to_string());
        assert_eq!(user_texts(&engine), ["second"]);
        assert_eq!(engine.queued_count(), 1);
    }

    /// AGE-522: `/now` mid-turn with a message already queued. The cancelled
    /// turn ends with `Cancelled` *and* `TurnEnded`; the interrupt must run
    /// once, after the turn has really ended, and the trailing `TurnEnded`
    /// must not roll the interrupting turn back or dispatch the queue again.
    #[tokio::test]
    async fn now_mid_turn_runs_the_interrupt_once_and_keeps_it() {
        let (mut engine, mut event_rx) = test_engine().await;
        let input = engine
            .prepare_send(
                QueuedSend::message("first".to_string()),
                TurnKind::Human,
                true,
            )
            .expect("engine is ready and idle");
        engine.send_message("Y".to_string());
        assert_eq!(engine.queued_count(), 1);

        let event_tx = engine.event_tx.clone();
        let turn = engine
            .session
            .begin_scripted_turn(input, scenario("cancelled_mid_stream"), move |event| {
                let _ = event_tx.send(AppEvent::from(event));
            })
            .expect("turn starts");
        // The turn runs to its cancelled end before the engine sees any of
        // it, so `/now` lands while the engine still has it streaming and its
        // `Cancelled` and trailing `TurnEnded` are both already in the
        // channel.
        turn.await;
        engine.interrupt("X".to_string());

        let mut ends = 0;
        while let Ok(event) = event_rx.try_recv() {
            ends += usize::from(matches!(
                event,
                AppEvent::StreamCancelled | AppEvent::StreamCompleted
            ));
            engine.handle_event(event);
        }
        assert_eq!(ends, 2, "a cancelled turn emits Cancelled and TurnEnded");

        // Exactly one turn dispatched: the interrupt. Its user message is
        // committed and its turn is still running; Y still waits.
        assert_eq!(user_texts(&engine), ["first", "X"]);
        assert!(engine.is_streaming, "the interrupting turn is running");
        assert!(engine.session.is_turn_active());
        assert_eq!(engine.queued_count(), 1, "Y is still queued");

        // The interrupting turn's own end persists its reply, then Y runs.
        engine.handle_event(AppEvent::TextChunk("done".to_string()));
        engine.handle_event(AppEvent::StreamCompleted);
        let messages = engine.session.conversation().unwrap().messages();
        assert!(messages.contains(&rig_core::completion::Message::Assistant(
            rig_core::message::AssistantMessage::new(vec![
                rig_core::completion::message::AssistantContent::text("done")
            ])
        )));
        assert_eq!(user_texts(&engine), ["first", "X", "Y"]);
        assert_eq!(engine.queued_count(), 0);
    }

    /// A completed turn is committed to history and the display closes: the
    /// user bubble, the assistant reply, streaming off, nothing to restore.
    #[tokio::test]
    async fn a_completed_turn_persists_the_reply_and_closes_the_display() {
        let (mut engine, mut event_rx) = test_engine().await;

        send_scripted(&mut engine, &mut event_rx, "hi", scenario("text_only")).await;

        assert!(!engine.is_streaming);
        assert!(engine.pending_restore_text.is_none());
        let messages = engine.session.conversation().unwrap().messages();
        assert_eq!(messages.len(), 2);
        assert_eq!(
            messages.last(),
            Some(&rig_core::completion::Message::Assistant(
                rig_core::message::AssistantMessage::new(vec![
                    rig_core::completion::message::AssistantContent::text("Hello, world")
                ])
            ))
        );
        let last = engine.transcript.messages.last().expect("assistant bubble");
        assert!(matches!(last.role, MessageRole::Assistant));
        assert!(!last.is_streaming);
        assert_eq!(last.text(), "Hello, world");
    }

    /// AGE-243 / D4: a turn that ends with no text — here cancelled before
    /// the first chunk — leaves history exactly as it was before the send,
    /// and the user's text is queued for restoring into the input.
    #[tokio::test]
    async fn a_turn_with_no_text_rolls_back_the_user_message() {
        use chatty_core::services::{Scenario, ScriptedItem, StreamChunk};

        let (mut engine, mut event_rx) = test_engine().await;
        let before = engine.session.conversation().unwrap().messages();

        send_scripted(
            &mut engine,
            &mut event_rx,
            "hi",
            Scenario {
                name: "cancel_before_text",
                progress: Vec::new(),
                // A tool call would put an item in the trace, which counts
                // as content under D4; usage does not.
                items: vec![ScriptedItem::CancelThen(StreamChunk::ApiCallUsage(
                    chatty_core::models::token_usage::ApiCallUsage::default(),
                ))],
            },
        )
        .await;

        assert!(!engine.is_streaming);
        assert_eq!(engine.session.conversation().unwrap().messages(), before);
        assert_eq!(engine.pending_restore_text.as_deref(), Some("hi"));
    }

    /// AGE-222: an errored turn that produced some text still persists that
    /// text as the assistant's reply, and shows the error inline.
    #[tokio::test]
    async fn an_errored_turn_with_text_persists_the_partial_response() {
        let (mut engine, mut event_rx) = test_engine().await;

        send_scripted(
            &mut engine,
            &mut event_rx,
            "hi",
            scenario("provider_error_mid_stream"),
        )
        .await;

        let messages = engine.session.conversation().unwrap().messages();
        assert_eq!(messages.len(), 2);
        assert_eq!(
            messages.last(),
            Some(&rig_core::completion::Message::Assistant(
                rig_core::message::AssistantMessage::new(vec![
                    rig_core::completion::message::AssistantContent::text("Partial ")
                ])
            ))
        );
        assert!(matches!(
            engine.transcript.messages.last().unwrap().blocks.last(),
            Some(MessageBlock::Error(_))
        ));
    }

    /// AGE-136 acceptance: a turn with tools, an approval and a plan shows
    /// them as distinct blocks on the assistant row, and the consecutive
    /// settled tools collapse to one activity block.
    #[tokio::test]
    async fn a_turn_with_tools_an_approval_and_a_plan_renders_distinct_blocks() {
        use chatty_core::services::{Scenario, ScriptedItem, StreamChunk};

        let todo_output = r#"{"message":"ok","snapshot":{"goal":"ship","todos":[{"id":"t1","title":"Read it","description":"","status":"in_progress"}],"write_todos_called":true,"verified":false,"evidence":[]}}"#;
        let started = |id: &str, name: &str| {
            ScriptedItem::Chunk(StreamChunk::ToolCallStarted {
                id: id.into(),
                name: name.into(),
            })
        };
        let result = |id: &str, result: &str| {
            ScriptedItem::Chunk(StreamChunk::ToolCallResult {
                id: id.into(),
                result: result.into(),
            })
        };
        let scenario = Scenario {
            name: "age_136_block_parity",
            progress: Vec::new(),
            items: vec![
                started("c1", "write_todos"),
                result("c1", todo_output),
                started("c2", "read_file"),
                result("c2", "contents"),
                started("c3", "search_code"),
                result("c3", "hit"),
                started("c4", "run_shell"),
                ScriptedItem::Chunk(StreamChunk::ApprovalRequested {
                    id: "a1".into(),
                    command: "rm -rf build".into(),
                    is_sandboxed: false,
                    detail: chatty_tool_api::execution_approval_store::ApprovalDetail::exec(
                        "rm -rf build",
                    ),
                }),
                ScriptedItem::Chunk(StreamChunk::ApprovalResolved {
                    id: "a1".into(),
                    approved: true,
                }),
                result("c4", "removed 'build'"),
                ScriptedItem::Chunk(StreamChunk::Text("Done.".into())),
                ScriptedItem::Chunk(StreamChunk::Done),
            ],
        };

        let (mut engine, mut event_rx) = test_engine().await;
        send_scripted(&mut engine, &mut event_rx, "go", scenario).await;

        // The turn's own row; the todo nudge that follows four tool calls
        // opens a follow-up turn after it.
        let row = engine
            .transcript
            .messages
            .iter()
            .find(|m| matches!(m.role, MessageRole::Assistant))
            .unwrap();
        let kinds: Vec<&str> = row
            .blocks
            .iter()
            .map(|b| match b {
                MessageBlock::ToolCall(tc) => {
                    if is_agent_todo_tool(&tc.name) {
                        "todo-call"
                    } else {
                        "tool"
                    }
                }
                MessageBlock::Activity(_) => "activity",
                MessageBlock::Approval(a) if a.decision == Some(true) => "approval-allowed",
                MessageBlock::Approval(_) => "approval",
                MessageBlock::Plan(_) => "plan",
                MessageBlock::Text(_) => "text",
                _ => "other",
            })
            .collect();
        // read_file, search_code and the approved run_shell all settled, so
        // they fold into one counted activity; the approval sits where the
        // stream asked for it.
        assert_eq!(
            kinds,
            vec!["todo-call", "plan", "activity", "approval-allowed", "text"]
        );
        assert!(matches!(&row.blocks[2], MessageBlock::Activity(tools) if tools.len() == 3));
        assert!(engine.pending_approval.is_none());
        assert!(!row.is_streaming);
    }

    /// A `ChatEngine` with no conversation, for tests that only exercise
    /// event-handling state (token counters, usage folding) with no need for
    /// a real agent.
    fn bare_engine() -> ChatEngine {
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        ChatEngine::new(
            ChatEngineConfig {
                model_config: ModelConfig::new(
                    "m1".to_string(),
                    "Test Model".to_string(),
                    chatty_core::settings::models::providers_store::ProviderType::Ollama,
                    "llama3.2".to_string(),
                ),
                provider_config: ProviderConfig::new(
                    "Ollama".to_string(),
                    chatty_core::settings::models::providers_store::ProviderType::Ollama,
                ),
                execution_settings: ExecutionSettingsModel::default(),
                module_settings: ModuleSettingsModel::default(),
                broker: None,
                models: ModelsModel::default(),
                providers: Vec::new(),
                mcp_service: None,
                memory_service: None,
                search_settings: None,
                embedding_service: None,
                user_secrets: Vec::new(),
                remote_agents: Vec::new(),
                spec: AgentSpec::named("chatty"),
                team: None,
                runs_as_spec: false,
                is_sub_agent: false,
                services_loaded: true,
                surface: StreamSurface::InteractiveTui,
            },
            event_tx,
        )
    }

    /// `--only` with nothing left on plus `--disable ask-user`: the gate
    /// withholds the execution settings, so the flag must travel on the
    /// context itself or the factory never sees it.
    #[test]
    fn ask_user_off_reaches_the_context_when_every_tool_group_is_off() {
        let mut engine = bare_engine();
        for group in crate::ALL_TOOL_GROUPS {
            crate::set_tool_group(&mut engine.execution_settings, group, false).unwrap();
        }
        let ctx = engine.build_agent_context();
        assert!(ctx.exec_settings.is_none());
        assert!(!ctx.ask_user_enabled);

        engine.execution_settings.ask_user_enabled = true;
        assert!(engine.build_agent_context().ask_user_enabled);
    }

    #[test]
    fn tools_command_toggles_ask_user_in_any_spelling() {
        let mut engine = bare_engine();
        assert!(engine.execution_settings.ask_user_enabled);
        assert!(engine.toggle_tool_by_name("ask-user"));
        assert!(!engine.execution_settings.ask_user_enabled);
        assert!(engine.toggle_tool_by_name("ask_user"));
        assert!(engine.execution_settings.ask_user_enabled);
        assert!(!engine.toggle_tool_by_name("not-a-group"));
    }

    #[test]
    fn tool_picker_lists_and_applies_ask_user() {
        let mut engine = bare_engine();
        engine.open_tool_picker();
        let picker = engine.tool_picker.as_mut().expect("picker is open");
        let item = picker
            .items
            .iter_mut()
            .find(|item| item.key == "ask-user")
            .expect("ask-user is listed");
        assert!(item.enabled);
        item.enabled = false;
        engine.apply_tool_picker();
        assert!(!engine.execution_settings.ask_user_enabled);
    }

    /// AGE-223: the turn's usage arrives folded from the session; the engine
    /// keeps it for `/context` (the last call's prompt is the real context
    /// size) and accumulates the session totals.
    #[test]
    fn token_usage_is_kept_for_context_and_added_to_the_totals() {
        let mut engine = bare_engine();

        let call1 = chatty_core::models::token_usage::ApiCallUsage {
            turn: 1,
            input_tokens: 100,
            cache_read_tokens: 0,
            cache_write_tokens: 900,
            output_tokens: 20,
            reasoning_tokens: 0,
            ..Default::default()
        };
        let call2 = chatty_core::models::token_usage::ApiCallUsage {
            turn: 2,
            input_tokens: 50,
            cache_read_tokens: 900,
            cache_write_tokens: 0,
            output_tokens: 10,
            reasoning_tokens: 0,
            ..Default::default()
        };

        engine.handle_event(AppEvent::TokenUsage(
            chatty_core::models::token_usage::TokenUsage::from_calls(vec![call1, call2.clone()]),
        ));

        let usage = engine.last_turn_usage.as_ref().expect("usage recorded");
        assert_eq!(usage.last_call(), Some(&call2));
        assert_eq!(usage.last_call().unwrap().prompt_tokens(), 950);
        assert_eq!(engine.total_input_tokens, 150);
        assert_eq!(engine.total_output_tokens, 30);
        assert_eq!(engine.total_cache_read_tokens, 900);
        assert_eq!(engine.total_cache_write_tokens, 900);
    }

    /// AGE-223: the running totals saturate instead of wrapping on overflow.
    #[test]
    fn token_usage_counters_saturate_instead_of_overflowing() {
        let mut engine = bare_engine();
        engine.total_input_tokens = u32::MAX;

        engine.handle_event(AppEvent::TokenUsage(
            chatty_core::models::token_usage::TokenUsage::new(10, 0),
        ));

        assert_eq!(engine.total_input_tokens, u32::MAX);
    }

    /// AGE-223: the title-generation trigger counts conversation history, not
    /// display messages — a system line padding `self.messages` must not
    /// defeat it.
    #[tokio::test]
    async fn should_generate_title_counts_conversation_history_not_display_messages() {
        let (mut engine, _event_rx) = test_engine().await;
        engine.add_system_message("Agent protocol follow-up: ...".to_string());
        engine.transcript.push_user("hi".into());
        engine.transcript.messages.push(DisplayMessage::with_text(
            MessageRole::Assistant,
            "hello".into(),
        ));
        assert_eq!(engine.transcript.messages.len(), 3);

        let conv = engine.session.conversation_mut().unwrap();
        conv.add_user_message_with_attachments(
            rig_core::completion::Message::User {
                content: vec![UserContent::text("hi".to_string())],
            },
            vec![],
        );
        conv.finalize_response("hello".to_string(), vec![], None);
        assert_eq!(conv.message_count(), 2);

        assert!(engine.should_generate_title());
    }

    /// AGE-223: once the conversation has grown past the first exchange, the
    /// trigger no longer fires.
    #[tokio::test]
    async fn should_generate_title_is_false_past_the_first_exchange() {
        let (mut engine, _event_rx) = test_engine().await;
        let conv = engine.session.conversation_mut().unwrap();
        for _ in 0..2 {
            conv.add_user_message_with_attachments(
                rig_core::completion::Message::User {
                    content: vec![UserContent::text("hi".to_string())],
                },
                vec![],
            );
            conv.finalize_response("hello".to_string(), vec![], None);
        }
        assert_eq!(conv.message_count(), 4);

        assert!(!engine.should_generate_title());
    }

    /// AGE-223: once a title has already been set, the trigger no longer fires.
    #[tokio::test]
    async fn should_generate_title_is_false_once_a_title_is_set() {
        let (mut engine, _event_rx) = test_engine().await;
        engine.title = "Custom Title".to_string();
        let conv = engine.session.conversation_mut().unwrap();
        conv.add_user_message_with_attachments(
            rig_core::completion::Message::User {
                content: vec![UserContent::text("hi".to_string())],
            },
            vec![],
        );
        conv.finalize_response("hello".to_string(), vec![], None);

        assert!(!engine.should_generate_title());
    }

    #[tokio::test]
    async fn interactive_export_command_writes_file() {
        let (mut engine, _rx) = test_engine().await;
        engine
            .session
            .set_conversation(Some(test_conversation().await));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.atif.json");
        let reply = engine.export_command(&path.display().to_string());
        assert!(reply.starts_with("Exported conversation to"), "{reply}");
        assert!(path.exists());
    }
}
