use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, warn};

use parking_lot::Mutex;

use crate::execution_approval_store::{
    ApprovalDetail, ApprovalKind, ApprovalNotification, ApprovalResolution,
};
use crate::execution_types::ApprovalMode;

/// Decision for a filesystem write approval request
#[derive(Clone, Debug)]
pub enum WriteApprovalDecision {
    Approved,
    Denied,
}

/// Types of write operations that require approval
///
#[derive(Clone, Debug)]
pub enum WriteOperation {
    /// Writing/overwriting a file
    WriteFile {
        path: String,
        is_overwrite: bool,
        content_preview: String,
    },
    /// Deleting a file
    DeleteFile { path: String },
    /// Moving/renaming a file
    MoveFile { source: String, destination: String },
    /// Applying a diff to a file
    ApplyDiff {
        path: String,
        old_preview: String,
        new_preview: String,
    },
    /// A write a delegated agent asked for, re-raised here (AGE-646): only
    /// what came up the chain — the path, the diff stat and who asked.
    Relayed(ApprovalDetail),
}

impl WriteOperation {
    /// Get a human-readable description for display
    pub fn description(&self) -> String {
        match self {
            WriteOperation::WriteFile {
                path, is_overwrite, ..
            } => {
                if *is_overwrite {
                    format!("Overwrite file: {}", path)
                } else {
                    format!("Create file: {}", path)
                }
            }
            WriteOperation::DeleteFile { path } => format!("Delete file: {}", path),
            WriteOperation::MoveFile {
                source,
                destination,
            } => format!("Move: {} → {}", source, destination),
            WriteOperation::ApplyDiff { path, .. } => format!("Edit file: {}", path),
            WriteOperation::Relayed(detail) => detail.description(),
        }
    }

    /// The operation as it travels up the call chain (AGE-646): the path it
    /// touches and, where there is content, how many lines change.
    pub fn detail(&self) -> ApprovalDetail {
        let lines = |text: &str| text.lines().count();
        let (path, diff_stat) = match self {
            WriteOperation::WriteFile {
                path,
                content_preview,
                ..
            } => (path.clone(), Some(format!("+{}", lines(content_preview)))),
            WriteOperation::DeleteFile { path } => (path.clone(), Some("deleted".to_string())),
            WriteOperation::MoveFile {
                source,
                destination,
            } => (format!("{source} \u{2192} {destination}"), None),
            WriteOperation::ApplyDiff {
                path,
                old_preview,
                new_preview,
            } => (
                path.clone(),
                Some(format!(
                    "+{} \u{2212}{}",
                    lines(new_preview),
                    lines(old_preview)
                )),
            ),
            WriteOperation::Relayed(detail) => return detail.clone(),
        };
        ApprovalDetail {
            kind: ApprovalKind::Write,
            command_or_path: path,
            diff_stat,
            asker: None,
        }
    }
}

/// Request for user approval to perform a filesystem write operation
pub struct WriteApprovalRequest {
    /// Unique ID for tracking this request
    pub id: String,
    /// The operation to be approved
    pub operation: WriteOperation,
    /// Channel to send approval decision back to waiting tool
    pub responder: oneshot::Sender<WriteApprovalDecision>,
}

/// Inner state behind `PendingWriteApprovals`: the in-flight requests plus
/// the per-turn notifier the frontend installs (AGE-246 / D7) so the write
/// tools can announce a new request through the store they hold, rather than
/// a process-wide global. Shares `ApprovalNotification` with
/// `execution_approval_store` so shell/git and filesystem-write approvals
/// keep surfacing on the same notification channel/UI.
pub struct PendingWriteApprovalsState {
    pub requests: HashMap<String, WriteApprovalRequest>,
    pub notifier: Option<mpsc::UnboundedSender<ApprovalNotification>>,
    /// Here rather than on the store, so every clone announces the answers
    /// it gives — a worker's input loop holds one (AGE-646).
    pub resolution_notifier: Option<mpsc::UnboundedSender<ApprovalResolution>>,
}

impl PendingWriteApprovalsState {
    fn new() -> Self {
        Self {
            requests: HashMap::new(),
            notifier: None,
            resolution_notifier: None,
        }
    }
}

/// Thread-safe storage for pending write approvals
pub type PendingWriteApprovals = Arc<Mutex<PendingWriteApprovalsState>>;

/// Per-agent store for pending filesystem write approval requests
#[derive(Clone)]
pub struct WriteApprovalStore {
    pending_requests: PendingWriteApprovals,
}

impl WriteApprovalStore {
    pub fn new() -> Self {
        Self {
            pending_requests: Arc::new(Mutex::new(PendingWriteApprovalsState::new())),
        }
    }

    /// Get a clone of the pending approvals handle for passing to async contexts
    pub fn get_pending_approvals(&self) -> PendingWriteApprovals {
        self.pending_requests.clone()
    }

    /// Set the notification channels for the current turn. Both live on
    /// `PendingWriteApprovals` itself, since that is the handle
    /// `request_write_approval` actually holds (AGE-246 / D7) and every clone
    /// of this store shares it.
    ///
    /// Both, and not just the first: a store that can announce a request but
    /// not its answer leaves every client that learns the outcome from the
    /// event stream stuck on a live prompt (AGE-346). This mirrors
    /// `ExecutionApprovalStore::set_notifiers` because the two stores feed
    /// one stream and one UI.
    pub fn set_notifiers(
        &mut self,
        approval_tx: mpsc::UnboundedSender<ApprovalNotification>,
        resolution_tx: mpsc::UnboundedSender<ApprovalResolution>,
    ) {
        let mut state = self.pending_requests.lock();
        state.notifier = Some(approval_tx);
        state.resolution_notifier = Some(resolution_tx);
    }

    /// Resolve an approval request by ID, returning whether it existed.
    pub fn resolve(&self, id: &str, decision: WriteApprovalDecision) -> bool {
        let mut state = self.pending_requests.lock();
        if let Some(request) = state.requests.remove(id) {
            let approved = matches!(decision, WriteApprovalDecision::Approved);
            let _ = request.responder.send(decision);

            // Tell the stream the prompt is answered. Both decisions, not
            // just denial: a client that only hears about denials cannot
            // retire an approved prompt (AGE-346).
            if let Some(tx) = &state.resolution_notifier {
                let _ = tx.send(ApprovalResolution {
                    id: id.to_string(),
                    approved,
                });
            }

            true
        } else {
            false
        }
    }
}

impl Default for WriteApprovalStore {
    fn default() -> Self {
        Self::new()
    }
}

/// Maximum wait time for user approval (5 minutes)
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(300);

/// Request user approval for a write operation.
/// Posts a request to the shared pending approvals store, then waits for the UI to resolve it.
/// If `approval_mode` is `AutoApproveAll` or `AutoApproveSandboxed`, approves immediately
/// without user interaction. `AlwaysAsk` prompts for each write.
///
/// The mode is the agent's own (`ExecutionSettingsModel::approval_mode` from
/// its `AgentBuildContext`), never a process-wide setting, so two agents in
/// one process can run under different policies (AGE-193).
pub async fn request_write_approval(
    pending: &PendingWriteApprovals,
    approval_mode: &ApprovalMode,
    operation: WriteOperation,
) -> Result<bool, anyhow::Error> {
    if matches!(
        approval_mode,
        ApprovalMode::AutoApproveAll | ApprovalMode::AutoApproveSandboxed
    ) {
        return Ok(true);
    }
    ask_write(pending, operation).await
}

/// Re-raise a write a delegated agent asked for on this agent's own store
/// (AGE-646), always asking: the worker below would not have asked if its
/// mode — the root's, mirrored down — let it through. Dropping the future
/// withdraws the request, as [`request_relayed_execution_approval`] does.
///
/// [`request_relayed_execution_approval`]: crate::models::execution_approval_store::request_relayed_execution_approval
pub async fn request_relayed_write_approval(
    pending: &PendingWriteApprovals,
    detail: ApprovalDetail,
) -> Result<bool, anyhow::Error> {
    ask_write(pending, WriteOperation::Relayed(detail)).await
}

async fn ask_write(
    pending: &PendingWriteApprovals,
    operation: WriteOperation,
) -> Result<bool, anyhow::Error> {
    let id = uuid::Uuid::new_v4().to_string();
    let (tx, rx) = oneshot::channel();

    // Get description before moving operation into request
    let description = operation.description();
    let detail = operation.detail();

    let request = WriteApprovalRequest {
        id: id.clone(),
        operation,
        responder: tx,
    };

    // Insert the pending request and notify through the store's own
    // per-turn notifier so the UI can show an approval bar (AGE-246 / D7).
    {
        let mut state = pending.lock();
        state.requests.insert(id.clone(), request);
        match &state.notifier {
            Some(tx) => {
                if let Err(e) = tx.send(ApprovalNotification {
                    id: id.clone(),
                    command: description,
                    is_sandboxed: false,
                    detail,
                }) {
                    warn!(approval_id = %id, error = ?e, "Failed to send write approval notification");
                }
            }
            None => {
                warn!(approval_id = %id, "Write approval notifier not set - notification not sent!");
            }
        }
    }

    debug!(approval_id = %id, "Waiting for write approval");

    // A request nobody answered — timed out, or the waiting turn was
    // cancelled — leaves the store and retires its card.
    let _withdraw = WithdrawWrite { pending, id: &id };
    match tokio::time::timeout(APPROVAL_TIMEOUT, rx).await {
        Ok(Ok(WriteApprovalDecision::Approved)) => {
            debug!(approval_id = %id, "Write approved");
            Ok(true)
        }
        Ok(Ok(WriteApprovalDecision::Denied)) => {
            debug!(approval_id = %id, "Write denied");
            Ok(false)
        }
        Ok(Err(_)) => {
            warn!(approval_id = %id, "Approval channel closed");
            Ok(false)
        }
        Err(_) => {
            warn!(approval_id = %id, "Write approval timed out");
            Err(anyhow::anyhow!(
                "Write approval timed out after {} seconds",
                APPROVAL_TIMEOUT.as_secs()
            ))
        }
    }
}

/// Takes an unanswered write request back out of the store and announces it
/// over, so no card outlives the request.
struct WithdrawWrite<'a> {
    pending: &'a PendingWriteApprovals,
    id: &'a str,
}

impl Drop for WithdrawWrite<'_> {
    fn drop(&mut self) {
        let mut state = self.pending.lock();
        if state.requests.remove(self.id).is_some()
            && let Some(tx) = &state.resolution_notifier
        {
            let _ = tx.send(ApprovalResolution {
                id: self.id.to_string(),
                approved: false,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_types::ApprovalMode;

    fn a_write() -> WriteOperation {
        WriteOperation::WriteFile {
            path: "/tmp/notes.md".to_string(),
            is_overwrite: false,
            content_preview: "hello".to_string(),
        }
    }

    /// AGE-346. The store could announce a write prompt but not its answer:
    /// `set_notifier` wired only the request side, so `resolve` had nowhere to
    /// report to and no `ApprovalResolved` ever reached the stream. A client
    /// that learns the outcome from the wire — chatty-web does; gpui resolves
    /// its own card on click and so never saw this — was left with a live
    /// prompt over a tool that had already run.
    ///
    /// Both decisions, because the old shape failed both. It only *looked*
    /// like an approve-only bug: the denial that appeared to work was an
    /// execution approval, whose store has always notified.
    #[tokio::test]
    async fn resolving_a_write_approval_notifies_the_stream() {
        for (decision, expected) in [
            (WriteApprovalDecision::Approved, true),
            (WriteApprovalDecision::Denied, false),
        ] {
            let mut store = WriteApprovalStore::new();
            let (approval_tx, mut approvals) = mpsc::unbounded_channel();
            let (resolution_tx, mut resolutions) = mpsc::unbounded_channel();
            store.set_notifiers(approval_tx, resolution_tx);

            let pending = store.get_pending_approvals();
            let waiter = tokio::spawn(async move {
                request_write_approval(&pending, &ApprovalMode::AlwaysAsk, a_write()).await
            });

            let requested = approvals.recv().await.expect("the prompt is announced");

            assert!(store.resolve(&requested.id, decision));

            let resolved = resolutions
                .recv()
                .await
                .expect("the answer is announced too");
            assert_eq!(resolved.id, requested.id);
            assert_eq!(resolved.approved, expected);
            assert_eq!(waiter.await.unwrap().unwrap(), expected);
        }
    }

    /// Resolving an id the store never held must not invent a resolution:
    /// a client would retire a prompt that is still parked.
    #[tokio::test]
    async fn an_unknown_id_notifies_nothing() {
        let mut store = WriteApprovalStore::new();
        let (approval_tx, _approvals) = mpsc::unbounded_channel();
        let (resolution_tx, mut resolutions) = mpsc::unbounded_channel();
        store.set_notifiers(approval_tx, resolution_tx);

        assert!(!store.resolve("never-issued", WriteApprovalDecision::Approved));
        assert!(resolutions.try_recv().is_err());
    }
}
