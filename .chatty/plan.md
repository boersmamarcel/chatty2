# AGE-2308 plan

## Acceptance criteria
- init_memvid no longer decides on a message substring; it matches the memvid error type.
- Only "lexical index not enabled" (enable_lex, keep file) and "lexical index corrupt" (move aside to memory.mv2.corrupt-<unix secs>, new empty file, notice) change anything. Any other probe error is returned, file untouched.
- `MemoryService::startup_notices()` returns notices from opening (stored in the struct).
- A second open of a held memory.mv2 fails within 2 s with `MemoryOpenError::InUse { path }`, without touching the file or its .open-backup copy; the first holder keeps working.
- Tests (a)-(d) in memory_service.rs; memory tests pass 20x with 8 threads.
- docs/agent-memory.md: "A damaged memory file", "Two programs, one memory file".

## Steps
1. [ ] Write plan and progress files
2. [ ] Typed probe classification, corrupt move-aside, notices, startup_notices
3. [ ] Non-blocking in-use check before open/backup copy, MemoryOpenError::InUse
4. [ ] Tests (a)-(d)
5. [ ] Docs
6. [ ] fmt, clippy, 20x run
