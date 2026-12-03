//! [`SyncState`]: what memory sync remembers between runs, kept as JSON in
//! `memory-sync.json` next to `memory.mv2`. It holds ids, versions and the
//! cursor, never memory text.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::wire::FULL_SYNC_CURSOR;

/// The sidecar file's name.
pub const SIDECAR_FILE: &str = "memory-sync.json";

/// One thing waiting to be sent, by local id.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueItem {
    /// Put this entry on the server.
    Put(String),
    /// Delete this entry on the server (the id it has there).
    Delete(String),
}

/// What the person chose for the memories already on this device when they
/// signed in (AGE-2529).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportChoice {
    /// Not asked yet, or not answered.
    #[default]
    Undecided,
    /// Uploaded to the account.
    Uploaded,
    /// Kept on this device only.
    KeptLocal,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncState {
    /// Where the next pull starts.
    pub cursor: String,
    /// Remote id → the version this device last saw.
    #[serde(default)]
    pub versions: BTreeMap<String, i64>,
    /// Waiting to be sent, in order.
    #[serde(default)]
    pub queue: Vec<QueueItem>,
    /// Local id → remote id, for entries uploaded under a new id.
    #[serde(default)]
    pub links: BTreeMap<String, String>,
    /// The one-time upload choice for this account.
    #[serde(default)]
    pub import_choice: ImportChoice,
    /// Import ids the server has answered for, so a run never sends them
    /// twice.
    #[serde(default)]
    pub import_uploaded: BTreeSet<String>,
    #[serde(skip)]
    path: Option<PathBuf>,
}

impl Default for SyncState {
    fn default() -> Self {
        Self {
            cursor: FULL_SYNC_CURSOR.to_string(),
            versions: BTreeMap::new(),
            queue: Vec::new(),
            links: BTreeMap::new(),
            import_choice: ImportChoice::default(),
            import_uploaded: BTreeSet::new(),
            path: None,
        }
    }
}

impl SyncState {
    /// A state that is never written to disk.
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// The sidecar path for the data dir that holds `memory.mv2`.
    pub fn sidecar_path(data_dir: &Path) -> PathBuf {
        data_dir.join(SIDECAR_FILE)
    }

    /// Load the state kept at `path`; a missing file is a fresh state. An
    /// unreadable one is an error, so a damaged file is never overwritten
    /// silently.
    pub fn load(path: &Path) -> Result<Self> {
        let mut state = match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice::<SyncState>(&bytes)
                .with_context(|| format!("{} is not a memory sync state", path.display()))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", path.display()));
            }
        };
        state.path = Some(path.to_path_buf());
        Ok(state)
    }

    /// Write the state: a temp file, then a rename over the sidecar. A state
    /// with no path is not written.
    pub fn save(&self) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let tmp = path.with_extension("json.tmp");
        let bytes = serde_json::to_vec_pretty(self)?;
        std::fs::write(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
        Ok(())
    }

    /// The id the server knows `local_id` by.
    pub fn remote_id<'a>(&'a self, local_id: &'a str) -> &'a str {
        self.links.get(local_id).map_or(local_id, String::as_str)
    }

    /// The local id of the entry the server knows as `remote_id`.
    pub fn local_id(&self, remote_id: &str) -> String {
        self.links
            .iter()
            .find(|(_, remote)| remote.as_str() == remote_id)
            .map_or_else(|| remote_id.to_string(), |(local, _)| local.clone())
    }

    pub(crate) fn is_queued_put(&self, local_id: &str) -> bool {
        self.queue
            .iter()
            .any(|item| matches!(item, QueueItem::Put(id) if id == local_id))
    }

    /// Queue a put; an id already waiting stays where it is.
    pub fn queue_put(&mut self, local_id: &str) {
        if !self.is_queued_put(local_id) {
            self.queue.push(QueueItem::Put(local_id.to_string()));
        }
    }

    /// Queue a delete of the entry on the server, and drop a put of it that
    /// has not been sent. An entry the server never saw needs no delete.
    pub fn queue_delete(&mut self, local_id: &str) {
        self.queue
            .retain(|item| !matches!(item, QueueItem::Put(id) if id == local_id));
        let remote = self.remote_id(local_id).to_string();
        let known = self.versions.contains_key(&remote) || self.links.contains_key(local_id);
        self.links.remove(local_id);
        if known {
            self.queue.push(QueueItem::Delete(remote));
        }
    }

    /// Record the upload choice.
    pub fn set_choice(&mut self, choice: ImportChoice) {
        self.import_choice = choice;
    }

    /// "Redo from Settings": ask again and forget what was uploaded. The
    /// server's copy is untouched.
    pub fn reset(&mut self) {
        self.import_choice = ImportChoice::Undecided;
        self.import_uploaded.clear();
    }
}
