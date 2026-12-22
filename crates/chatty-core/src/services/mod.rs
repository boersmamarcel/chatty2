//! Application service layer.
//!
//! Services encapsulate domain logic that doesn't belong in models (data) or
//! repositories (persistence). Use this module for:
//!
//! - **External integrations**: LLM streaming (`llm_service`), MCP connections
//!   (`mcp_service`), A2A protocol (`a2a_client`), search engines (`search_service`).
//! - **Orchestration**: Stream lifecycle (`stream_processor`) and title generation (`title_generator`).
//! - **System operations**: Shell execution (`shell_service`), filesystem access
//!   (`filesystem_service`), path validation (`path_validator`), git operations (`git_service`).
//! - **Rendering**: Math/LaTeX (`math_renderer_service`), Mermaid diagrams
//!   (`mermaid_renderer_service`), chart SVGs (`chart_svg_renderer`), PDF thumbnails
//!   (`pdf_thumbnail`), PPTX slides (`pptx_render`).
//! - **Memory & context**: Agent memory (`memory_service`), skill persistence (`skill_service`).
//!
//! ## When to use services vs tools vs repositories
//!
//! | Layer | Purpose | Example |
//! |-------|---------|---------|
//! | **Service** | Reusable domain logic callable from any crate | `shell_service::execute_command()` |
//! | **Tool** | LLM-callable function with JSON schema | `ShellTool` (wraps `shell_service`) |
//! | **Repository** | Data persistence (load/save to disk) | `ConversationRepository` |

pub mod a2a_client;
pub mod agent_command;
pub mod agent_loop_guard;
pub mod agent_task_controller;
#[cfg(feature = "browser")]
pub use chatty_browser::browser;
/// A spent budget ends the whole tree: the refusal is terminal, the caller
/// stops and says what was finished (AGE-903).
pub mod budget_stop;
pub mod captured_chat;
pub mod chart_svg_renderer;
/// Files the user dragged into the desktop composer and the artifact open
/// in its viewer, as blocks of the user turn.
pub mod composer_context;
/// The summary a context compaction replaces older messages with.
pub mod context_compaction;
pub mod context_shaper;
/// A tool call cut off mid-arguments, answered with an error tool result
/// instead of ending the run (AGE-983).
pub mod cut_off_tool_call;
/// Who may call whom: delegation rights from the specs (PL-S2 DP-1).
pub mod delegation_policy;
pub mod embedding_service;
pub mod error_collector_layer;
/// A worker's calls over the connection its broker made (ADR-0020, BI-4).
pub mod fabric_transport;
pub use chatty_guard::filesystem_service;
pub mod git_service;
pub mod github_pr_service;
pub mod handoff;
pub mod hive_files;
pub mod hive_sync;
pub(crate) mod host_git;
pub use chatty_guard::http_client;
/// A local broker/gateway a host has not necessarily started yet (BI-2 /
/// AGE-634): `list_agents`/`invoke_agent` start it lazily, on first use.
pub mod lazy_broker;
pub mod llm_service;
#[cfg(feature = "math-render")]
pub mod math_renderer_service;
pub mod mcp_oauth_callback;
pub mod mcp_service;
pub mod mcp_token_store;
pub mod memory_query;
pub mod memory_service;
#[cfg(feature = "mermaid")]
pub mod mermaid_renderer_service;
pub mod message_helpers;
/// Writes that never follow a symlink at the target (AGE-534, AGE-1113).
pub(crate) use chatty_guard::no_follow_write;
pub use chatty_guard::path_validator;
#[cfg(feature = "pdf")]
pub use chatty_tools_docs::{pdf_thumbnail, pdfium_utils};
pub mod plugin_llm;
#[cfg(feature = "pptx")]
pub use chatty_tools_docs::pptx_render;
pub mod project_instructions;
/// The folders the desktop composer's Project chip offers, with their git
/// branch (AGE-2359).
pub mod recent_folders;
/// Researchers' notes kept in the workspace, a lead's results carrying a
/// reference to each (AGE-1295).
pub mod research_notes;
/// What a leader's workers returned, kept in front of it once the context
/// guard has taken their results out of the request (AGE-941).
pub mod results_ledger;
/// The resume brief a resumed team leader starts from (AGE-922).
pub mod resume_brief;
/// One read model of every agent a caller can reach: five origins, name
/// precedence with shadowing, cached live cards (PL-S1 RO-1, AGE-658).
pub mod roster;
/// A cap on an agent's rounds of one fan-out (`[swarm.rounds]`, AGE-910).
pub mod round_limit;
/// What a run has left to hand its callees: turns, time and dollars
/// (PL-S2 DP-3).
pub mod run_budget;
/// One turn's swarm as a tree of agents, built live from the session's
/// events and the broker's edge log (TB-2 / AGE-664).
pub mod running_agents;
pub mod search_service;
pub mod self_check;
pub mod shell_service;
pub mod skill_service;
/// The spec-run golden hive's HS-1 replays (AGE-690): a small `AgentSpec`
/// run against a scripted fake model, with its answer and trace recorded.
/// Test-only: enable `chatty-core/test-support` from a dev-dependency.
#[cfg(any(test, feature = "test-support"))]
pub mod spec_goldens;
/// The spend gates `invoke_agent` asks before delegating: the hosted
/// per-user cap (AGE-416 / ADR-0010; chatty2 ships the trait, hive
/// implements it) and a task's own dollar budget, `LocalSpendGate` (DP-3).
pub mod spend_gate;
pub use chatty_guard::ssrf_guard;
/// Steering a running turn with a message the user sends meanwhile (AGE-2329).
pub mod steer;
/// Scripted stream fixtures for the frontends' characterization tests (AGE-191).
/// Test-only: enable `chatty-core/test-support` from a dev-dependency.
#[cfg(any(test, feature = "test-support"))]
pub mod stream_fixtures;
pub mod stream_processor;
pub mod swarm_trace;
/// The team directory: roster, leader role, verification, skill and turn
/// budget in one place, with the presets compiled in (ADR-0011 C13 / AGE-407).
pub mod team;
/// The teams the desktop composer's Team chip lists: the presets and the
/// installed teams, with who works in each (AGE-2359).
pub mod team_choices;
/// A team's report file: the citation check and the cost footer the host
/// appends when the run ends (AGE-910).
pub mod team_report;
/// A team's derived single-agent baseline and the benchmark scorecard row,
/// with its failure tags (TD-1, AGE-692).
pub mod team_scorecard;
/// A read-only view of the human's terminals (`terminal_read`, AGE-577).
pub mod terminal;
pub mod title_generator;
/// The model's view of its tool-turn budget and the tool-free wrap-up call
/// that replaces `MaxTurnsError`.
pub mod tool_surface;
pub mod turn_budget;
#[cfg(feature = "math-render")]
pub use chatty_tools_docs::typst_compiler_service;
/// The broker's named virtual agents — each worker's argv and endpoint —
/// built once for both frontends (ADR-0011 C10 / AGE-377).
pub mod virtual_agents;
/// Which model endpoint a broker worker talks to, and its budget on it
/// (ADR-0011 C6 / AGE-376).
pub mod worker_endpoint;
/// A worker that never started: a terminal error and a card for the user
/// (AGE-822).
pub mod worker_start;
/// ADR-0012 worker isolation: a `git worktree` per worker (AGE-314 / AGE-301).
pub mod worker_tree;

pub use a2a_client::{A2aClient, A2aStreamEvent};
pub use agent_loop_guard::AgentLoopGuard;
pub use agent_task_controller::{
    AgentTaskController, AgentTaskResponse, AgentTaskSnapshot, AgentTodo, AgentTodoStatus,
    TodoEntry, is_agent_todo_tool, is_protocol_follow_up_text, snapshot_from_tool_output,
};
pub use context_shaper::{ContextShaper, ContextShaperSettings, ContextShaperStage, ShapedContext};
pub use embedding_service::EmbeddingService;
pub use error_collector_layer::ErrorCollectorLayer;
pub use lazy_broker::LazyBroker;
pub use llm_service::{StreamChunk, stream_prompt, stream_prompt_steered};
#[cfg(feature = "math-render")]
pub use math_renderer_service::MathRendererService;
pub use mcp_service::McpService;
pub use memory_query::simplify_memory_query;
pub use memory_service::MemoryService;
#[cfg(feature = "mermaid")]
pub use mermaid_renderer_service::MermaidRendererService;
pub use message_helpers::{
    call_ids, enforce_tool_round_trips, exchange_count, extract_user_text, extract_user_text_lines,
    gather_mcp_tools, is_persisted_tool_round_trip, is_tool_call_message, is_tool_message,
    is_tool_result_message, result_ids, tool_round_trips_intact,
};
#[cfg(feature = "pdf")]
pub use pdf_thumbnail::cleanup_thumbnails;
pub use run_budget::RunBudget;
pub use skill_service::SkillService;
pub use spend_gate::{CapExceeded, LocalSpendGate, SpendGate};
#[cfg(any(test, feature = "test-support"))]
pub use stream_fixtures::{
    Scenario, ScriptedItem, assert_golden, clarification_scenario, scenarios, scripted_stream,
};
#[cfg(any(test, feature = "test-support"))]
pub use stream_processor::with_stall_scale;
pub use stream_processor::{
    ChunkAction, HEADLESS_MALFORMED_JSON_RETRY_ATTEMPTS, HEADLESS_STALL_RESUME_ATTEMPTS,
    HEADLESS_TRANSPORT_RETRY_ATTEMPTS, HEARTBEAT_INTERVAL, HeartbeatThrottle, RecoveryAction,
    STALL_SCALE_ENV, STALL_TICK, STALL_TIMEOUT, StreamChunkHandler, StreamError, StreamErrorKind,
    StreamSurface, decide_recovery, heartbeat_interval, install_progress_channel,
    is_kept_failed_turn_note, kept_failed_turn_note, run_stream_loop, stalled_stream_message,
};
pub use title_generator::generate_title;
