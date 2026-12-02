# AGE-2509 progress

## 2026-12-03
- merge_search_results is now reciprocal rank fusion; mv2.rs call unchanged (same signature).
- Tests added; docs paragraph updated.
- Mutations: (a) raw-score sort -> case 1 test fails; (b) 60.0 -> 0.0 -> score test fails; (c) no keyword tie-break -> case 1 test fails. All restored.
