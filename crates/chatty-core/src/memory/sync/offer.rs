//! The one-time offer to upload the memories already on this computer after
//! the first sign-in (AGE-2544).
//!
//! [`UploadOffer::check`] says whether to ask and what to say (counts only,
//! never memory text). [`UploadOffer::answer`] records the choice in the
//! sidecar *before* any request goes out, so a run cut short is never asked
//! about again; [`UploadOffer::resume`] finishes it on the next start. A
//! frontend (the TUI prompt, later the desktop dialog) reads this state and
//! draws its own question.

use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::import::{ImportError, ImportPlan, ImportProgress, ImportReport, plan};
use super::service::MemorySyncService;
use super::state::ImportChoice;
use crate::memory::SyncableStore;

/// What to tell the person: how many entries would go, and how many stay.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OfferView {
    pub to_upload: usize,
    pub skipped_secret: usize,
    pub skipped_project: usize,
}

impl OfferView {
    fn of(plan: &ImportPlan) -> Option<Self> {
        let view = Self {
            to_upload: plan.to_send.len(),
            skipped_secret: plan.skipped_secret.len(),
            skipped_project: plan.skipped_project.len(),
        };
        (view.to_upload > 0).then_some(view)
    }
}

/// The person's answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OfferAnswer {
    /// Upload now, in the background.
    Upload,
    /// Never upload, never ask again.
    KeepLocal,
    /// Ask again at the next start.
    Later,
}

/// An upload running in the background.
pub struct UploadRun {
    progress: watch::Receiver<ImportProgress>,
    task: JoinHandle<Result<ImportReport, ImportError>>,
}

impl UploadRun {
    /// How far the run is.
    pub fn progress(&self) -> ImportProgress {
        *self.progress.borrow()
    }

    /// Wait for the run to end. An interrupted run resumes at the next start.
    pub async fn finish(self) -> Result<ImportReport, ImportError> {
        match self.task.await {
            Ok(result) => result,
            Err(_) => Err(ImportError::Interrupted { done: 0, left: 0 }),
        }
    }
}

pub struct UploadOffer;

impl UploadOffer {
    /// `Some` only when signed in, no choice was made before, and at least
    /// one entry may leave the device.
    pub async fn check<S: SyncableStore + 'static>(
        service: &MemorySyncService<S>,
    ) -> Option<OfferView> {
        let synced = service.synced();
        if !synced.is_signed_in() {
            return None;
        }
        let state = synced.state().await;
        if state.import_choice != ImportChoice::Undecided {
            return None;
        }
        match plan(synced.inner(), &state).await {
            Ok(planned) => OfferView::of(&planned),
            Err(_) => {
                tracing::warn!("could not count the local memories for the upload offer");
                None
            }
        }
    }

    /// Record the answer. `Upload` saves the choice, then starts the run and
    /// returns it; the others return `None`. Fails (and sends nothing) when
    /// the choice cannot be saved.
    pub async fn answer<S: SyncableStore + 'static>(
        service: &MemorySyncService<S>,
        answer: OfferAnswer,
    ) -> Result<Option<UploadRun>, ImportError> {
        let synced = service.synced();
        if !synced.is_signed_in() {
            return Ok(None);
        }
        match answer {
            OfferAnswer::Later => Ok(None),
            OfferAnswer::KeepLocal => {
                synced.record_choice(ImportChoice::KeptLocal).await?;
                Ok(None)
            }
            OfferAnswer::Upload => {
                synced.record_choice(ImportChoice::Uploaded).await?;
                Ok(Some(Self::start(service)))
            }
        }
    }

    /// After a restart: finish an upload the person chose but that did not
    /// end. `None` when there is nothing left to send.
    pub async fn resume<S: SyncableStore + 'static>(
        service: &MemorySyncService<S>,
    ) -> Option<UploadRun> {
        let synced = service.synced();
        if !synced.is_signed_in() {
            return None;
        }
        let state = synced.state().await;
        if state.import_choice != ImportChoice::Uploaded {
            return None;
        }
        let planned = plan(synced.inner(), &state).await.ok()?;
        (!planned.to_send.is_empty()).then(|| Self::start(service))
    }

    fn start<S: SyncableStore + 'static>(service: &MemorySyncService<S>) -> UploadRun {
        let synced = service.synced().clone();
        let (tx, progress) = watch::channel(ImportProgress { done: 0, total: 0 });
        let task = tokio::spawn(async move {
            synced
                .run_import(|step| {
                    let _ = tx.send(step);
                })
                .await
        });
        UploadRun { progress, task }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::memory::sync::api::{ApiError, HiveMemoryApi, PutResult};
    use crate::memory::sync::fake::FakeHiveMemory;
    use crate::memory::sync::import::import_id;
    use crate::memory::sync::service::SyncIntervals;
    use crate::memory::sync::state::SyncState;
    use crate::memory::sync::wire::{ChangesPage, NewMemoryBody};
    use crate::memory::{InMemoryStore, MemoryEntry, MemoryId, Provenance, Scope};
    use crate::repositories::conversation_repository::BoxFuture;

    fn entry(id: &str, text: &str, scope: Scope) -> MemoryEntry {
        MemoryEntry {
            id: MemoryId(id.to_string()),
            text: text.to_string(),
            title: None,
            tags: Default::default(),
            provenance: Provenance {
                scope,
                ..Provenance::default()
            },
        }
    }

    async fn store_of(entries: &[MemoryEntry]) -> InMemoryStore {
        let store = InMemoryStore::new();
        for e in entries {
            store.put(e.clone()).await.unwrap();
        }
        store
    }

    fn service_with(
        store: InMemoryStore,
        api: Option<Arc<dyn HiveMemoryApi>>,
        state: SyncState,
    ) -> MemorySyncService<InMemoryStore> {
        MemorySyncService::from_parts(store, api, state, SyncIntervals::default())
    }

    fn three() -> Vec<MemoryEntry> {
        ["alpha", "beta", "gamma"]
            .iter()
            .map(|t| entry(&format!("id-{t}"), t, Scope::User))
            .collect()
    }

    /// Cuts the connection once `limit` puts have gone through.
    struct CutAfter {
        fake: FakeHiveMemory,
        limit: usize,
        seen: AtomicUsize,
    }

    impl HiveMemoryApi for CutAfter {
        fn changes_since(
            &self,
            cursor: &str,
            limit: usize,
        ) -> BoxFuture<'static, Result<ChangesPage, ApiError>> {
            self.fake.changes_since(cursor, limit)
        }
        fn put(
            &self,
            id: &str,
            body: &NewMemoryBody,
            if_match: Option<i64>,
        ) -> BoxFuture<'static, Result<PutResult, ApiError>> {
            if self.seen.fetch_add(1, Ordering::SeqCst) >= self.limit {
                self.fake.set_unreachable(true);
            }
            self.fake.put(id, body, if_match)
        }
        fn delete(&self, id: &str) -> BoxFuture<'static, Result<(), ApiError>> {
            self.fake.delete(id)
        }
    }

    #[tokio::test]
    async fn no_offer_when_signed_out() {
        let service = service_with(store_of(&three()).await, None, SyncState::in_memory());
        assert_eq!(UploadOffer::check(&service).await, None);
        assert!(
            UploadOffer::answer(&service, OfferAnswer::Upload)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn no_offer_with_nothing_to_send() {
        let fake = FakeHiveMemory::new();
        let only_project = [entry("p", "proj", Scope::Project)];
        let service = service_with(
            store_of(&only_project).await,
            Some(Arc::new(fake)),
            SyncState::in_memory(),
        );
        assert_eq!(UploadOffer::check(&service).await, None);
    }

    #[tokio::test]
    async fn counts_leave_out_project_and_secret_entries() {
        let secret = format!("key is AKIA{}", "Q7ZX".repeat(4));
        let mut entries = three();
        entries.push(entry("proj", "only here", Scope::Project));
        entries.push(entry("sec", &secret, Scope::User));
        let service = service_with(
            store_of(&entries).await,
            Some(Arc::new(FakeHiveMemory::new())),
            SyncState::in_memory(),
        );
        let view = UploadOffer::check(&service).await.unwrap();
        assert_eq!(
            view,
            OfferView {
                to_upload: 3,
                skipped_secret: 1,
                skipped_project: 1
            }
        );
    }

    #[tokio::test]
    async fn upload_and_keep_local_are_never_asked_again() {
        for answer in [OfferAnswer::Upload, OfferAnswer::KeepLocal] {
            let fake = FakeHiveMemory::new();
            let service = service_with(
                store_of(&three()).await,
                Some(Arc::new(fake.clone())),
                SyncState::in_memory(),
            );
            let run = UploadOffer::answer(&service, answer).await.unwrap();
            let sent = match run {
                Some(run) => {
                    let report = run.finish().await.unwrap();
                    assert_eq!(report.done, 3);
                    true
                }
                None => false,
            };
            assert_eq!(sent, answer == OfferAnswer::Upload);
            assert_eq!(fake.puts().len(), if sent { 3 } else { 0 });
            assert_eq!(UploadOffer::check(&service).await, None);
        }
    }

    #[tokio::test]
    async fn later_asks_again_and_sends_nothing() {
        let fake = FakeHiveMemory::new();
        let service = service_with(
            store_of(&three()).await,
            Some(Arc::new(fake.clone())),
            SyncState::in_memory(),
        );
        assert!(
            UploadOffer::answer(&service, OfferAnswer::Later)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(fake.calls(), 0);
        assert_eq!(UploadOffer::check(&service).await.unwrap().to_upload, 3);
    }

    #[tokio::test]
    async fn upload_saves_the_choice_first_and_resumes_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = SyncState::sidecar_path(dir.path());
        let fake = FakeHiveMemory::new();

        // First run: the connection dies after one entry.
        let cut = CutAfter {
            fake: fake.clone(),
            limit: 1,
            seen: AtomicUsize::new(0),
        };
        let service = service_with(
            store_of(&three()).await,
            Some(Arc::new(cut)),
            SyncState::load(&path).unwrap(),
        );
        let run = UploadOffer::answer(&service, OfferAnswer::Upload)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            run.finish().await,
            Err(ImportError::Interrupted { .. })
        ));
        drop(service);

        // Restart: the choice is on disk, so no second offer; the run resumes.
        fake.set_unreachable(false);
        let state = SyncState::load(&path).unwrap();
        assert_eq!(state.import_choice, ImportChoice::Uploaded);
        let service = service_with(
            store_of(&three()).await,
            Some(Arc::new(fake.clone())),
            state,
        );
        assert_eq!(UploadOffer::check(&service).await, None);
        let run = UploadOffer::resume(&service).await.unwrap();
        let report = run.finish().await.unwrap();
        assert_eq!(report.done, 2);
        assert!(UploadOffer::resume(&service).await.is_none());
        let mut ids: Vec<String> = fake.puts().into_iter().map(|(id, _)| id).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 3);
    }

    #[tokio::test]
    async fn a_second_device_uploads_no_duplicates() {
        let fake = FakeHiveMemory::new();
        for device in 0..2 {
            // Another device: its own ids, the same memories.
            let entries: Vec<MemoryEntry> = three()
                .into_iter()
                .map(|mut e| {
                    e.id = MemoryId(format!("dev{device}-{}", e.id.0));
                    e
                })
                .collect();
            let service = service_with(
                store_of(&entries).await,
                Some(Arc::new(fake.clone())),
                SyncState::in_memory(),
            );
            let run = UploadOffer::answer(&service, OfferAnswer::Upload)
                .await
                .unwrap()
                .unwrap();
            run.finish().await.unwrap();
        }
        let mut ids: Vec<String> = fake.puts().into_iter().map(|(id, _)| id).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 3);
        for e in three() {
            assert!(fake.text(&import_id(&e).to_string()).is_some());
        }
    }
}
