# Progress (append-only)

## 2026-12-06: step 1, check-layering.sh and the first scan

Wrote `scripts/check-layering.sh` (awk scan, skips `#[cfg(test)] mod` blocks
and `*test*` files, prints `file:line:text`, exit 1 on any hit not allow-listed)
and an empty `scripts/check-layering.allow`. Not yet wired into ci-checks.sh (step 2).

Scan with an empty allow-list: 22 references in 4 files (9 more in test code are skipped).
Paths below are relative to `crates/chatty-core/src/`.

| # | file:line | text | fix category | allow-list? |
|---|-----------|------|--------------|-------------|
| 1 | models/conversation.rs:11 | `use crate::factories::AgentClient;` | trait inversion: Conversation owns `Arc<AgentClient>`; or move Conversation up | follow-up |
| 2 | models/conversation.rs:12 | `use crate::factories::agent_factory::{AgentBuildContext, ollama_think};` | move `ollama_think` (pure fn on ModelConfig) down to models; `AgentBuildContext` used by constructors: move constructors up | partly simple (`ollama_think`), rest follow-up |
| 3 | models/conversation.rs:17 | `use crate::services::AgentTaskSnapshot;` | move type down to models (serde struct, check its deps) with re-export in services | simple if the struct has no service deps |
| 4 | models/conversation.rs:18 | `use crate::services::shell_service::ShellSession;` | trait inversion or generic slot; ShellSession is a PTY handle | follow-up |
| 5 | models/conversation.rs:19 | `use crate::services::{enforce_tool_round_trips, is_tool_result_message};` | move fns down: they work on `rig` `Message` only (services/message_helpers.rs), re-export from services | simple |
| 6 | models/conversation.rs:22 | `use crate::tools::PendingArtifacts;` | move type down (shared artifact buffer), re-export from tools | simple if the type only needs std/tokio |
| 7 | models/conversation.rs:336 | `invoke_agent_progress_slot: crate::tools::invoke_agent_tool::InvokeAgentProgressSlot,` | type alias over `InvokeAgentProgress` channel: move alias and `InvokeAgentProgress` down, or make the field generic | medium; follow-up if progress type drags tool deps |
| 8 | models/conversation.rs:580 | `/// [`kept_failed_turn_note`](crate::services::kept_failed_turn_note)).` | doc link only; reword to plain text or link after moving | no (fix the text) |
| 9 | models/conversation.rs:626 | `crate::services::is_kept_failed_turn_note(&text).then_some(text)` | move `is_kept_failed_turn_note` / `kept_failed_turn_note` (pure, in stream_processor.rs) down, or move the method up | simple if they only need `StreamErrorKind` |
| 10 | models/conversation.rs:1013 | `) -> crate::tools::invoke_agent_tool::InvokeAgentProgressSlot {` | same as #7 | same as #7 |
| 11 | models/conversation.rs:1020 | `slot: crate::tools::invoke_agent_tool::InvokeAgentProgressSlot,` | same as #7 | same as #7 |
| 12 | models/conversations_store.rs:10 | `use crate::services::hive_sync::TurnStatus;` | move enum down (wire type in hive_sync/wire.rs; serde form must stay), re-export | simple if wire.rs enum stands alone |
| 13 | models/conversations_store.rs:11-13 | `use crate::session::{AgentSession, AnswerOutcome, HostedFrame, HostedSession, InputAnswer, hosted::FrameSink};` | store holds `HashMap<String, AgentSession/HostedSession>`: whole store is session-level behaviour; move the store up into session (re-export at models path) | follow-up (large) |
| 14 | models/conversations_store.rs:296 | `/// [`turn_transport::begin_turn`](crate::session::transport::begin_turn)` | doc link only | no (reword) |
| 15 | models/conversations_store.rs:333 | `actions: &[crate::services::hive_sync::SyncAction],` | move `SyncAction` + `apply_to_rows` down, or move this method up | medium |
| 16 | models/conversations_store.rs:334 | `) -> Vec<crate::services::hive_sync::SyncAction> {` | same as #15 | same as #15 |
| 17 | models/conversations_store.rs:335 | `use crate::services::hive_sync::{SyncAction, apply_to_rows};` | same as #15 | same as #15 |
| 18 | models/conversations_store.rs:435 | `client.set_files_dir(crate::services::hive_files::cache_dir(remote_id));` | move `cache_dir` down (path helper), or pass the dir in from the caller | simple |
| 19 | settings/models/providers_store.rs:43 | `/// count — see [`crate::services::llm_service::UsageSemantics`] doc for` | doc link only | no (reword) |
| 20 | settings/models/providers_store.rs:47 | `pub fn usage_semantics(&self) -> crate::services::llm_service::UsageSemantics {` | move `UsageSemantics` enum down to settings, re-export from llm_service | simple |
| 21 | settings/models/providers_store.rs:48 | `use crate::services::llm_service::UsageSemantics;` | same as #20 | simple |
| 22 | settings/providers/ollama/discovery.rs:46 | `let client = crate::services::http_client::default_client(30);` | move `default_client` down (or into a neutral module), or move discovery up; check where `services::http_client` lives | simple/medium |

Summary: the reference-heavy part is `models/conversation.rs` (#1, #2 partly, #4, #7, #10, #11) and
`models/conversations_store.rs` (#13). Those need a trait or a move of the whole type.
Expect these to be allow-listed with reason "follow-up" (rule 5: more than 5 need a trait).
Simple moves: #2 (`ollama_think`), #3, #5, #6, #9, #12, #18, #20, #21, #22.
Doc-link-only (reword, never allow-list): #8, #14, #19.
Need checking before committing to a category: whether each moved type has dependencies on services
(done in step 3/4 with `scripts/check-move-deps.sh`).

## 2026-12-06: steps 2 and 4

Step 2: added `run bash scripts/check-layering.sh` to scripts/ci-checks.sh (one line). It fails until step 5.
Step 4: #19-#21 `UsageSemantics` moved into settings/models/providers_store.rs (next to `ProviderType`),
re-exported at `services::llm_service::UsageSemantics`; doc link reworded.
#22: `services::http_client` is only `pub use chatty_guard::http_client`, so discovery.rs now names
`chatty_guard::http_client::default_client` directly; nothing moved. Same function, same call.
Checks: cargo check -p chatty-core, cargo fmt, tests providers_store (20), llm_service (41), discovery (7) pass.
Disk was full: deleted target/debug/incremental and stale test binaries (build output only).
Remaining in check-layering.sh: 18 hits, all in models/conversation.rs (11) and models/conversations_store.rs (7): steps 3 and 5.

## 2026-12-06: steps 3 and 5

Moved down (old paths re-exported, serialized forms unchanged):
- #3 `AgentTodo`/`AgentTodoStatus`/`AgentTaskSnapshot` -> models/agent_task.rs (re-exported from services::agent_task_controller).
- #5 `is_tool_result_message`, `enforce_tool_round_trips` and the rest of the pure round-trip helpers -> models/tool_round_trips.rs (glob re-export from services::message_helpers). `exchange_count` stays in services: it needs `is_protocol_follow_up_text` (session::BREVITY_FOLLOW_UP).
- #9 `StreamErrorKind`, `kept_failed_turn_note`, `is_kept_failed_turn_note` -> models/stream_error_kind.rs (re-exported from services::stream_processor).
- #2 `ollama_think` -> settings/models/models_store.rs (provider_builder re-exports it, agent_factory mod no longer does; only the crate used it).
- #6 `PendingArtifacts`: models now names `chatty_tool_api::PendingArtifacts` (what tools re-exports).
- #12 `TurnStatus` -> models/conversations_store.rs (re-exported from hive_sync::wire; serde form kept).
- #8, #14 doc links reworded to plain text.

Allow-listed (check-layering.allow, whole file each, reason "follow-up"):
- models/conversation.rs: #1 AgentClient, #2 AgentBuildContext, #4 ShellSession, #7/#10/#11 InvokeAgentProgressSlot (InvokeAgentProgress drags fabric/tool deps).
- models/conversations_store.rs: #13 session types, #15-17 SyncAction/apply_to_rows (need RemoteRow), #18 hive_files::cache_dir.
Checks: cargo check --all-targets, fmt, check-layering OK; tests conversation (51), message_helpers (13), hive_sync (50), agent_task (36), stream_processor (28), models_store (9), provider_builder (19) pass.

## 2026-12-06: fix round 1 (reviewer: allow-list too coarse)

check-layering.sh now reads entries as `<file> <substring>: <reason>`; an offending line is allowed only in that file and if it contains the substring. Entries that match nothing fail as STALE. Lines without file, substring and reason still fail.
check-layering.allow rewritten: conversation.rs (AgentClient, AgentBuildContext, ShellSession, InvokeAgentProgressSlot), conversations_store.rs (crate::session, hive_sync, hive_files), each with its follow-up reason.
Verified: clean run OK; an added `use crate::services::turn_budget;` in models/conversation.rs fails and is named (restored with git checkout); a stale entry fails; fmt-check clean.
