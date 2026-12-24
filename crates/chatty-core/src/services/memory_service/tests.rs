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
                        if let Ok(dup) = unsafe { BorrowedFd::borrow_raw(*fd) }.try_clone_to_owned()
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

/// AGE-3598: a delete with a stale frame id must not remove another entry.
#[tokio::test]
async fn test_delete_checked_rejects_stale_id() {
    let _guard = SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let svc = MemoryService::open_or_create(dir.path()).await.unwrap();
    for t in ["alpha entry", "bravo entry", "charlie entry"] {
        svc.remember(t, None, &[]).await.unwrap();
    }
    let listed = svc.list_frames(0, 10).await.unwrap();
    let find = |frames: &[MemoryFrame], word: &str| {
        frames
            .iter()
            .find(|f| f.text.contains(word))
            .unwrap()
            .clone()
    };
    let a = find(&listed, "alpha");
    let b = find(&listed, "bravo");
    svc.delete_checked(a.frame_id, &a.text).await.unwrap();
    let err = svc.delete_checked(b.frame_id, &b.text).await.unwrap_err();
    assert!(err.to_string().contains("Memory changed"), "{err}");
    let now = svc.list_frames(0, 10).await.unwrap();
    assert_eq!(now.len(), 2);
    assert!(now.iter().any(|f| f.text.contains("charlie")));
    let b_new = find(&now, "bravo");
    svc.delete_checked(b_new.frame_id, &b_new.text)
        .await
        .unwrap();
    let rest = svc.list_frames(0, 10).await.unwrap();
    assert_eq!(rest.len(), 1);
    assert!(rest[0].text.contains("charlie"));
}

#[tokio::test]
async fn test_delete_checked_rejects_empty_text_and_missing_frame() {
    let _guard = SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let svc = MemoryService::open_or_create(dir.path()).await.unwrap();
    svc.remember("only entry", None, &[]).await.unwrap();
    let f = svc.list_frames(0, 10).await.unwrap().remove(0);
    for empty in ["", "  …. "] {
        assert!(svc.delete_checked(f.frame_id, empty).await.is_err());
    }
    assert!(svc.delete_checked(9_999, "only entry").await.is_err());
    assert_eq!(svc.list_frames(0, 10).await.unwrap().len(), 1);
    // A truncated display text ("only…") still matches.
    svc.delete_checked(f.frame_id, "only…").await.unwrap();
    assert!(svc.list_frames(0, 10).await.unwrap().is_empty());
}
