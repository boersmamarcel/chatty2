use anyhow::{Context, Result};
#[cfg(feature = "memory")]
use memvid_core::{
    DocMetadata, FrameStatus, Memvid, MemvidError, PutManyOpts, PutOptions, SearchRequest,
};
use std::path::{Path, PathBuf};
use tokio::sync::{mpsc, oneshot};
#[cfg(feature = "memory")]
use tracing::{error, info, warn};

/// Maximum number of search results returned by default
#[cfg_attr(not(feature = "memory"), allow(dead_code))]
const DEFAULT_TOP_K: usize = 5;

/// Snippet length for search results
#[cfg_attr(not(feature = "memory"), allow(dead_code))]
const SNIPPET_CHARS: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryHitSource {
    Memory,
    WorkspaceSkillFile,
    GlobalSkillFile,
}

/// A single memory search result
#[derive(Debug, Clone, serde::Serialize)]
pub struct MemoryHit {
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(rename = "relevance_score")]
    pub score: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<MemoryHitSource>,
    /// Frame ID in the memvid store (used for deletion). Not serialized to LLM output.
    #[serde(skip)]
    pub frame_id: Option<u64>,
}

/// Statistics about the memory store
#[derive(Debug, Clone, serde::Serialize)]
pub struct MemoryStats {
    pub entry_count: usize,
    pub file_size_bytes: u64,
}

/// Tag key under which the `MemoryStore` backend stores an entry's id.
pub const ID_TAG: &str = "chatty.id";
/// Provenance tag keys written by the `MemoryStore` backend (all `chatty.`).
#[cfg_attr(not(feature = "memory"), allow(dead_code))]
pub(crate) const SCOPE_TAG: &str = "chatty.scope";
#[cfg_attr(not(feature = "memory"), allow(dead_code))]
pub(crate) const SOURCE_TAG: &str = "chatty.source_conversation";
#[cfg_attr(not(feature = "memory"), allow(dead_code))]
pub(crate) const AUTHOR_TAG: &str = "chatty.author";
#[cfg_attr(not(feature = "memory"), allow(dead_code))]
pub(crate) const TAINTED_TAG: &str = "chatty.tainted";
#[cfg_attr(not(feature = "memory"), allow(dead_code))]
pub(crate) const CREATED_TAG: &str = "chatty.created_at";

/// One live frame of the memory file, read back whole (text, title, tags).
///
/// `tags` holds the `(key, value)` pairs given to `remember` (memvid keeps
/// them in `Frame.extra_metadata`; see the test `tag_fills_extra_metadata`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryFrame {
    pub frame_id: u64,
    /// Frame timestamp, seconds since the Unix epoch.
    pub timestamp: i64,
    pub title: Option<String>,
    pub text: String,
    pub tags: Vec<(String, String)>,
}

/// Commands sent to the dedicated memory thread.
#[cfg_attr(not(feature = "memory"), allow(dead_code))]
enum MemoryCommand {
    Search {
        query: String,
        top_k: usize,
        reply: oneshot::Sender<Result<Vec<MemoryHit>>>,
    },
    Remember {
        content: String,
        title: Option<String>,
        tags: Vec<(String, String)>,
        reply: oneshot::Sender<Result<()>>,
    },
    RememberWithEmbedding {
        content: String,
        embedding: Vec<f32>,
        title: Option<String>,
        tags: Vec<(String, String)>,
        reply: oneshot::Sender<Result<()>>,
    },
    EnableVec {
        reply: oneshot::Sender<Result<()>>,
    },
    SetVecModel {
        model: String,
        reply: oneshot::Sender<Result<()>>,
    },
    SearchVec {
        query_embedding: Vec<f32>,
        limit: usize,
        reply: oneshot::Sender<Result<Vec<MemoryHit>>>,
    },
    List {
        query: String,
        limit: usize,
        reply: oneshot::Sender<Result<Vec<MemoryHit>>>,
    },
    Clear {
        reply: oneshot::Sender<Result<()>>,
    },
    Stats {
        reply: oneshot::Sender<Result<MemoryStats>>,
    },
    Delete {
        frame_id: u64,
        reply: oneshot::Sender<Result<()>>,
    },
    /// Delete the frame at `frame_id` only if its live text still contains
    /// `expected_text`; checked and rewritten in one step on the memory thread.
    DeleteChecked {
        frame_id: u64,
        expected_text: String,
        reply: oneshot::Sender<Result<()>>,
    },
    /// Delete the entry tagged `chatty.id = id`, resolved and rewritten in one
    /// step on the memory thread. The reply is `false` for an unknown id.
    DeleteByEntryId {
        id: String,
        reply: oneshot::Sender<Result<bool>>,
    },
    ListFrames {
        offset: usize,
        limit: usize,
        reply: oneshot::Sender<Result<Vec<MemoryFrame>>>,
    },
    ReadFrame {
        frame_id: u64,
        reply: oneshot::Sender<Result<Option<MemoryFrame>>>,
    },
    FindByTag {
        key: String,
        value: String,
        reply: oneshot::Sender<Result<Option<MemoryFrame>>>,
    },
}

/// Service wrapping memvid-core for persistent agent memory.
///
/// Internally owns a dedicated OS thread that keeps all Memvid operations
/// (open, enable_lex, search, put, commit) on a single thread. This avoids
/// blocking the async executor at startup and prevents `LexNotEnabled` errors
/// caused by tantivy's thread-sensitive index state in Tokio's multi-threaded
/// runtime.
///
/// The thread exits when all `MemoryService` clones are dropped (channel closes).
#[derive(Clone)]
pub struct MemoryService {
    cmd_tx: mpsc::Sender<MemoryCommand>,
    path: PathBuf,
    /// Notices recorded while opening (empty on a clean open).
    notices: Vec<String>,
}

/// Why a memory file could not be opened, for callers that want to react to
/// one case (match it, or `downcast_ref` it from an `anyhow::Error`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryOpenError {
    /// Another `MemoryService` (a Chatty window or another program) holds the
    /// file. Nothing was changed.
    InUse { path: PathBuf },
}

impl std::fmt::Display for MemoryOpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InUse { .. } => write!(
                f,
                "Memory is in use by another Chatty window or program. This one runs without memory."
            ),
        }
    }
}

impl std::error::Error for MemoryOpenError {}

impl MemoryService {
    /// Open an existing memory file or create a new one.
    ///
    /// The file is stored at `{data_dir}/memory.mv2`.
    ///
    /// Spawns a dedicated OS thread for all Memvid operations. The async
    /// executor is never blocked — `open_or_create` yields while the thread
    /// performs file I/O and index setup.
    pub async fn open_or_create(data_dir: &Path) -> Result<Self> {
        tokio::fs::create_dir_all(data_dir)
            .await
            .context("Failed to create memory data directory")?;

        let path = data_dir.join("memory.mv2");

        let (cmd_tx, cmd_rx) = mpsc::channel::<MemoryCommand>(32);
        let (init_tx, init_rx) = oneshot::channel::<Result<Vec<String>>>();

        let thread_path = path.clone();

        std::thread::Builder::new()
            .name("memory-service".into())
            .spawn(move || {
                run_memory_thread(thread_path, cmd_rx, init_tx);
            })
            .context("Failed to spawn memory thread")?;

        // Await init (non-blocking: yields to executor while the thread works)
        let notices = match init_rx
            .await
            .context("Memory thread panicked during init")?
        {
            Ok(notices) => notices,
            // Callers match this one; keep it the outermost error.
            Err(e) if e.downcast_ref::<MemoryOpenError>().is_some() => return Err(e),
            Err(e) => return Err(e.context("Memory initialization failed")),
        };

        Ok(Self {
            cmd_tx,
            path,
            notices,
        })
    }

    /// Notices recorded while opening the memory file, for the UI to show.
    /// Empty on a clean open.
    pub fn startup_notices(&self) -> Vec<String> {
        self.notices.clone()
    }

    /// Store a memory entry with an optional title and key-value tags.
    pub async fn remember(
        &self,
        content: &str,
        title: Option<&str>,
        tags: &[(&str, &str)],
    ) -> Result<()> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(MemoryCommand::Remember {
                content: content.to_string(),
                title: title.map(|s| s.to_string()),
                tags: tags
                    .iter()
                    .map(|&(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
                reply: reply_tx,
            })
            .await
            .map_err(|_| anyhow::anyhow!("Memory thread stopped"))?;

        reply_rx
            .await
            .context("Memory thread dropped reply channel")?
    }

    /// Search memory by natural language query.
    ///
    /// Always delegates to the memory thread. Returns empty results gracefully
    /// if the store is empty or the search engine errors on an empty index.
    pub async fn search(&self, query: &str, top_k: Option<usize>) -> Result<Vec<MemoryHit>> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(MemoryCommand::Search {
                query: query.to_string(),
                top_k: top_k.unwrap_or(DEFAULT_TOP_K),
                reply: reply_tx,
            })
            .await
            .map_err(|_| anyhow::anyhow!("Memory thread stopped"))?;

        reply_rx
            .await
            .context("Memory thread dropped reply channel")?
    }

    /// Get statistics about the memory store.
    pub async fn stats(&self) -> Result<MemoryStats> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(MemoryCommand::Stats { reply: reply_tx })
            .await
            .map_err(|_| anyhow::anyhow!("Memory thread stopped"))?;

        reply_rx
            .await
            .context("Memory thread dropped reply channel")?
    }

    /// Clear all memory by replacing the file with a fresh one.
    pub async fn clear(&self) -> Result<()> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(MemoryCommand::Clear { reply: reply_tx })
            .await
            .map_err(|_| anyhow::anyhow!("Memory thread stopped"))?;

        reply_rx
            .await
            .context("Memory thread dropped reply channel")?
    }

    /// Delete a single memory entry by frame ID.
    ///
    /// Unsafe against shifted ids: frame ids change on every delete, so a
    /// stale id removes a different entry. Prefer [`Self::delete_checked`] or
    /// [`Self::delete_by_entry_id`].
    pub async fn delete(&self, frame_id: u64) -> Result<()> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(MemoryCommand::Delete {
                frame_id,
                reply: reply_tx,
            })
            .await
            .map_err(|_| anyhow::anyhow!("Memory thread stopped"))?;

        reply_rx
            .await
            .context("Memory thread dropped reply channel")?
    }

    /// Delete the entry at `frame_id` only if its text still contains
    /// `expected_text` (trimmed of spaces, `…` and `.`). Errors when the frame
    /// is gone, differs, or `expected_text` is empty; nothing is rewritten then.
    pub async fn delete_checked(&self, frame_id: u64, expected_text: &str) -> Result<()> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(MemoryCommand::DeleteChecked {
                frame_id,
                expected_text: expected_text.to_string(),
                reply: reply_tx,
            })
            .await
            .map_err(|_| anyhow::anyhow!("Memory thread stopped"))?;

        reply_rx
            .await
            .context("Memory thread dropped reply channel")?
    }

    /// Delete the entry whose `chatty.id` tag is `id`. The tag is resolved and
    /// the store rewritten in one command, so a delete in between cannot make
    /// it remove another entry (frame ids shift on every delete). Returns
    /// `false` when no entry has that id.
    pub async fn delete_by_entry_id(&self, id: &str) -> Result<bool> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(MemoryCommand::DeleteByEntryId {
                id: id.to_string(),
                reply: reply_tx,
            })
            .await
            .map_err(|_| anyhow::anyhow!("Memory thread stopped"))?;

        reply_rx
            .await
            .context("Memory thread dropped reply channel")?
    }

    /// List stored memories, optionally filtered by a search query.
    ///
    /// If `query` is empty, returns up to `limit` recent entries from the store.
    /// If `query` is non-empty, performs a full-text search and returns ranked results.
    pub async fn list_memories(&self, query: &str, limit: usize) -> Result<Vec<MemoryHit>> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(MemoryCommand::List {
                query: query.to_string(),
                limit,
                reply: reply_tx,
            })
            .await
            .map_err(|_| anyhow::anyhow!("Memory thread stopped"))?;

        reply_rx
            .await
            .context("Memory thread dropped reply channel")?
    }

    /// Store a memory entry with a pre-computed embedding vector.
    ///
    /// The embedding is stored alongside the text in the HNSW vector index,
    /// enabling semantic similarity search via `search_vec()`.
    pub async fn remember_with_embedding(
        &self,
        content: &str,
        embedding: Vec<f32>,
        title: Option<&str>,
        tags: &[(&str, &str)],
    ) -> Result<()> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(MemoryCommand::RememberWithEmbedding {
                content: content.to_string(),
                embedding,
                title: title.map(|s| s.to_string()),
                tags: tags
                    .iter()
                    .map(|&(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
                reply: reply_tx,
            })
            .await
            .map_err(|_| anyhow::anyhow!("Memory thread stopped"))?;

        reply_rx
            .await
            .context("Memory thread dropped reply channel")?
    }

    /// Enable the HNSW vector index on the memvid file.
    pub async fn enable_vec(&self) -> Result<()> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(MemoryCommand::EnableVec { reply: reply_tx })
            .await
            .map_err(|_| anyhow::anyhow!("Memory thread stopped"))?;

        reply_rx
            .await
            .context("Memory thread dropped reply channel")?
    }

    /// Bind the vector index to a specific embedding model identifier.
    ///
    /// Returns an error if the index is already bound to a different model
    /// (model mismatch — the user must purge memory to switch models).
    pub async fn set_vec_model(&self, model: &str) -> Result<()> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(MemoryCommand::SetVecModel {
                model: model.to_string(),
                reply: reply_tx,
            })
            .await
            .map_err(|_| anyhow::anyhow!("Memory thread stopped"))?;

        reply_rx
            .await
            .context("Memory thread dropped reply channel")?
    }

    /// Search memory using a pre-computed query embedding vector (semantic search).
    ///
    /// Returns results ranked by vector similarity (L2 distance, lower = better).
    /// The distance is converted to a score for consistency with BM25 results.
    pub async fn search_vec(
        &self,
        query_embedding: Vec<f32>,
        top_k: Option<usize>,
    ) -> Result<Vec<MemoryHit>> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(MemoryCommand::SearchVec {
                query_embedding,
                limit: top_k.unwrap_or(DEFAULT_TOP_K),
                reply: reply_tx,
            })
            .await
            .map_err(|_| anyhow::anyhow!("Memory thread stopped"))?;

        reply_rx
            .await
            .context("Memory thread dropped reply channel")?
    }

    /// List live frames newest first, skipping `offset` and returning at most
    /// `limit`. Deleted frames are not listed.
    pub async fn list_frames(&self, offset: usize, limit: usize) -> Result<Vec<MemoryFrame>> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(MemoryCommand::ListFrames {
                offset,
                limit,
                reply: reply_tx,
            })
            .await
            .map_err(|_| anyhow::anyhow!("Memory thread stopped"))?;

        reply_rx
            .await
            .context("Memory thread dropped reply channel")?
    }

    /// Read one live frame (text, title, timestamp, tags) by frame id.
    /// `None` if the id does not exist or the frame was deleted.
    pub async fn read_frame(&self, frame_id: u64) -> Result<Option<MemoryFrame>> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(MemoryCommand::ReadFrame {
                frame_id,
                reply: reply_tx,
            })
            .await
            .map_err(|_| anyhow::anyhow!("Memory thread stopped"))?;

        reply_rx
            .await
            .context("Memory thread dropped reply channel")?
    }

    /// Find the newest live frame whose tag `key` has the value `value`.
    pub async fn find_frame_by_tag(&self, key: &str, value: &str) -> Result<Option<MemoryFrame>> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(MemoryCommand::FindByTag {
                key: key.to_string(),
                value: value.to_string(),
                reply: reply_tx,
            })
            .await
            .map_err(|_| anyhow::anyhow!("Memory thread stopped"))?;

        reply_rx
            .await
            .context("Memory thread dropped reply channel")?
    }

    /// Find a frame by its `chatty.id` tag.
    pub async fn find_frame_by_id_tag(&self, id: &str) -> Result<Option<MemoryFrame>> {
        self.find_frame_by_tag(ID_TAG, id).await
    }

    /// The path to the memory file on disk.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Returns the platform-specific data directory for memory storage.
pub fn memory_data_dir() -> Option<PathBuf> {
    dirs::data_dir().map(|d| d.join("chatty"))
}

#[cfg(feature = "memory")]
mod open;
#[cfg(feature = "memory")]
mod ops;
#[cfg(feature = "memory")]
mod rewrite;
mod thread;

#[cfg(all(test, feature = "memory"))]
mod tests;

#[cfg(feature = "memory")]
use open::{
    claim_memory_file, init_memvid, open_memvid, retry_on_writer_lock_race, write_with_recovery,
};
#[cfg(all(test, feature = "memory"))]
use open::{init_memvid_with, is_writer_lock_race};
#[cfg(all(test, feature = "memory"))]
use ops::any_word_query;
#[cfg(feature = "memory")]
use ops::{
    add_legacy_tags, handle_find_by_tag, handle_list_all, handle_list_frames, handle_remember,
    handle_remember_with_embedding, handle_search, handle_search_vec, handle_stats,
    read_live_frame, remember_put_options,
};
#[cfg(feature = "memory")]
use rewrite::{Rewrite, VecState, rewrite_store};
use thread::run_memory_thread;
