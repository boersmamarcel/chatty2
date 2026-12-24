//! Memory sync against the fake server and in-memory stores.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::api::{ApiError, HiveMemoryApi, HttpHiveMemoryApi, PutResult};
use super::fake::FakeHiveMemory;
use super::import::import_id;
use super::state::{QueueItem, SyncState};
use super::wire::{ChangesPage, NewMemoryBody};
use super::{SyncedMemoryStore, drain, pull};
use crate::memory::{
    InMemoryStore, MemoryEntry, MemoryId, MemoryStore, NewMemory, Provenance, Scope, SyncableStore,
    conformance,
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

async fn texts<S: MemoryStore>(store: &S) -> Vec<String> {
    let mut texts: Vec<String> = store
        .export()
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.text)
        .collect();
    texts.sort();
    texts
}

fn synced(fake: &FakeHiveMemory, state: SyncState) -> SyncedMemoryStore<InMemoryStore> {
    SyncedMemoryStore::new(InMemoryStore::new(), Some(Arc::new(fake.clone())), state)
}

#[tokio::test]
async fn pull_applies_upserts_and_a_second_pull_applies_nothing() {
    let fake = FakeHiveMemory::new();
    fake.save("a", "alpha");
    fake.save("b", "beta");
    let store = InMemoryStore::new();
    let mut state = SyncState::in_memory();

    let report = pull(&fake, &store, &mut state).await.unwrap();
    assert_eq!((report.upserted, report.deleted), (2, 0));
    assert_eq!(texts(&store).await, ["alpha", "beta"]);
    assert_ne!(state.cursor, "0");

    let report = pull(&fake, &store, &mut state).await.unwrap();
    assert_eq!((report.upserted, report.deleted), (0, 0));
    assert_eq!(texts(&store).await, ["alpha", "beta"]);

    // A newer version replaces the entry; the id and creation time stay.
    fake.save("a", "alpha two");
    pull(&fake, &store, &mut state).await.unwrap();
    assert_eq!(texts(&store).await, ["alpha two", "beta"]);
}

#[tokio::test]
async fn a_tombstone_removes_the_entry_locally() {
    let fake = FakeHiveMemory::new();
    fake.save("a", "alpha");
    fake.save("b", "beta");
    let store = InMemoryStore::new();
    let mut state = SyncState::in_memory();
    pull(&fake, &store, &mut state).await.unwrap();

    fake.delete_entry("a");
    let report = pull(&fake, &store, &mut state).await.unwrap();
    assert_eq!(report.deleted, 1);
    assert_eq!(texts(&store).await, ["beta"]);
    assert!(!state.versions.contains_key("a"));
}

#[cfg(feature = "memory")]
#[tokio::test]
async fn a_pulled_tombstone_leaves_no_bytes_in_the_data_dir() {
    use crate::memory::mv2::Mv2MemoryStore;
    use crate::services::MemoryService;

    const NEEDLE: &str = "quokka secret recipe for lemon tart";
    let dir = tempfile::tempdir().unwrap();
    let store = Mv2MemoryStore::new(MemoryService::open_or_create(dir.path()).await.unwrap());
    let fake = FakeHiveMemory::new();
    fake.save("keep", "an unrelated note about herons");
    fake.save("gone", NEEDLE);
    let mut state = SyncState::in_memory();

    pull(&fake, &store, &mut state).await.unwrap();
    assert_eq!(store.export().await.unwrap().len(), 2);

    fake.delete_entry("gone");
    pull(&fake, &store, &mut state).await.unwrap();
    let left = store.export().await.unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].id.0, "keep");

    let mut todo = vec![dir.path().to_path_buf()];
    let mut files = 0;
    while let Some(d) = todo.pop() {
        for item in std::fs::read_dir(d).unwrap() {
            let path = item.unwrap().path();
            if path.is_dir() {
                todo.push(path);
                continue;
            }
            files += 1;
            let bytes = std::fs::read(&path).unwrap();
            assert!(
                !bytes.windows(NEEDLE.len()).any(|w| w == NEEDLE.as_bytes()),
                "deleted text found in {}",
                path.display()
            );
        }
    }
    assert!(files > 0);
}

#[tokio::test]
async fn the_push_queue_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = SyncState::sidecar_path(dir.path());
    let fake = FakeHiveMemory::new();
    fake.set_unreachable(true);

    let store = synced(&fake, SyncState::load(&path).unwrap());
    let id = store
        .remember(NewMemory::new("ferret facts to remember"))
        .await
        .unwrap();
    let kept = store.export().await.unwrap();
    drop(store);

    // The sidecar holds ids, never memory text, and no temp file is left.
    let sidecar = std::fs::read_to_string(&path).unwrap();
    assert!(sidecar.contains(&id.0));
    assert!(!sidecar.contains("ferret"));
    assert!(!path.with_extension("json.tmp").exists());

    // "Restart": a new store over the same entries and the saved sidecar.
    let local = InMemoryStore::new();
    for e in kept {
        local.put(e).await.unwrap();
    }
    let mut state = SyncState::load(&path).unwrap();
    assert_eq!(state.queue, [QueueItem::Put(id.0.clone())]);
    fake.set_unreachable(false);
    drain(&fake, &local, &mut state).await.unwrap();
    assert_eq!(fake.puts(), [(id.0.clone(), None)]);
    assert_eq!(
        fake.text(&id.0).as_deref(),
        Some("ferret facts to remember")
    );
    assert!(SyncState::load(&path).unwrap().queue.is_empty());
}

#[tokio::test]
async fn offline_then_online_sends_the_entry_once() {
    let fake = FakeHiveMemory::new();
    let store = synced(&fake, SyncState::in_memory());
    fake.set_unreachable(true);

    let id = store
        .remember(NewMemory::new("written offline"))
        .await
        .unwrap();
    assert!(store.drain().await.is_err());
    assert_eq!(store.state().await.queue, [QueueItem::Put(id.0.clone())]);
    assert!(fake.puts().is_empty());
    // Reads still work offline.
    assert_eq!(texts(&store).await, ["written offline"]);

    fake.set_unreachable(false);
    let report = store.drain().await.unwrap();
    assert_eq!(report.sent, 1);
    assert_eq!(fake.puts(), [(id.0.clone(), None)]);
    store.drain().await.unwrap();
    assert_eq!(fake.puts().len(), 1);
    assert!(store.state().await.queue.is_empty());
    assert_eq!(store.state().await.versions.get(&id.0), Some(&1));
}

#[tokio::test]
async fn a_stale_put_pulls_then_puts_again_with_the_new_version() {
    let fake = FakeHiveMemory::new();
    fake.save("x", "first text");
    let local = InMemoryStore::new();
    let mut state = SyncState::in_memory();
    pull(&fake, &local, &mut state).await.unwrap();
    assert_eq!(state.versions.get("x"), Some(&1));

    state.queue_put("x");
    // Another device changes the entry before this one pushes.
    fake.save("x", "edited elsewhere");

    let report = drain(&fake, &local, &mut state).await.unwrap();
    assert_eq!(report.sent, 1);
    assert_eq!(
        fake.puts(),
        [("x".to_string(), Some(1)), ("x".to_string(), Some(2))]
    );
    assert_eq!(fake.version("x"), Some(3));
    assert_eq!(state.versions.get("x"), Some(&3));
    assert!(state.queue.is_empty());
}

#[tokio::test]
async fn a_full_resync_rebuilds_the_local_copy_and_keeps_an_unsynced_entry() {
    let fake = FakeHiveMemory::new();
    fake.save("a", "alpha");
    fake.save("b", "beta");
    let store = synced(&fake, SyncState::in_memory());
    store.pull().await.unwrap();
    let unsynced = store
        .remember(NewMemory::new("written here"))
        .await
        .unwrap();
    // Lost locally, and deleted on the server with the tombstone pruned.
    store.inner().delete(&MemoryId("a".into())).await.unwrap();
    fake.delete_entry("b");
    fake.expire_cursors();
    fake.save("c", "gamma");

    store.pull().await.unwrap();
    assert_eq!(texts(&store).await, ["alpha", "gamma", "written here"]);
    assert_eq!(
        store.state().await.queue,
        [QueueItem::Put(unsynced.0.clone())]
    );
}

#[tokio::test]
async fn a_project_entry_and_a_secret_are_never_sent() {
    let fake = FakeHiveMemory::new();
    let store = synced(&fake, SyncState::in_memory());

    let mut project = NewMemory::new("only about this repository");
    project.scope = Scope::Project;
    store.remember(project).await.unwrap();
    // Built at run time so no secret-shaped literal sits in the source.
    let key = format!("AKIA{}", "Q7ZX".repeat(4));
    assert!(
        store
            .remember(NewMemory::new(format!("the key is {key}")))
            .await
            .is_err()
    );
    assert!(store.state().await.queue.is_empty());
    store.drain().await.unwrap();

    // A secret that reached the local store another way is dropped at the
    // push, not sent.
    let local = InMemoryStore::new();
    local
        .put(entry("leaky", &format!("token {key}")))
        .await
        .unwrap();
    let mut state = SyncState::in_memory();
    state.queue_put("leaky");
    let report = drain(&fake, &local, &mut state).await.unwrap();
    assert_eq!(report.dropped, 1);
    assert!(state.queue.is_empty());
    assert!(fake.puts().is_empty());
    assert_eq!(fake.calls(), 0);
}

/// Serves one decoded page, whatever the cursor.
struct Scripted(ChangesPage);

impl HiveMemoryApi for Scripted {
    fn changes_since(
        &self,
        _: &str,
        _: usize,
    ) -> BoxFuture<'static, Result<ChangesPage, ApiError>> {
        let page = self.0.clone();
        Box::pin(async move { Ok(page) })
    }
    fn put(
        &self,
        _: &str,
        _: &NewMemoryBody,
        _: Option<i64>,
    ) -> BoxFuture<'static, Result<PutResult, ApiError>> {
        Box::pin(async { Err(anyhow::anyhow!("not scripted").into()) })
    }
    fn delete(&self, _: &str) -> BoxFuture<'static, Result<(), ApiError>> {
        Box::pin(async { Err(anyhow::anyhow!("not scripted").into()) })
    }
}

#[tokio::test]
async fn an_unknown_change_shape_is_skipped_and_the_rest_applied() {
    let page: ChangesPage = serde_json::from_value(serde_json::json!({
        "changes": [
            {"id": "a", "text": "alpha", "version": 1, "future_field": {"x": 1}},
            {"id": 7, "text": "a number for an id"},
            {"id": "b", "text": ["not", "a", "string"]},
            {"id": "c", "text": "gamma", "scope": "a scope from the future"},
            {"nothing": "known"},
            {"id": "d", "text": "delta", "version": 2}
        ],
        "next_cursor": "9"
    }))
    .unwrap();
    assert_eq!(page.received, 6);
    let store = InMemoryStore::new();
    let mut state = SyncState::in_memory();
    pull(&Scripted(page), &store, &mut state).await.unwrap();
    assert_eq!(texts(&store).await, ["alpha", "delta"]);
    assert_eq!(state.cursor, "9");
}

/// The fake, except that its second page read fails.
struct FailsOnSecondPage {
    fake: FakeHiveMemory,
    reads: AtomicUsize,
}

impl HiveMemoryApi for FailsOnSecondPage {
    fn changes_since(
        &self,
        cursor: &str,
        limit: usize,
    ) -> BoxFuture<'static, Result<ChangesPage, ApiError>> {
        if self.reads.fetch_add(1, Ordering::SeqCst) == 1 {
            return Box::pin(async { Err(anyhow::anyhow!("connection reset").into()) });
        }
        self.fake.changes_since(cursor, limit)
    }
    fn put(
        &self,
        id: &str,
        body: &NewMemoryBody,
        if_match: Option<i64>,
    ) -> BoxFuture<'static, Result<PutResult, ApiError>> {
        self.fake.put(id, body, if_match)
    }
    fn delete(&self, id: &str) -> BoxFuture<'static, Result<(), ApiError>> {
        self.fake.delete(id)
    }
}

#[tokio::test]
async fn an_error_mid_pull_keeps_the_cursor_and_applies_nothing() {
    let fake = FakeHiveMemory::new();
    for i in 0..150 {
        fake.save(&format!("m{i}"), &format!("note {i}"));
    }
    let api = FailsOnSecondPage {
        fake: fake.clone(),
        reads: AtomicUsize::new(0),
    };
    let store = InMemoryStore::new();
    let mut state = SyncState::in_memory();

    assert!(pull(&api, &store, &mut state).await.is_err());
    assert_eq!(state.cursor, "0");
    assert!(state.versions.is_empty());
    assert!(texts(&store).await.is_empty());

    // The next pull starts over and takes all of it.
    let report = pull(&api, &store, &mut state).await.unwrap();
    assert_eq!(report.upserted, 150);
    assert_eq!(state.cursor, "150");
}

#[tokio::test]
async fn a_linked_remote_id_updates_the_local_entry_instead_of_adding_one() {
    let fake = FakeHiveMemory::new();
    fake.save("remote-1", "server text");
    let store = InMemoryStore::new();
    store.put(entry("local-1", "old local text")).await.unwrap();
    let mut state = SyncState::in_memory();
    state.links.insert("local-1".into(), "remote-1".into());

    pull(&fake, &store, &mut state).await.unwrap();
    let all = store.export().await.unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(
        (all[0].id.0.as_str(), all[0].text.as_str()),
        ("local-1", "server text")
    );

    fake.delete_entry("remote-1");
    pull(&fake, &store, &mut state).await.unwrap();
    assert!(store.export().await.unwrap().is_empty());
    assert!(state.links.is_empty());
}

#[tokio::test]
async fn a_delete_is_sent_and_a_refused_put_is_dropped() {
    let fake = FakeHiveMemory::new();
    let store = synced(&fake, SyncState::in_memory());
    let id = store
        .remember(NewMemory::new("to be removed"))
        .await
        .unwrap();
    store.drain().await.unwrap();
    assert!(fake.text(&id.0).is_some());

    store.delete(&id).await.unwrap();
    assert!(texts(&store).await.is_empty());
    store.drain().await.unwrap();
    assert_eq!(fake.deletes(), vec![id.0.clone()]);
    assert!(fake.text(&id.0).is_none());

    fake.set_refuse_puts(true);
    store
        .remember(NewMemory::new("refused text"))
        .await
        .unwrap();
    let report = store.drain().await.unwrap();
    assert_eq!((report.sent, report.dropped), (0, 1));
    assert!(store.state().await.queue.is_empty());
}

#[tokio::test]
async fn not_signed_in_nothing_is_queued_written_or_requested() {
    let dir = tempfile::tempdir().unwrap();
    let path = SyncState::sidecar_path(dir.path());
    let fake = FakeHiveMemory::new();
    let store = SyncedMemoryStore::new(InMemoryStore::new(), None, SyncState::load(&path).unwrap());

    let id = store.remember(NewMemory::new("local only")).await.unwrap();
    store.remember(NewMemory::new("also local")).await.unwrap();
    store.delete(&id).await.unwrap();
    store.pull().await.unwrap();
    store.drain().await.unwrap();
    store.purge().await.unwrap();

    assert!(!path.exists());
    assert!(store.state().await.queue.is_empty());
    assert_eq!(fake.calls(), 0);
}

#[tokio::test]
async fn the_synced_store_passes_conformance() {
    conformance::run(|| synced(&FakeHiveMemory::new(), SyncState::in_memory())).await;
}

#[tokio::test]
async fn the_http_api_maps_the_servers_answers() {
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/memory/changes"))
        .and(query_param("since", "5"))
        .respond_with(
            ResponseTemplate::new(410)
                .set_body_json(serde_json::json!({"error": "cursor_expired"})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/memory/changes"))
        .and(query_param("since", "0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "changes": [{"id": "a", "text": "alpha", "version": 4}, {"id": "b", "deleted": true}],
            "next_cursor": "8"
        })))
        .mount(&server)
        .await;
    for (id, status, body) in [
        ("stale", 412, serde_json::json!({"version": 9})),
        ("gone", 410, serde_json::json!({"error": "deleted"})),
        ("bad", 422, serde_json::json!({"message": "too long"})),
    ] {
        Mock::given(method("PUT"))
            .and(path(format!("/api/memory/{id}")))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(&server)
            .await;
    }
    Mock::given(method("PUT"))
        .and(path("/api/memory/fresh"))
        .and(header("if-match", "3"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"version": 4})))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/api/memory/missing"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    let api = HttpHiveMemoryApi::new(&server.uri(), None);
    assert!(matches!(
        api.changes_since("5", 100).await,
        Err(ApiError::CursorExpired)
    ));
    let page = api.changes_since("0", 100).await.unwrap();
    assert_eq!(page.changes.len(), 2);
    assert_eq!(page.next_cursor.as_deref(), Some("8"));

    let body = NewMemoryBody::from(&entry("x", "t"));
    assert_eq!(
        api.put("stale", &body, Some(1)).await.unwrap(),
        PutResult::Stale { version: 9 }
    );
    assert_eq!(api.put("gone", &body, None).await.unwrap(), PutResult::Gone);
    assert_eq!(
        api.put("bad", &body, None).await.unwrap(),
        PutResult::Refused("too long".into())
    );
    assert_eq!(
        api.put("fresh", &body, Some(3)).await.unwrap(),
        PutResult::Stored { version: 4 }
    );
    api.delete("missing").await.unwrap();
}

// --- A write never waits for a sync (AGE-3473) ---

/// The request a [`Holdable`] holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Call {
    Changes,
    Put,
    Delete,
}

/// One armed hold: the next matching request waits until it is let go.
struct Hold {
    call: Call,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Semaphore>,
    fail: Arc<std::sync::atomic::AtomicBool>,
}

/// The test's side of a [`Hold`].
struct Held {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Semaphore>,
    fail: Arc<std::sync::atomic::AtomicBool>,
}

impl Held {
    /// Wait until the held request has arrived.
    async fn arrived(&self) {
        tokio::time::timeout(std::time::Duration::from_secs(5), self.entered.notified())
            .await
            .expect("the held request never arrived");
    }

    /// Let it go on to the server, or fail it like a network error.
    fn release(&self, fail: bool) {
        self.fail.store(fail, Ordering::SeqCst);
        self.release.add_permits(1);
    }
}

/// The fake server, with one request that a test can hold.
#[derive(Clone, Default)]
struct Holdable {
    fake: FakeHiveMemory,
    armed: Arc<std::sync::Mutex<Option<Hold>>>,
}

impl Holdable {
    fn arm(&self, call: Call) -> Held {
        let hold = Hold {
            call,
            entered: Arc::default(),
            release: Arc::new(tokio::sync::Semaphore::new(0)),
            fail: Arc::default(),
        };
        let held = Held {
            entered: hold.entered.clone(),
            release: hold.release.clone(),
            fail: hold.fail.clone(),
        };
        *self.armed.lock().unwrap() = Some(hold);
        held
    }

    fn take(&self, call: Call) -> Option<Hold> {
        let mut armed = self.armed.lock().unwrap();
        if armed.as_ref().is_some_and(|h| h.call == call) {
            armed.take()
        } else {
            None
        }
    }
}

/// Wait while held; true when the test failed the request.
async fn wait_if(hold: Option<Hold>) -> bool {
    let Some(hold) = hold else {
        return false;
    };
    hold.entered.notify_one();
    hold.release.acquire().await.unwrap().forget();
    hold.fail.load(Ordering::SeqCst)
}

fn held_failure() -> ApiError {
    anyhow::anyhow!("the held request failed").into()
}

impl HiveMemoryApi for Holdable {
    fn changes_since(
        &self,
        cursor: &str,
        limit: usize,
    ) -> BoxFuture<'static, Result<ChangesPage, ApiError>> {
        let hold = self.take(Call::Changes);
        let (fake, cursor) = (self.fake.clone(), cursor.to_string());
        Box::pin(async move {
            if wait_if(hold).await {
                return Err(held_failure());
            }
            fake.changes_since(&cursor, limit).await
        })
    }

    fn put(
        &self,
        id: &str,
        body: &NewMemoryBody,
        if_match: Option<i64>,
    ) -> BoxFuture<'static, Result<PutResult, ApiError>> {
        let hold = self.take(Call::Put);
        let (fake, id, body) = (self.fake.clone(), id.to_string(), body.clone());
        Box::pin(async move {
            if wait_if(hold).await {
                return Err(held_failure());
            }
            fake.put(&id, &body, if_match).await
        })
    }

    fn delete(&self, id: &str) -> BoxFuture<'static, Result<(), ApiError>> {
        let hold = self.take(Call::Delete);
        let (fake, id) = (self.fake.clone(), id.to_string());
        Box::pin(async move {
            if wait_if(hold).await {
                return Err(held_failure());
            }
            fake.delete(&id).await
        })
    }
}

type HeldStore = Arc<SyncedMemoryStore<InMemoryStore>>;

fn held_store(api: &Holdable, path: &std::path::Path) -> HeldStore {
    Arc::new(SyncedMemoryStore::new(
        InMemoryStore::new(),
        Some(Arc::new(api.clone())),
        SyncState::load(path).unwrap(),
    ))
}

/// A write must return well within this while a sync hangs.
const AT_ONCE: std::time::Duration = std::time::Duration::from_secs(2);

#[derive(Clone, Copy, Debug)]
enum SyncKind {
    Pull,
    Drain,
    Import,
}

#[derive(Clone, Copy, Debug)]
enum Write {
    RememberAndDelete,
    Purge,
}

/// Hang `sync`, make `write` while it hangs (each call with its own time
/// limit), let the sync go on (or fail it), then check the changes are in
/// the queue and the sidecar, and that the next drain sends them.
async fn a_write_during(sync: SyncKind, write: Write, fail: bool) {
    let case = format!("{sync:?} / {write:?} / fail={fail}");
    let dir = tempfile::tempdir().unwrap();
    let path = SyncState::sidecar_path(dir.path());
    let api = Holdable::default();
    let store = held_store(&api, &path);

    // An entry the server knows, to delete.
    let old;
    if matches!(sync, SyncKind::Import) {
        old = MemoryId("old".to_string());
        store
            .inner()
            .put(entry("old", "an old note"))
            .await
            .unwrap();
    } else {
        old = store.remember(NewMemory::new("an old note")).await.unwrap();
        store.drain().await.unwrap();
    }
    // Something for the held sync to do.
    let held = match sync {
        SyncKind::Pull => {
            api.fake.save("other", "from another device");
            api.arm(Call::Changes)
        }
        SyncKind::Drain => {
            store
                .remember(NewMemory::new("queued first"))
                .await
                .unwrap();
            api.arm(Call::Put)
        }
        SyncKind::Import => {
            store
                .inner()
                .put(entry("old2", "another old note"))
                .await
                .unwrap();
            api.arm(Call::Put)
        }
    };
    let running = {
        let store = store.clone();
        tokio::spawn(async move {
            match sync {
                SyncKind::Pull => store.pull().await.is_ok(),
                SyncKind::Drain => store.drain().await.is_ok(),
                SyncKind::Import => store.run_import(|_| {}).await.is_ok(),
            }
        })
    };
    held.arrived().await;

    let mut new = None;
    match write {
        Write::RememberAndDelete => {
            let id = tokio::time::timeout(AT_ONCE, store.remember(NewMemory::new("made during")))
                .await
                .unwrap_or_else(|_| panic!("{case}: remember waited for the sync"))
                .unwrap();
            tokio::time::timeout(AT_ONCE, store.delete(&old))
                .await
                .unwrap_or_else(|_| panic!("{case}: delete waited for the sync"))
                .unwrap();
            new = Some(id);
        }
        Write::Purge => {
            tokio::time::timeout(AT_ONCE, store.purge())
                .await
                .unwrap_or_else(|_| panic!("{case}: purge waited for the sync"))
                .unwrap();
        }
    }

    held.release(fail);
    assert_eq!(running.await.unwrap(), !fail, "{case}");

    // The change is in the queue and in the saved sidecar.
    let saved = SyncState::load(&path).unwrap();
    assert_eq!(saved.queue, store.state().await.queue, "{case}");
    if let Some(id) = &new {
        // Queued, or sent already by the drain that was held.
        assert!(
            saved.is_queued_put(&id.0) || api.fake.text(&id.0).is_some(),
            "{case}: {:?}",
            saved.queue
        );
    }
    let old_remote = match sync {
        SyncKind::Import => import_id(&entry("old", "an old note")).to_string(),
        _ => old.0.clone(),
    };
    if api.fake.text(&old_remote).is_some() {
        assert!(
            saved.queue.contains(&QueueItem::Delete(old_remote.clone())),
            "{case}: {:?}",
            saved.queue
        );
    }

    // The next drain sends it.
    store.drain().await.unwrap();
    assert!(store.state().await.queue.is_empty(), "{case}");
    assert!(SyncState::load(&path).unwrap().queue.is_empty(), "{case}");
    if let Some(id) = &new {
        assert_eq!(
            api.fake.text(&id.0).as_deref(),
            Some("made during"),
            "{case}"
        );
    }
    assert_eq!(api.fake.text(&old_remote), None, "{case}");
    assert!(
        store.export().await.unwrap().iter().all(|e| e.id != old),
        "{case}"
    );
}

#[tokio::test]
async fn writes_return_at_once_while_a_pull_hangs() {
    for fail in [false, true] {
        a_write_during(SyncKind::Pull, Write::RememberAndDelete, fail).await;
        a_write_during(SyncKind::Pull, Write::Purge, fail).await;
    }
}

#[tokio::test]
async fn writes_return_at_once_while_a_drain_hangs() {
    for fail in [false, true] {
        a_write_during(SyncKind::Drain, Write::RememberAndDelete, fail).await;
        a_write_during(SyncKind::Drain, Write::Purge, fail).await;
    }
}

#[tokio::test]
async fn writes_return_at_once_while_an_import_hangs() {
    for fail in [false, true] {
        a_write_during(SyncKind::Import, Write::RememberAndDelete, fail).await;
        a_write_during(SyncKind::Import, Write::Purge, fail).await;
    }
}

/// The drain read the entries before "remembered late" existed: its put is
/// read again, not dropped, and sent by the same drain.
#[tokio::test]
async fn an_entry_remembered_during_a_drain_is_sent_by_it_once() {
    let dir = tempfile::tempdir().unwrap();
    let api = Holdable::default();
    let store = held_store(&api, &SyncState::sidecar_path(dir.path()));
    let first = store
        .remember(NewMemory::new("queued first"))
        .await
        .unwrap();
    let held = api.arm(Call::Put);
    let running = {
        let store = store.clone();
        tokio::spawn(async move { store.drain().await })
    };
    held.arrived().await;
    let late = tokio::time::timeout(AT_ONCE, store.remember(NewMemory::new("remembered late")))
        .await
        .expect("remember waited for the drain")
        .unwrap();
    held.release(false);

    let report = running.await.unwrap().unwrap();
    assert_eq!((report.sent, report.dropped), (2, 0));
    assert_eq!(
        api.fake.puts(),
        [(first.0.clone(), None), (late.0.clone(), None)]
    );
    assert_eq!(api.fake.text(&late.0).as_deref(), Some("remembered late"));
    assert!(store.state().await.queue.is_empty());
    store.drain().await.unwrap();
    assert_eq!(api.fake.puts().len(), 2);
}

#[tokio::test]
async fn an_entry_deleted_during_a_pull_that_brings_it_does_not_come_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = SyncState::sidecar_path(dir.path());
    let api = Holdable::default();
    let store = held_store(&api, &path);
    api.fake.save("x", "first text");
    store.pull().await.unwrap();
    // Another device edits it; this one deletes it while the pull hangs.
    api.fake.save("x", "edited elsewhere");
    let held = api.arm(Call::Changes);
    let running = {
        let store = store.clone();
        tokio::spawn(async move { store.pull().await })
    };
    held.arrived().await;
    tokio::time::timeout(AT_ONCE, store.delete(&MemoryId("x".to_string())))
        .await
        .expect("delete waited for the pull")
        .unwrap();
    held.release(false);
    running.await.unwrap().unwrap();
    assert!(texts(store.as_ref()).await.is_empty());

    // The next sync, as the service runs it: pull, then drain.
    store.pull().await.unwrap();
    store.drain().await.unwrap();
    assert!(texts(store.as_ref()).await.is_empty());
    assert_eq!(api.fake.text("x"), None);
    assert_eq!(api.fake.deletes(), ["x"]);
    store.pull().await.unwrap();
    assert!(texts(store.as_ref()).await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_writes_beside_repeated_syncs_lose_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = SyncState::sidecar_path(dir.path());
    let fake = FakeHiveMemory::new();
    let store = Arc::new(SyncedMemoryStore::new(
        InMemoryStore::new(),
        Some(Arc::new(fake.clone())),
        SyncState::load(&path).unwrap(),
    ));
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let syncing = {
        let (store, done) = (store.clone(), done.clone());
        tokio::spawn(async move {
            while !done.load(Ordering::SeqCst) {
                store.pull().await.unwrap();
                store.drain().await.unwrap();
                tokio::task::yield_now().await;
            }
        })
    };
    let writers: Vec<_> = (0..4)
        .map(|w| {
            let store = store.clone();
            tokio::spawn(async move {
                let mut ids = Vec::new();
                for i in 0..50 {
                    let text = format!("note {i} of writer {w}");
                    ids.push((store.remember(NewMemory::new(&text)).await.unwrap(), text));
                    if i % 7 == 0 {
                        tokio::task::yield_now().await;
                    }
                }
                ids
            })
        })
        .collect();
    let mut written = Vec::new();
    for writer in writers {
        written.extend(writer.await.unwrap());
    }
    done.store(true, Ordering::SeqCst);
    syncing.await.unwrap();
    store.drain().await.unwrap();

    assert!(store.state().await.queue.is_empty());
    assert!(SyncState::load(&path).unwrap().queue.is_empty());
    for (id, text) in &written {
        assert_eq!(fake.text(&id.0).as_deref(), Some(text.as_str()));
    }
    let mut sent: Vec<String> = fake.puts().into_iter().map(|(id, _)| id).collect();
    sent.sort();
    sent.dedup();
    assert_eq!(sent.len(), written.len());
}

#[tokio::test]
async fn a_memory_call_the_server_never_answers_is_an_error() {
    use wiremock::matchers::any;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(30)))
        .mount(&server)
        .await;
    let api = HttpHiveMemoryApi::new(&server.uri(), None).with_timeouts(
        std::time::Duration::from_secs(2),
        std::time::Duration::from_millis(300),
    );
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        api.changes_since("0", 100),
    )
    .await
    .expect("the call ended at the time limit");
    assert!(matches!(result, Err(ApiError::Other(_))), "{result:?}");
}

#[tokio::test]
async fn stopping_mid_cycle_saves_the_changes_made_meanwhile() {
    use super::service::{MemorySyncService, SyncIntervals};
    let dir = tempfile::tempdir().unwrap();
    let path = SyncState::sidecar_path(dir.path());
    let api = Holdable::default();
    let mut initial = SyncState::load(&path).unwrap();
    initial.save().unwrap();
    let service = MemorySyncService::from_parts(
        InMemoryStore::new(),
        Some(Arc::new(api.clone())),
        initial,
        SyncIntervals {
            base: std::time::Duration::from_millis(10),
            after_write: std::time::Duration::from_millis(2),
            max: std::time::Duration::from_millis(80),
        },
    );
    let old = service
        .store()
        .remember(NewMemory::new("an old note"))
        .await
        .unwrap();
    service.synced().drain().await.unwrap();
    let remote = service
        .synced()
        .state()
        .await
        .links
        .get(&old.0)
        .cloned()
        .expect("old is linked");

    let held = api.arm(Call::Changes);
    service.start();
    held.arrived().await;
    let new = tokio::time::timeout(
        AT_ONCE,
        service.store().remember(NewMemory::new("made during")),
    )
    .await
    .expect("remember waited")
    .unwrap();
    tokio::time::timeout(AT_ONCE, service.store().delete(&old))
        .await
        .expect("delete waited")
        .unwrap();
    service.stop().await;

    let saved = SyncState::load(&path).unwrap();
    assert!(
        saved.queue.contains(&QueueItem::Put(new.0.clone())),
        "{:?}",
        saved.queue
    );
    assert!(
        saved.queue.contains(&QueueItem::Delete(remote)),
        "{:?}",
        saved.queue
    );
}
