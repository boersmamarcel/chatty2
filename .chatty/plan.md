# AGE-2509 · Hybrid memory search ranks by reciprocal rank fusion

## Acceptance criteria
- Five tests pass with exactly these orders: keyword [A,B,C] + vector [C,D,A] limit 3 -> [A,C,B]; keyword [A,B] + vector [B,C] -> [B,A,C]; fused score of B = 1/62 + 1/61 (1e-6); empty vector list -> keyword list untouched; limit 1 -> [A].
- No raw keyword score is compared with a raw vector score in `merge_search_results`.
- Keyword-only search unchanged (same hits, order, scores).
- `search_memory` parameter schema and output field names unchanged.
- Only search_memory_tool.rs, docs/agent-memory.md and .chatty change; `build_memory_context_block` not wired.

## Steps
1. [x] Rewrite `merge_search_results` as RRF (k=60, 1-based ranks, 200-char/frame_id identity, tie-breaks, fused score)
2. [x] Tests for the five cases (plus frame_id identity)
3. [x] docs/agent-memory.md hybrid search paragraph
4. [x] Mutation checks (raw-score sort, k=0, no keyword tie-break) all fail the tests; restored
5. [x] fmt, clippy, memory tests
