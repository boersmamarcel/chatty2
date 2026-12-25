//! The one-time upload against the fake server.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::api::{ApiError, HiveMemoryApi, PutResult};
use super::fake::FakeHiveMemory;
use super::import::{ImportError, import_id, plan, run};
use super::state::{ImportChoice, SyncState};
use super::wire::{ChangesPage, NewMemoryBody};
use crate::memory::{
    InMemoryStore, MemoryEntry, MemoryId, MemoryStore, Provenance, Scope, SyncableStore,
};
use crate::repositories::conversation_repository::BoxFuture;

fn entry(id: &str, text: &str) -> MemoryEntry {
    MemoryEntry {
        id: MemoryId(id.to_string()),
        text: text.to_string(),
        title: None,
        tags: Default::default(),
        provenance: Provenance::default(),
    }
}

async fn store_of(entries: Vec<MemoryEntry>) -> InMemoryStore {
    let store = InMemoryStore::new();
    for e in entries {
        store.put(e).await.unwrap();
    }
    store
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
async fn a_second_run_sends_nothing() {
    let fake = FakeHiveMemory::new();
    let store = store_of(vec![entry("a", "alpha"), entry("b", "beta")]).await;
    let mut state = SyncState::in_memory();
    let report = run(&fake, &store, &mut state, None, |_| {}).await.unwrap();
    assert_eq!(report.done, 2);
    assert_eq!(fake.puts().len(), 2);
    let report = run(&fake, &store, &mut state, None, |_| {}).await.unwrap();
    assert_eq!(report.done, 0);
    assert_eq!(fake.puts().len(), 2);
    let id = import_id(&entry("a", "alpha")).to_string();
    assert_eq!(state.links.get("a"), Some(&id));
}

#[tokio::test]
async fn two_devices_with_overlapping_entries_leave_one_row_per_text() {
    let fake = FakeHiveMemory::new();
    let one = store_of(vec![entry("a1", "alpha"), entry("b1", "beta")]).await;
    let two = store_of(vec![entry("x9", "beta"), entry("y9", "gamma")]).await;
    run(&fake, &one, &mut SyncState::in_memory(), None, |_| {})
        .await
        .unwrap();
    run(&fake, &two, &mut SyncState::in_memory(), None, |_| {})
        .await
        .unwrap();
    let mut ids: Vec<String> = fake.puts().into_iter().map(|(id, _)| id).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 3);
    for text in ["alpha", "beta", "gamma"] {
        let id = import_id(&entry("any", text)).to_string();
        assert_eq!(fake.text(&id).as_deref(), Some(text));
        assert_eq!(fake.version(&id), Some(1));
    }
}

#[tokio::test]
async fn a_secret_is_listed_and_never_sent() {
    let fake = FakeHiveMemory::new();
    let secret = format!("key is AKIA{}", "Q7ZX".repeat(4));
    let store = store_of(vec![entry("s", &secret), entry("a", "alpha")]).await;
    let state = SyncState::in_memory();
    let planned = plan(&store, &state).await.unwrap();
    assert_eq!(planned.skipped_secret.len(), 1);
    assert_eq!(planned.skipped_secret[0].0, MemoryId("s".into()));
    assert_eq!(planned.to_send.len(), 1);
    let mut state = state;
    run(&fake, &store, &mut state, None, |_| {}).await.unwrap();
    let id = import_id(&entry("s", &secret)).to_string();
    assert!(fake.puts().iter().all(|(sent, _)| *sent != id));
    assert_eq!(fake.puts().len(), 1);
}

#[tokio::test]
async fn project_scope_and_legacy_entries_are_never_sent() {
    let fake = FakeHiveMemory::new();
    let mut project = entry("p", "project note");
    project.provenance.scope = Scope::Project;
    let store = store_of(vec![project, entry("legacy-7", "old"), entry("a", "alpha")]).await;
    let mut state = SyncState::in_memory();
    let planned = plan(&store, &state).await.unwrap();
    assert_eq!(planned.skipped_project, [MemoryId("p".into())]);
    assert_eq!(planned.skipped_legacy, [MemoryId("legacy-7".into())]);
    run(&fake, &store, &mut state, None, |_| {}).await.unwrap();
    assert_eq!(fake.puts().len(), 1);
}

#[tokio::test]
async fn a_cut_connection_resumes_from_the_sidecar() {
    let dir = tempfile::tempdir().unwrap();
    let path = SyncState::sidecar_path(dir.path());
    let fake = FakeHiveMemory::new();
    let texts = ["one", "two", "three", "four", "five"];
    let store = store_of(texts.iter().map(|t| entry(t, t)).collect()).await;

    let cut = CutAfter {
        fake: fake.clone(),
        limit: 2,
        seen: AtomicUsize::new(0),
    };
    let mut state = SyncState::load(&path).unwrap();
    let error = run(&cut, &store, &mut state, None, |_| {})
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        ImportError::Interrupted { done: 2, left: 3 }
    ));
    fake.set_unreachable(false);

    let mut state = SyncState::load(&path).unwrap();
    assert_eq!(state.import_uploaded.len(), 2);
    let before = fake.puts().len();
    let report = run(&fake, &store, &mut state, None, |_| {}).await.unwrap();
    assert_eq!(report.done, 3);
    assert_eq!(fake.puts().len() - before, 3);
    let mut ids: Vec<String> = fake.puts().into_iter().map(|(id, _)| id).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 5);
}

#[tokio::test]
async fn an_entry_without_provenance_is_sent_as_imported() {
    let fake = FakeHiveMemory::new();
    let store = store_of(vec![entry("a", "alpha")]).await;
    run(&fake, &store, &mut SyncState::in_memory(), None, |_| {})
        .await
        .unwrap();
    let page = fake.changes_since("0", 10).await.unwrap();
    let crate::memory::sync::wire::RemoteChange::Upsert(m) = &page.changes[0] else {
        panic!("expected an upsert");
    };
    assert_eq!(m.author, "imported");
    assert_eq!(m.source_conversation.as_deref(), Some("none"));
}

#[tokio::test]
async fn a_selection_sends_only_those() {
    let fake = FakeHiveMemory::new();
    let store = store_of(vec![entry("a", "alpha"), entry("b", "beta")]).await;
    let mut state = SyncState::in_memory();
    let only = [MemoryId("b".into())];
    run(&fake, &store, &mut state, Some(&only), |_| {})
        .await
        .unwrap();
    assert_eq!(fake.puts().len(), 1);
}

#[test]
fn import_id_follows_the_content_only() {
    let a = import_id(&entry("1", "alpha"));
    assert_eq!(a, import_id(&entry("2", "  alpha\n")));
    assert_ne!(a, import_id(&entry("1", "beta")));
    let mut titled = entry("1", "alpha");
    titled.title = Some("T".into());
    assert_ne!(a, import_id(&titled));
    assert_eq!(a.get_version_num(), 5);
}

#[test]
fn reset_forgets_the_upload_but_not_the_server() {
    let mut state = SyncState::in_memory();
    state.set_choice(ImportChoice::Uploaded);
    state.import_uploaded.insert("x".into());
    state.reset();
    assert_eq!(state.import_choice, ImportChoice::Undecided);
    assert!(state.import_uploaded.is_empty());
}

#[tokio::test]
async fn a_pull_after_the_upload_leaves_every_entry_as_it_was() {
    use chrono::{TimeZone, Utc};
    let fake = FakeHiveMemory::new();
    let mut entries = Vec::new();
    for (i, text) in ["alpha", "beta", "gamma"].into_iter().enumerate() {
        let mut e = entry(&format!("id{i}"), text);
        e.provenance.author = format!("author-{i}");
        e.provenance.created_at = Some(
            Utc.with_ymd_and_hms(2024, 1, 2 + i as u32, 3, 4, 5)
                .unwrap(),
        );
        e.provenance.source_conversation = Some(format!("conv-{i}"));
        entries.push(e);
    }
    let store = store_of(entries.clone()).await;
    let mut state = SyncState::in_memory();
    run(&fake, &store, &mut state, None, |_| {}).await.unwrap();
    for e in &entries {
        let remote = state.links.get(&e.id.0).expect("linked");
        assert!(state.versions.contains_key(remote), "version for {remote}");
    }
    let report = super::engine::pull(&fake, &store, &mut state)
        .await
        .unwrap();
    assert_eq!(report.upserted, 0);
    for e in &entries {
        let now = store
            .export()
            .await
            .unwrap()
            .into_iter()
            .find(|x| x.id == e.id)
            .expect("still there");
        assert_eq!(now.provenance.author, e.provenance.author);
        assert_eq!(now.provenance.created_at, e.provenance.created_at);
        assert_eq!(
            now.provenance.source_conversation,
            e.provenance.source_conversation
        );
    }
}
