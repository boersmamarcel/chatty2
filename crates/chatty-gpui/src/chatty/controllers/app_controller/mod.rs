use gpui::*;
use gpui_component::ActiveTheme;
use gpui_component::resizable::ResizableState;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;
use tracing::{debug, error, info, warn};

use crate::MemoryInitSignal;
use crate::chatty::models::token_usage::TokenUsage;
use crate::chatty::models::{
    Conversation, ConversationsStore, GlobalStreamManager, MessageFeedback, StreamManagerEvent,
    StreamStatus, TurnOutcome,
};
use crate::chatty::services::{AgentTaskSnapshot, generate_title};
use crate::chatty::token_budget::{
    GlobalTokenBudget, check_pressure, compute_snapshot_background, extract_user_message_text,
    gather_snapshot_inputs, summarize_oldest_half,
};
use crate::chatty::views::chat_input::{ChatInputEvent, ModelOption, SkillEntry};
use crate::chatty::views::chat_view::ChatViewEvent;
use crate::chatty::views::message_types::{
    ApprovalState, ClarificationState, SystemTrace, ThinkingState, ToolCallBlock, ToolCallState,
    ToolSource, TraceItem,
};
use crate::chatty::views::sidebar_view::SidebarEvent;
use crate::chatty::views::{ChatView, SidebarView};
use crate::settings::models::TokenTrackingSettings;
use crate::settings::models::execution_settings::ExecutionSettingsModel;
use crate::settings::models::models_store::{ModelConfig, ModelsModel};
use crate::settings::models::providers_store::ProviderModel;
use crate::settings::models::training_settings::TrainingSettingsModel;
use crate::settings::models::{AgentConfigEvent, AgentConfigNotifier, GlobalAgentConfigNotifier};
use crate::settings::models::{GlobalModelsNotifier, ModelsNotifierEvent};
use chatty_core::exporters::jsonl_exporter::{
    SftExportOptions, append_jsonl_with_dedup, conversation_to_dpo_jsonl, conversation_to_sft_jsonl,
};
use chatty_core::exporters::{ExportRun, export_run};
use chatty_core::factories::AgentClient;
use chatty_core::factories::agent_factory::{AgentBuildContext, AgentServices};
use chatty_core::repositories::{ConversationData, ConversationRepository};
use chatty_core::session::{
    AgentSession, AgentSessionConfig, SessionEvent, TurnInput, TurnKind, turn_transport,
};

mod background_ops;
mod cloud_ops;
mod conversation_ops;
mod conversation_ops_modify;
mod export_ops;
mod hive_followups_ops;
mod hive_push_ops;
mod hive_sync_ops;
mod message_ops;
mod message_ops_internals;
mod slash_commands;

pub(crate) use conversation_ops_modify::handoff_offered;

/// The local roster's names (PL-U5) for a
/// conversation whose own effective workspace is `workspace` (its own
/// working directory when it has one, else the shared default — the same
/// value the caller already resolved for its `exec_settings`, AGE-719).
/// `None` without module settings.
///
/// The names come back empty, with a loud `error!`, when a broker/gateway
/// is already running but was built for a *different* workspace
/// (`chatty_core::agent_spec::roster_workspace_matches`): the point of
/// AGE-719 is that a conversation must never claim an agent the live
/// broker cannot actually reach, even momentarily while the broker has not
/// caught up with a workspace change yet. No broker running yet is not a
/// disagreement — its own resolved roster is the best guess available
/// until one starts (the lazy broker, BI-2/AGE-634, builds on first use).
///
/// They also come back empty when no broker is published at all, or none
/// could serve them on this platform: a name listed without one fails
/// every delegation (AGE-759).
pub(crate) fn gateway_and_roster(cx: &App, workspace: Option<&Path>) -> Option<Vec<String>> {
    gateway_and_roster_from(cx, workspace, dirs::data_dir().as_deref())
}

/// [`gateway_and_roster`] with the data directory given rather than the
/// platform's, so a test can see a "global" spec (`<data dir>/chatty/agents/`)
/// without touching the real one (AGE-814).
pub(crate) fn gateway_and_roster_from(
    cx: &App,
    workspace: Option<&Path>,
    data_dir: Option<&Path>,
) -> Option<Vec<String>> {
    let m = cx.try_global::<crate::settings::models::ModuleSettingsModel>()?;
    if !crate::settings::models::agent_specs::broker_reachable(cx) {
        return Some(Vec::new());
    }
    let discovered = cx.try_global::<crate::settings::models::DiscoveredModulesModel>();
    let broker_is_live = discovered.is_some_and(|d| d.gateway.is_some());
    let broker_workspace = discovered.and_then(|d| d.gateway_workspace.as_deref());
    if !chatty_core::agent_spec::roster_workspace_matches(
        workspace,
        broker_workspace,
        broker_is_live,
    ) {
        error!(
            conversation_workspace = ?workspace,
            broker_workspace = ?broker_workspace,
            "conversation workspace and the running broker's roster workspace disagree; \
             listing no local agents rather than one the broker cannot reach"
        );
        return Some(Vec::new());
    }
    Some(m.roster_names_from(workspace, data_dir))
}

/// Wait for the memory service to finish initializing (with a timeout), then return it.
///
/// Returns `None` if memory is disabled in settings, if init failed, or if the
/// timeout expires. This prevents a race condition where conversations are created
/// before the `MemoryService` global has been set.
pub(crate) async fn await_memory_service(
    cx: &gpui::AsyncApp,
) -> Option<crate::chatty::services::MemoryService> {
    // Check if memory is enabled in settings — if not, short-circuit
    let memory_enabled = cx
        .update(|cx| {
            cx.try_global::<crate::settings::models::ExecutionSettingsModel>()
                .map(|s| s.memory_enabled)
                .unwrap_or(true)
        })
        .unwrap_or(true);

    if !memory_enabled {
        info!("await_memory_service: memory disabled by settings");
        return None;
    }

    // Grab the watch receiver (set synchronously in main.rs before the window opens)
    let receiver = cx
        .update(|cx| cx.try_global::<MemoryInitSignal>().map(|s| s.0.clone()))
        .ok()
        .flatten();

    if let Some(mut rx) = receiver
        && !*rx.borrow()
    {
        info!("await_memory_service: waiting for memory init signal");
        // Timeout is intentional: fail-open. If memory init stalls or fails,
        // we proceed without memory tools rather than blocking the user.
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            rx.wait_for(|ready| *ready),
        )
        .await;
    }

    // Now try to read the global (may still be None if init failed)
    let result = cx
        .update(|cx| {
            cx.try_global::<crate::chatty::services::MemoryService>()
                .cloned()
        })
        .ok()
        .flatten();

    if result.is_some() {
        info!("await_memory_service: MemoryService available");
    } else {
        warn!("await_memory_service: MemoryService NOT available (init failed or not set)");
    }

    result
}

/// Read the EmbeddingService from globals if available.
fn get_embedding_service(cx: &gpui::AsyncApp) -> Option<chatty_core::services::EmbeddingService> {
    cx.update(|cx| {
        cx.try_global::<chatty_core::services::EmbeddingService>()
            .cloned()
    })
    .ok()
    .flatten()
}

/// The workspace directory from the execution settings, if one is set.
fn workspace_dir_setting(cx: &App) -> Option<PathBuf> {
    cx.try_global::<ExecutionSettingsModel>()
        .and_then(|s| s.workspace_dir.as_ref().map(PathBuf::from))
}

/// Read the SkillService from globals.
///
/// The global is set at startup (keyword-only) and replaced with an embedding-aware
/// version once the EmbeddingService is initialised. Falls back to constructing a
/// keyword-only service if the global is absent (e.g. in tests).
fn get_skill_service(cx: &gpui::AsyncApp) -> chatty_core::services::SkillService {
    cx.update(|cx| {
        cx.try_global::<chatty_core::services::SkillService>()
            .cloned()
    })
    .ok()
    .flatten()
    .unwrap_or_else(|| {
        warn!("SkillService global not found, falling back to keyword-only service");
        chatty_core::services::SkillService::new(None)
    })
}

fn normalize_workspace_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn normalize_workspace_string(path: &str) -> String {
    normalize_workspace_path(Path::new(path))
        .to_string_lossy()
        .to_string()
}

/// Whether the conversation's agent needs rebuilding because the effective
/// workspace directory (per-conversation override, else the global setting)
/// differs from the one the agent was built with. Both sides are
/// canonicalised before comparing so a raw setting string and an
/// already-canonical stored value don't look different when they resolve to
/// the same directory — e.g. a symlinked directory, or `/tmp` on macOS
/// (finding F1, AGE-215).
fn agent_workspace_needs_refresh(agent_dir: Option<&Path>, effective_dir: Option<&Path>) -> bool {
    agent_dir.map(normalize_workspace_path) != effective_dir.map(normalize_workspace_path)
}

/// The desktop's session policy: settings by value from the global, the
/// desktop recovery table, and the loop guard on (AGE-195).
pub(super) fn desktop_session_config(cx: &App) -> AgentSessionConfig {
    AgentSessionConfig {
        execution_settings: cx.global::<ExecutionSettingsModel>().clone(),
        surface: chatty_core::services::StreamSurface::Desktop,
        loop_guard: true,
    }
}

/// A desktop session: [`desktop_session_config`], pricing usage lines at
/// the model roster's current prices (AGE-682), so a delegated worker on
/// another model is priced at that model's rates.
pub(super) fn desktop_session(cx: &App) -> AgentSession {
    let mut session = AgentSession::new(desktop_session_config(cx));
    if let Some(models) = cx.try_global::<ModelsModel>() {
        session.set_price_book(models.price_book());
    }
    session
}

async fn rebuild_conversation_agent(conv_id: &str, cx: &gpui::AsyncApp) -> anyhow::Result<()> {
    let conv_id = conv_id.to_string();

    let (model_config, provider_config) = cx
        .update(|cx| {
            let model_id = cx
                .global::<ConversationsStore>()
                .get_conversation(&conv_id)
                .map(|c| c.model_id().to_string())?;
            let models = cx.global::<ModelsModel>();
            let providers = cx.global::<ProviderModel>();
            let model_config = models.get_model(&model_id).cloned()?;
            let provider_config = providers
                .providers()
                .iter()
                .find(|p| p.provider_type == model_config.provider_type)
                .cloned()?;
            Some((model_config, provider_config))
        })
        .map_err(|e| anyhow::anyhow!(e.to_string()))?
        .ok_or_else(|| anyhow::anyhow!("Missing model/provider config for conversation rebuild"))?;

    let mcp_service = cx
        .update(|cx| cx.global::<crate::chatty::services::McpService>().clone())
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;

    let mcp_tools = chatty_core::services::gather_mcp_tools(&mcp_service).await;

    let (
        exec_settings,
        shell_session,
        user_secrets,
        theme_colors,
        search_settings,
        built_workspace_dir,
    ) = cx
        .update(|cx| {
            let mut settings = cx
                .global::<crate::settings::models::ExecutionSettingsModel>()
                .clone();
            let conv = cx.global::<ConversationsStore>().get_conversation(&conv_id);
            if let Some(working_dir) = conv.and_then(|c| c.working_dir()) {
                settings.workspace_dir = Some(
                    normalize_workspace_path(working_dir)
                        .to_string_lossy()
                        .to_string(),
                );
            }
            let built_workspace_dir = settings
                .workspace_dir
                .as_ref()
                .map(|dir| normalize_workspace_path(Path::new(dir)));
            let isolation_changed = conv
                .and_then(|c| c.shell_session())
                .map(|s| s.network_isolation() != settings.network_isolation)
                .unwrap_or(false);
            let workspace_changed = conv
                .and_then(|c| c.shell_session())
                .map(|sess| {
                    sess.workspace_dir()
                        .map(|dir| normalize_workspace_path(Path::new(dir)))
                        != built_workspace_dir
                })
                .unwrap_or(false);
            let session = conv.and_then(|c| c.shell_session()).and_then(|s| {
                if !isolation_changed && !workspace_changed {
                    Some(s)
                } else {
                    info!(
                        conv_id = %conv_id,
                        isolation_changed,
                        workspace_changed,
                        "Shell session replaced due to settings change"
                    );
                    None
                }
            });
            let secrets = cx
                .global::<crate::settings::models::UserSecretsModel>()
                .as_env_pairs();
            let colors = extract_theme_chart_colors(cx);
            let search_cfg = cx
                .try_global::<crate::settings::models::SearchSettingsModel>()
                .cloned();
            (
                Some(settings),
                session,
                secrets,
                Some(colors),
                search_cfg,
                built_workspace_dir,
            )
        })
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;

    let memory_service = await_memory_service(cx).await;
    let embedding_service = get_embedding_service(cx);
    let skill_service = get_skill_service(cx);
    let local_agents = cx
        .update(|cx| gateway_and_roster(cx, built_workspace_dir.as_deref()))
        .map_err(|e| warn!(error = ?e, "Failed to read module gateway port"))
        .ok()
        .flatten();
    // The broker starts itself on this call if it has not already (BI-2,
    // AGE-634).
    let lazy_broker = cx
        .update(|cx| {
            cx.try_global::<crate::settings::models::DiscoveredModulesModel>()
                .and_then(|m| m.lazy_broker.clone())
        })
        .ok()
        .flatten();
    let remote_agents = cx
        .update(|cx| {
            cx.try_global::<chatty_core::settings::models::extensions_store::ExtensionsModel>()
                .map(|m| m.a2a_agent_configs())
                .unwrap_or_default()
        })
        .unwrap_or_default();

    // The rebuilt agent keeps raising its requests on this conversation's
    // own session stores (AGE-272).
    let ctx = AgentBuildContext {
        mcp_tools,
        shell_session,
        theme_colors,
        conversation_id: Some(conv_id.clone()),
        embedded_terminals: crate::chatty::views::terminal::registry::embedded_terminal_source(cx),
        ..AgentBuildContext::from_services(AgentServices {
            exec_settings,
            user_secrets,
            memory_service,
            skill_service: Some(skill_service),
            search_settings,
            embedding_service,
            lazy_broker,
            local_agents: local_agents.unwrap_or_default(),
            remote_agents,
            // Not built from a spec, so no plugins (PL-U2).
            plugin_host: Default::default(),
        })
    };
    let Some(ctx) = cx
        .update(|cx| {
            cx.global::<ConversationsStore>()
                .get_session(&conv_id)
                .map(|session| session.build_context(ctx))
        })
        .map_err(|e| anyhow::anyhow!(e.to_string()))?
    else {
        warn!(
            conv_id = %conv_id,
            "Conversation not found during agent rebuild — skipping"
        );
        return Ok(());
    };

    let built_agent =
        AgentClient::from_model_config_with_tools(&model_config, &provider_config, ctx).await?;

    cx.update_global::<ConversationsStore, _>(|store, cx| {
        // The settings the tools were built with are the session's too.
        let config = desktop_session_config(cx);
        let Some(session) = store.get_session_mut(&conv_id) else {
            warn!(
                conv_id = %conv_id,
                "Conversation not found during agent rebuild — skipping"
            );
            return;
        };
        session.set_config(config);
        if session.install_agent(built_agent, &model_config, built_workspace_dir) {
            info!(conv_id = %conv_id, "Agent successfully rebuilt with updated tool set");
        } else {
            warn!(
                conv_id = %conv_id,
                "Conversation not found during agent rebuild — skipping"
            );
        }
    })
    .map_err(|e| anyhow::anyhow!(e.to_string()))?;

    Ok(())
}

/// Ticket for the newest `refresh_chat_input_skills` call.
///
/// The scan runs off the main thread, so two refreshes in flight at once —
/// boot's, and the one a conversation load or a working-directory change
/// raises for its own workspace — can finish in either order. Only the result
/// carrying the current ticket reaches the picker, so a slow earlier scan
/// can't overwrite a newer workspace's skills.
static SKILLS_REFRESH_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Global state to hold the main ChattyApp entity
pub type GlobalChattyApp = crate::global_entity::GlobalWeakEntity<ChattyApp>;

/// "Sync my existing conversations", asked from the settings window: create
/// every local conversation on the account (AGE-2096).
pub fn request_sync_existing_conversations(cx: &mut App) {
    let Some(app) = cx
        .try_global::<GlobalChattyApp>()
        .and_then(|global| global.try_upgrade())
    else {
        return;
    };
    app.update(cx, |app, cx| app.sync_existing_conversations(cx));
}

pub struct ChattyApp {
    pub chat_view: Entity<ChatView>,
    pub sidebar_view: Entity<SidebarView>,
    /// Drag state for the sidebar/chat-view split, so long filenames in the
    /// file tree (AGE-476) aren't stuck truncated behind a fixed-width
    /// panel. Mirrors `ChatView::artifact_split`.
    pub sidebar_split: Entity<ResizableState>,
    conversation_repo: Arc<dyn ConversationRepository>,
    is_ready: bool,
    /// Held while a conversation is being created; prevents concurrent creations.
    /// Automatically dropped (and thus "cleared") when the task completes.
    active_create_task: Option<Task<anyhow::Result<String>>>,
    /// Keeps the AgentConfigNotifier entity alive for the app's lifetime so that
    /// GlobalAgentConfigNotifier's WeakEntity remains upgradeable.
    _mcp_notifier: Entity<AgentConfigNotifier>,
    /// Tool-call IDs whose ToolCallBlocks are visualised via the sub-agent
    /// progress channel (`invoke_agent`) instead of the main trace.
    active_invoke_agent_ids: std::collections::HashSet<String>,
    /// Per conversation: the messages sent while its turn was streaming,
    /// run one turn at a time once it ends (AGE-482).
    mailboxes:
        std::collections::HashMap<String, chatty_core::session::Mailbox<message_ops::QueuedSend>>,
    /// Conversations whose running turn takes a message in at its next
    /// step (AGE-2329); a message sent to any other waits for the turn.
    steering: std::collections::HashSet<String>,
    /// Per conversation: the shell whose background tasks report here
    /// (AGE-2363).
    background_shells: std::collections::HashMap<
        String,
        std::sync::Weak<chatty_core::services::shell_service::ShellSession>,
    >,
    /// Every live agent across conversations, for the footer chip and its
    /// panel (TB-6, AGE-748).
    pub running_agents: Entity<crate::chatty::views::running_agents::RunningAgentsModel>,
    /// Pulls of the conversation list from the Hive account (AGE-2088).
    hive_sync: hive_sync_ops::HiveSyncState,
    /// Pushes of device-held conversations to the account (AGE-2096).
    hive_push: hive_push_ops::HivePushState,
}

impl ChattyApp {
    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        conversation_repo: Arc<dyn ConversationRepository>,
    ) -> Self {
        crate::boot_timing::checkpoint("chattyapp_new_start");
        // Initialize global conversations model if not already done
        if !cx.has_global::<ConversationsStore>() {
            let mut store = ConversationsStore::new();
            // Hosted conversations authenticate as the Hive sign-in (AGE-835).
            // A session installed later reaches the store from
            // `install_hive_session` instead.
            store.set_hosted_auth(
                crate::settings::controllers::extensions_controller::hive_session(cx),
            );
            cx.set_global(store);
        }

        // Create views
        let chat_view = cx.new(|cx| ChatView::new(window, cx));
        let sidebar_view = cx.new(|cx| SidebarView::new(window, cx));

        // Create the agent config notifier and keep the strong entity alive in ChattyApp
        // so GlobalAgentConfigNotifier's WeakEntity remains upgradeable for the app's lifetime.
        let mcp_notifier = cx.new(|_cx| AgentConfigNotifier::new());
        cx.set_global(GlobalAgentConfigNotifier::new(mcp_notifier.downgrade()));

        // The overview listens to the StreamManager itself; the app redraws
        // only when the footer chip's numbers move (TB-6).
        let running_agents = cx.new(crate::chatty::views::running_agents::RunningAgentsModel::new);
        cx.subscribe(&running_agents, |_, _, _event, cx| cx.notify())
            .detach();

        let app = Self {
            running_agents,
            chat_view,
            sidebar_view,
            sidebar_split: cx.new(|_| ResizableState::default()),
            conversation_repo,
            is_ready: false,
            active_create_task: None,
            _mcp_notifier: mcp_notifier,
            active_invoke_agent_ids: std::collections::HashSet::new(),
            mailboxes: std::collections::HashMap::new(),
            steering: std::collections::HashSet::new(),
            background_shells: std::collections::HashMap::new(),
            hive_sync: hive_sync_ops::HiveSyncState::with_notify_memory(),
            hive_push: hive_push_ops::HivePushState::default(),
        };

        // Store entity in global state for later access
        let app_weak = cx.entity().downgrade();
        if !cx.has_global::<GlobalChattyApp>() {
            cx.set_global(GlobalChattyApp::new(app_weak));
        } else {
            cx.update_global::<GlobalChattyApp, _>(|global, _| {
                global.entity = Some(app_weak);
            });
        }

        // Set up callbacks
        app.setup_callbacks(cx);
        Self::start_hive_sync(window, cx);
        Self::start_cloud_frames(cx);

        // Initialize chat input with available models
        app.initialize_models(cx);
        crate::boot_timing::checkpoint("chattyapp_new_done");

        // is_ready is set by load_conversations_after_models_ready() once disk load completes.
        // Do NOT create an initial conversation here — ConversationsStore is always empty at
        // this point because disk loading hasn't happened yet. Creating one here causes a race
        // condition where a blank conversation appears instead of the user's history.

        app
    }

    /// Load conversations after models and providers are ready
    /// This should be called from main.rs after both models and providers have been loaded
    pub fn load_conversations_after_models_ready(&self, cx: &mut Context<Self>) {
        info!("Starting conversation load");
        self.load_conversations(cx);
    }

    /// Set up all event subscriptions between components
    ///
    /// All entity-to-entity communication uses EventEmitter/cx.subscribe():
    /// 1. SidebarView emits SidebarEvent → ChattyApp handles
    /// 2. ChatInputState emits ChatInputEvent → ChattyApp handles
    /// 3. AgentConfigNotifier emits AgentConfigEvent → ChattyApp handles
    /// 4. ModelsNotifier emits ModelsNotifierEvent → ChattyApp refreshes picker
    /// 5. StreamManager emits StreamManagerEvent → ChattyApp handles
    /// 6. ChatView emits ChatViewEvent → ChattyApp handles
    fn setup_callbacks(&self, cx: &mut Context<Self>) {
        // SUBSCRIPTION 1: SidebarView events
        cx.subscribe(
            &self.sidebar_view,
            |app, _sidebar, event: &SidebarEvent, cx| match event {
                SidebarEvent::NewChat => {
                    app.start_new_conversation(cx);
                }
                SidebarEvent::OpenSettings => {
                    cx.defer(|cx| {
                        use crate::settings::controllers::SettingsView;
                        SettingsView::open_or_focus_settings_window(cx);
                    });
                }
                SidebarEvent::SelectConversation(conv_id) => {
                    app.load_conversation(conv_id, cx);
                }
                SidebarEvent::DeleteConversation(conv_id) => {
                    app.delete_conversation(conv_id, cx);
                }
                SidebarEvent::ExportConversation(conv_id) => {
                    app.export_conversation_markdown(conv_id, cx);
                }
                SidebarEvent::MoveConversation(conv_id) => {
                    app.confirm_handoff(conv_id, cx);
                }
                SidebarEvent::KeepConversationLocal(conv_id) => {
                    app.keep_conversation_local(conv_id, cx);
                }
                SidebarEvent::RenameConversation(conv_id, title) => {
                    app.rename_conversation(conv_id, title.clone(), cx);
                }
                SidebarEvent::ToggleCollapsed(collapsed) => {
                    // Optional: Could save collapsed state to settings here
                    debug!(collapsed = collapsed, "Sidebar toggled");
                }
                SidebarEvent::OpenFile(path, root) => {
                    // AGE-480: the sidebar's Files-mode tree asked to open a
                    // file — the artifact panel still owns tabs, buffers and
                    // presentation, exactly as when AGE-476 opened one from
                    // the (now removed) in-panel tree.
                    let source = crate::chatty::views::transcript::read_artifact_source(path);
                    let workspace = Some(root.display().to_string());
                    let artifact_view = app.chat_view.read(cx).artifact_view().clone();
                    artifact_view.update(cx, |view, cx| {
                        view.open_from_sidebar(path.clone(), source, workspace, cx);
                    });
                }
                SidebarEvent::FileOp(op, root) => {
                    // Keep the artifact panel's own open tabs/buffers in step
                    // with what the sidebar tree just did on disk (create,
                    // rename, delete, drag-move) — same bookkeeping AGE-476
                    // did when the tree lived in the panel.
                    let workspace = Some(root.display().to_string());
                    let artifact_view = app.chat_view.read(cx).artifact_view().clone();
                    artifact_view.update(cx, |view, cx| {
                        view.apply_file_op(op.clone(), workspace, cx);
                    });
                }
                SidebarEvent::LoadMore => {
                    let sidebar = app.sidebar_view.clone();
                    sidebar.update(cx, |sidebar, cx| {
                        let store = cx.global::<ConversationsStore>();
                        let total = store.count();
                        let convs = store.list_recent_metadata(sidebar.visible_limit());
                        debug!(
                            conv_count = convs.len(),
                            total = total,
                            limit = sidebar.visible_limit(),
                            "Load More: Reloading conversations with new limit"
                        );
                        sidebar.set_conversations(convs, cx);
                        sidebar.set_total_count(total);
                    });
                }
            },
        )
        .detach();

        // SUBSCRIPTION 2: ChatInputState events
        let chat_input_state = self.chat_view.read(cx).chat_input_state().clone();
        cx.subscribe(
            &chat_input_state,
            |app, _input, event: &ChatInputEvent, cx| match event {
                ChatInputEvent::Send {
                    message,
                    attachments,
                    terminal_context,
                    context_blocks,
                } => {
                    debug!(message = %message, attachment_count = attachments.len(), "ChatInputEvent::Send received");
                    // Intercept arg-based slash commands before sending to LLM.
                    if app.try_handle_arg_slash_command(message.trim(), cx) {
                        return;
                    }
                    app.send_message(
                        message.clone(),
                        attachments.clone(),
                        terminal_context.clone(),
                        context_blocks.clone(),
                        cx,
                    );
                }
                ChatInputEvent::ModelChanged(model_id) => {
                    debug!(model_id = %model_id, "ChatInputEvent::ModelChanged received");
                    // Defer capability update to avoid re-entering ChatInputState
                    let chat_view = app.chat_view.clone();
                    let mid = model_id.clone();
                    cx.defer(move |cx| {
                        let capabilities = cx
                            .global::<ModelsModel>()
                            .get_model(&mid)
                            .map(|m| (m.supports_images, m.supports_pdf))
                            .unwrap_or((false, false));

                        chat_view.update(cx, |view, cx| {
                            view.chat_input_state().update(cx, |state, _cx| {
                                state.set_capabilities(capabilities.0, capabilities.1);
                            });
                        });
                    });
                    app.change_conversation_model(model_id.clone(), cx);
                }
                ChatInputEvent::Stop => {
                    debug!("ChatInputEvent::Stop received");
                    app.stop_stream(cx);
                }
                ChatInputEvent::SlashCommandSelected(command) => {
                    debug!(command = %command, "ChatInputEvent::SlashCommandSelected received");
                    app.handle_slash_command(command.clone(), cx);
                }
                ChatInputEvent::WorkingDirChanged(dir) => {
                    debug!(dir = ?dir, "ChatInputEvent::WorkingDirChanged received");
                    app.change_conversation_working_dir(dir.clone(), cx);
                }
                ChatInputEvent::SlashMenuOpened => {
                    app.refresh_skills_for_current_dir(cx);
                }
            },
        )
        .detach();

        // SUBSCRIPTION 3: McpNotifier events — rebuild agent when MCP servers change
        if let Some(notifier) = cx
            .try_global::<GlobalAgentConfigNotifier>()
            .and_then(|g| g.try_upgrade())
        {
            cx.subscribe(
                &notifier,
                |this, _notifier, event: &AgentConfigEvent, cx| {
                    if matches!(event, AgentConfigEvent::RebuildRequired) {
                        // A stale workspace-scoped service (AGE-240) must not
                        // survive a settings change that could invalidate it.
                        chatty_core::factories::agent_factory::invalidate_workspace_services_cache(
                        );
                        this.rebuild_active_agent(cx);
                    }
                },
            )
            .detach();
        }

        // SUBSCRIPTION 4: ModelsNotifier — refresh chat-input picker when models change
        if let Some(notifier) = cx
            .try_global::<GlobalModelsNotifier>()
            .and_then(|g| g.get())
        {
            cx.subscribe(
                &notifier,
                |this, _notifier, event: &ModelsNotifierEvent, cx| {
                    if matches!(
                        event,
                        ModelsNotifierEvent::ModelsReady | ModelsNotifierEvent::ModelsChanged
                    ) {
                        this.refresh_chat_input_models(cx);
                    }
                },
            )
            .detach();
        }

        // SUBSCRIPTION 5: StreamManager events — decoupled UI updates
        if let Some(manager) = cx.try_global::<GlobalStreamManager>().and_then(|g| g.get()) {
            cx.subscribe(&manager, |app, _mgr, event: &StreamManagerEvent, cx| {
                app.handle_stream_manager_event(event, cx);
            })
            .detach();
        }

        // SUBSCRIPTION 6: ChatView events — feedback persistence
        cx.subscribe(
            &self.chat_view,
            |app, _chat_view, event: &ChatViewEvent, cx| match event {
                ChatViewEvent::FeedbackChanged {
                    history_index,
                    feedback,
                } => {
                    app.handle_feedback_changed(*history_index, feedback.clone(), cx);
                }
                ChatViewEvent::SendQueuedNow(id) => {
                    debug!(?id, "ChatViewEvent::SendQueuedNow received");
                    app.send_queued_now(*id, cx);
                }
                ChatViewEvent::ContinueHere => app.continue_here(cx),
                ChatViewEvent::ResumeTurn => app.resume_turn(cx),
                ChatViewEvent::StartNewConversation => app.start_new_conversation(cx),
                ChatViewEvent::WithdrawQueued(id) => {
                    debug!(?id, "ChatViewEvent::WithdrawQueued received");
                    app.withdraw(*id, cx);
                }
                ChatViewEvent::MoveToBackground => {
                    app.move_to_background(cx);
                }
                ChatViewEvent::StopBackgroundTask(id) => app.stop_background_task(id, cx),
                ChatViewEvent::RegenerateMessage { history_index } => {
                    app.handle_regeneration(*history_index, cx);
                }
                ChatViewEvent::BrowserControlChanged {
                    item,
                    streaming,
                    taken,
                    url,
                } => {
                    app.handle_browser_control_changed(
                        (**item).clone(),
                        *streaming,
                        *taken,
                        url.clone(),
                        cx,
                    );
                }
            },
        )
        .detach();
    }

    /// Initialize chat input with available models (and skills for the workspace).
    fn initialize_models(&self, cx: &mut Context<Self>) {
        self.refresh_chat_input_models(cx);
        self.refresh_skills_for_current_dir(cx);

        // Execution settings load from disk after the window is built, so the
        // scan above runs before the workspace is known and finds global
        // skills only. Rescan once the workspace arrives, and whenever it
        // changes.
        let mut last_workspace = workspace_dir_setting(cx);
        cx.observe_global::<ExecutionSettingsModel>(move |app, cx| {
            let workspace = workspace_dir_setting(cx);
            if workspace != last_workspace {
                last_workspace = workspace;
                app.refresh_skills_for_current_dir(cx);
            }
        })
        .detach();
    }

    /// Rescan skills for the chat input's working directory, falling back to
    /// the workspace setting when the conversation has none of its own.
    fn refresh_skills_for_current_dir(&self, cx: &mut Context<Self>) {
        let dir = self
            .chat_view
            .read(cx)
            .chat_input_state()
            .read(cx)
            .working_dir()
            .cloned()
            .or_else(|| workspace_dir_setting(cx));
        self.refresh_chat_input_skills(dir.as_deref(), cx);
    }

    /// Push the current `ModelsModel` into the chat-input model picker.
    fn refresh_chat_input_models(&self, cx: &mut Context<Self>) {
        let chat_view = self.chat_view.clone();

        let Some(models_model) = cx.try_global::<ModelsModel>() else {
            return;
        };

        let models_list: Vec<ModelOption> = models_model
            .models()
            .iter()
            .map(|m| ModelOption::new(m.id.clone(), m.name.clone(), m.provider_type.clone()))
            .collect();

        // The model marked default in Settings → Models & Providers, falling
        // back to the first in the list when nothing is marked.
        let default_model_id = models_model
            .default_model()
            .map(|m| m.id.clone())
            .or_else(|| models_list.first().map(|model| model.id.clone()));

        let selected_capabilities = {
            let selected_id = chat_view
                .read(cx)
                .chat_input_state()
                .read(cx)
                .selected_model()
                .map(|m| m.id.clone());
            let id_for_caps = selected_id
                .filter(|id| models_list.iter().any(|m| &m.id == id))
                .or_else(|| default_model_id.clone());
            id_for_caps
                .and_then(|id| {
                    models_model
                        .get_model(&id)
                        .map(|m| (m.supports_images, m.supports_pdf))
                })
                .unwrap_or((false, false))
        };

        chat_view.update(cx, |view, cx| {
            view.chat_input_state().update(cx, |state, cx| {
                state.set_available_models(models_list, default_model_id, cx);
                state.set_capabilities(selected_capabilities.0, selected_capabilities.1);
            });
        });
    }

    /// Load filesystem skills for `workspace_dir` (and the global skills dir)
    /// and push them into the chat-input picker so they appear in the `/` menu.
    ///
    /// The directory walk runs in a spawned task rather than inline. This is
    /// called from `ChattyApp::new`, so scanning here would put filesystem I/O
    /// on the window-construction path and delay the first frame by however
    /// long the user's skills directories take to read (AGE-161). The picker
    /// simply populates a frame or two later.
    fn refresh_chat_input_skills(&self, workspace_dir: Option<&Path>, cx: &mut Context<Self>) {
        let skill_service = cx
            .try_global::<chatty_core::services::SkillService>()
            .cloned()
            .unwrap_or_else(|| chatty_core::services::SkillService::new(None));

        let workspace_dir = workspace_dir.map(Path::to_path_buf);
        let chat_view = self.chat_view.clone();
        let generation = SKILLS_REFRESH_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;

        cx.spawn(async move |_this, cx| {
            crate::boot_timing::checkpoint("skills_scan_start");
            let raw_skills = skill_service.list_all_skills(workspace_dir).await;
            crate::boot_timing::checkpoint("skills_scan_done");

            if SKILLS_REFRESH_GENERATION.load(Ordering::SeqCst) != generation {
                debug!("Discarding a superseded skill listing");
                return;
            }

            let entries: Vec<SkillEntry> = raw_skills
                .into_iter()
                .map(|(name, description)| SkillEntry { name, description })
                .collect();

            debug!(
                count = entries.len(),
                "Refreshed skills for slash-command picker"
            );

            chat_view
                .update(cx, |view, cx| {
                    view.chat_input_state().update(cx, |state, cx| {
                        state.set_available_skills(entries, cx);
                    });
                })
                .map_err(|e| debug!(error = ?e, "Failed to push skills into the chat input"))
                .ok();
        })
        .detach();
    }

    /// Refresh the sidebar with the latest conversation list from the metadata store
    fn refresh_sidebar(&self, cx: &mut Context<Self>) {
        self.sidebar_view.update(cx, |sidebar, cx| {
            let store = cx.global::<ConversationsStore>();
            let total = store.count();
            let convs = store.list_recent_metadata(sidebar.visible_limit());
            sidebar.set_conversations(convs, cx);
            sidebar.set_total_count(total);
        });
    }
}

/// Extract the current theme's chart colors as hex strings.
///
/// These are captured at agent-creation time so that charts saved to disk by the
/// `create_chart` tool match the inline chart appearance in the app.
fn extract_theme_chart_colors(cx: &gpui::App) -> [String; 5] {
    [
        cx.theme().chart_1,
        cx.theme().chart_2,
        cx.theme().chart_3,
        cx.theme().chart_4,
        cx.theme().chart_5,
    ]
    .map(|c| {
        let r = c.to_rgb();
        format!(
            "#{:02x}{:02x}{:02x}",
            (r.r * 255.0) as u8,
            (r.g * 255.0) as u8,
            (r.b * 255.0) as u8
        )
    })
}

// ── Tool source classification ───────────────────────────────────────────────

/// Classify an agent invocation by agent name into a [`ToolSource`].
///
/// Checks the global [`ExtensionsModel`] for non-localhost A2A agents; every
/// other agent is a local spec (PL-U5 — a WASM module is never an agent).
pub(super) fn classify_agent_source(agent_name: &str, cx: &App) -> ToolSource {
    use chatty_core::settings::models::extensions_store::ExtensionsModel;

    // Remote A2A agent with a non-localhost URL?
    if let Some(extensions) = cx.try_global::<ExtensionsModel>()
        && let Some((_, cfg, _)) = extensions
            .all_a2a_agents()
            .into_iter()
            .find(|(_, cfg, _)| cfg.name == agent_name)
    {
        let is_local = crate::chatty::services::url_is_local(&cfg.url);
        if !is_local {
            return ToolSource::ExternalService {
                name: cfg.name.clone(),
            };
        }
    }

    ToolSource::Local
}

#[cfg(test)]
mod tests {
    // Re-import standard #[test] to shadow gpui::test from `use gpui::*`
    use core::prelude::rust_2021::test;

    use super::*;

    #[test]
    fn workspace_refresh_none_vs_none_is_no_refresh() {
        assert!(!agent_workspace_needs_refresh(None, None));
    }

    #[test]
    fn workspace_refresh_some_vs_none_is_refresh() {
        let dir = tempfile::tempdir().unwrap();
        assert!(agent_workspace_needs_refresh(Some(dir.path()), None));
        assert!(agent_workspace_needs_refresh(None, Some(dir.path())));
    }

    #[test]
    fn workspace_refresh_different_directories_is_refresh() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        assert!(agent_workspace_needs_refresh(
            Some(dir_a.path()),
            Some(dir_b.path())
        ));
    }

    #[test]
    fn workspace_refresh_same_canonical_directory_is_no_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let canonical = std::fs::canonicalize(dir.path()).unwrap();
        // Same directory, spelled two different ways: the tempdir's raw path
        // and its already-canonicalised form.
        assert!(!agent_workspace_needs_refresh(
            Some(dir.path()),
            Some(&canonical)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn workspace_refresh_raw_symlink_vs_canonical_target_is_no_refresh() {
        let base = tempfile::tempdir().unwrap();
        let real_dir = base.path().join("real");
        std::fs::create_dir(&real_dir).unwrap();
        let link = base.path().join("link");
        std::os::unix::fs::symlink(&real_dir, &link).unwrap();

        let canonical_real = std::fs::canonicalize(&real_dir).unwrap();

        // `link` (raw, unresolved) and the canonical path of the directory it
        // points to must compare equal — this is the exact F1 regression: a
        // symlinked workspace directory looked different on every send.
        assert!(!agent_workspace_needs_refresh(
            Some(&link),
            Some(&canonical_real)
        ));
    }

    /// A broker published but not started yet, for the roster check.
    struct PendingBroker;

    #[async_trait::async_trait]
    impl chatty_core::services::lazy_broker::LazyBroker for PendingBroker {
        fn bound_sockets(&self) -> Vec<std::path::PathBuf> {
            Vec::new()
        }
    }

    /// With the module runtime off (the default) a conversation still lists
    /// the roster, since the broker serving it is published anyway; with
    /// no broker published it lists none, rather than names every
    /// delegation to would fail (AGE-759).
    #[gpui::test]
    fn roster_follows_the_broker_not_the_module_runtime(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            cx.set_global(crate::settings::models::ModuleSettingsModel {
                enabled: false,
                virtual_agents: vec!["researcher".to_string()],
                ..Default::default()
            });
            cx.set_global(crate::settings::models::DiscoveredModulesModel::default());
            let names = gateway_and_roster(cx, None).expect("module settings exist");
            assert!(names.is_empty(), "no broker published: {names:?}");

            cx.global_mut::<crate::settings::models::DiscoveredModulesModel>()
                .lazy_broker = Some(std::sync::Arc::new(PendingBroker));
            let names = gateway_and_roster(cx, None).expect("module settings exist");
            if cfg!(unix) {
                assert_eq!(names, vec!["researcher".to_string()]);
            } else {
                assert!(names.is_empty(), "no runners on this platform: {names:?}");
            }
        });
    }

    /// AGE-814: the desktop roster sees a spec from the conversation's
    /// workspace (`<workspace>/.chatty/agents/`) *and* a spec from the
    /// platform data directory (`<data dir>/chatty/agents/`) — the same two
    /// places `chatty-tui`'s `/agents` reads, and what the tutorial's "add
    /// the team" step relies on.
    #[gpui::test]
    fn desktop_roster_sees_a_workspace_spec_and_a_global_spec(cx: &mut gpui::TestAppContext) {
        let workspace = tempfile::tempdir().unwrap();
        let data_dir = tempfile::tempdir().unwrap();
        let ws_agents = workspace.path().join(".chatty").join("agents");
        let global_agents = data_dir.path().join("chatty").join("agents");
        std::fs::create_dir_all(&ws_agents).unwrap();
        std::fs::create_dir_all(&global_agents).unwrap();
        std::fs::write(
            ws_agents.join("my-workspace-agent.toml"),
            "[agent]\nname = \"my-workspace-agent\"\n",
        )
        .unwrap();
        std::fs::write(
            global_agents.join("my-global-agent.toml"),
            "[agent]\nname = \"my-global-agent\"\n",
        )
        .unwrap();

        cx.update(|cx| {
            cx.set_global(crate::settings::models::ModuleSettingsModel::default());
            cx.set_global(crate::settings::models::DiscoveredModulesModel {
                lazy_broker: Some(std::sync::Arc::new(PendingBroker)),
                ..Default::default()
            });
            let names = gateway_and_roster_from(cx, Some(workspace.path()), Some(data_dir.path()))
                .expect("module settings exist");
            if cfg!(unix) {
                assert!(
                    names.contains(&"my-workspace-agent".to_string()),
                    "workspace spec missing from the desktop roster: {names:?}"
                );
                assert!(
                    names.contains(&"my-global-agent".to_string()),
                    "global spec missing from the desktop roster: {names:?}"
                );
            } else {
                assert!(names.is_empty(), "no runners on this platform: {names:?}");
            }
        });
    }
}
