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

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use super::{
    MemoryEntry, MemoryError, MemoryId, MemoryStore, NewMemory, Page, Provenance, Scope,
    ScoredMemory, SearchQuery,
};
use crate::services::memory_service::{ID_TAG, MemoryFrame, MemoryService};
use crate::tools::search_memory_tool::merge_search_results;

const TAG_PREFIX: &str = "chatty.";
const SCOPE_TAG: &str = "chatty.scope";
const SOURCE_TAG: &str = "chatty.source_conversation";
const AUTHOR_TAG: &str = "chatty.author";
const TAINTED_TAG: &str = "chatty.tainted";
const CREATED_TAG: &str = "chatty.created_at";
const LEGACY_PREFIX: &str = "legacy-";

/// A [`MemoryStore`] backed by one `.mv2` file.
#[derive(Clone)]
pub struct Mv2MemoryStore {
    service: MemoryService,
}

impl Mv2MemoryStore {
    pub fn new(service: MemoryService) -> Self {
        Self { service }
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
                let vec = self
                    .service
                    .search_vec(embedding.clone(), Some(query.limit))
                    .await?;
                merge_search_results(lex, vec, query.limit)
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
        let frame = self
            .find_by_id(id)
            .await?
            .ok_or_else(|| MemoryError::NotFound(id.clone()))?;
        // `MemoryService::delete` deletes the frame and commits.
        self.service.delete(frame.frame_id).await?;
        Ok(())
    }

    async fn purge(&self) -> Result<(), MemoryError> {
        Ok(self.service.clear().await?)
    }

    async fn export(&self) -> Result<Vec<MemoryEntry>, MemoryError> {
        let frames = self.service.list_frames(0, usize::MAX).await?;
        Ok(frames.into_iter().rev().map(entry_from_frame).collect())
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
}
