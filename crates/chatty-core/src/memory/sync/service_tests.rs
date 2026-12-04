//! The background service against the fake server and in-memory stores.

use std::sync::Arc;
use std::time::Duration;

use super::fake::FakeHiveMemory;
use super::service::{MemorySyncService, SyncIntervals};
use super::state::SyncState;
use crate::memory::{InMemoryStore, NewMemory};

const TICK: Duration = Duration::from_millis(10);

fn quick() -> SyncIntervals {
    SyncIntervals {
        base: TICK,
        after_write: Duration::from_millis(2),
        max: Duration::from_millis(80),
    }
}

fn service(fake: &FakeHiveMemory, intervals: SyncIntervals) -> MemorySyncService<InMemoryStore> {
    MemorySyncService::from_parts(
        InMemoryStore::new(),
        Some(Arc::new(fake.clone())),
        SyncState::in_memory(),
        intervals,
    )
}

async fn local_texts(service: &MemorySyncService<InMemoryStore>) -> Vec<String> {
    let mut texts: Vec<String> = service
        .store()
        .export()
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.text)
        .collect();
    texts.sort();
    texts
}

/// Poll `ready` until it holds, or fail after two seconds.
async fn until<F, Fut>(what: &str, mut ready: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..400 {
        if ready().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test]
async fn signed_out_starts_nothing_and_touches_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeHiveMemory::new();
    let service = MemorySyncService::with_store(
        InMemoryStore::new(),
        "http://hive.invalid",
        None,
        dir.path(),
    );
    service.start();
    assert!(!service.is_running());
    service
        .store()
        .remember(NewMemory::new("local only"))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!service.is_running());
    assert_eq!(fake.calls(), 0);
    assert!(!SyncState::sidecar_path(dir.path()).exists());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    service.stop().await;
}

#[tokio::test]
async fn a_remote_upsert_arrives_and_a_local_remember_is_sent() {
    let fake = FakeHiveMemory::new();
    fake.save("r1", "from the web");
    let service = service(&fake, quick());
    service.start();
    assert!(service.is_running());

    until("the remote entry", || async {
        local_texts(&service).await == ["from the web"]
    })
    .await;

    let id = service
        .store()
        .remember(NewMemory::new("from the tui"))
        .await
        .unwrap();
    until("the local entry on the server", || async {
        fake.text(&id.0).is_some()
    })
    .await;
    assert_eq!(fake.text(&id.0).as_deref(), Some("from the tui"));
    service.stop().await;
}

#[tokio::test]
async fn a_remote_tombstone_removes_the_entry_locally() {
    let fake = FakeHiveMemory::new();
    fake.save("a", "alpha");
    fake.save("b", "beta");
    let service = service(&fake, quick());
    service.start();
    until("both entries", || async {
        local_texts(&service).await.len() == 2
    })
    .await;

    fake.delete_entry("a");
    until("the tombstone applied", || async {
        local_texts(&service).await == ["beta"]
    })
    .await;
    service.stop().await;
}

#[tokio::test]
async fn an_unreachable_server_backs_off_keeps_the_queue_and_sends_once_when_back() {
    let fake = FakeHiveMemory::new();
    fake.set_unreachable(true);
    let service = service(&fake, quick());
    service.start();

    let id = service
        .store()
        .remember(NewMemory::new("kept"))
        .await
        .unwrap();
    // The write is local and instant, whatever the network does.
    assert_eq!(local_texts(&service).await, ["kept"]);

    until("the delay to grow to its maximum", || async {
        service.current_delay() >= Duration::from_millis(80)
    })
    .await;
    assert!(service.is_running());
    assert_eq!(service.synced().state().await.queue.len(), 1);
    assert!(fake.puts().is_empty());

    fake.set_unreachable(false);
    until("the item to be sent", || async {
        fake.text(&id.0).is_some()
    })
    .await;
    until("the delay to reset", || async {
        service.current_delay() == TICK
    })
    .await;
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(fake.puts().len(), 1);
    assert!(service.synced().state().await.queue.is_empty());
    service.stop().await;
}

#[tokio::test]
async fn stop_ends_the_loop_within_one_interval() {
    let fake = FakeHiveMemory::new();
    let slow = SyncIntervals {
        base: Duration::from_secs(60),
        after_write: Duration::from_secs(5),
        max: Duration::from_secs(600),
    };
    let service = service(&fake, slow);
    service.start();
    until("the first cycle", || async { fake.calls() > 0 }).await;

    tokio::time::timeout(Duration::from_secs(2), service.stop())
        .await
        .expect("stop returned within the interval");
    assert!(!service.is_running());
    let calls = fake.calls();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(fake.calls(), calls);
}
