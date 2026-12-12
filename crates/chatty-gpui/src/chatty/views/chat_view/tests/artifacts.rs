#[cfg(test)]
mod artifact_reopen_tests {
    use crate::chatty::views::chat_view::{effective_artifact_workspace, should_dock_on_reopen};
    use std::path::PathBuf;

    #[test]
    fn per_chat_working_dir_wins_over_global() {
        let per_chat = Some(PathBuf::from("/conversation/workdir"));
        let global = Some(PathBuf::from("/global/workspace"));
        assert_eq!(
            effective_artifact_workspace(per_chat.clone(), global.clone()),
            per_chat
        );
    }

    #[test]
    fn falls_back_to_global_when_no_per_chat_override() {
        let global = Some(PathBuf::from("/global/workspace"));
        assert_eq!(effective_artifact_workspace(None, global.clone()), global);
    }

    #[test]
    fn none_when_neither_is_set() {
        assert_eq!(effective_artifact_workspace(None, None), None);
    }

    #[test]
    fn explicit_reopen_of_the_same_full_document_docks() {
        assert!(should_dock_on_reopen(true, true, true));
    }

    #[test]
    fn auto_open_never_docks_a_full_panel() {
        assert!(!should_dock_on_reopen(false, true, true));
    }

    #[test]
    fn reopen_of_a_different_document_does_not_need_the_override() {
        // `presentation_on_open` already docks a different path; this
        // override only needs to fire for the same-path no-op case.
        assert!(!should_dock_on_reopen(true, true, false));
    }

    #[test]
    fn reopen_while_not_full_does_nothing() {
        assert!(!should_dock_on_reopen(true, false, true));
    }
}

/// Resolving a tool-produced artifact's relative path against the
/// conversation's own working directory, not the (possibly unset, possibly
/// stale) app-wide execution-settings workspace (AGE-487).
#[cfg(test)]
mod artifact_workspace_resolution_tests {
    use crate::chatty::views::chat_view::effective_artifact_workspace;
    use crate::chatty::views::transcript::resolve_artifact_path;
    use std::path::PathBuf;

    #[test]
    fn relative_tool_path_resolves_against_the_conversations_working_dir_with_no_global_workspace()
    {
        let dir = std::env::temp_dir().join("age487_conversation_workdir");
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("THESIS_TOPICS.pdf");
        std::fs::write(&file, b"%PDF-fake").expect("write fixture file");

        // No global `ExecutionSettingsModel.workspace_dir` — only the
        // conversation's own working-dir override is available.
        let workspace = effective_artifact_workspace(Some(dir.clone()), None);
        let resolved =
            resolve_artifact_path(&PathBuf::from("THESIS_TOPICS.pdf"), workspace.as_deref());

        assert_eq!(resolved, file);
        assert!(resolved.exists(), "the resolved path must be on disk");

        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir(&dir);
    }
}

/// `show_artifact` itself, not just the two pure helpers above. The helper
/// tests prove `effective_artifact_workspace`/`should_dock_on_reopen`'s own
/// truth tables, but nothing before this module proved `show_artifact`
/// actually *calls* them the right way — both bugs could come back at the
/// call site and every test above would still pass.
///
/// The harness is `message_ops_internals.rs`'s `sink_harness` trimmed of its
/// `AgentSession`/`Conversation` setup: `show_artifact` never touches
/// `ConversationsStore`, only `self.chat_input_state` and the
/// `ExecutionSettingsModel` global, so no session needs to be loaded.
#[cfg(test)]
mod show_artifact_integration_tests {
    // Named imports, not a glob: `use gpui::*` in the parent shadows the
    // built-in `#[test]` with `gpui::test`, and the attribute then expands
    // into itself (see `fingerprint_tests` below).
    use crate::chatty::views::chat_view::{ArtifactMode, ChatView, ExecutionSettingsModel};
    use chatty_core::models::conversation::UNTAGGED_CALL;
    use gpui::{AppContext as _, Entity};
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::rc::Rc;

    /// Every global `ChatView`'s first frame hard-reads (CLAUDE.md "Desktop
    /// boot order"), plus a real window — everything `sink_harness` sets up
    /// except the `AgentSession`/loaded-conversation part, which
    /// `show_artifact` has no path through.
    fn chat_view_harness(cx: &mut gpui::TestAppContext) -> Entity<ChatView> {
        cx.update(|cx| {
            gpui_component::init(cx);
            cx.set_global(crate::settings::models::general_model::GeneralSettingsModel::default());
            cx.set_global(ExecutionSettingsModel::default());
            cx.set_global(crate::settings::models::ExtensionsModel::default());
            cx.set_global(chatty_core::models::ErrorStore::new(100));
            cx.set_global(crate::auto_updater::AutoUpdater::new("0.0.0"));
            cx.set_global(chatty_core::session::ConversationsStore::new());
        });

        let chat_view_slot: Rc<RefCell<Option<Entity<ChatView>>>> = Rc::default();
        let slot_for_window = chat_view_slot.clone();
        cx.add_window(move |window, cx| {
            let view = cx.new(|cx| ChatView::new(window, cx));
            *slot_for_window.borrow_mut() = Some(view.clone());
            gpui_component::Root::new(view, window, cx)
        });
        chat_view_slot
            .borrow_mut()
            .take()
            .expect("ChatView entity should have been captured while opening the window")
    }

    /// Fix 1: a tool-produced relative path resolves against the
    /// conversation's own working-dir override even when
    /// `ExecutionSettingsModel.workspace_dir` is unset. Reverting Fix 1 (go
    /// back to reading only the global workspace) fails this: the panel
    /// never resolves the path, so `artifact_view.path` stays `None`.
    ///
    /// Uses a `.md` fixture rather than the `.pdf` from the original bug
    /// report: a PDF's `open()` branch spawns a `tokio::task::spawn_blocking`
    /// pdfium render (`ArtifactView::start_pdf_load`), which needs a live
    /// Tokio runtime this bare `#[gpui::test]` doesn't have. Path resolution
    /// itself doesn't care about file type — the `.pdf` case is exercised
    /// by `artifact_workspace_resolution_tests` above (pure function, no
    /// GPUI/Tokio needed).
    #[gpui::test]
    fn show_artifact_resolves_against_the_conversations_working_dir(cx: &mut gpui::TestAppContext) {
        let chat_view = chat_view_harness(cx);

        let dir = std::env::temp_dir().join("age487_show_artifact_workdir");
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("THESIS_TOPICS.md");
        std::fs::write(&file, "# Thesis topics").expect("write fixture file");

        cx.update(|cx| {
            chat_view.update(cx, |view, cx| {
                view.chat_input_state.update(cx, |state, _cx| {
                    state.set_working_dir_silent(Some(dir.clone()));
                });
                // `ExecutionSettingsModel.workspace_dir` stays at its `None`
                // default (set by `chat_view_harness` above) — the bug was
                // exactly this: nowhere else tells `show_artifact` where the
                // tool actually wrote the file.
                view.show_artifact(
                    PathBuf::from("THESIS_TOPICS.md"),
                    String::new(),
                    None,
                    true,
                    cx,
                );
            });
        });

        cx.update(|cx| {
            let resolved = chat_view.read(cx).artifact_view.read(cx).path.clone();
            assert_eq!(
                resolved,
                Some(file.clone()),
                "the relative tool path must resolve against the per-conversation \
                 working dir, not the unset global workspace"
            );
        });

        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir(&dir);
    }

    /// Fix 2: an explicit reopen ("Open in split", or the card itself) of
    /// the artifact already shown `Full` docks the panel instead of
    /// no-opping. Reverting Fix 2 (drop the `user_initiated` override) fails
    /// this: `ArtifactView::open`'s own `presentation_on_open` leaves `Full`
    /// alone when the path being reopened is already on screen.
    #[gpui::test]
    fn user_initiated_reopen_of_a_full_artifact_docks(cx: &mut gpui::TestAppContext) {
        let chat_view = chat_view_harness(cx);

        let dir = std::env::temp_dir().join("age487_show_artifact_dock");
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("report.md");
        std::fs::write(&file, "# report").expect("write fixture file");

        cx.update(|cx| {
            chat_view.update(cx, |view, cx| {
                view.chat_input_state.update(cx, |state, _cx| {
                    state.set_working_dir_silent(Some(dir.clone()));
                });
                // First open (Closed -> Docked), then force Full the way
                // the user's own "expand" control would.
                view.show_artifact(PathBuf::from("report.md"), String::new(), None, true, cx);
                view.artifact_view.update(cx, |artifact, cx| {
                    artifact.set_mode(ArtifactMode::Full, cx);
                });
            });
            assert_eq!(
                chat_view.read(cx).artifact_view.read(cx).mode,
                ArtifactMode::Full,
                "setup: the panel should be Full before the reopen under test"
            );

            // The reopen under test: same path, explicit user click.
            chat_view.update(cx, |view, cx| {
                view.show_artifact(PathBuf::from("report.md"), String::new(), None, true, cx);
            });
        });

        cx.update(|cx| {
            assert_eq!(
                chat_view.read(cx).artifact_view.read(cx).mode,
                ArtifactMode::Docked,
                "an explicit reopen of the same artifact already shown Full must dock \
                 the panel, or \"Open in split\" is a no-op"
            );
        });

        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir(&dir);
    }

    /// AGE-758: a finished `/agent` (delegation) turn used to always render
    /// "Worked for a moment" — `finalize_delegation_progress` dropped the
    /// row's `live_trace` without ever stamping `total_duration`, so
    /// `format_worked_for` (see `transcript::adapter`) never got a real
    /// duration to show. `start_delegation_progress` now starts a clock and
    /// `finalize_delegation_progress` stamps it before the trace is frozen.
    #[gpui::test]
    fn slash_agent_turn_reports_its_duration(cx: &mut gpui::TestAppContext) {
        use chatty_core::models::message_types::ToolSource;

        let chat_view = chat_view_harness(cx);

        cx.update(|cx| {
            chat_view.update(cx, |view, cx| {
                view.start_delegation_progress(
                    UNTAGGED_CALL,
                    "[Agent: worker] do the thing",
                    ToolSource::Local,
                    cx,
                );
            });
        });

        // A real (if tiny) sleep so the stamped duration is not just a
        // zero-length window between two `Instant::now()` calls.
        std::thread::sleep(std::time::Duration::from_millis(5));

        cx.update(|cx| {
            chat_view.update(cx, |view, cx| {
                view.finalize_delegation_progress(
                    UNTAGGED_CALL,
                    true,
                    Some("done".to_string()),
                    cx,
                );
            });
        });

        cx.update(|cx| {
            let view = chat_view.read(cx);
            let idx = view
                .delegation_progress_msg_idx
                .expect("the finalized row's index is kept so parent-stream updates skip it");
            let trace_view = view.messages[idx]
                .system_trace_view
                .clone()
                .expect("the delegation row always has a trace view");
            let duration = trace_view.read(cx).get_trace().total_duration;
            assert!(
                duration.is_some_and(|d| d.as_millis() > 0),
                "a finished /agent turn must carry its real elapsed time, not None \
                 (which renders as \"Worked for a moment\" regardless of how long it ran)"
            );
        });
    }

    /// AGE-542: the `last_*` artifact lookups borrow each message's trace
    /// (stored or live) instead of cloning the whole history every frame.
    /// Two messages each hold a PDF tool result; the latest one wins.
    #[gpui::test]
    fn last_pdf_artifact_picks_the_latest_pdf_through_borrowed_traces(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::chatty::views::message_component::{DisplayMessage, MessageRole};
        use crate::chatty::views::trace_components::SystemTraceView;
        use chatty_core::models::message_types::{
            SystemTrace, ToolCallBlock, ToolCallState, ToolSource,
        };

        let chat_view = chat_view_harness(cx);

        let dir = std::env::temp_dir().join("age542_last_pdf_artifact");
        let _ = std::fs::create_dir_all(&dir);
        let older = dir.join("older.pdf");
        let newer = dir.join("newer.pdf");
        std::fs::write(&older, "%PDF-1.4 older").expect("write fixture file");
        std::fs::write(&newer, "%PDF-1.4 newer").expect("write fixture file");

        let pdf_trace = |id: &str, path: &std::path::Path| {
            let mut trace = SystemTrace::new();
            trace.add_tool_call(ToolCallBlock {
                id: id.to_string(),
                tool_name: "compile_typst".to_string(),
                display_name: "compile_typst".to_string(),
                input: "{}".to_string(),
                output: Some(format!(
                    r#"{{"output_path":"{}"}}"#,
                    path.display().to_string().replace('\\', "\\\\")
                )),
                output_preview: None,
                state: ToolCallState::Success,
                duration: None,
                text_before: String::new(),
                source: ToolSource::Local,
                execution_engine: None,
            });
            trace
        };
        let message = |system_trace_view, live_trace| DisplayMessage {
            role: MessageRole::Assistant,
            content: "Done.".into(),
            is_streaming: false,
            system_trace_view,
            live_trace,
            is_markdown: true,
            attachments: Vec::new(),
            feedback: None,
            history_index: None,
            swarm_tree: None,
            is_notice: false,
        };

        cx.update(|cx| {
            chat_view.update(cx, |view, cx| {
                // Older turn: finalized, trace stored in its view.
                let stored_trace = pdf_trace("call-older", &older);
                let stored = cx.new(|_cx| SystemTraceView::new(stored_trace));
                view.messages.push(message(Some(stored), None));
                // Newer turn: trace still live.
                view.messages
                    .push(message(None, Some(pdf_trace("call-newer", &newer))));
            });
        });

        cx.update(|cx| {
            let found = chat_view.read(cx).last_pdf_artifact(cx).map(|(p, _)| p);
            assert_eq!(found, Some(newer.clone()), "the latest PDF must win");
        });

        // Drop the newer turn: the stored trace of the older one is found.
        cx.update(|cx| {
            chat_view.update(cx, |view, _cx| {
                view.messages.pop();
            });
            let found = chat_view.read(cx).last_pdf_artifact(cx).map(|(p, _)| p);
            assert_eq!(found, Some(older.clone()), "a stored trace is read too");
        });

        let _ = std::fs::remove_file(&older);
        let _ = std::fs::remove_file(&newer);
        let _ = std::fs::remove_dir(&dir);
    }
}
