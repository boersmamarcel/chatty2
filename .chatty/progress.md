# AGE-1667 progress

## 2026-12-03 · step 1
- Golden schemas captured from the unchanged tools first (plain and embedding variants of remember and search_memory) and pasted as literals in the tests.
- RememberTool::new(store, embedding, source_conversation, author), SearchMemoryTool::new(store, ...), SaveSkillTool::new(store, ...) take `Arc<dyn MemoryStore>`. Errors: Refused{reason} -> reason unchanged; Backend/NotFound -> their text.
- agent_factory/mod.rs: minimal adaptation, wraps memory_service in Mv2MemoryStore under the `memory` feature (author "agent", no source conversation yet); step 2 finishes it.
- Checks: no-default-features check passes; tools::remember_tool, tools::search_memory_tool, tools::save_skill tests pass.
