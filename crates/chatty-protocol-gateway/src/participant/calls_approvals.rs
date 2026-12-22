use super::*;

/// Approvals waiting on the root, by broker id.
pub(super) type Approvals = Arc<Mutex<HashMap<String, PendingApproval>>>;

/// One approval the root has been asked for and has not answered.
pub(super) struct PendingApproval {
    /// The root call it was delivered to: when that call ends, it is denied.
    pub(super) root_task_id: String,
    /// Where the root's answer goes: the request that asked.
    answer: oneshot::Sender<ApprovalVerdict>,
    /// The root call's line, for a withdrawal.
    root: mpsc::UnboundedSender<ToRoot>,
}

/// A node's approval, as [`BrokerCalls::raise_approval`] raised it: wait on
/// [`verdict`](Self::verdict). Dropping it before the root answered — the
/// worker withdrew the request, or its connection closed — withdraws the
/// root's card.
pub(crate) struct RaisedApproval {
    /// `None` for an approval denied without asking.
    pending: Option<(String, oneshot::Receiver<ApprovalVerdict>)>,
    approvals: Approvals,
}

impl RaisedApproval {
    fn denied(approvals: &Approvals) -> Self {
        Self {
            pending: None,
            approvals: approvals.clone(),
        }
    }

    /// The root's answer; `Denied` when there was nobody to ask. Never,
    /// once the root call it went to has ended: the asker is reaped with
    /// that call's subtree, and must not act before it is.
    pub(crate) async fn verdict(&mut self) -> ApprovalVerdict {
        match self.pending.as_mut() {
            Some((_, answer)) => match answer.await {
                Ok(verdict) => verdict,
                Err(_) => std::future::pending().await,
            },
            None => ApprovalVerdict::Denied,
        }
    }
}

impl Drop for RaisedApproval {
    fn drop(&mut self) {
        let Some((id, _)) = self.pending.take() else {
            return;
        };
        // Answered approvals are already out of the table.
        let pending = locked(&self.approvals).remove(&id);
        if let Some(pending) = pending {
            debug!(approval = %id, "An approval was withdrawn before the root answered");
            let _ = pending.root.send(ToRoot::Withdrawn { id });
        }
    }
}

impl BrokerCalls {
    /// Raise `node`'s `human.approve` with the root (EN-2a): stamp it with
    /// the name `node` was admitted under and the chain of the run it
    /// serves — whatever asker the worker put there is overwritten — and
    /// deliver it, under a new id, to the root call that run is nested
    /// under. A node with no run, or whose root call has ended, is denied
    /// without asking.
    pub(crate) fn raise_approval(
        &self,
        node: &str,
        mut request: ApprovalRequest,
    ) -> RaisedApproval {
        // The gate first (ADR-0023 § 3): a refused approval is denied
        // without asking.
        let peer = Peer::Node(node.to_string());
        let caller = self.resolve(&peer);
        let chain = match self
            .gate(&peer, &caller, &Request::Approve(&request))
            .outcome
        {
            Ok(Grant::Approve { chain }) => chain,
            Ok(other) => unreachable!("human.approve granted as {other:?}"),
            Err(_) => return RaisedApproval::denied(&self.approvals),
        };
        let Some(root) = locked(&self.swarm).get(&chain.root_task_id).cloned() else {
            warn!(participant = %node, "Denying an approval with no root call to ask");
            return RaisedApproval::denied(&self.approvals);
        };
        request.asker = Some(Asker {
            agent: node.to_string(),
            chain: chain.chain.clone(),
        });
        let id = format!(
            "approval-{}",
            self.next_approval.fetch_add(1, Ordering::Relaxed) + 1
        );
        let (answer, verdict) = oneshot::channel();
        // In the table before it is sent, so a root call that ends in
        // between denies it.
        locked(&self.approvals).insert(
            id.clone(),
            PendingApproval {
                root_task_id: chain.root_task_id.clone(),
                answer,
                root: root.clone(),
            },
        );
        info!(participant = %node, approval = %id, kind = ?request.kind, "A node asked the root for an approval");
        if root
            .send(ToRoot::Approve {
                id: id.clone(),
                request,
            })
            .is_err()
        {
            locked(&self.approvals).remove(&id);
            return RaisedApproval::denied(&self.approvals);
        }
        RaisedApproval {
            pending: Some((id, verdict)),
            approvals: self.approvals.clone(),
        }
    }

    /// The root's answer to approval `id` (EN-2a), delivered to the request
    /// that asked. `Err` when nothing is waiting under `id`: it was
    /// answered, withdrawn, or never raised.
    pub fn answer_approval(&self, id: &str, verdict: ApprovalVerdict) -> Result<(), CallError> {
        let pending = locked(&self.approvals)
            .remove(id)
            .ok_or_else(|| CallError::Failed(format!("no approval '{id}' is pending")))?;
        let _ = pending.answer.send(verdict);
        Ok(())
    }
}
