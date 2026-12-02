# AGE-2307 plan: real deletion for the .mv2 memory store

## Acceptance criteria
- After delete or purge, no file in the store directory holds the deleted text or title.
- Remaining entries keep id, text, title, tags, provenance, embedding; found by search and list before and after reopen.
- Unknown id still gives NotFound; a failed rewrite keeps the old file and the store usable.
- remember / search_memory tool schemas unchanged; only the allowed files change.

## Steps
1. [x] Rewrite-based delete and purge in memory_service.rs (build new .mv2, flush, rename; legacy ids upgraded) - commit: see git log "AGE-2307"
2. [x] Conformance checks (ids, text, tags, provenance survive delete and reopen) - same commit
3. [x] Byte-level, embedding, failure, legacy tests; ignored delete_time test - same commit
4. [x] docs/agent-memory.md "Deleting" part - same commit
5. [x] clippy, fmt, mcp-only check clean; delete_time run once: 208.6 s for one delete among 10000 entries
- Fix round 1 (AGE-2307): [x] delete by entry id in one thread command, [x] restore_vec on failure path, [x] docs reworded
