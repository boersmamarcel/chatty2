## 2026-11-30 — step 1: trait and types

- Read `services/memory_service.rs` (a dedicated memory thread behind an mpsc
  channel; frame ids are the entry ids; `list_memories("")` lists newest
  first, `clear` replaces the file, `delete` takes a frame id), the
  `RepositoryRegistry` in `lib.rs` (`Arc<dyn Trait>` fields) and
  `repositories/store_conformance.rs` (one public generic fn per trait, behind
  `any(test, feature = "test-support")`).
- Added `crates/chatty-core/src/memory/mod.rs`: `MemoryStore` (six async
  methods, object safe), `Scope`, `Provenance`, `MemoryId`, `NewMemory`,
  `MemoryEntry`, `MemoryHit`, `Page`. Serde defaults make a record without
  provenance read as scope=user, author="unknown".
- Declared `pub mod memory;` in `lib.rs`, not feature-gated (memory_service is
  not either; only its memvid code is).
- Checks: `cargo check -p chatty-core` and `--no-default-features`: see the
  commit's report.
