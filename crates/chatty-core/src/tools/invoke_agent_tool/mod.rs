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

mod answer;
mod calls;
mod run;
#[cfg(test)]
mod tests;
