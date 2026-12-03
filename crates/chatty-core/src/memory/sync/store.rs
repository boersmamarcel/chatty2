//! [`SyncedMemoryStore`]: a local store that queues its changes for Hive.

use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::Mutex;

use super::api::{ApiError, HiveMemoryApi};
use super::engine::{PullReport, pull};
use super::queue::{DrainReport, drain, may_leave};
use super::state::SyncState;
use crate::memory::{
    MemoryEntry, MemoryError, MemoryId, MemoryStore, NewMemory, Page, ScoredMemory, SearchQuery,
    SyncableStore,
};

/// Reads and searches go to `inner` only (fast, offline). A write goes to
/// `inner` first, then waits in the push queue until [`drain`](Self::drain)
/// sends it. With no api (not signed in) it is `inner` and nothing else: no
/// queue, no sidecar file, no request.
pub struct SyncedMemoryStore<S: SyncableStore> {
    inner: S,
    api: Option<Arc<dyn HiveMemoryApi>>,
    state: Mutex<SyncState>,
}

impl<S: SyncableStore> SyncedMemoryStore<S> {
    pub fn new(inner: S, api: Option<Arc<dyn HiveMemoryApi>>, state: SyncState) -> Self {
        Self {
            inner,
            api,
            state: Mutex::new(state),
        }
    }

    pub fn inner(&self) -> &S {
        &self.inner
    }

    /// A copy of the sync state, for display and tests.
    pub async fn state(&self) -> SyncState {
        self.state.lock().await.clone()
    }

    /// Pull the server's changes into the local store. A no-op when not
    /// signed in.
    pub async fn pull(&self) -> Result<PullReport, ApiError> {
        let Some(api) = &self.api else {
            return Ok(PullReport::default());
        };
        pull(api.as_ref(), &self.inner, &mut *self.state.lock().await).await
    }

    /// Send the queued changes. A no-op when not signed in.
    pub async fn drain(&self) -> Result<DrainReport, ApiError> {
        let Some(api) = &self.api else {
            return Ok(DrainReport::default());
        };
        drain(api.as_ref(), &self.inner, &mut *self.state.lock().await).await
    }

    async fn queue(&self, change: impl FnOnce(&mut SyncState)) {
        let mut state = self.state.lock().await;
        change(&mut state);
        if let Err(error) = state.save() {
            tracing::warn!(
                error = format!("{error:#}"),
                "could not save the memory sync state"
            );
        }
    }
}

#[async_trait]
impl<S: SyncableStore> MemoryStore for SyncedMemoryStore<S> {
    async fn remember(&self, memory: NewMemory) -> Result<MemoryId, MemoryError> {
        let sendable = self.api.is_some() && may_leave(&memory);
        let id = self.inner.remember(memory).await?;
        if sendable {
            self.queue(|state| state.queue_put(&id.0)).await;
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
        self.inner.delete(id).await?;
        if self.api.is_some() {
            self.queue(|state| state.queue_delete(&id.0)).await;
        }
        Ok(())
    }

    async fn purge(&self) -> Result<(), MemoryError> {
        let ids = if self.api.is_some() {
            self.inner.export().await?
        } else {
            Vec::new()
        };
        self.inner.purge().await?;
        if self.api.is_some() {
            self.queue(|state| {
                for entry in &ids {
                    state.queue_delete(&entry.id.0);
                }
            })
            .await;
        }
        Ok(())
    }

    async fn export(&self) -> Result<Vec<MemoryEntry>, MemoryError> {
        self.inner.export().await
    }
}
