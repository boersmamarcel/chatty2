pub(crate) mod azure_auth_http;
mod build_context;
#[cfg(test)]
mod cache_breakpoint_probe;
mod connect_retry_http;
mod empty_turn_retry;
mod mcp_helpers;
mod openai_responses;
mod output_cap;
mod preamble_builder;
mod prompt_cache_http;
mod provider_builder;
pub(crate) use provider_builder::{AZURE_ENTRA_PLACEHOLDER_TOKEN, shared_azure_token_cache};
mod request_recorder;
#[cfg(test)]
mod tool_block_determinism;
mod tool_collector;
mod tool_loading;
mod tool_name_repair;
mod tool_profile;
mod tool_registry;

use anyhow::Result;
use rig_agent::Agent;

use crate::sandbox::{SandboxConfig, SandboxManager};
use crate::services::context_shaper::ContextShaper;
use crate::services::filesystem_service::FileSystemService;
use crate::services::git_service::GitService;
use crate::services::lazy_broker::LazyBroker;
use crate::services::search_service::CodeSearchService;
use crate::services::shell_service::ShellSession;
use crate::settings::models::ToolLoading;
use crate::settings::models::models_store::ModelConfig;
use crate::settings::models::providers_store::ProviderConfig;
#[cfg(feature = "math-render")]
use crate::tools::CompileTypstTool;
use crate::tools::best_of_tool::BestOfTool;
use crate::tools::{
    AddAttachmentTool, ApplyDiffTool, AskUserTool, BackgroundTaskTool, BrowserUseTool,
    CreateChartTool, CreateDirectoryTool, DaytonaTool, DeleteFileTool, DocRetrieverTool,
    ExecuteCodeTool, FetchTool, FinalAnswerTool, FindDefinitionTool, FindFilesTool, GitAddTool,
    GitCommitTool, GitCreateBranchTool, GitDiffTool, GitLogTool, GitMergeTool, GitStatusTool,
    GitSwitchBranchTool, GlobSearchTool, InvokeAgentTool, ListAgentsTool, ListDirectoryTool,
    ListMcpTool, ListToolsTool, MoveFileTool, PublishModuleTool, ReadBinaryTool, ReadFileTool,
    ReadSkillTool, RememberTool, SaveSkillTool, SearchCodeTool, SearchMemoryTool, SearchWebTool,
    SendMessageTool, ShellCdTool, ShellExecuteTool, ShellSetEnvTool, ShellStatusTool,
    TerminalReadTool, TerminalRunTool, VerifyCompletionTool, ViewImageTool, WriteFileTool,
    WriteTodosTool,
};
#[cfg(feature = "duckdb")]
use crate::tools::{DescribeDataTool, FileStructureTool, ProfileDataTool, QueryDataTool};
#[cfg(feature = "excel")]
use crate::tools::{EditExcelTool, ReadExcelTool, WriteExcelTool};
#[cfg(feature = "archive")]
use crate::tools::{ExtractArchiveTool, ListArchiveTool};
#[cfg(feature = "pdf")]
use crate::tools::{PdfExtractTextTool, PdfInfoTool, PdfToImageTool};
#[cfg(feature = "docx")]
use crate::tools::{ReadDocxTool, WriteDocxTool};
#[cfg(feature = "pptx")]
use crate::tools::{ReadPptxTool, WritePptxTool};

use mcp_helpers::{McpTools, filter_mcp_tool_info};
use preamble_builder::build_preamble;
use tool_collector::*;
use tool_registry::active_native_tool_names;

pub use build_context::{
    AgentBuildContext, AgentRole, AgentServices, SpecBuild, gated_exec_settings,
};
pub use empty_turn_retry::{
    EMPTY_COMPLETION_FOLLOW_UP, EmptyTurnRetry, OUTPUT_CAP_FOLLOW_UP, output_cap_follow_up,
};
pub(crate) use openai_responses::ensure_tools_reachable;
#[cfg(test)]
pub(crate) use provider_builder::openrouter_base_url;
pub(crate) use provider_builder::{completion_model, ollama_think, request_params};
pub use request_recorder::RequestRecorder;
pub use tool_loading::{ANSWER_GROUP, CORE_TOOLS, LoadToolsTool, PluginGroup, ToolLoader};
pub use tool_profile::{PROFILE_UNION_SEPARATOR, ToolProfile, tool_profile, tool_profile_names};
pub use tool_registry::ToolAvailability;

fn doc_retriever_enabled() -> bool {
    std::env::var("CHATTY_ENABLE_DOC_RETRIEVER")
        .map(|value| !matches!(value.to_ascii_lowercase().as_str(), "0" | "false" | "no"))
        .unwrap_or(true)
}

/// Whether the agent may reach the open web: `fetch`, `search_web`, the
/// browser's open-web access, `browser_use` and `daytona_run`. No
/// execution settings means every tool group is off (see
/// `gated_exec_settings`), so no internet either (AGE-533).
fn internet_access_allowed(
    exec_settings: Option<&crate::settings::models::ExecutionSettingsModel>,
) -> bool {
    exec_settings.is_some_and(|s| s.fetch_enabled)
}

/// Workspace-scoped services that depend only on the workspace directory:
/// `FileSystemService::new`, `CodeSearchService::new`, and `GitService::new`
/// all take just the directory, so a second agent build against the same
/// workspace can reuse them instead of re-walking the filesystem or
/// re-spawning git subprocesses (50-200ms) on every conversation
/// open/switch/rebuild (finding B5, AGE-240).
#[derive(Clone, Default)]
struct WorkspaceServices {
    fs: Option<std::sync::Arc<FileSystemService>>,
    search: Option<std::sync::Arc<CodeSearchService>>,
    git: Option<std::sync::Arc<GitService>>,
}

/// Process-wide cache of `WorkspaceServices`, keyed by canonical workspace
/// directory. Cleared wholesale by `invalidate_workspace_services_cache()`
/// when execution settings change, so a rebuilt agent can't reuse a service
/// built under a stale configuration.
static WORKSPACE_SERVICES_CACHE: std::sync::LazyLock<
    parking_lot::Mutex<std::collections::HashMap<String, WorkspaceServices>>,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashMap::new()));

/// Canonicalise a workspace directory for use as a cache key, falling back
/// to the raw string when canonicalisation fails (e.g. the directory
/// doesn't exist yet) — mirrors chatty-gpui's `normalize_workspace_path`
/// (AGE-215), which normalises for the same "same directory, different
/// spelling" reason.
fn canonical_workspace_key(workspace_dir: &str) -> String {
    std::fs::canonicalize(workspace_dir)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| workspace_dir.to_string())
}

/// Clear the process-wide workspace services cache. Call this when execution
/// settings change (the desktop's `AgentConfigEvent::RebuildRequired`) so a
/// rebuilt agent doesn't reuse a `FileSystemService`/`CodeSearchService`/
/// `GitService` built under a stale configuration (AGE-240).
pub fn invalidate_workspace_services_cache() {
    WORKSPACE_SERVICES_CACHE.lock().clear();
}

/// Test-only counters asserting that a second agent build against the same
/// workspace does not redo the expensive service construction (AGE-240
/// acceptance criterion).
#[cfg(test)]
static WORKSPACE_FS_SERVICE_BUILDS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
static WORKSPACE_SEARCH_SERVICE_BUILDS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
static WORKSPACE_GIT_SERVICE_BUILDS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

async fn get_or_build_fs_service(workspace_dir: &str) -> Result<std::sync::Arc<FileSystemService>> {
    let key = canonical_workspace_key(workspace_dir);
    if let Some(cached) = WORKSPACE_SERVICES_CACHE
        .lock()
        .get(&key)
        .and_then(|entry| entry.fs.clone())
    {
        return Ok(cached);
    }
    let service = std::sync::Arc::new(FileSystemService::new(workspace_dir).await?);
    #[cfg(test)]
    WORKSPACE_FS_SERVICE_BUILDS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    WORKSPACE_SERVICES_CACHE.lock().entry(key).or_default().fs = Some(service.clone());
    Ok(service)
}

fn get_or_build_search_service(workspace_dir: &str) -> Result<std::sync::Arc<CodeSearchService>> {
    let key = canonical_workspace_key(workspace_dir);
    if let Some(cached) = WORKSPACE_SERVICES_CACHE
        .lock()
        .get(&key)
        .and_then(|entry| entry.search.clone())
    {
        return Ok(cached);
    }
    let service = std::sync::Arc::new(CodeSearchService::new(workspace_dir)?);
    #[cfg(test)]
    WORKSPACE_SEARCH_SERVICE_BUILDS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    WORKSPACE_SERVICES_CACHE
        .lock()
        .entry(key)
        .or_default()
        .search = Some(service.clone());
    Ok(service)
}

/// The git service started (or found cached) before the rest of tool
/// construction runs, so the subprocess spawn overlaps with unrelated work
/// (see the comment at the spawn site).
enum PendingGitService {
    Cached(std::sync::Arc<GitService>),
    Spawned(tokio::task::JoinHandle<Result<GitService>>),
}

/// Result of `AgentClient::from_model_config_with_tools()`: the built client
/// plus the two pieces of state the caller stores back on `Conversation`.
pub struct BuiltAgent {
    pub client: AgentClient,
    pub shell_session: Option<std::sync::Arc<ShellSession>>,
    pub invoke_agent_progress_slot: crate::tools::invoke_agent_tool::InvokeAgentProgressSlot,
}

/// Provider-agnostic agent wrapper.
///
/// In rig 0.42, [`Agent`] is no longer generic over the completion model, so all
/// providers share one concrete agent type.
#[derive(Clone)]
pub struct AgentClient {
    pub agent: Agent,
    pub task_controller: crate::services::AgentTaskController,
    provider: crate::settings::models::providers_store::ProviderType,
    /// Tool-less agent built from the same client/model as `agent`, for
    /// non-streaming calls (title generation, summarization) that need a
    /// short reply and must not risk a tool call (AGE-227).
    utility: Agent,
    /// The in-loop context guard registered on `agent` (AGE-504).
    context_shaper: ContextShaper,
    /// The last model request `agent` sent, for a run that fails.
    request_recorder: RequestRecorder,
    /// The loaded tool groups, when the agent loads its tools dynamically.
    tool_loader: Option<ToolLoader>,
    /// Whether this agent's model accepts image input (`ModelConfig::supports_images`
    /// at build time). `stream_prompt` strips images before sending a request
    /// when this is false, so a stale capability flag or an image carried in
    /// from history (e.g. after switching to a text-only model mid-conversation)
    /// fails as a clear, model-visible note instead of a provider 400.
    supports_images: bool,
    /// The model id sent to the provider, which the stream's usage records
    /// name (AGE-682).
    model_id: String,
    /// Each plugin's `llm::complete` log (PL-U2), by plugin name, sorted:
    /// `stream_prompt` drains them into the turn.
    plugin_usage: Vec<(String, crate::services::plugin_llm::PluginUsage)>,
    /// The broker this root agent delegates through, which also holds the
    /// tree messages waiting for it (TM-2); `None` for a worker, whose
    /// messages open its next task broker-side.
    run_inbox: Option<std::sync::Arc<dyn LazyBroker>>,
    /// The same `invoke_agent` the model calls, for a delegation the user
    /// asked for by name (`/agent <name> <prompt>`, AGE-744): it reaches the
    /// same broker, so the swarm tree shows. `None` for a role that does not
    /// delegate.
    delegator: Option<crate::tools::invoke_agent_tool::InvokeAgentTool>,
    /// The spec's `[swarm.rounds]` cap (AGE-910), held across this agent's
    /// runs; a no-op for every other agent.
    round_limit: crate::services::round_limit::RoundLimit,
    /// The store the memory tools use, kept for the root agent's session so
    /// it can recall and save exchanges; `None` for a worker or without memory.
    memory_store: Option<std::sync::Arc<dyn crate::memory::MemoryStore>>,
}

impl AgentClient {
    /// Dispatch a non-streaming prompt through the tool-less utility agent.
    ///
    /// This is the central hook point for future shared prompt middleware
    /// (tracing, policy, retries, Rig hooks) that should apply consistently
    /// across title generation, summarization, and other non-streaming calls.
    pub async fn prompt(&self, prompt: &str) -> Result<String> {
        Ok(self.utility.prompt(prompt).await?.output())
    }

    pub fn task_controller(&self) -> crate::services::AgentTaskController {
        self.task_controller.clone()
    }

    /// The in-loop context guard this agent's requests go through (AGE-504).
    pub fn context_shaper(&self) -> &ContextShaper {
        &self.context_shaper
    }

    /// The record of the last model request `agent` sent.
    pub fn request_recorder(&self) -> &RequestRecorder {
        &self.request_recorder
    }

    /// The `llm::complete` logs of this agent's plugins, by plugin name.
    pub fn plugin_usage(&self) -> &[(String, crate::services::plugin_llm::PluginUsage)] {
        &self.plugin_usage
    }

    /// This agent's `invoke_agent`, for a delegation the user names
    /// (AGE-744); `None` for a role that does not delegate.
    pub fn delegator(&self) -> Option<&crate::tools::invoke_agent_tool::InvokeAgentTool> {
        self.delegator.as_ref()
    }

    /// The memory store of a root agent (never a delegated worker's), for
    /// automatic recall and saved exchanges.
    pub fn memory_store(&self) -> Option<&std::sync::Arc<dyn crate::memory::MemoryStore>> {
        self.memory_store.as_ref()
    }

    /// This agent's `[swarm.rounds]` hook (AGE-910).
    pub fn round_limit(&self) -> &crate::services::round_limit::RoundLimit {
        &self.round_limit
    }

    /// The tree messages waiting for this agent, taken because its next run
    /// is starting (TM-2, delivery point b): wrapped as untrusted data,
    /// oldest first. Empty without a broker, or before it has started.
    pub fn take_run_messages(&self) -> Vec<String> {
        self.run_inbox
            .as_ref()
            .map(|broker| broker.take_run_messages())
            .unwrap_or_default()
    }

    /// The tool groups loaded so far, when the agent was built with
    /// `ToolLoading::Dynamic`.
    pub fn tool_loader(&self) -> Option<&ToolLoader> {
        self.tool_loader.as_ref()
    }

    /// Create AgentClient from ModelConfig, ProviderConfig and build context
    pub async fn from_model_config_with_tools(
        model_config: &ModelConfig,
        provider_config: &ProviderConfig,
        ctx: AgentBuildContext,
    ) -> Result<BuiltAgent> {
        // Measures agent-build latency end to end (AGE-240): logged at the
        // bottom of this function alongside the workspace dir, so a
        // WorkspaceServices cache hit is visible as a drop in this number on
        // the second conversation opened against the same workspace.
        let build_started_at = std::time::Instant::now();

        // Destructure context for local use
        let AgentBuildContext {
            mcp_tools,
            exec_settings,
            pending_approvals,
            pending_clarifications,
            pending_write_approvals,
            pending_artifacts,
            shell_session,
            user_secrets,
            theme_colors,
            memory_service,
            memory_store,
            skill_service,
            search_settings,
            embedding_service,
            lazy_broker,
            local_agents,
            remote_agents,
            conversation_id,
            role,
            spend_gate,
            run_budget,
            team_skill,
            handoff_ledger,
            unattended,
            compaction,
            answer_file,
            ask_user_enabled,
            instructions_dir,
            user_home,
            data_dir,
            embedded_terminals,
            fabric_transport,
            fabric_owner,
            caller_spec,
            plugins,
            plugin_host,
        } = ctx;
        // The output cap this agent's requests carry, when one is configured
        // (AGE-936): the spec's, else the model's, else none. Built in, so
        // the context guard and the spec's plugins (`llm::complete`) use the
        // same cap as the chat requests.
        let model_config = &output_cap::with_output_cap(model_config, role.max_tokens);
        let run_inbox = lazy_broker.clone();
        // A worker's mid-run messages (TM-5) come over its connection.
        let mid_run_inbox = fabric_transport.clone();

        // The spec's plugins (PL-U2): one instance each for this agent, on
        // this agent's model. A plugin that does not load fails the build —
        // the spec depends on it. The spec is their allow-list, so a tool
        // profile does not filter them.
        let plugins =
            crate::tools::plugin_tool::load_plugins(&plugins, &plugin_host, model_config).await?;

        // A role's tool profile (ADR-0011 C11) is an allowlist of tool names
        // applied on top of the execution settings: it only ever removes
        // tools. Anything it does not name is dropped, MCP tools included —
        // a profile is the worker's whole tool set, not a filter over the
        // native half of it.
        let tool_profile = role.profile;
        let mcp_tools = match tool_profile {
            Some(profile) => {
                tracing::info!(
                    profile = profile.name(),
                    "Tool profile active: MCP tools are not registered on this agent"
                );
                None
            }
            None => mcp_tools,
        };

        // Only consulted when browser tools are built below; avoids an
        // unused-variable warning on builds without the `browser` feature.
        #[cfg(not(feature = "browser"))]
        let _ = &conversation_id;

        // Extract secret key names before user_secrets is moved into ShellSession.
        let secret_key_names: Vec<String> = user_secrets.iter().map(|(k, _)| k.clone()).collect();
        // The `.mv2` memory store refuses to hold these values.
        #[cfg(feature = "memory")]
        let secret_values: Vec<String> = user_secrets.iter().map(|(_, v)| v.clone()).collect();

        // Ensure shell session exists when execution is enabled (factory-level fallback).
        let shell_session = if shell_session.is_some() {
            shell_session
        } else {
            exec_settings.as_ref().and_then(|settings| {
                if settings.enabled {
                    tracing::info!(
                        workspace = ?settings.workspace_dir,
                        "Creating shell session in factory (caller did not provide one)"
                    );
                    Some(std::sync::Arc::new(
                        ShellSession::with_secrets(
                            settings.workspace_dir.clone(),
                            settings.timeout_seconds,
                            settings.max_output_bytes,
                            settings.network_isolation,
                            user_secrets,
                        )
                        .with_sandbox_required(settings.sandbox_required),
                    ))
                } else {
                    tracing::info!(
                        enabled = settings.enabled,
                        workspace = ?settings.workspace_dir,
                        "Shell session not created: execution disabled in settings"
                    );
                    None
                }
            })
        };

        let shell_session_out = shell_session.clone();

        // Create shell session tools if execution is enabled and a session is provided
        let shell_tools: Option<ShellTools> =
            if let (Some(session), Some(settings), Some(approvals)) =
                (&shell_session, &exec_settings, &pending_approvals)
            {
                if settings.enabled {
                    tracing::info!("Shell session tools enabled");
                    Some((
                        ShellExecuteTool::new(session.clone(), settings.clone(), approvals.clone()),
                        ShellSetEnvTool::new(session.clone(), settings.clone()),
                        ShellCdTool::new(session.clone(), settings.clone()),
                        ShellStatusTool::new(session.clone()),
                        BackgroundTaskTool::new(session.clone(), settings.clone()),
                    ))
                } else {
                    tracing::info!("Shell session tools skipped: execution disabled");
                    None
                }
            } else {
                tracing::info!(
                    has_shell_session = shell_session.is_some(),
                    has_exec_settings = exec_settings.is_some(),
                    has_pending_approvals = pending_approvals.is_some(),
                    "Shell session tools skipped: missing required components"
                );
                None
            };

        // Start git service initialization early (spawns subprocesses that take
        // 50-200ms) unless a cached GitService for this workspace already
        // exists, in which case there's nothing to wait on (AGE-240).
        let git_service_pending = if exec_settings
            .as_ref()
            .map(|s| s.git_enabled)
            .unwrap_or(false)
        {
            if let Some(workspace_dir) = exec_settings
                .as_ref()
                .and_then(|s| s.workspace_dir.as_ref())
            {
                let key = canonical_workspace_key(workspace_dir);
                let cached = WORKSPACE_SERVICES_CACHE
                    .lock()
                    .get(&key)
                    .and_then(|entry| entry.git.clone());
                if let Some(cached) = cached {
                    Some(PendingGitService::Cached(cached))
                } else {
                    let wd = workspace_dir.clone();
                    Some(PendingGitService::Spawned(tokio::spawn(async move {
                        GitService::new(&wd).await
                    })))
                }
            } else {
                None
            }
        } else {
            None
        };

        // Create filesystem tools if a workspace directory is configured
        let mut add_attachment_tool: Option<AddAttachmentTool> = None;
        let mut view_image_tool: Option<ViewImageTool> = None;
        #[cfg(feature = "pdf")]
        let mut pdf_to_image_tool: Option<PdfToImageTool> = None;
        #[cfg(feature = "pdf")]
        let mut pdf_info_tool: Option<PdfInfoTool> = None;
        #[cfg(feature = "pdf")]
        let mut pdf_extract_text_tool: Option<PdfExtractTextTool> = None;
        let mut search_tools: Option<SearchTools> = None;
        let mut doc_retriever_tool: Option<DocRetrieverTool> = None;
        #[cfg(feature = "excel")]
        let mut excel_read_tool: Option<ReadExcelTool> = None;
        #[cfg(feature = "excel")]
        let mut excel_write_tools: Option<ExcelWriteTools> = None;
        #[cfg(feature = "docx")]
        let mut docx_read_tool: Option<ReadDocxTool> = None;
        #[cfg(feature = "docx")]
        let mut docx_write_tool: Option<WriteDocxTool> = None;
        #[cfg(feature = "pptx")]
        let mut pptx_read_tool: Option<ReadPptxTool> = None;
        #[cfg(feature = "pptx")]
        let mut pptx_write_tool: Option<WritePptxTool> = None;
        #[cfg(feature = "archive")]
        let mut archive_list_tool: Option<ListArchiveTool> = None;
        #[cfg(feature = "archive")]
        let mut archive_extract_tool: Option<ExtractArchiveTool> = None;
        #[cfg(feature = "duckdb")]
        let mut data_query_tools: Option<DataQueryTools> = None;
        // Where a relative output path of the tools below and the document
        // writers goes (AGE-1747); `None` keeps it where it always went.
        let output_root: Option<std::path::PathBuf> =
            exec_settings.as_ref().and_then(|s| s.output_root.clone());
        // Where `create_chart`'s save_path and `compile_typst` may write,
        // with the approval they ask under (AGE-534): set only when the
        // filesystem write tools are, so it fails closed like they do.
        let mut output_writes: Option<(
            std::sync::Arc<FileSystemService>,
            crate::settings::models::execution_settings::ApprovalMode,
            crate::models::write_approval_store::PendingWriteApprovals,
        )> = None;
        let (fs_read_tools, fs_write_tools) = match exec_settings
            .as_ref()
            .and_then(|s| s.workspace_dir.as_ref())
        {
            Some(workspace_dir) => match get_or_build_fs_service(workspace_dir).await {
                Ok(service) => {
                    // Read tools
                    let read_tools = if exec_settings
                        .as_ref()
                        .map(|s| s.filesystem_read_enabled)
                        .unwrap_or(false)
                    {
                        tracing::info!(workspace = %workspace_dir, "Filesystem read tools enabled");

                        // The agent looks at an image itself, where its model takes
                        // images: the file comes back in the tool result (view_image).
                        if model_config.supports_images {
                            view_image_tool = Some(ViewImageTool::new(service.clone()));
                        }

                        if let Some(ref artifacts) = pending_artifacts {
                            add_attachment_tool =
                                Some(AddAttachmentTool::new(service.clone(), artifacts.clone()));
                            #[cfg(feature = "pdf")]
                            {
                                pdf_to_image_tool =
                                    Some(PdfToImageTool::new(service.clone(), artifacts.clone()));
                            }
                        }

                        #[cfg(feature = "pdf")]
                        {
                            pdf_info_tool = Some(PdfInfoTool::new(service.clone()));
                            pdf_extract_text_tool = Some(PdfExtractTextTool::new(service.clone()));
                        }

                        // Create code search tools alongside filesystem read tools
                        match get_or_build_search_service(workspace_dir) {
                            Ok(search_service) => {
                                tracing::info!(workspace = %workspace_dir, "Code search tools enabled");
                                search_tools = Some((
                                    SearchCodeTool::new(search_service.clone()),
                                    FindFilesTool::new(search_service.clone()),
                                    FindDefinitionTool::new(search_service.clone()),
                                ));
                            }
                            Err(e) => {
                                tracing::warn!(error = ?e, workspace = %workspace_dir, "Failed to initialize code search tools");
                            }
                        }

                        if doc_retriever_enabled() {
                            doc_retriever_tool = Some(DocRetrieverTool::new(service.clone()));
                        } else {
                            tracing::info!(
                                "doc_retriever skipped: CHATTY_ENABLE_DOC_RETRIEVER disabled it"
                            );
                        }

                        Some((
                            ReadFileTool::new(service.clone()),
                            ReadBinaryTool::new(service.clone()),
                            ListDirectoryTool::new(service.clone()),
                            GlobSearchTool::new(service.clone()),
                        ))
                    } else {
                        tracing::info!(workspace = %workspace_dir, "Filesystem read tools disabled");
                        None
                    };

                    // Write tools carry the agent's own approval policy
                    // (AGE-193): no process-global, so concurrent agents can
                    // run under different modes.
                    let write_approval_mode = exec_settings
                        .as_ref()
                        .map(|s| s.approval_mode.clone())
                        .unwrap_or_default();
                    let write_tools = if exec_settings
                        .as_ref()
                        .map(|s| s.filesystem_write_enabled)
                        .unwrap_or(false)
                    {
                        tracing::info!(workspace = %workspace_dir, "Filesystem write tools enabled");
                        pending_write_approvals.as_ref().map(|approvals| {
                            (
                                WriteFileTool::new(
                                    service.clone(),
                                    write_approval_mode.clone(),
                                    approvals.clone(),
                                ),
                                FinalAnswerTool::new(
                                    service.clone(),
                                    write_approval_mode.clone(),
                                    approvals.clone(),
                                )
                                .with_answer_file(answer_file),
                                CreateDirectoryTool::new(service.clone()),
                                DeleteFileTool::new(
                                    service.clone(),
                                    write_approval_mode.clone(),
                                    approvals.clone(),
                                ),
                                MoveFileTool::new(
                                    service.clone(),
                                    write_approval_mode.clone(),
                                    approvals.clone(),
                                ),
                                ApplyDiffTool::new(
                                    service.clone(),
                                    write_approval_mode.clone(),
                                    approvals.clone(),
                                ),
                            )
                        })
                    } else {
                        tracing::info!(workspace = %workspace_dir, "Filesystem write tools disabled");
                        None
                    };

                    if write_tools.is_some() {
                        output_writes = pending_write_approvals.as_ref().map(|approvals| {
                            (
                                service.clone(),
                                write_approval_mode.clone(),
                                approvals.clone(),
                            )
                        });
                    }

                    // Excel read tool
                    #[cfg(feature = "excel")]
                    if read_tools.is_some() {
                        tracing::info!(workspace = %workspace_dir, "Excel read tool enabled");
                        excel_read_tool = Some(ReadExcelTool::new(service.clone()));
                    }

                    // Excel write tools
                    #[cfg(feature = "excel")]
                    if write_tools.is_some() {
                        excel_write_tools = pending_write_approvals.as_ref().map(|approvals| {
                            tracing::info!(workspace = %workspace_dir, "Excel write tools enabled");
                            (
                                WriteExcelTool::new(
                                    service.clone(),
                                    write_approval_mode.clone(),
                                    approvals.clone(),
                                )
                                .with_output_root(output_root.clone()),
                                EditExcelTool::new(
                                    service.clone(),
                                    write_approval_mode.clone(),
                                    approvals.clone(),
                                )
                                .with_output_root(output_root.clone()),
                            )
                        });
                    }

                    // DOCX read tool
                    #[cfg(feature = "docx")]
                    if read_tools.is_some() {
                        tracing::info!(workspace = %workspace_dir, "DOCX read tool enabled");
                        docx_read_tool = Some(ReadDocxTool::new(service.clone()));
                    }

                    // DOCX write tool
                    #[cfg(feature = "docx")]
                    if write_tools.is_some() {
                        docx_write_tool = pending_write_approvals.as_ref().map(|approvals| {
                            tracing::info!(workspace = %workspace_dir, "DOCX write tool enabled");
                            WriteDocxTool::new(service.clone())
                                .with_write_approval(write_approval_mode.clone(), approvals.clone())
                                .with_output_root(output_root.clone())
                        });
                    }

                    // PPTX read tool
                    #[cfg(feature = "pptx")]
                    if read_tools.is_some() {
                        tracing::info!(workspace = %workspace_dir, "PPTX read tool enabled");
                        pptx_read_tool = Some(ReadPptxTool::new(service.clone()));
                    }

                    // PPTX write tool
                    #[cfg(feature = "pptx")]
                    if write_tools.is_some() {
                        pptx_write_tool = pending_write_approvals.as_ref().map(|approvals| {
                            tracing::info!(workspace = %workspace_dir, "PPTX write tool enabled");
                            WritePptxTool::new(service.clone())
                                .with_write_approval(write_approval_mode.clone(), approvals.clone())
                                .with_output_root(output_root.clone())
                        });
                    }

                    // Zip archive tools (AGE-1785): listing reads, extracting
                    // writes (into a new folder only) and asks like a write.
                    #[cfg(feature = "archive")]
                    if read_tools.is_some() {
                        archive_list_tool = Some(ListArchiveTool::new(service.clone()));
                    }
                    #[cfg(feature = "archive")]
                    if write_tools.is_some() {
                        archive_extract_tool = pending_write_approvals.as_ref().map(|approvals| {
                            ExtractArchiveTool::new(service.clone())
                                .with_write_approval(write_approval_mode.clone(), approvals.clone())
                                .with_output_root(output_root.clone())
                        });
                    }

                    // Data query tools
                    #[cfg(feature = "duckdb")]
                    if read_tools.is_some() {
                        tracing::info!(workspace = %workspace_dir, "Data query tools enabled");
                        data_query_tools = Some((
                            // Files a hive lease delivers in place (AGE-1652).
                            QueryDataTool::new(service.clone())
                                .with_http_reads(crate::tools::HttpReads::from_env()),
                            DescribeDataTool::new(service.clone()),
                            ProfileDataTool::new(service.clone()),
                            FileStructureTool::new(service.clone()),
                        ));
                    }

                    (read_tools, write_tools)
                }
                Err(e) => {
                    tracing::warn!(error = ?e, workspace = %workspace_dir, "Failed to initialize filesystem tools");
                    (None, None)
                }
            },
            None => (None, None),
        };

        // Extract MCP tool metadata so list_tools can report them to the model
        let mcp_tool_info: Vec<(String, String, String)> = mcp_tools
            .as_ref()
            .map(|tools_list| {
                tracing::info!(
                    server_count = tools_list.len(),
                    "Extracting MCP tool metadata for list_tools"
                );
                tools_list
                    .iter()
                    .flat_map(|(server_name, tools, _sink)| {
                        tracing::info!(
                            server = %server_name,
                            tool_count = tools.len(),
                            "Processing MCP tools from server"
                        );
                        let server_name = server_name.clone();
                        tools.iter().map(move |tool| {
                            tracing::debug!(
                                server = %server_name,
                                tool_name = %tool.name,
                                "Adding MCP tool to metadata list"
                            );
                            (
                                server_name.clone(),
                                tool.name.to_string(),
                                tool.description
                                    .as_deref()
                                    .unwrap_or("No description available")
                                    .to_string(),
                            )
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        tracing::info!(
            mcp_tool_count = mcp_tool_info.len(),
            "Total MCP tools registered with list_tools"
        );

        // Create MCP listing tool (always available unless a tool profile
        // leaves it out; mutation tools removed)
        let mcp_mgmt_tools = if tool_profile.is_none_or(|p| p.allows("list_mcp_services")) {
            McpTools {
                list: Some(ListMcpTool::new(crate::mcp_repository())),
            }
        } else {
            McpTools::none()
        };

        // Create fetch tool if enabled in settings
        let fetch_tool = if internet_access_allowed(exec_settings.as_ref()) {
            let workspace = exec_settings
                .as_ref()
                .and_then(|s| s.workspace_dir.as_ref())
                .map(std::path::PathBuf::from);
            tracing::info!(?workspace, "Fetch tool enabled");
            let fetch = FetchTool::new(workspace);
            match search_settings
                .as_ref()
                .and_then(|s| s.managed_extract.as_ref())
                .and_then(|m| m.usable())
            {
                Some((endpoint, token)) => {
                    tracing::info!("Fetch tool reads pages through a managed extract endpoint");
                    Some(fetch.with_managed_extract(endpoint, token))
                }
                None => Some(fetch),
            }
        } else {
            tracing::info!("Fetch tool disabled by execution settings");
            None
        };

        // Create search web tool
        let search_web_tool: Option<SearchWebTool> =
            if internet_access_allowed(exec_settings.as_ref()) {
                Some(SearchWebTool::from_settings(search_settings.as_ref()))
            } else {
                tracing::info!("Search web tool disabled (internet access is off)");
                None
            };

        // Create the built-in browser tools. Lane A (localhost and workspace
        // file:// only) by default; when internet access is on, an open-web
        // manager is built instead, allowing any public http(s) host too. A
        // workspace is required because screenshots and console dumps have to
        // be written somewhere.
        #[cfg(feature = "browser")]
        let browser_tools: Option<crate::tools::browser_tools::BrowserTools> = {
            let enabled = exec_settings
                .as_ref()
                .map(|s| s.browser_enabled)
                .unwrap_or(false);
            let internet_access = internet_access_allowed(exec_settings.as_ref());
            let allow_private_network_access = exec_settings
                .as_ref()
                .map(|s| s.allow_private_network_access)
                .unwrap_or(false);
            let workspace = exec_settings
                .as_ref()
                .and_then(|s| s.workspace_dir.clone())
                .map(std::path::PathBuf::from);
            // Screenshots need somewhere to be queued for display; without the
            // artifact sink the tool would capture images nobody ever sees.
            match (enabled, workspace, pending_artifacts.clone()) {
                (true, Some(workspace), Some(pending_artifacts)) => {
                    tracing::info!(
                        workspace = %workspace.display(),
                        internet_access,
                        "Browser tools enabled"
                    );
                    let launch = exec_settings
                        .as_ref()
                        .map(|s| crate::services::browser::LaunchOptions {
                            no_sandbox: s.browser_no_sandbox,
                            upstream_proxy: s.browser_upstream_proxy.clone(),
                            upstream_token: s.browser_upstream_token.clone(),
                            trace_path: s.browser_trace_path.as_ref().map(std::path::PathBuf::from),
                            act_on: s.browser_act_on.clone(),
                            sessions: s.browser_sessions.clone(),
                            unattended: s.browser_unattended || pending_approvals.is_none(),
                            approved_action: s.browser_approved_action.clone(),
                            proof_screenshots: s.browser_proof_screenshots,
                        })
                        .unwrap_or_default();
                    let manager = std::sync::Arc::new(
                        if internet_access {
                            crate::services::browser::BrowserManager::open_web(
                                Some(workspace),
                                allow_private_network_access,
                            )
                        } else {
                            crate::services::browser::BrowserManager::lane_a(Some(workspace))
                        }
                        .with_launch_options(launch),
                    );
                    // So the artifact viewport (AGE-155) can find this turn's
                    // session and screencast it — the tool structs below hold
                    // their own clone but never expose it back to the caller.
                    if let Some(id) = conversation_id.as_deref() {
                        crate::services::browser::registry::register(id, manager.clone());
                    }
                    Some(crate::tools::browser_tools::build_browser_tools(
                        manager,
                        pending_artifacts,
                        pending_approvals.clone(),
                    ))
                }
                (true, None, _) => {
                    tracing::info!("Browser tools disabled (no workspace directory configured)");
                    None
                }
                (true, _, None) => {
                    tracing::info!("Browser tools disabled (no artifact sink available)");
                    None
                }
                (false, ..) => {
                    tracing::info!("Browser tools disabled (toggle is off)");
                    None
                }
            }
        };

        // Create browser-use tool
        let browser_use_tool: Option<BrowserUseTool> =
            if internet_access_allowed(exec_settings.as_ref()) {
                search_settings.as_ref().and_then(|s| {
                    if s.browser_use_enabled {
                        s.browser_use_api_key
                            .clone()
                            .filter(|k| !k.is_empty())
                            .map(|key| {
                                tracing::info!("browser-use tool enabled");
                                BrowserUseTool::new(key)
                            })
                    } else {
                        tracing::info!("browser-use tool disabled (toggle is off)");
                        None
                    }
                })
            } else {
                tracing::info!("browser-use tool disabled (internet access is off)");
                None
            };

        // Create Daytona tool
        let daytona_tool: Option<DaytonaTool> = if internet_access_allowed(exec_settings.as_ref()) {
            search_settings.as_ref().and_then(|s| {
                if s.daytona_enabled {
                    s.daytona_api_key
                        .clone()
                        .filter(|k| !k.is_empty())
                        .map(|key| {
                            tracing::info!("Daytona sandbox tool enabled");
                            let workspace =
                                exec_settings.as_ref().and_then(|s| s.workspace_dir.clone());
                            DaytonaTool::new(key, workspace)
                        })
                } else {
                    tracing::info!("Daytona tool disabled (toggle is off)");
                    None
                }
            })
        } else {
            tracing::info!("Daytona tool disabled (internet access is off)");
            None
        };

        // Resolve the git service started earlier: a cache hit is already an
        // `Arc`, a freshly spawned one is awaited and then cached for the
        // next agent build on this workspace (AGE-240).
        let git_was_attempted = git_service_pending.is_some();
        let git_service_ready: Option<std::sync::Arc<GitService>> = match git_service_pending {
            Some(PendingGitService::Cached(service)) => Some(service),
            Some(PendingGitService::Spawned(handle)) => match handle.await {
                Ok(Ok(service)) => {
                    let service = std::sync::Arc::new(service);
                    if let Some(workspace_dir) = exec_settings
                        .as_ref()
                        .and_then(|s| s.workspace_dir.as_ref())
                    {
                        let key = canonical_workspace_key(workspace_dir);
                        WORKSPACE_SERVICES_CACHE.lock().entry(key).or_default().git =
                            Some(service.clone());
                    }
                    #[cfg(test)]
                    WORKSPACE_GIT_SERVICE_BUILDS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Some(service)
                }
                Ok(Err(e)) => {
                    tracing::warn!(
                        error = ?e,
                        "Failed to initialize git tools (workspace may not be a git repository)"
                    );
                    None
                }
                Err(e) => {
                    tracing::warn!(error = ?e, "Git service init task panicked");
                    None
                }
            },
            None => None,
        };

        // Create git tools from the resolved service.
        let git_tools: Option<GitTools> = if let Some(service) = git_service_ready {
            if let Some(workspace_dir) = exec_settings
                .as_ref()
                .and_then(|s| s.workspace_dir.as_ref())
            {
                let approval_mode = exec_settings
                    .as_ref()
                    .map(|s| s.approval_mode.clone())
                    .unwrap_or_default();
                let approvals = pending_approvals.clone().unwrap_or_else(|| {
                    std::sync::Arc::new(parking_lot::Mutex::new(
                        crate::models::execution_approval_store::PendingApprovalsState::new(),
                    ))
                });

                tracing::info!(workspace = %workspace_dir, "Git tools enabled");
                Some((
                    GitStatusTool::new(service.clone()),
                    GitDiffTool::new(service.clone()),
                    GitLogTool::new(service.clone()),
                    GitAddTool::new(service.clone(), approval_mode.clone(), approvals.clone()),
                    GitCreateBranchTool::new(
                        service.clone(),
                        approval_mode.clone(),
                        approvals.clone(),
                    ),
                    GitSwitchBranchTool::new(
                        service.clone(),
                        approval_mode.clone(),
                        approvals.clone(),
                    ),
                    GitCommitTool::new(service.clone(), approval_mode.clone(), approvals.clone()),
                    GitMergeTool::new(service, approval_mode, approvals),
                ))
            } else {
                tracing::error!("git_service_ready exists but workspace_dir is None");
                None
            }
        } else if git_was_attempted {
            // Failure (not a git repo, git missing, task panic) was already
            // logged above when resolving `git_service_ready`.
            None
        } else {
            if exec_settings
                .as_ref()
                .map(|s| s.git_enabled)
                .unwrap_or(false)
            {
                tracing::info!("Git tools skipped: no workspace directory configured");
            } else {
                tracing::info!("Git tools disabled by execution settings");
            }
            None
        };

        // Memory tools: an explicit store wins; else the signed-in synced
        // store the process installed (AGE-2543); else the `.mv2` service
        // wrapped as a store; else no memory tools.
        let memory_store: Option<std::sync::Arc<dyn crate::memory::MemoryStore>> = memory_store
            .or_else(crate::memory::sync::service::installed_store)
            .or_else(|| {
                #[cfg(feature = "memory")]
                {
                    memory_service.as_ref().map(|mem_svc| {
                        std::sync::Arc::new(
                            crate::memory::mv2::Mv2MemoryStore::new(mem_svc.clone())
                                .with_saved_secrets(secret_values.clone()),
                        ) as std::sync::Arc<dyn crate::memory::MemoryStore>
                    })
                }
                #[cfg(not(feature = "memory"))]
                {
                    None
                }
            });
        #[cfg(not(feature = "memory"))]
        let _ = &memory_service;
        // A delegated worker has a fabric connection; only the root recalls.
        let root_memory_store = memory_store.clone().filter(|_| fabric_transport.is_none());
        let memory_author = caller_spec
            .as_ref()
            .map(|spec| spec.agent.name.clone())
            .unwrap_or_else(|| "agent".to_string());
        let (remember_tool, save_skill_tool, search_memory_tool): (
            Option<RememberTool>,
            Option<SaveSkillTool>,
            Option<SearchMemoryTool>,
        ) = if let Some(store) = memory_store {
            let has_embeddings = embedding_service.is_some();
            tracing::info!(semantic_search = has_embeddings, "Memory tools enabled");
            let workspace_dir = exec_settings
                .as_ref()
                .and_then(|s| s.workspace_dir.as_ref())
                .map(std::path::PathBuf::from);
            (
                Some(RememberTool::new(
                    store.clone(),
                    embedding_service.clone(),
                    conversation_id.clone(),
                    memory_author,
                )),
                Some(SaveSkillTool::new(store.clone(), embedding_service.clone())),
                Some(SearchMemoryTool::new(
                    store,
                    embedding_service.clone(),
                    skill_service.clone(),
                    workspace_dir,
                )),
            )
        } else {
            tracing::info!("Memory tools disabled: no memory store available");
            (None, None, None)
        };

        // read_skill tool — always available
        let read_skill_tool = ReadSkillTool::new(
            exec_settings
                .as_ref()
                .and_then(|s| s.workspace_dir.as_deref())
                .map(std::path::Path::new),
            user_home.as_deref(),
        )
        .with_team_skill(team_skill);

        // Chart tool is always available (inline charts); its save_path
        // writes only with filesystem writes on, asking first (AGE-534).
        let chart_tool: Option<CreateChartTool> = Some(match &output_writes {
            Some((service, mode, approvals)) => CreateChartTool::new(theme_colors)
                .with_save_path(service.clone())
                .with_write_approval(mode.clone(), approvals.clone())
                .with_output_root(output_root.clone()),
            None => CreateChartTool::new(theme_colors),
        });

        // Typst compile tool: writes a PDF, so only with filesystem writes
        // on (a workspace and the approval store), asking first (AGE-534).
        #[cfg(feature = "math-render")]
        let typst_tool: Option<CompileTypstTool> =
            output_writes.as_ref().map(|(service, mode, approvals)| {
                tracing::info!("Typst compile tool enabled");
                CompileTypstTool::new(service.clone())
                    .with_write_approval(mode.clone(), approvals.clone())
                    .with_output_root(output_root.clone())
            });

        // Code execution tool (Monty and optional Docker fallback)
        let execute_code_tool: Option<ExecuteCodeTool> = if exec_settings
            .as_ref()
            .map(|s| s.execute_code_enabled)
            .unwrap_or(false)
        {
            tracing::info!("Code execution tool enabled");
            let sandbox_config = SandboxConfig {
                timeout_secs: exec_settings
                    .as_ref()
                    .map(|s| s.timeout_seconds as u64)
                    .unwrap_or(30),
                network: !exec_settings
                    .as_ref()
                    .map(|s| s.network_isolation)
                    .unwrap_or(true),
                workspace_path: exec_settings.as_ref().and_then(|s| s.workspace_dir.clone()),
                docker_host: exec_settings.as_ref().and_then(|s| s.docker_host.clone()),
                allow_docker_fallback: exec_settings
                    .as_ref()
                    .map(|s| s.docker_code_execution_enabled)
                    .unwrap_or(false),
                max_output_bytes: exec_settings
                    .as_ref()
                    .map(|s| s.max_output_bytes.min(4096))
                    .unwrap_or(4096),
                ..SandboxConfig::default()
            };
            let manager = std::sync::Arc::new(SandboxManager::new(sandbox_config));
            Some(ExecuteCodeTool::new(manager))
        } else {
            tracing::info!("Code execution tool disabled by execution settings");
            None
        };

        // Read-only view of the user's terminal (AGE-577). The tmux panes
        // only when the setting is on and there is a pane to read right now,
        // so a machine without tmux never shows the model a tool that cannot
        // work. The desktop's embedded tabs (AGE-583) whenever the host has
        // them: tabs are opened and shared long after the agent is built,
        // so the tool is always offered there and checks each tab's access
        // at call time; with nothing shared it only says so.
        // Running a command in a tab the human shared as read + run
        // (AGE-584): the desktop's embedded tabs only, and only with an
        // approval store to ask through, since every command is approved
        // by the human whatever the approval mode.
        let terminal_run_tool: Option<TerminalRunTool> =
            match (&embedded_terminals, &pending_approvals) {
                (Some(tabs), Some(approvals)) => Some(TerminalRunTool::new(
                    tabs.clone(),
                    approvals.clone(),
                    exec_settings.as_ref().map_or_else(
                        || {
                            crate::settings::models::ExecutionSettingsModel::default()
                                .max_output_bytes
                        },
                        |s| s.max_output_bytes,
                    ),
                )),
                _ => None,
            };

        let terminal_read_tool: Option<TerminalReadTool> = {
            use crate::services::terminal::{TerminalSource, TerminalSources, TmuxSource};
            let mut sources: Vec<std::sync::Arc<dyn TerminalSource>> = Vec::new();
            // First, so the tab the user focused last is the default target.
            sources.extend(embedded_terminals);
            if exec_settings.as_ref().is_some_and(|s| s.terminal_access) {
                let tmux = TmuxSource::new();
                if tmux.list().await.is_empty() {
                    tracing::info!("Terminal read: no tmux terminals to read");
                } else {
                    sources.push(std::sync::Arc::new(tmux));
                }
            }
            let max_output_bytes = exec_settings.as_ref().map_or_else(
                || crate::settings::models::ExecutionSettingsModel::default().max_output_bytes,
                |s| s.max_output_bytes,
            );
            match sources.len() {
                0 => None,
                1 => {
                    tracing::info!("Terminal read tool enabled");
                    sources
                        .pop()
                        .map(|source| TerminalReadTool::new(source, max_output_bytes))
                }
                _ => {
                    tracing::info!("Terminal read tool enabled (embedded tabs and tmux)");
                    Some(TerminalReadTool::new(
                        std::sync::Arc::new(TerminalSources::new(sources)),
                        max_output_bytes,
                    ))
                }
            }
        };

        // Every worker with a connection to its broker can message its
        // owner, whatever its delegation rights (tree messages, TM-1): a
        // leaf coder has no `invoke_agent` but still has someone to tell.
        let send_message_tool = fabric_transport.clone().map(|transport| {
            SendMessageTool::new(
                transport,
                fabric_owner.unwrap_or_else(|| chatty_fabric::ROOT_NAME.to_string()),
            )
        });

        let tool_availability = ToolAvailability {
            fs_read: fs_read_tools.is_some(),
            doc_retriever: doc_retriever_tool.is_some(),
            fs_write: fs_write_tools.is_some(),
            list_mcp: mcp_mgmt_tools.is_enabled(),
            fetch: fetch_tool.is_some(),
            shell: shell_tools.is_some(),
            git: git_tools.is_some(),
            search: search_tools.is_some(),
            add_attachment: add_attachment_tool.is_some(),
            view_image: view_image_tool.is_some(),
            excel_read: {
                #[cfg(feature = "excel")]
                {
                    excel_read_tool.is_some()
                }
                #[cfg(not(feature = "excel"))]
                {
                    false
                }
            },
            excel_write: {
                #[cfg(feature = "excel")]
                {
                    excel_write_tools.is_some()
                }
                #[cfg(not(feature = "excel"))]
                {
                    false
                }
            },
            docx_read: {
                #[cfg(feature = "docx")]
                {
                    docx_read_tool.is_some()
                }
                #[cfg(not(feature = "docx"))]
                {
                    false
                }
            },
            docx_write: {
                #[cfg(feature = "docx")]
                {
                    docx_write_tool.is_some()
                }
                #[cfg(not(feature = "docx"))]
                {
                    false
                }
            },
            pptx_read: {
                #[cfg(feature = "pptx")]
                {
                    pptx_read_tool.is_some()
                }
                #[cfg(not(feature = "pptx"))]
                {
                    false
                }
            },
            pptx_write: {
                #[cfg(feature = "pptx")]
                {
                    pptx_write_tool.is_some()
                }
                #[cfg(not(feature = "pptx"))]
                {
                    false
                }
            },
            pdf_to_image: {
                #[cfg(feature = "pdf")]
                {
                    pdf_to_image_tool.is_some()
                }
                #[cfg(not(feature = "pdf"))]
                {
                    false
                }
            },
            pdf_info: {
                #[cfg(feature = "pdf")]
                {
                    pdf_info_tool.is_some()
                }
                #[cfg(not(feature = "pdf"))]
                {
                    false
                }
            },
            pdf_extract_text: {
                #[cfg(feature = "pdf")]
                {
                    pdf_extract_text_tool.is_some()
                }
                #[cfg(not(feature = "pdf"))]
                {
                    false
                }
            },
            archive_list: {
                #[cfg(feature = "archive")]
                {
                    archive_list_tool.is_some()
                }
                #[cfg(not(feature = "archive"))]
                {
                    false
                }
            },
            archive_extract: {
                #[cfg(feature = "archive")]
                {
                    archive_extract_tool.is_some()
                }
                #[cfg(not(feature = "archive"))]
                {
                    false
                }
            },
            data_query: {
                #[cfg(feature = "duckdb")]
                {
                    data_query_tools.is_some()
                }
                #[cfg(not(feature = "duckdb"))]
                {
                    false
                }
            },
            compile_typst: {
                #[cfg(feature = "math-render")]
                {
                    typst_tool.is_some()
                }
                #[cfg(not(feature = "math-render"))]
                {
                    false
                }
            },
            execute_code: execute_code_tool.is_some(),
            memory: remember_tool.is_some(),
            search_web: search_web_tool.is_some(),
            #[cfg(feature = "browser")]
            browser: browser_tools.is_some(),
            #[cfg(not(feature = "browser"))]
            browser: false,
            browser_use: browser_use_tool.is_some(),
            daytona: daytona_tool.is_some(),
            publish_module: false, // set below after publish_module_tool is created
            ask_user: false,       // set below alongside publish_module
            terminal: terminal_read_tool.is_some(),
            terminal_run: terminal_run_tool.is_some(),
            agents: role.delegates,
            send_message: send_message_tool.is_some(),
            plan: false, // set below once the profile and settings are known
        };

        // The profile decides what the prompt describes as well as what is
        // registered: a family with no allowed member is gone from the
        // summary entirely.
        let tool_availability = match tool_profile {
            Some(profile) => profile.narrow(&tool_availability),
            None => tool_availability,
        };

        let mut native_tool_names = active_native_tool_names(&tool_availability);
        // A plugin tool's name holds `__`, which no native tool's does; the
        // check is what keeps it that way. Reserving the names keeps an MCP
        // tool from shadowing one.
        for name in crate::tools::plugin_tool::plugin_tool_names(&plugins) {
            if !native_tool_names.insert(name.to_string()) {
                anyhow::bail!("plugin tool `{name}` has the name of another tool of this agent");
            }
        }
        let mcp_tool_info = filter_mcp_tool_info(mcp_tool_info, &native_tool_names);

        // Create list_tools tool (always available)
        let list_tools = ListToolsTool::new_with_config(&tool_availability, mcp_tool_info.clone());

        // Create agent todo protocol tools (always available, scoped to this agent build)
        // A coordinator's work is its team's: its verification passes only
        // once it has delegated (AGE-2179).
        let agent_task_controller = crate::services::AgentTaskController::new()
            .requiring_delegation(
                role.delegates
                    && tool_profile
                        .is_some_and(|profile| profile.name() == tool_profile::COORDINATOR.name()),
            );
        let write_todos_tool = WriteTodosTool::new(agent_task_controller.clone());
        let verify_completion_tool = VerifyCompletionTool::new(agent_task_controller.clone());
        // The todo-plan tools (AGE-2324): a profile that names them (a
        // leader) keeps them; the unprofiled main agent has them only when
        // the `plan` tool group is on. Off, a run cannot spend its calls on
        // a list nobody asked for.
        let offer_plan = match tool_profile {
            Some(profile) => profile.allows(<WriteTodosTool as rig_agent::tool::Tool>::NAME),
            None => exec_settings
                .as_ref()
                .is_some_and(|settings| settings.plan_enabled),
        };

        // Ask-the-user tool: only offered when a frontend is listening for the
        // question, and when execution settings have not turned it off
        // (`chatty-tui --disable ask-user`, e.g. an unattended benchmark
        // harness with no one to answer). The context's own flag carries
        // that switch when a gating host passed no execution settings
        // because every tool group is off. Without a pending store the call
        // would block until it times out, so the model must not see the
        // tool at all.
        let ask_user_tool = (ask_user_enabled
            && exec_settings
                .as_ref()
                .is_none_or(|settings| settings.ask_user_enabled))
        .then(|| pending_clarifications.clone())
        .flatten()
        .map(AskUserTool::new);

        // The broker's local workers exist exactly when a broker does
        // (ADR-0011 C2): one that starts lazily on first use (BI-2,
        // AGE-634), or the connection a worker's broker made for it. Which names there are is the roster's: the specs
        // module settings or a team declare, else every exposed spec
        // (C10, PL-U5).
        let local_agents: Vec<String> = if lazy_broker.is_some() || fabric_transport.is_some() {
            local_agents
        } else {
            Vec::new()
        };

        // Create list_agents tool (registered when the role delegates)
        let mut list_agents_tool = ListAgentsTool::new(remote_agents.clone())
            .with_local_workers(local_agents.iter().cloned())
            .with_spec_dirs(
                exec_settings
                    .as_ref()
                    .and_then(|settings| settings.workspace_dir.as_ref())
                    .map(std::path::PathBuf::from),
                data_dir,
            )
            .with_caller(crate::tools::list_agents_tool::caller_policy(
                lazy_broker.as_ref(),
                caller_spec,
            ));
        // With a broker there is a live participant table to read, not just
        // the settings snapshot (ADR-0011 C5); the tool starts the broker
        // itself on first use.
        if let Some(broker) = lazy_broker.clone() {
            list_agents_tool = list_agents_tool.with_lazy_broker(broker);
        }
        // ... and lists the resumable handles of this conversation only
        // (RC-4, RO-4), the scope `invoke_agent` names to the broker.
        if let Some(id) = conversation_id.as_deref() {
            list_agents_tool =
                list_agents_tool.with_scope(chatty_fabric::ConversationScope::new(id));
        }
        // A delegated worker reads its broker's directory over the
        // connection the broker made, never over loopback (ADR-0020, BI-4).
        if let Some(transport) = fabric_transport.clone() {
            list_agents_tool = list_agents_tool.with_transport(transport);
        }

        // Create invoke_agent tool (registered when the role delegates).
        let mut invoke_agent_tool = InvokeAgentTool::new(remote_agents)
            .with_local_agents(local_agents)
            .with_task_controller(agent_task_controller.clone());
        if let Some(broker) = lazy_broker {
            invoke_agent_tool = invoke_agent_tool.with_lazy_broker(broker);
        }
        // The root names its conversation to its broker, which keeps
        // resumable handles per conversation (RC-4); a worker's broker
        // already knows its run's.
        if let Some(id) = conversation_id.as_deref() {
            invoke_agent_tool =
                invoke_agent_tool.with_conversation(chatty_fabric::ConversationScope::new(id));
        }
        // ... and reaches its local roles over it too; remote agents stay on
        // `A2aClient`.
        if let Some(transport) = fabric_transport {
            invoke_agent_tool = invoke_agent_tool.with_transport(transport);
        }
        invoke_agent_tool = invoke_agent_tool.with_external_agent_warning(
            exec_settings
                .as_ref()
                .is_some_and(|settings| settings.warn_on_external_agent),
        );
        // A question the broker delivers to this agent as a root (EN-2b) is
        // asked on its own `ask_user` surface, so it needs the same store.
        if let Some(pending) = pending_clarifications {
            invoke_agent_tool = invoke_agent_tool.with_clarifications(pending);
        }
        // ... and its execution and write approvals on this agent's own
        // approval stores (AGE-646), which at the root are the human's card.
        if let (Some(execution), Some(write)) = (&pending_approvals, &pending_write_approvals) {
            invoke_agent_tool = invoke_agent_tool.with_approvals(execution.clone(), write.clone());
        }
        // A hosted leader asks the tenant's cap before it delegates
        // (AGE-416); everyone else has no gate and no check.
        if let Some(gate) = spend_gate {
            invoke_agent_tool = invoke_agent_tool.with_spend_gate(gate);
        }
        // What this run has left goes with every call, and a spent budget
        // starts none (DP-3).
        if let Some(budget) = run_budget {
            invoke_agent_tool = invoke_agent_tool.with_run_budget(budget);
        }
        // A `--team` leader records its roles' typed handoffs (TD-2).
        if let Some(ledger) = handoff_ledger {
            invoke_agent_tool = invoke_agent_tool.with_handoff_ledger(ledger);
        }
        // The spec's `[swarm.rounds]` cap (AGE-910), counted here so a lead
        // that keeps its notes in the workspace files each under its round
        // (AGE-1295).
        let round_limit = crate::services::round_limit::RoundLimit::new(
            role.rounds.clone().filter(|_| role.delegates),
        );
        if let (Some(rounds), Some(workspace)) = (
            role.rounds.as_ref().filter(|_| role.delegates),
            exec_settings
                .as_ref()
                .and_then(|s| s.workspace_dir.as_ref()),
        ) && let Some(store) = crate::services::research_notes::NoteStore::new(
            std::path::Path::new(workspace),
            rounds,
            round_limit.clone(),
        ) {
            invoke_agent_tool = invoke_agent_tool.with_note_store(store);
        }
        let invoke_agent_progress_slot = invoke_agent_tool.progress_slot();
        let delegator = role.delegates.then(|| invoke_agent_tool.clone());
        // `best_of` fans out over this same `invoke_agent` (AGE-853).
        let best_of_tool = role
            .best_of
            .clone()
            .filter(|_| role.delegates)
            .map(|config| BestOfTool::new(invoke_agent_tool.clone(), config));

        // Publish module tool (if an MCP server exposes `publish_module`)
        let publish_module_tool: Option<PublishModuleTool> = mcp_tools.as_ref().and_then(|servers| {
            for (_name, tools, sink) in servers {
                if tools.iter().any(|t| &*t.name == "publish_module") {
                    let ws = exec_settings
                        .as_ref()
                        .and_then(|s| s.workspace_dir.clone());
                    tracing::info!(
                        server = %_name,
                        "Creating publish_wasm_module composite tool (backed by MCP publish_module)"
                    );
                    return Some(PublishModuleTool::new(sink.clone(), ws));
                }
            }
            None
        });

        // Update publish_module availability now that we know
        let tool_availability = ToolAvailability {
            publish_module: publish_module_tool.is_some(),
            ask_user: ask_user_tool.is_some(),
            plan: offer_plan,
            ..tool_availability
        };

        // Those two are decided after the narrowing above, so the profile has
        // to reach them too or the preamble describes a tool the collector
        // will not register. Narrowing is idempotent.
        let tool_availability = match tool_profile {
            Some(profile) => profile.narrow(&tool_availability),
            None => tool_availability,
        };

        // Dynamic tool loading: a core up front, the rest in groups the
        // model loads. The loader is built over the tools about to be
        // registered; the catalog it renders goes into the preamble, which
        // then describes only what the first request advertises.
        let tool_loader = (exec_settings.as_ref().map(|s| s.tool_loading)
            == Some(ToolLoading::Dynamic))
        .then(|| {
            let native: Vec<String> = active_native_tool_names(&tool_availability)
                .into_iter()
                .chain(["create_chart".to_string()])
                .filter(|name| tool_profile.is_none_or(|p| p.allows(name)))
                .collect();
            let preload: &[&str] = if answer_file == Some(true) {
                &[ANSWER_GROUP]
            } else {
                &[]
            };
            ToolLoader::new(
                native.iter().map(String::as_str),
                mcp_tool_info.iter().map(|(_, name, _)| name.clone()),
                plugins.iter().map(|plugin| PluginGroup {
                    name: plugin.name.clone(),
                    description: plugin.description.clone(),
                    tools: plugin.tools.iter().map(|tool| tool.name.clone()).collect(),
                }),
                preload,
            )
        });
        let (preamble_tools, preamble_mcp_tools) = match &tool_loader {
            Some(loader) => (
                tool_profile::narrow_availability(&tool_availability, |name| {
                    loader.starts_active(name)
                }),
                mcp_tool_info
                    .iter()
                    .filter(|(_, name, _)| loader.starts_active(name))
                    .cloned()
                    .collect(),
            ),
            None => (tool_availability.clone(), mcp_tool_info.clone()),
        };
        if let Some(loader) = &tool_loader {
            tracing::info!(groups = ?loader.group_names(), "Dynamic tool loading");
        }

        // Build the augmented preamble
        let preamble = preamble_builder::with_run_mode(
            build_preamble(
                &model_config.preamble,
                &model_config.provider_type,
                &preamble_tools,
                &search_settings,
                &mcp_mgmt_tools,
                &preamble_mcp_tools,
                &secret_key_names,
                &role,
                tool_loader.as_ref(),
            ),
            unattended,
        );
        // The workspace's AGENTS.md / CLAUDE.md (and the user's global one),
        // read fresh on every build so an edit applies to the next
        // conversation (AGE-589).
        let workspace_dir = instructions_dir.as_deref().or_else(|| {
            exec_settings
                .as_ref()
                .and_then(|s| s.workspace_dir.as_deref())
                .map(std::path::Path::new)
        });
        let preamble = match crate::services::project_instructions::instructions_section(
            workspace_dir,
            user_home.as_deref(),
        ) {
            Some(section) => format!("{preamble}\n\n{section}"),
            None => preamble,
        };
        // Name the working folder (2026-12-05): the shell starts there and
        // relative paths resolve against it, but nothing told the model, so
        // it guessed the home folder and searched it for the project's files.
        let preamble = match workspace_dir
            .filter(|_| preamble_tools.shell || preamble_tools.fs_read || preamble_tools.fs_write)
        {
            Some(dir) => format!(
                "{preamble}\n\n{}",
                preamble_builder::working_folder_section(dir)
            ),
            None => preamble,
        };

        // Build native tools once (all providers use the same set)
        let native_tools = native_tools!(
            tool_profile: tool_profile,
            list_tools: list_tools,
            write_todos_tool: write_todos_tool,
            verify_completion_tool: verify_completion_tool,
            offer_plan: offer_plan,
            fs_read: fs_read_tools,
            doc_retriever: doc_retriever_tool,
            fs_write: fs_write_tools,
            add_attachment: add_attachment_tool,
            view_image: view_image_tool,
            pdf_to_image: pdf_to_image_tool,
            pdf_info: pdf_info_tool,
            pdf_extract_text: pdf_extract_text_tool,
            mcp_mgmt: mcp_mgmt_tools,
            fetch_tool: fetch_tool,
            shell_tools: shell_tools,
            git_tools: git_tools,
            search_tools: search_tools,
            excel_read: excel_read_tool,
            excel_write: excel_write_tools,
            docx_read: docx_read_tool,
            docx_write: docx_write_tool,
            pptx_read: pptx_read_tool,
            pptx_write: pptx_write_tool,
            archive_list: archive_list_tool,
            archive_extract: archive_extract_tool,
            data_query: data_query_tools,
            chart_tool: chart_tool,
            typst_tool: typst_tool,
            execute_code_tool: execute_code_tool,
            remember_tool: remember_tool,
            save_skill_tool: save_skill_tool,
            search_memory_tool: search_memory_tool,
            read_skill_tool: read_skill_tool,
            search_web_tool: search_web_tool,
            browser_tools: browser_tools,
            browser_use_tool: browser_use_tool,
            daytona_tool: daytona_tool,
            list_agents_tool: role.delegates.then_some(list_agents_tool),
            invoke_agent_tool: role.delegates.then_some(invoke_agent_tool),
            best_of_tool: best_of_tool,
            publish_module_tool: publish_module_tool,
            ask_user_tool: ask_user_tool,
            terminal_read_tool: terminal_read_tool,
            terminal_run_tool: terminal_run_tool,
            send_message_tool: send_message_tool,
            load_tools_tool: tool_loader.clone().map(LoadToolsTool::new),
            plugin_tools: {
                let approvals = crate::tools::plugin_tool::PluginApprovals {
                    pending: pending_approvals.clone(),
                    mode: exec_settings
                        .as_ref()
                        .map(|s| s.approval_mode.clone())
                        .unwrap_or_default(),
                };
                plugins
                    .iter()
                    .flat_map(|plugin| crate::tools::plugin_tool::PluginTool::all(plugin, &approvals))
                    .map(crate::tools::plugin_tool::PluginTool::into_dynamic)
                    .collect()
            },
        );

        // The mid-turn todo reminder (AGE-2189) is for an agent that is
        // offered `write_todos` from the start, by its profile and loader.
        agent_task_controller.set_offers_plan(
            offer_plan
                && tool_loader.as_ref().is_none_or(|loader| {
                    loader.starts_active(<WriteTodosTool as rig_agent::tool::Tool>::NAME)
                }),
        );
        let mut agent = provider_builder::build_provider_agent(
            model_config,
            provider_config,
            &preamble,
            native_tools,
            mcp_tools,
            &native_tool_names,
            agent_task_controller,
            tool_loader,
        )
        .await?;
        agent.run_inbox = run_inbox;
        if let Some(transport) = mid_run_inbox {
            agent.context_shaper.deliver_mid_run_messages(transport);
        }
        agent.delegator = delegator;
        agent.round_limit = round_limit;
        agent.memory_store = root_memory_store;
        agent.plugin_usage = plugins
            .iter()
            .map(|plugin| (plugin.name.clone(), plugin.usage.clone()))
            .collect();
        // What every request carries before any history — the preamble and
        // the tool schemas — is only measurable once the agent exists.
        calibrate_context_shaper(
            &agent.context_shaper,
            &agent.agent,
            &preamble,
            agent.tool_loader.as_ref(),
        )
        .await;
        // Unattended runs compact near the window (the guard's first step):
        // the prose comes from the tool-free utility agent, `git status` from
        // the workspace. Interactive chats keep the stages alone, so nobody
        // waits on a summary call mid-turn — unless their host asks for
        // compaction (a hosted chat that grows long, AGE-2326).
        if unattended || compaction {
            agent.context_shaper.enable_compaction(
                Some(std::sync::Arc::new(
                    crate::services::context_compaction::UtilitySummarizer {
                        agent: agent.utility.clone(),
                        semantics: agent.provider.usage_semantics(),
                        model: agent.model_ref(),
                    },
                )),
                exec_settings
                    .as_ref()
                    .and_then(|s| s.workspace_dir.as_ref())
                    .map(std::path::PathBuf::from),
            );
        }

        tracing::info!(
            workspace = ?exec_settings.as_ref().and_then(|s| s.workspace_dir.as_ref()),
            elapsed_ms = build_started_at.elapsed().as_millis(),
            "Agent build complete"
        );

        Ok(BuiltAgent {
            client: agent,
            shell_session: shell_session_out,
            invoke_agent_progress_slot,
        })
    }

    /// The model this agent's requests are spent on, as a usage line names
    /// it (AGE-682). The utility agent is built on the same model.
    pub fn model_ref(&self) -> crate::models::token_usage::ModelRef {
        crate::models::token_usage::ModelRef {
            provider: self.provider.clone(),
            model_id: self.model_id.clone(),
        }
    }

    /// The provider this agent is built against — the seam usage semantics
    /// (AGE-212) and, later, per-provider auth are derived from.
    pub fn provider(&self) -> crate::settings::models::providers_store::ProviderType {
        self.provider.clone()
    }

    /// Whether this agent's model accepts image input, per `ModelConfig`
    /// at build time, unless the provider has since refused an image
    /// ([`Self::images_refused`]). `stream_prompt` uses this to strip
    /// images from a request rather than let the provider 400 on them.
    pub fn supports_images(&self) -> bool {
        self.supports_images
            && !self
                .context_shaper
                .images_refused()
                .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The flag `stream_prompt` sets when the provider refuses a request
    /// for carrying an image (AGE-2178), which makes this agent text-only
    /// from then on.
    pub fn images_refused(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        self.context_shaper.images_refused()
    }
}

/// Tell the context guard what every request of `agent` carries before any
/// history: the preamble and the tool schemas, counted the way the guard
/// counts history. The schemas are read back from the built agent because
/// that is the only place their provider-facing form exists. A failure to
/// read them leaves the base at the preamble alone, which only makes the
/// guard more lenient. Under dynamic tool loading the loader learns every
/// registered schema's size and keeps the base at the ones it advertises.
async fn calibrate_context_shaper(
    shaper: &ContextShaper,
    agent: &Agent,
    preamble: &str,
    tool_loader: Option<&ToolLoader>,
) {
    let counter = shaper.counter();
    let preamble_tokens = counter.count_preamble(preamble);
    let per_tool: std::collections::BTreeMap<String, usize> = match agent
        .tool_definitions(None)
        .await
    {
        Ok(definitions) => definitions
            .iter()
            .map(|definition| {
                (
                    definition.name.to_string(),
                    counter.count(&definition.name)
                        + counter.count(&definition.description)
                        + counter.count(&definition.parameters.to_string()),
                )
            })
            .collect(),
        Err(e) => {
            tracing::warn!(error = %e, "Context guard: could not read tool definitions; base is the preamble alone");
            Default::default()
        }
    };
    let tool_tokens: usize = per_tool.values().sum();
    match tool_loader {
        Some(loader) => loader.calibrate(shaper, preamble_tokens, per_tool),
        None => shaper.set_base_tokens(preamble_tokens + tool_tokens),
    }
    tracing::debug!(
        preamble_tokens,
        tool_tokens,
        context_window = shaper.context_window(),
        history_budget = shaper.history_budget(0),
        "Context guard calibrated"
    );
}

#[cfg(test)]
mod tests {
    use super::mcp_helpers::filter_mcp_tool_info;
    use super::tool_registry::{ToolAvailability, active_native_tool_names};

    #[test]
    fn internet_access_needs_execution_settings_with_fetch_on() {
        use crate::settings::models::ExecutionSettingsModel;
        assert!(!super::internet_access_allowed(None));
        let on = ExecutionSettingsModel {
            fetch_enabled: true,
            ..Default::default()
        };
        assert!(super::internet_access_allowed(Some(&on)));
        let off = ExecutionSettingsModel {
            fetch_enabled: false,
            ..Default::default()
        };
        assert!(!super::internet_access_allowed(Some(&off)));
    }

    #[test]
    fn active_native_tool_names_always_includes_read_skill() {
        let names = active_native_tool_names(&ToolAvailability::default());
        assert!(
            names.contains("read_skill"),
            "read_skill must always be reserved to prevent MCP conflicts"
        );
        assert!(names.contains("list_tools"));
        assert!(
            !names.contains("list_agents"),
            "only an agent that delegates has the agent tools (DP-1)"
        );
    }

    #[test]
    fn active_native_tool_names_includes_search_tools() {
        let names = active_native_tool_names(&ToolAvailability {
            search: true,
            ..Default::default()
        });

        assert!(names.contains("list_tools"));
        assert!(names.contains("search_code"));
        assert!(names.contains("find_files"));
        assert!(names.contains("find_definition"));
    }

    /// `ask_user` only exists when a frontend is listening, so it must be
    /// reserved conditionally rather than unconditionally like `read_skill`.
    #[test]
    fn active_native_tool_names_reserves_ask_user_only_when_available() {
        assert!(!active_native_tool_names(&ToolAvailability::default()).contains("ask_user"));
        assert!(
            active_native_tool_names(&ToolAvailability {
                ask_user: true,
                ..Default::default()
            })
            .contains("ask_user")
        );
    }

    #[test]
    fn filter_mcp_tool_info_skips_native_and_mcp_duplicates() {
        let reserved = active_native_tool_names(&ToolAvailability {
            search: true,
            ..Default::default()
        });

        let filtered = filter_mcp_tool_info(
            vec![
                (
                    "server-a".to_string(),
                    "search_code".to_string(),
                    "Conflicts with native tool".to_string(),
                ),
                (
                    "server-a".to_string(),
                    "custom_lookup".to_string(),
                    "Unique MCP tool".to_string(),
                ),
                (
                    "server-b".to_string(),
                    "custom_lookup".to_string(),
                    "Duplicate MCP tool".to_string(),
                ),
            ],
            &reserved,
        );

        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].0, "server-a");
        assert_eq!(filtered[0].1, "custom_lookup");
    }

    /// Tool names an Ollama agent (built without network or credentials)
    /// sends, for a context with no execution settings — what a gating host
    /// passes when every tool group is off — and a clarification store.
    async fn tool_names_without_exec_settings(ask_user_enabled: bool) -> Vec<String> {
        tool_names_with(ask_user_enabled, None).await
    }

    /// [`tool_names_without_exec_settings`], with the host's embedded
    /// terminals (AGE-583) when given.
    async fn tool_names_with(
        ask_user_enabled: bool,
        embedded_terminals: Option<std::sync::Arc<dyn crate::services::terminal::TerminalSource>>,
    ) -> Vec<String> {
        use super::{AgentBuildContext, AgentClient, AgentServices};
        use crate::models::clarification_store::ClarificationStore;
        use crate::settings::models::models_store::ModelConfig;
        use crate::settings::models::providers_store::{ProviderConfig, ProviderType};

        let _ = crate::init_repositories();
        let ctx = AgentBuildContext {
            pending_clarifications: Some(ClarificationStore::new().get_pending_clarifications()),
            pending_approvals: Some(
                crate::models::execution_approval_store::ExecutionApprovalStore::new()
                    .get_pending_approvals(),
            ),
            ask_user_enabled,
            embedded_terminals,
            ..AgentBuildContext::from_services(AgentServices::default())
        };
        let built = AgentClient::from_model_config_with_tools(
            &ModelConfig::new(
                "m".to_string(),
                "M".to_string(),
                ProviderType::Ollama,
                "llama3.2".to_string(),
            ),
            &ProviderConfig::new("Ollama".to_string(), ProviderType::Ollama),
            ctx,
        )
        .await
        .expect("agent builds without network access");
        built
            .client
            .agent
            .tool_definitions(None)
            .await
            .expect("tool definitions resolve")
            .into_iter()
            .map(|definition| definition.name.to_string())
            .collect()
    }

    /// A store on the build context alone (no `memory_service`) is enough
    /// for the three memory tools.
    #[tokio::test]
    async fn a_memory_store_on_the_context_gives_the_memory_tools() {
        use super::{AgentBuildContext, AgentClient, AgentServices};
        use crate::memory::{InMemoryStore, MemoryStore};
        use crate::settings::models::models_store::ModelConfig;
        use crate::settings::models::providers_store::{ProviderConfig, ProviderType};

        let _ = crate::init_repositories();
        let build = |ctx: AgentBuildContext| async {
            let built = AgentClient::from_model_config_with_tools(
                &ModelConfig::new(
                    "m".to_string(),
                    "M".to_string(),
                    ProviderType::Ollama,
                    "llama3.2".to_string(),
                ),
                &ProviderConfig::new("Ollama".to_string(), ProviderType::Ollama),
                ctx,
            )
            .await
            .expect("agent builds without network access");
            built
                .client
                .agent
                .tool_definitions(None)
                .await
                .expect("tool definitions resolve")
                .into_iter()
                .map(|definition| definition.name.to_string())
                .collect::<Vec<_>>()
        };

        let store = std::sync::Arc::new(InMemoryStore::new());
        let with = build(
            AgentBuildContext::from_services(AgentServices::default())
                .with_memory_store(store.clone() as std::sync::Arc<dyn MemoryStore>),
        )
        .await;
        for name in ["remember", "search_memory", "save_skill"] {
            assert!(with.iter().any(|n| n == name), "{name} missing: {with:?}");
        }

        let without = build(AgentBuildContext::from_services(AgentServices::default())).await;
        for name in ["remember", "search_memory", "save_skill"] {
            assert!(!without.iter().any(|n| n == name), "{name} present");
        }
    }

    /// AGE-2324: the main agent is not offered the todo-plan tools unless the
    /// `plan` tool group is on. Without execution settings it is off.
    #[tokio::test]
    async fn the_main_agent_has_no_todo_tools_by_default() {
        let names = tool_names_without_exec_settings(true).await;
        assert!(!names.contains(&"write_todos".to_string()), "{names:?}");
        assert!(
            !names.contains(&"verify_completion".to_string()),
            "{names:?}"
        );
    }

    /// Disabling every tool group and `ask-user` leaves the agent with no
    /// execution settings; the context's own flag must still keep
    /// `ask_user` away from the model.
    #[tokio::test]
    async fn ask_user_follows_the_context_flag_without_exec_settings() {
        assert!(
            tool_names_without_exec_settings(true)
                .await
                .contains(&"ask_user".to_string())
        );
        assert!(
            !tool_names_without_exec_settings(false)
                .await
                .contains(&"ask_user".to_string())
        );
    }

    /// AGE-583: a host with embedded terminals (the desktop) always gets
    /// `terminal_read`, since tabs are shared after the agent is built; the
    /// tool itself refuses a tab that is not shared. Without them (and with
    /// `terminal_access` off) there is no tool at all.
    #[tokio::test]
    async fn embedded_terminals_always_offer_terminal_read() {
        use crate::services::terminal::{Region, TerminalInfo, TerminalSource, TerminalText};

        struct NoTabs;
        #[async_trait::async_trait]
        impl TerminalSource for NoTabs {
            async fn list(&self) -> Vec<TerminalInfo> {
                Vec::new()
            }
            async fn read(&self, id: &str, _: Region) -> anyhow::Result<TerminalText> {
                anyhow::bail!("no terminal `{id}`")
            }
        }

        let terminal_read = "terminal_read".to_string();
        let terminal_run = "terminal_run".to_string();
        let with_tabs = tool_names_with(true, Some(std::sync::Arc::new(NoTabs))).await;
        assert!(with_tabs.contains(&terminal_read));
        // AGE-584: so does `terminal_run`, for tabs shared as read + run.
        assert!(with_tabs.contains(&terminal_run));
        let without = tool_names_with(true, None).await;
        assert!(!without.contains(&terminal_read));
        assert!(!without.contains(&terminal_run));
    }

    /// The two requests an agent built with `user_home` sends when its model
    /// calls `read_skill` for `x` and then answers: the first request's body,
    /// and the second's, which carries the tool result.
    async fn requests_with_user_home(user_home: Option<std::path::PathBuf>) -> (String, String) {
        use super::{AgentBuildContext, AgentClient, AgentServices};
        use crate::settings::models::models_store::ModelConfig;
        use crate::settings::models::providers_store::{ProviderConfig, ProviderType};
        use crate::testing::fake_model::{FakeDaemon, Reply, Script};
        use futures::StreamExt;

        const MODEL: &str = "age-590-model";
        let _ = crate::init_repositories();
        let daemon = FakeDaemon::scripted(Script::new().route(
            MODEL,
            [
                Reply::tool_call("read_skill", serde_json::json!({"name": "x"})),
                Reply::text("done"),
            ],
        ));
        let model = ModelConfig::new(
            MODEL.to_string(),
            MODEL.to_string(),
            ProviderType::OpenRouter,
            MODEL.to_string(),
        );
        let provider = ProviderConfig::new("Hive".to_string(), ProviderType::OpenRouter)
            .with_api_key("lease-token".to_string())
            .with_base_url(daemon.base_url());
        let ctx = AgentBuildContext {
            user_home,
            ..AgentBuildContext::from_services(AgentServices::default())
        };
        let built = AgentClient::from_model_config_with_tools(&model, &provider, ctx)
            .await
            .expect("the agent builds");
        let mut stream = built.client.agent.prompt("go").max_turns(3).stream();
        while let Some(item) = stream.next().await {
            item.expect("the run streams");
        }
        let requests = daemon.requests();
        assert_eq!(requests.len(), 2, "the read_skill call, then the answer");
        (
            String::from_utf8_lossy(&requests[0].body).into_owned(),
            String::from_utf8_lossy(&requests[1].body).into_owned(),
        )
    }

    /// AGE-590: the global AGENTS.md and the global skills are the
    /// `user_home`'s. With `None` (a multi-tenant host) neither reaches the
    /// model, however they are asked for; with a home both do.
    #[tokio::test]
    async fn global_instructions_and_skills_come_only_from_user_home() {
        const INSTRUCTIONS: &str = "AGE590_GLOBAL_INSTRUCTIONS";
        const SKILL: &str = "AGE590_GLOBAL_SKILL";
        let home = tempfile::tempdir().expect("a fake home");
        std::fs::create_dir_all(home.path().join(".agents/skills/x")).unwrap();
        std::fs::write(home.path().join(".agents/AGENTS.md"), INSTRUCTIONS).unwrap();
        std::fs::write(home.path().join(".agents/skills/x/SKILL.md"), SKILL).unwrap();

        let (first, second) = requests_with_user_home(None).await;
        assert!(!first.contains(INSTRUCTIONS), "no global section: {first}");
        assert!(
            !second.contains(SKILL),
            "read_skill finds no global skill: {second}"
        );
        assert!(second.contains("Skill not found"), "{second}");

        let (first, second) = requests_with_user_home(Some(home.path().to_path_buf())).await;
        assert!(
            first.contains(INSTRUCTIONS),
            "the home's AGENTS.md: {first}"
        );
        assert!(second.contains(SKILL), "the home's skill: {second}");
    }

    /// A broker that offers no transport: it only makes `local_agents`
    /// addressable, so `list_agents` lists them from their specs.
    struct IdleBroker;

    #[async_trait::async_trait]
    impl crate::services::lazy_broker::LazyBroker for IdleBroker {
        fn bound_sockets(&self) -> Vec<std::path::PathBuf> {
            Vec::new()
        }
    }

    /// The `list_agents` result an agent built with `data_dir` gets back for
    /// a roster of one local agent, `age1134-spec`.
    async fn list_agents_result_with_data_dir(data_dir: Option<std::path::PathBuf>) -> String {
        use super::{AgentBuildContext, AgentClient, AgentServices};
        use crate::settings::models::models_store::ModelConfig;
        use crate::settings::models::providers_store::{ProviderConfig, ProviderType};
        use crate::testing::fake_model::{FakeDaemon, Reply, Script};
        use futures::StreamExt;

        const MODEL: &str = "age-1134-model";
        let _ = crate::init_repositories();
        let daemon = FakeDaemon::scripted(Script::new().route(
            MODEL,
            [
                Reply::tool_call("list_agents", serde_json::json!({})),
                Reply::text("done"),
            ],
        ));
        let model = ModelConfig::new(
            MODEL.to_string(),
            MODEL.to_string(),
            ProviderType::OpenRouter,
            MODEL.to_string(),
        );
        let provider = ProviderConfig::new("Hive".to_string(), ProviderType::OpenRouter)
            .with_api_key("lease-token".to_string())
            .with_base_url(daemon.base_url());
        let ctx = AgentBuildContext {
            data_dir,
            local_agents: vec!["age1134-spec".to_string()],
            lazy_broker: Some(std::sync::Arc::new(IdleBroker)),
            ..AgentBuildContext::from_services(AgentServices::default())
        };
        let built = AgentClient::from_model_config_with_tools(&model, &provider, ctx)
            .await
            .expect("the agent builds");
        let mut stream = built.client.agent.prompt("go").max_turns(3).stream();
        while let Some(item) = stream.next().await {
            item.expect("the run streams");
        }
        let requests = daemon.requests();
        assert_eq!(requests.len(), 2, "the list_agents call, then the answer");
        String::from_utf8_lossy(&requests[1].body).into_owned()
    }

    /// AGE-1134: the installed specs `list_agents` describes are the
    /// `data_dir`'s. With `None` (a multi-tenant host) the operator's spec
    /// text never reaches the model; with a data dir it does.
    #[tokio::test]
    async fn list_agents_reads_specs_only_from_data_dir() {
        const DESCRIPTION: &str = "AGE1134_OPERATOR_SPEC_DESCRIPTION";
        let data = tempfile::tempdir().expect("a fake data dir");
        let agents = data.path().join("chatty").join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(
            agents.join("age1134-spec.toml"),
            format!("[agent]\nname = \"age1134-spec\"\ndescription = \"{DESCRIPTION}\"\n"),
        )
        .unwrap();

        let without = list_agents_result_with_data_dir(None).await;
        assert!(
            without.contains("age1134-spec"),
            "the roster name still lists: {without}"
        );
        assert!(
            !without.contains(DESCRIPTION),
            "no data-dir spec: {without}"
        );

        let with = list_agents_result_with_data_dir(Some(data.path().to_path_buf())).await;
        assert!(with.contains(DESCRIPTION), "the data dir's spec: {with}");
    }

    /// Tool names an Ollama agent is built with when filesystem writes are
    /// `writes_on` in a temp workspace, with or without a write-approval
    /// store (AGE-534).
    #[cfg(feature = "math-render")]
    async fn tool_names_for_writes(writes_on: bool, with_store: bool) -> Vec<String> {
        use super::{AgentBuildContext, AgentClient, AgentServices};
        use crate::models::write_approval_store::WriteApprovalStore;
        use crate::settings::models::execution_settings::ExecutionSettingsModel;
        use crate::settings::models::models_store::ModelConfig;
        use crate::settings::models::providers_store::{ProviderConfig, ProviderType};

        let _ = crate::init_repositories();
        let workspace = tempfile::tempdir().expect("a workspace");
        let ctx = AgentBuildContext {
            pending_write_approvals: with_store
                .then(|| WriteApprovalStore::new().get_pending_approvals()),
            ..AgentBuildContext::from_services(AgentServices {
                exec_settings: Some(ExecutionSettingsModel {
                    workspace_dir: Some(workspace.path().to_string_lossy().into_owned()),
                    filesystem_write_enabled: writes_on,
                    fetch_enabled: false,
                    ..ExecutionSettingsModel::default()
                }),
                ..AgentServices::default()
            })
        };
        let built = AgentClient::from_model_config_with_tools(
            &ModelConfig::new(
                "m".to_string(),
                "M".to_string(),
                ProviderType::Ollama,
                "llama3.2".to_string(),
            ),
            &ProviderConfig::new("Ollama".to_string(), ProviderType::Ollama),
            ctx,
        )
        .await
        .expect("agent builds without network access");
        built
            .client
            .agent
            .tool_definitions(None)
            .await
            .expect("tool definitions resolve")
            .into_iter()
            .map(|definition| definition.name.to_string())
            .collect()
    }

    /// AGE-534: `compile_typst` writes, so it is registered only with
    /// filesystem writes on *and* a write-approval store to ask through
    /// (fail closed, like `write_file`); `create_chart` is always there for
    /// inline charts.
    #[cfg(feature = "math-render")]
    #[tokio::test]
    async fn compile_typst_needs_writes_and_an_approval_store() {
        let typst = "compile_typst".to_string();
        let chart = "create_chart".to_string();

        let on = tool_names_for_writes(true, true).await;
        assert!(on.contains(&typst), "{on:?}");
        assert!(on.contains(&"write_file".to_string()), "{on:?}");
        assert!(on.contains(&chart));

        let off = tool_names_for_writes(false, true).await;
        assert!(!off.contains(&typst), "{off:?}");
        assert!(off.contains(&chart), "{off:?}");

        let no_store = tool_names_for_writes(true, false).await;
        assert!(!no_store.contains(&typst), "{no_store:?}");
        assert!(!no_store.contains(&"write_file".to_string()));
        assert!(no_store.contains(&chart));
    }

    /// An Ollama agent (no network, no credentials) built with these run
    /// flags.
    async fn built_with_flags(unattended: bool, compaction: bool) -> super::BuiltAgent {
        use super::{AgentBuildContext, AgentClient, AgentServices};
        use crate::settings::models::models_store::ModelConfig;
        use crate::settings::models::providers_store::{ProviderConfig, ProviderType};

        let _ = crate::init_repositories();
        let ctx = AgentBuildContext {
            unattended,
            compaction,
            ..AgentBuildContext::from_services(AgentServices::default())
        };
        AgentClient::from_model_config_with_tools(
            &ModelConfig::new(
                "m".to_string(),
                "M".to_string(),
                ProviderType::Ollama,
                "llama3.2".to_string(),
            ),
            &ProviderConfig::new("Ollama".to_string(), ProviderType::Ollama),
            ctx,
        )
        .await
        .expect("agent builds without network access")
    }

    /// AGE-2326: a host asks for compaction in a chat somebody watches;
    /// unattended runs keep it; an ordinary chat still has none.
    #[tokio::test]
    async fn compaction_is_on_for_unattended_runs_and_hosts_that_ask() {
        let compacts = |built: super::BuiltAgent| built.client.context_shaper.compaction_enabled();
        assert!(!compacts(built_with_flags(false, false).await), "default");
        assert!(compacts(built_with_flags(false, true).await), "host asks");
        assert!(compacts(built_with_flags(true, false).await), "unattended");
    }

    /// AGE-2326: the prompt tokens a model call reports reach the agent's
    /// context guard, which learns their ratio to what it counted.
    #[tokio::test]
    async fn reported_prompt_tokens_teach_the_context_guard() {
        use super::{AgentBuildContext, AgentClient, AgentServices};
        use crate::settings::models::models_store::ModelConfig;
        use crate::settings::models::providers_store::{ProviderConfig, ProviderType};
        use crate::testing::fake_model::{FakeDaemon, Reply, Script};
        use futures::StreamExt;

        async fn ratio_after(reported: u64) -> f64 {
            const MODEL: &str = "age-2326-model";
            let _ = crate::init_repositories();
            let daemon = FakeDaemon::scripted(Script::new().route(
                MODEL,
                [
                    Reply::Usage {
                        input: reported,
                        output: 5,
                        cache_read: 0,
                    },
                    Reply::text("done"),
                ],
            ));
            let model = ModelConfig::new(
                MODEL.to_string(),
                MODEL.to_string(),
                ProviderType::OpenRouter,
                MODEL.to_string(),
            );
            let provider = ProviderConfig::new("Hive".to_string(), ProviderType::OpenRouter)
                .with_api_key("lease-token".to_string())
                .with_base_url(daemon.base_url());
            let built = AgentClient::from_model_config_with_tools(
                &model,
                &provider,
                AgentBuildContext::from_services(AgentServices::default()),
            )
            .await
            .expect("the agent builds");
            let mut stream = built.client.agent.prompt("go").max_turns(1).stream();
            while let Some(item) = stream.next().await {
                item.expect("the run streams");
            }
            built.client.context_shaper.prompt_ratio()
        }

        assert_eq!(ratio_after(10).await, 1.0, "under our count: no change");
        assert_eq!(ratio_after(10_000_000).await, 4.0, "far over: capped");
    }
}
