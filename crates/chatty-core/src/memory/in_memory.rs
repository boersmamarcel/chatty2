//! A [`MemoryStore`] that keeps entries in a `Vec`, for tests of code that
//! takes a store and for backends' own harnesses. Search is a
//! case-insensitive substring match; nothing is persisted.

use std::sync::Mutex;

use async_trait::async_trait;
use chrono::Utc;

use super::secret_scan::SecretScanner;
use super::{
    MemoryEntry, MemoryError, MemoryId, MemoryStore, NewMemory, Page, Provenance, ScoredMemory,
    SearchQuery, SyncableStore,
};

/// Entries in memory, oldest first.
#[derive(Default)]
pub struct InMemoryStore {
    entries: Mutex<Vec<MemoryEntry>>,
    scanner: SecretScanner,
}

impl InMemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<MemoryEntry>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[async_trait]
impl MemoryStore for InMemoryStore {
    async fn remember(&self, memory: NewMemory) -> Result<MemoryId, MemoryError> {
        self.scanner.check(&memory, &[])?;
        let id = MemoryId(uuid::Uuid::new_v4().to_string());
        let entry = MemoryEntry {
            id: id.clone(),
            text: memory.text,
            title: memory.title,
            tags: memory.tags,
            provenance: Provenance {
                scope: memory.scope,
                source_conversation: memory.source_conversation,
                author: memory
                    .author
                    .unwrap_or_else(|| Provenance::default().author),
                created_at: Some(Utc::now()),
                tainted: memory.tainted,
            },
        };
        self.lock().push(entry);
        Ok(id)
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<ScoredMemory>, MemoryError> {
        let needle = query.text.to_lowercase();
        let hits = self
            .lock()
            .iter()
            .rev()
            .filter(|e| {
                e.text.to_lowercase().contains(&needle)
                    || e.title
                        .as_deref()
                        .is_some_and(|t| t.to_lowercase().contains(&needle))
            })
            .take(query.limit)
            .map(|e| ScoredMemory {
                entry: e.clone(),
                score: 1.0,
            })
            .collect();
        Ok(hits)
    }

    async fn list(&self, page: Page) -> Result<Vec<MemoryEntry>, MemoryError> {
        Ok(self
            .lock()
            .iter()
            .rev()
            .skip(page.offset)
            .take(page.limit)
            .cloned()
            .collect())
    }

    async fn delete(&self, id: &MemoryId) -> Result<(), MemoryError> {
        let mut entries = self.lock();
        match entries.iter().position(|e| &e.id == id) {
            Some(i) => {
                entries.remove(i);
                Ok(())
            }
            None => Err(MemoryError::NotFound(id.clone())),
        }
    }

    async fn purge(&self) -> Result<(), MemoryError> {
        self.lock().clear();
        Ok(())
    }

    async fn export(&self) -> Result<Vec<MemoryEntry>, MemoryError> {
        Ok(self.lock().clone())
    }
}

#[async_trait]
impl SyncableStore for InMemoryStore {
    async fn put(&self, entry: MemoryEntry) -> Result<(), MemoryError> {
        let mut entries = self.lock();
        match entries.iter().position(|e| e.id == entry.id) {
            Some(i) => entries[i] = entry,
            None => entries.push(entry),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::conformance;

    #[tokio::test]
    async fn in_memory_passes_conformance() {
        conformance::run(InMemoryStore::new).await;
    }

    #[tokio::test]
    async fn search_is_case_insensitive_and_respects_the_limit() {
        let store = InMemoryStore::new();
        for i in 0..3 {
            store
                .remember(NewMemory::new(format!("Note {i} about Otters")))
                .await
                .unwrap();
        }
        let hits = store
            .search(&SearchQuery {
                text: "otters".into(),
                embedding: None,
                limit: 2,
            })
            .await
            .unwrap();
        assert_eq!(hits.len(), 2);
    }
}
