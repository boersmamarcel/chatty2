// chatty-gpui — desktop binary entry point.
//
// Responsibilities (in order):
// 1. Set up the Tokio runtime that backs all async work; enter its guard
//    for the entire app lifetime.
// 2. Initialize logging / panic handler.
// 3. Run first-launch installation tasks (see chatty_core::install).
// 4. Boot GPUI and register the globals the first frame reads.
// 5. Construct the `ChattyApp` root entity and open the main window. This
//    draws the first frame synchronously, so it comes before anything that
//    reads a file, touches the network or spawns a task (AGE-161).
// 6. Spawn everything else: the settings / providers / models loads, MCP,
//    extensions, the agent memory service and the auto-updater.
//
// What does NOT live here:
//   - Any view rendering (see `chatty/views/`).
//   - Conversation / message logic (see `chatty/controllers/app_controller/`).
//   - Settings UI (see `settings/views/`).
//   - The auto-update download/install machinery itself (`auto_updater/`).
//
// On Windows release builds the `windows_subsystem = "windows"` attribute
// hides the console window.

// Hide console window on Windows in release builds
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use gpui::*;
use gpui_component::*;
use tracing::{debug, error, info, warn};

mod assets;
mod auto_updater;
pub mod boot_timing;
mod chatty;
pub mod cli_installer;
pub mod global_entity;
mod self_check;
mod settings;
mod startup;

use assets::ChattyAssets;
use auto_updater::AutoUpdater;
use chatty::{ChattyApp, GlobalChattyApp};
use chatty_core::repositories::{ConversationRepository, ConversationSqliteRepository};
use settings::SettingsView;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Upgrade the global weak ChattyApp entity and run a closure on it.
/// No-op if the entity hasn't been registered or has been dropped.
fn with_chatty_app(cx: &mut App, f: impl FnOnce(&mut ChattyApp, &mut Context<ChattyApp>)) {
    if let Some(entity) = cx
        .try_global::<GlobalChattyApp>()
        .and_then(|g| g.try_upgrade())
    {
        entity.update(cx, f);
    }
}

/// Global signal that fires once the agent memory service has finished initializing
/// (successfully or not). Conversation creation awaits this to avoid a race where the
/// agent would be built without memory tools.
///
/// Uses a `watch` channel so that late subscribers (who arrive after init completes)
/// can still observe the `true` state without missing the notification.
pub struct MemoryInitSignal(pub tokio::sync::watch::Receiver<bool>);
impl Global for MemoryInitSignal {}

// Use global singletons from chatty-core
use chatty_core::MCP_UPDATE_SENDER;

/// Flag to prevent theme observer from saving during initialization.
/// This avoids a race condition where the default theme could overwrite
/// the user's saved theme preference before settings are loaded.
static THEME_INIT_COMPLETE: AtomicBool = AtomicBool::new(false);

actions!(
    chatty,
    [
        OpenSettings,
        Quit,
        ToggleSidebar,
        NewConversation,
        PreviousConversation,
        NextConversation,
        DeleteActiveConversation,
        InstallCli,
        ApprovePendingCommand,
        DenyPendingCommand,
        QuickOpenFiles
    ]
);

mod actions;
mod themes;

use actions::register_actions;
#[cfg(target_os = "macos")]
use actions::set_app_menus;
use themes::{apply_theme_from_settings, init_themes};

fn main() {
    // `--self-check` never opens a window: it checks the binary and exits.
    if let Some(code) = self_check::from_args() {
        std::process::exit(code);
    }

    boot_timing::mark_process_start();

    // Initialize error collector layer
    let (error_layer, error_receiver) = chatty::services::ErrorCollectorLayer::new();

    // Initialize structured logging with custom error collector layer
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;

    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer())
        .with(error_layer)
        .with(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive(tracing::Level::INFO.into()),
        )
        .init();

    tracing::info!("Starting Chatty application");
    boot_timing::checkpoint("logging_ready");

    // Initialize Tokio runtime for rig LLM operations
    // rig requires Tokio 1.x runtime for async operations
    let _tokio_runtime = tokio::runtime::Runtime::new().expect("Failed to create Tokio runtime");

    // Enter the runtime context for the entire application
    // This allows async operations to use Tokio's runtime
    let _guard = _tokio_runtime.enter();
    boot_timing::checkpoint("tokio_ready");

    // Initialize all settings repositories (providers, models, MCP, etc.).
    // This must happen before anything accesses the repository singletons.
    chatty_core::init_repositories()
        .expect("Failed to initialize settings repositories (is HOME set?)");
    boot_timing::checkpoint("repositories_ready");

    // ChattyAssets falls back to gpui-component's icon bundle internally; a second
    // `with_assets` call would replace the source rather than chain to it.
    let app = Application::new().with_assets(ChattyAssets);

    app.run(move |cx| {
        // ── Before the window ────────────────────────────────────────────────
        //
        // Only what the first frame needs: `gpui_component::init`, the theme
        // registry (which applies its baked-in default theme now and loads the
        // theme pack in the background), and the globals the root view's render
        // tree and `ChattyApp::new` read. Every one of these is a constructor
        // with no I/O in it. Anything that reads a file, touches the network or
        // spawns a task belongs after `open_window` (AGE-161) — add it there.
        boot_timing::checkpoint("main_to_run");

        cx.activate(true);

        // Initialize the theme
        init(cx);

        // Initialize general settings with default - will be populated async
        cx.set_global(settings::models::general_model::GeneralSettingsModel::default());

        // Initialize theme system
        init_themes(cx);

        // Initialize providers model with empty state - will be populated async
        cx.set_global(settings::models::ProviderModel::new());

        // Initialize models model with empty state - will be populated async
        cx.set_global(settings::models::ModelsModel::new());

        // Initialize execution settings with default - will be populated async
        cx.set_global(settings::models::ExecutionSettingsModel::default());

        // Initialize search settings with default - will be populated async
        cx.set_global(settings::models::SearchSettingsModel::default());

        // Initialize training settings with default - will be populated async
        cx.set_global(settings::models::TrainingSettingsModel::default());

        // Initialize user secrets with empty state - will be populated async
        cx.set_global(settings::models::UserSecretsModel::default());

        // Initialize module settings with default - will be populated async
        cx.set_global(settings::models::ModuleSettingsModel::default());
        cx.set_global(settings::models::DiscoveredModulesModel::default());

        // Initialize Hive/extensions globals
        cx.set_global(settings::models::HiveSettingsModel::default());
        cx.set_global(settings::models::ExtensionsModel::default());
        cx.set_global(settings::models::MarketplaceState::default());
        cx.set_global(settings::models::MemoryBrowserState::default());

        // No `refresh_runtime()` here. It would run on *default* module settings,
        // before providers or module settings have loaded, so it scans the default
        // module dir and builds a gateway on the noop LLM provider — then both get
        // redone once models load and once module settings land. Boot paid for a
        // module scan and a `refresh_windows()` before a window even existed
        // (AGE-163).

        // Initialize CLI install state tracking for settings UI feedback
        cx.set_global(cli_installer::CliInstallState::default());

        // Initialize SkillService global (no embedding initially — keyword-only scoring).
        // Replaced by a version with embedding once the memory task below has
        // initialised the EmbeddingService.
        cx.set_global(chatty_core::services::SkillService::new(None));

        // Initialize token tracking settings with defaults - will be populated async
        cx.set_global(settings::models::TokenTrackingSettings::default());

        // Initialize the token budget watch channel global used by the context bar
        cx.set_global(chatty::token_budget::GlobalTokenBudget::new());

        // Initialize models notifier entity for event subscriptions (strong global
        // keeps it alive for the app lifetime so Settings mutations can notify).
        let models_notifier = cx.new(|_cx| settings::models::ModelsNotifier::new());
        cx.set_global(settings::models::GlobalModelsNotifier::new(models_notifier));

        // Initialize StreamManager entity for tracking active LLM streams per conversation
        // Store a strong Entity reference in the global to prevent garbage collection
        // when the initialization closure's local variables go out of scope.
        let stream_manager = cx.new(|_cx| chatty::models::StreamManager::new());
        cx.set_global(chatty::models::GlobalStreamManager::new(stream_manager));

        // Initialize error store and notifier
        cx.set_global(chatty::models::ErrorStore::new(100)); // Max 100 entries

        let error_notifier = cx.new(|_cx| chatty::models::ErrorNotifier::new());
        cx.set_global(chatty::models::GlobalErrorNotifier::new(
            error_notifier.downgrade(),
        ));

        // Initialize global settings window state
        cx.set_global(settings::controllers::GlobalSettingsWindow::default());

        // Initialize global models list view state
        cx.set_global(settings::views::models_page::GlobalModelsListView::default());

        // Initialize auto-updater with current version from Cargo.toml
        let updater = AutoUpdater::new(env!("CARGO_PKG_VERSION"));
        cx.set_global(updater.clone());

        // Initialize math renderer service for LaTeX math rendering
        let math_renderer = chatty::services::MathRendererService::new();
        cx.set_global(math_renderer);
        info!("Math renderer service initialized");

        // Initialize mermaid renderer service for diagram rendering
        let mermaid_renderer = chatty::services::MermaidRendererService::new();
        cx.set_global(mermaid_renderer);
        info!("Mermaid renderer service initialized");

        // Initialize MCP service for managing MCP server connections
        let mcp_service = chatty::services::McpService::new();
        cx.set_global(mcp_service);
        info!("MCP service initialized");

        // The signal conversation creation waits on before building an agent,
        // so that it never builds one without memory tools. Only the channel is
        // created here — the memory service is opened by a task below. This is
        // a `try_global` read (`await_memory_service`), so an absent global
        // wouldn't panic, it would silently skip the wait; the global goes in
        // before the window for the same reason `GlobalStreamManager` does.
        let (memory_tx, memory_rx) = tokio::sync::watch::channel(false);
        cx.set_global(MemoryInitSignal(memory_rx));

        // ── The window ───────────────────────────────────────────────────────
        //
        // `open_window` draws its first frame synchronously, so everything
        // below it lands after first paint.

        // register actions
        register_actions(cx);

        // Set up native macOS menu bar (macOS only)
        #[cfg(target_os = "macos")]
        set_app_menus(cx);

        // Get platform-specific window options for main window
        let options = settings::utils::window_utils::get_main_window_options();

        boot_timing::checkpoint("run_to_open_window");

        // The conversation pool opens on the first query — the sidebar's
        // metadata load, inside a spawn — not here and not before
        // `Application::run` (AGE-161).
        let repo: Arc<dyn ConversationRepository> = Arc::new(
            ConversationSqliteRepository::deferred()
                .expect("Failed to resolve the SQLite conversation database path"),
        );
        cx.open_window(options, |window, cx| {
            let view = cx.new(|cx| ChattyApp::new(window, cx, repo.clone()));

            cx.new(|cx| Root::new(view, window, cx))
        })
        .expect("Failed to open main window");

        startup::after_window(cx, memory_tx, error_receiver, updater);
    });

    // The window is closed and the UI is being torn down, so nothing is going
    // to use a sandbox container again. Anything a `SandboxManager` drop
    // queued is a detached task that dies with `_tokio_runtime` a few lines
    // below, and containers run `sleep infinity` with no `--rm`, so they
    // would outlive the process. Tear them down synchronously instead.
    if let Err(e) = _tokio_runtime.block_on(chatty_core::sandbox::shutdown_all()) {
        warn!(error = %e, "Failed to destroy sandbox containers during shutdown");
    }
}

#[cfg(test)]
mod boot_order_tests {
    //! Structural guards on this file's own source, not behavioural tests.
    //!
    //! "The window paints before the settings/MCP/updater work completes"
    //! (AGE-161) can't be asserted from a unit test — a test harness has no
    //! GPUI platform, no window and no frame. What *can* be pinned is the
    //! source-order property that produces it, which is also the property a
    //! later change would silently undo: heavy work registered above
    //! `open_window` runs before the first frame is drawn.

    const MAIN_RS: &str = include_str!("main.rs");

    fn source_before(needle: &str) -> &'static str {
        let at = MAIN_RS
            .find(needle)
            .unwrap_or_else(|| panic!("main.rs no longer contains `{needle}`"));
        &MAIN_RS[..at]
    }

    /// Nothing is on screen until `Application::run` boots GPUI, so a
    /// `block_on` before it is dead time the user watches — that is where the
    /// SQLite open and its migrations used to sit. The `block_on` that tears
    /// sandbox containers down *after* `run` returns is deliberate and is not
    /// covered by this test.
    #[test]
    fn nothing_blocks_before_application_run() {
        let before_run = source_before("app.run(move |cx| {");
        assert!(
            !before_run.contains("block_on("),
            "main() must not block before Application::run — open the resource \
             lazily and let the first use pay for it instead"
        );
        assert!(
            !before_run.contains("ConversationSqliteRepository::new"),
            "the conversation pool must not be opened before Application::run"
        );
    }

    /// `cx.open_window` draws its first frame synchronously, so any task or
    /// thread started above it runs before the user sees anything.
    #[test]
    fn the_window_opens_before_any_work_is_started() {
        let before_window = source_before("cx.open_window(");
        for spawner in [
            "cx.spawn(",
            "std::thread::spawn(",
            "updater.check_previous_update_status(",
            "updater.start_polling(",
            "cli_installer::update_cli_if_installed(",
            "startup::",
        ] {
            assert!(
                !before_window.contains(spawner),
                "`{spawner}` is registered before the window opens; move it \
                 below `cx.open_window` so it lands after first paint"
            );
        }
    }

    /// BI-2, AGE-634: the broker starts on the first `list_agents`/
    /// `invoke_agent` call, not at boot — so nothing that builds or starts
    /// it (the module-settings controller's `refresh_runtime`, or the
    /// gateway/broker wiring it captures into a `LazyGatewayBroker`) may run
    /// above `cx.open_window`, the same property `the_window_opens_before_
    /// any_work_is_started` pins for the other heavy boot-time work.
    #[test]
    fn nothing_broker_related_runs_before_the_window_opens() {
        let before_window = source_before("cx.open_window(");
        for needle in [
            "module_settings_controller::refresh_runtime(cx)",
            "broker_runner::",
            "ProtocolGateway::new(",
            "LazyGatewayBroker",
        ] {
            assert!(
                !before_window.contains(needle),
                "`{needle}` is referenced before the window opens; the broker \
                 must start lazily, on first use, not during boot"
            );
        }
    }

    /// The globals the first frame reads, and the ones `ChattyApp::new`
    /// subscribes to, must exist by the time `open_window` draws.
    ///
    /// The two failure modes differ. A missing `cx.global::<T>()` read
    /// (`GeneralSettingsModel`, `ExecutionSettingsModel`, `ExtensionsModel`,
    /// `ErrorStore`, `AutoUpdater` — the five hard reads in the first frame's
    /// render tree that main.rs owns) panics on the first paint, which at
    /// least announces itself. The rest are `try_global` reads that fail
    /// *silently*: `GlobalStreamManager` and `GlobalModelsNotifier` would skip
    /// their subscription, leaving streams and the model picker dead, and
    /// `MemoryInitSignal` would skip the memory-ready wait and build an agent
    /// with no memory tools. `ConversationsStore` is the sixth hard read and
    /// is deliberately absent from this list — `ChattyApp::new` sets it, which
    /// still runs before the frame is drawn.
    /// Each needle must match the *registration* and nothing else — matching
    /// `MemoryInitSignal`'s type definition, say, would leave this test
    /// passing no matter where the `set_global` moved to. The exactly-once
    /// count is what keeps that from happening silently.
    #[test]
    fn globals_the_first_frame_needs_are_set_before_the_window() {
        let before_window = source_before("cx.open_window(");
        for global in [
            "GeneralSettingsModel::default()",
            "ExecutionSettingsModel::default()",
            "ExtensionsModel::default()",
            "ErrorStore::new(",
            "AutoUpdater::new(",
            "GlobalStreamManager::new(",
            "GlobalModelsNotifier::new(",
            "cx.set_global(MemoryInitSignal(",
        ] {
            assert_eq!(
                before_window.matches(global).count(),
                1,
                "`{global}` must appear exactly once above `cx.open_window` — \
                 zero means it now lands after the window, where the first \
                 frame (or a subscription set up while building it) can't see \
                 it; more than one means the needle matches something other \
                 than the registration and no longer proves anything"
            );
        }
    }

    /// The window is built from a repository that has not touched the disk
    /// yet; the sidebar's metadata load opens the pool inside its own spawn.
    #[test]
    fn the_window_is_built_on_a_deferred_repository() {
        assert!(
            MAIN_RS.contains("ConversationSqliteRepository::deferred()"),
            "the main window must be handed a deferred conversation repository"
        );
    }
}
