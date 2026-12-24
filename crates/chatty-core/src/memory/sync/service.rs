//! [`MemorySyncService`]: keeps the local memory in step with Hive in the
//! background (AGE-2543).
//!
//! One loop on the tokio runtime: [`pull`](SyncedMemoryStore::pull), then
//! [`drain`](SyncedMemoryStore::drain), then wait. The wait is a minute, five
//! seconds after a local write, and doubles after an error up to ten
//! minutes. An error is logged by kind and goes no further: a turn never
//! waits for the network, because the agent reads and writes the local copy.
//! Signed out, the service is the local store and nothing else: no loop, no
//! sidecar file, no request.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hive_client::HiveSession;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use super::api::{ApiError, HiveMemoryApi, HttpHiveMemoryApi};
use super::state::SyncState;
use super::store::SyncedMemoryStore;
use crate::memory::{
    MemoryEntry, MemoryError, MemoryId, MemoryStore, NewMemory, Page, ScoredMemory, SearchQuery,
    SyncableStore,
};

/// How long the loop waits between cycles.
#[derive(Clone, Copy, Debug)]
pub struct SyncIntervals {
    /// After a good cycle.
    pub base: Duration,
    /// After a local write, at most.
    pub after_write: Duration,
    /// The longest the wait grows to after errors.
    pub max: Duration,
}

impl Default for SyncIntervals {
    fn default() -> Self {
        Self {
            base: Duration::from_secs(60),
            after_write: Duration::from_secs(5),
            max: Duration::from_secs(600),
        }
    }
}

/// The wait after an error: double, up to `max`.
fn backed_off(current: Duration, intervals: &SyncIntervals) -> Duration {
    current.saturating_mul(2).min(intervals.max)
}

/// The store the agent sees: the synced store, which tells the loop about
/// each local write so it syncs soon.
struct WakingStore<S: SyncableStore> {
    inner: Arc<SyncedMemoryStore<S>>,
    wake: Arc<Notify>,
}

#[async_trait]
impl<S: SyncableStore> MemoryStore for WakingStore<S> {
    async fn remember(&self, memory: NewMemory) -> Result<MemoryId, MemoryError> {
        let id = self.inner.remember(memory).await?;
        self.wake.notify_one();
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
        self.wake.notify_one();
        Ok(())
    }

    async fn purge(&self) -> Result<(), MemoryError> {
        self.inner.purge().await?;
        self.wake.notify_one();
        Ok(())
    }

    async fn export(&self) -> Result<Vec<MemoryEntry>, MemoryError> {
        self.inner.export().await
    }
}

struct Running {
    handle: JoinHandle<()>,
}

pub struct MemorySyncService<S: SyncableStore + 'static> {
    synced: Arc<SyncedMemoryStore<S>>,
    store: Arc<dyn MemoryStore>,
    wake: Arc<Notify>,
    stop: Arc<Notify>,
    signed_in: bool,
    intervals: SyncIntervals,
    delay_ms: Arc<AtomicU64>,
    running: Mutex<Option<Running>>,
}

#[cfg(feature = "memory")]
impl MemorySyncService<crate::memory::mv2::Mv2MemoryStore> {
    /// The service over the `.mv2` memory in `data_dir`. `auth = None` (not
    /// signed in) builds the plain local store.
    pub fn new(
        memory_service: crate::services::memory_service::MemoryService,
        hive_url: &str,
        auth: Option<Arc<HiveSession>>,
        data_dir: &Path,
    ) -> Self {
        Self::with_store(
            crate::memory::mv2::Mv2MemoryStore::new(memory_service),
            hive_url,
            auth,
            data_dir,
        )
    }
}

impl<S: SyncableStore + 'static> MemorySyncService<S> {
    /// As `new`, for a local store the caller built.
    pub fn with_store(
        inner: S,
        hive_url: &str,
        auth: Option<Arc<HiveSession>>,
        data_dir: &Path,
    ) -> Self {
        let api = auth.map(|auth| {
            Arc::new(HttpHiveMemoryApi::new(hive_url, Some(auth))) as Arc<dyn HiveMemoryApi>
        });
        let state = match &api {
            None => SyncState::in_memory(),
            Some(_) => match SyncState::load(&SyncState::sidecar_path(data_dir)) {
                Ok(state) => state,
                Err(error) => {
                    // A damaged sidecar is never overwritten: no sync this run.
                    tracing::warn!(
                        error = format!("{error:#}"),
                        "memory sync state unreadable; memory stays on this device"
                    );
                    return Self::from_parts(
                        inner,
                        None,
                        SyncState::in_memory(),
                        Default::default(),
                    );
                }
            },
        };
        Self::from_parts(inner, api, state, SyncIntervals::default())
    }

    /// The pieces given directly (tests use a fake api and short intervals).
    pub fn from_parts(
        inner: S,
        api: Option<Arc<dyn HiveMemoryApi>>,
        state: SyncState,
        intervals: SyncIntervals,
    ) -> Self {
        let signed_in = api.is_some();
        let synced = Arc::new(SyncedMemoryStore::new(inner, api, state));
        let wake = Arc::new(Notify::new());
        let store: Arc<dyn MemoryStore> = if signed_in {
            Arc::new(WakingStore {
                inner: synced.clone(),
                wake: wake.clone(),
            })
        } else {
            synced.clone()
        };
        Self {
            synced,
            store,
            wake,
            stop: Arc::new(Notify::new()),
            signed_in,
            delay_ms: Arc::new(AtomicU64::new(intervals.base.as_millis() as u64)),
            intervals,
            running: Mutex::new(None),
        }
    }

    /// The store to hand to the agent factory.
    pub fn store(&self) -> Arc<dyn MemoryStore> {
        self.store.clone()
    }

    /// The synced store itself, for display and tests.
    pub fn synced(&self) -> &Arc<SyncedMemoryStore<S>> {
        &self.synced
    }

    /// The wait the loop is using now (grows after errors).
    pub fn current_delay(&self) -> Duration {
        Duration::from_millis(self.delay_ms.load(Ordering::Relaxed))
    }

    pub fn is_running(&self) -> bool {
        self.running.lock().unwrap().is_some()
    }

    /// Start the loop. Signed out, or already started: does nothing.
    pub fn start(&self) {
        if !self.signed_in {
            return;
        }
        let mut running = self.running.lock().unwrap();
        if running.is_some() {
            return;
        }
        let handle = tokio::spawn(run_loop(
            self.synced.clone(),
            self.wake.clone(),
            self.stop.clone(),
            self.delay_ms.clone(),
            self.intervals,
        ));
        *running = Some(Running { handle });
    }

    /// End the loop and wait for it.
    pub async fn stop(&self) {
        let running = self.running.lock().unwrap().take();
        if let Some(running) = running {
            self.stop.notify_one();
            let _ = running.handle.await;
            self.synced.save_pending().await;
        }
    }
}

async fn cycle<S: SyncableStore>(store: &SyncedMemoryStore<S>) -> Result<(), ApiError> {
    let pulled = store.pull().await.map(|_| ());
    let drained = store.drain().await.map(|_| ());
    pulled.and(drained)
}

fn kind(error: &ApiError) -> &'static str {
    match error {
        ApiError::CursorExpired => "cursor_expired",
        ApiError::SignedOut => "signed_out",
        ApiError::Other(_) => "other",
    }
}

async fn run_loop<S: SyncableStore>(
    store: Arc<SyncedMemoryStore<S>>,
    wake: Arc<Notify>,
    stop: Arc<Notify>,
    delay_ms: Arc<AtomicU64>,
    intervals: SyncIntervals,
) {
    let mut delay = intervals.base;
    loop {
        let outcome = tokio::select! {
            _ = stop.notified() => return,
            outcome = cycle(&store) => outcome,
        };
        let failing = match outcome {
            Ok(()) => {
                delay = intervals.base;
                false
            }
            Err(error) => {
                delay = backed_off(delay, &intervals);
                tracing::warn!(kind = kind(&error), "memory sync cycle failed; will retry");
                true
            }
        };
        delay_ms.store(delay.as_millis() as u64, Ordering::Relaxed);

        let sleep = tokio::time::sleep(delay);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                _ = stop.notified() => return,
                _ = &mut sleep => break,
                // A local write shortens a normal wait, never a backoff.
                _ = wake.notified(), if !failing => {
                    let soon = intervals.after_write.min(delay);
                    sleep.as_mut().reset(tokio::time::Instant::now() + soon);
                }
            }
        }
    }
}

/// The service running in this process, so the agent factory and the exit
/// path can reach it without each caller passing it along.
#[cfg(feature = "memory")]
static INSTALLED: Mutex<Option<Arc<MemorySyncService<crate::memory::mv2::Mv2MemoryStore>>>> =
    Mutex::new(None);

/// Make `service` the process's memory: the agent factory uses its store
/// when the caller passes none.
#[cfg(feature = "memory")]
pub fn install(service: Arc<MemorySyncService<crate::memory::mv2::Mv2MemoryStore>>) {
    *INSTALLED.lock().unwrap() = Some(service);
}

/// The installed service's store, when a signed-in service was installed.
pub fn installed_store() -> Option<Arc<dyn MemoryStore>> {
    #[cfg(feature = "memory")]
    {
        let service = INSTALLED.lock().unwrap().clone()?;
        service.signed_in.then(|| service.store())
    }
    #[cfg(not(feature = "memory"))]
    {
        None
    }
}

/// Stop the installed service's loop, if any.
pub async fn stop_installed() {
    #[cfg(feature = "memory")]
    {
        let service = INSTALLED.lock().unwrap().take();
        if let Some(service) = service {
            service.stop().await;
        }
    }
}
