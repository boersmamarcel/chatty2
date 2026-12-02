# AGE-2512: fix flaky memory::mv2::tests::delete_leaves_no_bytes_of_the_entry

## Acceptance criteria
- 100-run loop passes 100/100, alone and with --test-threads=8. Report the failure rate before the fix.
- Cause named in two sentences (for the PR description).
- Regression test: store an entry and search for it at once, 200 times in one test, whole-word queries. Report failure rate on old code.
- No sleep or retry loop added to the store.
- Only change: crates/chatty-core/src/memory/mv2.rs, services/memory_service.rs (only if the cause is there), docs/agent-memory.md (one sentence, only if visible behaviour changes), .chatty files. Public signatures, MemoryStore trait, tool schemas, conformance cases unchanged.

## Steps
1. [~] Reproduce: build the test binary once, 100-run loops alone and with --test-threads=8, record failure counts. (single loop done: 2/100 failed; the --test-threads=8 loop was still running at commit, result in /tmp/all.res)
2. [x] Find the cause: print what search returns on a failing run.
2b. [x] Confirm the cause with temporary instrumentation (run 3, below).
3. [x] Fix the cause (no sleep, no retry in the store).
4. [~] Add the 200-iteration regression test (code [x]); run it 10x on old code (pending).
5. [ ] Checks: memory tests, 100-run loops, cargo check --no-default-features --features mcp, clippy, fmt.
