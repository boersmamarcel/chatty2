//! [`pull`]: page the server's changes into the local store.

use std::collections::BTreeSet;

use super::api::{ApiError, HiveMemoryApi};
use super::state::SyncState;
use super::wire::{FULL_SYNC_CURSOR, PAGE_LIMIT, RemoteChange};
use crate::memory::{MemoryError, MemoryId, SyncableStore};

/// Pages one pull reads at most; the rest follows on the next pull.
const MAX_PAGES_PER_PULL: usize = 1000;

/// What a pull changed locally.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PullReport {
    pub upserted: usize,
    pub deleted: usize,
}

fn local_failure(error: MemoryError) -> ApiError {
    ApiError::Other(anyhow::anyhow!("{error}"))
}

/// Delete `id` locally; an entry already gone is fine.
async fn delete_local<S: SyncableStore + ?Sized>(store: &S, id: &str) -> Result<bool, ApiError> {
    match store.delete(&MemoryId(id.to_string())).await {
        Ok(()) => Ok(true),
        Err(MemoryError::NotFound(_)) => Ok(false),
        Err(error) => Err(local_failure(error)),
    }
}

/// Pull every change after the saved cursor and apply it to `store`.
///
/// A newer upsert is stored (under the linked local id when the remote id is
/// linked); a tombstone deletes the entry for real. A 410 restarts once from
/// `0`: then everything is applied again, and an entry this device had
/// synced that the server no longer lists is deleted locally (the server is
/// canonical). Entries waiting in the push queue are never overwritten or
/// deleted by a pull.
///
/// On any error nothing is applied and the cursor does not move: the pages
/// are all read before the first change is applied.
pub async fn pull<A, S>(api: &A, store: &S, state: &mut SyncState) -> Result<PullReport, ApiError>
where
    A: HiveMemoryApi + ?Sized,
    S: SyncableStore + ?Sized,
{
    let mut cursor = state.cursor.clone();
    let mut resynced = false;
    let mut changes: Vec<RemoteChange> = Vec::new();
    let mut pages = 0;
    while pages < MAX_PAGES_PER_PULL {
        let page = match api.changes_since(&cursor, PAGE_LIMIT).await {
            Ok(page) => page,
            Err(ApiError::CursorExpired) if !resynced => {
                resynced = true;
                cursor = FULL_SYNC_CURSOR.to_string();
                changes.clear();
                continue;
            }
            Err(error) => return Err(error),
        };
        pages += 1;
        let last_page = page.received < PAGE_LIMIT;
        changes.extend(page.changes);
        match page.next_cursor {
            Some(next) => {
                let stuck = next == cursor;
                cursor = next;
                if last_page || stuck {
                    break;
                }
            }
            None => break,
        }
    }

    let mut versions = if resynced {
        Default::default()
    } else {
        state.versions.clone()
    };
    let mut links = state.links.clone();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut report = PullReport::default();

    for change in changes {
        match change {
            RemoteChange::Upsert(memory) => {
                let local = state.local_id(&memory.id);
                seen.insert(memory.id.clone());
                if versions
                    .get(&memory.id)
                    .is_some_and(|v| memory.version <= *v)
                {
                    continue;
                }
                // A change waiting to be sent wins over the server's older copy.
                if !state.is_queued_put(&local) {
                    store
                        .put(memory.to_entry(&local))
                        .await
                        .map_err(local_failure)?;
                    report.upserted += 1;
                }
                versions.insert(memory.id, memory.version);
            }
            RemoteChange::Deleted { id } => {
                let local = state.local_id(&id);
                if delete_local(store, &local).await? {
                    report.deleted += 1;
                }
                versions.remove(&id);
                links.retain(|_, remote| *remote != id);
                seen.remove(&id);
            }
        }
    }

    if resynced {
        for remote in state.versions.keys() {
            let local = state.local_id(remote);
            if seen.contains(remote) || state.is_queued_put(&local) {
                continue;
            }
            if delete_local(store, &local).await? {
                report.deleted += 1;
            }
            links.retain(|_, r| r != remote);
        }
    }

    state.cursor = cursor;
    state.versions = versions;
    state.links = links;
    state
        .save()
        .map_err(|error| ApiError::Other(error.context("saving the memory sync state")))?;
    Ok(report)
}
