## 2026-12-02 step 1
- Added `pub mod memory;` to lib.rs (not feature-gated) and memory/mod.rs with the types, MemoryError and the object-safe MemoryStore trait.
- mv2.rs and conformance.rs are one-line placeholders so the module declarations compile.
- `cargo check -p chatty-core --no-default-features --features mcp` and `cargo check -p chatty-core` both pass.

## 2026-12-02 step 2
- memory_service.rs: new commands ListFrames, ReadFrame, FindByTag with public `list_frames(offset, limit)` (live frames, newest first), `read_frame(id)`, `find_frame_by_tag(key, value)`, `find_frame_by_id_tag(id)` (tag `chatty.id`, const `ID_TAG`), and the `MemoryFrame` struct (frame_id, timestamp, title, text, tags). Deleted frames are skipped. Existing methods unchanged.
- memvid `PutOptions::tag(key, value)` fills `extra_metadata[key] = value` AND pushes only the key into `tags`. So key/value pairs are read from `Frame.extra_metadata` (test `tag_fills_extra_metadata`).
- `search_text` and `frame_text_by_id` return memvid's decorated index text (title, tags, metadata appended), so `read_frame` takes the text from `frame_canonical_payload` (the original text), with search_text only as fallback for an empty payload.
- `cargo test -p chatty-core --lib memory_service` (9 pass) and `cargo check -p chatty-core --no-default-features --features mcp` pass.

## 2026-12-02 step 3
- memory/mv2.rs: `Mv2MemoryStore` (wraps a `MemoryService`, `new(service)`) implements `MemoryStore`. Provenance is stored as `chatty.*` frame tags (id, scope, source_conversation, author, tainted, created_at) next to the caller's tags; caller keys starting with `chatty.` are dropped on write and stripped on read.
- search = lexical, plus `search_vec` merged with `merge_search_results` when an embedding is given; hits are mapped through `read_frame` to full entries. list/export use `list_frames` (export reversed: oldest first). delete finds the frame by `chatty.id` or `legacy-<frame id>` and calls `MemoryService::delete` (delete_frame + commit); unknown id gives `NotFound`. purge = `clear`.
- No new MemoryService command was needed: `remember_with_embedding` already takes tags. memory_service.rs unchanged in this step.
- mod.rs: `export` doc now says oldest first (as the task states); `cargo fmt -p chatty-core` run.
- `cargo check -p chatty-core` and `cargo check -p chatty-core --no-default-features --features mcp` pass.

## 2026-12-02 steps 4-6
- memory/conformance.rs: `pub async fn run<S: MemoryStore>(make: impl Fn() -> S)` (test / `test-support`), seven checks, whole-word searches only.
- mv2.rs tests: conformance over a fresh tempdir per `make` call (service opened on a helper thread because `make` is sync), and a legacy-entry test (scope User, author unknown, not tainted, id `legacy-<n>`, found by search, delete accepts it).
- docs/agent-memory.md: new section "The MemoryStore trait".
- `cargo test -p chatty-core --lib memory` (33 pass), `cargo check -p chatty-core --no-default-features --features mcp` and `cargo fmt --check` pass.

## 2026-12-02 step 7 (fix round 1)
- Failed: `cargo clippy -p chatty-core --all-targets -- -D warnings` flagged clippy::needless-borrows-for-generic-args in the test I added in step 2 (memory_service.rs: `Memvid::create(&dir.path().join("t.mv2"))`). The `&` borrows a temporary PathBuf that already satisfies the generic bound.
- Fix: dropped the `&`. Clippy (-D warnings, --all-targets) clean, `cargo fmt --check` clean, `cargo test -p chatty-core --lib memory` 33 pass.
