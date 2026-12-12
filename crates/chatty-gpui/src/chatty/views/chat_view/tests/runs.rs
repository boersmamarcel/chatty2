/// AGE-813: ↗ on a delegation row opens the worker's own run, even when the
/// worker delegated to no one (so no swarm tree hangs under the row).
#[cfg(test)]
mod delegation_run_tests {
    // Named imports, not a glob (see `show_artifact_integration_tests`).
    use crate::chatty::views::chat_view::{ChatView, ExecutionSettingsModel};
    use crate::chatty::views::transcript::SwarmTree;
    use chatty_core::models::conversation::UNTAGGED_CALL;
    use chatty_core::models::message_types::ToolSource;
    use chatty_core::models::token_usage::PriceBook;
    use chatty_core::services::swarm_trace::SwarmTrace;
    use chatty_core::session::SessionEvent;
    use chatty_core::tools::invoke_agent_tool::InvokeAgentProgress;
    use gpui::{AnyWindowHandle, AppContext as _, Entity};
    use gpui_component::WindowExt as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    fn harness(cx: &mut gpui::TestAppContext) -> (Entity<ChatView>, AnyWindowHandle) {
        cx.update(|cx| {
            gpui_component::init(cx);
            cx.set_global(crate::settings::models::general_model::GeneralSettingsModel::default());
            cx.set_global(ExecutionSettingsModel::default());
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

    fn started(spec: &str) -> SessionEvent {
        SessionEvent::Delegation(InvokeAgentProgress::Started {
            agent_name: spec.into(),
            prompt: "test".into(),
            source: ToolSource::Local,
        })
    }

    /// Clicking ↗ on the rendered delegation row runs the real wiring
    /// (ToolRow -> ActivityGroup -> render_typed_block -> open_node).
    #[gpui::test]
    fn clicking_open_on_a_delegation_row_opens_the_drill_in(cx: &mut gpui::TestAppContext) {
        let (view, window) = harness(cx);
        let mut vcx = gpui::VisualTestContext::from_window(window, cx);
        vcx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.start_delegation_progress(
                    UNTAGGED_CALL,
                    "[Agent: local-agent] test",
                    ToolSource::Local,
                    cx,
                );
                v.note_swarm_row("local-agent");
                // Unfold the turn's work trace, as the reader would.
                let idx = v.delegation_progress_msg_idx.expect("row");
                v.collapsed_turns.insert(idx, false);
            });
        });
        vcx.run_until_parked();
        // The activity group starts folded: open it, as the reader would.
        let header = vcx
            .debug_bounds("activity-header")
            .expect("the delegation row's activity header is drawn");
        vcx.simulate_click(header.center(), gpui::Modifiers::none());
        vcx.run_until_parked();
        // No worker yet: ↗ is drawn, clicking it opens nothing.
        let bounds = vcx
            .debug_bounds("tool-open-invoke_agent")
            .expect("the delegation row's open button is drawn");
        vcx.simulate_click(bounds.center(), gpui::Modifiers::none());
        vcx.run_until_parked();
        vcx.update(|window, cx| assert!(!window.has_active_sheet(cx)));

        let mut trace = SwarmTrace::new();
        trace.apply(&SessionEvent::TurnStarted);
        trace.apply(&started("local-agent"));
        vcx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.set_swarm_trace(&trace, &PriceBook::default(), cx)
            });
        });
        vcx.run_until_parked();
        let bounds = vcx
            .debug_bounds("tool-open-invoke_agent")
            .expect("the delegation row's open button is drawn");
        vcx.simulate_click(bounds.center(), gpui::Modifiers::none());
        vcx.run_until_parked();
        vcx.update(|window, cx| assert!(window.has_active_sheet(cx), "the drill-in opened"));
    }

    #[gpui::test]
    fn open_on_a_delegation_row_opens_that_workers_run(cx: &mut gpui::TestAppContext) {
        let (view, window) = harness(cx);
        cx.update(|cx| {
            view.update(cx, |v, cx| {
                v.start_delegation_progress(
                    UNTAGGED_CALL,
                    "[Agent: local-agent] test",
                    ToolSource::Local,
                    cx,
                );
                v.note_swarm_row("local-agent");
            });
        });
        let idx = cx.update(|cx| view.read(cx).delegation_progress_msg_idx.expect("row"));

        // Before the broker reports a worker there is no run: ↗ is disabled
        // (`ToolRow::open_state`), and nothing is offered to open.
        cx.update(|cx| assert_eq!(view.read(cx).delegation_run_name(idx), None));

        // The worker starts and delegates to no one: the row stays plain,
        // but its run is there to open.
        let mut trace = SwarmTrace::new();
        trace.apply(&SessionEvent::TurnStarted);
        trace.apply(&started("local-agent"));
        let name = cx.update(|cx| {
            view.update(cx, |v, cx| {
                v.set_swarm_trace(&trace, &PriceBook::default(), cx)
            });
            let v = view.read(cx);
            assert!(v.messages[idx].swarm_tree.is_none(), "row stays plain");
            v.delegation_run_name(idx)
                .expect("a worker exists, so ↗ has a run to open")
        });
        assert_eq!(name, "local-agent");

        // Activating ↗ runs `open_node(idx, name)`, which is this call.
        cx.update_window(window, |_, window, cx| {
            assert!(!window.has_active_sheet(cx));
            view.update(cx, |v, cx| v.open_swarm_node(idx, name.clone(), window, cx));
            assert!(window.has_active_sheet(cx), "the drill-in opened");
        })
        .unwrap();

        // It shows that worker's node.
        cx.update(|cx| {
            let tree: std::sync::Arc<SwarmTree> = view.read(cx).run_tree(idx).unwrap();
            assert_eq!(tree.nodes.len(), 1);
            assert_eq!(tree.nodes[0].name, "local-agent");
        });
    }

    /// A finished run's captured conversation reaches the drill-in's node,
    /// where the sheet reads it as chat; a run with no capture has none.
    #[gpui::test]
    fn a_finished_runs_conversation_reaches_the_drill_in(cx: &mut gpui::TestAppContext) {
        use chatty_fabric::CapturedConversation;
        use rig_core::completion::Message;

        let (view, _window) = harness(cx);
        cx.update(|cx| {
            view.update(cx, |v, cx| {
                v.start_delegation_progress(
                    UNTAGGED_CALL,
                    "[Agent: local-agent] test",
                    ToolSource::Local,
                    cx,
                );
                v.note_swarm_row("local-agent");
            });
        });
        let idx = cx.update(|cx| view.read(cx).delegation_progress_msg_idx.expect("row"));
        let conversation_of = |cx: &mut gpui::TestAppContext| {
            cx.update(|cx| {
                view.read(cx)
                    .run_tree(idx)
                    .and_then(|tree| tree.nodes[0].conversation.clone())
            })
        };

        let mut trace = SwarmTrace::new();
        trace.apply(&SessionEvent::TurnStarted);
        trace.apply(&started("local-agent"));
        cx.update(|cx| {
            view.update(cx, |v, cx| {
                v.set_swarm_trace(&trace, &PriceBook::default(), cx)
            });
        });
        assert!(conversation_of(cx).is_none(), "nothing captured yet");

        let messages = vec![Message::user("find it"), Message::assistant("found it")];
        trace.apply(&SessionEvent::Delegation(
            InvokeAgentProgress::Conversation(CapturedConversation::Messages {
                messages: serde_json::to_value(&messages).unwrap(),
            }),
        ));
        cx.update(|cx| {
            view.update(cx, |v, cx| {
                v.set_swarm_trace(&trace, &PriceBook::default(), cx)
            });
        });
        let captured = conversation_of(cx).expect("the capture reached the node");
        let entries = chatty_core::services::captured_chat::chat_entries(&captured.0).unwrap();
        assert_eq!(entries.len(), 2, "the prompt and the answer");
    }

    /// A new chat must not offer the previous chat's worker run.
    #[gpui::test]
    fn a_cleared_chat_does_not_keep_the_old_workers_run(cx: &mut gpui::TestAppContext) {
        let (view, _window) = harness(cx);
        let mut trace = SwarmTrace::new();
        trace.apply(&SessionEvent::TurnStarted);
        trace.apply(&started("local-agent"));
        cx.update(|cx| {
            view.update(cx, |v, cx| {
                v.start_delegation_progress(
                    UNTAGGED_CALL,
                    "[Agent: local-agent] t",
                    ToolSource::Local,
                    cx,
                );
                v.note_swarm_row("local-agent");
                v.set_swarm_trace(&trace, &PriceBook::default(), cx);
            });
            let idx = view.read(cx).delegation_progress_msg_idx.unwrap();
            assert!(view.read(cx).delegation_run_name(idx).is_some());
            view.update(cx, |v, cx| {
                v.clear_messages(cx);
                v.start_delegation_progress(
                    UNTAGGED_CALL,
                    "[Agent: other] t",
                    ToolSource::Local,
                    cx,
                );
                v.note_swarm_row("other");
            });
            let idx = view.read(cx).delegation_progress_msg_idx.unwrap();
            assert_eq!(view.read(cx).delegation_run_name(idx), None);
        });
    }
    /// HX-11: a cloud run's approval is known once raised, settled by its id
    /// (here or elsewhere), and a connector card names the connector.
    #[gpui::test]
    fn a_cloud_input_card_is_known_until_it_is_settled(cx: &mut gpui::TestAppContext) {
        let (view, _window) = harness(cx);
        cx.update(|cx| {
            view.update(cx, |v, cx| {
                v.set_conversation_id("conv-a".into(), cx);
                v.start_assistant_message(cx);
                assert!(!v.knows_input("approval-1"));
                v.handle_approval_requested(
                    "approval-1".into(),
                    "[shell] cargo test".into(),
                    false,
                    Some(chatty_tool_api::execution_approval_store::ApprovalAsker {
                        agent: "coder".into(),
                        chain: vec!["root".into(), "coder".into()],
                    }),
                    cx,
                );
                assert!(v.knows_input("approval-1"));
                assert_eq!(
                    v.active_approval_for_display()
                        .and_then(|p| p.asker)
                        .map(|a| a.agent),
                    Some("coder".to_string()),
                    "the asker is the card's title"
                );
                v.settle_input("approval-1", false, cx);
                assert!(!v.knows_input("approval-1"));
                assert!(v.active_approval_for_display().is_none());

                v.show_connector_sign_in(
                    crate::chatty::views::chat_view::ConnectorSignIn {
                        connector: "GitHub".into(),
                        url: Some("https://hive.example/settings/connectors".into()),
                    },
                    cx,
                );
                v.show_connector_sign_in(
                    crate::chatty::views::chat_view::ConnectorSignIn {
                        connector: "GitHub".into(),
                        url: Some("https://hive.example/settings/connectors".into()),
                    },
                    cx,
                );
                assert_eq!(v.connector_sign_ins.len(), 1, "one card per connector");
                assert_eq!(
                    crate::chatty::views::chat_view::connector_sign_in_title("GitHub"),
                    "Sign in to GitHub to continue"
                );
            });
        });
    }

    /// AGE-828: the pending approval is one card, however often the reader
    /// leaves the conversation and comes back mid-stream.
    #[gpui::test]
    fn switching_back_shows_one_pending_approval_card(cx: &mut gpui::TestAppContext) {
        let (view, _window) = harness(cx);
        cx.update(|cx| {
            view.update(cx, |v, cx| {
                v.set_conversation_id("conv-a".into(), cx);
                v.start_assistant_message(cx);
                v.handle_approval_requested("req-1".into(), "ls".into(), false, None, cx);
            });
        });
        // Away and back: the controller reloads history, restarts the
        // streaming bubble and restores the trace it kept on the model.
        for _ in 0..2 {
            cx.update(|cx| {
                view.update(cx, |v, cx| {
                    let trace = v
                        .messages
                        .iter()
                        .find_map(|m| m.live_trace.clone())
                        .expect("live trace");
                    v.set_conversation_id("conv-b".into(), cx);
                    v.load_history(&[], cx);
                    v.set_conversation_id("conv-a".into(), cx);
                    v.start_assistant_message(cx);
                    v.restore_live_trace(trace, cx);
                });
            });
        }
        cx.update(|cx| {
            view.update(cx, |v, cx| {
                v.refresh_turns(cx);
                let in_transcript = v
                    .turns
                    .shared()
                    .iter()
                    .flat_map(|t| t.blocks.iter())
                    .filter(|b| matches!(b, crate::chatty::views::transcript::Block::Approval { approval, .. } if approval.id == "req-1"))
                    .filter(|b| !v.is_floating_approval_copy(b))
                    .count();
                let floating = usize::from(
                    v.active_approval_for_display()
                        .is_some_and(|p| p.id == "req-1"),
                );
                assert_eq!((in_transcript, floating), (0, 1), "one card for one request");
            });
        });
    }
}

/// AGE-1438: a stalled or disconnected turn is kept with a fixed note as its
/// reply, and the live transcript shows it as a reload would.
#[cfg(test)]
mod kept_failed_turn_tests {
    use crate::chatty::views::chat_view::{ChatView, ExecutionSettingsModel, MessageRole};
    use chatty_core::services::{StreamErrorKind, kept_failed_turn_note};
    use gpui::{AnyWindowHandle, AppContext as _, Entity};
    use std::cell::RefCell;
    use std::rc::Rc;

    fn harness(cx: &mut gpui::TestAppContext) -> (Entity<ChatView>, AnyWindowHandle) {
        cx.update(|cx| {
            gpui_component::init(cx);
            cx.set_global(crate::settings::models::general_model::GeneralSettingsModel::default());
            cx.set_global(ExecutionSettingsModel::default());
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

    /// A turn that stalled before any output: its empty bubble is removed
    /// when the stream ends, and the note takes its place.
    #[gpui::test]
    fn an_empty_stalled_turn_shows_its_note(cx: &mut gpui::TestAppContext) {
        let (view, _window) = harness(cx);
        let note = kept_failed_turn_note(StreamErrorKind::Stalled).unwrap();
        cx.update(|cx| {
            view.update(cx, |v, cx| {
                v.start_assistant_message(cx);
                v.finalize_assistant_message(cx);
                assert!(v.messages.is_empty(), "the empty bubble is removed");
                v.show_kept_failed_turn_note(note, cx);
                let last = v.messages.last().expect("the note is shown");
                assert!(matches!(last.role, MessageRole::Assistant));
                assert_eq!(last.content, note);
                assert!(!last.is_streaming);
            });
        });
    }
}

#[cfg(test)]
mod cloud_output_tests {
    // Explicit: `super::*` would pull in `gpui::test`, which shadows `#[test]`.
    use crate::chatty::views::chat_view::{
        Block, PathBuf, Turn, append_cloud_outputs, outputs_fingerprint,
    };
    use crate::chatty::views::message_component::DisplayMessage;
    use crate::chatty::views::message_component::MessageRole;
    use crate::chatty::views::transcript::adapt_message_with_trace;

    fn assistant(history_index: usize) -> DisplayMessage {
        DisplayMessage {
            role: MessageRole::Assistant,
            content: "Done.".into(),
            is_streaming: false,
            system_trace_view: None,
            live_trace: None,
            is_markdown: true,
            attachments: Vec::new(),
            feedback: None,
            history_index: Some(history_index),
            swarm_tree: None,
            is_notice: false,
        }
    }

    fn cards(turn: &Turn) -> Vec<PathBuf> {
        turn.blocks
            .iter()
            .filter_map(|block| match block {
                Block::Artifact { path, .. } => Some(path.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn outputs_become_cards_on_the_turn_they_hang_on_and_only_there() {
        let report = PathBuf::from("/cache/v-2/report.md");
        let outputs = std::collections::BTreeMap::from([(3, vec![report.clone()])]);

        let first = assistant(1);
        let mut first_turn = adapt_message_with_trace(&first, 0, false, None);
        append_cloud_outputs(&mut first_turn, &first, &outputs);
        assert!(cards(&first_turn).is_empty());

        let second = assistant(3);
        let mut second_turn = adapt_message_with_trace(&second, 1, false, None);
        append_cloud_outputs(&mut second_turn, &second, &outputs);
        assert_eq!(cards(&second_turn), vec![report.clone()]);
        // Adding twice does not stack a second card.
        append_cloud_outputs(&mut second_turn, &second, &outputs);
        assert_eq!(cards(&second_turn), vec![report.clone()]);

        // A new file changes the turn's cache key input.
        assert_ne!(outputs_fingerprint(&[report]), outputs_fingerprint(&[]));
    }
}
