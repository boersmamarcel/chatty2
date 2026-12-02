## 2026-12-02 step 1
- Added `pub mod memory;` to lib.rs (not feature-gated) and memory/mod.rs with the types, MemoryError and the object-safe MemoryStore trait.
- mv2.rs and conformance.rs are one-line placeholders so the module declarations compile.
- `cargo check -p chatty-core --no-default-features --features mcp` and `cargo check -p chatty-core` both pass.
