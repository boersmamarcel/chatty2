//! The `MemoryStore` abstraction: what an agent's long-term memory can do,
//! independent of where the entries are kept.
//!
//! The `.mv2` file backend lives in [`mv2`] (feature `memory`). Every
//! backend must pass [`conformance::run`] (test-only, or the `test-support`
//! feature for out-of-tree backends).

use std::collections::BTreeMap;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[cfg(any(test, feature = "test-support"))]
pub mod conformance;
pub mod extract;
#[cfg(any(test, feature = "test-support"))]
pub mod in_memory;
#[cfg(feature = "memory")]
pub mod mv2;
pub mod recall;
pub mod secret_scan;
pub mod sync;

#[cfg(any(test, feature = "test-support"))]
pub use in_memory::InMemoryStore;

/// Who an entry belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// Follows the user across projects.
    #[default]
    User,
    /// Belongs to one project.
    Project,
}

/// Opaque identifier of a stored memory.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct MemoryId(pub String);

impl std::fmt::Display for MemoryId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn default_author() -> String {
    "unknown".to_string()
}

/// Where an entry came from and how far it can be trusted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Provenance {
    #[serde(default)]
    pub scope: Scope,
    #[serde(default)]
    pub source_conversation: Option<String>,
    #[serde(default = "default_author")]
    pub author: String,
    #[serde(default)]
    pub created_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub tainted: bool,
}

impl Default for Provenance {
    fn default() -> Self {
        Self {
            scope: Scope::default(),
            source_conversation: None,
            author: default_author(),
            created_at: None,
            tainted: false,
        }
    }
}

/// A memory to be stored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewMemory {
    pub text: String,
    pub title: Option<String>,
    pub tags: BTreeMap<String, String>,
    pub scope: Scope,
    pub source_conversation: Option<String>,
    pub author: Option<String>,
    pub tainted: bool,
    pub embedding: Option<Vec<f32>>,
}

impl NewMemory {
    /// A user-scope, untainted memory with only text.
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            title: None,
            tags: BTreeMap::new(),
            scope: Scope::default(),
            source_conversation: None,
            author: None,
            tainted: false,
            embedding: None,
        }
    }
}

/// A stored memory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryEntry {
    pub id: MemoryId,
    pub text: String,
    pub title: Option<String>,
    pub tags: BTreeMap<String, String>,
    pub provenance: Provenance,
}

/// A search result with its relevance score.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScoredMemory {
    pub entry: MemoryEntry,
    pub score: f32,
}

/// A search request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchQuery {
    pub text: String,
    pub embedding: Option<Vec<f32>>,
    pub limit: usize,
}

/// A window over a listing, newest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page {
    pub offset: usize,
    pub limit: usize,
}

/// Why a memory operation failed.
#[derive(Debug)]
pub enum MemoryError {
    /// No entry has this id.
    NotFound(MemoryId),
    /// The store declined the request (policy, not a fault).
    Refused { reason: String },
    /// The backend failed.
    Backend(anyhow::Error),
}

impl std::fmt::Display for MemoryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MemoryError::NotFound(id) => write!(f, "memory not found: {id}"),
            MemoryError::Refused { reason } => write!(f, "memory request refused: {reason}"),
            MemoryError::Backend(e) => write!(f, "memory backend error: {e}"),
        }
    }
}

impl std::error::Error for MemoryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            MemoryError::Backend(e) => Some(e.as_ref()),
            _ => None,
        }
    }
}

impl From<anyhow::Error> for MemoryError {
    fn from(e: anyhow::Error) -> Self {
        MemoryError::Backend(e)
    }
}

/// Long-term memory for an agent. Object safe: use as `Arc<dyn MemoryStore>`.
#[async_trait]
pub trait MemoryStore: Send + Sync {
    /// Store a memory and return its new id.
    async fn remember(&self, memory: NewMemory) -> Result<MemoryId, MemoryError>;
    /// Find memories matching the query, best first.
    async fn search(&self, query: &SearchQuery) -> Result<Vec<ScoredMemory>, MemoryError>;
    /// List memories newest first, one page at a time.
    async fn list(&self, page: Page) -> Result<Vec<MemoryEntry>, MemoryError>;
    /// Remove one memory; `NotFound` if the id is unknown.
    async fn delete(&self, id: &MemoryId) -> Result<(), MemoryError>;
    /// Remove every memory.
    async fn purge(&self) -> Result<(), MemoryError>;
    /// Every live memory, oldest first.
    async fn export(&self) -> Result<Vec<MemoryEntry>, MemoryError>;
}

/// A store the sync engine can write server entries into.
#[async_trait]
pub trait SyncableStore: MemoryStore {
    /// Store `entry` with its own id and `created_at`, replacing the entry
    /// with the same id if there is one. No secret scan: the entry came from
    /// the server, which scanned it.
    async fn put(&self, entry: MemoryEntry) -> Result<(), MemoryError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn trait_is_object_safe() {
        fn _takes(_: Arc<dyn MemoryStore>) {}
    }

    #[test]
    fn provenance_defaults_when_fields_missing() {
        let p: Provenance = serde_json::from_str("{}").unwrap();
        assert_eq!(p.scope, Scope::User);
        assert_eq!(p.author, "unknown");
        assert!(!p.tainted);
        assert!(p.created_at.is_none());
        assert_eq!(
            serde_json::to_string(&Scope::Project).unwrap(),
            "\"project\""
        );
    }
}
