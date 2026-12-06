//! `.mv2` file backend for [`MemoryStore`].
//!
//! Wraps a [`MemoryService`]. An entry's provenance is kept as frame tags
//! with the `chatty.` prefix (`chatty.id`, `chatty.scope`,
//! `chatty.source_conversation`, `chatty.author`, `chatty.tainted`,
//! `chatty.created_at`); the caller's own tags are stored next to them.
//!
//! Frames written before this backend existed carry no `chatty.` tags. They
//! read back as user-scope, untainted entries by author `unknown`, created at
//! the frame timestamp, with the id `legacy-<frame id>`.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use super::secret_scan::SecretScanner;
use super::{
    MemoryEntry, MemoryError, MemoryId, MemoryStore, NewMemory, Page, Provenance, Scope,
    ScoredMemory, SearchQuery, SyncableStore,
};
use crate::services::memory_service::{
    AUTHOR_TAG, CREATED_TAG, ID_TAG, MemoryFrame, MemoryService, SCOPE_TAG, SOURCE_TAG, TAINTED_TAG,
};
use crate::tools::search_memory_tool::merge_search_results;

const TAG_PREFIX: &str = "chatty.";
const LEGACY_PREFIX: &str = "legacy-";

/// A [`MemoryStore`] backed by one `.mv2` file.
#[derive(Clone)]
pub struct Mv2MemoryStore {
    service: MemoryService,
    scanner: Arc<SecretScanner>,
    saved_secrets: Arc<Vec<String>>,
}

impl Mv2MemoryStore {
    pub fn new(service: MemoryService) -> Self {
        Self {
            service,
            scanner: Arc::new(SecretScanner::new()),
            saved_secrets: Arc::new(Vec::new()),
        }
    }

    /// Refuse any memory that holds one of these values (the user's saved
    /// secrets). Values shorter than 6 characters are ignored.
    pub fn with_saved_secrets(mut self, values: Vec<String>) -> Self {
        self.saved_secrets = Arc::new(values);
        self
    }

    /// The wrapped service.
    pub fn service(&self) -> &MemoryService {
        &self.service
    }

    async fn find_by_id(&self, id: &MemoryId) -> Result<Option<MemoryFrame>, MemoryError> {
        if let Some(rest) = id.0.strip_prefix(LEGACY_PREFIX) {
            let Ok(frame_id) = rest.parse::<u64>() else {
                return Ok(None);
            };
            let frame = self.service.read_frame(frame_id).await?;
            return Ok(frame.filter(|f| !f.tags.iter().any(|(k, _)| k == ID_TAG)));
        }
        Ok(self.service.find_frame_by_id_tag(&id.0).await?)
    }
}

fn scope_str(scope: Scope) -> &'static str {
    match scope {
        Scope::User => "user",
        Scope::Project => "project",
    }
}

fn entry_from_frame(frame: MemoryFrame) -> MemoryEntry {
    let tag = |key: &str| {
        frame
            .tags
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    };
    let created_from_timestamp = || DateTime::<Utc>::from_timestamp(frame.timestamp, 0);

    let (id, provenance) = match tag(ID_TAG) {
        Some(id) => {
            let scope = match tag(SCOPE_TAG) {
                Some("project") => Scope::Project,
                _ => Scope::User,
            };
            let created_at = tag(CREATED_TAG)
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|d| d.with_timezone(&Utc))
                .or_else(created_from_timestamp);
            (
                MemoryId(id.to_string()),
                Provenance {
                    scope,
                    source_conversation: tag(SOURCE_TAG).map(str::to_string),
                    author: tag(AUTHOR_TAG).unwrap_or("unknown").to_string(),
                    created_at,
                    tainted: tag(TAINTED_TAG) == Some("true"),
                },
            )
        }
        None => (
            MemoryId(format!("{LEGACY_PREFIX}{}", frame.frame_id)),
            Provenance {
                scope: Scope::User,
                source_conversation: None,
                author: "unknown".to_string(),
                created_at: created_from_timestamp(),
                tainted: false,
            },
        ),
    };

    let tags: BTreeMap<String, String> = frame
        .tags
        .into_iter()
        .filter(|(k, _)| !k.starts_with(TAG_PREFIX))
        .collect();

    MemoryEntry {
        id,
        text: frame.text,
        title: frame.title,
        tags,
        provenance,
    }
}

#[async_trait]
impl MemoryStore for Mv2MemoryStore {
    async fn remember(&self, memory: NewMemory) -> Result<MemoryId, MemoryError> {
        self.scanner.check(&memory, &self.saved_secrets)?;
        let id = uuid::Uuid::new_v4().to_string();
        let mut tags: Vec<(String, String)> = vec![
            (ID_TAG.to_string(), id.clone()),
            (SCOPE_TAG.to_string(), scope_str(memory.scope).to_string()),
        ];
        if let Some(source) = &memory.source_conversation {
            tags.push((SOURCE_TAG.to_string(), source.clone()));
        }
        tags.push((
            AUTHOR_TAG.to_string(),
            memory
                .author
                .clone()
                .unwrap_or_else(|| "unknown".to_string()),
        ));
        tags.push((TAINTED_TAG.to_string(), memory.tainted.to_string()));
        tags.push((CREATED_TAG.to_string(), Utc::now().to_rfc3339()));
        // `chatty.` keys belong to the store; the caller's own never override them.
        tags.extend(
            memory
                .tags
                .iter()
                .filter(|(k, _)| !k.starts_with(TAG_PREFIX))
                .map(|(k, v)| (k.clone(), v.clone())),
        );
        let tag_refs: Vec<(&str, &str)> =
            tags.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();

        match memory.embedding {
            Some(embedding) => {
                self.service
                    .remember_with_embedding(
                        &memory.text,
                        embedding,
                        memory.title.as_deref(),
                        &tag_refs,
                    )
                    .await?
            }
            None => {
                self.service
                    .remember(&memory.text, memory.title.as_deref(), &tag_refs)
                    .await?
            }
        }
        Ok(MemoryId(id))
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<ScoredMemory>, MemoryError> {
        let lex = self.service.search(&query.text, Some(query.limit)).await?;
        let hits = match &query.embedding {
            Some(embedding) => {
                // A failed vector search is not fatal: use the keyword hits.
                match self
                    .service
                    .search_vec(embedding.clone(), Some(query.limit))
                    .await
                {
                    Ok(vec) => merge_search_results(lex, vec, query.limit),
                    Err(error) => {
                        tracing::warn!(%error, "vector memory search failed, using keyword results");
                        lex
                    }
                }
            }
            None => lex,
        };

        let mut results = Vec::with_capacity(hits.len());
        for hit in hits {
            let Some(frame_id) = hit.frame_id else {
                continue;
            };
            if let Some(frame) = self.service.read_frame(frame_id).await? {
                results.push(ScoredMemory {
                    entry: entry_from_frame(frame),
                    score: hit.score,
                });
            }
        }
        Ok(results)
    }

    async fn list(&self, page: Page) -> Result<Vec<MemoryEntry>, MemoryError> {
        let frames = self.service.list_frames(page.offset, page.limit).await?;
        Ok(frames.into_iter().map(entry_from_frame).collect())
    }

    async fn delete(&self, id: &MemoryId) -> Result<(), MemoryError> {
        if id.0.starts_with(LEGACY_PREFIX) {
            // A legacy id is a frame id, so it cannot be resolved by tag.
            let frame = self
                .find_by_id(id)
                .await?
                .ok_or_else(|| MemoryError::NotFound(id.clone()))?;
            self.service.delete(frame.frame_id).await?;
            return Ok(());
        }
        // Resolve the tag and rewrite inside the memory thread in one step:
        // frame ids shift on every delete.
        if self.service.delete_by_entry_id(&id.0).await? {
            Ok(())
        } else {
            Err(MemoryError::NotFound(id.clone()))
        }
    }

    async fn purge(&self) -> Result<(), MemoryError> {
        Ok(self.service.clear().await?)
    }

    async fn export(&self) -> Result<Vec<MemoryEntry>, MemoryError> {
        let frames = self.service.list_frames(0, usize::MAX).await?;
        Ok(frames.into_iter().rev().map(entry_from_frame).collect())
    }
}

#[async_trait]
impl SyncableStore for Mv2MemoryStore {
    async fn put(&self, entry: MemoryEntry) -> Result<(), MemoryError> {
        // A replace is the real delete (the old bytes go) and a store.
        self.service.delete_by_entry_id(&entry.id.0).await?;
        let p = &entry.provenance;
        let mut tags: Vec<(String, String)> = vec![
            (ID_TAG.to_string(), entry.id.0.clone()),
            (SCOPE_TAG.to_string(), scope_str(p.scope).to_string()),
        ];
        if let Some(source) = &p.source_conversation {
            tags.push((SOURCE_TAG.to_string(), source.clone()));
        }
        tags.push((AUTHOR_TAG.to_string(), p.author.clone()));
        tags.push((TAINTED_TAG.to_string(), p.tainted.to_string()));
        if let Some(created) = p.created_at {
            tags.push((CREATED_TAG.to_string(), created.to_rfc3339()));
        }
        tags.extend(
            entry
                .tags
                .iter()
                .filter(|(k, _)| !k.starts_with(TAG_PREFIX))
                .map(|(k, v)| (k.clone(), v.clone())),
        );
        let tag_refs: Vec<(&str, &str)> =
            tags.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        self.service
            .remember(&entry.text, entry.title.as_deref(), &tag_refs)
            .await?;
        Ok(())
    }
}

#[cfg(all(test, feature = "memory"))]
mod tests {
    use super::*;
    use crate::memory::conformance;

    /// Open a service from sync code: the closure given to `conformance::run`
    /// is not async, so a helper thread runs the open on its own runtime.
    fn open_service(dir: &std::path::Path) -> MemoryService {
        let dir = dir.to_path_buf();
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(MemoryService::open_or_create(&dir))
                .unwrap()
        })
        .join()
        .unwrap()
    }

    #[tokio::test]
    async fn mv2_passes_conformance() {
        // Tempdirs stay alive until the end of the test.
        let dirs = std::sync::Mutex::new(Vec::new());
        conformance::run(|| {
            let dir = tempfile::tempdir().unwrap();
            let store = Mv2MemoryStore::new(open_service(dir.path()));
            dirs.lock().unwrap().push(dir);
            store
        })
        .await;
    }

    #[tokio::test]
    async fn a_failed_vector_search_falls_back_to_keyword_results() {
        let dir = tempfile::tempdir().unwrap();
        let store = Mv2MemoryStore::new(open_service(dir.path()));
        store
            .remember(NewMemory::new("the zebra sleeps standing up"))
            .await
            .unwrap();
        // Vector search is not enabled on this service, so it fails.
        let query = SearchQuery {
            text: "zebra".to_string(),
            limit: 5,
            embedding: Some(vec![0.1, 0.2, 0.3]),
        };
        let hits = store.search(&query).await.unwrap();
        assert_eq!(hits.len(), 1);
    }

    #[tokio::test]
    async fn legacy_entry_reads_through_the_trait() {
        let dir = tempfile::tempdir().unwrap();
        let service = open_service(dir.path());
        // Written the old way: no `chatty.` tags.
        service
            .remember("legacy fact about the zebra", Some("Old"), &[("k", "v")])
            .await
            .unwrap();
        let store = Mv2MemoryStore::new(service);

        let entries = store
            .list(Page {
                offset: 0,
                limit: 10,
            })
            .await
            .unwrap();
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert!(
            entry.id.0.starts_with("legacy-")
                && entry.id.0["legacy-".len()..].parse::<u64>().is_ok(),
            "unexpected id {}",
            entry.id
        );
        assert_eq!(entry.provenance.scope, Scope::User);
        assert_eq!(entry.provenance.author, "unknown");
        assert!(!entry.provenance.tainted);
        assert_eq!(entry.text, "legacy fact about the zebra");

        let hits = store
            .search(&SearchQuery {
                text: "zebra".to_string(),
                embedding: None,
                limit: 5,
            })
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].entry.id, entry.id);

        store.delete(&entry.id).await.unwrap();
        assert!(store.export().await.unwrap().is_empty());
    }

    // --- AGE-2307: real deletion ---

    const ZEBRA_TEXT: &str = "zebra-quartz-7731-text";
    const ZEBRA_TITLE: &str = "zebra-quartz-7731-title";

    /// Open again once the previous service's thread has let go of the file.
    fn reopen_service(dir: &std::path::Path) -> MemoryService {
        for _ in 0..100 {
            let dir = dir.to_path_buf();
            let opened = std::thread::spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(MemoryService::open_or_create(&dir))
            })
            .join()
            .unwrap();
            if let Ok(service) = opened {
                return service;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("could not reopen the memory store");
    }

    fn all_files(dir: &std::path::Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
        let mut out = Vec::new();
        let mut todo = vec![dir.to_path_buf()];
        while let Some(d) = todo.pop() {
            for entry in std::fs::read_dir(d).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    todo.push(path);
                } else {
                    let bytes = std::fs::read(&path).unwrap();
                    out.push((path, bytes));
                }
            }
        }
        out
    }

    fn assert_no_zebra(dir: &std::path::Path) {
        let files = all_files(dir);
        assert!(!files.is_empty());
        for (path, bytes) in files {
            for needle in [ZEBRA_TEXT, ZEBRA_TITLE] {
                assert!(
                    !bytes.windows(needle.len()).any(|w| w == needle.as_bytes()),
                    "{needle} found in {}",
                    path.display()
                );
            }
        }
    }

    async fn find(store: &Mv2MemoryStore, word: &str) -> usize {
        store
            .search(&SearchQuery {
                text: word.to_string(),
                embedding: None,
                limit: 10,
            })
            .await
            .unwrap()
            .len()
    }

    async fn remember_zebra_and_two_more(store: &Mv2MemoryStore) -> MemoryId {
        let mut zebra = NewMemory::new(ZEBRA_TEXT);
        zebra.title = Some(ZEBRA_TITLE.to_string());
        let id = store.remember(zebra).await.unwrap();
        store
            .remember(NewMemory::new("second entry about otters"))
            .await
            .unwrap();
        store
            .remember(NewMemory::new("third entry about falcons"))
            .await
            .unwrap();
        id
    }

    #[tokio::test]
    async fn delete_leaves_no_bytes_of_the_entry() {
        let dir = tempfile::tempdir().unwrap();
        let store = Mv2MemoryStore::new(open_service(dir.path()));
        let id = remember_zebra_and_two_more(&store).await;
        assert_eq!(find(&store, "quartz").await, 1);

        store.delete(&id).await.unwrap();
        assert_no_zebra(dir.path());
        assert_eq!(find(&store, "otters").await, 1);
        assert_eq!(find(&store, "falcons").await, 1);
        assert_eq!(find(&store, "quartz").await, 0);

        // Still true after reopening, which copies the file once more.
        drop(store);
        let store = Mv2MemoryStore::new(reopen_service(dir.path()));
        assert_no_zebra(dir.path());
        assert_eq!(find(&store, "otters").await, 1);
        assert_eq!(store.export().await.unwrap().len(), 2);
    }

    /// A whole word that is not a number, so the query is one plain term.
    fn word(i: usize) -> String {
        let a = (b'a' + (i % 26) as u8) as char;
        let b = (b'a' + (i / 26 % 26) as u8) as char;
        format!("lemur{a}{b}")
    }

    #[tokio::test]
    async fn a_stored_entry_is_found_at_once_50_times() {
        let dir = tempfile::tempdir().unwrap();
        let store = Mv2MemoryStore::new(open_service(dir.path()));
        for i in 0..50 {
            let w = word(i);
            store
                .remember(NewMemory::new(format!("entry about {w}")))
                .await
                .unwrap();
            assert_eq!(find(&store, &w).await, 1, "stored {w} not found at once");
        }
    }

    #[tokio::test]
    async fn the_survivor_of_a_delete_is_found_at_once_25_times() {
        let dir = tempfile::tempdir().unwrap();
        let store = Mv2MemoryStore::new(open_service(dir.path()));
        // Each round adds a pair and deletes one of them, which rewrites the
        // file; the other must be found in the rewritten file. Every delete
        // rewrites a file that grows each round, so the cost is quadratic:
        // 200 rounds took 18 minutes of CI. The race this guards was seen in
        // about one run in five; 25 rounds still catch it with ~99.6 %.
        for i in 0..25 {
            let (gone, kept) = (format!("gone{}", word(i)), word(i));
            let victim = store
                .remember(NewMemory::new(format!("first entry about {gone}")))
                .await
                .unwrap();
            store
                .remember(NewMemory::new(format!("second entry about {kept}")))
                .await
                .unwrap();
            store.delete(&victim).await.unwrap();
            assert_eq!(find(&store, &kept).await, 1, "survivor {kept} not found");
            assert_eq!(find(&store, &gone).await, 0);
        }
    }

    #[tokio::test]
    async fn purge_leaves_no_bytes_of_any_entry() {
        let dir = tempfile::tempdir().unwrap();
        let store = Mv2MemoryStore::new(open_service(dir.path()));
        remember_zebra_and_two_more(&store).await;

        store.purge().await.unwrap();
        assert_no_zebra(dir.path());
        assert!(store.export().await.unwrap().is_empty());
        // The store is usable again.
        store
            .remember(NewMemory::new("fresh entry about herons"))
            .await
            .unwrap();
        assert_eq!(find(&store, "herons").await, 1);
        assert_no_zebra(dir.path());
    }

    #[tokio::test]
    async fn clear_through_the_service_leaves_no_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let service = open_service(dir.path());
        service
            .remember(ZEBRA_TEXT, Some(ZEBRA_TITLE), &[])
            .await
            .unwrap();
        service.clear().await.unwrap();
        assert_no_zebra(dir.path());
        assert_eq!(service.stats().await.unwrap().entry_count, 0);
    }

    #[tokio::test]
    async fn delete_keeps_others_after_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let store = Mv2MemoryStore::new(open_service(dir.path()));
        let expected = conformance::delete_keeps_the_others(&store).await;
        drop(store);
        let store = Mv2MemoryStore::new(reopen_service(dir.path()));
        conformance::assert_entries_are(&store, &expected).await;
    }

    #[tokio::test]
    async fn delete_gives_legacy_entries_uuid_ids() {
        let dir = tempfile::tempdir().unwrap();
        let service = open_service(dir.path());
        service
            .remember("old fact about newts", Some("Old"), &[("k", "v")])
            .await
            .unwrap();
        service
            .remember("old fact about zebra-quartz-7731-text", None, &[])
            .await
            .unwrap();
        let store = Mv2MemoryStore::new(service);
        let victim = store
            .list(Page {
                offset: 0,
                limit: 1,
            })
            .await
            .unwrap()[0]
            .id
            .clone();
        assert!(victim.0.starts_with("legacy-"));

        store.delete(&victim).await.unwrap();
        let rest = store.export().await.unwrap();
        assert_eq!(rest.len(), 1);
        let entry = &rest[0];
        assert!(!entry.id.0.starts_with("legacy-"), "id {}", entry.id);
        assert!(uuid::Uuid::parse_str(&entry.id.0).is_ok());
        assert_eq!(entry.text, "old fact about newts");
        assert_eq!(entry.title.as_deref(), Some("Old"));
        assert_eq!(entry.tags.get("k").map(String::as_str), Some("v"));
        assert_eq!(entry.provenance.scope, Scope::User);
        assert_eq!(entry.provenance.author, "unknown");
        assert!(!entry.provenance.tainted);
        assert!(entry.provenance.created_at.is_some());
        // The new id works for the next delete.
        store.delete(&entry.id).await.unwrap();
        assert!(store.export().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn delete_keeps_embeddings_searchable() {
        let dir = tempfile::tempdir().unwrap();
        let service = open_service(dir.path());
        service.enable_vec().await.unwrap();
        service.set_vec_model("test-model").await.unwrap();
        let store = Mv2MemoryStore::new(service);
        let mut ids = Vec::new();
        for (word, v) in [
            ("alpha", [1.0, 0.0, 0.0]),
            ("bravo", [0.0, 1.0, 0.0]),
            ("charlie", [0.0, 0.0, 1.0]),
        ] {
            let mut m = NewMemory::new(format!("entry about {word}"));
            m.embedding = Some(v.to_vec());
            ids.push(store.remember(m).await.unwrap());
        }
        store.delete(&ids[0]).await.unwrap();

        let vec_query = |v: [f32; 3]| SearchQuery {
            text: "nothing-matches-this".to_string(),
            embedding: Some(v.to_vec()),
            limit: 1,
        };
        let hits = store.search(&vec_query([0.0, 1.0, 0.0])).await.unwrap();
        assert_eq!(hits[0].entry.id, ids[1]);
        let hits = store.search(&vec_query([0.0, 0.0, 1.0])).await.unwrap();
        assert_eq!(hits[0].entry.id, ids[2]);

        drop(store);
        let store = Mv2MemoryStore::new(reopen_service(dir.path()));
        let hits = store.search(&vec_query([0.0, 1.0, 0.0])).await.unwrap();
        assert_eq!(hits[0].entry.id, ids[1]);
    }

    #[tokio::test]
    async fn failed_rewrite_keeps_the_old_file_and_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = Mv2MemoryStore::new(open_service(dir.path()));
        let id = remember_zebra_and_two_more(&store).await;
        let before = std::fs::read(dir.path().join("memory.mv2")).unwrap();

        // A directory where the new file is built makes the rewrite fail.
        let blocker = dir.path().join("memory.mv2.rewrite");
        std::fs::create_dir(&blocker).unwrap();
        let err = store.delete(&id).await;
        assert!(matches!(err, Err(MemoryError::Backend(_))), "{err:?}");
        assert_eq!(
            std::fs::read(dir.path().join("memory.mv2")).unwrap(),
            before
        );
        assert_eq!(store.export().await.unwrap().len(), 3);
        assert_eq!(find(&store, "quartz").await, 1);

        // The store takes writes, and the delete works once the way is clear.
        store
            .remember(NewMemory::new("another entry about moles"))
            .await
            .unwrap();
        std::fs::remove_dir(&blocker).unwrap();
        store.delete(&id).await.unwrap();
        assert_no_zebra(dir.path());
        assert_eq!(store.export().await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn delete_by_entry_id_is_resolved_inside_the_thread() {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(Mv2MemoryStore::new(open_service(dir.path())));
        let mut ids = Vec::new();
        for text in ["first apples", "second pears", "third plums", "fourth figs"] {
            ids.push(store.remember(NewMemory::new(text)).await.unwrap());
        }
        // Concurrent deletes: frame ids shift under each other, entry ids do not.
        let (a, b) = tokio::join!(store.delete(&ids[0]), store.delete(&ids[2]));
        a.unwrap();
        b.unwrap();
        let left: Vec<_> = store
            .export()
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(left.len(), 2);
        assert!(left.contains(&ids[1]) && left.contains(&ids[3]), "{left:?}");

        // A second delete of a gone id is NotFound, and removes nothing.
        let again = store.delete(&ids[0]).await;
        assert!(matches!(again, Err(MemoryError::NotFound(_))), "{again:?}");
        assert_eq!(store.export().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn delete_unknown_frame_through_the_service_fails() {
        let dir = tempfile::tempdir().unwrap();
        let service = open_service(dir.path());
        service.remember("keep me", None, &[]).await.unwrap();
        assert!(service.delete(42).await.is_err());
        assert_eq!(service.stats().await.unwrap().entry_count, 1);
    }
}
