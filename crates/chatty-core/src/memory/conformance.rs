//! Shared conformance suite for [`MemoryStore`] backends.
//!
//! Call [`run`] from a backend's tests with a closure that returns a fresh,
//! empty store on every call. Searches use whole words that occur in the
//! entry text, so a backend only has to support plain word matching.

use std::collections::BTreeMap;

use super::{MemoryEntry, MemoryError, MemoryId, MemoryStore, NewMemory, Page, Scope, SearchQuery};

fn query(text: &str) -> SearchQuery {
    SearchQuery {
        text: text.to_string(),
        embedding: None,
        limit: 10,
    }
}

fn ids(entries: &[MemoryEntry]) -> Vec<MemoryId> {
    entries.iter().map(|e| e.id.clone()).collect()
}

/// Store four entries, one after the other, and return their ids (oldest first).
async fn remember_four<S: MemoryStore>(store: &S) -> Vec<MemoryId> {
    let texts = [
        "first note mentions pelican",
        "second note mentions walrus",
        "third note mentions heron",
        "fourth note mentions badger",
    ];
    let mut out = Vec::new();
    for text in texts {
        out.push(
            store
                .remember(NewMemory::new(text))
                .await
                .expect("remember"),
        );
    }
    out
}

/// Run every conformance check. `make` returns an empty store on each call.
pub async fn run<S: MemoryStore>(make: impl Fn() -> S) {
    remember_then_search(&make()).await;
    ids_are_unique(&make()).await;
    list_pages_newest_first(&make()).await;
    delete_removes_one_entry(&make()).await;
    delete_unknown_is_not_found(&make()).await;
    purge_empties_the_store(&make()).await;
    export_returns_live_entries(&make()).await;
}

async fn remember_then_search<S: MemoryStore>(store: &S) {
    let mut tags = BTreeMap::new();
    tags.insert("topic".to_string(), "build".to_string());
    let memory = NewMemory {
        text: "the build command is just-ci-4471".to_string(),
        title: Some("Build command".to_string()),
        tags: tags.clone(),
        scope: Scope::Project,
        source_conversation: Some("conv-42".to_string()),
        author: Some("alice".to_string()),
        tainted: true,
        embedding: None,
    };
    let id = store.remember(memory).await.expect("remember");

    let hits = store.search(&query("just-ci-4471")).await.expect("search");
    assert_eq!(hits.len(), 1, "search must find the one entry");
    let entry = &hits[0].entry;
    assert_eq!(entry.id, id);
    assert_eq!(entry.text, "the build command is just-ci-4471");
    assert_eq!(entry.title.as_deref(), Some("Build command"));
    assert_eq!(entry.tags, tags);
    assert_eq!(entry.provenance.scope, Scope::Project);
    assert_eq!(
        entry.provenance.source_conversation.as_deref(),
        Some("conv-42")
    );
    assert_eq!(entry.provenance.author, "alice");
    assert!(entry.provenance.tainted);
}

async fn ids_are_unique<S: MemoryStore>(store: &S) {
    let a = store
        .remember(NewMemory::new("same words twice"))
        .await
        .expect("remember a");
    let b = store
        .remember(NewMemory::new("same words twice"))
        .await
        .expect("remember b");
    assert_ne!(a, b, "two remembers must give two ids");
}

async fn list_pages_newest_first<S: MemoryStore>(store: &S) {
    let made = remember_four(store).await;
    let page = store
        .list(Page {
            offset: 1,
            limit: 2,
        })
        .await
        .expect("list");
    // Newest first is [4th, 3rd, 2nd, 1st]; offset 1, limit 2 is the 3rd, then the 2nd.
    assert_eq!(ids(&page), vec![made[2].clone(), made[1].clone()]);
}

async fn delete_removes_one_entry<S: MemoryStore>(store: &S) {
    let made = remember_four(store).await;
    store.delete(&made[1]).await.expect("delete");

    let hits = store.search(&query("walrus")).await.expect("search");
    assert!(
        hits.iter().all(|h| h.entry.id != made[1]),
        "deleted entry must not be found"
    );
    let all = Page {
        offset: 0,
        limit: 100,
    };
    let listed = ids(&store.list(all).await.expect("list"));
    assert_eq!(
        listed,
        vec![made[3].clone(), made[2].clone(), made[0].clone()]
    );
    let exported = ids(&store.export().await.expect("export"));
    assert_eq!(
        exported,
        vec![made[0].clone(), made[2].clone(), made[3].clone()]
    );

    // The others keep their ids and stay findable.
    let hits = store.search(&query("heron")).await.expect("search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].entry.id, made[2]);
}

async fn delete_unknown_is_not_found<S: MemoryStore>(store: &S) {
    store
        .remember(NewMemory::new("something to keep"))
        .await
        .expect("remember");
    let unknown = MemoryId("no-such-id".to_string());
    match store.delete(&unknown).await {
        Err(MemoryError::NotFound(id)) => assert_eq!(id, unknown),
        other => panic!("expected NotFound, got {other:?}"),
    }
}

async fn purge_empties_the_store<S: MemoryStore>(store: &S) {
    remember_four(store).await;
    store.purge().await.expect("purge");
    let all = Page {
        offset: 0,
        limit: 100,
    };
    assert!(store.list(all).await.expect("list").is_empty());
    assert!(store.export().await.expect("export").is_empty());
}

async fn export_returns_live_entries<S: MemoryStore>(store: &S) {
    let made = remember_four(store).await;
    store.delete(&made[0]).await.expect("delete");
    let exported = store.export().await.expect("export");
    assert_eq!(
        ids(&exported),
        vec![made[1].clone(), made[2].clone(), made[3].clone()]
    );
    assert_eq!(exported[0].text, "second note mentions walrus");
}
