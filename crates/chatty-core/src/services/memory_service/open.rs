use super::*;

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
pub(super) fn write_with_recovery(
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
pub(super) fn retry_on_writer_lock_race<T>(
    path: &Path,
    mut op: impl FnMut() -> Result<T>,
) -> Result<T> {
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
pub(super) fn is_writer_lock_race(err: &anyhow::Error) -> bool {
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
pub(super) struct MemoryClaim {
    _file: std::fs::File,
}

/// Take the claim on `path`, or fail with `MemoryOpenError::InUse`. Never
/// waits long: a holder that is only just closing gets one second to let go,
/// so the whole check stays well under 2 seconds. It runs before anything
/// reads, copies or opens the memory file.
#[cfg(feature = "memory")]
pub(super) fn claim_memory_file(path: &Path) -> Result<MemoryClaim> {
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
pub(super) fn open_memvid(path: &Path) -> Result<Memvid> {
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
pub(super) fn init_memvid(path: &Path, notices: &mut Vec<String>) -> Result<Memvid> {
    init_memvid_with(path, notices, probe_search)
}

/// `init_memvid` with the health check as a parameter, so tests can inject a
/// probe error that cannot be produced from file bytes.
#[cfg(feature = "memory")]
pub(super) fn init_memvid_with(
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
