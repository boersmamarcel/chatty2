//! [`drain`]: send the push queue, in order.

use std::collections::HashMap;

use super::api::{ApiError, HiveMemoryApi, PutResult};
use super::engine::pull_with;
use super::state::{QueueItem, SyncState};
use super::wire::NewMemoryBody;
use crate::memory::{MemoryEntry, MemoryStore, NewMemory, Scope, SyncableStore, secret_scan};

/// What a drain did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DrainReport {
    /// Puts and deletes the server took.
    pub sent: usize,
    /// Items dropped: refused, gone, no longer in the store, or not allowed
    /// to leave the machine.
    pub dropped: usize,
}

/// May this memory be sent to the server? Not a project-scope one, and not
/// one the secret scan refuses.
pub(crate) fn may_leave(memory: &NewMemory) -> bool {
    memory.scope != Scope::Project && secret_scan::check(memory, &[]).is_ok()
}

fn entry_may_leave(entry: &MemoryEntry) -> bool {
    may_leave(&NewMemory {
        text: entry.text.clone(),
        title: entry.title.clone(),
        tags: entry.tags.clone(),
        scope: entry.provenance.scope,
        source_conversation: entry.provenance.source_conversation.clone(),
        author: Some(entry.provenance.author.clone()),
        tainted: entry.provenance.tainted,
        embedding: None,
    })
}

async fn entries_by_id<S: MemoryStore + ?Sized>(
    store: &S,
) -> Result<HashMap<String, MemoryEntry>, ApiError> {
    let entries = store
        .export()
        .await
        .map_err(|error| ApiError::Other(anyhow::anyhow!("{error}")))?;
    Ok(entries.into_iter().map(|e| (e.id.0.clone(), e)).collect())
}

/// One local change, waiting in the [`Inbox`] to enter the push queue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Change {
    /// [`SyncState::queue_put`] of this local id.
    Put(String),
    /// [`SyncState::queue_delete`] of this local id.
    Delete(String),
}

impl Change {
    fn apply(&self, state: &mut SyncState) {
        match self {
            Change::Put(id) => state.queue_put(id),
            Change::Delete(id) => state.queue_delete(id),
        }
    }
}

/// Local changes that have not entered [`SyncState::queue`] yet, because a
/// sync held the state when they were made (AGE-3473).
///
/// `changes` sits behind a short, non-async lock that is never held over an
/// `.await`, so a write never waits for the network. Whoever holds the state
/// moves the inbox into it, in order, with [`move_into`](Self::move_into).
///
/// `gate` keeps a local write and a pull's applying of its pages apart: a
/// write holds it shared from its write to `inner` until its change is in
/// `changes`; a pull holds it exclusively from just before it moves the
/// inbox until it has applied the pages. That part of a pull is local work
/// only (all its requests are done), so a write never waits for the network
/// on it either.
#[derive(Default)]
pub(crate) struct Inbox {
    changes: parking_lot::Mutex<Vec<Change>>,
    pub(crate) gate: tokio::sync::RwLock<()>,
}

impl Inbox {
    pub(crate) fn push(&self, changes: impl IntoIterator<Item = Change>) {
        self.changes.lock().extend(changes);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.changes.lock().is_empty()
    }

    /// Move every waiting change into `state`, in order. Returns whether
    /// anything moved. Does not save.
    pub(crate) fn move_into(&self, state: &mut SyncState) -> bool {
        let changes = std::mem::take(&mut *self.changes.lock());
        for change in &changes {
            change.apply(state);
        }
        !changes.is_empty()
    }

    /// `state` as it will be once the waiting changes are moved in; the
    /// inbox is left as it is.
    pub(crate) fn overlay(&self, state: &mut SyncState) {
        for change in self.changes.lock().iter() {
            change.apply(state);
        }
    }
}

fn save(state: &SyncState) -> Result<(), ApiError> {
    state
        .save()
        .map_err(|error| ApiError::Other(error.context("saving the memory sync state")))
}

/// Send the queue in order.
///
/// A put answered `Stale` pulls, then puts again with the new version, once.
/// `Refused` and `Gone` drop the item and log the reason. An error (the
/// network, a 5xx, signed out) leaves the item queued, in place, and is
/// returned. A delete the server answers 404 is done.
pub async fn drain<A, S>(api: &A, store: &S, state: &mut SyncState) -> Result<DrainReport, ApiError>
where
    A: HiveMemoryApi + ?Sized,
    S: SyncableStore + ?Sized,
{
    drain_with(api, store, state, None).await
}

/// [`drain`], taking in the changes `inbox` collected while it ran: once the
/// queue is empty they are moved in and sent too, so an entry remembered
/// during a drain is sent by it. An entry queued after the entries were read
/// is read again rather than dropped.
pub(crate) async fn drain_with<A, S>(
    api: &A,
    store: &S,
    state: &mut SyncState,
    inbox: Option<&Inbox>,
) -> Result<DrainReport, ApiError>
where
    A: HiveMemoryApi + ?Sized,
    S: SyncableStore + ?Sized,
{
    let mut report = DrainReport::default();
    let mut entries = entries_by_id(store).await?;
    loop {
        let Some(item) = state.queue.first().cloned() else {
            match inbox {
                Some(inbox) if inbox.move_into(state) => {
                    save(state)?;
                    continue;
                }
                _ => break,
            }
        };
        match &item {
            QueueItem::Put(local) => {
                let local = local.clone();
                let remote = state.remote_id(&local).to_string();
                let mut retried = false;
                let mut reread = false;
                loop {
                    if !entries.contains_key(&local) && !reread {
                        // Queued after `entries` was read: read it again.
                        reread = true;
                        entries = entries_by_id(store).await?;
                    }
                    let Some(entry) = entries.get(&local) else {
                        report.dropped += 1;
                        break;
                    };
                    if !entry_may_leave(entry) {
                        tracing::warn!(id = %local, "a memory that may not leave the machine was dropped from the queue");
                        report.dropped += 1;
                        break;
                    }
                    let body = NewMemoryBody::from(entry);
                    let if_match = state.versions.get(&remote).copied();
                    match api.put(&remote, &body, if_match).await? {
                        PutResult::Stored { version } => {
                            state.versions.insert(remote.clone(), version);
                            report.sent += 1;
                            break;
                        }
                        PutResult::Stale { version } if !retried => {
                            retried = true;
                            pull_with(api, store, state, inbox).await?;
                            state.versions.entry(remote.clone()).or_insert(version);
                            entries = entries_by_id(store).await?;
                        }
                        PutResult::Stale { .. } => {
                            tracing::warn!(id = %remote, "a memory is still stale after a pull; it stays queued");
                            save(state)?;
                            return Ok(report);
                        }
                        PutResult::Gone => {
                            tracing::warn!(id = %remote, "a memory was deleted on the server; the push was dropped");
                            state.versions.remove(&remote);
                            report.dropped += 1;
                            break;
                        }
                        PutResult::Refused(reason) => {
                            tracing::warn!(id = %remote, reason, "the server refused a memory; the push was dropped");
                            report.dropped += 1;
                            break;
                        }
                    }
                }
            }
            QueueItem::Delete(remote) => {
                api.delete(remote).await?;
                state.versions.remove(remote);
                report.sent += 1;
            }
        }
        // The pull above may have changed the queue's head; remove this item.
        if let Some(i) = state.queue.iter().position(|q| *q == item) {
            state.queue.remove(i);
        }
        save(state)?;
    }
    Ok(report)
}
