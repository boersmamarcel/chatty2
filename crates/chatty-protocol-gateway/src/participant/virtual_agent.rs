//! An agent the broker publishes that has no participant until a task
//! arrives.
//!
//! A registered participant is a live connection: it exists first and is
//! addressed second. A *virtual* agent is the other order — the broker
//! advertises a card, and only when a task is addressed to it does something
//! come into existence to serve that task, register over the participant
//! socket, and be reaped afterwards. Past registration the two are the same
//! code, which is why a caller cannot tell them apart.
//!
//! Making that something is not this crate's business. On the desktop it is
//! a child process ([`LocalRunner`](super::LocalRunner), ADR-0011 C2); hosted
//! it is a Firecracker microVM leased for the turn, which lives in hive
//! because the Firecracker control plane does (AGE-307, C8). The broker only
//! knows that it can ask for a worker, that the worker will show up in the
//! registry under the name it is told, and that dropping the handle reaps
//! whatever was made.

use std::future::Future;
use std::pin::Pin;

use anyhow::Result;
use serde_json::Value;

use super::protocol::{DelegatedTask, ParticipantCard};
use super::registry::{ParticipantRegistry, TaskStream};

/// The worker behind one task, reaped when this is dropped.
///
/// Reaping on `Drop` rather than on an explicit call is deliberate: the task
/// ends on several paths — completion, the caller hanging up, the broker
/// shutting down — and an orphaned worker holding a process, a worktree or a
/// lease is the failure every one of them shares.
pub trait WorkerHandle: Send {
    /// The participant name this worker registered under.
    fn name(&self) -> &str;

    /// The task it was given, once it has been submitted.
    fn task_id(&self) -> Option<&str>;

    /// Record how the task ended, before the handle is dropped.
    ///
    /// `metadata` is the terminal status's, which is where a worker's token
    /// usage rides back (A2A has no field for it, so the task protocol does
    /// not carry accounting). It is handed over here because this is the one
    /// moment both halves of a turn's cost are known in the same place: the
    /// worker reported the tokens and the host knows what the worker cost to
    /// run. ADR-0010's ledger wants both as line items on one turn.
    ///
    /// What that buys depends on the worker: a committed worktree locally, a
    /// billed lease hosted.
    fn finish(&mut self, succeeded: bool, metadata: Option<&chatty_fabric::wire::TaskMetadata>);

    /// What the *runner* — not the worker — can say about the finished
    /// task: the branch, the diff stat, the commit count and the team's
    /// verification result (ADR-0011 C12, AGE-406).
    ///
    /// Awaited once, after [`finish`](Self::finish) and before the caller
    /// sees a terminal event, because that is the only moment at which the
    /// workspace is final and something is still listening. Collecting it
    /// is the implementation's business — locally it commits the worktree
    /// and reads git back.
    ///
    /// `None` when there is nothing to report: the default, every worker
    /// whose workspace was never isolated, and — deliberately — a branch
    /// with no commits on it, so a read-only reviewer is never handed
    /// something to merge.
    fn evidence(&mut self) -> EvidenceFuture {
        Box::pin(std::future::ready(None))
    }

    /// The tree this worker works in, when its runner gave it one of its
    /// own: what a handle keeps so a later task's worker can be attached
    /// to it (RC-3). `None` — the default — for a worker in its caller's
    /// tree.
    fn tree(&self) -> Option<WorkerTreeInfo> {
        None
    }
}

/// A worker's own tree, as its runner made or attached it (RC-3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerTreeInfo {
    /// Where it is and the branch it is on.
    pub tree: chatty_fabric::WorkerTreeRef,
    /// The commit this task started from: its evidence is
    /// `task_base..HEAD`.
    pub task_base: Option<String>,
    /// How many commits the tree's branch was behind its base branch when
    /// the task started; set only for a tree a resumed worker was attached
    /// to.
    pub behind_by: Option<u64>,
}

/// The runner's account of a finished delegation, in the two shapes its
/// two readers need (AGE-406).
#[derive(Clone, Debug, PartialEq)]
pub struct TaskEvidence {
    /// The fenced `evidence` block appended to the worker's answer, so the
    /// leader's model reads it in the text it already reads.
    pub text: String,
    /// The same facts as JSON, carried on the terminal status's metadata so
    /// a trace — or Harbor's ATIF — needs no prose parsing.
    pub data: Value,
}

/// What [`WorkerHandle::evidence`] returns. Boxed by hand rather than
/// through `futures`, which this crate does not depend on. Owned rather
/// than borrowing the handle, so a caller can hold both.
pub type EvidenceFuture = Pin<Box<dyn Future<Output = Option<TaskEvidence>> + Send>>;

/// What [`VirtualAgent::run_task`] returns. Boxed by hand rather than through
/// `futures`, which this crate does not depend on.
pub type WorkerFuture<'a> =
    Pin<Box<dyn Future<Output = Result<(Box<dyn WorkerHandle>, TaskStream)>> + Send + 'a>>;

/// Makes a worker per task and publishes it under one agent name.
pub trait VirtualAgent: Send + Sync {
    /// The name callers address at `/a2a/{name}`.
    fn agent_name(&self) -> &str;

    /// The card served at `/a2a/{agent_name}/.well-known/agent.json`. It
    /// describes the *kind* of worker this makes, since no particular worker
    /// exists until a task arrives.
    fn agent_card(&self) -> ParticipantCard;

    /// The registry its workers register in — the same one the gateway
    /// serves, so a started worker is reachable by name like any other.
    fn registry(&self) -> &ParticipantRegistry;

    /// The workspace a worker spawned for the root gets its tree under
    /// (BI-5). `None` — the default — isolates nothing.
    fn workspace_root(&self) -> Option<String> {
        None
    }

    /// The team's verification command for this agent's workers, from the
    /// root's settings (AGE-406). `None` — the default — runs none.
    fn verification(&self) -> Option<&str> {
        None
    }

    /// The model endpoint this agent's workers are metered on, from the
    /// root's settings (ADR-0011 C6). `None` — the default — is unmetered.
    fn endpoint(&self) -> Option<&str> {
        None
    }

    /// Start a worker and hand it `task`.
    ///
    /// Returns once the worker has registered and the task has been
    /// submitted, so the handle's `task_id` is set. The update stream is
    /// returned alongside the handle rather than owned by it, so the caller
    /// can read updates while still holding the thing that reaps the worker.
    fn run_task(&self, task: DelegatedTask) -> WorkerFuture<'_>;
}
