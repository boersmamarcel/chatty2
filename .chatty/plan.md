# AGE-1667 · Memory tools and agent factory take any MemoryStore

## Acceptance criteria
- Remember, search_memory and save_skill compile and are built from `Arc<dyn MemoryStore>` in a build without the `memory` feature (`cargo check -p chatty-core --lib --tests --no-default-features --features mcp,test-support` passes).
- With only `memory_service` set, an agent has the same three tools as before and they store/find entries (wrapped in `Mv2MemoryStore`).
- Golden test of the `remember` and `search_memory` parameter schemas: JSON equals a literal copied from main BEFORE the change.
- `author` and `source_conversation` are stored on entries written by `remember`.
- `preamble_builder.rs` is NOT in the diff; no file outside chatty-core and docs/agent-memory.md (plus .chatty) is in the diff.

## Steps
1. [x] Tools take `Arc<dyn MemoryStore>` (Change 1-5) — commit: see progress.md
2. [x] `AgentBuildContext.memory_store` + `with_memory_store` + factory selection (6-8) — commit: see progress.md
3. [x] `InMemoryStore` (test/test-support) + conformance test + tests (9-10) — commit: see progress.md
4. [x] docs/agent-memory.md, final checks (fix round 1 done)
