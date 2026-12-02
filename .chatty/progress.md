# AGE-1667 progress

## 2026-12-03 · step 1
- Golden schemas captured from the unchanged tools first (plain and embedding variants of remember and search_memory) and pasted as literals in the tests.
- RememberTool::new(store, embedding, source_conversation, author), SearchMemoryTool::new(store, ...), SaveSkillTool::new(store, ...) take `Arc<dyn MemoryStore>`. Errors: Refused{reason} -> reason unchanged; Backend/NotFound -> their text.
- agent_factory/mod.rs: minimal adaptation, wraps memory_service in Mv2MemoryStore under the `memory` feature (author "agent", no source conversation yet); step 2 finishes it.
- Checks: no-default-features check passes; tools::remember_tool, tools::search_memory_tool, tools::save_skill tests pass.

## 2026-12-03 · steps 2 and 3
- AgentBuildContext.memory_store + with_memory_store; factory picks memory_store, else Mv2MemoryStore(memory_service) under `memory`, else no memory tools. author = caller_spec agent name (fallback "agent"), source_conversation = conversation_id. Only the destructure in the factory and the from_services literal list every field; all other literals spread.
- memory::InMemoryStore (test/test-support), conformance passes; factory test (store, no memory_service -> remember/search_memory/save_skill present, absent without store); remember test with author/source.
- Checks: no-default-features check, memory, tools::remember_tool, factories::agent_factory (only tool_block_determinism fails: needs make wasm-modules fixtures), fmt --check.
