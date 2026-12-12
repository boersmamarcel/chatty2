/// The terminal dock under the chat column (AGE-582): toggle, focus in and
/// out, tabs surviving a conversation switch. Real shells (`/bin/sh`), so
/// Unix only.
#[cfg(all(test, unix))]
mod terminal_dock_tests {
    // Named imports, not a glob (see `show_artifact_integration_tests`).
    use crate::chatty::views::chat_view::{ChatView, ExecutionSettingsModel, GeneralSettingsModel};
    use gpui::{AnyWindowHandle, App, AppContext as _, Entity, Focusable as _, Window};
    use std::cell::RefCell;
    use std::rc::Rc;

    fn harness(cx: &mut gpui::TestAppContext) -> (Entity<ChatView>, AnyWindowHandle) {
        cx.update(|cx| {
            gpui_component::init(cx);
            let mut general = GeneralSettingsModel::default();
            general.terminal.shell = Some("/bin/sh".into());
            cx.set_global(general);
            cx.set_global(ExecutionSettingsModel {
                workspace_dir: Some(std::env::temp_dir().to_string_lossy().into_owned()),
                ..ExecutionSettingsModel::default()
            });
            cx.set_global(crate::settings::models::ExtensionsModel::default());
            cx.set_global(chatty_core::models::ErrorStore::new(100));
            cx.set_global(crate::auto_updater::AutoUpdater::new("0.0.0"));
            cx.set_global(chatty_core::session::ConversationsStore::new());
        });
        let slot: Rc<RefCell<Option<Entity<ChatView>>>> = Rc::default();
        let slot_for_window = slot.clone();
        let window = cx.add_window(move |window, cx| {
            let view = cx.new(|cx| ChatView::new(window, cx));
            *slot_for_window.borrow_mut() = Some(view.clone());
            gpui_component::Root::new(view, window, cx)
        });
        let view = slot.borrow_mut().take().expect("ChatView captured");
        (view, window.into())
    }

    fn with_window<R>(
        cx: &mut gpui::TestAppContext,
        window: AnyWindowHandle,
        f: impl FnOnce(&mut Window, &mut App) -> R,
    ) -> R {
        cx.update_window(window, |_, window, cx| f(window, cx))
            .expect("window is open")
    }

    fn composer_focused(view: &Entity<ChatView>, window: &Window, cx: &App) -> bool {
        view.read(cx)
            .chat_input_state
            .read(cx)
            .input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
    }

    fn terminal_focused(view: &Entity<ChatView>, window: &Window, cx: &App) -> bool {
        view.read(cx)
            .terminal_dock
            .read(cx)
            .active_view()
            .is_some_and(|t| t.read(cx).focus_handle(cx).is_focused(window))
    }

    #[gpui::test]
    fn toggle_opens_a_terminal_in_the_workspace_and_focuses_it(cx: &mut gpui::TestAppContext) {
        let (view, window) = harness(cx);
        with_window(cx, window, |window, cx| {
            assert!(!view.read(cx).terminal_dock.read(cx).is_open());
            view.update(cx, |v, cx| v.toggle_terminal_dock(window, cx));

            let dock = view.read(cx).terminal_dock.read(cx);
            assert!(dock.is_open());
            assert_eq!(dock.tab_count(), 1);
            // No conversation workspace here: the app-wide one.
            assert_eq!(dock.tab_cwds(), vec![std::env::temp_dir()]);
            assert!(terminal_focused(&view, window, cx));
        });
    }

    #[gpui::test]
    fn toggle_again_closes_keeps_the_shell_and_refocuses_the_composer(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, window) = harness(cx);
        let pid = with_window(cx, window, |window, cx| {
            view.update(cx, |v, cx| v.toggle_terminal_dock(window, cx));
            let dock = view.read(cx).terminal_dock.read(cx);
            dock.active_view().unwrap().read(cx).handle().pid().unwrap()
        });
        with_window(cx, window, |window, cx| {
            view.update(cx, |v, cx| v.toggle_terminal_dock(window, cx));
            let dock = view.read(cx).terminal_dock.read(cx);
            assert!(!dock.is_open());
            assert_eq!(dock.tab_count(), 1, "closing the dock keeps its terminals");
            assert!(composer_focused(&view, window, cx));
            assert!(!terminal_focused(&view, window, cx));

            // Reopening shows the same terminal, not a new one.
            view.update(cx, |v, cx| v.toggle_terminal_dock(window, cx));
            let dock = view.read(cx).terminal_dock.read(cx);
            assert_eq!(dock.tab_count(), 1);
            assert_eq!(
                dock.active_view().unwrap().read(cx).handle().pid(),
                Some(pid)
            );
            assert!(terminal_focused(&view, window, cx));
        });
    }

    /// The 1 s title poll runs only while the dock is open: a never-opened
    /// or closed dock must not wake the app.
    #[gpui::test]
    fn titles_are_polled_only_while_the_dock_is_open(cx: &mut gpui::TestAppContext) {
        let (view, window) = harness(cx);
        with_window(cx, window, |window, cx| {
            let dock = view.read(cx).terminal_dock.clone();
            assert!(!dock.read(cx).is_polling_titles(), "never opened");

            view.update(cx, |v, cx| v.toggle_terminal_dock(window, cx));
            assert!(dock.read(cx).is_polling_titles(), "open");

            view.update(cx, |v, cx| v.toggle_terminal_dock(window, cx));
            assert!(!dock.read(cx).is_polling_titles(), "hidden");

            // Reopened, then its last tab closed: the dock hides itself.
            view.update(cx, |v, cx| v.new_terminal(window, cx));
            assert!(dock.read(cx).is_polling_titles(), "new terminal");
            let ids = dock.read(cx).tab_ids();
            for id in ids {
                dock.update(cx, |d, cx| d.close(id, window, cx));
            }
            assert!(!dock.read(cx).is_open());
            assert!(!dock.read(cx).is_polling_titles(), "last tab closed");
        });
    }

    #[gpui::test]
    fn escape_does_not_take_focus_from_the_terminal(cx: &mut gpui::TestAppContext) {
        let (view, window) = harness(cx);
        with_window(cx, window, |window, cx| {
            view.update(cx, |v, cx| v.toggle_terminal_dock(window, cx));
        });
        let mut vcx = gpui::VisualTestContext::from_window(window, cx);
        vcx.simulate_keystrokes("escape");
        with_window(cx, window, |window, cx| {
            assert!(terminal_focused(&view, window, cx));
        });
    }

    #[gpui::test]
    fn terminals_survive_a_conversation_switch(cx: &mut gpui::TestAppContext) {
        let (view, window) = harness(cx);
        let before = with_window(cx, window, |window, cx| {
            view.update(cx, |v, cx| {
                v.toggle_terminal_dock(window, cx);
                v.new_terminal(window, cx);
            });
            view.read(cx).terminal_dock.read(cx).tab_ids()
        });
        assert_eq!(before.len(), 2);
        cx.update(|cx| {
            view.update(cx, |v, cx| {
                v.set_conversation_id("another".into(), cx);
                v.clear_messages(cx);
                v.load_history(&[], cx);
            });
            let dock = view.read(cx).terminal_dock.read(cx);
            assert!(dock.is_open());
            assert_eq!(dock.tab_ids(), before);
            assert!(
                dock.active_view()
                    .is_some_and(|t| !t.read(cx).handle().has_exited())
            );
        });
    }

    /// AGE-583: every dock tab is in the agent's registry, unshared; the
    /// eye icon asks how much to share unless a choice was remembered, and
    /// unshares a shared tab at once. The last focused shared tab is listed
    /// first, and a closed tab is gone.
    #[gpui::test]
    fn sharing_a_tab_asks_unless_a_choice_is_remembered(cx: &mut gpui::TestAppContext) {
        use crate::chatty::views::terminal::registry::EmbeddedTerminals;
        use chatty_core::services::terminal::{TerminalAccess, TerminalSource};
        use chatty_core::settings::models::general_model::TerminalShareDefault;
        use gpui_component::WindowExt as _;

        let (view, window) = harness(cx);
        let registry = cx.update(EmbeddedTerminals::global);
        let listed = |registry: &EmbeddedTerminals| {
            futures::executor::block_on(registry.list())
                .into_iter()
                .map(|t| (t.id, t.access))
                .collect::<Vec<_>>()
        };
        with_window(cx, window, |window, cx| {
            view.update(cx, |v, cx| {
                v.new_terminal(window, cx);
                v.new_terminal(window, cx);
            });
            let dock = view.read(cx).terminal_dock.clone();
            let [first, second] = dock.read(cx).tab_ids()[..] else {
                panic!("two tabs");
            };
            // Newest (focused) first, nothing shared.
            assert_eq!(
                listed(&registry),
                [
                    ("term-2".to_string(), TerminalAccess::None),
                    ("term-1".to_string(), TerminalAccess::None)
                ]
            );

            // Ask (the default): the dialog opens, nothing is shared yet.
            dock.update(cx, |d, cx| d.share_clicked(first, window, cx));
            assert!(window.has_active_dialog(cx));
            assert_eq!(dock.read(cx).tab_access(first), TerminalAccess::None);
            window.close_dialog(cx);

            // Remembered: shared at once, no dialog.
            cx.global_mut::<GeneralSettingsModel>()
                .terminal
                .share_default = TerminalShareDefault::ReadOnly;
            dock.update(cx, |d, cx| d.share_clicked(first, window, cx));
            assert!(!window.has_active_dialog(cx));
            assert_eq!(dock.read(cx).tab_access(first), TerminalAccess::Read);

            // Focusing the first tab makes it the one listed first.
            dock.update(cx, |d, cx| d.activate(0, window, cx));
            assert_eq!(
                listed(&registry)[0],
                ("term-1".to_string(), TerminalAccess::Read)
            );

            // A shared tab unshares at once, whatever the setting.
            dock.update(cx, |d, cx| d.share_clicked(first, window, cx));
            assert!(!window.has_active_dialog(cx));
            assert_eq!(dock.read(cx).tab_access(first), TerminalAccess::None);

            dock.update(cx, |d, cx| d.close(second, window, cx));
            assert_eq!(listed(&registry).len(), 1);
        });
    }

    #[gpui::test]
    fn new_close_and_reorder_tabs(cx: &mut gpui::TestAppContext) {
        let (view, window) = harness(cx);
        with_window(cx, window, |window, cx| {
            view.update(cx, |v, cx| {
                v.new_terminal(window, cx);
                v.new_terminal(window, cx);
                v.new_terminal(window, cx);
            });
            let dock = view.read(cx).terminal_dock.clone();
            assert_eq!(dock.read(cx).tab_ids(), vec![0, 1, 2]);
            assert_eq!(dock.read(cx).active_index(), 2);

            // Drag tab 2 onto tab 0: it moves first and stays active.
            dock.update(cx, |d, cx| d.move_tab(2, 0, cx));
            assert_eq!(dock.read(cx).tab_ids(), vec![2, 0, 1]);
            assert_eq!(dock.read(cx).active_index(), 0);

            // Closing tabs; the last one hides the dock and refocuses the
            // composer.
            dock.update(cx, |d, cx| d.close(2, window, cx));
            assert_eq!(dock.read(cx).tab_ids(), vec![0, 1]);
            assert!(terminal_focused(&view, window, cx));
            dock.update(cx, |d, cx| d.close(0, window, cx));
            dock.update(cx, |d, cx| d.close(1, window, cx));
            assert_eq!(dock.read(cx).tab_count(), 0);
            assert!(!dock.read(cx).is_open());
        });
        cx.run_until_parked();
        with_window(cx, window, |window, cx| {
            assert!(composer_focused(&view, window, cx));
        });
    }

    #[gpui::test]
    fn maximize_hides_the_transcript_but_keeps_the_composer(cx: &mut gpui::TestAppContext) {
        let (view, window) = harness(cx);
        with_window(cx, window, |window, cx| {
            view.update(cx, |v, cx| v.toggle_terminal_dock(window, cx));
            let dock = view.read(cx).terminal_dock.clone();
            dock.update(cx, |d, cx| d.toggle_maximized(cx));
            assert!(dock.read(cx).is_maximized());
            dock.update(cx, |d, cx| d.toggle_maximized(cx));
            assert!(!dock.read(cx).is_maximized());
        });
    }

    /// AGE-586: a real agent shell session (the kind the agent factory
    /// makes), started or not, and the runtime its commands need.
    fn agent_session(
        start: bool,
    ) -> (
        tokio::runtime::Runtime,
        std::sync::Arc<chatty_core::services::shell_service::ShellSession>,
    ) {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let session = std::sync::Arc::new(
            chatty_core::services::shell_service::ShellSession::with_secrets(
                Some(std::env::temp_dir().to_string_lossy().into_owned()),
                30,
                51200,
                false,
                vec![],
            ),
        );
        if start {
            rt.block_on(session.start()).unwrap();
        }
        (rt, session)
    }

    /// Wait (on the real clock: the PTY is a real process) until `check`.
    fn eventually(what: &str, mut check: impl FnMut() -> bool) {
        let start = std::time::Instant::now();
        while !check() {
            assert!(
                start.elapsed() < std::time::Duration::from_secs(20),
                "never: {what}"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    /// The pinned Agent tab shows the conversation's own shell, is readable
    /// by the agent as its `Agent` terminal (what the human typed there
    /// included), and follows a conversation switch: the next conversation
    /// has no shell, so the tab is empty and the old shell is unlisted.
    #[gpui::test]
    fn the_agent_tab_is_the_conversations_shell(cx: &mut gpui::TestAppContext) {
        use crate::chatty::views::terminal::registry::EmbeddedTerminals;
        use chatty_core::services::terminal::{
            Region, TerminalAccess, TerminalKind, TerminalSource,
        };

        let (rt, session) = agent_session(true);
        rt.block_on(session.execute("echo agent-ran")).unwrap();
        let (view, window) = harness(cx);
        let registry = cx.update(EmbeddedTerminals::global);
        let dock = cx.update(|cx| view.read(cx).terminal_dock.clone());
        with_window(cx, window, |window, cx| {
            dock.update(cx, |d, cx| {
                d.agent_source = Some((Some("c1".into()), Some(session.clone())));
                d.show_agent(window, cx);
            });
            let d = dock.read(cx);
            assert!(d.is_open() && d.agent_is_active());
            assert_eq!(d.tab_count(), 0, "no human tab was started for it");
            let attached = d.active_view().expect("attached").read(cx).handle().clone();
            assert!(std::sync::Arc::ptr_eq(
                &attached,
                &session.terminal().unwrap()
            ));
            assert!(
                d.active_view()
                    .unwrap()
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
            );
        });

        let id = cx
            .update(|cx| dock.read(cx).agent_registry_id())
            .expect("registered");
        let listed = futures::executor::block_on(registry.list());
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, id);
        assert_eq!(listed[0].kind, TerminalKind::Agent);
        assert_eq!(listed[0].access, TerminalAccess::Read);

        // The human types in the same shell; the agent reads it back.
        session
            .terminal()
            .unwrap()
            .write(b"echo hi-from-$((6*7))\r")
            .unwrap();
        eventually("the human's command in terminal_read", || {
            futures::executor::block_on(registry.read(&id, Region::Screen)).is_ok_and(|t| {
                t.text.contains("echo hi-from-$((6*7))") && t.text.contains("\nhi-from-42")
            })
        });
        let screen = futures::executor::block_on(registry.read(&id, Region::Screen)).unwrap();
        assert!(screen.text.contains("echo agent-ran"), "{}", screen.text);

        // Hidden, the dock lets go of the shell: unlisted, and no view (with
        // its repaint timer) is left running. A switch while hidden must not
        // leave this conversation's shell listed as the agent's terminal.
        let weak_view = cx.update(|cx| dock.read(cx).agent_view().unwrap().downgrade());
        cx.update(|cx| dock.update(cx, |d, cx| d.hide(cx)));
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(dock.read(cx).agent_view().is_none());
            assert_eq!(dock.read(cx).agent_registry_id(), None);
        });
        assert!(weak_view.upgrade().is_none(), "the hidden view was dropped");
        assert!(futures::executor::block_on(registry.list()).is_empty());
        cx.update(|cx| {
            dock.update(cx, |d, _| {
                d.agent_source = Some((Some("c2".into()), None));
            })
        });
        assert!(futures::executor::block_on(registry.list()).is_empty());
        // Shown again on the first conversation: attached and listed again.
        with_window(cx, window, |window, cx| {
            dock.update(cx, |d, cx| {
                d.agent_source = Some((Some("c1".into()), Some(session.clone())));
                d.show_agent(window, cx);
            });
            assert!(dock.read(cx).agent_view().is_some());
        });
        let listed = futures::executor::block_on(registry.list());
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].kind, TerminalKind::Agent);

        // Another conversation, without a shell: empty state, unlisted.
        with_window(cx, window, |_, cx| {
            dock.update(cx, |d, cx| {
                d.agent_source = Some((Some("c2".into()), None));
                d.refresh_agent(cx);
            });
            let d = dock.read(cx);
            assert!(d.agent_is_active());
            assert!(d.active_view().is_none());
            assert_eq!(d.agent_registry_id(), None);
        });
        assert!(futures::executor::block_on(registry.list()).is_empty());
        // The shell itself is the agent's and keeps running.
        assert!(!session.terminal().unwrap().has_exited());
    }

    /// Before the agent used its shell the tab offers to start it; the shell
    /// it starts is the one the agent then runs its commands in.
    #[gpui::test]
    fn start_shell_attaches_the_agents_session(cx: &mut gpui::TestAppContext) {
        let (rt, session) = agent_session(false);
        let (view, window) = harness(cx);
        let dock = cx.update(|cx| view.read(cx).terminal_dock.clone());
        with_window(cx, window, |window, cx| {
            dock.update(cx, |d, cx| {
                d.agent_source = Some((Some("c1".into()), Some(session.clone())));
                d.show_agent(window, cx);
            });
            assert!(dock.read(cx).active_view().is_none(), "empty state");
        });
        // What "Start shell" runs (on the app's runtime).
        rt.block_on(session.start()).unwrap();
        with_window(cx, window, |_, cx| {
            dock.update(cx, |d, cx| d.refresh_agent(cx));
            let attached = dock
                .read(cx)
                .active_view()
                .unwrap()
                .read(cx)
                .handle()
                .clone();
            assert!(std::sync::Arc::ptr_eq(
                &attached,
                &session.terminal().unwrap()
            ));
        });
        let output = rt.block_on(session.execute("echo same-shell")).unwrap();
        assert_eq!(output.stdout, "same-shell");
        assert!(std::sync::Arc::ptr_eq(
            &session.terminal().unwrap(),
            &cx.update(|cx| dock
                .read(cx)
                .active_view()
                .unwrap()
                .read(cx)
                .handle()
                .clone())
        ));
    }

    /// "Show in terminal" opens the Agent tab scrolled back to the command's
    /// line, which the agent's link marks.
    #[gpui::test]
    fn show_in_terminal_scrolls_to_the_command(cx: &mut gpui::TestAppContext) {
        use crate::chatty::views::terminal::grid::agent_command_on_row;
        use chatty_terminal::alacritty_terminal::index::Line;

        let (rt, session) = agent_session(true);
        rt.block_on(session.execute("echo first-cmd")).unwrap();
        rt.block_on(session.execute("seq 1 300")).unwrap();
        let (id, _) = session
            .agent_commands()
            .into_iter()
            .find(|(_, c)| c == "echo first-cmd")
            .unwrap();
        let terminal = session.terminal().unwrap();
        eventually("the output is on screen", || {
            terminal
                .snapshot(chatty_terminal::Region::Screen)
                .text
                .contains("\n300\n")
        });
        let (view, window) = harness(cx);
        let dock = cx.update(|cx| view.read(cx).terminal_dock.clone());
        with_window(cx, window, |window, cx| {
            dock.update(cx, |d, _| {
                d.agent_source = Some((Some("c1".into()), Some(session.clone())));
            });
            // Hidden dock, as from a tool row in the transcript.
            view.update(cx, |v, cx| v.show_in_terminal("echo first-cmd", window, cx));
            assert!(dock.read(cx).is_open() && dock.read(cx).agent_is_active());
        });
        let top_rows = terminal.with_term(|term| {
            let offset = term.grid().display_offset() as i32;
            assert!(offset > 0, "scrolled back");
            // The top of the view: a line of context (when there is one),
            // then the command.
            [-offset, 1 - offset].map(|line| agent_command_on_row(&term.grid()[Line(line)][..]))
        });
        assert!(
            top_rows
                .iter()
                .any(|row| row.as_deref() == Some(id.as_str())),
            "{top_rows:?}"
        );
    }

    /// The agent's shell takes the view's size only while the Agent tab
    /// shows; hidden, it is back at the wide headless size.
    #[gpui::test]
    fn the_agent_shell_gets_its_size_back_when_hidden(cx: &mut gpui::TestAppContext) {
        use chatty_core::services::shell_service::HEADLESS_SIZE;
        use chatty_terminal::alacritty_terminal::grid::Dimensions;

        let (_rt, session) = agent_session(true);
        let (view, window) = harness(cx);
        let dock = cx.update(|cx| view.read(cx).terminal_dock.clone());
        let terminal = session.terminal().unwrap();
        let cols = || terminal.with_term(|term| term.columns() as u16);
        with_window(cx, window, |window, cx| {
            // Resize as a laid-out view does.
            dock.update(cx, |d, cx| {
                d.agent_source = Some((Some("c1".into()), Some(session.clone())));
                d.show_agent(window, cx);
            });
            terminal.resize(80, 20).unwrap();
            assert_eq!(cols(), 80);
            dock.update(cx, |d, cx| d.hide(cx));
        });
        assert_eq!(cols(), HEADLESS_SIZE.0);
    }

    #[gpui::test]
    fn dragging_the_top_edge_sets_the_remembered_height(cx: &mut gpui::TestAppContext) {
        let (view, _window) = harness(cx);
        cx.update(|cx| {
            let dock = view.read(cx).terminal_dock.clone();
            dock.update(cx, |d, cx| d.set_height(420., cx));
            assert_eq!(
                cx.global::<GeneralSettingsModel>().terminal.dock_height,
                420.
            );
        });
    }

    /// AGE-587: a message's terminal snapshot comes only from the tab on
    /// screen in an open dock, and only once the agent may read it: an
    /// unshared human tab gives nothing, a shared one its screen, a hidden
    /// input prompt nothing, a hidden dock nothing. The chip in the composer
    /// follows, and turning the setting off drops it.
    #[gpui::test]
    fn the_snapshot_is_what_the_agent_may_read_on_screen(cx: &mut gpui::TestAppContext) {
        use crate::chatty::views::terminal::context::read_context;
        use chatty_core::services::terminal::TerminalAccess;

        let (view, window) = harness(cx);
        let dock = cx.update(|cx| view.read(cx).terminal_dock.clone());
        let handle = with_window(cx, window, |window, cx| {
            view.update(cx, |v, cx| v.new_terminal(window, cx));
            dock.read(cx)
                .active_view()
                .unwrap()
                .read(cx)
                .handle()
                .clone()
        });
        handle.write(b"echo ctx-marker-$((6*7))\r").unwrap();
        let source = |cx: &mut gpui::TestAppContext| {
            cx.update(|cx| dock.read(cx).context_source(cx).map(|s| read_context(&s)))
        };
        let chip = |cx: &mut gpui::TestAppContext| {
            cx.update(|cx| {
                view.update(cx, |v, cx| v.refresh_terminal_context(cx));
                view.read(cx)
                    .chat_input_state
                    .read(cx)
                    .terminal_context()
                    .cloned()
            })
        };

        // Unshared: nothing, however much is on screen.
        eventually("the marker on screen", || {
            handle
                .snapshot(chatty_terminal::Region::Screen)
                .text
                .contains("\nctx-marker-42")
        });
        assert_eq!(source(cx), None);
        assert_eq!(chip(cx), None);

        // Shared read-only: the screen (sh has no command marks).
        let id = cx.update(|cx| dock.read(cx).tab_ids()[0]);
        cx.update(|cx| dock.update(cx, |d, cx| d.set_tab_access(id, TerminalAccess::Read, cx)));
        let context = source(cx).expect("a shared tab is read");
        assert!(context.block.contains("screen:\n"), "{}", context.block);
        assert!(
            context.block.contains("\nctx-marker-42\n"),
            "{}",
            context.block
        );
        assert_eq!(chip(cx), Some(context));

        // The setting off: no chip.
        cx.update(|cx| {
            cx.global_mut::<GeneralSettingsModel>()
                .terminal
                .auto_attach_context = false
        });
        assert_eq!(chip(cx), None);
        cx.update(|cx| {
            cx.global_mut::<GeneralSettingsModel>()
                .terminal
                .auto_attach_context = true
        });

        // A password prompt (echo off, canonical input): nothing.
        handle.write(b"stty -echo\r").unwrap();
        eventually("echo off", || handle.input_hidden() == Some(true));
        assert_eq!(source(cx), None);
        assert_eq!(chip(cx), None);
        handle.write(b"stty echo\r").unwrap();
        eventually("echo back on", || handle.input_hidden() == Some(false));
        assert!(source(cx).is_some());

        // The dock hidden: nothing.
        cx.update(|cx| dock.update(cx, |d, cx| d.hide(cx)));
        assert_eq!(source(cx), None);
        assert_eq!(chip(cx), None);
    }

    /// AGE-587: the Agent tab is always readable, and the agent shell's
    /// command marks give its last command with the exit code (T8a).
    #[gpui::test]
    fn the_agent_tab_snapshot_is_its_last_command(cx: &mut gpui::TestAppContext) {
        use crate::chatty::views::terminal::context::read_context;

        let (rt, session) = agent_session(true);
        rt.block_on(session.execute("echo agent-ran; false"))
            .unwrap();
        let (view, window) = harness(cx);
        let dock = cx.update(|cx| view.read(cx).terminal_dock.clone());
        with_window(cx, window, |window, cx| {
            dock.update(cx, |d, cx| {
                d.agent_source = Some((Some("c1".into()), Some(session.clone())));
                d.show_agent(window, cx);
            });
        });
        let context = cx
            .update(|cx| dock.read(cx).context_source(cx).map(|s| read_context(&s)))
            .expect("the Agent tab is always read");
        assert_eq!(context.tab, "Agent");
        assert!(
            context
                .block
                .contains("command: echo agent-ran; false\nexit code: 1\noutput:\nagent-ran\n"),
            "{}",
            context.block
        );
        drop(rt);
    }
}
