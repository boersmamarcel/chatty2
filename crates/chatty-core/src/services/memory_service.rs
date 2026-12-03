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

/// Runs on the dedicated memory thread. All Memvid operations happen here,
/// ensuring tantivy's lexical index state is always on the same OS thread.
#[cfg(feature = "memory")]
fn run_memory_thread(
    path: PathBuf,
    mut cmd_rx: mpsc::Receiver<MemoryCommand>,
    init_tx: oneshot::Sender<Result<Vec<String>>>,
) {
    // Phase 1: Open/create + enable lex — all on this thread
    // Declared first, so it is released last.
    let _claim = match claim_memory_file(&path) {
        Ok(claim) => claim,
        Err(e) => {
            let _ = init_tx.send(Err(e));
            return;
        }
    };
    let mut notices = Vec::new();
    let mut memvid = match init_memvid(&path, &mut notices) {
        Ok(m) => {
            let _ = init_tx.send(Ok(notices));
            m
        }
        Err(e) => {
            let _ = init_tx.send(Err(e));
            return;
        }
    };

    // What a rewrite (delete, purge) has to restore on the new file.
    let mut vec_state = VecState::default();

    // Phase 2: Process commands until all senders are dropped
    while let Some(cmd) = cmd_rx.blocking_recv() {
        match cmd {
            MemoryCommand::Search {
                query,
                top_k,
                reply,
            } => {
                let result = handle_search(&mut memvid, &query, top_k);
                let _ = reply.send(result);
            }
            MemoryCommand::Remember {
                content,
                title,
                tags,
                reply,
            } => {
                let (store, result) = write_with_recovery(memvid, &path, &content, |m| {
                    handle_remember(m, &content, title.as_deref(), &tags)
                });
                let _ = reply.send(result);
                match store {
                    Some(m) => memvid = m,
                    None => break,
                }
            }
            MemoryCommand::RememberWithEmbedding {
                content,
                embedding,
                title,
                tags,
                reply,
            } => {
                let (store, result) = write_with_recovery(memvid, &path, &content, |m| {
                    handle_remember_with_embedding(
                        m,
                        &content,
                        embedding.clone(),
                        title.as_deref(),
                        &tags,
                    )
                });
                let _ = reply.send(result);
                match store {
                    Some(m) => memvid = m,
                    None => break,
                }
            }
            MemoryCommand::EnableVec { reply } => {
                let result = memvid
                    .enable_vec()
                    .context("Failed to enable vector search");
                if result.is_ok() {
                    vec_state.enabled = true;
                }
                let _ = reply.send(result);
            }
            MemoryCommand::SetVecModel { model, reply } => {
                let result = memvid
                    .set_vec_model(&model)
                    .context("Failed to set vector model");
                if result.is_ok() {
                    vec_state.model = Some(model);
                }
                let _ = reply.send(result);
            }
            MemoryCommand::SearchVec {
                query_embedding,
                limit,
                reply,
            } => {
                let result = handle_search_vec(&mut memvid, &query_embedding, limit);
                let _ = reply.send(result);
            }
            MemoryCommand::Clear { reply } => {
                let (store, result) = rewrite_store(memvid, &path, Rewrite::Empty, &mut vec_state);
                let _ = reply.send(result);
                match store {
                    Some(m) => memvid = m,
                    None => break,
                }
            }
            MemoryCommand::Stats { reply } => {
                let result = handle_stats(&mut memvid, &path);
                let _ = reply.send(result);
            }
            MemoryCommand::List {
                query,
                limit,
                reply,
            } => {
                let result = if query.is_empty() {
                    handle_list_all(&mut memvid, limit)
                } else {
                    handle_search(&mut memvid, &query, limit)
                };
                let _ = reply.send(result);
            }
            MemoryCommand::Delete { frame_id, reply } => {
                let (store, result) =
                    rewrite_store(memvid, &path, Rewrite::Without(frame_id), &mut vec_state);
                let _ = reply.send(result);
                match store {
                    Some(m) => memvid = m,
                    None => break,
                }
            }
            MemoryCommand::DeleteByEntryId { id, reply } => {
                match handle_find_by_tag(&mut memvid, ID_TAG, &id) {
                    Err(e) => {
                        let _ = reply.send(Err(e));
                    }
                    Ok(None) => {
                        let _ = reply.send(Ok(false));
                    }
                    Ok(Some(frame)) => {
                        let (store, result) = rewrite_store(
                            memvid,
                            &path,
                            Rewrite::Without(frame.frame_id),
                            &mut vec_state,
                        );
                        let _ = reply.send(result.map(|()| true));
                        match store {
                            Some(m) => memvid = m,
                            None => break,
                        }
                    }
                }
            }
            MemoryCommand::ListFrames {
                offset,
                limit,
                reply,
            } => {
                let _ = reply.send(handle_list_frames(&mut memvid, offset, limit));
            }
            MemoryCommand::ReadFrame { frame_id, reply } => {
                let _ = reply.send(Ok(read_live_frame(&mut memvid, frame_id)));
            }
            MemoryCommand::FindByTag { key, value, reply } => {
                let _ = reply.send(handle_find_by_tag(&mut memvid, &key, &value));
            }
        }
    }

    info!("Memory thread shutting down");
}

/// How often an operation that lost the fork/flock race (see
/// `write_with_recovery`) is retried before giving up (AGE-1637). Each retry
/// can lose the same race; under a test's back-to-back spawning about one in
/// four does, so this leaves a margin far beyond what a session's own shell
/// and MCP spawns produce.
#[cfg(feature = "memory")]
const WRITER_RACE_RETRIES: u32 = 30;

/// Backoff before retry `n` is `n` times this, capped at
/// `WRITER_RACE_MAX_BACKOFF`.
#[cfg(feature = "memory")]
const WRITER_RACE_BACKOFF: std::time::Duration = std::time::Duration::from_millis(10);

#[cfg(feature = "memory")]
const WRITER_RACE_MAX_BACKOFF: std::time::Duration = std::time::Duration::from_millis(100);

/// Run a memory write (`put` + `commit`) and recover the store when tantivy
/// could not re-take its writer lock (AGE-1637).
///
/// memvid's `TantivyEngine::commit` drops its `IndexWriter`, which releases the
/// `flock` on `.tantivy-writer.lock`, and then creates a new writer at once. If
/// any thread of this process forks in between (shell tool, git, MCP stdio
/// servers), the child holds a copy of the lock descriptor until it execs, so
/// the new writer fails with `LockBusy`. When that happens on the engine memvid
/// keeps, the engine is left without a writer and every later write fails with
/// "tantivy index writer unavailable" until the store is reopened.
///
/// Recovery is the same as an app restart: drop the handle (it holds the
/// `.mv2` lock) and open the file again, which builds a fresh tantivy engine in
/// a new directory (memvid has no public call that replaces the engine of an
/// open handle). A failed write has already appended its record to the file's
/// WAL (memvid's `put` appends before it indexes, and a failed `commit` rolls
/// the file back to that state), and `Memvid::open` replays pending WAL
/// records. So after reopening, the write is only run again when its content is
/// not among the frames the reopen added; running it unconditionally would
/// store the memory twice.
///
/// Returns the handle to keep using, or `None` when the store could not be
/// reopened; the memory thread then stops and later calls fail with "Memory
/// thread stopped".
#[cfg(feature = "memory")]
fn write_with_recovery(
    mut memvid: Memvid,
    path: &Path,
    content: &str,
    mut write: impl FnMut(&mut Memvid) -> Result<()>,
) -> (Option<Memvid>, Result<()>) {
    let frames_before = memvid.frame_count();
    match write(&mut memvid) {
        Err(e) if is_writer_lock_race(&e) => warn!(
            path = %path.display(),
            error = %format!("{e:#}"),
            "Memory index writer lock lost to a forked process; reopening the memory file"
        ),
        result => return (Some(memvid), result),
    }
    drop(memvid);

    let recovered = retry_on_writer_lock_race(path, || {
        let mut reopened = open_memvid(path)?;
        if contains_new_frame_with_payload(&mut reopened, frames_before, content) {
            info!("Memory write recovered from the WAL after reopening");
            return Ok((reopened, Ok(())));
        }
        match write(&mut reopened) {
            Err(e) if is_writer_lock_race(&e) => Err(e),
            result => Ok((reopened, result)),
        }
    });
    match recovered {
        Ok((reopened, result)) => (Some(reopened), result),
        Err(e) => {
            error!(
                path = %path.display(),
                error = %format!("{e:#}"),
                "Could not reopen the memory file; agent memory is unavailable until restart"
            );
            (None, Err(e.context("Memory store could not be reopened")))
        }
    }
}

/// Run `op` again, with a short backoff, while it fails on the tantivy
/// writer-lock race, at most `WRITER_RACE_RETRIES` times.
#[cfg(feature = "memory")]
fn retry_on_writer_lock_race<T>(path: &Path, mut op: impl FnMut() -> Result<T>) -> Result<T> {
    let mut retry = 0;
    loop {
        match op() {
            Err(e) if is_writer_lock_race(&e) && retry < WRITER_RACE_RETRIES => {
                retry += 1;
                warn!(
                    path = %path.display(),
                    retry,
                    error = %format!("{e:#}"),
                    "Memory index writer lock held by a forked process; retrying"
                );
                std::thread::sleep((WRITER_RACE_BACKOFF * retry).min(WRITER_RACE_MAX_BACKOFF));
            }
            result => return result,
        }
    }
}

/// Whether `err` is tantivy failing to (re)take its writer lock, or the
/// writer-less engine that failure leaves behind.
#[cfg(feature = "memory")]
fn is_writer_lock_race(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<MemvidError>(),
            Some(MemvidError::Tantivy { reason })
                if reason.contains("LockBusy") || reason.contains("index writer unavailable")
        )
    })
}

/// The claim one `MemoryService` holds on a memory file while it runs.
///
/// The claim is an exclusive OS lock on a small side file,
/// `memory.mv2.open-lock`, not on `memory.mv2` itself: memvid replaces the
/// data file with a new one on every commit, which leaves the lock memvid took
/// on the old file behind. The side file is never replaced and never holds
/// data. Dropping the claim releases the lock.
#[cfg(feature = "memory")]
struct MemoryClaim {
    _file: std::fs::File,
}

/// Take the claim on `path`, or fail with `MemoryOpenError::InUse`. Never
/// waits long: a holder that is only just closing gets one second to let go,
/// so the whole check stays well under 2 seconds. It runs before anything
/// reads, copies or opens the memory file.
#[cfg(feature = "memory")]
fn claim_memory_file(path: &Path) -> Result<MemoryClaim> {
    const GRACE: std::time::Duration = std::time::Duration::from_millis(1000);
    const STEP: std::time::Duration = std::time::Duration::from_millis(50);
    let lock_path = path.with_extension("mv2.open-lock");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("Failed to open {}", lock_path.display()))?;
    let started = std::time::Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(MemoryClaim { _file: file }),
            Err(std::fs::TryLockError::WouldBlock) if started.elapsed() < GRACE => {
                std::thread::sleep(STEP);
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(MemoryOpenError::InUse {
                    path: path.to_path_buf(),
                }
                .into());
            }
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(anyhow::Error::new(e)
                    .context("Failed to check whether the memory file is in use"));
            }
        }
    }
}

/// What the startup probe found wrong with the lexical index.
#[cfg(feature = "memory")]
#[derive(Debug, PartialEq, Eq)]
enum ProbeProblem {
    /// The index was never switched on for this handle.
    NotEnabled,
    /// The index itself is damaged.
    Corrupt,
    /// Anything else: not a reason to touch the file.
    Other,
}

#[cfg(feature = "memory")]
fn classify_probe_error(err: &MemvidError) -> ProbeProblem {
    match err {
        MemvidError::LexNotEnabled => ProbeProblem::NotEnabled,
        // Writer lock contention is a busy file, not a damaged one.
        MemvidError::Tantivy { reason }
            if !(reason.contains("LockBusy") || reason.contains("index writer unavailable")) =>
        {
            ProbeProblem::Corrupt
        }
        _ => ProbeProblem::Other,
    }
}

/// The search the startup health check runs on an existing file.
#[cfg(feature = "memory")]
fn probe_search(memvid: &mut Memvid) -> std::result::Result<(), MemvidError> {
    let probe = SearchRequest {
        query: "health_check".to_string(),
        top_k: 1,
        snippet_chars: 0,
        uri: None,
        scope: None,
        cursor: None,
        temporal: None,
        as_of_frame: None,
        as_of_ts: None,
        no_sketch: false,
        acl_context: None,
        acl_enforcement_mode: Default::default(),
    };
    memvid.search(probe).map(|_| ())
}

/// Move a damaged memory file aside as `memory.mv2.corrupt-<unix seconds>`
/// (same directory, bytes untouched) and return the new file's name.
#[cfg(feature = "memory")]
fn move_corrupt_aside(path: &Path) -> Result<String> {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let base = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "memory.mv2".into());
    let mut name = format!("{base}.corrupt-{secs}");
    let mut n = 1;
    while path.with_file_name(&name).exists() {
        name = format!("{base}.corrupt-{secs}-{n}");
        n += 1;
    }
    let target = path.with_file_name(&name);
    std::fs::rename(path, &target)
        .with_context(|| format!("Failed to move damaged memory file to {}", target.display()))?;
    Ok(name)
}

/// Open an existing memory file and enable lexical search, restoring the file
/// from a copy when the open fails.
///
/// `Memvid::open` replays pending WAL records into the file in place, outside
/// memvid's staged commit. When the tantivy lock race hits that replay, the
/// open fails after the table of contents was overwritten, and the file can no
/// longer be opened at all (seen in testing under a fork storm, AGE-1637). So
/// the file is copied before each attempt and put back when the attempt fails.
#[cfg(feature = "memory")]
fn open_memvid(path: &Path) -> Result<Memvid> {
    let backup = path.with_extension("mv2.open-backup");
    std::fs::copy(path, &backup).context("Failed to copy memory file before opening it")?;

    let opened = Memvid::open(path)
        .context("Failed to open memory file")
        .and_then(|mut memvid| {
            memvid
                .enable_lex()
                .context("Failed to enable lexical search on memory file")?;
            Ok(memvid)
        });
    if opened.is_err() {
        // The failed handle is dropped by now, so the file is free to restore.
        // On a failed restore the copy stays next to the file.
        std::fs::rename(&backup, path).with_context(|| {
            format!(
                "Failed to restore memory file from {} after a failed open",
                backup.display()
            )
        })?;
    } else if let Err(e) = std::fs::remove_file(&backup) {
        warn!(path = %backup.display(), error = ?e, "Failed to remove memory file copy");
    }
    opened
}

/// Whether a frame at index `from` or later holds `content` as its payload.
#[cfg(feature = "memory")]
fn contains_new_frame_with_payload(memvid: &mut Memvid, from: usize, content: &str) -> bool {
    (from..memvid.frame_count()).any(|id| {
        memvid
            .frame_canonical_payload(id as u64)
            .is_ok_and(|payload| payload == content.as_bytes())
    })
}

/// Open or create the Memvid file and enable lexical search.
///
/// Opening and creating both commit, so both are retried on the tantivy
/// writer-lock race (AGE-1637); a retried create truncates the half-made file.
///
/// After opening an existing file, a health check searches the lexical index.
/// Only two findings change anything: "not enabled" switches the index on and
/// keeps the file; "corrupt" moves the file aside (never deletes it), starts a
/// new empty one and records a notice in `notices`. Any other error is
/// returned and the file is left alone.
#[cfg(feature = "memory")]
fn init_memvid(path: &Path, notices: &mut Vec<String>) -> Result<Memvid> {
    init_memvid_with(path, notices, probe_search)
}

/// `init_memvid` with the health check as a parameter, so tests can inject a
/// probe error that cannot be produced from file bytes.
#[cfg(feature = "memory")]
fn init_memvid_with(
    path: &Path,
    notices: &mut Vec<String>,
    probe: impl FnOnce(&mut Memvid) -> std::result::Result<(), MemvidError>,
) -> Result<Memvid> {
    let existed = path.exists();
    if existed {
        info!(path = %path.display(), "Opening existing memory file");
    } else {
        info!(path = %path.display(), "Creating new memory file");
    }
    let mut memvid = retry_on_writer_lock_race(path, || {
        if existed {
            return open_memvid(path);
        }
        let mut memvid = Memvid::create(path).context("Failed to create memory file")?;
        memvid
            .enable_lex()
            .context("Failed to enable lexical search on memory file")?;
        Ok(memvid)
    })?;

    if !existed {
        return Ok(memvid);
    }
    let Err(e) = probe(&mut memvid) else {
        return Ok(memvid);
    };
    match classify_probe_error(&e) {
        ProbeProblem::NotEnabled => {
            info!(path = %path.display(), "Lexical index was not enabled — enabling it");
            memvid
                .enable_lex()
                .context("Failed to enable lexical search on memory file")?;
            Ok(memvid)
        }
        ProbeProblem::Corrupt => {
            warn!(
                path = %path.display(),
                error = %e,
                "Lexical index is corrupt — moving the memory file aside and starting a new one"
            );
            // Release the file (and its lock) before it is renamed.
            drop(memvid);
            let kept_as = move_corrupt_aside(path)?;
            let mut fresh = Memvid::create(path).context("Failed to create a new memory file")?;
            fresh
                .enable_lex()
                .context("Failed to enable lexical search on the new memory file")?;
            notices.push(format!(
                "Your memory file was damaged. It was kept as {kept_as} and a new, empty memory was started."
            ));
            Ok(fresh)
        }
        ProbeProblem::Other => {
            Err(anyhow::Error::new(e).context("Memory health check failed; memory file left as is"))
        }
    }
}

#[cfg(feature = "memory")]
fn handle_search(memvid: &mut Memvid, query: &str, top_k: usize) -> Result<Vec<MemoryHit>> {
    let Some(any_word) = any_word_query(query) else {
        return Ok(Vec::new());
    };
    let request = make_search_request(&any_word, top_k, SNIPPET_CHARS);

    let response = match memvid.search(request) {
        Ok(resp) => resp,
        Err(e) => {
            warn!(error = ?e, query = %query, "Memory search returned error, treating as empty");
            return Ok(Vec::new());
        }
    };

    let hits: Vec<MemoryHit> = response
        .hits
        .into_iter()
        .map(|hit| MemoryHit {
            text: hit.text,
            title: hit.title,
            score: hit.score.unwrap_or(0.0),
            source: Some(MemoryHitSource::Memory),
            frame_id: Some(hit.frame_id),
        })
        .collect();

    info!(
        query = %query,
        top_k = top_k,
        hit_count = hits.len(),
        total_hits = response.total_hits,
        "Memory search completed"
    );

    Ok(hits)
}

/// List all memory entries without a search query by iterating frames directly.
///
/// Returns up to `limit` entries in reverse order (newest first).
/// Uses `frame_by_id` + `frame_text_by_id` to read title and content,
/// avoiding the Tantivy search path which rejects empty queries.
#[cfg(feature = "memory")]
fn handle_list_all(memvid: &mut Memvid, limit: usize) -> Result<Vec<MemoryHit>> {
    let count = memvid.frame_count();
    if count == 0 {
        return Ok(Vec::new());
    }

    let mut hits = Vec::with_capacity(limit.min(count));

    // Iterate newest-first (highest frame ID first)
    for frame_id in (0..count as u64).rev().take(limit) {
        let frame = match memvid.frame_by_id(frame_id) {
            Ok(f) => f,
            Err(_) => continue,
        };

        // Prefer search_text (set explicitly by handle_remember), fall back to
        // frame_text_by_id, which reads the stored text back from the frame
        // (it does not run memvid's extraction pipeline).
        let text = if let Some(ref st) = frame.search_text {
            st.clone()
        } else {
            match memvid.frame_text_by_id(frame_id) {
                Ok(t) => t,
                Err(_) => continue,
            }
        };

        hits.push(MemoryHit {
            text,
            title: frame.title.clone(),
            score: 0.0,
            source: Some(MemoryHitSource::Memory),
            frame_id: Some(frame_id),
        });
    }

    info!(
        total_frames = count,
        returned = hits.len(),
        "Listed all memories"
    );

    Ok(hits)
}

/// Put options for a memory: the content is plain text and is stored as text,
/// never run through memvid's extraction pipeline.
///
/// memvid's `put_internal` runs its extractor when
/// `need_search_text || need_metadata || auto_tag`, and the extractor routes
/// the bytes by content sniffing: text that starts with `%PDF` goes to lopdf,
/// whose nested-array recursion (RUSTSEC-2026-0187) can overflow the stack and
/// abort the process (AGE-1080). Each of the three inputs is turned off here:
/// - `search_text` is the content itself (tantivy indexes it directly; the
///   extractor could also produce empty text for short entries), so
///   `need_search_text` is false for any content that is not blank;
/// - `metadata` names the content `text/plain`, so `need_metadata` is false;
/// - `auto_tag(false)`: memvid's derived keyword tags, labels and dates are
///   not added (the caller's own `tags` still are).
#[cfg(feature = "memory")]
fn remember_put_options(
    content: &str,
    title: Option<&str>,
    tags: &[(String, String)],
) -> PutOptions {
    let mut builder = PutOptions::builder()
        .search_text(content)
        .metadata(DocMetadata {
            mime: Some("text/plain".to_string()),
            ..DocMetadata::default()
        })
        .auto_tag(false);
    if let Some(t) = title {
        builder = builder.title(t);
    }
    for (key, value) in tags {
        builder = builder.tag(key, value);
    }
    builder.build()
}

#[cfg(feature = "memory")]
fn handle_remember(
    memvid: &mut Memvid,
    content: &str,
    title: Option<&str>,
    tags: &[(String, String)],
) -> Result<()> {
    let opts = remember_put_options(content, title, tags);

    memvid
        .put_bytes_with_options(content.as_bytes(), opts)
        .context("Failed to store memory")?;
    memvid.commit().context("Failed to commit memory")?;

    info!(
        title = title.unwrap_or("<untitled>"),
        content_len = content.len(),
        "Stored new memory"
    );

    Ok(())
}

#[cfg(feature = "memory")]
fn handle_remember_with_embedding(
    memvid: &mut Memvid,
    content: &str,
    embedding: Vec<f32>,
    title: Option<&str>,
    tags: &[(String, String)],
) -> Result<()> {
    let opts = remember_put_options(content, title, tags);

    memvid
        .put_with_embedding_and_options(content.as_bytes(), embedding, opts)
        .context("Failed to store memory with embedding")?;
    memvid.commit().context("Failed to commit memory")?;

    info!(
        title = title.unwrap_or("<untitled>"),
        content_len = content.len(),
        "Stored new memory with embedding"
    );

    Ok(())
}

#[cfg(feature = "memory")]
fn handle_search_vec(
    memvid: &mut Memvid,
    query_embedding: &[f32],
    limit: usize,
) -> Result<Vec<MemoryHit>> {
    let vec_hits = match memvid.search_vec(query_embedding, limit) {
        Ok(hits) => hits,
        Err(e) => {
            warn!(error = ?e, "Vector search returned error, treating as empty");
            return Ok(Vec::new());
        }
    };

    let mut results = Vec::with_capacity(vec_hits.len());
    for hit in vec_hits {
        // Get text content and title from the frame
        let text = match memvid.frame_text_by_id(hit.frame_id) {
            Ok(text) => text,
            Err(e) => {
                warn!(
                    frame_id = hit.frame_id,
                    error = ?e,
                    "Failed to read frame text for vec hit, skipping"
                );
                continue;
            }
        };

        let title = memvid
            .frame_by_id(hit.frame_id)
            .ok()
            .and_then(|f| f.title.clone());

        // Convert L2 distance to a similarity score (1 / (1 + distance)).
        // Lower distance = higher score, range (0, 1].
        let score = 1.0 / (1.0 + hit.distance);

        results.push(MemoryHit {
            text,
            title,
            score,
            source: Some(MemoryHitSource::Memory),
            frame_id: Some(hit.frame_id),
        });
    }

    info!(hit_count = results.len(), "Vector search completed");

    Ok(results)
}

/// Vector-index state of the open store, kept so a rewrite can restore it.
#[cfg(feature = "memory")]
#[derive(Debug, Default)]
struct VecState {
    enabled: bool,
    model: Option<String>,
}

/// What a rewrite of the store keeps.
#[cfg(feature = "memory")]
enum Rewrite {
    /// Every live entry except this frame.
    Without(u64),
    /// Nothing: a fresh empty store.
    Empty,
}

/// Where the new store is built, next to the real one so the final rename
/// stays on one filesystem.
#[cfg(feature = "memory")]
fn rewrite_path(path: &Path) -> PathBuf {
    path.with_extension("mv2.rewrite")
}

/// Replace the store by a new file that holds `mode`'s entries, so the dropped
/// entries leave no bytes behind (delete and purge, AGE-2307).
///
/// memvid's `delete_frame` appends a tombstone that copies the title, and its
/// `vacuum` does not shrink the file, so neither forgets. Instead a new `.mv2`
/// is built next to the old one from every kept entry (text, title, tags
/// including the `chatty.` ones, timestamp and embedding), flushed, and
/// renamed over the old file. An old entry without a `chatty.id` tag (written
/// before the `MemoryStore` trait) gets a new UUID and the default `chatty.`
/// tags on the way.
///
/// On failure before the rename, the old file is untouched and its handle is
/// returned. Returns `None` for the handle only when no store could be opened
/// at all; the memory thread then stops.
#[cfg(feature = "memory")]
fn rewrite_store(
    mut memvid: Memvid,
    path: &Path,
    mode: Rewrite,
    vec: &mut VecState,
) -> (Option<Memvid>, Result<()>) {
    let tmp = rewrite_path(path);
    // Building commits a new file, so it can lose the tantivy lock race too
    // (AGE-1637); a retry starts from a clean temporary file.
    let built = retry_on_writer_lock_race(path, || build_rewrite(&mut memvid, &tmp, &mode, vec));
    if let Err(e) = built {
        let _ = std::fs::remove_file(&tmp);
        return (Some(memvid), Err(e));
    }
    // Release the old handle (and, on Windows, its hold on the file) first.
    drop(memvid);

    let swapped = std::fs::rename(&tmp, path)
        .with_context(|| format!("Failed to move {} over {}", tmp.display(), path.display()))
        .and_then(|()| sync_dir(path));
    if let Err(e) = swapped {
        let _ = std::fs::remove_file(&tmp);
        // If the rename failed, this reopens the old file; if only the
        // directory sync failed, the rename went through and it is the new
        // file. Either way the vector index must be enabled again.
        return match retry_on_writer_lock_race(path, || open_memvid(path)) {
            Ok(mut m) => {
                let e = match restore_vec(&mut m, vec) {
                    Ok(()) => e,
                    Err(r) => e.context(format!("and restoring vector search failed: {r:#}")),
                };
                (Some(m), Err(e))
            }
            Err(reopen) => (
                None,
                Err(e.context(format!("and reopening failed: {reopen:#}"))),
            ),
        };
    }

    // A copy left by an interrupted open still holds the old content.
    let _ = std::fs::remove_file(path.with_extension("mv2.open-backup"));

    match retry_on_writer_lock_race(path, || open_memvid(path)) {
        Ok(mut m) => {
            if let Rewrite::Empty = mode {
                // A purge also lets the user switch embedding models.
                vec.model = None;
            }
            let restored = restore_vec(&mut m, vec);
            (Some(m), restored)
        }
        Err(e) => (
            None,
            Err(e.context("Rewritten memory store could not be reopened")),
        ),
    }
}

/// Enable the vector index again on a reopened file, and bind its model.
#[cfg(feature = "memory")]
fn restore_vec(memvid: &mut Memvid, vec: &VecState) -> Result<()> {
    if vec.enabled {
        memvid
            .enable_vec()
            .context("Failed to enable vector search")?;
        if let Some(model) = &vec.model {
            memvid
                .set_vec_model(model)
                .context("Failed to set vector model")?;
        }
    }
    Ok(())
}

/// Flush the directory entry of a renamed file (a no-op where unsupported).
#[cfg(feature = "memory")]
fn sync_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    if let Some(dir) = path.parent() {
        std::fs::File::open(dir)
            .and_then(|d| d.sync_all())
            .context("Failed to flush the memory directory")?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Build the new store at `tmp` from `old`, committed and flushed.
#[cfg(feature = "memory")]
fn build_rewrite(old: &mut Memvid, tmp: &Path, mode: &Rewrite, vec: &VecState) -> Result<()> {
    if let Rewrite::Without(frame_id) = mode
        && read_live_frame(old, *frame_id).is_none()
    {
        anyhow::bail!("No live memory frame {frame_id}");
    }
    if tmp.exists() {
        std::fs::remove_file(tmp).context("Failed to remove a stale temporary memory file")?;
    }

    let mut fresh = Memvid::create(tmp).context("Failed to create the new memory file")?;
    fresh
        .enable_lex()
        .context("Failed to enable lexical search on the new memory file")?;
    let mut vec_on = false;
    let mut enable_vec = |fresh: &mut Memvid| -> Result<()> {
        if !vec_on {
            let state = VecState {
                enabled: true,
                model: match mode {
                    Rewrite::Without(_) => vec.model.clone(),
                    Rewrite::Empty => None,
                },
            };
            restore_vec(fresh, &state)?;
            vec_on = true;
        }
        Ok(())
    };
    if vec.enabled {
        enable_vec(&mut fresh)?;
    }

    if let Rewrite::Without(skip) = mode {
        // Read every kept entry first, so the new file's WAL can be sized once.
        let mut kept = Vec::new();
        for frame_id in 0..old.frame_count() as u64 {
            if frame_id == *skip {
                continue;
            }
            let Some(mut frame) = read_live_frame(old, frame_id) else {
                continue;
            };
            let embedding = old
                .frame_embedding(frame_id)
                .with_context(|| format!("Failed to read the embedding of frame {frame_id}"))?;
            add_legacy_tags(&mut frame);
            kept.push((frame, embedding));
        }

        // One batch: no fsync and no checkpoint per entry (a put costs a
        // fsync otherwise, which adds up over thousands of entries). The new
        // file is flushed as a whole below, and thrown away if anything fails.
        let wal_bytes: usize = kept
            .iter()
            .map(|(f, e)| {
                let tags: usize = f.tags.iter().map(|(k, v)| k.len() + v.len()).sum();
                2 * (f.text.len() + f.title.as_ref().map_or(0, String::len) + tags + 1024)
                    + e.as_ref().map_or(0, |e| e.len() * 4)
            })
            .sum();
        fresh
            .begin_batch(PutManyOpts {
                skip_sync: true,
                wal_pre_size_bytes: wal_bytes as u64,
                ..PutManyOpts::default()
            })
            .context("Failed to start the batch on the new memory file")?;
        for (frame, embedding) in kept {
            let mut opts = remember_put_options(&frame.text, frame.title.as_deref(), &frame.tags);
            opts.timestamp = Some(frame.timestamp);
            // The triplet extraction `remember` leaves on costs about 0.2 s per
            // entry and only derives memory cards from the text; a rewrite of
            // thousands of entries would take minutes.
            opts.extract_triplets = false;
            match embedding {
                Some(embedding) => {
                    enable_vec(&mut fresh)?;
                    fresh
                        .put_with_embedding_and_options(frame.text.as_bytes(), embedding, opts)
                        .context("Failed to copy a memory with its embedding")?;
                }
                None => {
                    fresh
                        .put_bytes_with_options(frame.text.as_bytes(), opts)
                        .context("Failed to copy a memory")?;
                }
            }
        }
        fresh
            .end_batch()
            .context("Failed to end the batch on the new memory file")?;
    }
    fresh
        .commit()
        .context("Failed to commit the new memory file")?;
    drop(fresh);

    std::fs::File::open(tmp)
        .and_then(|f| f.sync_all())
        .context("Failed to flush the new memory file")?;
    Ok(())
}

/// Give an entry written before the `MemoryStore` trait (no `chatty.id` tag)
/// a new UUID id and the default `chatty.` tags of a new entry.
#[cfg(feature = "memory")]
fn add_legacy_tags(frame: &mut MemoryFrame) {
    if frame.tags.iter().any(|(k, _)| k == ID_TAG) {
        return;
    }
    let created = chrono::DateTime::<chrono::Utc>::from_timestamp(frame.timestamp, 0)
        .unwrap_or_else(chrono::Utc::now)
        .to_rfc3339();
    frame.tags.extend([
        (ID_TAG.to_string(), uuid::Uuid::new_v4().to_string()),
        (SCOPE_TAG.to_string(), "user".to_string()),
        (AUTHOR_TAG.to_string(), "unknown".to_string()),
        (TAINTED_TAG.to_string(), "false".to_string()),
        (CREATED_TAG.to_string(), created),
    ]);
}

/// Read frame `frame_id` if it exists, is active and has readable text.
#[cfg(feature = "memory")]
fn read_live_frame(memvid: &mut Memvid, frame_id: u64) -> Option<MemoryFrame> {
    let frame = memvid.frame_by_id(frame_id).ok()?;
    if frame.status != FrameStatus::Active {
        return None;
    }
    // The stored payload is the original text. `search_text` (and so
    // `frame_text_by_id`) is memvid's index text, decorated with title, tags
    // and metadata, so it is only the fallback for an empty payload.
    let payload = memvid.frame_canonical_payload(frame_id).unwrap_or_default();
    let text = if payload.is_empty() {
        frame.search_text.clone()?
    } else {
        String::from_utf8_lossy(&payload).into_owned()
    };
    // `PutOptions::tag(key, value)` fills `extra_metadata[key] = value` and
    // pushes only the key into `tags`, so the pairs live in `extra_metadata`.
    let tags = frame
        .extra_metadata
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    Some(MemoryFrame {
        frame_id,
        timestamp: frame.timestamp,
        title: frame.title.clone(),
        text,
        tags,
    })
}

/// Live frames newest first, after skipping `offset`, at most `limit`.
#[cfg(feature = "memory")]
fn handle_list_frames(
    memvid: &mut Memvid,
    offset: usize,
    limit: usize,
) -> Result<Vec<MemoryFrame>> {
    let count = memvid.frame_count() as u64;
    Ok((0..count)
        .rev()
        .filter_map(|id| read_live_frame(memvid, id))
        .skip(offset)
        .take(limit)
        .collect())
}

#[cfg(feature = "memory")]
fn handle_find_by_tag(memvid: &mut Memvid, key: &str, value: &str) -> Result<Option<MemoryFrame>> {
    let count = memvid.frame_count() as u64;
    Ok((0..count)
        .rev()
        .filter_map(|id| read_live_frame(memvid, id))
        .find(|f| f.tags.iter().any(|(k, v)| k == key && v == value)))
}

#[cfg(feature = "memory")]
fn handle_stats(memvid: &mut Memvid, path: &Path) -> Result<MemoryStats> {
    let file_size_bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let entry_count = memvid.frame_count();

    Ok(MemoryStats {
        entry_count,
        file_size_bytes,
    })
}

/// Turn a free-text query into an OR query over its words.
///
/// memvid's parser joins plain words with AND, so one word missing from an
/// entry hides it. BM25 already ranks entries matching more words higher.
/// Words are runs of letters and digits; everything else (quotes, brackets,
/// `-`, `:` ...) is dropped, as are the operators `and`, `or`, `not`.
/// Returns `None` when no word is left.
#[cfg(feature = "memory")]
fn any_word_query(query: &str) -> Option<String> {
    let words: Vec<&str> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .filter(|w| {
            !(w.eq_ignore_ascii_case("and")
                || w.eq_ignore_ascii_case("or")
                || w.eq_ignore_ascii_case("not"))
        })
        .collect();
    if words.is_empty() {
        None
    } else {
        Some(words.join(" OR "))
    }
}

/// Build a SearchRequest with sensible defaults for optional fields.
#[cfg(feature = "memory")]
fn make_search_request(query: &str, top_k: usize, snippet_chars: usize) -> SearchRequest {
    SearchRequest {
        query: query.to_string(),
        top_k,
        snippet_chars,
        uri: None,
        scope: None,
        cursor: None,
        temporal: None,
        as_of_frame: None,
        as_of_ts: None,
        // The sketch pre-filter (a 64-bit simhash within hamming distance 32)
        // narrows the candidates for the full-text index, and an entry it
        // leaves out is never found, even by a whole-word query. The index
        // alone is exact, and a memory file is small.
        no_sketch: true,
        acl_context: None,
        acl_enforcement_mode: Default::default(),
    }
}

/// Without the `memory` feature there is no store: opening fails, so callers
/// run as they do when the memory file cannot be opened.
#[cfg(not(feature = "memory"))]
fn run_memory_thread(
    _path: PathBuf,
    _cmd_rx: mpsc::Receiver<MemoryCommand>,
    init_tx: oneshot::Sender<Result<Vec<String>>>,
) {
    let _ = init_tx.send(Err(anyhow::anyhow!(
        "agent memory is not compiled in (feature `memory`)"
    )));
}

/// Returns the platform-specific data directory for memory storage.
pub fn memory_data_dir() -> Option<PathBuf> {
    dirs::data_dir().map(|d| d.join("chatty"))
}

#[cfg(all(test, feature = "memory"))]
mod tests {
    use super::*;

    /// Serialize memory-service tests to avoid Tantivy file-lock contention
    /// when multiple `MemoryService` instances run in parallel test threads.
    static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[test]
    fn test_any_word_query() {
        assert_eq!(
            any_word_query("charity 5K run").as_deref(),
            Some("charity OR 5K OR run")
        );
        assert_eq!(
            any_word_query("cats and dogs").as_deref(),
            Some("cats OR dogs")
        );
        assert_eq!(
            any_word_query("cats AND Or NOT dogs").as_deref(),
            Some("cats OR dogs")
        );
        assert_eq!(
            any_word_query("best 25:50").as_deref(),
            Some("best OR 25 OR 50")
        );
        assert_eq!(any_word_query("--"), None);
        assert_eq!(any_word_query(""), None);
        assert_eq!(
            any_word_query("\"what\" (OR) and -x:").as_deref(),
            Some("what OR x")
        );
    }

    /// AGE-2530: one word missing from an entry must not hide it.
    #[tokio::test]
    async fn test_search_matches_any_query_word() {
        let _guard = SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let svc = MemoryService::open_or_create(dir.path()).await.unwrap();
        svc.remember(
            "training for a charity 5K to beat a personal best of 25:50",
            None,
            &[],
        )
        .await
        .unwrap();
        for q in [
            "charity 5K run personal best time",
            "5K personal best PB run time",
        ] {
            assert!(!svc.search(q, None).await.unwrap().is_empty(), "{q}");
        }
    }

    #[tokio::test]
    async fn test_search_ranks_more_matching_words_higher() {
        let _guard = SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let svc = MemoryService::open_or_create(dir.path()).await.unwrap();
        svc.remember("zebra grazes quietly", None, &[])
            .await
            .unwrap();
        svc.remember("zebra grazes near the river bank", None, &[])
            .await
            .unwrap();
        let hits = svc.search("zebra river bank", None).await.unwrap();
        assert!(hits.len() >= 2);
        assert!(hits[0].text.contains("river"));
    }

    #[tokio::test]
    async fn test_search_degenerate_queries_are_empty() {
        let _guard = SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let svc = MemoryService::open_or_create(dir.path()).await.unwrap();
        svc.remember("something stored", None, &[]).await.unwrap();
        assert!(
            svc.search("\"what\" (OR) and -x:", None)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(svc.search("", None).await.unwrap().is_empty());
        assert!(svc.search("--", None).await.unwrap().is_empty());
    }

    fn corrupt_files(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".corrupt-"))
            .collect()
    }

    /// Opens the service again; the claim wait covers a thread still closing.
    async fn reopen(dir: &Path) -> MemoryService {
        MemoryService::open_or_create(dir).await.unwrap()
    }

    /// AGE-2308 (a): a healthy file survives close and reopen untouched.
    #[tokio::test]
    async fn test_healthy_file_survives_reopen() {
        let _guard = SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let svc = MemoryService::open_or_create(dir.path()).await.unwrap();
        assert!(svc.startup_notices().is_empty());
        svc.remember("alpha apples are red", None, &[])
            .await
            .unwrap();
        svc.remember("bravo bananas are yellow", None, &[])
            .await
            .unwrap();
        drop(svc);

        let svc = reopen(dir.path()).await;
        assert!(svc.startup_notices().is_empty());
        assert!(corrupt_files(dir.path()).is_empty());
        assert!(!svc.search("apples", None).await.unwrap().is_empty());
        assert!(!svc.search("bananas", None).await.unwrap().is_empty());
    }

    fn make_file_with_entries(path: &Path) {
        let mut m = Memvid::create(path).unwrap();
        m.enable_lex().unwrap();
        handle_remember(&mut m, "kept entry one", None, &[]).unwrap();
        handle_remember(&mut m, "kept entry two", None, &[]).unwrap();
    }

    /// AGE-2308 (b): a corrupt-index probe error moves the file aside intact,
    /// starts a new one and records the notice. The error cannot be produced
    /// from file bytes (memvid rebuilds a damaged index by itself), so it is
    /// injected through the probe seam.
    #[test]
    fn test_corrupt_index_moves_file_aside() {
        let _guard = SERIAL.blocking_lock();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory.mv2");
        make_file_with_entries(&path);
        let before = std::fs::read(&path).unwrap();

        let mut notices = Vec::new();
        let memvid = init_memvid_with(&path, &mut notices, |_| {
            Err(MemvidError::Tantivy {
                reason: "index is corrupt".into(),
            })
        })
        .unwrap();
        drop(memvid);

        let moved = corrupt_files(dir.path());
        assert_eq!(moved.len(), 1, "found {moved:?}");
        assert!(moved[0].starts_with("memory.mv2.corrupt-"));
        assert_eq!(std::fs::read(dir.path().join(&moved[0])).unwrap(), before);
        assert_eq!(
            notices,
            vec![format!(
                "Your memory file was damaged. It was kept as {} and a new, empty memory was started.",
                moved[0]
            )]
        );
        assert_ne!(std::fs::read(&path).unwrap(), before);
        let mut fresh = Memvid::open(&path).unwrap();
        fresh.enable_lex().unwrap();
        assert!(handle_list_all(&mut fresh, 10).unwrap().is_empty());
    }

    /// "Lexical index not enabled" keeps the file and switches the index on.
    #[test]
    fn test_lex_not_enabled_keeps_file() {
        let _guard = SERIAL.blocking_lock();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory.mv2");
        make_file_with_entries(&path);

        let mut notices = Vec::new();
        let memvid =
            init_memvid_with(&path, &mut notices, |_| Err(MemvidError::LexNotEnabled)).unwrap();
        drop(memvid);
        assert!(notices.is_empty());
        assert!(corrupt_files(dir.path()).is_empty());
    }

    /// AGE-2308 (c): a probe error that is not about the index leaves the file
    /// where it is and is returned.
    #[test]
    fn test_other_probe_error_leaves_file_alone() {
        let _guard = SERIAL.blocking_lock();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory.mv2");
        make_file_with_entries(&path);
        let before = std::fs::read(&path).unwrap();

        let mut notices = Vec::new();
        let result = init_memvid_with(&path, &mut notices, |_| {
            Err(MemvidError::InvalidQuery {
                reason: "unrelated to the index; mentions lex on purpose".into(),
            })
        });
        assert!(result.is_err());
        assert!(notices.is_empty());
        assert!(corrupt_files(dir.path()).is_empty());
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    /// AGE-2308 (d): a second open fails fast with `InUse`, touches nothing,
    /// and the first holder keeps working.
    #[tokio::test]
    async fn test_second_open_is_refused_and_first_keeps_working() {
        let _guard = SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let first = MemoryService::open_or_create(dir.path()).await.unwrap();
        first
            .remember("held by the first window", None, &[])
            .await
            .unwrap();

        let started = std::time::Instant::now();
        let err = MemoryService::open_or_create(dir.path())
            .await
            .err()
            .expect("second open must fail");
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert!(matches!(
            err.downcast_ref::<MemoryOpenError>(),
            Some(MemoryOpenError::InUse { path }) if path == &dir.path().join("memory.mv2")
        ));
        assert_eq!(
            err.to_string(),
            "Memory is in use by another Chatty window or program. This one runs without memory."
        );
        assert!(!dir.path().join("memory.mv2.open-backup").exists());

        first
            .remember("after the refused open", None, &[])
            .await
            .unwrap();
        assert!(!first.search("first window", None).await.unwrap().is_empty());
        assert!(!first.search("refused", None).await.unwrap().is_empty());
    }

    /// `PutOptions::tag(key, value)` fills `Frame.extra_metadata[key] = value`
    /// and pushes only `key` into `Frame.tags` (checked here on the raw frame).
    #[test]
    fn tag_fills_extra_metadata() {
        let opts = PutOptions::builder()
            .tag("k1", "v1")
            .tag("k2", "v2")
            .build();
        assert_eq!(
            opts.extra_metadata.get("k1").map(String::as_str),
            Some("v1")
        );
        assert_eq!(
            opts.extra_metadata.get("k2").map(String::as_str),
            Some("v2")
        );
        assert_eq!(opts.tags, vec!["k1".to_string(), "k2".to_string()]);

        let dir = tempfile::tempdir().unwrap();
        let mut m = Memvid::create(dir.path().join("t.mv2")).unwrap();
        m.enable_lex().unwrap();
        let tags = vec![("k1".to_string(), "v1".to_string())];
        handle_remember(&mut m, "raw frame text", None, &tags).unwrap();
        let frame = m.frame_by_id(0).unwrap();
        assert_eq!(
            frame.extra_metadata.get("k1").map(String::as_str),
            Some("v1")
        );
        assert_eq!(frame.tags, vec!["k1".to_string()]);
    }

    #[tokio::test]
    async fn test_frame_commands() {
        let _guard = SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let svc = MemoryService::open_or_create(dir.path()).await.unwrap();

        for (i, word) in ["alpha", "bravo", "charlie", "delta"].iter().enumerate() {
            let id = format!("id-{i}");
            svc.remember(
                &format!("entry about {word}"),
                Some(&format!("Title {word}")),
                &[(ID_TAG, id.as_str()), ("scope", "user")],
            )
            .await
            .unwrap();
        }

        // Newest first with offset and limit.
        let page = svc.list_frames(1, 2).await.unwrap();
        let texts: Vec<_> = page.iter().map(|f| f.text.as_str()).collect();
        assert_eq!(texts, ["entry about charlie", "entry about bravo"]);
        assert_eq!(svc.list_frames(0, 10).await.unwrap().len(), 4);
        assert!(svc.list_frames(4, 10).await.unwrap().is_empty());

        // Read back tags, title, timestamp.
        let f = svc.find_frame_by_id_tag("id-1").await.unwrap().unwrap();
        assert_eq!(f.text, "entry about bravo");
        assert_eq!(f.title.as_deref(), Some("Title bravo"));
        assert!(f.timestamp > 0);
        assert!(f.tags.contains(&(ID_TAG.to_string(), "id-1".to_string())));
        assert!(f.tags.contains(&("scope".to_string(), "user".to_string())));
        let same = svc.read_frame(f.frame_id).await.unwrap().unwrap();
        assert_eq!(same, f);
        assert!(svc.find_frame_by_id_tag("nope").await.unwrap().is_none());
        assert!(svc.read_frame(99).await.unwrap().is_none());

        // A deleted entry is neither listed nor found. The store is rewritten,
        // so the frames after it move down one id.
        svc.delete(f.frame_id).await.unwrap();
        assert!(svc.find_frame_by_id_tag("id-1").await.unwrap().is_none());
        let rest = svc.list_frames(0, 10).await.unwrap();
        let texts: Vec<_> = rest.iter().map(|x| x.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "entry about delta",
                "entry about charlie",
                "entry about alpha"
            ]
        );
        let ids: Vec<_> = rest.iter().map(|x| x.frame_id).collect();
        assert_eq!(ids, [2, 1, 0]);
        // Title, tags and timestamp survive the rewrite.
        let c = svc.find_frame_by_id_tag("id-2").await.unwrap().unwrap();
        assert_eq!(c.title.as_deref(), Some("Title charlie"));
        assert!(c.tags.contains(&("scope".to_string(), "user".to_string())));
    }

    #[tokio::test]
    async fn test_remember_and_search_within_session() {
        let _guard = SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let svc = MemoryService::open_or_create(dir.path()).await.unwrap();

        svc.remember(
            "The user's favorite color is blue",
            Some("Favorite color"),
            &[],
        )
        .await
        .unwrap();

        let hits = svc.search("favorite color", None).await.unwrap();
        assert!(!hits.is_empty(), "Should find the stored memory");
        assert!(
            hits[0].text.contains("blue"),
            "Hit text should contain 'blue', got: {}",
            hits[0].text
        );
    }

    /// BM25 lexical search requires word overlap — "fruits" won't find "bananas".
    /// This test documents that limitation: without the `vec` feature (vector
    /// similarity search), only keyword matches work.
    #[tokio::test]
    async fn test_lex_only_requires_keyword_overlap() {
        let _guard = SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let svc = MemoryService::open_or_create(dir.path()).await.unwrap();

        svc.remember("I like bananas", None, &[]).await.unwrap();

        // Exact keyword match → should find it
        let hits = svc.search("bananas", None).await.unwrap();
        assert!(!hits.is_empty(), "Exact keyword 'bananas' should match");

        // Partial keyword match → should find it (the word "like" appears)
        let hits = svc.search("like", None).await.unwrap();
        assert!(!hits.is_empty(), "Keyword 'like' should match");

        // Semantic query with no word overlap → BM25 cannot match
        let hits = svc.search("fruits", None).await.unwrap();
        assert!(
            hits.is_empty(),
            "BM25 cannot match 'fruits' to 'bananas' — needs vec feature for semantic search"
        );
    }

    /// A structurally valid PDF whose Catalog holds an array nested `depth`
    /// levels deep. lopdf 0.39 parses nested arrays with unbounded recursion
    /// (RUSTSEC-2026-0187), so handing this to `lopdf::Document::load_mem`
    /// overflows the stack and aborts the process. The xref offsets are
    /// computed so lopdf gets past its early structural checks and recurses.
    fn crafted_nested_array_pdf(depth: usize) -> String {
        let nested = format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        let mut pdf = String::from("%PDF-1.4\n");
        let catalog_offset = pdf.len();
        pdf.push_str(&format!(
            "1 0 obj\n<< /Type /Catalog /Pages 2 0 R /X {nested} >>\nendobj\n"
        ));
        let pages_offset = pdf.len();
        pdf.push_str("2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n");
        let xref_offset = pdf.len();
        pdf.push_str(&format!(
            "xref\n0 3\n0000000000 65535 f \n{catalog_offset:010} 00000 n \n\
             {pages_offset:010} 00000 n \ntrailer\n<< /Size 3 /Root 1 0 R >>\n\
             startxref\n{xref_offset}\n%%EOF\n"
        ));
        pdf
    }

    /// AGE-1080: `remember` takes model-supplied text. Text that happens to be
    /// a PDF must be stored as text, never handed to memvid's extractor (which
    /// routes `%PDF` bytes to lopdf). If the extractor is reachable again this
    /// test does not fail politely: lopdf overflows the stack and the test
    /// process aborts with SIGABRT.
    #[tokio::test]
    async fn test_remember_crafted_pdf_does_not_reach_pdf_parser() {
        let _guard = SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let svc = MemoryService::open_or_create(dir.path()).await.unwrap();

        let pdf = crafted_nested_array_pdf(1_000);
        assert!(pdf.starts_with("%PDF"));

        svc.remember(&pdf, Some("crafted pdf"), &[]).await.unwrap();

        // Stored verbatim as text and still findable by a word it contains.
        let hits = svc.search("Catalog", None).await.unwrap();
        assert!(!hits.is_empty(), "the PDF-shaped text should be stored");
        assert!(hits[0].text.starts_with("%PDF"), "got: {}", hits[0].text);
    }

    /// Both remember paths (`handle_remember` and
    /// `handle_remember_with_embedding`) build their options here. memvid runs
    /// its extractor when `need_search_text || need_metadata || auto_tag`, so
    /// all three must be off: `auto_tag(false)` alone is not enough.
    #[test]
    fn test_remember_put_options_keep_memvid_extractor_off() {
        let opts = remember_put_options("%PDF-1.4", Some("t"), &[]);
        assert!(!opts.auto_tag, "auto_tag would run the extractor");
        assert!(
            opts.metadata.is_some(),
            "missing metadata would run the extractor"
        );
        assert_eq!(opts.search_text.as_deref(), Some("%PDF-1.4"));
    }

    #[tokio::test]
    async fn test_memory_persists_across_reopen() {
        let _guard = SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();

        // Session 1: store a memory
        {
            let svc = MemoryService::open_or_create(dir.path()).await.unwrap();
            svc.remember(
                "The project uses PostgreSQL for the database",
                Some("Database choice"),
                &[("project", "chatty")],
            )
            .await
            .unwrap();
        }
        // MemoryService is dropped here, simulating app shutdown

        // Verify the .mv2 file exists on disk
        let mv2_path = dir.path().join("memory.mv2");
        assert!(
            mv2_path.exists(),
            "memory.mv2 should exist after remember+commit"
        );

        // Session 2: reopen and search
        {
            let svc = MemoryService::open_or_create(dir.path()).await.unwrap();
            let hits = svc.search("database", None).await.unwrap();
            assert!(
                !hits.is_empty(),
                "Should find memory from previous session, but got 0 results"
            );
            assert!(
                hits[0].text.contains("PostgreSQL"),
                "Hit should contain 'PostgreSQL', got: {}",
                hits[0].text
            );
        }
    }

    /// Spawns short-lived subprocesses on another thread until dropped, waiting
    /// `pause` between them, so forks keep landing inside memvid's commits
    /// (AGE-1637). Each child holds a copy of every open descriptor, tantivy's
    /// writer lock file included, until it execs.
    #[cfg(unix)]
    struct ForkStorm {
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    #[cfg(unix)]
    impl ForkStorm {
        fn start(pause: std::time::Duration) -> Self {
            use std::sync::atomic::Ordering;
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let flag = stop.clone();
            let thread = std::thread::spawn(move || {
                while !flag.load(Ordering::Relaxed) {
                    std::process::Command::new("true")
                        .status()
                        .expect("spawn `true`");
                    std::thread::sleep(pause);
                }
            });
            Self {
                stop,
                thread: Some(thread),
            }
        }
    }

    #[cfg(unix)]
    impl Drop for ForkStorm {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(thread) = self.thread.take() {
                thread.join().expect("fork storm thread panicked");
            }
        }
    }

    /// Frames whose payload is exactly `content`.
    fn frames_with_payload(memvid: &mut Memvid, content: &str) -> usize {
        (0..memvid.frame_count() as u64)
            .filter(|&id| {
                memvid
                    .frame_canonical_payload(id)
                    .is_ok_and(|p| p == content.as_bytes())
            })
            .count()
    }

    /// Open tantivy writer-lock descriptors of this process and their files.
    #[cfg(target_os = "linux")]
    fn writer_lock_fds() -> Vec<(i32, PathBuf)> {
        let Ok(entries) = std::fs::read_dir("/proc/self/fd") else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter_map(|entry| {
                let fd = entry.file_name().to_str()?.parse::<i32>().ok()?;
                let target = std::fs::read_link(entry.path()).ok()?;
                target
                    .ends_with(".tantivy-writer.lock")
                    .then_some((fd, target))
            })
            .collect()
    }

    /// Plays the forked child of AGE-1637 on another thread until dropped: once
    /// a tantivy writer lock file has been open for `delay`, it holds a
    /// duplicate of its descriptor until memvid has closed every other one. A
    /// duplicate shares the `flock`, so every writer memvid re-creates on that
    /// engine in the meantime fails with `LockBusy`.
    #[cfg(target_os = "linux")]
    struct LockSnatcher {
        delay: std::sync::Arc<std::sync::atomic::AtomicU64>,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    #[cfg(target_os = "linux")]
    impl LockSnatcher {
        fn start() -> Self {
            use std::collections::HashMap;
            use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};
            use std::sync::atomic::Ordering;
            use std::time::{Duration, Instant};

            let delay = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (delay_us, flag) = (delay.clone(), stop.clone());
            let thread = std::thread::spawn(move || {
                let mut first_seen: HashMap<PathBuf, Instant> = HashMap::new();
                let mut held: HashMap<PathBuf, OwnedFd> = HashMap::new();
                while !flag.load(Ordering::Relaxed) {
                    let ours: Vec<i32> = held.values().map(|fd| fd.as_raw_fd()).collect();
                    let open: Vec<(i32, PathBuf)> = writer_lock_fds()
                        .into_iter()
                        .filter(|(fd, _)| !ours.contains(fd))
                        .collect();
                    let wait = Duration::from_micros(delay_us.load(Ordering::Relaxed));
                    for (fd, lock) in &open {
                        let seen = *first_seen.entry(lock.clone()).or_insert_with(Instant::now);
                        if seen.elapsed() >= wait && !held.contains_key(lock) {
                            // SAFETY: only borrowed for the `dup`; a descriptor
                            // closed since the listing makes it fail or copy
                            // another file, which is closed again right away
                            // because no other descriptor names its path.
                            if let Ok(dup) =
                                unsafe { BorrowedFd::borrow_raw(*fd) }.try_clone_to_owned()
                            {
                                held.insert(lock.clone(), dup);
                            }
                        }
                    }
                    held.retain(|lock, _| open.iter().any(|(_, l)| l == lock));
                    std::thread::sleep(Duration::from_micros(100));
                }
            });
            Self {
                delay,
                stop,
                thread: Some(thread),
            }
        }

        fn set_delay(&self, delay: std::time::Duration) {
            self.delay.store(
                delay.as_micros() as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for LockSnatcher {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(thread) = self.thread.take() {
                thread.join().expect("lock snatcher thread panicked");
            }
        }
    }

    /// A handle whose tantivy engine lost its writer stays unable to write
    /// after the lock holder is gone; `write_with_recovery` reopens it, stores
    /// the memory exactly once, keeps the writes that failed while stuck, and
    /// leaves a handle that writes again (AGE-1637).
    ///
    /// memvid builds a new tantivy engine, with a new lock file, inside every
    /// commit, and the stuck state comes from losing the lock at the last of
    /// that commit's writer re-creations, so it cannot be staged from outside.
    /// The setup writes while `LockSnatcher` takes each new lock after a delay
    /// it bisects towards that last re-creation, until memvid reports the
    /// writer missing; from there on every step is deterministic.
    #[cfg(target_os = "linux")]
    #[test]
    fn test_write_recovers_after_index_writer_is_lost() {
        let _guard = SERIAL.blocking_lock();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory.mv2");
        let mut memvid = init_memvid(&path, &mut Vec::new()).unwrap();

        // Writes one memory; reports whether it was stored and whether it left
        // the handle stuck. Any other failure must be the lock race (forks of
        // tests running alongside cause it too).
        let write_and_check = |memvid: &mut Memvid| {
            let result = handle_remember(memvid, "written under contention", None, &[]);
            if let Err(e) = &result {
                assert!(is_writer_lock_race(e), "unexpected error: {e:#}");
            }
            let stuck = result
                .as_ref()
                .is_err_and(|e| format!("{e:#}").contains("index writer unavailable"));
            (result.is_ok(), stuck)
        };

        // How long one commit takes here, so the snatcher's delay can sweep it.
        let started = std::time::Instant::now();
        let (_, mut stuck) = write_and_check(&mut memvid);
        let mut commit = started.elapsed();

        // Bisect the delay: a commit that still fails took the lock too early
        // (before the engine's last writer re-creation), one that succeeds too
        // late.
        let snatcher = LockSnatcher::start();
        let (mut early, mut late) = (std::time::Duration::ZERO, commit * 2);
        // Bounded in time too, so a slow runner gives up (and skips) quickly.
        let staging_deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        for _ in 0..150 {
            if stuck || std::time::Instant::now() > staging_deadline {
                break;
            }
            let delay = (early + late) / 2;
            snatcher.set_delay(delay);
            let started = std::time::Instant::now();
            let (stored, now_stuck) = write_and_check(&mut memvid);
            stuck = now_stuck;
            if stored {
                late = delay;
                // Commits slow down as failed writes pile up in the WAL.
                commit = started.elapsed();
            } else {
                early = delay;
            }
            if late.saturating_sub(early) < commit / 50 {
                // Timing drifted out of the window; start over.
                (early, late) = (std::time::Duration::ZERO, commit * 2);
            }
        }
        drop(snatcher);
        if !stuck {
            // Staging depends on timing; test_remember_survives_concurrent_forks
            // still guards the property on every run.
            eprintln!("skipped: could not stage the stuck index-writer state on this machine");
            return;
        }

        // Nothing holds the lock any more, and the handle still cannot write.
        let err = handle_remember(&mut memvid, "written while stuck", None, &[]).unwrap_err();
        assert!(
            format!("{err:#}").contains("index writer unavailable"),
            "got: {err:#}"
        );

        let content = "The deploy key lives in the vault";
        let (store, result) = write_with_recovery(memvid, &path, content, |m| {
            handle_remember(m, content, None, &[])
        });
        result.unwrap();
        let mut memvid = store.expect("store reopened");
        assert_eq!(frames_with_payload(&mut memvid, content), 1);
        // The write that failed while stuck was in the WAL and is kept.
        assert_eq!(frames_with_payload(&mut memvid, "written while stuck"), 1);

        let after = "written after recovery";
        let (store, result) = write_with_recovery(memvid, &path, after, |m| {
            handle_remember(m, after, None, &[])
        });
        result.unwrap();
        let mut memvid = store.expect("store still open");
        assert_eq!(frames_with_payload(&mut memvid, after), 1);
        let hits = handle_search(&mut memvid, "vault", 5).unwrap();
        assert!(
            hits.iter().any(|h| h.text.contains(content)),
            "recovered memory is searchable: {hits:?}"
        );
    }

    /// Every `remember` succeeds, exactly once, while another thread keeps
    /// forking subprocesses (AGE-1637).
    #[cfg(unix)]
    #[tokio::test]
    async fn test_remember_survives_concurrent_forks() {
        const WRITES: usize = 6;
        let _guard = SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let svc = MemoryService::open_or_create(dir.path()).await.unwrap();

        let storm = ForkStorm::start(std::time::Duration::from_millis(5));
        for i in 0..WRITES {
            svc.remember(&format!("stress fact marker{i}"), None, &[])
                .await
                .unwrap_or_else(|e| panic!("write {i} failed: {e:#}"));
        }
        drop(storm);

        assert_eq!(svc.stats().await.unwrap().entry_count, WRITES);
    }

    /// Time one delete in a store of 10 000 entries (AGE-2307):
    /// `cargo test -p chatty-core --lib memory -- --ignored delete_time --nocapture`
    #[tokio::test]
    #[ignore = "slow: builds a 10 000 entry store"]
    async fn delete_time_with_10000_entries() {
        let _guard = SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let t0 = std::time::Instant::now();
        {
            // No lex index while filling (each put would index at once, far
            // too slow); opening the store builds it from the frames.
            let mut m = Memvid::create(dir.path().join("memory.mv2")).unwrap();
            m.begin_batch(PutManyOpts {
                skip_sync: true,
                wal_pre_size_bytes: 10_000 * 2048,
                ..PutManyOpts::default()
            })
            .unwrap();
            for i in 0..10_000 {
                let text = format!("entry number {i} about topic{}", i % 50);
                let tags = vec![(ID_TAG.to_string(), format!("id-{i}"))];
                let mut opts = remember_put_options(&text, Some(&format!("Title {i}")), &tags);
                opts.extract_triplets = false;
                m.put_bytes_with_options(text.as_bytes(), opts).unwrap();
                if i % 1000 == 0 {
                    println!("delete_time: put {i} at {:?}", t0.elapsed());
                }
            }
            m.end_batch().unwrap();
            m.commit().unwrap();
            println!("delete_time: built in {:?}", t0.elapsed());
        }
        let svc = MemoryService::open_or_create(dir.path()).await.unwrap();
        assert_eq!(svc.stats().await.unwrap().entry_count, 10_000);

        let start = std::time::Instant::now();
        svc.delete(5_000).await.unwrap();
        let took = start.elapsed();
        println!("delete_time: one delete among 10000 entries took {took:?}");

        assert_eq!(svc.stats().await.unwrap().entry_count, 9_999);
        assert!(svc.find_frame_by_id_tag("id-5000").await.unwrap().is_none());
        assert!(svc.find_frame_by_id_tag("id-9999").await.unwrap().is_some());
    }
}
