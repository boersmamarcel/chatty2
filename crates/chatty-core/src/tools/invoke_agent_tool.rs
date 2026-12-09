use parking_lot::Mutex;
use rig_agent::tool::{Tool, ToolContext, ToolExecutionError};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, info, warn};

use crate::models::clarification_store::{
    ClarificationAnswer, ClarifyingQuestion, PendingClarifications, request_clarification,
};
use crate::models::execution_approval_store::{
    ApprovalDetail, ApprovalKind, PendingApprovals, request_relayed_execution_approval,
};
use crate::models::message_types::ToolSource;
use crate::models::token_usage::TokenUsage;
use crate::models::write_approval_store::PendingWriteApprovals;
use crate::services::a2a_client::{
    A2aClarificationRequest, A2aClient, A2aStreamEvent, captured_from_status_metadata,
    trace_from_status_metadata, usage_from_status_metadata, usage_from_wire,
};
use crate::services::budget_stop::{
    BUDGET_EXHAUSTED, BUDGET_STOP_NOTE, budget_exhausted, find_budget_exhausted, partial_output,
};
use crate::services::handoff::{HandoffLedger, HandoffReport};
use crate::services::lazy_broker::LazyBroker;
use crate::services::research_notes::{self, NoteStore};
use crate::services::run_budget::RunBudget;
use crate::services::spend_gate::{CapExceeded, SpendGate};
use crate::services::worker_start::{STOP_NOTE, WorkerStartFailure};
use crate::settings::models::a2a_store::A2aAgentConfig;
use crate::tools::filesystem_write_tool::request_relayed_write_approval;
use chatty_fabric::CapturedConversation;
use chatty_fabric::wire::WireProgress;
use chatty_fabric::{
    AgentOrigin, Answer, ApprovalRequest, ApprovalVerdict, AskRequest, CallError, CallEvent,
    CallRequest, CallResult, InvokeAgentOutcome, InvokeAgentParams, Question, QuestionOrigin,
    Refusal, Remaining, Transport,
};

static NEXT_CALL: AtomicU64 = AtomicU64::new(1);

tokio::task_local! {
    /// The `invoke_agent` call the running task is part of.
    static CALL: u64;
}

/// The agent name the broker publishes for "a chatty agent in its own
/// process" (ADR-0011 C2).
///
/// Defined here rather than in the gateway because both ends need it and the
/// gateway cannot depend on this crate; the wiring that starts the broker
/// passes this constant to `LocalRunner::with_agent_name`, so the two cannot
/// drift.
pub const LOCAL_AGENT_NAME: &str = "local-agent";

/// Progress events emitted by the invoke_agent tool during streaming execution.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub enum InvokeAgentProgress {
    /// Agent invocation started.
    Started {
        agent_name: String,
        prompt: String,
        source: ToolSource,
    },
    /// A text chunk from the agent's response.
    Text(String),
    /// A line the agent reported about its own work — a tool call starting
    /// or finishing, as `progress_text_for_event` renders it — rather than
    /// part of its answer. Kept apart from [`Text`](Self::Text) so a worker
    /// that delegated can pass its callee's steps one level further up
    /// without passing up the callee's answer as well (BI-4, AGE-636).
    Step(String),
    /// Agent invocation finished.
    Finished {
        success: bool,
        result: Option<String>,
        /// What the agent spent, as reported on its terminal status: one
        /// line per agent in its subtree and model, each naming its model,
        /// with `delegated_to` the path to the agent that spent it —
        /// `"reviewer"`, `"reviewer/local-coder"` (AGE-415, AGE-682,
        /// AGE-665). The session folds them into
        /// the conversation's usage as delegated lines, so the leader's
        /// totals include what its workers spent. Empty when the agent
        /// reported nothing — a remote agent that does not say, or a task
        /// that never reached its terminal status.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        usage: Vec<TokenUsage>,
    },
    /// What a run nested under this delegation did, tagged and batched by
    /// the broker (TB-1). Only the root's delegations over its broker
    /// receive these; the session emits each as
    /// [`SessionEvent::SwarmEvent`](crate::session::SessionEvent::SwarmEvent),
    /// not as delegation progress.
    Swarm(chatty_fabric::SwarmEvent),
    /// The name the broker admitted this callee's connection under
    /// (`<spec>-<n>`), as soon as it is known — before any of its own
    /// steps, and well before [`Finished`](Self::Finished) (AGE-762). Two
    /// parallel calls to the same spec are indistinguishable until each
    /// carries this: without it, a swarm tree can only name both callees
    /// by the shared spec, so a stop by that name would hit both.
    Admitted(String),
    /// A run under this delegation is waiting on the human (TB-6, AGE-748):
    /// `agent` — the name the broker stamped on the request, never one the
    /// worker wrote — asked for an approval or put a question, which the
    /// broker delivered to this call under `id`. Lasts until
    /// [`Resumed`](Self::Resumed) names the same `id`.
    Waiting {
        id: String,
        agent: String,
        on: WaitingOn,
    },
    /// What [`Waiting`](Self::Waiting) named under `id` is over: answered,
    /// or withdrawn.
    Resumed { id: String },
    /// The callee's captured conversation (RC-0, AGE-649), sent just before
    /// [`Finished`](Self::Finished) when its terminal status carried one:
    /// what the full-run export nests under this delegation (AGE-859).
    Conversation(CapturedConversation),
    /// The call the events that follow belong to, until the next `Call`.
    /// Calls the model asked for in one response run side by side and share
    /// one stream of progress; without this, a step or an answer cannot be
    /// told from another call's.
    Call(u64),
    /// Liveness only (AGE-932): the model under this delegation — or, in a
    /// delegated worker's own turn, its own — is still producing output nothing renders (reasoning, a
    /// tool call's arguments), at most once per
    /// [`HEARTBEAT_INTERVAL`](crate::services::HEARTBEAT_INTERVAL). The
    /// stall watchdog counts it as activity; nothing else does. It is never
    /// a row, never text, never usage, and never in a captured
    /// conversation. On the fabric wire it is an empty
    /// [`WireProgress::Text`] (see [`WireProgress`]'s `From` impl).
    Heartbeat,
}

/// What a run is waiting on the human for (TB-6).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum WaitingOn {
    /// An execution or write approval (`human.approve`).
    Approval,
    /// An answer to its question (`human.ask`, `ask_user`).
    Answer,
}

/// A callee's progress as the broker sends it over a call.
impl From<WireProgress> for InvokeAgentProgress {
    fn from(progress: WireProgress) -> Self {
        match progress {
            WireProgress::Admitted(node) => Self::Admitted(node),
            WireProgress::Step(step) => Self::Step(step),
            // The broker never sends an empty answer chunk; an empty one is
            // a heartbeat (AGE-932). Encoded so the wire's schema, and so
            // its hash in `session.hello`, stays as it was.
            WireProgress::Text(text) if text.is_empty() => Self::Heartbeat,
            WireProgress::Text(text) => Self::Text(text),
        }
    }
}

/// Shared slot for sending progress events from the tool to the stream loop.
///
/// The stream loop installs a fresh sender before each LLM stream. The tool
/// holds a reference to the slot and sends progress events through it.
pub type InvokeAgentProgressSlot = Arc<Mutex<Option<UnboundedSender<InvokeAgentProgress>>>>;

/// Arguments for the invoke_agent tool
#[derive(Deserialize, Serialize)]
pub struct InvokeAgentArgs {
    /// Name of the agent to invoke (must match a known remote or local agent).
    pub agent: String,
    /// The prompt or task to send to the agent.
    pub prompt: String,
    /// Ask the worker for its compacted tool-call trace alongside its
    /// response (AGE-467). Off by default: the parent's context must not
    /// grow unless it asks for this.
    #[serde(default)]
    pub include_trace: bool,
    /// Keep the agent's conversation under this name (RC-3): a name not
    /// used before starts a fresh agent and saves its conversation; the
    /// same name again continues it, in a fresh process on the same
    /// worktree. Absent for a plain call, which keeps nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    /// Which of the caller's input files the agent may read, by the names
    /// they have under `inputs/` (AGE-1653): absent shares them all, `[]`
    /// none. Local agents only; the host applies it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<String>>,
    /// The model the agent should run on (ADR-0123): a tier (`opus`,
    /// `sonnet`, `haiku`) or an exact model id the host offers. Absent keeps
    /// the agent's own model. The host checks it against what it offers and
    /// the run's limits, and an agent whose spec pins its model ignores it.
    /// Local agents only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// The model tiers `invoke_agent` takes by name (ADR-0123).
pub const MODEL_TIERS: &[&str] = &["opus", "sonnet", "haiku"];

/// `model` as `invoke_agent` accepts it: a tier, lower-cased, or an exact
/// model id of plain characters. `Err` says what is accepted.
pub fn requested_model(model: &str) -> Result<String, String> {
    let model = model.trim();
    let lower = model.to_ascii_lowercase();
    if MODEL_TIERS.contains(&lower.as_str()) {
        return Ok(lower);
    }
    let plain = !model.is_empty()
        && model.len() <= 128
        && model
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._:/".contains(&b));
    if plain && model.bytes().any(|b| b == b'-' || b == b'/') {
        return Ok(model.to_string());
    }
    Err(format!(
        "`model` is a tier ({}) or an exact model id such as `claude-sonnet-5-5`; got `{model}`",
        MODEL_TIERS.join(", ")
    ))
}

/// Output from the invoke_agent tool
#[derive(Debug, Serialize)]
pub struct InvokeAgentOutput {
    /// The agent's response text.
    pub response: String,
    /// Name of the agent that was invoked.
    pub agent: String,
    /// Whether the invocation completed successfully.
    pub success: bool,
    /// The worker's compacted tool-call trace (AGE-467), present only when
    /// `include_trace` was set and the worker's terminal status carried one.
    /// Absent from the JSON the model sees otherwise, so a plain delegation
    /// costs no more context than it did before this field existed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace: Option<String>,
    /// The worker's captured conversation (RC-0, AGE-649), when its terminal
    /// status carried one. It reaches the session as
    /// [`InvokeAgentProgress::Conversation`], for the export (AGE-859);
    /// never in the JSON the model sees.
    #[serde(skip)]
    pub conversation: Option<CapturedConversation>,
    /// The worker's typed handoff (TD-2, AGE-693): the JSON its final
    /// answer carried, already checked against its role's schema. Present
    /// only when the team names a schema for that role; absent from the JSON
    /// the model sees otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handoff: Option<serde_json::Value>,
    /// The reference to a note the host kept in the workspace instead of
    /// returning it (AGE-1295, [`NoteStore`]): the file, the sub-question,
    /// the claim count, the URLs and the open questions. `handoff` is then
    /// absent. Absent from the JSON for every other result.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<serde_json::Value>,
    /// Messages that were waiting for this agent when the result came back
    /// (tree messages, TM-2), oldest first, each wrapped as untrusted data
    /// (`<message from="…" untrusted="true">…</message>`). This result is
    /// where they are delivered, once; they grant nothing. Absent from the
    /// JSON when there are none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub messages: Vec<String>,
    /// What the callee spent, the same lines [`InvokeAgentProgress::Finished`]
    /// carries: for a caller that totals a fan-out itself (`best_of`,
    /// AGE-853). Never in the JSON the model sees.
    #[serde(skip)]
    pub usage: Vec<TokenUsage>,
    /// The handle the agent's conversation is saved under (RC-3): the name
    /// to pass as `handle` to continue it. Absent for a plain call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    /// How many commits the resumed handle's worktree was behind its base
    /// branch when this task started (RC-3). Absent unless the call resumed
    /// a handle with a worktree of its own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub behind_by: Option<u64>,
}

/// Error type for invoke_agent tool
#[derive(Debug, thiserror::Error)]
pub enum InvokeAgentError {
    #[error("Agent not found: {0}")]
    NotFound(String),
    #[error("Agent disabled: {0}")]
    Disabled(String),
    #[error("Invocation failed: {0}")]
    InvocationFailed(String),
    /// The tenant's monthly cap is spent, so no delegation was started
    /// (AGE-416). The text is the [`CapExceeded`] display —
    /// `cap_exceeded: month-to-date $X.XX >= cap $Y.YY; no delegation
    /// started` — and the payload carries the same three fields hive's
    /// `402` body does.
    #[error(transparent)]
    CapExceeded(CapExceeded),
    /// The worker's handoff failed its role's schema twice: once, and again
    /// after the one follow-up turn that listed the errors (TD-2, AGE-693).
    /// The model sees `Error: invoke_agent: handoff_invalid: <role>: …`.
    /// `messages` are the caller's tree messages this failed result still
    /// delivers (TM-2), listed after the errors.
    #[error("handoff_invalid: {role}: {}{}", errors.join("; "), delivered_after_error(messages))]
    HandoffInvalid {
        role: String,
        errors: Vec<String>,
        messages: Vec<String>,
    },
    /// The broker refused the delegation before anything was spawned: the
    /// specs do not allow it, it would close a cycle, or it is too deep
    /// (PL-S2). The text is the [`Refusal`] display — `cycle: root → a → a`,
    /// `too_deep: depth 5 > max 4`, `not_listed: a may not call b`.
    #[error(transparent)]
    Refused(Refusal),
    /// The user stopped the callee and everything it started (TB-7,
    /// AGE-749). The model sees `cancelled_by_user: …` and carries on
    /// without it; `messages` are the caller's tree messages the result
    /// still delivers (TM-2).
    #[error(
        "cancelled_by_user: the user stopped '{agent}' and everything it started; carry on without its result{}",
        delivered_after_error(messages)
    )]
    CancelledByUser {
        agent: String,
        messages: Vec<String>,
    },
    /// The callee's worker — or one under it — never started: its
    /// worktree, its process or its hello failed (AGE-822). Terminal: the
    /// model sees the typed failure and [`STOP_NOTE`], and
    /// [`StopOnWorkerStartFailure`](crate::services::worker_start::StopOnWorkerStartFailure)
    /// ends its run on it.
    #[error(
        "{}\n\n{STOP_NOTE}",
        chatty_fabric::worker_start_failed(&.0.agent, &.0.reason)
    )]
    WorkerStartFailed(WorkerStartFailure),
    /// The budget is spent (AGE-903): the callee's model endpoint refused a
    /// call (`402 budget_exceeded`/`cap_exceeded`), something under it
    /// did, or this run already stopped on one. Terminal: the model sees
    /// `budget_exhausted: <headline>`, [`BUDGET_STOP_NOTE`] and what the
    /// callee had streamed before it stopped, and
    /// [`StopOnBudgetExhausted`](crate::services::budget_stop::StopOnBudgetExhausted)
    /// ends its run without another model call.
    #[error(
        "{}\n\n{BUDGET_STOP_NOTE}{}{}",
        budget_exhausted(headline),
        partial_output(agent, partial),
        delivered_after_error(messages)
    )]
    BudgetExhausted {
        agent: String,
        headline: String,
        /// What the callee streamed as its answer before it stopped.
        partial: String,
        messages: Vec<String>,
    },
}

/// The line a delegation the user stopped finishes with, in its
/// [`InvokeAgentProgress::Finished`] result: what tells a transcript the
/// callee was stopped rather than failed (TB-7, AGE-749).
pub const STOPPED_BY_USER: &str = "\u{23f9}\u{fe0f} cancelled_by_user: stopped by the user";

/// The tree messages a failed delegation still delivers (TM-2), as the
/// tail of its error text; empty when there are none.
fn delivered_after_error(messages: &[String]) -> String {
    if messages.is_empty() {
        String::new()
    } else {
        format!("\n\nmessages:\n{}", messages.join("\n"))
    }
}

/// Tool that invokes a named agent with a prompt: a remote A2A agent, or one of
/// the agent specs the broker serves (PL-U5 — one kind of local agent; a WASM
/// plugin is a tool inside one, never an agent).
///
/// Remote agents are called via `A2aClient::send_message_stream()` for real-time progress.
/// Local specs are reached through the broker, over the fabric or its A2A endpoint.
#[derive(Clone)]
pub struct InvokeAgentTool {
    /// Snapshot of configured remote A2A agents taken at construction time.
    remote_agents: Vec<A2aAgentConfig>,
    client: A2aClient,
    /// Shared slot for sending progress events to the UI stream loop.
    progress_slot: InvokeAgentProgressSlot,
    /// The call whose events the slot's channel last carried.
    marked_call: Arc<AtomicU64>,
    /// Names of the broker's local-worker agents, when any are published
    /// (ADR-0011 C2): the roster's specs (C10, PL-U5). Resolved after remote
    /// agents.
    local_agents: Vec<String>,
    /// Whether to say something before handing a prompt to an agent outside
    /// this user's fleet (ADR-0011 C5).
    warn_outside_fleet: bool,
    /// This agent's own clarification store: where a question the broker
    /// delivers to a root call (EN-2b), or one a third-party A2A peer asks a
    /// caller with no broker to ask through, is asked. `None` means nobody
    /// here can answer, and a question ends the delegation.
    ///
    /// Escalating to a human is the only policy (ADR-0011 C7). Whether a
    /// leader may instead answer for its worker is an open question on the
    /// ADR; nothing selects such a policy today.
    clarifications: Option<PendingClarifications>,
    /// This agent's own execution and write approval stores: where an
    /// approval the broker forwards to the root is raised (EN-2a). Only a
    /// root call is ever forwarded one. `None` means nobody here can
    /// approve, and the request is denied.
    approvals: Option<RelayedApprovals>,
    /// The hosted per-user spend cap (AGE-416 / ADR-0010), asked before any
    /// delegation starts. `None` — the desktop, chatty-tui, any leader
    /// without a cap — means no check at all.
    spend_gate: Option<Arc<dyn SpendGate>>,
    /// What this run has left to hand its callees (DP-3). Every call over
    /// the fabric says it, so the broker narrows the callee's budget with
    /// it; a call that goes around the broker is refused here once a limit
    /// is spent. A delegation's usage lines are recorded on it as it ends.
    /// `None` — a host that tracks no budget — says nothing and refuses
    /// nothing.
    run_budget: Option<RunBudget>,
    /// A broker that has not necessarily started yet (BI-2, AGE-634): the
    /// production desktop/chatty-tui wiring hands this in, and the first
    /// local delegation actually starts it.
    lazy_broker: Option<Arc<dyn LazyBroker>>,
    /// The fabric this agent reaches its local roles through (ADR-0020,
    /// BI-4): a worker's broker-made connection, or the root's direct
    /// handle into its own broker. When one is present, a local role is
    /// never reached over loopback HTTP; remote agents still go through
    /// `A2aClient`.
    transport: Option<Arc<dyn Transport>>,
    /// The root conversation this agent runs in (RC-4): a root's calls name
    /// it to its broker, whose resumable handles are kept per conversation.
    /// `None` — a worker, whose broker knows its conversation, or a host
    /// with one conversation — names none.
    conversation: Option<chatty_fabric::ConversationScope>,
    /// Where this leader records its roles' handoffs (TD-2, AGE-693): the
    /// invalid count per role and read-rule misreads. Only a `--team`
    /// leader whose team names `handoffs` has one.
    handoff_ledger: Option<HandoffLedger>,
    /// Where a lead whose `[swarm.rounds]` names `notes` keeps its
    /// researchers' notes (AGE-1295). `None` for every other agent, whose
    /// results are untouched.
    note_store: Option<NoteStore>,
    /// The headline of the budget stop this run hit, once a delegation
    /// came back with one (AGE-903): every later call is refused, and the
    /// calls still running hang up. Shared by the clones of this tool —
    /// the calls rig runs side by side — and cleared when a run starts.
    budget_stop: Arc<tokio::sync::watch::Sender<Option<String>>>,
    /// The calling agent's plan, told of every delegation so a
    /// coordinator's `verify_completion` knows it delegated (AGE-2179).
    task_controller: Option<crate::services::AgentTaskController>,
}

impl InvokeAgentTool {
    pub fn new(remote_agents: Vec<A2aAgentConfig>) -> Self {
        Self {
            remote_agents,
            client: A2aClient::for_delegation(),
            progress_slot: Arc::new(Mutex::new(None)),
            marked_call: Arc::new(AtomicU64::new(0)),
            local_agents: Vec::new(),
            warn_outside_fleet: false,
            clarifications: None,
            approvals: None,
            spend_gate: None,
            run_budget: None,
            lazy_broker: None,
            transport: None,
            conversation: None,
            handoff_ledger: None,
            note_store: None,
            budget_stop: Arc::new(tokio::sync::watch::Sender::new(None)),
            task_controller: None,
        }
    }

    /// Tell `controller` of every delegation this tool starts (AGE-2179).
    pub fn with_task_controller(
        mut self,
        controller: crate::services::AgentTaskController,
    ) -> Self {
        self.task_controller = Some(controller);
        self
    }

    /// A worker is about to be asked to start: the agent resolved and every
    /// gate let the call through (AGE-2179).
    fn note_delegation(&self) {
        if let Some(controller) = self.task_controller.as_ref() {
            controller.note_delegation();
        }
    }

    /// Forget a budget stop: a new run starts (AGE-903).
    pub fn clear_budget_stop(&self) {
        self.budget_stop.send_replace(None);
    }

    /// Stop this run's delegations on a spent budget: the ones still
    /// running hang up, later ones are refused (AGE-903). The channel also
    /// carries `best_of`'s `best_of_failed:` stop (AGE-1132). The first
    /// headline stands.
    pub(crate) fn stop_on_budget(&self, headline: &str) {
        self.budget_stop.send_if_modified(|stop| {
            if stop.is_some() {
                return false;
            }
            *stop = Some(headline.to_string());
            true
        });
    }

    /// The headline this run's delegations were stopped with, if any.
    #[cfg(test)]
    pub(crate) fn stop_headline(&self) -> Option<String> {
        self.budget_stop.borrow().clone()
    }

    /// Resolves with the headline once this run stops on a spent budget.
    async fn budget_stopped(&self) -> String {
        let mut stop = self.budget_stop.subscribe();
        let stopped = stop
            .wait_for(Option::is_some)
            .await
            .map(|headline| headline.clone().unwrap_or_default());
        match stopped {
            Ok(headline) => headline,
            // The sender lives as long as this tool: never reached.
            Err(_) => std::future::pending().await,
        }
    }

    /// Record every delegation's handoff in `ledger` (TD-2, AGE-693).
    pub fn with_handoff_ledger(mut self, ledger: HandoffLedger) -> Self {
        self.handoff_ledger = Some(ledger);
        self
    }

    /// Keep `store.agent()`'s notes in the workspace and offer them to the
    /// other callees (AGE-1295).
    pub fn with_note_store(mut self, store: NoteStore) -> Self {
        self.note_store = Some(store);
        self
    }

    /// Reach local roles through `transport` instead of the gateway's
    /// loopback HTTP (ADR-0020, BI-4): a worker's broker-made connection.
    pub fn with_transport(mut self, transport: Arc<dyn Transport>) -> Self {
        self.transport = Some(transport);
        self
    }

    /// Name `scope` as this root's conversation to its broker (RC-4): its
    /// resumable handles are this conversation's alone.
    pub fn with_conversation(mut self, scope: chatty_fabric::ConversationScope) -> Self {
        self.conversation = Some(scope);
        self
    }

    /// `transport` as this agent's conversation's root, when it names one
    /// and the transport is a root's (RC-4).
    fn in_conversation(&self, transport: Arc<dyn Transport>) -> Arc<dyn Transport> {
        self.conversation
            .as_ref()
            .and_then(|scope| transport.for_conversation(scope))
            .unwrap_or(transport)
    }

    /// The fabric local roles are reached through: the one this tool was
    /// given, else the lazy broker's direct handle (starting it), else
    /// none — a local role is then unreachable, there is no fallback.
    ///
    /// `Err` is a broker that is configured but failed to start: its reason
    /// goes to the user, not only to the log (AGE-759).
    async fn fabric_transport(&self, agent: &str) -> Result<Arc<dyn Transport>, InvokeAgentError> {
        if let Some(transport) = &self.transport {
            return Ok(self.in_conversation(transport.clone()));
        }
        let no_broker = || {
            InvokeAgentError::InvocationFailed(format!(
                "Agent '{agent}' needs a broker connection, which is not available here."
            ))
        };
        let broker = self.lazy_broker.as_ref().ok_or_else(no_broker)?;
        match broker.transport().await {
            Ok(transport) => transport
                .map(|transport| self.in_conversation(transport))
                .ok_or_else(no_broker),
            Err(error) => {
                warn!(%error, "Failed to start the broker for a delegation");
                Err(InvokeAgentError::InvocationFailed(format!(
                    "Agent '{agent}' needs a broker connection, but the broker failed to start: {error:#}"
                )))
            }
        }
    }

    /// Start the broker itself on first use instead of expecting it
    /// already running (BI-2, AGE-634).
    pub fn with_lazy_broker(mut self, broker: Arc<dyn LazyBroker>) -> Self {
        self.lazy_broker = Some(broker);
        self
    }

    /// Re-ask a delegated agent's questions on this agent's own `ask_user`
    /// surface (AGE-306). The same store the agent's `AskUserTool` holds,
    /// so a question from below is indistinguishable, to whoever answers,
    /// from one this agent asked itself.
    pub fn with_clarifications(mut self, pending: PendingClarifications) -> Self {
        self.clarifications = Some(pending);
        self
    }

    /// Raise the approvals the broker forwards to the root (EN-2a) on this
    /// agent's own approval stores — the ones its own tools hold, so they
    /// reach the human's approval card like any other. A worker is never
    /// forwarded one, so on a worker these stores are never asked.
    pub fn with_approvals(
        mut self,
        execution: PendingApprovals,
        write: PendingWriteApprovals,
    ) -> Self {
        self.approvals = Some(RelayedApprovals { execution, write });
        self
    }

    /// Offer the broker's local-worker agents (ADR-0011 C2), each of which
    /// spawns a chatty child per task — the roster's specs, `local-agent`
    /// first (C10, PL-U5). Only meaningful when the gateway is running,
    /// since that is what serves them.
    pub fn with_local_agents<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.local_agents = names.into_iter().map(Into::into).collect();
        self
    }

    /// Ask `gate` before every delegation (AGE-416): month-to-date against
    /// the tenant's cap, nothing more. A refusal fails the call with
    /// [`InvokeAgentError::CapExceeded`] before any HTTP call is made, so no
    /// worker is spawned and no participant registers. A delegation that is
    /// already running is never touched.
    pub fn with_spend_gate(mut self, gate: Arc<dyn SpendGate>) -> Self {
        self.spend_gate = Some(gate);
        self
    }

    /// Hand callees what this run has left, and record what they spent
    /// (DP-3).
    pub fn with_run_budget(mut self, budget: RunBudget) -> Self {
        self.run_budget = Some(budget);
        self
    }

    /// What this run has left now; unlimited without a budget.
    fn remaining(&self) -> Remaining {
        self.run_budget
            .as_ref()
            .map(RunBudget::remaining)
            .unwrap_or_default()
    }

    /// Refuse a delegation that goes around the broker when this run's
    /// budget is spent, as the broker refuses one over the fabric.
    fn check_budget(&self, agent: &str) -> Result<(), InvokeAgentError> {
        self.remaining().check().map_err(|refusal| {
            warn!(agent = %agent, %refusal, "Refusing to delegate: the run's budget is spent");
            // A spent dollar budget stops the run (AGE-903, DP-3 parity).
            if let Refusal::BudgetSpent { what } = &refusal
                && what == "usd"
                && let Some(headline) = find_budget_exhausted(&refusal.to_string())
            {
                self.stop_on_budget(&headline);
            }
            self.send_progress(InvokeAgentProgress::Finished {
                success: false,
                result: Some(format!("\u{26a0}\u{fe0f} {refusal}")),
                usage: Vec::new(),
            });
            InvokeAgentError::Refused(refusal)
        })
    }

    /// Warn before handing a prompt to an agent outside this user's fleet
    /// (ADR-0011 C5), from `execution_settings.warn_on_external_agent`.
    ///
    /// What the warning *does* is deliberately nothing but say so. Refusing,
    /// or remembering an answer, is a trust policy nobody has chosen yet; this
    /// is where it will attach.
    pub fn with_external_agent_warning(mut self, warn: bool) -> Self {
        self.warn_outside_fleet = warn;
        self
    }

    /// Say that a prompt is about to leave this user's machines.
    ///
    /// Goes to the progress channel rather than the log, because the person
    /// who needs to know is the user watching the turn.
    fn warn_if_outside_the_fleet(&self, agent: &str, origin: AgentOrigin, url: &str) {
        if !self.warn_outside_fleet || origin.is_own_fleet() {
            return;
        }
        warn!(
            agent = %agent,
            %origin,
            url = %url,
            "Handing a prompt to an agent outside this user's fleet"
        );
        self.send_progress(InvokeAgentProgress::Text(format!(
            "\u{26a0} '{agent}' runs at {url}, outside your fleet ({origin}):              the prompt and anything quoted in it leave this machine."
        )));
    }

    /// Returns a clone of the progress slot for the stream loop to install a sender.
    pub fn progress_slot(&self) -> InvokeAgentProgressSlot {
        self.progress_slot.clone()
    }

    /// Send a progress event through the slot (if a sender is installed).
    ///
    /// Under the slot's lock, a call's first event after another call's is
    /// preceded by [`InvokeAgentProgress::Call`], so a stream of interleaved
    /// calls reads as runs each headed by its call.
    fn send_progress(&self, event: InvokeAgentProgress) {
        let guard = self.progress_slot.lock();
        if let Some(tx) = guard.as_ref() {
            if let Ok(call) = CALL.try_with(|call| *call)
                && self.marked_call.swap(call, Ordering::Relaxed) != call
            {
                let _ = tx.send(InvokeAgentProgress::Call(call));
            }
            let _ = tx.send(event);
        }
    }
}

impl Tool for InvokeAgentTool {
    const NAME: &'static str = "invoke_agent";
    type Error = InvokeAgentError;
    type Args = InvokeAgentArgs;
    type Output = InvokeAgentOutput;

    fn description(&self) -> String {
        "Invoke a named agent (remote A2A or local WASM module) with a prompt \
                          and return its response. Use `list_agents` first to discover available \
                          agents. Remote A2A agents are called over HTTP. Local module agents are \
                          called via the protocol gateway. The agent runs autonomously and returns \
                          its final response."
            .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "agent": {
                    "type": "string",
                    "description": "The name of the agent to invoke. Must match a name from \
                                   `list_agents` output (e.g. \"benford-agent\")."
                },
                "prompt": {
                    "type": "string",
                    "description": "The prompt or task to send to the agent."
                },
                "include_trace": {
                    "type": "boolean",
                    "description": "Return the worker's compacted tool trace (calls, inputs, \
                                   outputs) alongside its response. Off by default; costs \
                                   context. Use only when you must judge *how* the worker \
                                   reached its answer, e.g. to compare several workers' \
                                   derivations."
                },
                "handle": {
                    "type": "string",
                    "description": "Optional. A name to keep this agent's conversation under. \
                                   A new name starts the agent fresh and saves its \
                                   conversation; the same name again continues that \
                                   conversation, on the same worktree. Local agents only."
                },
                "files": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Names of your input files the sub-agent may read; omit to \
                                   share all."
                },
                "model": {
                    "type": "string",
                    "description": "The model the sub-agent runs on: opus, sonnet, haiku, or an \
                                   exact model id. Omit to keep its own. Choose by the task: \
                                   follow the issue's recommendation (a model: label or a line in \
                                   the task) unless you have a reason not to, and weigh the size \
                                   and risk of the change, what an earlier attempt found, and the \
                                   budget left. The host may lower it within the run's limits."
                }
            },
            "required": ["agent", "prompt"]
        })
    }

    /// Keep the real failure text in front of the user and the model:
    /// rig's default `map_error` redacts it to "the tool failed" (AGE-187).
    fn map_error(&self, error: Self::Error) -> ToolExecutionError {
        // A worker that never started is not the model's to retry (AGE-822).
        // Nor is a spent budget (AGE-903).
        let code = match &error {
            InvokeAgentError::WorkerStartFailed(_) => Some(chatty_fabric::WORKER_START_FAILED),
            InvokeAgentError::BudgetExhausted { .. } => Some(BUDGET_EXHAUSTED),
            _ => None,
        };
        let mapped = crate::tools::map_tool_error(Self::NAME, error);
        match code {
            Some(code) => mapped.with_retryable(false).with_code(code),
            None => mapped,
        }
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        args: Self::Args,
    ) -> Result<Self::Output, Self::Error> {
        // Calls that run side by side share one progress channel: every
        // event a call sends is announced with the call it belongs to.
        let call = NEXT_CALL.fetch_add(1, Ordering::Relaxed);
        CALL.scope(call, self.run(args)).await
    }
}

impl InvokeAgentTool {
    async fn run(&self, args: InvokeAgentArgs) -> Result<InvokeAgentOutput, InvokeAgentError> {
        let agent_name = args.agent.trim().to_string();
        let mut prompt = args.prompt.trim().to_string();
        // An empty handle is no handle: a plain call.
        let handle = args
            .handle
            .as_deref()
            .map(str::trim)
            .filter(|handle| !handle.is_empty())
            .map(str::to_string);

        if agent_name.is_empty() {
            return Err(InvokeAgentError::NotFound(
                "Agent name cannot be empty".to_string(),
            ));
        }
        if prompt.is_empty() {
            return Err(InvokeAgentError::InvocationFailed(
                "Prompt cannot be empty".to_string(),
            ));
        }
        // The model the caller chose (ADR-0123), checked before anything starts.
        let model = match args
            .model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
        {
            Some(model) => {
                Some(requested_model(model).map_err(InvokeAgentError::InvocationFailed)?)
            }
            None => None,
        };
        // A lead that keeps its notes in the workspace offers every note
        // file to its other callees (AGE-1295).
        if let Some(store) = self.note_store.as_ref() {
            prompt = store.offer(&agent_name, prompt);
        }

        // The run already stopped on a spent budget (AGE-903): nothing new
        // starts.
        let stopped = self.budget_stop.borrow().clone();
        if let Some(headline) = stopped {
            info!(agent = %agent_name, "Refusing to delegate: this run's budget is spent");
            return Err(InvokeAgentError::BudgetExhausted {
                agent: agent_name,
                headline,
                partial: String::new(),
                messages: Vec::new(),
            });
        }

        // 0. The tenant's cap (AGE-416), ahead of resolving the agent: a
        //    leader over its cap starts nothing, so nothing below — the
        //    `Started` progress event, the `message/stream` call that makes
        //    the broker spawn a worker — happens. Without a gate this is a
        //    no-op and the call is exactly what it was.
        if let Some(gate) = self.spend_gate.as_ref()
            && let Err(refused) = gate.check().await
        {
            warn!(
                agent = %agent_name,
                month_to_date_usd = refused.month_to_date_usd,
                cap_usd = refused.cap_usd,
                "Refusing to delegate: the spend cap is exceeded"
            );
            // A spent cap stops the run like a refused model call (AGE-903).
            if let Some(headline) = find_budget_exhausted(&refused.to_string()) {
                self.stop_on_budget(&headline);
            }
            return Err(InvokeAgentError::CapExceeded(refused));
        }

        // 1. A local spec (PL-D4: outranks a remote).: a spec, run as a chatty child in its
        //    own process. Reached only over the fabric connection (ADR-0020,
        //    BI-7): there is no loopback-HTTP fallback any more, because
        //    that route now refuses every role (`loopback_refuses_roles`).
        if let Some(local) = self
            .local_agents
            .iter()
            .map(String::as_str)
            .find(|local| *local == agent_name)
        {
            let transport = self.fabric_transport(local).await?;
            // The broker checks what is left against the chain and
            // refuses a spent budget itself, with an edge-log row.
            info!(agent = %local, "Delegating to a local worker over the fabric");
            self.note_delegation();
            self.send_progress(InvokeAgentProgress::Started {
                agent_name: local.to_string(),
                prompt: prompt.clone(),
                source: ToolSource::Local,
            });
            return self
                .call_over_fabric(
                    transport.as_ref(),
                    local,
                    &prompt,
                    args.include_trace,
                    handle,
                    args.files,
                    model,
                )
                .await;
        }

        // 2. A configured remote A2A agent.
        if let Some(config) = self.remote_agents.iter().find(|a| a.name == agent_name) {
            // The broker keeps handles (RC-3); a remote has its own state.
            if let Some(handle) = handle {
                return Err(InvokeAgentError::InvocationFailed(format!(
                    "'{agent_name}' is a remote agent; handle '{handle}' can only keep a \
                     local agent's conversation. Call it without `handle`."
                )));
            }
            // A remote agent runs on its own model (ADR-0123).
            if args.model.is_some() {
                return Err(InvokeAgentError::InvocationFailed(format!(
                    "'{agent_name}' is a remote agent; `model` can only choose a local \
                     agent's model. Call it without `model`."
                )));
            }
            // A remote agent reads none of the caller's input files.
            if args.files.is_some() {
                return Err(InvokeAgentError::InvocationFailed(format!(
                    "'{agent_name}' is a remote agent; `files` can only narrow a local \
                     agent's input files. Call it without `files`."
                )));
            }
            if !config.enabled {
                return Err(InvokeAgentError::Disabled(format!(
                    "Remote agent '{}' is disabled. Enable it in Settings → A2A Agents.",
                    agent_name
                )));
            }

            self.check_budget(&agent_name)?;
            info!(agent = %agent_name, url = %config.url, "Invoking remote A2A agent");
            self.warn_if_outside_the_fleet(&agent_name, AgentOrigin::RemoteConfigured, &config.url);
            self.note_delegation();
            self.send_progress(InvokeAgentProgress::Started {
                agent_name: agent_name.clone(),
                prompt: prompt.clone(),
                source: ToolSource::ExternalService {
                    name: agent_name.clone(),
                },
            });
            return self
                .call_streaming(config, &prompt, args.include_trace)
                .await;
        }

        // 3. Not found
        let available: Vec<String> = self
            .remote_agents
            .iter()
            .map(|a| a.name.clone())
            .chain(self.local_agents.iter().cloned())
            .collect();

        // `list_agents` also lists running nodes (`<spec>-<n>`). Routing to
        // one specific node needs broker work that does not exist yet, so say
        // so instead of a bare "No agent named".
        let node_hint = agent_name
            .rsplit_once('-')
            .filter(|(spec, n)| {
                !n.is_empty()
                    && n.chars().all(|c| c.is_ascii_digit())
                    && self.local_agents.iter().any(|local| local == spec)
            })
            .map(|(spec, _)| {
                format!(
                    " '{agent_name}' looks like a running node of '{spec}'; invoke_agent \
                     cannot address one node, call '{spec}' instead."
                )
            })
            .unwrap_or_default();

        Err(InvokeAgentError::NotFound(format!(
            "No agent named '{}'.{} Available agents: {}",
            agent_name,
            node_hint,
            if available.is_empty() {
                "none".to_string()
            } else {
                available.join(", ")
            }
        )))
    }
}

impl InvokeAgentTool {
    /// Call an agent via streaming A2A protocol, forwarding progress events.
    async fn call_streaming(
        &self,
        config: &A2aAgentConfig,
        prompt: &str,
        include_trace: bool,
    ) -> Result<InvokeAgentOutput, InvokeAgentError> {
        use futures::StreamExt;

        let mut stream = self
            .client
            .send_message_stream(config, prompt)
            .await
            .map_err(|e| {
                let err_text = format!("⚠️ Failed to invoke agent '{}': {}", config.name, e);
                self.send_progress(InvokeAgentProgress::Finished {
                    success: false,
                    result: Some(err_text),
                    usage: Vec::new(),
                });
                InvokeAgentError::InvocationFailed(format!(
                    "Failed to invoke agent '{}': {}",
                    config.name, e
                ))
            })?;

        let mut response = String::new();
        let mut success = true;
        let mut error_msg = None;
        let mut saw_terminal = false;
        let mut usage = Vec::new();
        let mut trace = None;
        let mut conversation = None;
        let mut handoff = HandoffReport::default();

        while let Some(event) = stream.next().await {
            match event {
                Ok(A2aStreamEvent::StatusUpdate {
                    task_id,
                    state,
                    message,
                    metadata,
                    ..
                }) => {
                    // The worker's spend rides on its terminal status; a
                    // failed task spent its tokens too (AGE-415).
                    let reported = usage_from_status_metadata(metadata.as_ref());
                    if !reported.is_empty() {
                        usage = reported
                            .into_iter()
                            .map(|line| line.delegated_by(&config.name))
                            .collect();
                    }
                    if state == "failed" || state == "completed" {
                        saw_terminal = true;
                        // The handoff rides the terminal status either way
                        // (TD-2, AGE-693).
                        handoff = HandoffReport::from_status_metadata(metadata.as_ref());
                    }
                    if state == "failed" {
                        success = false;
                        error_msg = message.clone();
                    } else if state == "working"
                        && let Some(ref msg) = message
                    {
                        self.send_progress(InvokeAgentProgress::Step(msg.clone()));
                    } else if state == "input-required"
                        && let Some(request) =
                            A2aClarificationRequest::from_status_metadata(metadata.as_ref())
                        && let Err(e) = self.answer_input_required(config, &task_id, request).await
                    {
                        // Dropping the stream on the way out cancels the
                        // parked task, which reaps the worker.
                        success = false;
                        error_msg = Some(e);
                        break;
                    } else if state == "completed" && include_trace {
                        // The worker's trace rides the same terminal
                        // status as its usage (AGE-467); a failed task
                        // never reaches this branch, so it never
                        // returns one.
                        trace = trace_from_status_metadata(metadata.as_ref());
                    }
                    // The worker's captured conversation rides its terminal
                    // status (RC-0, AGE-649), failed or not: capture is a
                    // broker-side decision this call has no argument for.
                    if conversation.is_none() {
                        conversation = captured_from_status_metadata(metadata.as_ref());
                    }
                    // An "input-required" without a request is an approval
                    // the worker is waiting on, which the worker settles
                    // itself; nothing to do here.
                }
                Ok(A2aStreamEvent::ArtifactUpdate { text, .. }) => {
                    if !text.is_empty() {
                        self.send_progress(InvokeAgentProgress::Text(text.clone()));
                        response.push_str(&text);
                    }
                }
                Err(e) => {
                    warn!(agent = %config.name, error = %e, "Stream error");
                    success = false;
                    error_msg = Some(e.to_string());
                    break;
                }
            }
        }

        if !saw_terminal && success {
            success = false;
            error_msg = Some("stream ended before the task finished".into());
        }

        self.finish(
            &config.name,
            response,
            success,
            error_msg,
            usage,
            trace,
            conversation,
            handoff,
            Vec::new(),
        )
    }

    /// Delegate to local role `agent` over `transport` (ADR-0020, BI-4):
    /// the same progress, answer and failures as the A2A path, from the
    /// broker's call frames instead of an SSE stream.
    #[allow(clippy::too_many_arguments)]
    async fn call_over_fabric(
        &self,
        transport: &dyn Transport,
        agent: &str,
        prompt: &str,
        include_trace: bool,
        handle: Option<String>,
        files: Option<Vec<String>>,
        model: Option<String>,
    ) -> Result<InvokeAgentOutput, InvokeAgentError> {
        use futures::StreamExt;

        let request = CallRequest::InvokeAgent(InvokeAgentParams {
            agent: agent.to_string(),
            prompt: prompt.to_string(),
            handle,
            include_trace,
            spawn_context: None,
            remaining: self.remaining(),
            run: None,
            files,
            model,
        });
        let mut stream = transport.call(request).await.map_err(|e| {
            let err_text = format!("\u{26a0}\u{fe0f} Failed to invoke agent '{agent}': {e}");
            self.send_progress(InvokeAgentProgress::Finished {
                success: false,
                result: Some(err_text),
                usage: Vec::new(),
            });
            InvokeAgentError::InvocationFailed(format!("Failed to invoke agent '{agent}': {e}"))
        })?;

        let mut outcome = None;
        let mut failure = None;
        // The questions and approvals the broker delivered to this root call
        // (EN-2a, EN-2b), each being answered here while the call goes on —
        // so a call that ends, or a request withdrawn below (TB-7), drops
        // the copy raised on this agent's store, which withdraws it. Keyed
        // by the broker's id.
        let mut parked = futures::stream::FuturesUnordered::new();
        let mut withdraw: std::collections::HashMap<String, tokio::sync::oneshot::Sender<()>> =
            std::collections::HashMap::new();
        loop {
            let event = tokio::select! {
                Some((id, answered)) = parked.next(), if !parked.is_empty() => {
                    self.send_progress(InvokeAgentProgress::Resumed { id });
                    if let Err(e) = answered {
                        // Dropping the stream on the way out cancels the
                        // call, which reaps the worker.
                        failure = Some(e);
                        break;
                    }
                    continue;
                }
                event = stream.next() => match event {
                    Some(event) => event,
                    None => break,
                },
                // A sibling ran out of budget (AGE-903): hang up, which
                // makes the broker reap this callee's subtree (TB-7).
                headline = self.budget_stopped() => {
                    info!(agent = %agent, "Stopping a running delegation: the budget is spent");
                    failure = Some(budget_exhausted(&headline));
                    break;
                }
            };
            match event {
                Ok(CallEvent::Progress(progress)) => {
                    self.send_progress(progress.into());
                }
                Ok(CallEvent::Swarm(event)) => {
                    self.send_progress(InvokeAgentProgress::Swarm(event));
                }
                Ok(event @ (CallEvent::Ask { .. } | CallEvent::Approve { .. })) => {
                    let Some((key, waiting)) = Parked::from_event(event) else {
                        continue;
                    };
                    let (withdrawn_tx, withdrawn) = tokio::sync::oneshot::channel::<()>();
                    // Who waits on the human, for the running-agents
                    // overview (TB-6) — until the future below ends.
                    self.send_progress(waiting.waiting(&key, agent));
                    let answer = self.answer_parked(transport, agent, waiting);
                    withdraw.insert(key.clone(), withdrawn_tx);
                    parked.push(Box::pin(async move {
                        let answered = tokio::select! {
                            answered = answer => answered,
                            // Withdrawn below: nothing to answer.
                            _ = withdrawn => Ok(()),
                        };
                        (key, answered)
                    }));
                }
                Ok(CallEvent::InputWithdrawn { id }) => {
                    withdraw.remove(&id);
                }
                Ok(CallEvent::Result(CallResult::Invoked(invoked))) => {
                    outcome = Some(Ok(invoked));
                    break;
                }
                Ok(CallEvent::Result(other)) => {
                    outcome = Some(Err(format!(
                        "the broker's result for '{agent}' is not an invoke_agent result: {other:?}"
                    )));
                    break;
                }
                Err(CallError::Delegation(refusal)) => {
                    // A refusal is the tool's error, not a failed task: the
                    // model reads the typed reason, as it does `CapExceeded`.
                    warn!(agent = %agent, %refusal, "The broker refused the delegation");
                    // A spent dollar budget stops the run (AGE-903, DP-3).
                    if let Refusal::BudgetSpent { what } = &refusal
                        && what == "usd"
                        && let Some(headline) = find_budget_exhausted(&refusal.to_string())
                    {
                        self.stop_on_budget(&headline);
                    }
                    self.send_progress(InvokeAgentProgress::Finished {
                        success: false,
                        result: Some(format!("\u{26a0}\u{fe0f} {refusal}")),
                        usage: Vec::new(),
                    });
                    return Err(InvokeAgentError::Refused(refusal));
                }
                Err(e) => {
                    warn!(agent = %agent, error = %e, "Fabric call failed");
                    failure = Some(e.to_string());
                    break;
                }
            }
        }

        // Whatever is still parked is withdrawn before the model reads the
        // result.
        drop(parked);
        drop(withdraw);

        let outcome = match (failure, outcome) {
            (Some(reason), _) | (None, Some(Err(reason))) => InvokeAgentOutcome {
                success: false,
                response: String::new(),
                error: Some(reason),
                metadata: None,
                messages: Vec::new(),
                cancelled_by_user: false,
                handle: None,
                behind_by: None,
            },
            (None, Some(Ok(outcome))) => outcome,
            (None, None) => InvokeAgentOutcome {
                success: false,
                response: String::new(),
                error: Some("the broker ended the call without a result".to_string()),
                metadata: None,
                messages: Vec::new(),
                cancelled_by_user: false,
                handle: None,
                behind_by: None,
            },
        };

        if outcome.cancelled_by_user {
            info!(agent = %agent, "The user stopped the delegated agent");
            self.send_progress(InvokeAgentProgress::Finished {
                success: false,
                result: Some(STOPPED_BY_USER.to_string()),
                usage: Vec::new(),
            });
            return Err(InvokeAgentError::CancelledByUser {
                agent: agent.to_string(),
                messages: outcome.messages,
            });
        }

        let metadata = outcome.metadata.as_deref();
        let handoff = HandoffReport::from_task_metadata(metadata);
        // The worker's spend rides on its terminal status; a failed task
        // spent its tokens too (AGE-415).
        let usage = metadata
            .and_then(|metadata| metadata.usage.as_ref())
            .map(usage_from_wire)
            .unwrap_or_default()
            .into_iter()
            .map(|line| line.delegated_by(agent))
            .collect();
        let trace = if outcome.success {
            include_trace
                .then(|| metadata.and_then(|metadata| metadata.trace.clone()))
                .flatten()
        } else {
            None
        };
        // Failed or not, the run's conversation is the export's (AGE-859).
        let conversation = metadata.and_then(CapturedConversation::from_metadata);
        let (handle, behind_by) = (outcome.handle, outcome.behind_by);
        self.finish(
            agent,
            outcome.response,
            outcome.success,
            outcome.error,
            usage,
            trace,
            conversation,
            handoff,
            outcome.messages,
        )
        .map(|output| InvokeAgentOutput {
            handle,
            behind_by,
            ..output
        })
    }

    /// Report how a delegation ended, to the progress channel and to the
    /// model — the one ending both the A2A and the fabric path share.
    /// `messages` are the caller's delivered tree messages: on the output
    /// when the delegation succeeded, after the error when it failed, so a
    /// failed delegation still delivers them.
    #[allow(clippy::too_many_arguments)]
    fn finish(
        &self,
        agent: &str,
        response: String,
        success: bool,
        error_msg: Option<String>,
        usage: Vec<TokenUsage>,
        trace: Option<String>,
        conversation: Option<CapturedConversation>,
        handoff: HandoffReport,
        messages: Vec<String>,
    ) -> Result<InvokeAgentOutput, InvokeAgentError> {
        // What the callee spent is this run's spend (AGE-415), priced on
        // read at the models it names (DP-3).
        if let Some(budget) = self.run_budget.as_ref() {
            budget.spend().record(usage.iter().cloned());
        }
        let response = response.trim().to_string();
        let handoff_value = if success { handoff.handoff } else { None };
        if let Some(conversation) = conversation.as_ref() {
            self.send_progress(InvokeAgentProgress::Conversation(conversation.clone()));
        }
        if let Some(ledger) = self.handoff_ledger.as_ref() {
            ledger.record(agent, handoff.invalid_count, handoff_value.as_ref());
        }
        // A note the host keeps in the workspace reaches the lead as a
        // reference (AGE-1295). A note that cannot be written stays in the
        // result, as it was.
        let (response, handoff_value, note) = match (self.note_store.as_ref(), handoff_value) {
            (Some(store), Some(value))
                if success && store.agent() == agent && research_notes::is_note(&value) =>
            {
                match store.store(&value) {
                    Ok(file) => (
                        research_notes::reference_text(&file, &value),
                        None,
                        Some(research_notes::reference(&file, &value)),
                    ),
                    Err(error) => {
                        warn!(agent, %error, "Could not keep the note in the workspace");
                        (response, Some(value), None)
                    }
                }
            }
            (_, value) => (response, value, None),
        };

        if !success {
            // The budget is spent, at the callee or under it (AGE-903):
            // terminal for this run, and its siblings stop too. What the
            // callee streamed before it stopped goes with it.
            if let Some(headline) = error_msg.as_deref().and_then(find_budget_exhausted) {
                self.stop_on_budget(&headline);
                self.send_progress(InvokeAgentProgress::Finished {
                    success: false,
                    result: Some(format!("\u{26d4} {}", budget_exhausted(&headline))),
                    usage,
                });
                return Err(InvokeAgentError::BudgetExhausted {
                    agent: agent.to_string(),
                    headline,
                    partial: response,
                    messages,
                });
            }
            // A worker that never started, here or anywhere below the
            // callee: terminal for this caller and shown to the user
            // (AGE-822).
            if let Some(failure) = error_msg.as_deref().and_then(WorkerStartFailure::find) {
                self.send_progress(InvokeAgentProgress::Finished {
                    success: false,
                    result: Some(failure.card()),
                    usage,
                });
                return Err(InvokeAgentError::WorkerStartFailed(failure));
            }
            let err_text = error_msg
                .as_ref()
                .map(|m| format!("⚠️ {m}"))
                .unwrap_or_else(|| "⚠️ Agent failed".to_string());
            self.send_progress(InvokeAgentProgress::Finished {
                success: false,
                result: Some(err_text),
                usage,
            });
            if let Some((role, errors)) = handoff.invalid {
                return Err(InvokeAgentError::HandoffInvalid {
                    role,
                    errors,
                    messages,
                });
            }
            let mut failure = format!(
                "Agent '{}' reported failure{}",
                agent,
                error_msg.map(|m| format!(": {}", m)).unwrap_or_default()
            );
            failure.push_str(&delivered_after_error(&messages));
            return Err(InvokeAgentError::InvocationFailed(failure));
        }

        // Emit Finished with the full result so the sub-agent trace block
        // shows the response (identical to /agent visualisation).
        self.send_progress(InvokeAgentProgress::Finished {
            success: true,
            result: if response.is_empty() {
                None
            } else {
                Some(response.clone())
            },
            usage: usage.clone(),
        });

        debug!(agent = %agent, response_len = response.len(), "Agent responded");

        // Return the actual agent output to the parent model as well. This keeps
        // the sub-agent trace useful for transparency while still giving the
        // calling model the concrete result it needs to answer correctly.
        Ok(InvokeAgentOutput {
            agent: agent.to_string(),
            response: if response.is_empty() {
                format!("Agent '{}' completed successfully.", agent)
            } else {
                response
            },
            success: true,
            trace,
            conversation,
            handoff: handoff_value,
            note,
            messages,
            usage,
            handle: None,
            behind_by: None,
        })
    }
}

impl InvokeAgentTool {
    /// The delegated task asked a question: get it answered and send the
    /// answer back down on the same task.
    ///
    /// `Err` is the reason the delegation cannot continue, worded for the
    /// model.
    async fn answer_input_required(
        &self,
        config: &A2aAgentConfig,
        task_id: &str,
        request: A2aClarificationRequest,
    ) -> Result<(), String> {
        let request_id = request.id.clone();
        let answers = match self.relay_up(config, &request).await {
            Some(answers) => answers?,
            None => self.ask(&config.name, task_id, request.questions).await?,
        };
        self.client
            .send_task_input(config, task_id, &request_id, &answers)
            .await
            .map_err(|e| undeliverable(&config.name, e))
    }

    /// A question the broker delivered to this root call under `id`
    /// (EN-2b): ask the human, showing who asked and what it relays
    /// literally ([`ClarifyingQuestion::forwarded`]), and send the answers
    /// back to the broker for the worker that asked.
    async fn answer_question(
        &self,
        transport: &dyn Transport,
        agent: &str,
        id: &str,
        request: AskRequest,
    ) -> Result<(), String> {
        if self.clarifications.is_none() {
            let first = request.questions.first().map(|q| q.question.as_str());
            return Err(nobody_can_answer(agent, first));
        }
        let answers = self
            .ask(agent, id, ClarifyingQuestion::forwarded(request))
            .await?;
        let answers = answers
            .into_iter()
            .map(|a| Answer {
                id: a.id,
                answer: a.answer,
                custom: a.custom,
            })
            .collect();
        transport
            .answer(id, answers)
            .await
            .map_err(|e| undeliverable(agent, e))
    }

    /// Answer what a call over the fabric is waiting on: a forwarded
    /// question or approval, asked of the human. `Err`
    /// is why the delegation cannot go on. Dropping this withdraws the copy
    /// raised here (TB-7).
    async fn answer_parked(
        &self,
        transport: &dyn Transport,
        agent: &str,
        parked: Parked,
    ) -> Result<(), String> {
        match parked {
            Parked::Question { id, request } => {
                self.answer_question(transport, agent, &id, request).await
            }
            Parked::Approval { id, request } => {
                self.answer_approval(transport, agent, &id, request).await;
                Ok(())
            }
        }
    }

    /// A third-party peer's question, asked of the human through this
    /// worker's broker connection (EN-2b): a `human.ask` whose origin this
    /// code sets to the peer — never anything the peer or the model wrote —
    /// so whoever answers sees the peer behind this worker. `None` when the
    /// transport carries no questions up (the root, or no fabric), and this
    /// agent's own human is asked instead.
    async fn relay_up(
        &self,
        config: &A2aAgentConfig,
        request: &A2aClarificationRequest,
    ) -> Option<Result<Vec<ClarificationAnswer>, String>> {
        let transport = self.transport.as_ref()?;
        let ask = AskRequest {
            questions: request
                .questions
                .iter()
                .map(|q| Question {
                    id: q.id.clone(),
                    question: q.question.clone(),
                    options: q.options.clone(),
                })
                .collect(),
            asker: None,
            origin: Some(QuestionOrigin {
                agent: config.name.clone(),
                origin: AgentOrigin::RemoteConfigured,
            }),
        };
        info!(agent = %config.name, request = %request.id, "A third-party agent asked a question; relaying it up");
        let answers = transport.ask(ask).await?;
        Some(
            answers
                .map(|answers| {
                    answers
                        .into_iter()
                        .map(|a| ClarificationAnswer {
                            id: a.id,
                            answer: a.answer,
                            custom: a.custom,
                        })
                        .collect()
                })
                .map_err(|e| {
                    format!(
                        "Agent '{}' asked a question that went unanswered: {e}",
                        config.name
                    )
                }),
        )
    }

    /// Ask `questions` on this agent's own store — at the root, the human's
    /// popover — and wait for the answers. `asked_as` names the request in
    /// the log.
    async fn ask(
        &self,
        agent: &str,
        asked_as: &str,
        questions: Vec<ClarifyingQuestion>,
    ) -> Result<Vec<ClarificationAnswer>, String> {
        let Some(pending) = self.clarifications.as_ref() else {
            let first = questions.first().map(|q| q.question.as_str());
            return Err(nobody_can_answer(agent, first));
        };

        info!(
            agent = %agent,
            request = %asked_as,
            questions = questions.len(),
            "A delegated agent asked a question; asking the human"
        );
        request_clarification(pending, questions)
            .await
            .map_err(|e| format!("Agent '{agent}' asked a question that went unanswered: {e}"))
    }
}

/// What a call over the fabric is waiting on.
enum Parked {
    /// A question the broker delivered to the root under `id` (EN-2b).
    Question { id: String, request: AskRequest },
    /// An approval the broker forwarded to the root under `id` (EN-2a).
    Approval {
        id: String,
        request: ApprovalRequest,
    },
}

impl Parked {
    /// The progress saying who waits on the human for this, under the
    /// broker's `id`: the asker the broker stamped, else the callee this
    /// call addressed as `agent`.
    fn waiting(&self, id: &str, agent: &str) -> InvokeAgentProgress {
        let (asker, on) = match self {
            Self::Question { request, .. } => (request.asker.as_ref(), WaitingOn::Answer),
            Self::Approval { request, .. } => (request.asker.as_ref(), WaitingOn::Approval),
        };
        InvokeAgentProgress::Waiting {
            id: id.to_string(),
            agent: asker
                .map_or(agent, |asker| asker.agent.as_str())
                .to_string(),
            on,
        }
    }

    /// What `event` waits on, keyed the way its withdrawal names it: by
    /// the broker's id.
    fn from_event(event: CallEvent) -> Option<(String, Self)> {
        match event {
            CallEvent::Ask { id, request } => Some((id.clone(), Self::Question { id, request })),
            CallEvent::Approve { id, request } => {
                Some((id.clone(), Self::Approval { id, request }))
            }
            _ => None,
        }
    }
}

/// The approval stores the approvals forwarded to the root are raised on
/// (EN-2a).
#[derive(Clone)]
struct RelayedApprovals {
    execution: PendingApprovals,
    write: PendingWriteApprovals,
}

impl InvokeAgentTool {
    /// A node under this root call is waiting on an execution or write
    /// approval, which the broker forwarded here under `id` (EN-2a): ask the
    /// human, always — this root's approval mode and a callee's sandbox
    /// never decide it — with the request shown literally, and send the
    /// verdict back to the broker. Deny and timeout both go back as a
    /// denial; dropping this future (a cancelled turn, a withdrawn request)
    /// withdraws the card.
    async fn answer_approval(
        &self,
        transport: &dyn Transport,
        agent: &str,
        id: &str,
        request: ApprovalRequest,
    ) {
        let detail = ApprovalDetail::forwarded(request);
        let approved = match self.approvals.as_ref() {
            None => {
                warn!(agent = %agent, approval = %id, "A forwarded approval nobody here can give; denying");
                false
            }
            Some(stores) => {
                info!(
                    agent = %agent,
                    approval = %id,
                    kind = ?detail.kind,
                    "The broker forwarded an approval to the root; asking the human"
                );
                let decided = match detail.kind {
                    ApprovalKind::Exec => {
                        request_relayed_execution_approval(&stores.execution, detail).await
                    }
                    ApprovalKind::Write => {
                        request_relayed_write_approval(&stores.write, detail).await
                    }
                };
                decided.unwrap_or_else(|e| {
                    warn!(agent = %agent, error = %e, "A forwarded approval went unanswered; denying");
                    false
                })
            }
        };
        let verdict = if approved {
            ApprovalVerdict::Approved
        } else {
            ApprovalVerdict::Denied
        };
        // A lost verdict ends nothing here: the worker's own store settles
        // it (its timeout is a denial), and a worker that went away ends
        // the call on its own.
        if let Err(e) = transport.approve(id, verdict).await {
            warn!(agent = %agent, approval = %id, error = %e, "A forwarded approval's verdict could not be delivered");
        }
    }
}

/// Why a delegation ends on a question: nobody here can answer it. Names
/// the question as its asker wrote it.
fn nobody_can_answer(agent: &str, question: Option<&str>) -> String {
    format!(
        "Agent '{agent}' asked a question and nobody here can answer it: {}",
        question.unwrap_or("(no question text)")
    )
}

/// Why an answer never reached the agent that asked for it.
fn undeliverable(agent: &str, error: impl std::fmt::Display) -> String {
    format!("Agent '{agent}' asked a question, but the answer could not be delivered: {error:#}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AGE-932: an empty answer chunk on the wire is a heartbeat, never
    /// text; every other chunk is the text it carries.
    #[test]
    fn an_empty_wire_text_is_a_heartbeat() {
        assert!(matches!(
            InvokeAgentProgress::from(WireProgress::heartbeat()),
            InvokeAgentProgress::Heartbeat
        ));
        assert!(matches!(
            InvokeAgentProgress::from(WireProgress::Text("hi".into())),
            InvokeAgentProgress::Text(text) if text == "hi"
        ));
    }
    use crate::settings::models::a2a_store::A2aAgentConfig;

    fn make_agent(name: &str, url: &str, enabled: bool) -> A2aAgentConfig {
        A2aAgentConfig {
            name: name.to_string(),
            url: url.to_string(),
            api_key: None,
            enabled,
            skills: vec![],
            allow_private_network: false,
        }
    }

    /// Collect the progress the tool reports, as the frontend's channel does.
    fn watch_progress(tool: &InvokeAgentTool) -> std::sync::mpsc::Receiver<InvokeAgentProgress> {
        let (tx, rx) = std::sync::mpsc::channel();
        let (async_tx, mut async_rx) = tokio::sync::mpsc::unbounded_channel();
        *tool.progress_slot().lock() = Some(async_tx);
        tokio::spawn(async move {
            while let Some(event) = async_rx.recv().await {
                let _ = tx.send(event);
            }
        });
        rx
    }

    /// Calls that run side by side share the slot's channel: a call's events
    /// are headed by its `Call` marker whenever another call sent last, and
    /// by none while it keeps the channel to itself.
    #[tokio::test]
    async fn interleaved_calls_are_told_apart_by_their_markers() {
        let tool = InvokeAgentTool::new(vec![]);
        let rx = watch_progress(&tool);

        let send = |call: u64, text: &str| {
            let tool = tool.clone();
            let text = text.to_string();
            CALL.scope(call, async move {
                tool.send_progress(InvokeAgentProgress::Text(text));
            })
        };
        send(1, "a1").await;
        send(1, "a2").await;
        send(2, "b1").await;
        send(1, "a3").await;
        tokio::task::yield_now().await;

        let seen: Vec<String> = rx
            .try_iter()
            .map(|event| match event {
                InvokeAgentProgress::Call(call) => format!("call {call}"),
                InvokeAgentProgress::Text(text) => text,
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(seen, ["call 1", "a1", "a2", "call 2", "b1", "call 1", "a3"]);
    }

    fn warnings(rx: &std::sync::mpsc::Receiver<InvokeAgentProgress>) -> Vec<String> {
        rx.try_iter()
            .filter_map(|event| match event {
                InvokeAgentProgress::Text(text) if text.contains("outside your fleet") => {
                    Some(text)
                }
                _ => None,
            })
            .collect()
    }

    /// ADR-0011 C5: with the flag on, a prompt leaving this user's machines is
    /// said out loud before it goes. The call itself then fails — there is no
    /// server at that URL — which is fine: the warning has to come first.
    #[tokio::test]
    async fn a_third_party_agent_is_announced_before_the_prompt_goes() {
        let tool =
            InvokeAgentTool::new(vec![make_agent("voucher", "http://127.0.0.1:1/a2a", true)])
                .with_external_agent_warning(true);
        let progress = watch_progress(&tool);

        let _ = tool
            .call(
                &mut ToolContext::new(),
                InvokeAgentArgs {
                    agent: "voucher".to_string(),
                    prompt: "summarise the contract".to_string(),
                    include_trace: false,
                    handle: None,
                    files: None,
                    model: None,
                },
            )
            .await;

        // Give the forwarding task a moment to drain the channel.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let said = warnings(&progress);
        assert_eq!(said.len(), 1, "expected exactly one warning, got {said:?}");
        assert!(said[0].contains("voucher"), "{}", said[0]);
        assert!(said[0].contains("127.0.0.1:1"), "{}", said[0]);
        assert!(
            said[0].contains("remote_configured"),
            "the warning names the origin: {}",
            said[0]
        );
    }

    /// AGE-2179: a delegation is noted on the caller's plan once a worker is
    /// asked to start, whatever comes of it; a call refused before that (no
    /// such agent, a disabled one, an empty name) is not one.
    #[tokio::test]
    async fn a_delegation_is_noted_on_the_callers_plan() {
        use crate::services::AgentTaskController;
        use crate::services::agent_task_controller::AgentTaskError;

        let controller = AgentTaskController::new().requiring_delegation(true);
        let mut disabled = make_agent("off", "http://127.0.0.1:1/a2a", true);
        disabled.enabled = false;
        let tool = InvokeAgentTool::new(vec![
            make_agent("voucher", "http://127.0.0.1:1/a2a", true),
            disabled,
        ])
        .with_task_controller(controller.clone());
        let verify = || {
            controller
                .write_todos(
                    Some("Ship".into()),
                    vec![
                        crate::services::TodoEntry::pending("t1", "Plan", "Plan it")
                            .with_status(crate::services::AgentTodoStatus::Done),
                    ],
                )
                .unwrap();
            controller.verify_completion(true, "done".into(), vec!["t1: ok".into()], None)
        };
        let call = |agent: &str| InvokeAgentArgs {
            agent: agent.to_string(),
            prompt: "write the report".to_string(),
            include_trace: false,
            handle: None,
            files: None,
            model: None,
        };

        for refused in [" ", "nobody", "off"] {
            let result = tool.call(&mut ToolContext::new(), call(refused)).await;
            assert!(result.is_err(), "{refused:?} is refused");
        }
        // One nudge of the two: a pass below is the delegation, not the cap.
        assert!(matches!(verify(), Err(AgentTaskError::NotDelegated)));

        // No server at the URL: the call fails after the worker was asked.
        let failed = tool.call(&mut ToolContext::new(), call("voucher")).await;
        assert!(failed.is_err(), "nothing listens there");
        assert!(verify().unwrap().snapshot.verified);
    }

    /// The flag is off by default, and the hook is silent until someone turns
    /// it on. Which trust policy it should carry is not decided here.
    #[tokio::test]
    async fn nothing_is_said_when_the_flag_is_off() {
        let tool =
            InvokeAgentTool::new(vec![make_agent("voucher", "http://127.0.0.1:1/a2a", true)]);
        let progress = watch_progress(&tool);

        let _ = tool
            .call(
                &mut ToolContext::new(),
                InvokeAgentArgs {
                    agent: "voucher".to_string(),
                    prompt: "summarise the contract".to_string(),
                    include_trace: false,
                    handle: None,
                    files: None,
                    model: None,
                },
            )
            .await;

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(warnings(&progress).is_empty());
    }

    /// AGE-416: a leader over its cap is refused before anything starts —
    /// no `Started` progress, no HTTP call (the agent's URL has no server,
    /// so reaching it would have produced a different, network error) —
    /// with the typed error the model reads and the transcript renders.
    #[tokio::test]
    async fn a_spent_cap_refuses_the_delegation_before_it_starts() {
        use crate::services::spend_gate::FixedSpendGate;

        let tool =
            InvokeAgentTool::new(vec![make_agent("voucher", "http://127.0.0.1:1/a2a", true)])
                .with_spend_gate(Arc::new(FixedSpendGate::refusing(12.5, 10.0)));
        let progress = watch_progress(&tool);

        let err = tool
            .call(
                &mut ToolContext::new(),
                InvokeAgentArgs {
                    agent: "voucher".to_string(),
                    prompt: "summarise the contract".to_string(),
                    include_trace: false,
                    handle: None,
                    files: None,
                    model: None,
                },
            )
            .await
            .expect_err("the delegation is refused");

        let InvokeAgentError::CapExceeded(ref refused) = err else {
            panic!("expected CapExceeded, got {err:?}");
        };
        assert_eq!(refused.month_to_date_usd, 12.5);
        assert_eq!(refused.cap_usd, 10.0);
        assert_eq!(
            err.to_string(),
            "cap_exceeded: month-to-date $12.50 \u{2265} cap $10.00; no delegation started"
        );

        // What the model and the transcript see: the tool's error path, with
        // the load-bearing `Error:` prefix and the structured source intact.
        let mapped = tool.map_error(err);
        assert_eq!(
            mapped.model_feedback().unwrap_or_default(),
            "Error: invoke_agent: cap_exceeded: month-to-date $12.50 \u{2265} cap $10.00; \
             no delegation started"
        );
        let source = mapped
            .downcast_ref::<InvokeAgentError>()
            .expect("the typed error survives into the tool result");
        let InvokeAgentError::CapExceeded(refused) = source else {
            panic!("expected CapExceeded, got {source:?}");
        };
        assert_eq!(
            serde_json::to_value(refused).unwrap(),
            serde_json::json!({
                "error": "cap_exceeded",
                "month_to_date": 12.5,
                "cap_usd": 10.0,
            })
        );

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let events: Vec<InvokeAgentProgress> = progress.try_iter().collect();
        assert!(
            events.is_empty(),
            "nothing started, so nothing was reported: {events:?}"
        );
    }

    /// A gate that permits changes nothing: the call goes on to the agent
    /// exactly as it would without a gate (and fails there, since there is
    /// no server — a network failure, not a refusal).
    #[tokio::test]
    async fn a_gate_under_the_cap_lets_the_delegation_through() {
        use crate::services::spend_gate::FixedSpendGate;

        let tool =
            InvokeAgentTool::new(vec![make_agent("voucher", "http://127.0.0.1:1/a2a", true)])
                .with_spend_gate(Arc::new(FixedSpendGate::permitting()));
        let progress = watch_progress(&tool);

        let err = tool
            .call(
                &mut ToolContext::new(),
                InvokeAgentArgs {
                    agent: "voucher".to_string(),
                    prompt: "summarise the contract".to_string(),
                    include_trace: false,
                    handle: None,
                    files: None,
                    model: None,
                },
            )
            .await
            .expect_err("there is no server at that URL");

        assert!(
            matches!(err, InvokeAgentError::InvocationFailed(_)),
            "the call reached the agent, got {err:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            progress
                .try_iter()
                .any(|e| matches!(e, InvokeAgentProgress::Started { .. })),
            "the delegation was started"
        );
    }

    #[tokio::test]
    async fn test_invoke_not_found() {
        let tool = InvokeAgentTool::new(vec![]);

        let result = tool
            .call(
                &mut ToolContext::new(),
                InvokeAgentArgs {
                    agent: "nonexistent".to_string(),
                    prompt: "hello".to_string(),
                    include_trace: false,
                    handle: None,
                    files: None,
                    model: None,
                },
            )
            .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, InvokeAgentError::NotFound(_)));
        assert!(err.to_string().contains("nonexistent"));
    }

    #[tokio::test]
    async fn test_invoke_disabled_remote_agent() {
        let agent = make_agent("my-agent", "https://example.com/a2a", false);
        let tool = InvokeAgentTool::new(vec![agent]);

        let result = tool
            .call(
                &mut ToolContext::new(),
                InvokeAgentArgs {
                    agent: "my-agent".to_string(),
                    prompt: "hello".to_string(),
                    include_trace: false,
                    handle: None,
                    files: None,
                    model: None,
                },
            )
            .await;

        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), InvokeAgentError::Disabled(_)));
    }

    /// RC-3: the broker keeps handles, so a remote agent refuses one
    /// before anything is sent; a plain call's arguments need no handle.
    #[tokio::test]
    async fn a_remote_agent_refuses_a_handle() {
        let tool = InvokeAgentTool::new(vec![make_agent(
            "my-agent",
            "https://example.com/a2a",
            true,
        )]);
        let error = tool
            .call(
                &mut ToolContext::new(),
                InvokeAgentArgs {
                    agent: "my-agent".to_string(),
                    prompt: "hello".to_string(),
                    include_trace: false,
                    handle: Some("fixer".to_string()),
                    files: None,
                    model: None,
                },
            )
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("handle 'fixer' can only keep a local agent's"),
            "{error}"
        );
        let plain: InvokeAgentArgs =
            serde_json::from_value(serde_json::json!({"agent": "a", "prompt": "p"})).unwrap();
        assert_eq!(plain.handle, None);
    }

    /// AGE-1653: the model may name which of its input files a sub-agent
    /// reads, as an optional list of names; absent stays absent.
    #[test]
    fn the_tool_offers_files_as_an_optional_list_of_names() {
        let parameters = InvokeAgentTool::new(vec![]).parameters();
        assert_eq!(
            parameters["properties"]["files"]["type"],
            serde_json::json!("array")
        );
        assert_eq!(
            parameters["properties"]["files"]["items"],
            serde_json::json!({ "type": "string" })
        );
        assert!(
            !parameters["required"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!("files"))
        );
        let args = |value: serde_json::Value| -> InvokeAgentArgs {
            serde_json::from_value(value).unwrap()
        };
        assert_eq!(
            args(serde_json::json!({"agent": "a", "prompt": "p"})).files,
            None
        );
        assert_eq!(
            args(serde_json::json!({"agent": "a", "prompt": "p", "files": []})).files,
            Some(vec![])
        );
        assert_eq!(
            args(serde_json::json!({"agent": "a", "prompt": "p", "files": ["a.csv"]})).files,
            Some(vec!["a.csv".to_string()])
        );
    }

    /// A fabric that keeps the `files` of every call it is made, then
    /// refuses it.
    #[derive(Default)]
    struct KeepsFiles(Mutex<Vec<Option<Vec<String>>>>);

    #[async_trait::async_trait]
    impl Transport for KeepsFiles {
        async fn call(&self, req: CallRequest) -> Result<chatty_fabric::CallStream, CallError> {
            use futures::StreamExt;
            let CallRequest::InvokeAgent(params) = req else {
                panic!("an invoke");
            };
            self.0.lock().push(params.files);
            Ok(
                futures::stream::iter([Err(CallError::Delegation(Refusal::TooDeep {
                    depth: 5,
                    max: 4,
                }))])
                .boxed(),
            )
        }
    }

    /// AGE-1653: a local agent's call carries the model's `files` as they
    /// are onto `agent.invoke`, absent, empty or named; the host applies
    /// them.
    #[tokio::test]
    async fn files_reach_the_fabric_call() {
        let fabric = Arc::new(KeepsFiles::default());
        let tool = InvokeAgentTool::new(vec![])
            .with_local_agents(vec!["data-coder".to_string()])
            .with_transport(fabric.clone());
        let cases = [
            None,
            Some(Vec::new()),
            Some(vec!["a.csv".to_string(), "b.txt".to_string()]),
        ];
        for files in cases.clone() {
            tool.call(
                &mut ToolContext::new(),
                InvokeAgentArgs {
                    agent: "data-coder".to_string(),
                    prompt: "count the rows".to_string(),
                    include_trace: false,
                    handle: None,
                    files,
                    model: None,
                },
            )
            .await
            .expect_err("the fabric refused");
        }
        assert_eq!(*fabric.0.lock(), cases);
    }

    /// AGE-1653: a remote agent has no input files of the caller's to
    /// narrow, so a call naming `files` (even none) is refused before
    /// anything is sent.
    #[tokio::test]
    async fn a_remote_agent_refuses_files() {
        let tool = InvokeAgentTool::new(vec![make_agent(
            "my-agent",
            "https://example.com/a2a",
            true,
        )]);
        for files in [Vec::new(), vec!["a.csv".to_string()]] {
            let error = tool
                .call(
                    &mut ToolContext::new(),
                    InvokeAgentArgs {
                        agent: "my-agent".to_string(),
                        prompt: "hello".to_string(),
                        include_trace: false,
                        handle: None,
                        files: Some(files),
                        model: None,
                    },
                )
                .await
                .unwrap_err();
            assert!(
                matches!(&error, InvokeAgentError::InvocationFailed(text)
                    if text.contains("'my-agent' is a remote agent; `files` can only narrow")),
                "{error}"
            );
        }
    }

    /// PL-U5: a WASM module is never an agent. A name only a module
    /// carries is not found, and the error lists the roster's specs.
    #[tokio::test]
    async fn a_module_name_is_not_an_agent_and_the_roster_is_offered() {
        let tool = InvokeAgentTool::new(vec![])
            .with_local_agents(crate::agent_spec::roster_names_from(&[], None, None));

        let err = tool
            .call(
                &mut ToolContext::new(),
                InvokeAgentArgs {
                    agent: "benford".to_string(),
                    prompt: "analyze data".to_string(),
                    include_trace: false,
                    handle: None,
                    files: None,
                    model: None,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, InvokeAgentError::NotFound(_)), "{err}");
        assert!(err.to_string().contains("local-agent"), "{err}");
    }

    /// A roster spec is reached through the broker, which this tool needs:
    /// without one it says so rather than falling through to anything.
    #[tokio::test]
    async fn a_roster_spec_needs_the_broker() {
        let tool = InvokeAgentTool::new(vec![]).with_local_agents(["data-analyst"]);

        let err = tool
            .call(
                &mut ToolContext::new(),
                InvokeAgentArgs {
                    agent: "data-analyst".to_string(),
                    prompt: "Sum column b of data.csv".to_string(),
                    include_trace: false,
                    handle: None,
                    files: None,
                    model: None,
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, InvokeAgentError::InvocationFailed(_)),
            "{err}"
        );
        assert!(err.to_string().contains("broker connection"), "{err}");
    }

    /// A broker that is configured but fails to start says why, to the
    /// user: not just the generic "no broker" text (AGE-759).
    #[tokio::test]
    async fn a_broker_that_fails_to_start_says_why() {
        struct FailingBroker;

        #[async_trait::async_trait]
        impl LazyBroker for FailingBroker {
            async fn transport(&self) -> anyhow::Result<Option<Arc<dyn Transport>>> {
                Err(anyhow::anyhow!(
                    "failed to create module registry: out of wasm memory"
                ))
            }

            fn bound_sockets(&self) -> Vec<std::path::PathBuf> {
                Vec::new()
            }
        }

        let tool = InvokeAgentTool::new(vec![])
            .with_local_agents(["data-analyst"])
            .with_lazy_broker(Arc::new(FailingBroker));

        let err = tool
            .call(
                &mut ToolContext::new(),
                InvokeAgentArgs {
                    agent: "data-analyst".to_string(),
                    prompt: "Sum column b of data.csv".to_string(),
                    include_trace: false,
                    handle: None,
                    files: None,
                    model: None,
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, InvokeAgentError::InvocationFailed(_)),
            "{err}"
        );
        let text = err.to_string();
        assert!(text.contains("the broker failed to start"), "{text}");
        assert!(text.contains("out of wasm memory"), "{text}");
    }

    #[tokio::test]
    async fn test_invoke_empty_agent_name() {
        let tool = InvokeAgentTool::new(vec![]);

        let result = tool
            .call(
                &mut ToolContext::new(),
                InvokeAgentArgs {
                    agent: "  ".to_string(),
                    prompt: "hello".to_string(),
                    include_trace: false,
                    handle: None,
                    files: None,
                    model: None,
                },
            )
            .await;

        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), InvokeAgentError::NotFound(_)));
    }

    #[tokio::test]
    async fn test_invoke_empty_prompt() {
        let tool = InvokeAgentTool::new(vec![]);

        let result = tool
            .call(
                &mut ToolContext::new(),
                InvokeAgentArgs {
                    agent: "some-agent".to_string(),
                    prompt: "".to_string(),
                    include_trace: false,
                    handle: None,
                    files: None,
                    model: None,
                },
            )
            .await;

        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            InvokeAgentError::InvocationFailed(_)
        ));
    }

    /// PL-D4: a local spec outranks a remote that shares its name, as
    /// `list_agents` reports (AGE-1131).
    #[tokio::test]
    async fn test_local_spec_takes_precedence_over_remote() {
        let refusal = Refusal::NotExposed {
            callee: "shared-name".to_string(),
        };
        let remote = make_agent("shared-name", "https://example.com/a2a", true);
        let tool = InvokeAgentTool::new(vec![remote])
            .with_local_agents(["shared-name"])
            .with_transport(Arc::new(Refusing(refusal.clone())));

        let err = tool
            .call(
                &mut ToolContext::new(),
                InvokeAgentArgs {
                    agent: "shared-name".to_string(),
                    prompt: "hello".to_string(),
                    include_trace: false,
                    handle: None,
                    files: None,
                    model: None,
                },
            )
            .await
            .unwrap_err();

        // The refusal can only come from the fabric: the local path ran.
        assert!(matches!(err, InvokeAgentError::Refused(r) if r == refusal));
    }

    /// A remote named like a node (`<spec>-<n>`) is still reached, and gets
    /// no node hint: nodes are not callable by name, a remote is.
    #[tokio::test]
    async fn a_remote_named_like_a_node_is_reached() {
        let remote = make_agent("voucher-agent-0", "https://example.com/a2a", false);
        let tool = InvokeAgentTool::new(vec![remote]).with_local_agents(["voucher-agent"]);
        let err = tool
            .call(
                &mut ToolContext::new(),
                InvokeAgentArgs {
                    agent: "voucher-agent-0".to_string(),
                    prompt: "hi".to_string(),
                    include_trace: false,
                    handle: None,
                    files: None,
                    model: None,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, InvokeAgentError::Disabled(_)), "{err}");
    }

    #[tokio::test]
    async fn a_node_name_gets_a_clear_error() {
        let tool = InvokeAgentTool::new(vec![]).with_local_agents(["local-coder"]);
        let err = tool
            .call(
                &mut ToolContext::new(),
                InvokeAgentArgs {
                    agent: "local-coder-0".to_string(),
                    prompt: "hi".to_string(),
                    include_trace: false,
                    handle: None,
                    files: None,
                    model: None,
                },
            )
            .await
            .unwrap_err();
        let text = err.to_string();
        assert!(matches!(err, InvokeAgentError::NotFound(_)));
        assert!(text.contains("running node of 'local-coder'"), "{text}");
    }

    /// Serve one SSE reply made of `events` (JSON-RPC `result` objects),
    /// then end the body cleanly, and return the agent's URL.
    async fn scripted_stream(events: Vec<serde_json::Value>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut buffer = [0u8; 4096];
            let _ = socket.read(&mut buffer).await;
            let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n";
            let _ = socket.write_all(head.as_bytes()).await;
            for result in events {
                let frame = format!(
                    "data:{}\n\n",
                    serde_json::json!({ "jsonrpc": "2.0", "id": 1, "result": result })
                );
                let _ = socket
                    .write_all(format!("{:x}\r\n{frame}\r\n", frame.len()).as_bytes())
                    .await;
            }
            let _ = socket.write_all(b"0\r\n\r\n").await;
            let _ = socket.flush().await;
        });
        format!("http://127.0.0.1:{port}")
    }

    async fn call_scripted(
        events: Vec<serde_json::Value>,
    ) -> Result<InvokeAgentOutput, InvokeAgentError> {
        let url = scripted_stream(events).await;
        let tool = InvokeAgentTool::new(vec![make_agent("worker", &url, true)]);
        tool.call(
            &mut ToolContext::new(),
            InvokeAgentArgs {
                agent: "worker".to_string(),
                prompt: "do the thing".to_string(),
                include_trace: false,
                handle: None,
                files: None,
                model: None,
            },
        )
        .await
    }

    fn artifact(text: &str) -> serde_json::Value {
        serde_json::json!({ "id": "t", "final": false,
            "artifact": { "parts": [{ "text": text }], "lastChunk": true } })
    }

    /// AGE-1051: a stream that ends after an artifact, with no completed or
    /// failed status, is a failed delegation, not a success.
    #[tokio::test]
    async fn stream_ending_without_terminal_status_fails() {
        let err = call_scripted(vec![artifact("partial answer")])
            .await
            .expect_err("no terminal status must fail");
        match err {
            InvokeAgentError::InvocationFailed(text) => {
                assert!(
                    text.contains("stream ended before the task finished"),
                    "{text}"
                )
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    /// AGE-1051: the same stream with a `completed` status stays a success.
    #[tokio::test]
    async fn stream_with_completed_status_stays_success() {
        let completed = serde_json::json!({
            "id": "t", "final": true, "status": { "state": "completed" } });
        let out = call_scripted(vec![artifact("full answer"), completed])
            .await
            .expect("a completed stream succeeds");
        assert!(out.success);
        assert_eq!(out.response, "full answer");
    }

    /// A fabric that refuses every call with one [`Refusal`].
    struct Refusing(Refusal);

    #[async_trait::async_trait]
    impl Transport for Refusing {
        async fn call(&self, _req: CallRequest) -> Result<chatty_fabric::CallStream, CallError> {
            use futures::StreamExt;
            Ok(futures::stream::iter([Err(CallError::Delegation(self.0.clone()))]).boxed())
        }
    }

    /// DP-2: a broker's refusal reaches the model as the tool's error, with
    /// the exact text of each reason after the `Error: invoke_agent: `
    /// prefix, and the typed refusal survives as the error's source.
    #[tokio::test]
    async fn refusal_text_golden() {
        let s = |v: &str| v.to_string();
        for (refusal, text) in [
            (
                Refusal::Cycle {
                    chain: vec![s("coordinator"), s("reviewer")],
                    callee: s("coordinator"),
                },
                "Error: invoke_agent: cycle: coordinator \u{2192} reviewer \u{2192} coordinator",
            ),
            (
                Refusal::TooDeep { depth: 5, max: 4 },
                "Error: invoke_agent: too_deep: depth 5 > max 4",
            ),
            (
                Refusal::NotListed {
                    caller: s("reviewer"),
                    callee: s("data-coder"),
                },
                "Error: invoke_agent: not_listed: reviewer may not call data-coder",
            ),
            (
                Refusal::NotExposed {
                    callee: s("data-coder"),
                },
                "Error: invoke_agent: not_exposed: data-coder is not exposed",
            ),
            (
                Refusal::CallerNotAllowed {
                    caller: s("reviewer"),
                    callee: s("data-coder"),
                },
                "Error: invoke_agent: caller_not_allowed: data-coder does not accept calls \
                 from reviewer",
            ),
        ] {
            let tool = InvokeAgentTool::new(vec![])
                .with_local_agents(vec![s("data-coder")])
                .with_transport(Arc::new(Refusing(refusal.clone())));
            let progress = watch_progress(&tool);
            let err = tool
                .call(
                    &mut ToolContext::new(),
                    InvokeAgentArgs {
                        agent: s("data-coder"),
                        prompt: s("fix it"),
                        include_trace: false,
                        handle: None,
                        files: None,
                        model: None,
                    },
                )
                .await
                .expect_err("the broker refused");
            let mapped = tool.map_error(err);
            assert_eq!(mapped.model_feedback().unwrap_or_default(), text);
            let source = mapped
                .downcast_ref::<InvokeAgentError>()
                .expect("the typed error survives into the tool result");
            assert!(
                matches!(source, InvokeAgentError::Refused(r) if *r == refusal),
                "{source:?}"
            );
            tokio::task::yield_now().await;
            let events: Vec<_> = progress.try_iter().collect();
            assert!(
                matches!(
                    events.last(),
                    Some(InvokeAgentProgress::Finished { success: false, .. })
                ),
                "the transcript's card ends failed: {events:?}"
            );
        }
    }

    /// A broker that forwards one approval to the root's call, waits for
    /// the root's verdict, and only then answers the call.
    struct Forwarding {
        request: chatty_fabric::ApprovalRequest,
        verdicts: Arc<Mutex<Vec<(String, ApprovalVerdict)>>>,
        answered: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl Transport for Forwarding {
        async fn call(&self, _req: CallRequest) -> Result<chatty_fabric::CallStream, CallError> {
            use futures::StreamExt;
            let approve = CallEvent::Approve {
                id: "approval-7".into(),
                request: self.request.clone(),
            };
            let answered = self.answered.clone();
            Ok(async_stream::stream! {
                yield Ok(approve);
                // The call stays open until the root has answered.
                answered.notified().await;
                yield Ok(CallEvent::Result(CallResult::Invoked(InvokeAgentOutcome {
                    success: true,
                    response: "done".into(),
                    error: None,
                    metadata: None,
                    messages: Vec::new(),
                    cancelled_by_user: false,
                    handle: None,
                    behind_by: None,
                })));
            }
            .boxed())
        }

        async fn approve(&self, id: &str, verdict: ApprovalVerdict) -> Result<(), CallError> {
            self.verdicts.lock().push((id.to_string(), verdict));
            self.answered.notify_one();
            Ok(())
        }
    }

    /// EN-2a: the card for a forwarded approval shows what the worker sent
    /// literally — bidi overrides, escape sequences and other control
    /// characters escaped, line breaks visible, a cut marked — and the
    /// human's verdict goes back to the broker under the broker's id.
    #[tokio::test]
    async fn approval_card_escapes_bidi_and_control_chars() {
        use crate::models::execution_approval_store::{
            ApprovalDecision, ExecutionApprovalStore, LITERAL_CAP,
        };
        use crate::models::write_approval_store::WriteApprovalStore;

        let long = "x".repeat(LITERAL_CAP + 10);
        let request = chatty_fabric::ApprovalRequest {
            kind: chatty_fabric::ApprovalKind::Exec,
            command_or_path: format!(
                "[shell] rm -rf ~/\u{202e}gpj.exe\nrm -rf /\u{1b}[2K\u{1b}[1A echo safe\u{200b}\t{long}"
            ),
            diff_stat: None,
            asker: Some(chatty_fabric::Asker {
                agent: "coder-0\u{2067}".into(),
                chain: vec!["root".into(), "lead\r\nroot".into(), "coder".into()],
            }),
        };
        let mut execution = ExecutionApprovalStore::new();
        let (raised_tx, mut raised) = tokio::sync::mpsc::unbounded_channel();
        let (resolved_tx, _resolved) = tokio::sync::mpsc::unbounded_channel();
        execution.set_notifiers(raised_tx, resolved_tx);
        let broker = Arc::new(Forwarding {
            request,
            verdicts: Arc::default(),
            answered: Arc::default(),
        });
        let tool = InvokeAgentTool::new(vec![])
            .with_local_agents(["coder"])
            .with_transport(broker.clone())
            .with_approvals(
                execution.get_pending_approvals(),
                WriteApprovalStore::new().get_pending_approvals(),
            );
        let run = tokio::spawn(async move {
            tool.call(
                &mut ToolContext::new(),
                InvokeAgentArgs {
                    agent: "coder".into(),
                    prompt: "go".into(),
                    include_trace: false,
                    handle: None,
                    files: None,
                    model: None,
                },
            )
            .await
        });

        let card = raised.recv().await.expect("the root's human is asked");
        let shown = format!(
            "[shell] rm -rf ~/\\u{{202e}}gpj.exe\\nrm -rf /\\u{{001b}}[2K\\u{{001b}}[1A echo safe\\u{{200b}}\\t{}",
            "x".repeat(LITERAL_CAP - 54)
        );
        assert_eq!(
            card.command,
            format!("{shown}… [64 more characters not shown]"),
            "the card's line is the request, literally, with the cut marked"
        );
        assert_eq!(card.detail.command_or_path, card.command);
        assert!(
            !card.is_sandboxed,
            "a forwarded approval is never sandboxed"
        );
        let asker = card.detail.asker.clone().expect("the broker's stamp");
        assert_eq!(asker.agent, "coder-0\\u{2067}");
        assert_eq!(asker.chain, ["root", "lead\\r\\nroot", "coder"]);
        assert!(
            !card.command.chars().any(|c| c.is_control()
                || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')),
            "nothing on the card is invisible or reorders it"
        );

        assert!(execution.resolve(&card.id, ApprovalDecision::Approved));
        run.await.unwrap().expect("the call completes");
        assert_eq!(
            broker.verdicts.lock().as_slice(),
            [("approval-7".to_string(), ApprovalVerdict::Approved)]
        );
    }

    /// ADR-0123: `model` takes a tier or an exact model id, and refuses anything else.
    #[test]
    fn invoke_agent_takes_a_model_tier_or_an_exact_id() {
        assert_eq!(requested_model("Opus").unwrap(), "opus");
        assert_eq!(requested_model(" sonnet ").unwrap(), "sonnet");
        assert_eq!(
            requested_model("claude-sonnet-5-5").unwrap(),
            "claude-sonnet-5-5"
        );
        assert_eq!(
            requested_model("anthropic/claude-opus-5-5").unwrap(),
            "anthropic/claude-opus-5-5"
        );
        for bad in ["", "best", "gpt", "claude sonnet", "x;rm", &"a-".repeat(80)] {
            assert!(requested_model(bad).is_err(), "{bad:?}");
        }
        let args: InvokeAgentArgs = serde_json::from_value(
            serde_json::json!({"agent": "a", "prompt": "p", "model": "opus"}),
        )
        .unwrap();
        assert_eq!(args.model.as_deref(), Some("opus"));
        let parameters = InvokeAgentTool::new(vec![]).parameters();
        assert_eq!(parameters["properties"]["model"]["type"], "string");
    }
}
