//! Backend-neutral agent memory (AGE-2305, M1-A).
//!
//! [`MemoryStore`] is the seam between the memory tools and whatever keeps the
//! entries. The `.mv2` file behind [`crate::services::MemoryService`] is the
//! first backend; another one (for example hive's) implements the same trait
//! and is proven equivalent by the shared suite in `memory::conformance`.
//!
//! Like [`crate::RepositoryRegistry`], the trait is used as `Arc<dyn
//! MemoryStore>`, so it is object safe and carries no backend types. The
//! module itself is not behind the `memory` feature: the trait and the types
//! are plain data. Only the `.mv2` implementation needs `memvid-core`.
//!
//! # Provenance
//!
//! Every entry says where it came from: a [`Scope`], the conversation it was
//! written in, the agent path that wrote it and when. Entries written before
//! provenance existed carry none of this; they read as `scope = user`,
//! `author = "unknown"` (see [`Provenance`]'s serde defaults), so an old
//! memory file keeps loading and searching.

use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// What [`Provenance::author`] holds for an entry that has no author.
pub const AUTHOR_UNKNOWN: &str = "unknown";

/// Who an entry is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// Follows the user across projects. The default, and what every entry
    /// written before scopes existed reads as.
    #[default]
    User,
    /// Belongs to one project.
    Project,
}

impl Scope {
    /// The stable lowercase name stored with an entry (`user` / `project`).
    pub fn as_str(self) -> &'static str {
        match self {
            Scope::User => "user",
            Scope::Project => "project",
        }
    }

    /// Inverse of [`Scope::as_str`]. Anything else is `None`; a caller that
    /// reads stored data falls back to the default scope.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "user" => Some(Scope::User),
            "project" => Some(Scope::Project),
            _ => None,
        }
    }
}

fn unknown_author() -> String {
    AUTHOR_UNKNOWN.to_string()
}

/// Where an entry came from. Every field has a serde default so a record
/// written before provenance existed deserializes to the legacy reading.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Provenance {
    pub scope: Scope,
    /// Id of the conversation the entry was written in, if any.
    pub source_conversation: Option<String>,
    /// The agent path that wrote it (for example `chatty/coder`), or
    /// [`AUTHOR_UNKNOWN`].
    pub author: String,
    /// When the entry was stored. `None` only when the backend cannot tell.
    pub created_at: Option<DateTime<Utc>>,
}

impl Default for Provenance {
    /// The legacy reading: user scope, author `unknown`, nothing else known.
    fn default() -> Self {
        Self {
            scope: Scope::default(),
            source_conversation: None,
            author: unknown_author(),
            created_at: None,
        }
    }
}

/// Opaque id of a stored entry, assigned by the store. For the `.mv2` backend
/// it is the frame id in decimal.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MemoryId(pub String);

impl std::fmt::Display for MemoryId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// What a caller hands to [`MemoryStore::remember`]. The store assigns the id
/// and `created_at`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NewMemory {
    pub text: String,
    pub title: Option<String>,
    pub scope: Scope,
    pub source_conversation: Option<String>,
    /// `None` is stored as [`AUTHOR_UNKNOWN`].
    pub author: Option<String>,
}

impl NewMemory {
    /// A user-scope entry with no title and no provenance beyond the defaults.
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Self::default()
        }
    }
}

/// A stored entry, as returned by `list`, `export` and (inside a
/// [`MemoryHit`]) `search`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryEntry {
    pub id: MemoryId,
    pub text: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(flatten)]
    pub provenance: Provenance,
}

/// One search result: the entry and its relevance (higher is better; `0.0`
/// when the backend does not rank).
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryHit {
    pub entry: MemoryEntry,
    pub score: f32,
}

/// A window over [`MemoryStore::list`], newest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Page {
    /// Entries to skip from the newest end.
    pub offset: usize,
    /// Most entries to return.
    pub limit: usize,
}

impl Page {
    pub fn new(offset: usize, limit: usize) -> Self {
        Self { offset, limit }
    }
}

/// Storage seam for agent memory.
///
/// Implementations must be usable from many tasks at once (`Send + Sync`) and
/// report failures through `anyhow::Result`. The contract each method keeps is
/// checked by `memory::conformance::run`.
#[async_trait]
pub trait MemoryStore: Send + Sync {
    /// Store a new entry and return its id. The store sets `created_at`.
    async fn remember(&self, memory: NewMemory) -> Result<MemoryId>;

    /// Entries matching `query`, best first, at most `limit`. An empty store
    /// or a query with no match is `Ok` with an empty list, not an error.
    async fn search(&self, query: &str, limit: usize) -> Result<Vec<MemoryHit>>;

    /// One page of live entries, newest first. Pages of a fixed store do not
    /// overlap, and together they cover every live entry.
    async fn list(&self, page: Page) -> Result<Vec<MemoryEntry>>;

    /// Remove one entry from search, list and export. Deleting an id that is
    /// not live is the backend's existing behaviour (the `.mv2` store keeps
    /// today's); the conformance suite does not rely on it.
    async fn delete(&self, id: &MemoryId) -> Result<()>;

    /// Remove every entry.
    async fn purge(&self) -> Result<()>;

    /// Every live entry, newest first.
    async fn export(&self) -> Result<Vec<MemoryEntry>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_record_without_provenance_reads_as_user_unknown() {
        let entry: MemoryEntry =
            serde_json::from_str(r#"{"id":"3","text":"old fact"}"#).expect("legacy record");
        assert_eq!(entry.provenance.scope, Scope::User);
        assert_eq!(entry.provenance.author, AUTHOR_UNKNOWN);
        assert_eq!(entry.provenance.source_conversation, None);
        assert_eq!(entry.provenance.created_at, None);
        assert_eq!(entry.title, None);
    }

    #[test]
    fn provenance_round_trips() {
        let entry = MemoryEntry {
            id: MemoryId("7".into()),
            text: "t".into(),
            title: Some("T".into()),
            provenance: Provenance {
                scope: Scope::Project,
                source_conversation: Some("conv-1".into()),
                author: "chatty/coder".into(),
                created_at: Some(Utc::now()),
            },
        };
        let json = serde_json::to_string(&entry).unwrap();
        assert_eq!(serde_json::from_str::<MemoryEntry>(&json).unwrap(), entry);
        assert!(json.contains(r#""scope":"project""#));
    }

    #[test]
    fn scope_names_round_trip_and_unknown_is_none() {
        for s in [Scope::User, Scope::Project] {
            assert_eq!(Scope::parse(s.as_str()), Some(s));
        }
        assert_eq!(Scope::parse("team"), None);
    }

    #[test]
    fn trait_is_object_safe() {
        fn _takes(_: std::sync::Arc<dyn MemoryStore>) {}
    }
}
