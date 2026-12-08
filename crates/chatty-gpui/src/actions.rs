//! Action registration and (on macOS) the menu bar.
//!
//! `register_actions` wires GPUI actions (New chat, Save, Quit, etc.) to
//! their handlers via `with_chatty_app`. `set_app_menus` constructs the
//! native macOS menu bar that triggers those same actions.

use super::*;

// The terminal dock's actions (AGE-582). Their handlers sit on the main
// window's root element (`app_view.rs`), since they move keyboard focus and
// need the `Window`.
actions!(
    terminal,
    [
        /// Open the dock and focus its terminal, or close it (Ctrl/Cmd+J,
        /// Ctrl+`).
        ToggleTerminalDock,
        /// Open a new terminal tab in the dock (Ctrl+Shift+`).
        NewTerminal
    ]
);

/// "Show in terminal" on a shell tool row (AGE-586): open the dock on the
/// Agent tab, scrolled to the command.
#[derive(Clone, Debug, PartialEq, gpui::Action)]
#[action(namespace = terminal, no_json)]
pub struct ShowInTerminal {
    /// The command as the agent sent it.
    pub command: String,
}

pub(crate) fn register_actions(cx: &mut App) {
    // Register open settings action with platform-specific keybindings
    debug!("Action registered");

    #[cfg(target_os = "macos")]
    cx.bind_keys([
        KeyBinding::new("cmd-,", OpenSettings, None),
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("cmd-b", ToggleSidebar, None),
        KeyBinding::new("cmd-n", NewConversation, None),
        KeyBinding::new("cmd-up", PreviousConversation, None),
        KeyBinding::new("cmd-down", NextConversation, None),
        KeyBinding::new("alt-backspace", DeleteActiveConversation, None),
        KeyBinding::new("cmd-backspace", DeleteActiveConversation, None),
        // The chords the approval card and plan strip advertise (AGE-139).
        KeyBinding::new("cmd-y", ApprovePendingCommand, None),
        KeyBinding::new("cmd-shift-n", DenyPendingCommand, None),
        // Fuzzy quick-open over the workspace (AGE-480).
        KeyBinding::new("cmd-p", QuickOpenFiles, None),
    ]);
    // Terminal dock (AGE-582), as in VS Code and Zed: Ctrl/Cmd+J and Ctrl+`
    // toggle, Ctrl+Shift+` opens a new terminal. The chords are in the
    // terminal's reserved-key list, so they work from inside a terminal too.
    {
        use chatty::views::terminal::dock::{NEW_TERMINAL_KEYS, TOGGLE_DOCK_KEYS};
        let toggle = TOGGLE_DOCK_KEYS
            .iter()
            .map(|key| KeyBinding::new(key, ToggleTerminalDock, None));
        let new = NEW_TERMINAL_KEYS
            .iter()
            .map(|key| KeyBinding::new(key, NewTerminal, None));
        cx.bind_keys(toggle.chain(new).collect::<Vec<_>>());
    }
    #[cfg(target_os = "linux")]
    cx.bind_keys([
        KeyBinding::new("alt-y", ApprovePendingCommand, None),
        KeyBinding::new("alt-shift-n", DenyPendingCommand, None),
    ]);
    // ctrl-y is also the composer's redo; the composer's own binding wins while
    // it has focus, matching the label the card shows on Windows.
    #[cfg(target_os = "windows")]
    cx.bind_keys([
        KeyBinding::new("ctrl-y", ApprovePendingCommand, None),
        KeyBinding::new("ctrl-shift-n", DenyPendingCommand, None),
    ]);

    #[cfg(not(target_os = "macos"))]
    cx.bind_keys([
        KeyBinding::new("ctrl-,", OpenSettings, None),
        KeyBinding::new("ctrl-q", Quit, None),
        KeyBinding::new("ctrl-b", ToggleSidebar, None),
        KeyBinding::new("ctrl-n", NewConversation, None),
        KeyBinding::new("ctrl-up", PreviousConversation, None),
        KeyBinding::new("ctrl-down", NextConversation, None),
        KeyBinding::new("ctrl-backspace", DeleteActiveConversation, None),
        // Fuzzy quick-open over the workspace (AGE-480).
        KeyBinding::new("ctrl-p", QuickOpenFiles, None),
    ]);
    // The embedded terminal's copy/paste; the keys it keeps from the shell
    // are listed once in `terminal::keys::RESERVED_KEYS` (AGE-581).
    chatty::views::terminal::init(cx);
    cx.on_action(|_: &OpenSettings, cx: &mut App| {
        debug!("Action triggered");
        SettingsView::open_or_focus_settings_window(cx);
    });
    cx.on_action(|_: &Quit, cx: &mut App| {
        debug!("Quit action triggered");
        chatty_tools_docs::pdf_thumbnail::cleanup_thumbnails();

        // Stop all active streams gracefully
        if let Some(manager) = cx
            .try_global::<chatty::models::GlobalStreamManager>()
            .and_then(|g| g.get())
        {
            manager.update(cx, |mgr, cx| {
                mgr.stop_all(cx);
            });
        }

        // Disconnect from all MCP servers on quit.
        let mcp_service = cx.global::<chatty::services::McpService>().clone();
        cx.spawn(|_cx: &mut AsyncApp| async move {
            if let Err(e) = mcp_service.disconnect_all().await {
                error!(error = ?e, "Failed to disconnect MCP servers during shutdown");
            }
        })
        .detach();

        // Mandatory auto-update: if an update has been downloaded and is ready,
        // install it silently before quitting so the next launch runs the new
        // version. install_on_quit() does NOT relaunch — the user intended to
        // quit, so we respect that while still ensuring the update is applied.
        if let Some(updater) = cx.try_global::<AutoUpdater>()
            && matches!(updater.status(), auto_updater::AutoUpdateStatus::Ready(..))
        {
            info!("Pending update found on quit — installing before exit");
            cx.update_global::<AutoUpdater, _>(|updater, cx| {
                updater.install_on_quit(cx);
            });
            return;
        }

        cx.quit();
    });
    cx.on_action(|_: &ToggleSidebar, cx: &mut App| {
        debug!("Toggle sidebar action triggered");
        with_chatty_app(cx, |app, cx| {
            app.sidebar_view.update(cx, |sidebar, cx| {
                sidebar.toggle_collapsed(cx);
            });
        });
    });
    cx.on_action(|_: &NewConversation, cx: &mut App| {
        debug!("New conversation action triggered");
        with_chatty_app(cx, |app, cx| {
            app.start_new_conversation(cx);
        });
    });
    cx.on_action(|_: &PreviousConversation, cx: &mut App| {
        debug!("Previous conversation action triggered");
        with_chatty_app(cx, |app, cx| {
            app.navigate_conversation(-1, cx);
        });
    });
    cx.on_action(|_: &NextConversation, cx: &mut App| {
        debug!("Next conversation action triggered");
        with_chatty_app(cx, |app, cx| {
            app.navigate_conversation(1, cx);
        });
    });
    cx.on_action(|_: &DeleteActiveConversation, cx: &mut App| {
        debug!("Delete active conversation action triggered");
        with_chatty_app(cx, |app, cx| {
            app.delete_active_conversation(cx);
        });
    });
    cx.on_action(|_: &ApprovePendingCommand, cx: &mut App| {
        debug!("Approve pending command action triggered");
        with_chatty_app(cx, |app, cx| {
            app.chat_view.update(cx, |view, cx| {
                view.handle_floating_approval(true, cx);
            });
        });
    });
    cx.on_action(|_: &DenyPendingCommand, cx: &mut App| {
        debug!("Deny pending command action triggered");
        with_chatty_app(cx, |app, cx| {
            app.chat_view.update(cx, |view, cx| {
                view.handle_floating_approval(false, cx);
            });
        });
    });
    cx.on_action(|_: &InstallCli, cx: &mut App| {
        debug!("Install CLI action triggered");
        cli_installer::install_cli(cx);
    });
    // QuickOpenFiles (Cmd/Ctrl+P, AGE-480) has its handler on the app's root
    // element in `app_view.rs` instead of here — it needs a `Window` to open
    // the dialog on, and getting one from `cx.active_window()` at this,
    // App-level, layer is unreliable under a headless/no-WM host.
}

#[cfg(target_os = "macos")]
pub(crate) fn set_app_menus(cx: &mut App) {
    cx.set_menus(vec![Menu {
        name: "Chatty".into(),
        items: vec![
            MenuItem::os_submenu("Services", SystemMenuType::Services),
            MenuItem::separator(),
            MenuItem::action("Settings", OpenSettings),
            MenuItem::action("Toggle Sidebar", ToggleSidebar),
            MenuItem::separator(),
            MenuItem::action("Install CLI\u{2026}", InstallCli),
            MenuItem::separator(),
            MenuItem::action("Quit", Quit),
        ],
    }]);
}
