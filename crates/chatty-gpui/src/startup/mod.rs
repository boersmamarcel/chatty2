//! Startup work that runs after the main window has painted (AGE-161, AGE-422).
//!
//! `main.rs` opens the window and then calls [`after_window`], which starts
//! every task below in the order they were registered in `main()`.

use gpui::*;
use tracing::{info, warn};

use crate::auto_updater::AutoUpdater;
use crate::chatty;
use crate::cli_installer;

pub(crate) mod extensions;
pub(crate) mod memory;
pub(crate) mod settings;

/// Start everything that loads after first paint, in boot order.
pub(crate) fn after_window(
    cx: &mut App,
    memory_tx: tokio::sync::watch::Sender<bool>,
    error_receiver: std::sync::mpsc::Receiver<chatty_core::models::error_store::ErrorEntry>,
    updater: AutoUpdater,
) {
    // ── After the window has painted ─────────────────────────────────────
    //
    // Settings, MCP, extensions, the updater and the memory service all load
    // asynchronously and patch their globals when they arrive; the views
    // already render the defaults set above and refresh on notify.

    settings::load_general_settings(cx);
    memory::init_memory(cx, memory_tx);
    prewarm_statics(cx);
    watch_token_budget(cx);
    extensions::listen_for_mcp_updates(cx);
    process_errors(cx, error_receiver);
    start_updater(cx, updater);
    refresh_cli(cx);
    cleanup_svg_cache();
    augment_path();
    settings::load_providers_models_and_settings(cx);
    extensions::load_mcp_servers(cx);
    extensions::load_a2a_agents(cx);
    settings::load_training_settings(cx);
    settings::load_token_tracking_settings(cx);
    settings::load_user_secrets(cx);
    settings::load_module_settings(cx);
    extensions::load_hive_and_extensions(cx);
}

pub(crate) fn prewarm_statics(cx: &mut App) {
    // Pre-warm expensive lazy statics in background to avoid first-use stutter.
    // BPE tokenizers (~50ms each) would otherwise stutter on the first message;
    // the mermaid font database (~200-500ms) would stutter on the first diagram.
    cx.spawn(async move |_cx: &mut AsyncApp| {
        chatty_core::prewarm_statics();
    })
    .detach();
}

pub(crate) fn watch_token_budget(cx: &mut App) {
    // Spawn background task to watch the token budget channel and trigger window refreshes.
    // This is necessary because token counting runs asynchronously in parallel with the LLM
    // call, and the snapshot arrives after the initial render. The watch channel update needs
    // to signal GPUI to re-render the context bar view.
    cx.spawn(async move |cx: &mut AsyncApp| {
        if let Some(global) = cx
            .update(|cx| {
                cx.try_global::<chatty::token_budget::GlobalTokenBudget>()
                    .map(|g| g.receiver.clone())
            })
            .ok()
            .flatten()
        {
            let mut receiver = global;
            loop {
                // Wait for any change in the watch channel
                if receiver.changed().await.is_err() {
                    // Channel closed (app shutting down)
                    break;
                }
                // Trigger a window refresh when snapshot updates
                cx.update(|cx| {
                    cx.refresh_windows();
                })
                .map_err(|e| warn!(error = ?e, "Failed to refresh windows for token snapshot"))
                .ok();
            }
        }
    })
    .detach();
}

pub(crate) fn process_errors(
    cx: &mut App,
    error_receiver: std::sync::mpsc::Receiver<chatty_core::models::error_store::ErrorEntry>,
) {
    // Spawn background thread to consume errors from tracing layer
    // Bridge sync channel to tokio channel
    let (error_tx, mut error_rx) = tokio::sync::mpsc::unbounded_channel();

    std::thread::spawn(move || {
        while let Ok(entry) = error_receiver.recv() {
            let _ = error_tx.send(entry);
        }
    });

    // Spawn async task to process errors on main thread
    cx.spawn(async move |cx: &mut AsyncApp| {
        while let Some(entry) = error_rx.recv().await {
            let _ = cx.update(|cx| {
                // Add to global store
                cx.update_global::<chatty::models::ErrorStore, _>(|store, _cx| {
                    store.add_entry(entry);
                });

                // Notify UI
                if let Some(notifier) = cx
                    .try_global::<chatty::models::GlobalErrorNotifier>()
                    .and_then(|g| g.try_upgrade())
                {
                    notifier.update(cx, |_notifier, cx| {
                        cx.emit(chatty::models::ErrorNotifierEvent::NewError);
                    });
                }

                // Refresh windows to update badge count
                cx.refresh_windows();
            });
        }
    })
    .detach();
}

pub(crate) fn start_updater(cx: &mut App, updater: AutoUpdater) {
    // Check if a previous update installation failed (macOS only)
    updater.check_previous_update_status(cx);

    updater.start_polling(cx);
    info!("Auto-updater initialized and polling started");
}

pub(crate) fn refresh_cli(cx: &mut App) {
    // Silently refresh the CLI binary if it was previously installed.
    // On Linux this re-copies chatty-tui after an AppImage auto-update;
    // on macOS/Windows the symlink / installer already keeps it in sync.
    cli_installer::update_cli_if_installed(cx);
}

pub(crate) fn cleanup_svg_cache() {
    // Clean up old SVG cache files from previous sessions in a background thread.
    // This is pure filesystem I/O with no dependencies — safe to run off the main thread.
    std::thread::spawn(|| {
        if let Err(e) = chatty::services::MathRendererService::cleanup_old_styled_svgs() {
            warn!(error = ?e, "Failed to cleanup old math SVG files");
        }
        if let Err(e) = chatty::services::MermaidRendererService::cleanup_old_svgs() {
            warn!(error = ?e, "Failed to cleanup old mermaid SVG files");
        }
    });
}

pub(crate) fn augment_path() {
    // Augment PATH for GUI app launch in background — macOS/Linux .app bundles don't
    // inherit the shell PATH, so executables like npx, uvx, az, etc. won't be found
    // otherwise. This spawns a login shell subprocess which can take 100-500ms.
    // Safe to background because MCP connections (the first PATH consumers) don't
    // start until providers are loaded asynchronously, which takes longer.
    std::thread::spawn(|| {
        chatty_core::auth::azure_auth::augment_gui_app_path();
    });
}
