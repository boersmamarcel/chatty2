//! `AgentSession`: one conversation's turn lifecycle, UI-agnostic (AGE-194).
//!
//! Both frontends used to write the same turn twice — approval channels, then
//! context shaping, then `stream_prompt`, then the chunk loop, then the
//! finalize — once in chatty-tui's `ChatEngine` and once in chatty-gpui's
//! `run_llm_stream`. This module is that turn, written once. A frontend owns
//! an `AgentSession`, asks it to [`begin_turn`](AgentSession::begin_turn),
//! spawns the future it gets back on whatever executor it has, and receives
//! the turn as a stream of [`SessionEvent`]s. Its own event enum is an
//! adapter over that: `From<SessionEvent> for AppEvent` in the TUI,
//! `StreamManager::handle_session_event` on the desktop.
//!
//! # Ownership
//!
//! The session owns the [`Conversation`] and the three per-agent stores
//! (execution approvals, write approvals, clarifications) whose handles the
//! agent's tools were built with, so a request raised by a tool reaches this
//! session's receivers and no other's. Two sessions in one process share
//! nothing: there is no `'static` state here, and settings arrive by value in
//! [`AgentSessionConfig`] — the session never calls a repository accessor.
//!
//! # A turn, end to end
//!
//! 1. [`begin_turn`](AgentSession::begin_turn) snapshots history, commits the
//!    user message, installs fresh approval/clarification channels on the
//!    stores, arms a cancel flag, and returns the turn as a future.
//! 2. The future shapes the context, opens the stream, and drives
//!    [`run_stream_loop`](crate::services::run_stream_loop) with the
//!    session's [`SessionStreamHandler`], which emits every event.
//! 3. The owner feeds each event to [`apply`](AgentSession::apply), which
//!    folds the UI-agnostic part into the conversation (streaming text, the
//!    turn's messages, the todo snapshot, usage), then does its own display
//!    work.
//! 4. On `TurnEnded` the owner calls [`finish_turn`](AgentSession::finish_turn)
//!    with the trace and artifacts only it can provide; the session commits
//!    the turn under the shared empty-turn rule (AGE-243 / D4) and clears its
//!    per-turn state. A `FollowUp` after that is the next turn's input.

/// The conversations store: loaded conversations, their sessions and sync state (AGE-2895).
pub mod conversations_store;
mod delegation;
mod event;
mod handler;
pub mod handoff;
pub(crate) mod hosted;
#[cfg(test)]
mod hosted_recorded;
pub mod mailbox;
pub mod schema;
/// Dispatching a turn to wherever its conversation runs (AGE-298).
pub mod transport;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Result, bail};
use rig_core::completion::Message;
use rig_core::message::UserContent;

use crate::factories::AgentClient;
use crate::factories::agent_factory::{AgentBuildContext, BuiltAgent};
use crate::models::clarification_store::{
    ClarificationStore, ClarifyingQuestion, PendingClarifications,
};
use crate::models::conversation::{Conversation, TurnOutcome, UNTAGGED_CALL};
use crate::models::execution_approval_store::{ExecutionApprovalStore, PendingApprovals};
use crate::models::message_types::{
    ApprovalBlock, ApprovalState, ClarificationBlock, ClarificationState, ToolCallBlock,
    ToolCallState, TraceItem, classify_initial_execution_engine, classify_tool_source,
    detect_execution_engine, friendly_tool_name, is_denial_result, predict_execution_engine,
};
use crate::models::token_usage::{PriceBook, TokenUsage};
use crate::models::write_approval_store::{PendingWriteApprovals, WriteApprovalStore};
use crate::repositories::ConversationData;
use crate::services::is_agent_todo_tool;
use crate::services::run_budget::RunBudget;
use crate::services::swarm_trace::{AGENTS_TRACE_KEY, SwarmTrace};
use crate::services::turn_budget::TurnBudget;
use crate::services::{
    AgentTaskController, AgentTaskSnapshot, RecoveryAction, StreamError, StreamErrorKind,
    StreamSurface, decide_recovery, exchange_count, extract_user_text, install_progress_channel,
    kept_failed_turn_note, run_stream_loop, stream_prompt_steered,
};
use crate::settings::models::execution_settings::ExecutionSettingsModel;
use crate::settings::models::models_store::ModelConfig;
use crate::settings::models::providers_store::ProviderConfig;
use crate::tools::invoke_agent_tool::{InvokeAgentProgress, InvokeAgentProgressSlot};

pub use conversations_store::{CloudMark, ConversationsStore, HostedUiFrame};
pub use delegation::Delegation;
pub use event::SessionEvent;
pub use handler::{
    BREVITY_FOLLOW_UP, CUT_OFF_FOLLOW_UP, MALFORMED_TOOL_CALL_FOLLOW_UP, SessionStreamHandler,
    TurnPolicy, UNKNOWN_TOOL_CALL_FOLLOW_UP_PREFIX,
};
pub use handoff::{
    AttachmentUploader, CONTINUE_HERE_SUMMARY, ContinuedHere, HandoffError, HandoffServer,
    HandoffSummary, LOCAL_MODEL_NOTE, NoAttachmentUpload, SEND_TO_CLOUD_SUMMARY, SendToCloud,
    cloud_models, continue_here, fetch_conversation, pick_local_model, refuse_reason,
    send_to_cloud, this_device_id,
};
pub use hosted::{
    AnswerOutcome, AttachOutcome, BrokerRequest, FrameSink, HostedFrame, HostedSession,
    InputAnswer, InputOutcome, PendingInput, connector_settings_url,
};
pub use mailbox::{
    Arrival, Decision, MAX_NOTICE_TURNS, Mailbox, Queued, QueuedId, Refusal, SteerInbox, TurnEnd,
};
pub use transport as turn_transport;

/// Everything a session needs from settings, by value. Loading is the
/// frontend's job; the session never reaches for a repository.
#[derive(Clone)]
pub struct AgentSessionConfig {
    pub execution_settings: ExecutionSettingsModel,
    /// Which recovery table applies to a stream-ending error (AGE-244 / D5).
    pub surface: StreamSurface,
    /// Whether turns run under [`AgentLoopGuard`](crate::services::AgentLoopGuard).
    pub loop_guard: bool,
}

/// The per-agent store handles an [`AgentBuildContext`](crate::factories::AgentBuildContext)
/// needs, so the agent's tools raise their requests on this session's stores.
#[derive(Clone)]
pub struct ApprovalHandles {
    pub pending_approvals: PendingApprovals,
    pub pending_write_approvals: PendingWriteApprovals,
    pub pending_clarifications: PendingClarifications,
}

/// Why a turn is being sent; decides what the session commits and resets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnKind {
    /// A human typed it: persisted as a user message, and the todo protocol
    /// starts from a clean state (AGE-150).
    Human,
    /// An injected agent-protocol / loop-guard follow-up: persisted so the
    /// model sees it, but the todo state of the turn it belongs to is kept.
    ProtocolFollowUp,
    /// Re-running the user message at the tail of the conversation's
    /// history: it is sent again, nothing is added, and the todo protocol
    /// starts clean like a human turn.
    Regenerate,
}

/// What to send.
pub struct TurnInput {
    /// The user message: persisted and sent. Ignored for
    /// [`TurnKind::Regenerate`], which takes the history's last user
    /// message instead.
    pub contents: Vec<UserContent>,
    /// Sent alongside `contents` but never persisted — e.g. the previous
    /// turn's assistant-generated attachments (AGE-216).
    pub llm_only_contents: Vec<UserContent>,
    /// Attachment paths persisted with the user message.
    pub attachments: Vec<PathBuf>,
    pub kind: TurnKind,
    /// This turn's tool-turn budget when it is not the configured
    /// `max_agent_turns`: headless runs its follow-up passes on what is left
    /// of the run's budget.
    pub turn_budget: Option<TurnBudget>,
    /// Hand the turn straight to a named agent instead of asking the model
    /// (`/agent <name> <prompt>`, AGE-744).
    pub delegation: Option<Delegation>,
    /// Where the owner's mailbox offers the messages the user sends while
    /// this turn runs (AGE-2329). The turn takes them in at its next step
    /// when the settings' `mid_turn_messages` is on and it asks a model;
    /// otherwise, or with `None`, they wait for the turn to end.
    pub steer: Option<SteerInbox>,
}

impl TurnInput {
    /// A plain human text message.
    pub fn text(message: impl Into<String>) -> Self {
        Self {
            contents: vec![UserContent::text(message.into())],
            llm_only_contents: Vec::new(),
            attachments: Vec::new(),
            kind: TurnKind::Human,
            turn_budget: None,
            delegation: None,
            steer: None,
        }
    }

    /// A human turn handed to `delegation`'s agent (see [`Delegation`]).
    pub fn delegation(delegation: Delegation) -> Self {
        Self {
            delegation: Some(delegation.clone()),
            ..Self::text(delegation.user_text())
        }
    }

    /// An injected follow-up (see [`TurnKind::ProtocolFollowUp`]).
    pub fn protocol_follow_up(prompt: impl Into<String>) -> Self {
        Self {
            kind: TurnKind::ProtocolFollowUp,
            ..Self::text(prompt)
        }
    }

    /// Re-run the last user message (see [`TurnKind::Regenerate`]).
    pub fn regenerate() -> Self {
        Self {
            contents: Vec::new(),
            llm_only_contents: Vec::new(),
            attachments: Vec::new(),
            kind: TurnKind::Regenerate,
            turn_budget: None,
            delegation: None,
            steer: None,
        }
    }
}

/// One conversation's turn lifecycle. See the module docs.
pub struct AgentSession {
    config: AgentSessionConfig,
    conversation: Option<Conversation>,
    execution_approvals: ExecutionApprovalStore,
    write_approvals: WriteApprovalStore,
    clarifications: ClarificationStore,
    /// Armed for the duration of a turn; `None` between turns.
    cancel_flag: Option<Arc<AtomicBool>>,
    /// id → name for the tool calls in flight, so `apply` can tell a todo
    /// tool's result from any other's.
    pending_tool_names: HashMap<String, String>,
    /// The task controller of the agent the turn in flight runs on. A
    /// rebuild can install a new agent on the conversation mid-turn while
    /// the turn keeps its own; the todo tools write into this controller,
    /// so the plan snapshot is read from it, not from the conversation's
    /// current agent (AGE-558). `None` between turns.
    turn_task_controller: Option<AgentTaskController>,
    /// Usage of the most recent turn that reported any.
    last_turn_usage: Option<TokenUsage>,
    /// The reply a turn in flight keeps after the stream error that ended
    /// it (AGE-1438): set only for a stall or a connection-level failure
    /// (`kept_failed_turn_note`), for which `finish_turn` keeps the turn's
    /// completed round-trips and its user message instead of rolling an
    /// empty turn back. `None` for every other ending, every other error
    /// included — auth, rate limit, provider status, spent budget, empty
    /// completion, a stream that never started — which roll back as
    /// before. The note is a fixed sentence: the error's own text, which
    /// can carry a raw provider body or a URL, is never persisted.
    kept_failed_turn_note: Option<&'static str>,
    /// What this turn's delegated agents spent, one line per model per
    /// delegation (AGE-415, AGE-682), and what its plugins spent, one line
    /// per plugin (PL-U2): recorded on the conversation by `finish_turn`
    /// beside the turn's own line.
    side_usages: Vec<TokenUsage>,
    /// What `finish_turn` prices usage lines with (AGE-682), besides the
    /// conversation's own bound model. Empty until the owner sets it.
    price_book: PriceBook,
    /// Stream-error recovery attempts per kind across the turns of one task;
    /// reset by a human turn (AGE-273).
    recovery_attempts: HashMap<StreamErrorKind, usize>,
    /// Whether a user turn starts the agent's rounds over (AGE-1188). On for
    /// the desktop and interactive TUI, which build one agent per
    /// conversation; a headless run turns it off, as its agent is one run.
    rounds_per_user_turn: bool,
    /// The turn's agents — who ran under whom, their tool calls, spend,
    /// status and captured conversations — persisted on the turn's trace
    /// by `finish_turn` for the full-run export (AGE-859).
    swarm: SwarmTrace,
    /// Whether this session runs a delegated worker's turns, whose caller
    /// listens for their liveness (AGE-932). Off by default.
    report_liveness: bool,
    /// The `invoke_agent` call the delegation progress arriving now belongs
    /// to, as the last [`InvokeAgentProgress::Call`] named it: calls run
    /// side by side share one stream, and each keeps a card of its own.
    delegation_call: u64,
    /// The run budget of the spec the conversation's agent was built from
    /// (`AgentBuildContext::run_budget`), whose turn cap a turn with no
    /// budget of its own runs under when it is tighter than the settings'
    /// (AGE-992). `None` for an agent built from settings alone.
    spec_budget: Option<RunBudget>,
}

impl AgentSession {
    /// A session with its own stores and no conversation yet: build the agent
    /// against [`approval_handles`](Self::approval_handles), then
    /// [`set_conversation`](Self::set_conversation).
    pub fn new(config: AgentSessionConfig) -> Self {
        Self {
            config,
            conversation: None,
            execution_approvals: ExecutionApprovalStore::new(),
            write_approvals: WriteApprovalStore::new(),
            clarifications: ClarificationStore::new(),
            cancel_flag: None,
            pending_tool_names: HashMap::new(),
            turn_task_controller: None,
            last_turn_usage: None,
            kept_failed_turn_note: None,
            side_usages: Vec::new(),
            price_book: PriceBook::default(),
            recovery_attempts: HashMap::new(),
            rounds_per_user_turn: true,
            swarm: SwarmTrace::new(),
            report_liveness: false,
            delegation_call: UNTAGGED_CALL,
            spec_budget: None,
        }
    }

    /// Mark this session as a delegated worker's (AGE-932): its turns'
    /// unrendered model output — reasoning, tool-call deltas — is reported
    /// as a rate-limited [`InvokeAgentProgress::Heartbeat`], which the
    /// worker's mapper sends its caller so the caller's stall watchdog
    /// hears a busy model. A root's session leaves it off: nobody listens,
    /// and a frontend would read the event as a delegation.
    pub fn set_report_liveness(&mut self, report: bool) {
        self.report_liveness = report;
    }

    /// Price the usage lines this session records with `book` (AGE-682):
    /// the owner's model roster, so a delegated line on another model is
    /// priced at that model's rates. The conversation's bound model is
    /// priced whether or not the book has it. Prices are fixed when this is
    /// called, like the bound model's.
    pub fn set_price_book(&mut self, book: PriceBook) {
        self.price_book = book;
    }

    /// The book this session prices its usage with.
    pub fn price_book(&self) -> &PriceBook {
        &self.price_book
    }

    /// The swarm trace of the turn in flight: the root and every agent under
    /// it. `finish_turn` hands it to the turn's message and starts afresh.
    pub fn swarm_trace(&self) -> &SwarmTrace {
        &self.swarm
    }

    pub fn config(&self) -> &AgentSessionConfig {
        &self.config
    }

    /// Replace the settings for later turns (the agent is the caller's to
    /// rebuild; tools carry their own copy from their build context).
    pub fn set_config(&mut self, config: AgentSessionConfig) {
        self.config = config;
    }

    /// Whether a user turn resets the agent's `[swarm.rounds]` count
    /// (default `true`). A headless run turns it off: its agent is built per
    /// run, and its own recovery and finalization passes arrive as human
    /// turns, which must keep sharing the count (AGE-1188).
    pub fn set_rounds_per_user_turn(&mut self, per_user_turn: bool) {
        self.rounds_per_user_turn = per_user_turn;
    }

    /// Whether a user turn resets the agent's rounds count (see
    /// [`set_rounds_per_user_turn`](Self::set_rounds_per_user_turn)).
    pub fn rounds_per_user_turn(&self) -> bool {
        self.rounds_per_user_turn
    }

    pub fn approval_handles(&self) -> ApprovalHandles {
        ApprovalHandles {
            pending_approvals: self.execution_approvals.get_pending_approvals(),
            pending_write_approvals: self.write_approvals.get_pending_approvals(),
            pending_clarifications: self.clarifications.get_pending_clarifications(),
        }
    }

    pub fn execution_approvals(&self) -> &ExecutionApprovalStore {
        &self.execution_approvals
    }

    pub fn write_approvals(&self) -> &WriteApprovalStore {
        &self.write_approvals
    }

    pub fn clarifications(&self) -> &ClarificationStore {
        &self.clarifications
    }

    pub fn conversation(&self) -> Option<&Conversation> {
        self.conversation.as_ref()
    }

    pub fn conversation_mut(&mut self) -> Option<&mut Conversation> {
        self.conversation.as_mut()
    }

    pub fn set_conversation(&mut self, conversation: Option<Conversation>) {
        self.conversation = conversation;
    }

    /// Complete a build context with what the session provides: its store
    /// handles, so the agent's tools raise requests on this session, and the
    /// owned conversation's artifact queue. The caller assembles only the
    /// services part (AGE-272).
    pub fn build_context(&self, mut ctx: AgentBuildContext) -> AgentBuildContext {
        let handles = self.approval_handles();
        ctx.pending_approvals = Some(handles.pending_approvals);
        ctx.pending_write_approvals = Some(handles.pending_write_approvals);
        ctx.pending_clarifications = Some(handles.pending_clarifications);
        if let Some(conversation) = &self.conversation {
            ctx.pending_artifacts = Some(conversation.pending_artifacts());
        }
        ctx
    }

    /// Build a new conversation's agent against this session's stores and
    /// own the conversation.
    pub async fn create_conversation(
        &mut self,
        id: String,
        title: String,
        model: &ModelConfig,
        provider: &ProviderConfig,
        ctx: AgentBuildContext,
    ) -> Result<()> {
        let ctx = self.build_context(ctx);
        let spec_budget = ctx.run_budget.clone();
        let conversation = Conversation::new(id, title, model, provider, ctx).await?;
        self.conversation = Some(conversation);
        self.spec_budget = spec_budget;
        Ok(())
    }

    /// Restore a persisted conversation, building its agent against this
    /// session's stores, and own it.
    pub async fn restore_conversation(
        &mut self,
        data: ConversationData,
        model: &ModelConfig,
        provider: &ProviderConfig,
        ctx: AgentBuildContext,
    ) -> Result<()> {
        let ctx = self.build_context(ctx);
        let spec_budget = ctx.run_budget.clone();
        let conversation = Conversation::from_data(data, model, provider, ctx).await?;
        self.conversation = Some(conversation);
        self.spec_budget = spec_budget;
        Ok(())
    }

    /// Install a rebuilt agent on the owned conversation: the client, the
    /// shell session the factory reused or created, and the progress slot.
    /// The model it was built for comes with it, so a model switch also
    /// switches the prices the next turn is costed at (AGE-351). For owners
    /// that cannot hold the session across the build (the desktop builds
    /// inside a global). Returns false when there is no conversation.
    pub fn install_agent(
        &mut self,
        built: BuiltAgent,
        model: &ModelConfig,
        workspace_dir: Option<PathBuf>,
    ) -> bool {
        let Some(conversation) = self.conversation.as_mut() else {
            return false;
        };
        conversation.set_agent(Arc::new(built.client), model, workspace_dir);
        if built.shell_session.is_some() {
            conversation.set_shell_session(built.shell_session);
        }
        conversation.set_invoke_agent_progress_slot(built.invoke_agent_progress_slot);
        true
    }

    pub fn is_turn_active(&self) -> bool {
        self.cancel_flag.is_some()
    }

    /// Ask the running turn to stop. The loop sees the flag on its next pass
    /// and ends with `Cancelled` then `TurnEnded`. A no-op between turns.
    pub fn cancel(&self) {
        if let Some(flag) = &self.cancel_flag {
            flag.store(true, Ordering::Relaxed);
        }
    }

    pub fn last_turn_usage(&self) -> Option<&TokenUsage> {
        self.last_turn_usage.as_ref()
    }

    /// What to do about a stream-ending error, from the shared policy table
    /// (AGE-244 / D5) for this session's surface, counting the attempts
    /// already made for that kind of error since the last human turn. A
    /// `Retry` carries the delay the surface waits before sending its
    /// recovery prompt; a `Nudge` was already queued by the turn's handler.
    pub fn recovery_action(&mut self, error: &StreamError) -> RecoveryAction {
        let attempt = self.recovery_attempts.entry(error.kind).or_default();
        let action = decide_recovery(error.kind, self.config.surface, *attempt);
        if !matches!(action, RecoveryAction::Stop) {
            *attempt += 1;
        }
        action
    }

    /// How many recovery attempts [`recovery_action`](Self::recovery_action)
    /// has handed out for `kind` since the last human turn.
    pub fn recovery_attempts(&self, kind: StreamErrorKind) -> usize {
        self.recovery_attempts.get(&kind).copied().unwrap_or(0)
    }

    /// Whether the conversation is ready for its generated title: still
    /// untitled after exactly one exchange. Counted on persisted history, so
    /// a turn's tool round-trips don't make one exchange look like several
    /// (AGE-247).
    pub fn should_generate_title(&self) -> bool {
        self.conversation.as_ref().is_some_and(|conv| {
            conv.title() == "New Chat"
                && exchange_count(conv.entries().iter().map(|e| &e.message)) == 1
        })
    }

    /// Start a turn. Returns the turn as a future for the caller to spawn;
    /// every outcome, including a stream that never opens, arrives through
    /// `emit` (see [`SessionEvent`] for the ordering guarantees).
    ///
    /// Fails without side effects when a turn is already running or there is
    /// no conversation.
    pub fn begin_turn<F: FnMut(SessionEvent)>(
        &mut self,
        input: TurnInput,
        emit: F,
    ) -> Result<impl Future<Output = ()> + use<F>> {
        self.begin_turn_with_flag(input, Arc::new(AtomicBool::new(false)), emit)
    }

    /// [`begin_turn`](Self::begin_turn) with the owner's own cancellation
    /// token, for an owner that registers the turn with something that
    /// holds the token before the turn can start (the desktop's
    /// `StreamManager`). [`cancel`](Self::cancel) and the token are the
    /// same switch.
    pub fn begin_turn_with_flag<F: FnMut(SessionEvent)>(
        &mut self,
        input: TurnInput,
        cancel_flag: Arc<AtomicBool>,
        emit: F,
    ) -> Result<impl Future<Output = ()> + use<F>> {
        let turn = self.prepare_turn(input, cancel_flag)?;
        Ok(turn.run(emit))
    }

    /// Record that a turn is running *elsewhere* (AGE-298): the local half
    /// of [`transport::begin_turn`] for a hosted conversation.
    ///
    /// Does to the session and its conversation exactly what
    /// [`prepare_turn`](Self::prepare_turn) does — commits the user message,
    /// resets the per-task protocol state, arms the cancel flag (the rounds
    /// count is not reset: a hosted turn runs on the server's agent) — and none of
    /// what it does for the stream, which the server opens. That leaves the
    /// session turn-active, so [`apply`](Self::apply) and
    /// [`finish_turn`](Self::finish_turn) treat the server's events exactly
    /// like a local turn's and the conversation's own row records the turn.
    /// Without this, `finish_turn` finds no turn to finish and the reply the
    /// wire carried back is dropped on the floor.
    pub fn open_hosted_turn(
        &mut self,
        input: &TurnInput,
        cancel_flag: Arc<AtomicBool>,
    ) -> Result<()> {
        if self.is_turn_active() {
            bail!("a turn is already running");
        }
        let Some(conversation) = self.conversation.as_mut() else {
            bail!("no conversation");
        };
        // A regenerate resends the tail user message; it is already there.
        if input.kind != TurnKind::Regenerate {
            conversation.add_user_message_with_attachments(
                Message::User {
                    content: input.contents.clone(),
                },
                input.attachments.clone(),
            );
        }
        if input.kind != TurnKind::ProtocolFollowUp {
            conversation.agent().task_controller().reset();
            self.recovery_attempts.clear();
        }
        self.turn_task_controller = Some(conversation.agent().task_controller());
        self.cancel_flag = Some(cancel_flag);
        self.pending_tool_names.clear();
        self.kept_failed_turn_note = None;
        Ok(())
    }

    /// The tool-turn cap of a turn that brings no budget of its own: the
    /// settings' `max_agent_turns`, lowered to the cap of the spec the agent
    /// was built from where that is tighter (AGE-992). A host that runs a
    /// spec's agent on settings it did not narrow by the spec — hive's
    /// hosted worker, on its user's uncapped settings — still stops at the
    /// spec's cap. `0` is no cap, on either side.
    fn max_agent_turns(&self) -> usize {
        let configured = self.config.execution_settings.max_agent_turns as usize;
        let spec = self
            .spec_budget
            .as_ref()
            .and_then(RunBudget::turns)
            .map_or(0, |turns| turns as usize);
        match (configured, spec) {
            (0, spec) => spec,
            (configured, 0) => configured,
            (configured, spec) => configured.min(spec),
        }
    }

    /// Everything `begin_turn` does before the stream is opened, kept apart
    /// so a test can run the same preparation against a scripted stream.
    fn prepare_turn(
        &mut self,
        input: TurnInput,
        cancel_flag: Arc<AtomicBool>,
    ) -> Result<PreparedTurn> {
        if self.is_turn_active() {
            bail!("a turn is already running");
        }
        let max_agent_turns = self.max_agent_turns();
        let Some(conversation) = self.conversation.as_mut() else {
            bail!("no conversation");
        };

        let TurnInput {
            contents,
            llm_only_contents,
            attachments,
            kind,
            turn_budget,
            delegation,
            steer,
        } = input;
        let steer = steer
            .filter(|_| delegation.is_none() && self.config.execution_settings.mid_turn_messages)
            .map(|inbox| crate::services::steer::Steer {
                inbox,
                all_at_once: self.config.execution_settings.steer_all_at_once,
            });

        // Snapshot BEFORE committing the new message: `stream_prompt` appends
        // `contents` after the history it is given, with no de-duplication
        // (AGE-221). A regenerate sends the tail user message again, so it
        // comes off the snapshot and becomes the contents.
        let mut history = conversation.messages();
        let contents = if kind == TurnKind::Regenerate {
            match history.pop() {
                Some(Message::User { content }) => content,
                _ => bail!("regenerate needs a user message at the tail of history"),
            }
        } else {
            contents
        };
        // The retry is bounded by the message being sent, not the snapshot:
        // the nudge turn carries the follow-up text itself, and the handler
        // must not nudge a second time on it.
        let sent = extract_user_text(&contents);
        let already_asked_to_retry = [
            MALFORMED_TOOL_CALL_FOLLOW_UP,
            CUT_OFF_FOLLOW_UP,
            UNKNOWN_TOOL_CALL_FOLLOW_UP_PREFIX,
        ]
        .iter()
        .any(|follow_up| sent.trim_start().starts_with(follow_up));

        // A human turn is the root's next run: the tree messages waiting
        // for it open the turn, wrapped as untrusted data, and stay with it
        // in history (TM-2, delivery point b).
        let user_text = extract_user_text(&contents);
        let contents = if kind == TurnKind::Human {
            open_with_messages(contents, conversation.agent().take_run_messages())
        } else {
            contents
        };

        let mut llm_contents = contents.clone();
        llm_contents.extend(llm_only_contents);
        if kind != TurnKind::Regenerate {
            conversation.add_user_message_with_attachments(
                Message::User { content: contents },
                attachments,
            );
        }

        let agent = conversation.agent();
        let memory = TurnMemory::for_turn(
            &self.config.execution_settings,
            conversation,
            kind,
            delegation.is_some(),
            user_text,
            &history,
        );
        let task_controller = agent.task_controller();
        // A human turn starts from a clean todo protocol state: the controller
        // lives on the conversation's agent, so leftover state would otherwise
        // nudge forever and block a second write_todos (AGE-150). The
        // recovery budget is per task the same way.
        if kind != TurnKind::ProtocolFollowUp {
            task_controller.reset();
            // The round count is per user question too (AGE-1188): the
            // desktop builds the agent once per conversation.
            if self.rounds_per_user_turn {
                agent.round_limit().reset();
            }
            self.recovery_attempts.clear();
        }

        // Fresh channels per turn, installed on the stores the tools hold
        // (AGE-246 / D7). Write approvals share the execution channels and
        // UI — *both* channels: sharing only the request one meant an
        // answered write prompt never reached the stream (AGE-346).
        let (approval_tx, approval_rx) = tokio::sync::mpsc::unbounded_channel();
        let (resolution_tx, resolution_rx) = tokio::sync::mpsc::unbounded_channel();
        let (clarification_tx, clarification_rx) = tokio::sync::mpsc::unbounded_channel();
        self.write_approvals
            .set_notifiers(approval_tx.clone(), resolution_tx.clone());
        self.execution_approvals
            .set_notifiers(approval_tx, resolution_tx);
        self.clarifications.set_notifier(clarification_tx);

        self.cancel_flag = Some(cancel_flag.clone());
        self.turn_task_controller = Some(task_controller.clone());
        self.pending_tool_names.clear();
        self.kept_failed_turn_note = None;

        Ok(PreparedTurn {
            agent,
            task_controller,
            history,
            contents: llm_contents,
            memory,
            approval_rx,
            resolution_rx,
            clarification_rx,
            cancel_flag,
            progress_slot: conversation.invoke_agent_progress_slot(),
            delegation,
            steer,
            turn_budget: turn_budget.unwrap_or_else(|| TurnBudget::new(max_agent_turns)),
            policy: TurnPolicy {
                surface: self.config.surface,
                max_agent_turns,
                loop_guard: self.config.loop_guard,
                already_asked_to_retry,
                think_disabled: conversation.think_disabled(),
                report_liveness: self.report_liveness,
            },
        })
    }

    /// Fold the UI-agnostic part of an event into the session: streaming
    /// text, the turn's trace (tool calls, approvals, clarifications,
    /// sub-agent progress), the turn's messages, the todo snapshot after a
    /// todo tool, and usage. Display state is the caller's, after this. An
    /// owner whose channel already carries its own event type calls the
    /// narrower methods below instead.
    ///
    /// Returns the agent's todo snapshot when this event changed it, for the
    /// owner's plan UI.
    pub fn apply(&mut self, event: &SessionEvent) -> Option<AgentTaskSnapshot> {
        match event {
            SessionEvent::Text(text) => self.append_streaming_text(text),
            SessionEvent::ToolCallStarted { id, name } => self.note_tool_started(id, name),
            SessionEvent::ToolCallInput { id, arguments } => self.note_tool_input(id, arguments),
            SessionEvent::ToolCallResult { id, result } => {
                return self.note_tool_result(id, result);
            }
            SessionEvent::ToolCallError { id, error } => return self.note_tool_error(id, error),
            SessionEvent::ApprovalRequested {
                id,
                command,
                is_sandboxed,
                detail,
            } => self.note_approval_requested(id, command, *is_sandboxed, detail.asker.clone()),
            SessionEvent::ApprovalResolved { id, approved } => {
                self.note_approval_resolved(id, *approved)
            }
            SessionEvent::ClarificationRequested { id, questions } => {
                self.note_clarification_requested(id, questions)
            }
            SessionEvent::Delegation(progress) => self.note_delegation(progress),
            SessionEvent::TurnMessages(messages) => self.set_turn_messages(messages.clone()),
            SessionEvent::TokenUsage(usage) => self.record_turn_usage(usage.clone()),
            SessionEvent::PluginUsage(usage) => self.note_plugin_usage(usage.clone()),
            SessionEvent::SwarmEvent(batch) => self.note_swarm_event(batch),
            SessionEvent::Error(error) => self.note_turn_error(error),
            _ => {}
        }
        None
    }

    /// `SessionEvent::Error`: the turn in flight ended on a stream error.
    /// A stall or a connection failure makes `finish_turn` keep the turn
    /// (AGE-1438, see [`kept_failed_turn_note`]); any other error is
    /// finalized under the empty-turn rule, as before.
    pub fn note_turn_error(&mut self, error: &StreamError) {
        if self.is_turn_active() {
            self.kept_failed_turn_note = kept_failed_turn_note(error.kind);
        }
    }

    /// `SessionEvent::Text`: extend the reply in flight.
    pub fn append_streaming_text(&mut self, text: &str) {
        if let Some(conversation) = self.conversation.as_mut() {
            conversation.append_streaming_content(text);
        }
    }

    /// `SessionEvent::ToolCallStarted`: open the tool call in the turn's
    /// trace and remember its name, so its result can be told apart from any
    /// other's.
    pub fn note_tool_started(&mut self, id: &str, name: &str) {
        self.swarm.apply(&SessionEvent::ToolCallStarted {
            id: id.to_string(),
            name: name.to_string(),
        });
        self.pending_tool_names
            .insert(id.to_string(), name.to_string());
        if let Some(conversation) = self.conversation.as_mut() {
            let text_before = conversation
                .streaming_message()
                .cloned()
                .unwrap_or_default();
            let tool_call = ToolCallBlock {
                id: id.to_string(),
                tool_name: name.to_string(),
                display_name: friendly_tool_name(name),
                input: String::new(),
                output: None,
                output_preview: None,
                state: ToolCallState::Running,
                duration: None,
                text_before,
                source: classify_tool_source(name),
                execution_engine: classify_initial_execution_engine(name),
            };
            let trace = conversation.ensure_streaming_trace();
            let index = trace.items.len();
            trace.add_tool_call(tool_call);
            trace.set_active_tool(index);
        }
    }

    /// `SessionEvent::ToolCallInput`: the call's arguments, in the trace.
    pub fn note_tool_input(&mut self, id: &str, arguments: &str) {
        self.swarm.apply(&SessionEvent::ToolCallInput {
            id: id.to_string(),
            arguments: arguments.to_string(),
        });
        if let Some(trace) = self
            .conversation
            .as_mut()
            .and_then(|c| c.streaming_trace_mut())
        {
            trace.update_tool_call(id, |tc| {
                tc.execution_engine =
                    predict_execution_engine(&tc.tool_name, arguments).or(tc.execution_engine);
                tc.input = arguments.to_string();
            });
        }
    }

    /// `SessionEvent::ToolCallResult`: close the call in the trace and, after
    /// a todo tool, take the agent's new todo snapshot onto the conversation
    /// and return it for the owner's plan UI.
    pub fn note_tool_result(&mut self, id: &str, result: &str) -> Option<AgentTaskSnapshot> {
        self.swarm.apply(&SessionEvent::ToolCallResult {
            id: id.to_string(),
            result: result.to_string(),
        });
        if let Some(trace) = self
            .conversation
            .as_mut()
            .and_then(|c| c.streaming_trace_mut())
        {
            let denied = is_denial_result(result);
            trace.update_tool_call(id, |tc| {
                tc.execution_engine = detect_execution_engine(&tc.tool_name, result);
                tc.output = Some(result.to_string());
                tc.state = if denied {
                    ToolCallState::Error("Denied by user".to_string())
                } else {
                    ToolCallState::Success
                };
            });
            trace.clear_active_tool();
        }
        self.note_tool_finished(id)
    }

    /// `SessionEvent::ToolCallError`: close the call as failed in the trace;
    /// otherwise as [`note_tool_result`](Self::note_tool_result).
    pub fn note_tool_error(&mut self, id: &str, error: &str) -> Option<AgentTaskSnapshot> {
        self.swarm.apply(&SessionEvent::ToolCallError {
            id: id.to_string(),
            error: error.to_string(),
        });
        if let Some(trace) = self
            .conversation
            .as_mut()
            .and_then(|c| c.streaming_trace_mut())
        {
            trace.update_tool_call(id, |tc| {
                tc.state = ToolCallState::Error(error.to_string());
            });
            trace.clear_active_tool();
        }
        self.note_tool_finished(id)
    }

    fn note_tool_finished(&mut self, id: &str) -> Option<AgentTaskSnapshot> {
        let name = self.pending_tool_names.remove(id)?;
        let conversation = self.conversation.as_mut()?;
        if !is_agent_todo_tool(&name) {
            return None;
        }
        let snapshot = match &self.turn_task_controller {
            Some(controller) => controller.snapshot(),
            None => conversation.agent().task_controller().snapshot(),
        };
        conversation.set_agent_task_snapshot(Some(snapshot.clone()));
        Some(snapshot)
    }

    /// `SessionEvent::ApprovalRequested`: the pending approval, in the trace.
    pub fn note_approval_requested(
        &mut self,
        id: &str,
        command: &str,
        is_sandboxed: bool,
        asker: Option<crate::models::execution_approval_store::ApprovalAsker>,
    ) {
        if let Some(conversation) = self.conversation.as_mut() {
            let trace = conversation.ensure_streaming_trace();
            let index = trace.items.len();
            trace.add_approval(ApprovalBlock {
                id: id.to_string(),
                command: command.to_string(),
                is_sandboxed,
                state: ApprovalState::Pending,
                created_at: std::time::SystemTime::now(),
                asker,
            });
            trace.set_active_tool(index);
        }
    }

    /// `SessionEvent::ApprovalResolved`: the decision, in the trace.
    pub fn note_approval_resolved(&mut self, id: &str, approved: bool) {
        if let Some(trace) = self
            .conversation
            .as_mut()
            .and_then(|c| c.streaming_trace_mut())
        {
            trace.update_approval_state(
                id,
                if approved {
                    ApprovalState::Approved
                } else {
                    ApprovalState::Denied
                },
            );
            trace.clear_active_tool();
        }
    }

    /// `SessionEvent::ClarificationRequested`: the questions, in the trace.
    /// The answers are the owner's to record, since it collects them.
    pub fn note_clarification_requested(&mut self, id: &str, questions: &[ClarifyingQuestion]) {
        if let Some(conversation) = self.conversation.as_mut() {
            let trace = conversation.ensure_streaming_trace();
            let index = trace.items.len();
            trace.add_clarification(ClarificationBlock {
                id: id.to_string(),
                questions: questions.to_vec(),
                answers: Vec::new(),
                state: ClarificationState::Pending,
                created_at: std::time::SystemTime::now(),
            });
            trace.set_active_tool(index);
        }
    }

    /// The `invoke_agent` call the delegation progress seen last belongs to
    /// ([`UNTAGGED_CALL`] before any is tagged): what a frontend keys the
    /// row of that progress by.
    pub fn delegation_call(&self) -> u64 {
        self.delegation_call
    }

    /// `SessionEvent::Delegation`: the sub-agent's row on the conversation.
    pub fn note_delegation(&mut self, progress: &InvokeAgentProgress) {
        self.swarm
            .apply(&SessionEvent::Delegation(progress.clone()));
        if let InvokeAgentProgress::Call(call) = progress {
            self.delegation_call = *call;
        }
        let call = self.delegation_call;
        let Some(conversation) = self.conversation.as_mut() else {
            return;
        };
        match progress {
            InvokeAgentProgress::Started {
                agent_name,
                prompt,
                source,
            } => {
                conversation.start_delegation_progress(
                    call,
                    &format!("[Agent: {agent_name}] {prompt}"),
                    source.clone(),
                );
            }
            InvokeAgentProgress::Text(text) | InvokeAgentProgress::Step(text) => {
                conversation.append_delegation_progress(call, text)
            }
            InvokeAgentProgress::Finished {
                success,
                result,
                usage,
            } => {
                conversation.finalize_delegation_progress(call, *success, result.clone());
                // The bill follows the bearer (AGE-415): what the worker
                // spent is this conversation's spend, priced at the models
                // it was spent on (AGE-682).
                self.side_usages.extend(usage.iter().cloned());
            }
            // The handler emits these as `SessionEvent::SwarmEvent`: a
            // nested run's events are not this delegation's row (TB-1).
            InvokeAgentProgress::Swarm(_) => {}
            // Nothing to render here: the conversation's delegation row
            // has no per-call identity. `SwarmTrace` is what a stop
            // targets by name (AGE-762).
            InvokeAgentProgress::Admitted(_) => {}
            // Who waits on the human: the running-agents overview's, read
            // off `SwarmTrace` (TB-6); the cards are the approval's own.
            InvokeAgentProgress::Waiting { .. } | InvokeAgentProgress::Resumed { .. } => {}
            // Kept by the turn's swarm trace, for the export (AGE-859).
            InvokeAgentProgress::Conversation(_) => {}
            // Named above, for the events that follow.
            InvokeAgentProgress::Call(_) => {}
            // Liveness for the stall watchdog only, never a row (AGE-932).
            InvokeAgentProgress::Heartbeat => {}
        }
    }

    /// `SessionEvent::SwarmEvent`: what a run nested under one of the
    /// turn's delegations did (TB-1), kept for the export (AGE-859).
    pub fn note_swarm_event(&mut self, batch: &chatty_fabric::SwarmEvent) {
        self.swarm.apply_swarm(batch);
    }

    /// `SessionEvent::PluginUsage`: what one of the agent's plugins spent
    /// through `llm::complete` this turn (PL-U2), recorded on the
    /// conversation by `finish_turn` as a line of its own, priced at the
    /// model each call names.
    pub fn note_plugin_usage(&mut self, usage: TokenUsage) {
        self.side_usages.push(usage);
    }

    /// `SessionEvent::TurnMessages`: keep rig's record of the turn until
    /// `finish_turn` persists it (AGE-247).
    pub fn set_turn_messages(&mut self, messages: Vec<Message>) {
        if let Some(conversation) = self.conversation.as_mut() {
            conversation.set_streaming_turn_messages(Some(messages));
        }
    }

    /// `SessionEvent::TokenUsage`: the turn's usage, recorded on the
    /// conversation by `finish_turn`.
    pub fn record_turn_usage(&mut self, usage: TokenUsage) {
        self.last_turn_usage = Some(usage);
    }

    /// The turn's trace as the session recorded it, for an owner that wants
    /// to render or persist it itself. `None` until something is in it.
    pub fn trace_json(&self) -> Option<serde_json::Value> {
        self.conversation
            .as_ref()
            .and_then(|c| c.streaming_trace())
            .filter(|trace| trace.has_items())
            .and_then(|trace| serde_json::to_value(trace).ok())
    }

    /// Commit the turn under the shared empty-turn rule (AGE-243 / D4) and
    /// clear per-turn state. `artifacts` are the files `add_attachment`
    /// queued. `trace` is an owner-rendered trace to persist instead of the
    /// session's own (the desktop's carries the user's clarification
    /// answers); `None` persists the trace the session recorded from the
    /// turn's events, when it has anything in it (AGE-274).
    ///
    /// This is also the turn barrier for the conversation's totals (AGE-351):
    /// every usage line is priced at the model it names, from the session's
    /// price book plus the bound model (AGE-682) — here and nowhere else,
    /// so every frontend gets the same `estimated_cost_usd` — and the turn's
    /// tool calls, counted from the trace the session recorded, go onto the
    /// lifetime total. A line whose model has no prices is unpriced: its
    /// cost stays `None` and the conversation's total unchanged. What the
    /// turn's delegated agents spent goes on ahead of the turn's own usage,
    /// one line per model they reported (AGE-415), and so does what its
    /// plugins spent, one line per plugin (PL-U2), so the totals carry the
    /// whole tree while `last_usage` stays this agent's own.
    ///
    /// Returns `None` when there is no conversation or no turn to finish: a
    /// second call for the same turn is a no-op, so an owner that finalizes
    /// on both `Cancelled` and `TurnEnded` commits once. A
    /// `DroppedAndRolledBack` outcome carries the text of the user message
    /// that was rolled back, for the caller to put back into its composer.
    pub fn finish_turn(
        &mut self,
        trace: Option<serde_json::Value>,
        artifacts: Vec<PathBuf>,
    ) -> Option<TurnOutcome> {
        if !self.is_turn_active() {
            return None;
        }
        self.cancel_flag = None;
        self.pending_tool_names.clear();
        let turn_controller = self.turn_task_controller.take();
        // Unblock any `ask_user` still waiting, so a cancelled turn cannot
        // leave a tool parked until its timeout.
        self.clarifications.cancel_all();

        let trace = with_agents(
            trace.or_else(|| self.trace_json()),
            std::mem::take(&mut self.swarm),
        );
        let conversation = self.conversation.as_mut()?;
        let response = conversation
            .streaming_message()
            .cloned()
            .unwrap_or_default();
        // Counted from the session's own record of the turn, which every
        // owner feeds (`apply` / `note_tool_started`), whichever trace it
        // chooses to persist.
        let tool_calls = conversation
            .streaming_trace()
            .map(|trace| {
                trace
                    .items
                    .iter()
                    .filter(|item| matches!(item, TraceItem::ToolCall(_)))
                    .count() as u32
            })
            .unwrap_or(0);
        let outcome = match self.kept_failed_turn_note.take() {
            Some(note) => conversation.finalize_failed_turn(response, artifacts, trace, note),
            None => conversation.finalize_turn(response, artifacts, trace),
        };
        conversation.set_streaming_message(None);
        conversation.set_streaming_trace(None);
        conversation.clear_streaming_delegation_traces();

        conversation.add_tool_calls(tool_calls);
        // The conversation's bound price is newer than the book's snapshot
        // of the same model, so it replaces that entry rather than losing to it.
        let mut book = self.price_book.clone();
        if let Some(pricing) = conversation.pricing() {
            book.set(conversation.model_ref().clone(), *pricing);
        }
        for mut usage in std::mem::take(&mut self.side_usages) {
            usage.price(&book);
            conversation.add_delegated_usage(usage);
        }
        if let Some(mut usage) = self.last_turn_usage.take() {
            // The turn ran on the bound model: a line that does not say so
            // itself (a hosted or scripted stream) is that model's.
            if usage.model.is_none() {
                usage.model = Some(conversation.model_ref().clone());
            }
            usage.price(&book);
            conversation.add_token_usage(usage);
        }

        // If the follow-up budget ran out with verification still pending,
        // record it so the plan can say verification was skipped instead of
        // silently freezing on the last todo.
        let snapshot = match &turn_controller {
            Some(controller) => controller.snapshot(),
            None => conversation.agent().task_controller().snapshot(),
        };
        if snapshot.verification_skipped {
            conversation.set_agent_task_snapshot(Some(snapshot));
        }

        Some(outcome)
    }
}

/// `trace` with the turn's agents under [`AGENTS_TRACE_KEY`] when it
/// delegated (AGE-859): what the full-run export nests under the turn's
/// delegation steps. A turn that delegated nothing keeps its trace as is.
fn with_agents(trace: Option<serde_json::Value>, swarm: SwarmTrace) -> Option<serde_json::Value> {
    let mut records = swarm.records();
    if records.len() <= 1 {
        return trace;
    }
    // The root's own tool calls are its conversation's already.
    records[0].node.tool_calls.clear();
    let mut trace = trace.unwrap_or_else(|| serde_json::json!({ "items": [] }));
    if let (Some(object), Ok(records)) = (trace.as_object_mut(), serde_json::to_value(records)) {
        object.insert(AGENTS_TRACE_KEY.to_string(), records);
    }
    Some(trace)
}

/// `contents` with the delivered tree `messages` ahead of it, as one text
/// part; `contents` unchanged when there are none.
fn open_with_messages(contents: Vec<UserContent>, messages: Vec<String>) -> Vec<UserContent> {
    if messages.is_empty() {
        return contents;
    }
    std::iter::once(UserContent::text(messages.join("\n")))
        .chain(contents)
        .collect()
}

/// What a root human turn does with memory (both on by default with memory):
/// recall ahead of the model call (AGE-2535), extract the facts worth keeping
/// after a completed turn (AGE-2547).
struct TurnMemory {
    store: Arc<dyn crate::memory::MemoryStore>,
    conversation_id: String,
    user_text: String,
    recall: bool,
    extract: bool,
    /// The messages before this turn that extraction has not read yet.
    earlier: Vec<Message>,
    /// The conversation's extraction mark, and where it moves after a
    /// successful extraction: past this turn's user message.
    mark: Arc<std::sync::atomic::AtomicUsize>,
    next_mark: usize,
}

impl TurnMemory {
    fn for_turn(
        settings: &ExecutionSettingsModel,
        conversation: &crate::models::conversation::Conversation,
        kind: TurnKind,
        delegated: bool,
        user_text: String,
        history: &[Message],
    ) -> Option<Self> {
        if !settings.memory_enabled || kind != TurnKind::Human || delegated {
            return None;
        }
        let (recall, extract) = (settings.memory_auto_recall, settings.memory_auto_extract);
        if !recall && !extract {
            return None;
        }
        let mark = conversation.memory_extract_mark();
        let from = mark
            .load(std::sync::atomic::Ordering::SeqCst)
            .min(history.len());
        Some(Self {
            store: conversation.agent().memory_store()?.clone(),
            conversation_id: conversation.id().to_string(),
            user_text,
            recall,
            extract,
            earlier: if extract {
                history[from..].to_vec()
            } else {
                Vec::new()
            },
            mark,
            next_mark: history.len() + 1,
        })
    }
}

/// Automatic memory extraction after a completed turn (AGE-2547): one
/// tool-free model call over the messages not yet read, the facts it lists
/// stored like `remember` calls. The mark moves only when the reply parsed,
/// so a failed extraction is tried again with the next turn. Never fails the
/// turn.
async fn extract_memories(agent: &AgentClient, memory: &TurnMemory, answer: &str) {
    use crate::memory::extract;
    let window = extract::window(&memory.earlier, &memory.user_text, answer);
    let reply = match agent.prompt(&extract::prompt(&window)).await {
        Ok(reply) => reply,
        Err(e) => {
            tracing::warn!(error = %e, "memory extraction failed; trying again next turn");
            return;
        }
    };
    let Some(facts) = extract::parse_facts(&reply) else {
        tracing::info!("memory extraction: the reply was not a JSON array; nothing stored");
        return;
    };
    let stored = extract::store_facts(memory.store.as_ref(), &memory.conversation_id, &facts).await;
    tracing::debug!(listed = facts.len(), stored, "memory extraction done");
    memory
        .mark
        .store(memory.next_mark, std::sync::atomic::Ordering::SeqCst);
}

/// What `run` saw of a turn's events: whether it completed, and the text
/// the assistant said after its last tool call (the final answer).
#[derive(Default)]
struct TurnWatch {
    failed: bool,
    final_text: String,
}

impl TurnWatch {
    fn see(&mut self, event: &SessionEvent) {
        match event {
            SessionEvent::Text(text) => self.final_text.push_str(text),
            SessionEvent::ToolCallStarted { .. } => self.final_text.clear(),
            SessionEvent::Cancelled | SessionEvent::Error(_) => self.failed = true,
            _ => {}
        }
    }
}

/// A turn after [`AgentSession::prepare_turn`]: everything the async part
/// needs, owned, so the future borrows nothing from the session.
struct PreparedTurn {
    agent: Arc<AgentClient>,
    task_controller: AgentTaskController,
    history: Vec<Message>,
    contents: Vec<UserContent>,
    memory: Option<TurnMemory>,
    approval_rx: tokio::sync::mpsc::UnboundedReceiver<
        crate::models::execution_approval_store::ApprovalNotification,
    >,
    resolution_rx: tokio::sync::mpsc::UnboundedReceiver<
        crate::models::execution_approval_store::ApprovalResolution,
    >,
    clarification_rx: tokio::sync::mpsc::UnboundedReceiver<
        crate::models::clarification_store::ClarificationNotification,
    >,
    cancel_flag: Arc<AtomicBool>,
    progress_slot: InvokeAgentProgressSlot,
    policy: TurnPolicy,
    turn_budget: TurnBudget,
    delegation: Option<Delegation>,
    steer: Option<crate::services::steer::Steer>,
}

impl PreparedTurn {
    /// Open the stream and drive it.
    async fn run<F: FnMut(SessionEvent)>(self, mut emit: F) {
        let extract_agent = self.agent.clone();
        let mut contents = self.contents;
        if let Some(memory) = self.memory.as_ref().filter(|m| m.recall)
            && let Some(block) =
                crate::memory::recall::recall_for(memory.store.as_ref(), &memory.user_text).await
        {
            contents.insert(0, UserContent::text(block));
        }
        let watch = Arc::new(parking_lot::Mutex::new(TurnWatch::default()));
        let seen = watch.clone();
        let mut emit = move |event: SessionEvent| {
            seen.lock().see(&event);
            emit(event);
        };
        // The history goes out as recorded: the agent's own context guard
        // (`ContextShaper`, a rig hook) shapes it per model call, inside the
        // tool loop where it actually grows (AGE-504). A delegation asks
        // no model: its stream is the one `invoke_agent` call (AGE-744).
        let stream = match self.delegation {
            Some(delegation) => Ok(delegation::delegation_stream(
                self.agent.delegator().cloned(),
                delegation,
                delegation::HumanPrompts {
                    approvals: self.approval_rx,
                    resolutions: self.resolution_rx,
                    clarifications: self.clarification_rx,
                },
            )),
            None => {
                stream_prompt_steered(
                    &self.agent,
                    self.history,
                    contents,
                    Some(self.approval_rx),
                    Some(self.resolution_rx),
                    Some(self.clarification_rx),
                    self.turn_budget,
                    self.steer,
                )
                .await
            }
        };
        let stream = match stream {
            Ok(stream) => stream,
            Err(e) => {
                // The turn still starts and ends, so the owner finalizes it
                // like any other and the user message is rolled back under
                // the empty-turn rule: no stream opened, so there is nothing
                // to keep (`Other` is not a kept kind, AGE-1438).
                emit(SessionEvent::TurnStarted);
                emit(SessionEvent::Error(StreamError::new(
                    StreamErrorKind::Other,
                    format!("Failed to start stream: {e:#}"),
                )));
                emit(SessionEvent::TurnEnded);
                return;
            }
        };

        drive(
            stream,
            Vec::new(),
            self.task_controller,
            self.cancel_flag,
            self.progress_slot,
            self.policy,
            emit,
        )
        .await;

        if let Some(memory) = self.memory.filter(|m| m.extract) {
            let (failed, answer) = {
                let watch = watch.lock();
                (watch.failed, watch.final_text.clone())
            };
            if !failed {
                extract_memories(&extract_agent, &memory, &answer).await;
            }
        }
    }
}

/// Drive an open stream to its end through the session handler.
///
/// `queued_progress` is delivered ahead of the stream (tests only; in
/// production the tool sends progress while the provider is mid-response).
async fn drive<F: FnMut(SessionEvent)>(
    mut stream: crate::services::llm_service::ResponseStream,
    queued_progress: Vec<crate::tools::invoke_agent_tool::InvokeAgentProgress>,
    task_controller: AgentTaskController,
    cancel_flag: Arc<AtomicBool>,
    progress_slot: InvokeAgentProgressSlot,
    policy: TurnPolicy,
    emit: F,
) {
    let mut progress_rx = install_progress_channel(&progress_slot);
    if !queued_progress.is_empty() {
        let sender = progress_slot.lock().clone();
        if let Some(sender) = sender {
            for progress in queued_progress {
                let _ = sender.send(progress);
            }
        }
    }

    let mut handler = SessionStreamHandler::new(emit, task_controller, cancel_flag.clone(), policy);
    if let Err(e) = run_stream_loop(&mut stream, &mut progress_rx, &cancel_flag, &mut handler).await
    {
        // The handler never fails a chunk, so the loop only errors on paths
        // that already emitted `Error` and `TurnEnded`.
        tracing::warn!(error = ?e, "stream loop returned an error after the turn ended");
    }

    // Clear the progress slot sender so stale references don't accumulate.
    *progress_slot.lock() = None;
}

// ---------------------------------------------------------------------------
// Scripted turns (tests and the frontends' adapter characterizations)
// ---------------------------------------------------------------------------

#[cfg(any(test, feature = "test-support"))]
impl AgentSession {
    /// [`begin_turn`](Self::begin_turn) against a scripted stream instead of
    /// the provider: the same preparation, the same handler, the same
    /// events, with the network taken out.
    pub fn begin_scripted_turn<F: FnMut(SessionEvent)>(
        &mut self,
        input: TurnInput,
        scenario: crate::services::Scenario,
        emit: F,
    ) -> Result<impl Future<Output = ()> + use<F>> {
        let turn = self.prepare_turn(input, Arc::new(AtomicBool::new(false)))?;
        let stream = crate::services::scripted_stream(scenario.items, turn.cancel_flag.clone());
        Ok(drive(
            stream,
            scenario.progress,
            turn.task_controller,
            turn.cancel_flag,
            turn.progress_slot,
            turn.policy,
            emit,
        ))
    }
}

/// Run a scenario through the session handler alone — no conversation, no
/// agent — and return the events it produced. This is what the frontends'
/// adapter characterizations replay through `From<SessionEvent>`.
#[cfg(any(test, feature = "test-support"))]
pub async fn replay_scenario(
    scenario: crate::services::Scenario,
    policy: TurnPolicy,
) -> Vec<SessionEvent> {
    use std::cell::RefCell;
    use std::rc::Rc;

    let cancel_flag = Arc::new(AtomicBool::new(false));
    let stream = crate::services::scripted_stream(scenario.items, cancel_flag.clone());
    let progress_slot: InvokeAgentProgressSlot = Arc::new(parking_lot::Mutex::new(None));

    let events: Rc<RefCell<Vec<SessionEvent>>> = Rc::default();
    let sink = events.clone();
    drive(
        stream,
        scenario.progress,
        AgentTaskController::new(),
        cancel_flag,
        progress_slot,
        policy,
        move |event| sink.borrow_mut().push(event),
    )
    .await;

    Rc::try_unwrap(events)
        .expect("the handler was dropped with the drive future")
        .into_inner()
}

#[cfg(test)]
mod append_only_prefix;
#[cfg(test)]
mod background_turn;
#[cfg(test)]
mod failed_turn_history;
#[cfg(test)]
mod image_refusal;
#[cfg(test)]
mod spec_budget;
#[cfg(test)]
mod steer_turn;
#[cfg(test)]
mod tests;
