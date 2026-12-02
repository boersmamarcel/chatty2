# AGE-2305: MemoryStore trait with an .mv2 backend and a conformance suite

Only these files may change: crates/chatty-core/src/memory/{mod.rs,mv2.rs,conformance.rs},
crates/chatty-core/src/services/memory_service.rs, crates/chatty-core/src/lib.rs,
docs/agent-memory.md (one new section "The MemoryStore trait"), plus .chatty/plan.md and .chatty/progress.md.

## Acceptance criteria

- AC1: MemoryStore has exactly remember/search/list/delete/purge/export with the given signatures.
- AC2: conformance::run is one public fn and passes on Mv2MemoryStore.
- AC3: The old-entry test passes (scope=User, author="unknown", id legacy-<n>, found by search).
- AC4: `cargo check -p chatty-core --no-default-features --features mcp` compiles.
- AC5: No Cargo.toml change and no other file changed.
- AC6: The tool schemas are unchanged.

## Steps

1. [x] lib.rs `pub mod memory;` (not feature-gated) plus memory/mod.rs types and trait. (commit: "AGE-2305: add MemoryStore trait and types")
2. [x] MemoryService commands for the backend (list with offset, read a frame's tags, find a frame by id tag). Keep existing public methods unchanged. Check in a test which memvid field `tag()` fills (Frame.tags vs extra_metadata); do not guess. (commit: "AGE-2305: MemoryService commands for the MemoryStore backend")
3. [x] memory/mv2.rs Mv2MemoryStore (#[cfg(feature="memory")]), including legacy entries (id `legacy-<frame id>`, scope User, author "unknown", tainted false, created_at from the frame timestamp; delete accepts that id). (commit: "AGE-2305: Mv2MemoryStore backend")
4. [x] memory/conformance.rs `pub async fn run<S: MemoryStore>(make: impl Fn() -> S)` behind #[cfg(any(test, feature="test-support"))]. Checks: remember then search finds entry with text, title, tags, provenance intact; two remembers give different ids; list Page{offset:1,limit:2} over 4 entries returns entries 2 and 3 newest first; delete removes from search, list and export and the others keep ids; delete of unknown id returns NotFound; purge leaves list and export empty; export returns exactly the live entries. Searches use whole words that appear in the text only. (commit: "AGE-2305: memory conformance suite")
5. [x] Tests in mv2.rs: conformance::run over a tempdir, and a legacy entry written through the old MemoryService::remember and read through the trait. (commit: "AGE-2305: Mv2MemoryStore conformance and legacy tests")
6. [x] docs/agent-memory.md section "The MemoryStore trait" (list the six methods). (commit: "AGE-2305: document the MemoryStore trait")
7. [ ] Run the checks.
