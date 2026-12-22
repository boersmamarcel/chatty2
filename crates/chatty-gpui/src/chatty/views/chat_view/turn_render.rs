//! Rendering of one transcript turn and its body.

use super::*;

impl ChatView {
    /// Render one transcript turn.
    ///
    /// One item at a time, because the measuring list asks for items
    /// individually. Everything shared across a frame — the adapted turns, the
    /// index of the last settled assistant turn — is resolved in
    /// `prepare_render`, not recomputed here.
    pub(super) fn render_turn(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(turn) = self.turns.get(ix).cloned() else {
            return div().into_any_element();
        };
        let inner = self.render_turn_body(turn, window, cx);
        div()
            .w_full()
            .px_4()
            .pb(TURN_GAP)
            .child(inner)
            .into_any_element()
    }

    /// The turn itself, without the list's own insets.
    fn render_turn_body(
        &mut self,
        turn: Turn,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let last_visible_assistant_idx = self.last_settled_assistant_idx;

        let entity = cx.entity();
        let plan = self.agent_task_snapshot.clone();
        let open_artifact = self.artifact_view.read(cx).path().cloned();
        let live_elapsed = self.stream_started_at.map(|t| t.elapsed()).or_else(|| {
            self.is_thinking_indicator_visible(cx)
                .then(|| self.thinking_indicator.read(cx).elapsed())
        });
        let Some(msg) = self.messages.get(turn.message_index) else {
            return div().into_any_element();
        };
        let history_index = msg.history_index;
        let is_last_message = last_visible_assistant_idx == Some(turn.message_index);
        let entity_clone = entity.clone();
        let entity_for_diff = entity.clone();
        let entity_for_feedback = entity.clone();
        let entity_for_regenerate = entity.clone();
        let entity_for_triggered = entity.clone();
        let mut streaming_slot = if msg.is_streaming {
            self.streaming_parse_cache.take()
        } else {
            None
        };
        let on_open: OpenArtifact = {
            let entity = entity.clone();
            Rc::new(move |open: ArtifactOpen, cx| {
                entity.update(cx, |view, cx| {
                    view.show_artifact(open.path, open.source, open.old, true, cx);
                });
            })
        };
        let on_open_table: OpenTable = {
            let entity = entity.clone();
            Rc::new(move |open: TableOpen, cx| {
                entity.update(cx, |view, cx| {
                    view.show_table(open.preview, cx);
                });
            })
        };
        let on_activity_toggle = {
            let entity = entity.clone();
            Rc::new(move |block_id: u64, cx: &mut App| {
                entity.update(cx, |view, cx| {
                    let current = view.activity_expanded.get(&block_id).copied();
                    // Missing key → settled success is collapsed; toggle opens.
                    let next = !current.unwrap_or(false);
                    view.activity_expanded.insert(block_id, next);
                    cx.notify();
                });
            })
        };
        let swarm_actions = SwarmActions {
            toggle: {
                let entity = entity.clone();
                Rc::new(move |block_id: u64, cx: &mut App| {
                    entity.update(cx, |view, cx| {
                        // Missing key → the tree is open; toggle folds it.
                        let current = view.activity_expanded.get(&block_id).copied();
                        view.activity_expanded
                            .insert(block_id, !current.unwrap_or(true));
                        cx.notify();
                    });
                })
            },
            fold_node: {
                let entity = entity.clone();
                Rc::new(move |msg_idx, name, fold, cx| {
                    entity.update(cx, |view, cx| {
                        view.fold_swarm_node(msg_idx, &name, fold, cx)
                    });
                })
            },
            open_node: {
                let entity = entity.clone();
                Rc::new(move |msg_idx, name, window, cx| {
                    entity.update(cx, |view, cx| {
                        view.open_swarm_node(msg_idx, name, window, cx);
                    });
                })
            },
            stop_node: Rc::new(move |name, cx| swarm::stop_swarm_node(&name, cx)),
            run: self.delegation_run_name(turn.message_index),
        };

        // Folded turns keep receipts + the assistant message; only the
        // work trace (thinking / activity / diffs) is hidden.
        //
        // The to-do list goes above the "Working for" fold rather than inside
        // the trace under it: the plan frames the work, so it reads first.
        // A plan block with no todos yet renders nothing and is left out, so
        // it cannot open an empty gap above the fold.
        let plan_has_todos = plan
            .as_ref()
            .is_some_and(|snapshot| snapshot.write_todos_called && !snapshot.todos.is_empty());
        let mut plan_elements: Vec<AnyElement> = Vec::new();
        let mut typed: Vec<AnyElement> = Vec::new();
        for block in turn
            .blocks
            .iter()
            .filter(|block| block_visible_in_turn(&turn, block))
            .filter(|block| !self.is_floating_approval_copy(block))
        {
            let is_plan = matches!(block, Block::Plan { .. });
            if is_plan && !plan_has_todos {
                continue;
            }
            let element = {
                let activity_open = match block {
                    Block::Activity { id, .. } | Block::SwarmTree { id, .. } => {
                        self.activity_expanded.get(&id.0).copied()
                    }
                    _ => None,
                };
                render_typed_block(
                    block,
                    turn.message_index,
                    Some(on_open.clone()),
                    Some(on_open_table.clone()),
                    plan.as_ref(),
                    activity_open,
                    turn.streaming,
                    Some(on_activity_toggle.clone()),
                    open_artifact.as_deref(),
                    Some(&swarm_actions),
                    window,
                    cx,
                )
            };
            if is_plan {
                let probe = self.plan_card_bounds.clone();
                let element = div()
                    .relative()
                    .w_full()
                    .child(element)
                    .child(
                        canvas(move |bounds, _, _| probe.set(Some(bounds)), |_, _, _, _| {})
                            .absolute()
                            .top_0()
                            .left_0()
                            .size_full(),
                    )
                    .into_any_element();
                plan_elements.push(element);
            } else {
                typed.push(element);
            }
        }

        let show_work_fold = turn_has_work_fold(&turn);
        let work_header = show_work_fold.then(|| {
            let streaming = turn.streaming;
            let label = if streaming {
                format_working_for(live_elapsed.unwrap_or_default())
            } else {
                format_worked_for(turn.elapsed)
            };
            // A line under the fold: while the turn runs it names the newest
            // action behind a segment for its kind of work, one action at a
            // time, each fading in over the last, whatever became of it
            // (failures wait in the group rows). Once the turn settles the
            // same line carries the tally, so the row keeps its height and
            // the answer below it does not jump when the turn ends.
            let fold_line = if streaming {
                turn.blocks
                    .iter()
                    .rev()
                    .find_map(|block| match block {
                        Block::Activity { tools, .. } => tools.last(),
                        _ => None,
                    })
                    .map(|tool| FoldLine::Live {
                        tool_id: tool.id.clone(),
                        phase: phase_label(classify_tool(&tool.tool_name)),
                        action: live_headline(tool),
                    })
            } else {
                let tools = turn.blocks.iter().flat_map(|block| match block {
                    Block::Activity { tools, .. } => tools.as_slice(),
                    _ => &[],
                });
                let tally = RunTally::from_tools(tools);
                (tally != RunTally::default()).then(|| FoldLine::Settled(tally.sentence()))
            };
            let msg_index = turn.message_index;
            let entity = entity.clone();
            let collapsed = turn.collapsed;
            let chevron = if collapsed {
                IconName::ChevronRight
            } else {
                IconName::ChevronDown
            };
            let header = div()
                .id(ElementId::NamedInteger("turn-fold".into(), turn.id))
                .h(px(crate::chatty::views::transcript::COLLAPSED_TURN_HEIGHT))
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .px_3()
                .when(streaming, |this| this.text_sm())
                .when(!streaming, |this| this.text_xs())
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(if streaming {
                    cx.theme().foreground
                } else {
                    cx.theme().muted_foreground
                })
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                    entity.update(cx, |view, cx| {
                        view.collapsed_turns.insert(msg_index, !collapsed);
                        cx.notify();
                    });
                })
                .child(label)
                .child(
                    Icon::new(chevron)
                        .size_3()
                        .text_color(cx.theme().muted_foreground),
                );
            div()
                .flex()
                .flex_col()
                .w_full()
                .child(header)
                .when_some(fold_line, |this, line| {
                    let row = div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .px_3()
                        .pb_2()
                        .min_w_0()
                        .text_xs();
                    this.child(match line {
                        FoldLine::Live {
                            tool_id,
                            phase,
                            action,
                        } => row
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .px_2()
                                    .rounded_md()
                                    .bg(cx.theme().muted)
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(cx.theme().foreground)
                                    .child(phase),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .truncate()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(action),
                            )
                            .with_animation(
                                ElementId::Name(format!("turn-live-action-{tool_id}").into()),
                                Animation::new(Duration::from_millis(LIVE_FADE_MS)),
                                |this, delta| this.opacity(0.4 + 0.6 * delta),
                            )
                            .into_any_element(),
                        FoldLine::Settled(sentence) => row
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .truncate()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(sentence),
                            )
                            .into_any_element(),
                    })
                })
                .into_any_element()
        });
        let file_overview = (!turn.collapsed && show_work_fold).then(|| {
            let changes = file_changes_from_turn(&turn);
            (!changes.is_empty()).then(|| TurnFileOverview::new(changes).into_any_element())
        });
        let skip_empty_message = msg.content.is_empty() && work_header.is_some();

        let mut msg_for_text = msg.clone();
        if !typed.is_empty() || work_header.is_some() {
            msg_for_text.system_trace_view = None;
        }
        let text = render_message(
            &msg_for_text,
            turn.message_index,
            is_last_message,
            &self.collapsed_tool_calls,
            &self.diff_expanded,
            &self.triggered_folds,
            &mut MessageRenderCaches {
                parsed: &mut self.parsed_cache,
                streaming: &mut streaming_slot,
            },
            move |msg_idx, tool_idx, cx| {
                entity_clone.update(cx, |chat_view, cx| {
                    let key = (msg_idx, tool_idx);
                    let current = chat_view
                        .collapsed_tool_calls
                        .get(&key)
                        .copied()
                        .unwrap_or(true);
                    chat_view.collapsed_tool_calls.insert(key, !current);
                    cx.notify();
                });
            },
            move |msg_idx, tool_idx, cx| {
                entity_for_diff.update(cx, |chat_view, cx| {
                    let key = (msg_idx, tool_idx);
                    let current = chat_view.diff_expanded.get(&key).copied().unwrap_or(false);
                    chat_view.diff_expanded.insert(key, !current);
                    cx.notify();
                });
            },
            move |msg_idx, feedback, cx| {
                entity_for_feedback.update(cx, |chat_view, cx| {
                    if let Some(display_msg) = chat_view.messages.get_mut(msg_idx) {
                        display_msg.feedback = feedback.clone();
                    }
                    if let Some(h_idx) = history_index {
                        cx.emit(ChatViewEvent::FeedbackChanged {
                            history_index: h_idx,
                            feedback,
                        });
                    }
                    cx.notify();
                });
            },
            move |_msg_idx, cx| {
                entity_for_regenerate.update(cx, |_chat_view, cx| {
                    if let Some(h_idx) = history_index {
                        cx.emit(ChatViewEvent::RegenerateMessage {
                            history_index: h_idx,
                        });
                    }
                });
            },
            move |h_idx, cx| {
                entity_for_triggered.update(cx, |chat_view, cx| {
                    if let Some(fold) = chat_view.triggered_folds.get_mut(&h_idx) {
                        fold.open = !fold.open;
                        cx.notify();
                    }
                });
            },
            Some(on_open_table.clone()),
            cx,
        );
        if streaming_slot.is_some() {
            self.streaming_parse_cache = streaming_slot;
        }
        if typed.is_empty() && plan_elements.is_empty() && work_header.is_none() {
            text
        } else {
            let gap = if skip_empty_message && typed.is_empty() {
                px(2.)
            } else {
                px(8.)
            };
            div()
                .flex()
                .flex_col()
                .gap(gap)
                .w_full()
                .children(plan_elements)
                .children(work_header)
                .children(file_overview.flatten())
                .children(typed)
                .when(!skip_empty_message, |this| this.child(text))
                .into_any_element()
        }
    }
}
