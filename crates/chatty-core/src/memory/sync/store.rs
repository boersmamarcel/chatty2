//! [`SyncedMemoryStore`]: a local store that queues its changes for Hive.

use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::Mutex;

use super::api::{ApiError, HiveMemoryApi};
use super::engine::{PullReport, pull_with};
use super::import::{self, ImportError, ImportProgress, ImportReport};
use super::queue::{Change, DrainReport, Inbox, drain_with, may_leave};
use super::state::{ImportChoice, SyncState};
use crate::memory::{
    MemoryEntry, MemoryError, MemoryId, MemoryStore, NewMemory, Page, ScoredMemory, SearchQuery,
    SyncableStore,
};

/// Reads and searches go to `inner` only (fast, offline). A write goes to
/// `inner` first, then waits in the push queue until [`drain`](Self::drain)
/// sends it. With no api (not signed in) it is `inner` and nothing else: no
/// queue, no sidecar file, no request.
///
/// A write never waits for a sync (AGE-3473). `pull`, `drain` and
/// `run_import` hold `state` while they talk to the server; a write puts its
/// change in a small [`Inbox`] and takes `state` only when it is free
/// (`try_lock`). Whoever holds `state` moves the inbox in: a sync when it
/// starts, before a pull applies its pages, when a drain has sent its queue,
/// and once more before it lets go, on an error too. After letting go it
/// looks at the inbox again, for a change that came in between.
///
/// When the app is killed during a sync, a change still in the inbox is
/// saved in the local memory but not marked for sending. Before, such a
/// write had not been made at all until the sync was done, so this is no
/// worse.
pub struct SyncedMemoryStore<S: SyncableStore> {
    inner: S,
    api: Option<Arc<dyn HiveMemoryApi>>,
    state: Mutex<SyncState>,
    inbox: Inbox,
}

impl<S: SyncableStore> SyncedMemoryStore<S> {
    pub fn new(inner: S, api: Option<Arc<dyn HiveMemoryApi>>, state: SyncState) -> Self {
        Self {
            inner,
            api,
            state: Mutex::new(state),
            inbox: Inbox::default(),
        }
    }

    pub fn inner(&self) -> &S {
        &self.inner
    }

    /// Whether this store talks to Hive (a signed-in person).
    pub fn is_signed_in(&self) -> bool {
        self.api.is_some()
    }

    /// Save the one-time upload choice to the sidecar, before anything is
    /// sent (AGE-2544).
    pub(super) async fn record_choice(&self, choice: ImportChoice) -> Result<(), ImportError> {
        let mut state = self.state.lock().await;
        self.inbox.move_into(&mut state);
        state.set_choice(choice);
        let saved = state.save().map_err(ImportError::State);
        drop(state);
        self.flush();
        saved
    }

    /// Upload what the plan allows, holding the state for the whole run.
    pub(super) async fn run_import(
        &self,
        on_progress: impl FnMut(ImportProgress),
    ) -> Result<ImportReport, ImportError> {
        let Some(api) = &self.api else {
            return Ok(ImportReport::default());
        };
        let mut state = self.state.lock().await;
        self.take_inbox(&mut state, false);
        let result = import::run(api.as_ref(), &self.inner, &mut state, None, on_progress).await;
        self.take_inbox(&mut state, result.is_err());
        drop(state);
        self.flush();
        result
    }

    /// A copy of the sync state, for display and tests, with the changes
    /// still in the inbox in its queue.
    pub async fn state(&self) -> SyncState {
        let mut state = self.state.lock().await.clone();
        self.inbox.overlay(&mut state);
        state
    }

    /// Pull the server's changes into the local store. A no-op when not
    /// signed in.
    pub async fn pull(&self) -> Result<PullReport, ApiError> {
        let Some(api) = &self.api else {
            return Ok(PullReport::default());
        };
        let mut state = self.state.lock().await;
        self.take_inbox(&mut state, false);
        let result = pull_with(api.as_ref(), &self.inner, &mut state, Some(&self.inbox)).await;
        self.take_inbox(&mut state, result.is_err());
        drop(state);
        self.flush();
        result
    }

    /// Send the queued changes. A no-op when not signed in.
    pub async fn drain(&self) -> Result<DrainReport, ApiError> {
        let Some(api) = &self.api else {
            return Ok(DrainReport::default());
        };
        let mut state = self.state.lock().await;
        self.take_inbox(&mut state, false);
        let result = drain_with(api.as_ref(), &self.inner, &mut state, Some(&self.inbox)).await;
        self.take_inbox(&mut state, result.is_err());
        drop(state);
        self.flush();
        result
    }

    /// Move the inbox into the state and save it, whatever moved. For a
    /// stop that may have dropped a sync half way.
    pub async fn save_pending(&self) {
        let mut state = self.state.lock().await;
        self.take_inbox(&mut state, true);
    }

    /// Move the inbox into `state` and save when anything moved, or always
    /// when `save_anyway` (a sync that failed may hold moved changes it did
    /// not save).
    fn take_inbox(&self, state: &mut SyncState, save_anyway: bool) {
        if self.inbox.move_into(state) || save_anyway {
            save_logged(state);
        }
    }

    /// Move the inbox in when the state is free; when a sync holds it, that
    /// sync moves it before or right after it lets go.
    fn flush(&self) {
        if self.inbox.is_empty() {
            return;
        }
        if let Ok(mut state) = self.state.try_lock() {
            self.take_inbox(&mut state, false);
        }
    }

    /// Put `changes` in the inbox and move them into the state when it is
    /// free. Returns at once while a sync runs.
    fn queue(&self, changes: impl IntoIterator<Item = Change>) {
        self.inbox.push(changes);
        self.flush();
    }
}

fn save_logged(state: &SyncState) {
    if let Err(error) = state.save() {
        tracing::warn!(
            error = format!("{error:#}"),
            "could not save the memory sync state"
        );
    }
}

#[async_trait]
impl<S: SyncableStore> MemoryStore for SyncedMemoryStore<S> {
    async fn remember(&self, memory: NewMemory) -> Result<MemoryId, MemoryError> {
        let sendable = self.api.is_some() && may_leave(&memory);
        // Shared gate: a pull never applies its pages between this write
        // and its change entering the inbox.
        let _gate = self.inbox.gate.read().await;
        let id = self.inner.remember(memory).await?;
        if sendable {
            self.queue([Change::Put(id.0.clone())]);
        }
        Ok(id)
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<ScoredMemory>, MemoryError> {
        self.inner.search(query).await
    }

    async fn list(&self, page: Page) -> Result<Vec<MemoryEntry>, MemoryError> {
        self.inner.list(page).await
    }

    async fn delete(&self, id: &MemoryId) -> Result<(), MemoryError> {
        let _gate = self.inbox.gate.read().await;
        self.inner.delete(id).await?;
        if self.api.is_some() {
            self.queue([Change::Delete(id.0.clone())]);
        }
        Ok(())
    }

    async fn purge(&self) -> Result<(), MemoryError> {
        let _gate = self.inbox.gate.read().await;
        let ids = if self.api.is_some() {
            self.inner.export().await?
        } else {
            Vec::new()
        };
        self.inner.purge().await?;
        if self.api.is_some() {
            self.queue(ids.into_iter().map(|entry| Change::Delete(entry.id.0)));
        }
        Ok(())
    }

    async fn export(&self) -> Result<Vec<MemoryEntry>, MemoryError> {
        self.inner.export().await
    }
}
