//! [`drain`]: send the push queue, in order.

use std::collections::HashMap;

use super::api::{ApiError, HiveMemoryApi, PutResult};
use super::engine::pull;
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
    let mut report = DrainReport::default();
    let mut entries = entries_by_id(store).await?;
    while let Some(item) = state.queue.first().cloned() {
        match &item {
            QueueItem::Put(local) => {
                let local = local.clone();
                let remote = state.remote_id(&local).to_string();
                let mut retried = false;
                loop {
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
                            pull(api, store, state).await?;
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
