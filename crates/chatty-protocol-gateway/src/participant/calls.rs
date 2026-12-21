//! Calls to other agents, run by the broker as the node that made them
//! (ADR-0020, BI-4, AGE-636).
//!
//! A worker's `invoke_agent` and `list_agents` arrive as `call` frames on
//! the connection the broker made for it; the root's arrive through a
//! [`DirectTransport`], an in-process handle with no socket and no HTTP hop.
//! Either way the broker already knows who is calling — the connection names
//! the node, and the direct handle is the root's — so a call carries no
//! claim about its caller.
//!
//! An `invoke_agent` call runs exactly as an A2A request to the same agent
//! would: a registered participant gets the task, a virtual agent starts a
//! worker for it, and the task's updates become the call's progress and
//! result. Dropping the call's stream — the caller cancelled, or its
//! connection closed — cancels the task and reaps the worker, the same way a
//! caller hanging up on the SSE stream does.
//!
//! The runs of one root form a tree (ADR-0092): every task a node is handed
//! records the run its call was made from. A stop or a deadline on a task
//! stops its whole subtree first, bottom-up — the subtree is marked so
//! nothing in it starts another run, then its deepest level is stopped and
//! waited for until its workers are gone, then the level above — and only
//! then does the task's own call report its end, within the call's
//! [`deadline_grace`]. A caller that hangs up cannot wait, so dropping a
//! call sends the same stops in the same order without waiting; and each
//! hop's worker still dies with the call that started it, its own calls
//! with its connection.
//!
//! A `send_message` call (tree messages, TM-1) never starts a run: the
//! gate checks the recipient against the caller — a node's owner, a node's
//! own child, or (from the human, through the root) any node — and the
//! broker queues the message on the recipient's [`PendingList`], or
//! refuses it. Either way the call's result is a [`MessageStatus`].
//!
//! A message to an owner is delivered at exactly two points (TM-2): on the
//! next `invoke_agent` result its recipient receives, as that result's
//! `messages`, or at the start of the recipient's next run — the root's
//! next user turn ([`Transport::take_run_messages`]), a node's next task
//! ([`BrokerCalls::start_run`]). Never mid-run.
//!
//! A message from the human or from a node's owner goes on the node's
//! mid-run list instead (TM-5), which the node takes between two tool
//! rounds with `mailbox.take` — one `delivered_mid_run` edge-log row per
//! message — or, if no tool round took it, at its next run's start.
//!
//! Every message is delivered wrapped as untrusted data
//! ([`chatty_fabric::wrap_message`]) and grants nothing. A recipient that
//! ends drops what is still waiting for it, one edge-log row per message
//! ([`BrokerCalls::recipient_ended`]).
//!
//! A worker the call starts is spawned with a [`SpawnContext`] the broker
//! sets from the caller's own (BI-5): a sub-leader's child gets its tree
//! under the sub-leader's and its branch off the sub-leader's, and may call
//! only what the sub-leader may. A context the call brings is clamped to the
//! caller's; see [`super::spawn_context`].
//!
//! A question climbs the caller chain (ADR-0021 § 2, EN-2b). A node's
//! `human.ask` reaches [`BrokerCalls::raise_question`], which stamps the
//! asker from the node's admitted name and the chain of the call running it
//! (overwriting whatever the worker said), gives it an id unique within
//! this broker, and relays it to whoever made that call: a calling node as
//! a broker→worker `human.ask` on its connection, the root call it is
//! nested under as [`CallEvent::Ask`]. A node that answers `escalate` sends
//! the same request, first stamp intact, to its own caller, and so on up;
//! the answers go back to the request that asked, and nowhere else. A
//! worker that withdraws its question, or whose connection closes because
//! its callee ended or was stopped, withdraws it from wherever it waits: a
//! `req.cancel` to the node it was relayed to, or the root's popover
//! ([`CallEvent::InputWithdrawn`] under the broker's id). A call that ends
//! withdraws whatever its callee still asks. Like an approval, a question
//! whose root call or asker's call ends gets no result at all: the asker
//! waits until it is reaped with that call's subtree, and never acts on a
//! reply in between. The gate decides first: a node asks only from the one
//! open run it serves, and only the root answers.
//!
//! An approval does not climb: only the root answers one (ADR-0021 § 2,
//! EN-2a). A node's `human.approve` reaches [`BrokerCalls::raise_approval`],
//! which stamps the asker from the node's admitted name and the chain of
//! the run it serves (overwriting whatever the worker said), gives it an id
//! unique within this broker, and delivers it to the root call that run is
//! nested under as [`CallEvent::Approve`] — beside the swarm events, on the
//! same line. The root's answer ([`Transport::approve`]) goes back to the
//! request that asked, and nowhere else. A worker that withdraws its
//! request, or whose connection closes because its callee ended or was
//! stopped, withdraws the root's card ([`CallEvent::InputWithdrawn`] under
//! the broker's id). A root call that ends answers nothing still pending
//! under it: the asker is in the subtree that goes with the call, and a
//! verdict sent now would race its reaping and let it act on a call that
//! is over. An approval with no root call to go to is denied.
//!
//! A caller metered on a model endpoint does not hold its permit while it
//! waits (BI-6): an `invoke_agent` call releases the caller's
//! [`RunPermit`](chatty_fabric::RunPermit), and the call that brings the
//! caller's outstanding count back to zero re-acquires it, in the endpoint's
//! queue, before its result is delivered — the result is what starts the
//! caller's next model call. So a sub-leader and its child can share a
//! budget-1 endpoint. A call dropped while it waits takes nothing and
//! delivers nothing.
//!
//! Every request — a call over a worker's connection, or the root's over
//! its direct handle — passes the broker gate before any effect
//! ([`super::gate`], ADR-0023, GT-0): the broker resolves the typed
//! [`Caller`] from the [`Peer`] that authenticated the request and the task
//! table, copies what the decision needs into a [`Snapshot`], and acts only
//! on the [`Grant`] [`decide`] returns, on the target it names. Every
//! decision is logged with the typed caller and the row it matched before
//! anything happens. A node calls from a run it serves, and its
//! `agent.invoke` names that run (GT-0b); a node with no open run is a
//! chainless `External`, refused everywhere.
//!
//! Before an `invoke_agent` call spawns, submits or permits anything, the
//! gate checks it (PL-S2): a node's call against the specs'
//! [`CallPolicy`] (`delegates_to`, `exposed`, `callers`; DP-1's
//! `may_call`), then every call against its [`CallChain`] (DP-2). The chain
//! is the named run's own, from the broker's task table, plus the callee:
//! a call frame says nothing about where its caller is, and anything extra
//! it carries is dropped when it is parsed. A call that would close a cycle
//! or go deeper than [`MAX_DEPTH`](chatty_fabric::MAX_DEPTH) ends with
//! [`CallError::Delegation`] and a refusal row; the model reads the typed
//! reason. The root's calls are checked against the spec the root runs as,
//! when it runs as one — a `--team` leader, an `--agent <spec>` root — and
//! refused the same way (AGE-745); a plain root's own tools decide whether
//! it may delegate at all, so the policy lets it call anyone.
//!
//! Then the budget (DP-3): what the caller has left is its chain's budget
//! narrowed by what the call says the caller has left of it (the caller's
//! own count of its turns and dollars spent, delegated usage included), and
//! a call with a limit used up ends with `budget_spent: turns|seconds|usd`
//! before anything is spawned. The callee runs under the tighter of that and
//! its own spec's budget, which its task frame carries. A callee still going
//! past its deadline (plus [`deadline_grace`]) is stopped: the call ends
//! with a failed result, never a hang.
//!
//! A root call hears about every run nested under it (TB-1): a run a
//! node's call starts, whose root call is listening, is asked for its
//! turns and tool events, and the broker forwards them — with the run's
//! text summarised to its length, its usage and its end — to the root
//! call's stream as [`CallEvent::Swarm`], tagged with the node and the
//! chain from the task table. The root call flushes them at most once per
//! [`FORWARD_INTERVAL`], one batch per node, and the last of them before
//! its result.
//!
//! The root can stop one run while the rest of the swarm keeps going (TB-7,
//! AGE-749): [`BrokerCalls::cancel`] names a node — or, for one of the
//! root's own callees the tree still knows only by its spec, that spec —
//! and the call that started it ends with a [`CANCELLED_BY_USER`] result.
//! Its worker is reaped as the call lets go of it, which closes its
//! connection and so drops every call it made: the subtree goes the way a
//! hung-up caller's does, permits and pending messages with it. The
//! caller's own run carries on, and a question or an approval the stopped
//! subtree was waiting on is withdrawn from wherever it waits.
//!
//! Every `invoke_agent` call writes one row to the broker's edge log when it
//! ends, every `send_message` call one message row, and every refused call
//! one refusal row. A stopped call's task row says `cancelled`. A task row
//! whose callee reported usage carries its price, or `unpriced`, when the
//! broker has a [`UsagePricer`]. `list_agents` reads the directory and is
//! not an edge between two nodes, so it writes none.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use chatty_fabric::wire::{AgentEntry, Opaque, TaskMetadata, WireProgress};
use chatty_fabric::{
    AgentOrigin, Answer, ApprovalRequest, ApprovalVerdict, AskReply, AskRequest, Asker,
    CANCELLED_BY_USER, CallChain, CallError, CallEvent, CallPolicy, CallRequest, CallResult,
    CallStream, CapturedConversation, ChildCall, Clock, ConversationScope, EdgeKind, EdgeLog,
    EdgeRow, FORWARD_INTERVAL, Handle, HandleKey, HandleOwner, HandleParty, HandleSnapshot,
    HandleStatus, HandleStore, HandleTicket, InvokeAgentOutcome, InvokeAgentParams, Message,
    MessageStatus, NodeId, NodeState, PendingList, ROOT_NAME, Refusal, RefusalReason, RunRoot,
    SavedConversation, SendMessageParams, Sender, SwarmBatcher, SwarmItem, Transport, UsagePricer,
    deadline_grace,
};
use futures::StreamExt;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, error, info, warn};

use super::gate::{
    self, Addressee, Admitter, BrokerRoot, Callee, Caller, Decision, Delivery, Grant, HandleCheck,
    InvokeTarget, NodeCaller, Owner, PostTo, Refused, Request, Snapshot, SpawnView, Unreadable,
};
use super::hosted::Hosted;
use super::protocol::{CallStamp, DelegatedTask, TaskState};
use super::recent_tasks::{RecentTasks, TaskRecord};
use super::registry::{ParticipantRegistry, ROOT_SCOPE, TaskUpdate};
use super::spawn_context::{self, Target};
use super::virtual_agent::VirtualAgent;
use crate::handlers::a2a_participant;

/// Who is on the other end of a request, as its transport authenticated
/// it: the root's direct handle, or the connection the broker made for a
/// node. The gate resolves the typed [`Caller`] from it and the task table,
/// per request (ADR-0023 § 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Peer {
    /// The in-process root, through its [`DirectTransport`].
    Root,
    /// A node, by the name its connection was admitted under.
    Node(String),
}

impl Peer {
    fn name(&self) -> &str {
        match self {
            Self::Root => ROOT_NAME,
            Self::Node(name) => name,
        }
    }
}

/// Whose pending list a message waits on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Recipient {
    /// The in-process root, which is not a node.
    Root,
    Node(NodeId),
    /// A node's mid-run list (TM-5): what the human or the node's owner
    /// sent it, which its next tool round takes. TM-2's delivery point a
    /// never reads it.
    MidRun(NodeId),
}

/// The broker's call path: the agents a call can reach, the messages
/// waiting for them, and the log it writes. Shared by every connection and
/// the root's direct handle.
pub struct BrokerCalls {
    registry: ParticipantRegistry,
    runners: Arc<BTreeMap<String, Arc<dyn VirtualAgent>>>,
    edges: Option<Arc<Mutex<EdgeLog>>>,
    /// Messages waiting for each recipient (tree messages), until the next
    /// `invoke_agent` result the recipient receives or its next run takes
    /// them (TM-2). Shared with each call's stream, which delivers on its
    /// result.
    pending: Arc<Mutex<HashMap<Recipient, PendingList>>>,
    /// Messages waiting for an idle handle, by its key (TM-4): the handle's next task opens with them. Its workers
    /// are fresh nodes, so no node's list could hold them.
    handle_pending: Arc<Mutex<HashMap<HandleKey, PendingList>>>,
    next_message: AtomicU64,
    /// The spec rules a call is checked against (PL-S2, AGE-745). Always
    /// one: a broker nobody gave a policy consults [`LocalPermissive`].
    policy: Policy,
    /// Prices a callee's reported usage for its task row (DP-3); `None`
    /// writes no price.
    pricer: Option<Arc<dyn UsagePricer>>,
    /// Each root call in flight, by its root task id: where the runs
    /// nested under it report (TB-1).
    swarm: Swarm,
    /// Every running call, by the node it runs: what
    /// [`cancel`](BrokerCalls::cancel) stops (TB-7).
    stops: Stops,
    /// Every approval waiting on the root, by the id this broker gave it
    /// (EN-2a).
    approvals: Approvals,
    /// The last approval id handed out.
    next_approval: AtomicU64,
    /// Every question waiting on a caller, by the id this broker gave it
    /// (EN-2b).
    questions: Questions,
    /// The last question id handed out.
    next_question: AtomicU64,
    /// Who called each node a call is running, by the node's name: where
    /// its questions go (EN-2b).
    routes: Routes,
    /// The binding, decision log and answer nonces of a hosted broker
    /// (HS-4a); `None` on a local one.
    hosted: Option<Hosted>,
    /// The resumable handles callers named (RC-3): their saved
    /// conversations and trees, and the queue each one's calls wait in.
    /// In this broker's memory only.
    handles: Arc<HandleStore>,
    /// How often a call waiting in a handle's queue tells its caller it is
    /// still alive (RC-3): the caller's stall watchdog hears nothing else
    /// while the call ahead of it runs.
    queued_heartbeat: std::time::Duration,
    /// The root conversation of each root call in flight, by its root task
    /// id: the conversation every run nested under it works for (RC-4).
    scopes: Scopes,
    /// The tasks this broker ran, live or finished within
    /// [`RECENT_TASKS`](super::recent_tasks::RECENT_TASKS): what `tasks/get`
    /// answers (RC-4).
    tasks: Arc<Mutex<RecentTasks>>,
    /// What the broker tells the time by (handles' idleness, recent tasks).
    clock: Clock,
    /// Runs after the idle check and before the push of a message to a
    /// handle, inside the pending lock (tests interleave a clear there).
    #[cfg(test)]
    before_handle_push: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
}

/// Root conversations by root task id.
type Scopes = Arc<Mutex<HashMap<String, ConversationScope>>>;

/// A root call's entry in [`BrokerCalls::scopes`], removed when the call
/// ends.
struct ScopeGuard {
    scopes: Scopes,
    root_task_id: String,
}

impl Drop for ScopeGuard {
    fn drop(&mut self) {
        locked(&self.scopes).remove(&self.root_task_id);
    }
}

/// A plain call's spawned worker: when its call ends, the handles it owns
/// end (RC-4).
struct OwnerGuard {
    handles: Arc<HandleStore>,
    handle_pending: Arc<Mutex<HashMap<HandleKey, PendingList>>>,
    edges: Option<Arc<Mutex<EdgeLog>>>,
    scope: ConversationScope,
    node: String,
}

impl Drop for OwnerGuard {
    fn drop(&mut self) {
        self.handles
            .owner_ended(&self.scope, &HandleParty::Node(self.node.clone()));
        drop_ended_handle_mail(&self.handles, &self.handle_pending, &self.edges);
    }
}

/// Lock `mutex`, past a poisoning panic: everything behind these locks is
/// plain owned data with no invariant a panic could leave half-kept.
fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Marks a task cancelled in the recent tasks when its call is dropped
/// before the task ended; a task that ended keeps its state.
struct TaskEnd {
    tasks: Arc<Mutex<RecentTasks>>,
    id: String,
    clock: Clock,
}

impl Drop for TaskEnd {
    fn drop(&mut self) {
        locked(&self.tasks).end(&self.id, TaskState::Canceled, (self.clock)());
    }
}

/// What an `agent.invoke` carries about handles and conversations into its
/// stream (RC-3, RC-4).
struct CallHandle {
    /// The caller's root conversation.
    scope: ConversationScope,
    /// The call's place on the handle it names; `None` for a plain call, or
    /// one to a registered participant (refused in the stream).
    ticket: Option<HandleTicket>,
    /// A root call's entry in the scopes table.
    root: Option<ScopeGuard>,
}

/// [`BrokerCalls`]' default interval between the heartbeats of a call
/// waiting in a handle's queue: chatty-core's `HEARTBEAT_INTERVAL`, far
/// below the caller's tool stall timeout. The embedder passes the scaled
/// one with [`BrokerCalls::with_queued_heartbeat`].
pub const QUEUED_HEARTBEAT: std::time::Duration = std::time::Duration::from_secs(30);

/// The delegation policy of a local broker nobody gave one: every caller,
/// the root included, may call every spec, and no spec brings a budget of
/// its own, so only the call chain (cycle, depth, the caller's budget)
/// limits a call. Right for a plain local root, whose own tools decide
/// whether it may delegate at all (AGE-745).
///
/// A named value, not a skipped check, so that nothing inherits it
/// silently. Its constructor is crate-private on purpose: only the local
/// and desktop builders here ([`BrokerCalls::new`],
/// [`BrokerCalls::with_policy`] given `None`) make one. The hosted broker
/// (HS-4a, AGE-685) takes a [`CallPolicy`] by value and must not be able to
/// build this one: without a real policy, a hosted broker does not start
/// (ADR-0021, Migration step 4).
#[derive(Debug)]
pub struct LocalPermissive(());

impl LocalPermissive {
    pub(crate) fn new() -> Self {
        Self(())
    }
}

impl CallPolicy for LocalPermissive {
    fn may_call(&self, _caller: &str, _callee: &str) -> Result<(), Refusal> {
        Ok(())
    }

    fn root_may_call(&self, _callee: &str) -> Result<(), Refusal> {
        Ok(())
    }
}

/// The policy a broker checks calls against: the local default by name, or
/// the one it was given.
enum Policy {
    LocalPermissive(LocalPermissive),
    Configured(Arc<dyn CallPolicy>),
}

impl Policy {
    fn get(&self) -> &dyn CallPolicy {
        match self {
            Policy::LocalPermissive(policy) => policy,
            Policy::Configured(policy) => policy.as_ref(),
        }
    }
}

impl BrokerCalls {
    pub fn new(
        registry: ParticipantRegistry,
        runners: Arc<BTreeMap<String, Arc<dyn VirtualAgent>>>,
        edges: Option<Arc<Mutex<EdgeLog>>>,
    ) -> Self {
        Self {
            registry,
            runners,
            edges,
            pending: Arc::default(),
            handle_pending: Arc::default(),
            #[cfg(test)]
            before_handle_push: Mutex::default(),
            next_message: AtomicU64::new(0),
            policy: Policy::LocalPermissive(LocalPermissive::new()),
            pricer: None,
            swarm: Arc::default(),
            stops: Arc::default(),
            approvals: Arc::default(),
            next_approval: AtomicU64::new(0),
            questions: Arc::default(),
            next_question: AtomicU64::new(0),
            routes: Arc::default(),
            hosted: None,
            handles: Arc::default(),
            queued_heartbeat: QUEUED_HEARTBEAT,
            scopes: Arc::default(),
            tasks: Arc::default(),
            clock: Arc::new(std::time::SystemTime::now),
        }
    }

    /// Tell the time by `clock`: a handle's idleness and how long a
    /// finished task is answered for (tests move a fake one).
    #[cfg(test)]
    pub(crate) fn with_clock(mut self, clock: Clock) -> Self {
        self.handles = Arc::new(HandleStore::with_clock(clock.clone()));
        self.clock = clock;
        self
    }

    /// The broker's handles (tests read them).
    #[cfg(test)]
    pub(crate) fn handles(&self) -> &HandleStore {
        &self.handles
    }

    /// The live handles of `scope` with the messages waiting for each, for
    /// the roster (RO-4).
    pub fn handle_rows(&self, scope: &ConversationScope) -> Vec<HandleSnapshot> {
        let listing = self.handles.listing(scope);
        let pending = locked(&self.handle_pending);
        listing
            .into_iter()
            .map(|row| {
                let waiting = pending
                    .get(&HandleKey::new(scope.clone(), row.name.clone()))
                    .map_or(0, PendingList::len);
                HandleSnapshot {
                    owner: match row.owner.owner() {
                        HandleParty::Root => ROOT_NAME.to_string(),
                        HandleParty::Handle(name) | HandleParty::Node(name) => name.clone(),
                    },
                    busy: row.busy,
                    pending_messages: u32::try_from(waiting).unwrap_or(u32::MAX),
                    idle_for_s: row.idle_for.as_secs(),
                    agent: row.agent,
                    tree: row.tree,
                    name: row.name,
                }
            })
            .collect()
    }

    /// The root conversation `scope` ended (RC-4): every handle of it ends,
    /// its saved conversation deleted.
    pub fn end_conversation(&self, scope: &ConversationScope) {
        self.handles.end_conversation(scope);
        self.drop_ended_handle_mail();
    }

    /// Drop what waits for handles that are no longer live, one `dropped`
    /// row per message (TM-4).
    fn drop_ended_handle_mail(&self) {
        drop_ended_handle_mail(&self.handles, &self.handle_pending, &self.edges);
    }

    /// End the handle `name` of `peer`'s conversation for its owner (RC-4):
    /// the gate's handle rule decides, and the handle's saved conversation
    /// is deleted; its tree stays (ADR-0017). `scope` is the root's
    /// conversation, for a root `peer`; `run` is the open run a node drops
    /// it from, which names its conversation, as an `agent.invoke`'s does.
    pub fn drop_handle(
        &self,
        peer: &Peer,
        scope: Option<&ConversationScope>,
        run: Option<&str>,
        name: &str,
    ) -> Result<(), CallError> {
        let caller = self.resolve(peer);
        let request = Request::DropHandle { name, run };
        match self.gate_in(peer, scope, &caller, &request).outcome {
            Ok(_) => {
                let key = HandleKey::new(self.conversation_of(peer, scope, run), name);
                self.handles.drop_handle(&key);
                // The handle's own, and those of the handles it owned.
                drop_handle_mail(&self.handle_pending, &self.edges, &key);
                self.drop_ended_handle_mail();
                Ok(())
            }
            Err(refused) => {
                let error = refused.to_call_error();
                self.log_refusal(peer, "handle.drop", &error.to_string());
                Err(error)
            }
        }
    }

    /// A2A `tasks/get` for the root of `scope` (RC-4): the task `id` of
    /// that conversation, live or finished within
    /// [`RECENT_TASKS`](super::recent_tasks::RECENT_TASKS), as an A2A
    /// `Task`; its `contextId` is the handle it ran under. `None` for a
    /// task this root process never ran for the conversation, or one that
    /// finished longer ago.
    pub fn tasks_get(
        &self,
        scope: Option<&ConversationScope>,
        id: &str,
    ) -> Result<Option<serde_json::Value>, CallError> {
        self.root_request(&Request::TaskGet { id })?;
        let scope = self.conversation_of(&Peer::Root, scope, None);
        Ok(locked(&self.tasks)
            .get(id, &scope, (self.clock)())
            .map(|record| record.to_a2a(id)))
    }

    /// A hosted broker's call path (HS-4a): `policy` is required, so the
    /// local default is never inherited, every decision is written to
    /// `hosted`'s log before its effect, and the only root is the hosted
    /// client its binding names.
    pub(crate) fn new_hosted(
        registry: ParticipantRegistry,
        runners: Arc<BTreeMap<String, Arc<dyn VirtualAgent>>>,
        edges: Option<Arc<Mutex<EdgeLog>>>,
        policy: Arc<dyn CallPolicy>,
        hosted: Hosted,
    ) -> Self {
        Self {
            policy: Policy::Configured(policy),
            hosted: Some(hosted),
            ..Self::new(registry, runners, edges)
        }
    }

    /// The hosted state, on a hosted broker.
    pub(crate) fn hosted_state(&self) -> Option<&Hosted> {
        self.hosted.as_ref()
    }

    /// Log a refusal of a loopback HTTP request naming `what` — a role, a
    /// node, a handle or the swarm directory (BI-7). Nothing is on the tree
    /// yet for a squatting attempt like this, so `from` is a description of
    /// the peer, as `edge_log_schema_golden` already establishes for a
    /// refusal that never became a node.
    pub(crate) fn log_loopback_refusal(&self, what: &str) {
        let Some(log) = self.edges.as_ref() else {
            return;
        };
        let row = EdgeRow {
            ts: EdgeRow::now_ms(),
            kind: EdgeKind::Refusal,
            from: "loopback caller".to_string(),
            to: what.to_string(),
            scope: None,
            run: None,
            chain: Vec::new(),
            bytes: 0,
            outcome: "refused: fabric: roles are reached over the worker connection".to_string(),
            usd: None,
            root_task_id: None,
            names_sibling: None,
            sibling_names: None,
        };
        let mut log = log.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(error) = log.append(&row) {
            warn!(%error, "Could not write a loopback-refusal edge-log row");
        }
    }

    /// Check every call, the root's included, against `policy` before
    /// anything is spawned. `None` is [`LocalPermissive`], by name.
    pub fn with_policy(mut self, policy: Option<Arc<dyn CallPolicy>>) -> Self {
        self.policy = match policy {
            Some(policy) => Policy::Configured(policy),
            None => Policy::LocalPermissive(LocalPermissive::new()),
        };
        self
    }

    /// Decide one of the local root's own requests (ADR-0023 § 3's local
    /// root row) before its effect.
    fn root_request(&self, request: &Request<'_>) -> Result<(), CallError> {
        self.root_request_as(&Caller::Root, request)
    }

    /// Decide one of the root's own requests as `caller`: the local root,
    /// or a hosted broker's client (HS-4a).
    pub(crate) fn root_request_as(
        &self,
        caller: &Caller,
        request: &Request<'_>,
    ) -> Result<(), CallError> {
        self.gate(&Peer::Root, caller, request)
            .outcome
            .map(|_| ())
            .map_err(|refused| refused.to_call_error())
    }

    /// Price each callee's reported usage on its task row with `pricer`.
    /// How often a call queued on a handle sends its caller a heartbeat
    /// (RC-3); `None` keeps [`QUEUED_HEARTBEAT`].
    pub fn with_queued_heartbeat(mut self, every: Option<std::time::Duration>) -> Self {
        if let Some(every) = every.filter(|every| !every.is_zero()) {
            self.queued_heartbeat = every;
        }
        self
    }

    pub fn with_pricer(mut self, pricer: Option<Arc<dyn UsagePricer>>) -> Self {
        self.pricer = pricer;
        self
    }

    /// Run `request` as `peer`. The stream is the call: progress, then one
    /// result or error. Dropping it cancels whatever the call started.
    ///
    /// Decided first, here and before anything else (ADR-0023 § 1): a
    /// refused call spawns, submits and queues nothing, and does not touch
    /// the caller's permit either (PL-S2).
    pub fn call(&self, peer: Peer, request: CallRequest) -> CallStream {
        self.call_in(peer, None, request)
    }

    /// [`call`](Self::call) from the root of the conversation `scope`
    /// (RC-4): its handles are that conversation's. `None` is the broker's
    /// one default conversation.
    pub fn call_in(
        &self,
        peer: Peer,
        scope: Option<&ConversationScope>,
        request: CallRequest,
    ) -> CallStream {
        let caller = self.resolve(&peer);
        self.call_as_in(peer, scope, caller, request)
    }

    /// Run `request` as `caller`, whom `peer`'s transport authenticated:
    /// [`call`](Self::call) for a peer the broker resolves itself, and a
    /// hosted broker's client (HS-4a), which its API resolved.
    pub(crate) fn call_as(&self, peer: Peer, caller: Caller, request: CallRequest) -> CallStream {
        self.call_as_in(peer, None, caller, request)
    }

    fn call_as_in(
        &self,
        peer: Peer,
        scope: Option<&ConversationScope>,
        caller: Caller,
        request: CallRequest,
    ) -> CallStream {
        match request {
            CallRequest::InvokeAgent(params) => {
                let (decision, checked) =
                    self.gate_checked(&peer, scope, &caller, &Request::Invoke(&params));
                let mut edge = EdgeGuard {
                    log: self.edges.clone(),
                    from: peer.name().to_string(),
                    to: params.agent.clone(),
                    chain: calling_chain(&caller, &params),
                    bytes: params.prompt.len() as u64,
                    outcome: None,
                    usd: None,
                    root_task_id: None,
                    sibling_names: None,
                };
                let (target, stamp) = match decision.outcome {
                    Ok(Grant::Invoke { target, stamp }) => (target, stamp),
                    Ok(other) => unreachable!("agent.invoke granted as {other:?}"),
                    Err(refused) => {
                        edge.refused(&refusal_row(&refused));
                        return refusal_stream(refused.to_call_error());
                    }
                };
                edge.root_task_id = Some(stamp.chain.root_task_id.clone());
                // A root call names the conversation its runs work for
                // (RC-4); a node's is its run's.
                let conversation = self.conversation_of(&peer, scope, params.run.as_deref());
                let root = match &peer {
                    Peer::Root => {
                        let root_task_id = stamp.chain.root_task_id.clone();
                        locked(&self.scopes).insert(root_task_id.clone(), conversation.clone());
                        Some(ScopeGuard {
                            scopes: self.scopes.clone(),
                            root_task_id,
                        })
                    }
                    Peer::Node(_) => None,
                };
                // The call joins the handle it names as the gate read it
                // (RC-4): a free name becomes a handle its caller owns.
                let ticket = match (checked, &target) {
                    (
                        HandleCheck::Named {
                            name,
                            status: expected,
                            ..
                        },
                        InvokeTarget::Spawn { .. },
                    ) => {
                        let key = HandleKey::new(conversation.clone(), name.as_str());
                        let owner = self.owner_line(&peer, &conversation);
                        match self.handles.begin(key, owner, &expected) {
                            Ok(ticket) => Some(ticket),
                            Err(_) => {
                                let error = CallError::Refused(format!(
                                    "handle '{name}' changed while the call was decided; call again"
                                ));
                                edge.refused(&error.to_string());
                                return refusal_stream(error);
                            }
                        }
                    }
                    _ => None,
                };
                let handle = CallHandle {
                    scope: conversation,
                    ticket,
                    root,
                };
                // Released now, before the callee queues for a slot that
                // may be this very one.
                let child = match &peer {
                    Peer::Node(name) => self.registry.node_permit(name).map(|p| p.child_call()),
                    Peer::Root => None,
                };
                let call = self.invoke(peer, params, edge, stamp, target, handle);
                match child {
                    Some(child) => gated(child, call),
                    None => call,
                }
            }
            CallRequest::ListAgents => match self.gate(&peer, &caller, &Request::List).outcome {
                Ok(_) => futures::stream::iter([Ok(CallEvent::Result(CallResult::Agents(
                    self.directory(),
                )))])
                .boxed(),
                Err(refused) => {
                    let error = refused.to_call_error();
                    self.log_refusal(&peer, "agent.list", &error.to_string());
                    refusal_stream(error)
                }
            },
            CallRequest::SendMessage(params) => {
                let status = self.send_message(&peer, &caller, params);
                futures::stream::iter([Ok(CallEvent::Result(CallResult::Posted(status)))]).boxed()
            }
            CallRequest::TakeMessages => match self.gate(&peer, &caller, &Request::Take).outcome {
                Ok(_) => {
                    let messages = self.take_mid_run(&peer);
                    futures::stream::iter([Ok(CallEvent::Result(CallResult::Messages(messages)))])
                        .boxed()
                }
                Err(refused) => {
                    let error = refused.to_call_error();
                    self.log_refusal(&peer, "mailbox.take", &error.to_string());
                    refusal_stream(error)
                }
            },
        }
    }

    /// The typed caller `peer` is for this request (ADR-0023 § 2): the
    /// root, or the node with the runs it serves — a node with none, or a
    /// name no node was admitted under, is a chainless `External`.
    fn resolve(&self, peer: &Peer) -> Caller {
        let Peer::Node(name) = peer else {
            return Caller::Root;
        };
        match self.registry.open_runs_of(name) {
            Some((spec, runs)) if !runs.is_empty() => Caller::Node(NodeCaller {
                name: name.clone(),
                spec,
                runs,
            }),
            _ => Caller::External(Admitter::Chainless),
        }
    }

    /// The root conversation `peer` calls for (RC-4): the root's own —
    /// `scope`, or the broker's default one — or, for a node, the one its
    /// run `run` hangs from. A run no root call in flight started gets a
    /// conversation of its own, which shares nothing.
    fn conversation_of(
        &self,
        peer: &Peer,
        scope: Option<&ConversationScope>,
        run: Option<&str>,
    ) -> ConversationScope {
        let name = match peer {
            Peer::Root => {
                return scope
                    .cloned()
                    .unwrap_or_else(|| ConversationScope::new(ROOT_SCOPE));
            }
            Peer::Node(name) => name,
        };
        let root_task_id = self.registry.open_runs_of(name).and_then(|(_, runs)| {
            runs.into_iter()
                .find(|open| Some(open.name.as_str()) == run)
                .map(|open| open.chain.root_task_id)
        });
        match root_task_id {
            Some(id) => locked(&self.scopes)
                .get(&id)
                .cloned()
                .unwrap_or_else(|| ConversationScope::new(format!("run:{id}"))),
            None => ConversationScope::new(format!("node:{name}")),
        }
    }

    /// Who `peer` is to a handle of `scope` (RC-4): the root, the handle
    /// whose task it runs, or itself.
    fn handle_party(&self, peer: &Peer, scope: &ConversationScope) -> HandleParty {
        match peer {
            Peer::Root => HandleParty::Root,
            Peer::Node(name) => match self.handles.served_by(name) {
                Some(key) if key.scope == *scope => HandleParty::Handle(key.name),
                _ => HandleParty::Node(name.clone()),
            },
        }
    }

    /// The root the runs of this broker hang from (ADR-0023 § 2): the
    /// human's own on a local or hosted-root broker; on a typed-root
    /// broker, the `External` key's owner it was bound to, or a `Remote`
    /// peer's.
    fn run_root(&self) -> RunRoot {
        match self.hosted.as_ref().map(|hosted| &hosted.binding.root) {
            None | Some(BrokerRoot::Hosted) => RunRoot::Owner,
            Some(BrokerRoot::Typed {
                key_owner: Some(key),
            }) => RunRoot::External { key: key.clone() },
            Some(BrokerRoot::Typed { key_owner: None }) => RunRoot::Remote,
        }
    }

    /// The idle handle `name` that `peer` may message (TM-4): one of the
    /// conversations `peer` works in holds it live and idle with a saved
    /// conversation, and `peer` is its owner or one of the owner's
    /// ancestors ([`HandleOwner::admits`]). Only a node has handles to
    /// message.
    ///
    /// `run` is the run the post names. With it, only that run's scope is
    /// checked, so a node with runs in two conversations never reaches the
    /// other conversation's handle of the same name; one that is not an
    /// open run of `peer` reaches nothing. Without it (an older worker),
    /// the scopes are the union over every run `peer` has open.
    fn idle_handle_of(&self, peer: &Peer, name: &str, run: Option<&str>) -> Option<HandleKey> {
        let Peer::Node(node) = peer else {
            return None;
        };
        let runs = self
            .registry
            .open_runs_of(node)
            .map_or_else(Vec::new, |(_, runs)| runs);
        let run_scope = |run: &super::gate::OpenRun| {
            locked(&self.scopes)
                .get(&run.chain.root_task_id)
                .cloned()
                .unwrap_or_else(|| {
                    ConversationScope::new(format!("run:{}", run.chain.root_task_id))
                })
        };
        let scopes = match run {
            Some(named) => vec![run_scope(runs.iter().find(|open| open.name == named)?)],
            None => {
                let mut scopes = vec![ConversationScope::new(format!("node:{node}"))];
                if let Some(key) = self.handles.served_by(node) {
                    scopes.push(key.scope);
                }
                scopes.extend(runs.iter().map(run_scope));
                scopes
            }
        };
        let root = self.run_root();
        scopes.into_iter().find_map(|scope| {
            let key = HandleKey::new(scope, name);
            let HandleStatus::Live(owner) = self.handles.status(&key) else {
                return None;
            };
            let party = self.handle_party(peer, &key.scope);
            (owner.admits(&root, &party) && self.handles.is_idle(&key)).then_some(key)
        })
    }

    /// The owner of a handle `peer` starts in `scope`, followed by its
    /// ancestors (RC-4): a handle's worker by its handle's line, a node by
    /// the nodes that own it up to the root, each as the handle it runs
    /// for, if it runs for one.
    fn owner_line(&self, peer: &Peer, scope: &ConversationScope) -> HandleOwner {
        let root = self.run_root();
        let mut party = self.handle_party(peer, scope);
        let owner = party.clone();
        let mut ancestors = Vec::new();
        loop {
            let up = match &party {
                HandleParty::Root => break,
                HandleParty::Handle(name) => {
                    if let HandleStatus::Live(line) =
                        self.handles.status(&HandleKey::new(scope.clone(), name))
                    {
                        // A handle's line starts at its owner, not at
                        // itself: all of it is above this one.
                        ancestors.extend(line.line);
                    }
                    break;
                }
                HandleParty::Node(name) => match self.registry.node_and_owner(name) {
                    Some((_, Some(owner))) => {
                        self.handle_party(&Peer::Node(owner.name().as_str().to_string()), scope)
                    }
                    Some((_, None)) | None => HandleParty::Root,
                },
            };
            ancestors.push(up.clone());
            party = up;
        }
        HandleOwner::new(root, owner, ancestors)
    }

    /// What [`decide`](gate::decide) reads for `request` from `peer`: the
    /// policy, the clock, the callee and the sender's owner, copied out of
    /// the registry and the runners. [`Unreadable`] when the registry does
    /// not add up.
    fn snapshot(
        &self,
        peer: &Peer,
        scope: Option<&ConversationScope>,
        request: &Request<'_>,
    ) -> Result<Snapshot<'_>, Unreadable> {
        let callee = match request {
            Request::Invoke(params) => self.callee(peer, params)?,
            _ => Callee::None,
        };
        let owner = match (request, peer) {
            (Request::Post(_), Peer::Node(name)) => match self.registry.node_and_owner(name) {
                None => Owner::None,
                Some((_, None)) => Owner::Root,
                Some((_, Some(owner))) => Owner::Node {
                    id: owner.id(),
                    name: owner.name().as_str().to_string(),
                    ended: owner.state() == NodeState::Ended,
                },
            },
            _ => Owner::None,
        };
        let addressee = match request {
            Request::Post(params) => match self.registry.node_and_owner(&params.to) {
                None if self
                    .idle_handle_of(peer, &params.to, params.run.as_deref())
                    .is_some() =>
                {
                    Addressee::Handle
                }
                None => Addressee::None,
                Some((node, owner)) => Addressee::Node {
                    id: node.id(),
                    owner: owner.map(|owner| owner.name().as_str().to_string()),
                    ended: node.state() == NodeState::Ended,
                },
            },
            _ => Addressee::None,
        };
        let answer_nonce = match (request, self.hosted.as_ref()) {
            (Request::Answer { id, .. } | Request::AnswerApproval { id, .. }, Some(hosted)) => {
                hosted.nonce_of(id)
            }
            _ => None,
        };
        let named = match request {
            Request::Invoke(params) => params
                .handle
                .as_deref()
                .map(|name| (name, params.run.as_deref())),
            Request::DropHandle { name, run } => Some((*name, *run)),
            _ => None,
        };
        let handle = match named {
            None => HandleCheck::None,
            Some((name, run)) => {
                let conversation = self.conversation_of(peer, scope, run);
                HandleCheck::Named {
                    name: name.to_string(),
                    party: self.handle_party(peer, &conversation),
                    root: self.run_root(),
                    status: self.handles.status(&HandleKey::new(conversation, name)),
                }
            }
        };
        Ok(Snapshot {
            policy: self.policy.get(),
            now: std::time::SystemTime::now(),
            root_task_id: uuid::Uuid::new_v4().to_string(),
            callee,
            owner,
            addressee,
            binding: self.hosted.as_ref().map(|hosted| &hosted.binding),
            answer_nonce,
            handle,
        })
    }

    /// Who `params.agent` names: a registered participant (by its node
    /// name), a virtual agent, or nobody. A registered name wins.
    fn callee(&self, peer: &Peer, params: &InvokeAgentParams) -> Result<Callee, Unreadable> {
        if let Some(spec) = self.registry.registered_spec(&params.agent) {
            let spec = spec.ok_or_else(|| {
                Unreadable(format!(
                    "participant '{}' is registered with no admitted node",
                    params.agent
                ))
            })?;
            return Ok(Callee::Node {
                name: params.agent.clone(),
                spec,
            });
        }
        let Some(runner) = self.runners.get(&params.agent) else {
            return Ok(Callee::Unknown);
        };
        let target = Target::of(runner.as_ref());
        // A node no runner recorded a context for is the root's.
        let own = match peer {
            Peer::Node(name) => self.registry.node_context(name),
            Peer::Root => None,
        }
        .unwrap_or_else(|| spawn_context::root(&self.runners, &target));
        let inside_own_tree = match (
            params
                .spawn_context
                .as_ref()
                .and_then(|context| context.workspace_root.as_deref()),
            own.workspace_root.as_deref(),
        ) {
            (Some(root), Some(tree)) => spawn_context::lies_inside(root, tree),
            _ => false,
        };
        Ok(Callee::Runner(SpawnView {
            target,
            own,
            inside_own_tree,
        }))
    }

    /// Decide `request` from `caller` (who `peer` resolved to), and log the
    /// outcome with the typed caller and the row it matched, before any
    /// effect. An internal error is alarmed.
    fn gate(&self, peer: &Peer, caller: &Caller, request: &Request<'_>) -> Decision {
        self.gate_in(peer, None, caller, request)
    }

    /// [`gate`](Self::gate) for a root `peer` calling from the
    /// conversation `scope` (RC-4).
    fn gate_in(
        &self,
        peer: &Peer,
        scope: Option<&ConversationScope>,
        caller: &Caller,
        request: &Request<'_>,
    ) -> Decision {
        self.gate_checked(peer, scope, caller, request).0
    }

    /// [`gate_in`](Self::gate_in), with the handle the decision read: a
    /// call that joins a handle joins it as the gate saw it (RC-4).
    fn gate_checked(
        &self,
        peer: &Peer,
        scope: Option<&ConversationScope>,
        caller: &Caller,
        request: &Request<'_>,
    ) -> (Decision, HandleCheck) {
        let snapshot = self.snapshot(peer, scope, request);
        let handle = snapshot
            .as_ref()
            .map(|snapshot| snapshot.handle.clone())
            .unwrap_or(HandleCheck::None);
        let mut decision = gate::decide(caller, request, &snapshot);
        // A hosted broker writes every decision before its effect, and a
        // write that fails refuses (ADR-0023 § 7): an unlogged grant on a
        // hosted broker is an internal error. A local broker's log is the
        // tracing line below, which cannot fail.
        if let Some(hosted) = self.hosted.as_ref()
            && let Err(why) = hosted.record(caller, &decision)
        {
            decision.outcome = Err(Refused::Internal(format!(
                "the decision log write failed: {why}"
            )));
        }
        match &decision.outcome {
            Ok(_) => debug!(target: "chatty::gate", %caller, row = %decision.row, "granted"),
            Err(Refused::Internal(why)) => {
                error!(target: "chatty::gate", %caller, row = %decision.row, %why, "refused: internal")
            }
            Err(refused) => {
                warn!(target: "chatty::gate", %caller, row = %decision.row, refused = %refused.to_call_error(), "refused")
            }
        }
        (decision, handle)
    }

    /// Log one refusal row for a request that is not an edge between two
    /// nodes: `what` names what it asked for.
    fn log_refusal(&self, peer: &Peer, what: &str, outcome: &str) {
        EdgeGuard {
            log: self.edges.clone(),
            from: peer.name().to_string(),
            to: what.to_string(),
            chain: Vec::new(),
            bytes: 0,
            outcome: None,
            usd: None,
            root_task_id: None,
            sibling_names: None,
        }
        .refused(outcome);
    }

    /// Every agent a call can address, as the aggregated agent card lists
    /// them: connected participants, then virtual agents, each with its
    /// origin (ADR-0011 C5).
    fn directory(&self) -> Vec<AgentEntry> {
        let participants = self
            .registry
            .agents()
            .into_iter()
            .map(|agent| AgentEntry::from_card(&agent.card, agent.origin));
        let runners = self
            .runners
            .values()
            .map(|runner| AgentEntry::from_card(&runner.agent_card(), AgentOrigin::Local));
        participants.chain(runners).collect()
    }
}

/// `call` with its caller's permit re-acquired before its result (or error)
/// is delivered — at once unless it is the caller's last outstanding call.
///
/// The callee's stream is dropped before the wait: that reaps the callee's
/// worker and frees its permit, which a callee on the caller's endpoint is
/// holding.
fn gated(child: ChildCall, mut call: CallStream) -> CallStream {
    async_stream::stream! {
        while let Some(event) = call.next().await {
            if matches!(event, Ok(CallEvent::Result(_)) | Err(_)) {
                drop(call);
                child.finish().await;
                yield event;
                return;
            }
            yield event;
        }
        // No result at all: the connection reports that as a failed call,
        // which starts the caller's next model call just the same.
        drop(call);
        child.finish().await;
    }
    .boxed()
}

/// What a granted `agent.invoke` does: hand its task to the registered
/// participant it names, or spawn a worker of the runner it names.
enum Effect {
    Submit(String),
    Spawn(Arc<dyn VirtualAgent>),
}

/// A call that ends, refused, with `error`.
fn refusal_stream(error: CallError) -> CallStream {
    futures::stream::iter([Err(error)]).boxed()
}

/// The outcome a refused `agent.invoke`'s row records, as it did before the
/// gate: `unknown agent`, the delegation refusal, or the call's error.
fn refusal_row(refused: &Refused) -> String {
    match refused {
        Refused::UnknownAgent(_) => "unknown agent".to_string(),
        Refused::Delegation(refusal) => refusal.to_string(),
        Refused::Roster(_)
        | Refused::SpawnContext(_)
        | Refused::Message(_)
        | Refused::Handle(_)
        | Refused::Caller(_)
        | Refused::Internal(_) => refused.to_call_error().to_string(),
    }
}

/// The chain an `agent.invoke` is made from, as its row records it: the
/// root's, or the named run's. Empty for a call from no run of the
/// caller's.
fn calling_chain(caller: &Caller, params: &InvokeAgentParams) -> Vec<String> {
    match caller {
        Caller::Root | Caller::HostedRoot(_) => vec![ROOT_NAME.to_string()],
        Caller::Node(node) => node
            .runs
            .iter()
            .find(|run| Some(run.name.as_str()) == params.run.as_deref())
            .map(|run| run.chain.chain.clone())
            .unwrap_or_default(),
        Caller::Remote(_) | Caller::External(_) => Vec::new(),
    }
}

/// The result of an `agent.invoke` request whose task ended in `state`,
/// carrying the caller's waiting `messages`. Only a failure is a failure: a
/// task that was cancelled from its own side reads as it does to an A2A
/// caller.
fn outcome(
    state: TaskState,
    response: String,
    message: Option<String>,
    metadata: Option<TaskMetadata>,
    messages: Vec<String>,
) -> CallResult {
    let success = state != TaskState::Failed;
    CallResult::Invoked(InvokeAgentOutcome {
        success,
        response,
        error: if success { None } else { message },
        metadata: metadata.map(Box::new),
        messages,
        cancelled_by_user: false,
        handle: None,
        behind_by: None,
    })
}

/// A handle starts a task: take what was sent to it, oldest first, and give
/// the senders their allowance back (TM-4).
fn start_handle_run(
    pending: &Mutex<HashMap<HandleKey, PendingList>>,
    key: &HandleKey,
) -> Vec<Message> {
    locked(pending)
        .get_mut(key)
        .map(|list| {
            list.start_run();
            list.take_all()
        })
        .unwrap_or_default()
}

/// The in-process root's [`Transport`]: calls run straight on its broker,
/// with no socket and no HTTP hop.
pub struct DirectTransport {
    calls: Arc<BrokerCalls>,
    /// The root conversation calling through it (RC-4); `None` is the
    /// broker's one default conversation.
    scope: Option<ConversationScope>,
}

impl DirectTransport {
    pub fn new(calls: Arc<BrokerCalls>) -> Self {
        Self { calls, scope: None }
    }

    /// A2A `tasks/get` for this root's conversation (RC-4); see
    /// [`BrokerCalls::tasks_get`].
    pub fn tasks_get(&self, id: &str) -> Result<Option<serde_json::Value>, CallError> {
        self.calls.tasks_get(self.scope.as_ref(), id)
    }
}

#[async_trait::async_trait]
impl Transport for DirectTransport {
    async fn call(&self, req: CallRequest) -> Result<CallStream, CallError> {
        Ok(self.calls.call_in(Peer::Root, self.scope.as_ref(), req))
    }

    /// The same broker, for the root of the conversation `scope`: its
    /// handles are that conversation's alone (RC-4).
    fn for_conversation(&self, scope: &ConversationScope) -> Option<Arc<dyn Transport>> {
        Some(Arc::new(Self {
            calls: self.calls.clone(),
            scope: Some(scope.clone()),
        }))
    }

    /// The root's answers to a question the broker delivered (EN-2b).
    async fn answer(&self, id: &str, answers: Vec<Answer>) -> Result<(), CallError> {
        self.calls
            .root_request(&Request::Answer { id, nonce: None })?;
        self.calls.answer_question(id, answers)
    }

    /// The root's answer to an approval the broker delivered (EN-2a).
    async fn approve(&self, id: &str, verdict: ApprovalVerdict) -> Result<(), CallError> {
        self.calls
            .root_request(&Request::AnswerApproval { id, nonce: None })?;
        self.calls.answer_approval(id, verdict)
    }

    /// The handles of the root conversation `scope` (RO-4): the store's
    /// rows with the mail waiting for each.
    fn handles(&self, scope: &ConversationScope) -> Vec<HandleSnapshot> {
        self.calls.handle_rows(scope)
    }

    /// The root's next user turn is starting: its messages, for the turn
    /// to open with (delivery point b).
    fn take_run_messages(&self) -> Vec<String> {
        match self.calls.root_request(&Request::TakeRunMessages) {
            Ok(()) => self.calls.start_run(&Peer::Root),
            Err(_) => Vec::new(),
        }
    }

    /// The root stops one run of its swarm (TB-7).
    fn cancel(&self, node: &str) -> Result<(), CallError> {
        self.calls.root_request(&Request::Cancel { node })?;
        self.calls.cancel(node)
    }
}

#[path = "calls_approvals.rs"]
mod approvals;
use approvals::Approvals;

#[path = "calls_questions.rs"]
mod questions;
use questions::{Hop, Questions, Route, RouteGuard, Routes};

#[path = "calls_stops.rs"]
mod stops;
use stops::{NEXT_STOPPABLE, Stops, stop_subtree, stoppable};

#[path = "calls_swarm.rs"]
mod swarm;
use swarm::{Listening, Reporting, Swarm, ToRoot, next_nested, sleep_until_cut};

#[path = "calls_mail.rs"]
mod mail;
use mail::{
    EdgeGuard, Undelivered, deliver, drop_ended_handle_mail, drop_handle_mail, write_dropped,
};

#[path = "calls_messaging.rs"]
mod messaging;

#[path = "calls_invoke.rs"]
mod invoke;

#[cfg(test)]
#[path = "calls_tests.rs"]
mod tests;

#[cfg(all(test, unix))]
#[path = "swarm_forwarding_tests.rs"]
mod swarm_forwarding_tests;

#[cfg(all(test, unix))]
#[path = "task_tree_tests.rs"]
mod task_tree_tests;

#[cfg(all(test, unix))]
#[path = "root_approval_tests.rs"]
mod root_approval_tests;

#[cfg(all(test, unix))]
#[path = "question_relay_tests.rs"]
mod question_relay_tests;

#[cfg(all(test, unix))]
#[path = "gate_broker_tests.rs"]
mod gate_broker_tests;

#[cfg(test)]
#[path = "handle_broker_tests.rs"]
mod handle_broker_tests;
