use super::*;

/// Root calls listening for their nested runs, by root task id.
pub(super) type Swarm = Arc<Mutex<HashMap<String, mpsc::UnboundedSender<ToRoot>>>>;

/// What reaches a root call from the runs nested under it.
pub(super) enum ToRoot {
    /// A nested run's event (TB-1).
    Nested(Nested),
    /// A node's approval, for the root to answer (EN-2a).
    Approve {
        id: String,
        request: ApprovalRequest,
    },
    /// A node's question every caller below the root escalated, for the
    /// root to answer (EN-2b).
    Ask { id: String, request: AskRequest },
    /// That approval or question is over without the root's answer.
    Withdrawn { id: String },
}

/// One item a nested run reported, with the broker's tag.
pub(super) struct Nested {
    pub(super) node: String,
    pub(super) chain: CallChain,
    pub(super) item: SwarmItem,
}

/// A root call's end of [`Swarm`]; stops listening when dropped, which
/// drops every approval and every question still waiting on it
/// unanswered.
pub(super) struct Listening {
    swarm: Swarm,
    approvals: Approvals,
    questions: Questions,
    root_task_id: String,
    pub(super) nested: mpsc::UnboundedReceiver<ToRoot>,
}

impl Listening {
    pub(super) fn open(
        swarm: &Swarm,
        approvals: &Approvals,
        questions: &Questions,
        root_task_id: &str,
    ) -> Self {
        let (tx, nested) = mpsc::unbounded_channel();
        locked(swarm).insert(root_task_id.to_string(), tx);
        Self {
            swarm: swarm.clone(),
            approvals: approvals.clone(),
            questions: questions.clone(),
            root_task_id: root_task_id.to_string(),
            nested,
        }
    }
}

impl Drop for Listening {
    fn drop(&mut self) {
        locked(&self.swarm).remove(&self.root_task_id);
        let mut approvals = locked(&self.approvals);
        let orphaned: Vec<String> = approvals
            .iter()
            .filter(|(_, pending)| pending.root_task_id == self.root_task_id)
            .map(|(id, _)| id.clone())
            .collect();
        // Unanswered: dropping the answer's sender leaves the asker
        // waiting until its connection closes with the call's subtree.
        for id in orphaned {
            approvals.remove(&id);
        }
        drop(approvals);
        // Dropping a question's reply leaves it unanswered.
        locked(&self.questions).retain(|_, pending| {
            !(matches!(pending.at, Hop::Root(_)) && pending.root_task_id == self.root_task_id)
        });
    }
}

/// A nested run's line to its root call: where it reports, and the tag the
/// broker puts on what it reports.
pub(super) struct Reporting {
    pub(super) to: mpsc::UnboundedSender<ToRoot>,
    pub(super) chain: CallChain,
    pub(super) node: String,
    /// Whether the run's end has been reported.
    pub(super) ended: AtomicBool,
}

/// A run whose call went away before its end — its caller was stopped or
/// hung up (TB-7) — ends as canceled, so the root's tree does not show it
/// running on.
impl Drop for Reporting {
    fn drop(&mut self) {
        if !self.ended.load(Ordering::Relaxed) {
            self.send(SwarmItem::Ended {
                state: TaskState::Canceled.to_string(),
            });
        }
    }
}

impl Reporting {
    pub(super) fn send(&self, item: SwarmItem) {
        if matches!(item, SwarmItem::Ended { .. }) {
            self.ended.store(true, Ordering::Relaxed);
        }
        let _ = self.to.send(ToRoot::Nested(Nested {
            node: self.node.clone(),
            chain: self.chain.clone(),
            item,
        }));
    }
}

/// When a call whose callee outran its deadline is stopped (DP-3), or
/// never for a call without one.
pub(super) async fn sleep_until_cut(cut: Option<tokio::time::Instant>) {
    match cut {
        Some(cut) => tokio::time::sleep_until(cut).await,
        None => std::future::pending().await,
    }
}

/// The next item a root call hears, or never for a call that does not
/// listen.
pub(super) async fn next_nested(listening: &mut Option<Listening>) -> Option<ToRoot> {
    match listening {
        Some(listening) => listening.nested.recv().await,
        None => std::future::pending().await,
    }
}
