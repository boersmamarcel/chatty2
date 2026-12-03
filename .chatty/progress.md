- Found: Memvid::open retries its lock 200x50ms (~10 s) then fails with MemvidError::Lock, so it does not hang but breaks the 2 s bound.
- Found: memvid replaces memory.mv2 on every commit (new inode), so its lock on the data file is lost after the first write. The in-use check uses an exclusive lock on memory.mv2.open-lock held by the memory thread (1 s grace, then MemoryOpenError::InUse).
- Found: memvid has no "lex index corrupt" error; classified Tantivy errors (not lock-busy) as corrupt, LexNotEnabled as not enabled, rest as other. Corrupt path is tested through a probe seam (init_memvid_with).
- Tests (a)-(d) added and pass. 20 runs of the memory tests with 8 threads: 19/20 clean; the one failure is memory::mv2::tests::delete_leaves_no_bytes_of_the_entry, which also fails 2 of 5 runs on the code before this change.

---


## Run 2: steps 1 and 2 (reproduce, find the cause)
- Binary: target/debug/deps/chatty_core-019b14ace4b89144 (cargo test -p chatty-core --lib --no-run).
- Alone, 100 runs of memory::mv2::tests::delete_leaves_no_bytes_of_the_entry: 2 failed (2%), runs 16 and 19.
- `memory:: --test-threads=8`, 100 runs: NOT finished at commit time (about 18 done, 0 failures so far). Final count: /tmp/all.res.
- What search returned (debug print of the previous run, removed in this commit): in both failing runs the zebra query `zebra-quartz-7731-text` matched (total=1) before the delete. After delete, `list` had 2 entries, but the first search "otters" gave total=0 hits=[], and repeating it gave 0 again. "falcons", "second", "entry" (2 hits) and "entry about otters" (frame 0) all matched. The failure is the same file and the same handle each time, so it is not timing.
- Ruled out: (b) the hyphen query matched in the failing runs; (c) open_service is the same in passing runs, and the pre-delete search worked. (a) as written (reader not reloaded after remember) is also out: remember commits, and the failing search comes after the rewritten file was reopened.
- Cause (not fully proven, no instrumentation inside memvid-core): the failing search is the first one on the file `rewrite_store` built (batch put with extract_triplets=false, then commit, rename, reopen). The new file's lexical index for the first entry does not answer the single term "otters" even though its other terms and a multi-term query find it. memvid-core 2.0.139 search (memvid/search/tantivy.rs) falls back to the embedded lex index only when tantivy returns no hits, and runs a sketch pre-filter (memvid/search/mod.rs) first. The nondeterminism is in how the rewritten file's tantivy index is built or snapshotted, not in the query.
- Proposed fix: in build_rewrite (services/memory_service.rs), build the new file with plain puts and a commit instead of the begin_batch/end_batch path (or call a lex rebuild before the final commit), then check the 200-iteration regression test. Next run should first confirm by printing, after reopen, the tantivy hit count vs the sketch candidate filter for "otters" (set no_sketch: true in the probe).

## Run 3: step B (cause confirmed)
- Freed disk first (rm target/debug/incremental, stale chatty_core test binaries and .o files): 416M -> 6.8G free. CARGO_INCREMENTAL=0.
- Temporary probe in handle_search (not committed): per search, ran the query with and without `no_sketch`, and printed `find_sketch_candidates`.
- 60 runs of delete_leaves_no_bytes_of_the_entry: failures printed
  `q="otters" with_sketch=0 no_sketch=1 cands=[(1, 32)] frames=2 sketches=2` and `cands=[(1, 29)]`.
  So the sketch pre-filter returned only frame 1 (the falcons entry, hamming 29-32 of 64) and not frame 0 (the otters entry), and the search without the sketch finds it.
- Cause: memvid-core search first narrows the candidates with the sketch track (a 64-bit simhash, hamming threshold 32, which is close to chance level for a one-word query), and when that set is non-empty it limits tantivy to it, so a true match left out of the set gives 0 hits. The sketch of an entry differs from process to process (its term counting uses a std HashMap with a random seed), which is why the same file passes or fails by run.
- Not caused by the rewrite itself: any store-then-search can hit it, the delete test only has 2-3 tiny entries so a wrong candidate set is likely.
- Fix (next commit): make_search_request sets `no_sketch: true` in services/memory_service.rs.
