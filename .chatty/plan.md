# AGE-2305 — Memory M1-A: MemoryStore trait, provenance, conformance suite

## Acceptance criteria

- `MemoryStore` has six methods: remember, search, list, delete, purge, export.
- The shared conformance suite (`memory/conformance.rs`, one public function)
  passes on the `.mv2` backend.
- A test shows an old entry without provenance still loads and searches
  (scope=user, author=unknown).
- Tool JSON schemas of `remember` and `search_memory` are unchanged
  (`append_only_prefix.rs` untouched).
- Touches only chatty-core memory code and its tests; no UI, no hive, no new
  dependency; `cargo check -p chatty-core --no-default-features` compiles;
  no change to recall ranking or delete behaviour.

## Steps

Legend: [ ] todo, [~] in progress, [x] done (with commit subject).

1. [x] Read memory_service.rs, RepositoryRegistry, store_conformance.rs; add
   `memory/mod.rs` (trait + types, serde defaults for old entries); declare the
   module; cargo check both feature configs.
   Commit: "memory: MemoryStore trait and provenance types (AGE-2305 1/4)"
2. [ ] Implement `MemoryStore` for the `.mv2` backend; provenance stored and
   defaulted on read.
3. [ ] `memory/conformance.rs` suite function + test calling it on `.mv2`; test
   for an old entry without provenance.
4. [ ] Final full checks (`make test-fast`, `make ci`) and mutation check:
   list ignores paging limit -> conformance test fails; remove author default
   -> old-entry test fails; restore each.
