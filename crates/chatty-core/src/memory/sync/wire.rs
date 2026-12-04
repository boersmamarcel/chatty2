//! Request and response shapes of chatty-server's memory sync API.
//!
//! * `GET /api/memory/changes?since=<cursor>&limit=<n>` → [`ChangesPage`]:
//!   entries changed after the cursor, oldest first, each with its `version`;
//!   a deleted one as `{id, deleted: true}` (never with text).
//! * `PUT /api/memory/{id}` with a [`NewMemoryBody`] and `If-Match: <version>`.
//!
//! Decoding is tolerant: unknown fields are ignored, and an entry of a shape
//! this build does not know is skipped and logged (never its content).

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};

use crate::memory::{MemoryEntry, MemoryId, Provenance, Scope};

/// The `since` cursor of a full sync.
pub const FULL_SYNC_CURSOR: &str = "0";

/// Changes asked for per page. A shorter page is the last one.
pub const PAGE_LIMIT: usize = 100;

fn unknown_author() -> String {
    "unknown".to_string()
}

/// A memory as the server holds it: the nine fields and its version.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct RemoteMemory {
    pub id: String,
    pub text: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub tags: BTreeMap<String, String>,
    #[serde(default)]
    pub scope: Scope,
    #[serde(default)]
    pub source_conversation: Option<String>,
    #[serde(default = "unknown_author")]
    pub author: String,
    #[serde(default)]
    pub created_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub tainted: bool,
    /// Bumped by the server on every save.
    #[serde(default)]
    pub version: i64,
}

impl RemoteMemory {
    /// The local entry for this memory, stored under `local_id`.
    pub fn to_entry(&self, local_id: &str) -> MemoryEntry {
        MemoryEntry {
            id: MemoryId(local_id.to_string()),
            text: self.text.clone(),
            title: self.title.clone(),
            tags: self.tags.clone(),
            provenance: Provenance {
                scope: self.scope,
                source_conversation: self.source_conversation.clone(),
                author: self.author.clone(),
                created_at: self.created_at,
                tainted: self.tainted,
            },
        }
    }
}

/// The body of `PUT /api/memory/{id}`; the id is in the path.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct NewMemoryBody {
    pub text: String,
    pub title: Option<String>,
    pub tags: BTreeMap<String, String>,
    pub scope: Scope,
    pub source_conversation: Option<String>,
    pub author: String,
    pub created_at: Option<DateTime<Utc>>,
    pub tainted: bool,
}

impl From<&MemoryEntry> for NewMemoryBody {
    fn from(entry: &MemoryEntry) -> Self {
        Self {
            text: entry.text.clone(),
            title: entry.title.clone(),
            tags: entry.tags.clone(),
            scope: entry.provenance.scope,
            source_conversation: entry.provenance.source_conversation.clone(),
            author: entry.provenance.author.clone(),
            created_at: entry.provenance.created_at,
            tainted: entry.provenance.tainted,
        }
    }
}

/// One entry of a [`ChangesPage`].
#[derive(Clone, Debug, PartialEq)]
pub enum RemoteChange {
    Upsert(RemoteMemory),
    Deleted { id: String },
}

impl RemoteChange {
    pub fn id(&self) -> &str {
        match self {
            RemoteChange::Upsert(memory) => &memory.id,
            RemoteChange::Deleted { id } => id,
        }
    }
}

/// One page of `GET /api/memory/changes`.
#[derive(Clone, Debug, Default)]
pub struct ChangesPage {
    /// Changed entries, oldest first.
    pub changes: Vec<RemoteChange>,
    /// Where the next pull starts. `None` when the server sent none.
    pub next_cursor: Option<String>,
    /// Entries the server sent, skipped ones included: a page is the last
    /// when it holds fewer than the limit asked for.
    pub received: usize,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PageWire {
    Page {
        #[serde(alias = "memories", alias = "items")]
        changes: Vec<serde_json::Value>,
        #[serde(default)]
        next_cursor: Option<String>,
    },
    Bare(Vec<serde_json::Value>),
}

/// Decode one change; `None` (logged, without content) when its shape is
/// not one this build knows.
fn decode_change(value: serde_json::Value) -> Option<RemoteChange> {
    let id = value
        .get("id")
        .and_then(|id| id.as_str())
        .map(str::to_string);
    if value.get("deleted").and_then(|d| d.as_bool()) == Some(true) {
        return match id {
            Some(id) => Some(RemoteChange::Deleted { id }),
            None => {
                tracing::warn!("skipped a memory change of an unknown shape");
                None
            }
        };
    }
    match serde_json::from_value::<RemoteMemory>(value) {
        Ok(memory) => Some(RemoteChange::Upsert(memory)),
        Err(_) => {
            tracing::warn!(
                id = id.as_deref(),
                "skipped a memory change of an unknown shape"
            );
            None
        }
    }
}

impl<'de> Deserialize<'de> for ChangesPage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let (changes, next_cursor) = match PageWire::deserialize(deserializer)? {
            PageWire::Page {
                changes,
                next_cursor,
            } => (changes, next_cursor),
            PageWire::Bare(changes) => (changes, None),
        };
        let received = changes.len();
        Ok(ChangesPage {
            changes: changes.into_iter().filter_map(decode_change).collect(),
            next_cursor,
            received,
        })
    }
}
