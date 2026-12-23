//! Message-sending operations for `ChattyApp`.
//!
//! This file is one of the `impl ChattyApp` extension modules under
//! `app_controller/` (sibling to `conversation_ops`, `export_ops`,
//! `slash_commands`). Splitting them across files keeps each one focused;
//! they share the controller's full state via `impl ChattyApp` blocks.
//!
//! # What lives here
//!
//! - `send_message` — the top-level entry point that creates / resumes a
//!   conversation, validates attachments against the selected model's
//!   capabilities, kicks off the stream, and wires the response back through
//!   `StreamManager`.
//! - `handle_regeneration` — mutates the conversation history before
//!   re-streaming.
//! - The `handle_stream_manager_event` dispatcher that turns `StreamManager`
//!   events into UI updates on `ChatView`.
//! - `finalize_completed_stream`, `finalize_stopped_stream`,
//!   `handle_feedback_changed`, `stop_stream`.
//!
//! # What does NOT live here
//!
//! - The actual streaming loop, attachment conversion, and Azure / auth
//!   helpers — those moved to `message_ops_internals.rs` (a private sibling
//!   module) to keep this file focused on the `ChattyApp` surface.
//! - Stream lifecycle primitives — `chatty::models::stream_manager`.
//! - Conversation persistence — `conversation_ops`.
//! - Slash-command dispatch — `slash_commands`.
//!
//! See `docs/stream-manager.md` for the full stream architecture.

use super::message_ops_internals::{
    LlmStreamParams, attachment_to_user_content, is_pdf_path, run_llm_stream,
    select_recent_assistant_attachments,
};
use super::*;
use crate::chatty::views::transcript::inline_chat_attachments;
use chatty_core::session::{Arrival, Decision, Delegation, QueuedId, TurnEnd};

/// What the composer sends, as the mailbox holds it while a turn streams
/// (AGE-482). The `TurnInput` is built at dispatch, where the attachment
/// filtering and the user bubble already happen.
#[derive(Debug, Clone)]
pub(super) struct QueuedSend {
    pub message: String,
    pub attachments: Vec<PathBuf>,
    /// The `<terminal_context>` block the composer attached (AGE-587),
    /// taken when the message was sent, not when it runs.
    pub terminal_context: Option<String>,
    /// Dragged files and the open artifact (`composer_context` blocks),
    /// read when the message was sent.
    pub context_blocks: Vec<String>,
    /// `/agent <name> <prompt>`: hand the turn to that agent through the
    /// conversation's broker instead of asking the model (AGE-744).
    /// `message` is then the command as typed.
    pub delegation: Option<Delegation>,
}

/// Where a protocol follow-up for `conv_id` goes (AGE-525).
#[derive(Debug)]
pub(super) enum FollowUpPlacement {
    /// The conversation is on screen or its turn runs: hand it to `route`.
    Route(QueuedSend),
    /// A background conversation: put in its mailbox without dispatching;
    /// the mailbox's decision (queued, or refused).
    Held(Decision<QueuedSend>),
}

/// Decide where a protocol follow-up for `conv_id` goes, without looking at
/// which conversation is on screen beyond `on_screen`. A background
/// conversation that is not streaming keeps it at the front of its own
/// mailbox as a follow-up; it runs when the user next sends there.
pub(super) fn place_follow_up(
    mailboxes: &mut std::collections::HashMap<String, chatty_core::session::Mailbox<QueuedSend>>,
    conv_id: &str,
    on_screen: bool,
    turn_active: bool,
    send: QueuedSend,
) -> FollowUpPlacement {
    if on_screen || turn_active {
        return FollowUpPlacement::Route(send);
    }
    // `turn_active: true` so the mailbox queues it at the front instead of
    // asking for a dispatch, which would send into the conversation on screen.
    let decision = mailboxes
        .entry(conv_id.to_string())
        .or_default()
        .arrive(Arrival::FollowUp(send), true);
    FollowUpPlacement::Held(decision)
}

impl ChattyApp {
    /// Send a message to the LLM and stream the response.
    ///
    /// Spawns an async task that:
    /// 1. Ensures a conversation exists (creates one if needed)
    /// 2. Sets up UI with user message + assistant placeholder
    /// 3. Filters attachments based on provider capabilities
    /// 4. Runs the stream loop (forwards chunks to StreamManager)
    /// 5. Extracts trace and calls `finalize_stream()` on StreamManager
    ///
    /// UI updates, finalization, title generation, token usage, and persistence
    /// are handled by `handle_stream_manager_event()` reacting to StreamManager events.
    ///
    /// While the active conversation's turn is streaming the message is
    /// queued in its mailbox instead and runs once the turn ends (AGE-482).
    pub(super) fn send_message(
        &mut self,
        message: String,
        attachments: Vec<PathBuf>,
        terminal_context: Option<String>,
        context_blocks: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        self.send(
            QueuedSend {
                message,
                attachments,
                terminal_context,
                context_blocks,
                delegation: None,
            },
            cx,
        );
    }

    /// `/agent <name> <prompt>`: a turn of the active conversation that
    /// hands `delegation` to its agent through the conversation's own broker
    /// (ADR-0020), so the delegation row and its swarm tree show exactly as
    /// for a model-issued `invoke_agent` (AGE-744). Queued like any message
    /// while a turn streams.
    pub(super) fn send_delegation(
        &mut self,
        delegation: Delegation,
        workspace_line: Option<String>,
        cx: &mut Context<Self>,
    ) {
        // The workspace rides under the command, in the transcript and in
        // history alike, so a reload shows the same turn (AGE-822).
        let message = match workspace_line {
            Some(line) => format!("{}\n\n{line}", delegation.user_text()),
            None => delegation.user_text(),
        };
        self.send(
            QueuedSend {
                message,
                attachments: Vec::new(),
                terminal_context: None,
                context_blocks: Vec::new(),
                delegation: Some(delegation),
            },
            cx,
        );
    }

    fn send(&mut self, send: QueuedSend, cx: &mut Context<Self>) {
        let Some(conv_id) = self.active_conversation_id(cx) else {
            // No conversation yet: nothing can be streaming in it.
            self.send_message_inner(send, TurnKind::Human, cx);
            return;
        };
        // One writer per conversation (HX-13, AGE-2122): while another
        // device holds it, a turn here would fork the conversation from the
        // account's copy. Refuse with the holder's words and give the text
        // back; "Continue here" takes it over first.
        if let Some(message) = self.held_elsewhere(&conv_id, cx) {
            // Dragged files go back as chips with the text (AGE-2169).
            let text = std::iter::once(send.message)
                .chain(send.context_blocks)
                .collect::<Vec<_>>()
                .join("\n");
            self.chat_view.update(cx, |view, cx| {
                view.chat_input_state().update(cx, |input, cx| {
                    input.restore_draft_text(text, cx);
                });
            });
            self.notify_window(message, cx);
            self.refresh_follow_up(cx);
            return;
        }
        // A running turn that can take it in gets it at its next step
        // (AGE-2329); attachments and `/agent` wait for the turn to end.
        let arrival = if self.steering.contains(&conv_id)
            && self.turn_is_active(&conv_id, cx)
            && send.attachments.is_empty()
            && send.delegation.is_none()
        {
            let text = std::iter::once(send.message.as_str())
                .chain(send.context_blocks.iter().map(String::as_str))
                .chain(send.terminal_context.as_deref())
                .collect::<Vec<_>>()
                .join("\n");
            Arrival::Steer {
                message: send,
                text,
            }
        } else {
            Arrival::Message(send)
        };
        self.route(&conv_id, arrival, cx);
    }

    /// A message the user sent mid-turn reached the model (AGE-2329): out
    /// of the queue, and into the transcript where it landed when the
    /// conversation is on screen.
    pub(super) fn steer_delivered(&mut self, conv_id: &str, text: &str, cx: &mut Context<Self>) {
        let landed = self
            .mailboxes
            .get_mut(conv_id)
            .map(|mailbox| mailbox.take_landed())
            .unwrap_or_default();
        let showing = self
            .chat_view
            .read(cx)
            .conversation_id()
            .is_some_and(|id| id == conv_id);
        if showing {
            let shown: Vec<String> = if landed.is_empty() {
                vec![text.to_string()]
            } else {
                landed
                    .into_iter()
                    .map(|queued| {
                        std::iter::once(queued.message.message)
                            .chain(queued.message.context_blocks)
                            .chain(queued.message.terminal_context)
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .collect()
            };
            self.chat_view.update(cx, |view, cx| {
                for text in shown {
                    view.steer_delivered(text, cx);
                }
            });
        }
        self.refresh_queue_view(conv_id, None, cx);
    }

    /// "Send now" on a queued message: take it out of the queue and run it
    /// instead of the streaming turn, ahead of anything still queued.
    pub(super) fn send_queued_now(&mut self, id: QueuedId, cx: &mut Context<Self>) {
        let Some(conv_id) = self.active_conversation_id(cx) else {
            return;
        };
        let message = self.mailboxes.get(&conv_id).and_then(|mailbox| {
            mailbox
                .pending()
                .find(|q| q.id == id)
                .map(|q| q.message.clone())
        });
        let Some(message) = message else {
            return;
        };
        // The running turn may already have taken it in (AGE-2329): then it
        // was delivered, and sending it again would run it twice.
        if self.route(&conv_id, Arrival::Withdraw(id), cx) {
            self.route(&conv_id, Arrival::Interrupt(message), cx);
        }
    }

    /// "Remove" on a queued message.
    pub(super) fn withdraw(&mut self, id: QueuedId, cx: &mut Context<Self>) {
        if let Some(conv_id) = self.active_conversation_id(cx) {
            self.route(&conv_id, Arrival::Withdraw(id), cx);
        }
    }

    /// Inject an agent-protocol / loop-guard follow-up for the LLM without
    /// showing a user bubble. The plan UI (To-dos card / strip) is the only
    /// visible signal for todo-protocol nudges. Queued behind the streaming
    /// turn if there is one (AGE-242 / D3; one slot).
    ///
    /// It goes to `conv_id`, the conversation whose turn asked for it, never
    /// to whichever one is on screen (AGE-525): a conversation in the
    /// background keeps it queued until the user next sends there.
    pub(super) fn send_protocol_follow_up(
        &mut self,
        conv_id: &str,
        message: String,
        cx: &mut Context<Self>,
    ) {
        let send = QueuedSend {
            message,
            attachments: vec![],
            terminal_context: None,
            context_blocks: Vec::new(),
            delegation: None,
        };
        let on_screen = self.active_conversation_id(cx).as_deref() == Some(conv_id);
        let turn_active = self.turn_is_active(conv_id, cx);
        match place_follow_up(&mut self.mailboxes, conv_id, on_screen, turn_active, send) {
            FollowUpPlacement::Route(send) => {
                self.route(conv_id, Arrival::FollowUp(send), cx);
            }
            FollowUpPlacement::Held(Decision::Refused(refusal)) => {
                warn!(conv_id, %refusal, "Protocol follow-up not queued");
            }
            FollowUpPlacement::Held(_) => {
                debug!(
                    conv_id,
                    "Protocol follow-up waits in a background conversation"
                );
            }
        }
    }

    pub(super) fn active_conversation_id(&self, cx: &App) -> Option<String> {
        cx.try_global::<ConversationsStore>()
            .and_then(|store| store.active_id().cloned())
    }

    pub(super) fn turn_is_active(&self, conv_id: &str, cx: &App) -> bool {
        cx.try_global::<GlobalStreamManager>()
            .and_then(|g| g.get())
            .map(|mgr| mgr.read(cx).is_streaming(conv_id))
            .unwrap_or(false)
    }

    /// Hand `arrival` to `conv_id`'s mailbox and do what it says. Whether it
    /// withdrew a message.
    pub(super) fn route(
        &mut self,
        conv_id: &str,
        arrival: Arrival<QueuedSend>,
        cx: &mut Context<Self>,
    ) -> bool {
        let active = self.turn_is_active(conv_id, cx);
        let decision = self
            .mailboxes
            .entry(conv_id.to_string())
            .or_default()
            .arrive(arrival, active);
        let mut notice = None;
        let withdrawn = matches!(decision, Decision::Withdrawn(_));
        match decision {
            Decision::Dispatch(next) => {
                let kind = next.turn_kind();
                self.send_message_inner(next.message, kind, cx);
            }
            Decision::Cancel => {
                // "Send now" keeps a running shell command going in the
                // background instead of cutting it off (AGE-2363).
                self.detach_running_command(conv_id, cx);
                self.cancel_active_stream(cx)
            }
            Decision::Refused(refusal) => {
                warn!(conv_id, %refusal, "Message not sent");
                notice = Some(format!("Not sent: {refusal}."));
            }
            Decision::Queued { .. } | Decision::Withdrawn(_) | Decision::Nothing => {}
        }
        self.refresh_queue_view(conv_id, notice, cx);
        withdrawn
    }

    /// The transcript shows the active conversation's queue.
    pub(super) fn queued_items(&self, conv_id: &str) -> Vec<(QueuedId, String, bool)> {
        self.mailboxes
            .get(conv_id)
            .map(|mailbox| {
                mailbox
                    .pending()
                    .filter(|q| !q.follow_up && !q.notice)
                    .map(|q| (q.id, q.message.message.clone(), mailbox.is_steering(q.id)))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn refresh_queue_view(
        &mut self,
        conv_id: &str,
        notice: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let showing = self
            .chat_view
            .read(cx)
            .conversation_id()
            .is_some_and(|id| id == conv_id);
        if !showing {
            return;
        }
        // Background commands' notes waiting for the user (AGE-2363).
        let notice = notice.or_else(|| {
            self.mailboxes
                .get(conv_id)
                .filter(|mailbox| mailbox.notice_waits_for_user())
                .map(|_| {
                    format!(
                        "A background command finished. Background commands already started \
                         {} replies in a row on their own, so the agent reads this when you \
                         send your next message.",
                        chatty_core::session::MAX_NOTICE_TURNS
                    )
                })
        });
        let queued = self.queued_items(conv_id);
        self.chat_view.update(cx, |view, cx| {
            view.set_queued_messages(queued, notice, cx);
        });
    }

    fn send_message_inner(&mut self, send: QueuedSend, kind: TurnKind, cx: &mut Context<Self>) {
        // A person's turn shows as their bubble; a follow-up does not.
        let show_in_transcript = kind == TurnKind::Human;
        let QueuedSend {
            message,
            attachments,
            terminal_context,
            context_blocks,
            delegation,
        } = send;
        debug!(
            message = %message,
            attachment_count = attachments.len(),
            show_in_transcript,
            "send_message called"
        );

        // Block message sending until app is ready (initial conversation created/loaded)
        if !self.is_ready {
            // A dropped send is indistinguishable from a hung model, so this
            // has to be loud (AGE-151, and CLAUDE.md's no-silent-failures
            // rule).
            warn!(
                show_in_transcript,
                "Message dropped: app is not ready yet (no conversation loaded)"
            );
            return;
        }

        let chat_view = self.chat_view.clone();
        let sidebar = self.sidebar_view.clone();
        let app_entity = cx.entity();

        // Get the conversation ID for task tracking
        // If no conversation exists, we'll create one inside the async block
        let conv_id_for_task = cx.global::<ConversationsStore>().active_id().cloned();
        let needs_conversation_creation = conv_id_for_task.is_none();

        // Get pending artifacts handle for existing conversations (for stream registration)
        let pending_artifacts_for_registration = conv_id_for_task.as_ref().and_then(|id| {
            cx.global::<ConversationsStore>()
                .get_conversation(id)
                .map(|c| c.pending_artifacts())
        });

        // Create shared resolved ID tracker if we need to create a conversation
        let resolved_id = if needs_conversation_creation {
            Arc::new(Mutex::new(None))
        } else {
            Arc::new(Mutex::new(conv_id_for_task.clone()))
        };

        // Clone for the async closure to use
        let resolved_id_for_closure = resolved_id.clone();

        // A local turn that asks a model takes in what the user sends
        // meanwhile at its next step (AGE-2329); the session checks the
        // setting too. A hosted turn, a delegation and a new conversation's
        // first turn keep it queued until they end.
        // A command the agent runs in the background reports back here
        // (AGE-2363).
        if let Some(id) = conv_id_for_task.as_deref() {
            self.wire_background(id, cx);
        }
        let steer_inbox = conv_id_for_task.as_ref().and_then(|id| {
            let takes_steer = delegation.is_none()
                && cx.global::<ExecutionSettingsModel>().mid_turn_messages
                && !cx.global::<ConversationsStore>().is_hosted(id);
            if !takes_steer {
                self.steering.remove(id);
                return None;
            }
            self.steering.insert(id.clone());
            Some(self.mailboxes.entry(id.clone()).or_default().steer_inbox())
        });

        // Create cancellation token for graceful stream shutdown
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_flag_for_loop = cancel_flag.clone();

        // Get StreamManager entity for dual-write
        let stream_manager = cx.try_global::<GlobalStreamManager>().and_then(|g| g.get());

        // Get active conversation and send message
        debug!("Spawning async task for LLM call");
        let resolved_id_for_failure = resolved_id.clone();
        let manager_for_failure = stream_manager.clone();
        let chat_view_for_failure = chat_view.clone();
        let task = cx.spawn(async move |weak_ctrl, cx| -> anyhow::Result<()> {
            // What was typed, to put back if the send fails before the turn.
            let typed_text = message.clone();
            let result: anyhow::Result<()> = async {
                debug!("Async task started");

                // PHASE 1: Ensure conversation exists (create if needed)
                let conv_id: String = match cx
                    .update_global::<ConversationsStore, _>(|store, _| store.active_id().cloned())
                    .map_err(|e| anyhow::anyhow!(e.to_string()))?
                {
                    Some(id) => {
                        debug!(conv_id = %id, "Found active conversation");
                        id
                    }
                    None => {
                        debug!("No active conversation found, creating one");
                        let create_task = app_entity.update(cx, |app, cx| app.create_new_conversation(cx))
                            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
                        match create_task.await {
                            Ok(id) => {
                                debug!(conv_id = %id, "Created new conversation");
                                // Update the shared resolved ID so load_conversation can find the active stream
                                if let Ok(mut resolved) = resolved_id_for_closure.lock() {
                                    *resolved = Some(id.clone());
                                    debug!(conv_id = %id, "Updated resolved conversation ID for pending task");
                                }
                                // Get conversation's PendingArtifacts handle before promoting
                                let pending_arts = cx.update(|cx| {
                                    cx.global::<ConversationsStore>()
                                        .get_conversation(&id)
                                        .map(|c| c.pending_artifacts())
                                })
                                .map_err(|e| debug!(error = ?e, "Failed to read pending artifacts handle"))
                                .ok()
                                .flatten();

                                // Promote the pending stream and wire up artifacts
                                if let Some(ref sm) = stream_manager {
                                    sm.update(cx, |mgr, _cx| {
                                        mgr.promote_pending(&id);
                                        // Wire the conversation's PendingArtifacts to the StreamState
                                        // so finalize_stream can drain them directly
                                        if let Some(arts) = pending_arts {
                                            mgr.set_pending_artifacts(&id, arts);
                                        }
                                    })
                                    .map_err(|e| debug!(error = ?e, "Failed to promote pending stream"))
                                    .ok();
                                }
                                // Showing the new conversation set the composer
                                // from its streams, before the pending one was
                                // promoted to it: no stream, so no Stop for the
                                // whole first turn of a new chat (AGE-2129). It is
                                // streaming; say so again.
                                let shown = id.clone();
                                chat_view
                                    .update(cx, |view, cx| {
                                        if view.conversation_id().map(String::as_str)
                                            == Some(shown.as_str())
                                        {
                                            view.chat_input_state().update(cx, |input, cx| {
                                                input.set_streaming(true, cx);
                                            });
                                        }
                                    })
                                    .map_err(|e| debug!(error = ?e, "Failed to mark the first turn as streaming"))
                                    .ok();
                                id
                            }
                            Err(e) => {
                                error!(error = ?e, "Failed to create conversation");

                                // Cancel pending stream on error
                                if let Some(ref sm) = stream_manager {
                                    sm.update(cx, |mgr, cx| {
                                        mgr.cancel_pending(cx);
                                    })
                                    .map_err(|e| debug!(error = ?e, "Failed to cancel pending stream on error"))
                                    .ok();
                                }

                                return Err(e);
                            }
                        }
                    }
                };

                // PHASE 2: Initialize UI with user and assistant messages
                // and add the user/assistant messages AFTER conversation exists
                chat_view.update(cx, |view, cx| {
                    view.set_conversation_id(conv_id.clone(), cx);
                    // Protocol follow-ups reach the LLM but skip the user bubble.
                    if show_in_transcript {
                        // The same text a reload shows: the snapshot after
                        // what was typed, rendered as a chip (AGE-587).
                        // Dragged files and the open artifact go between
                        // them, as chips too.
                        let shown = std::iter::once(message.as_str())
                            .chain(context_blocks.iter().map(String::as_str))
                            .chain(terminal_context.as_deref())
                            .collect::<Vec<_>>()
                            .join("\n");
                        view.add_user_message(shown, attachments.clone(), cx);
                        debug!("User message added to UI");
                    } else {
                        debug!("Protocol follow-up: skipping user bubble in transcript");
                    }
                    // Start assistant message in UI
                    view.start_assistant_message(cx);
                    debug!("Assistant message started");
                    cx.notify();
                }).map_err(|e| anyhow::anyhow!(e.to_string()))?;
                debug!(conv_id = %conv_id, "Set conversation ID on chat view");

                // Force sidebar to re-render by notifying it explicitly
                // This ensures the new conversation appears immediately
                sidebar.update(cx, |_sidebar, cx| {
                    cx.notify();
                }).map_err(|e| debug!(error = ?e, "Failed to refresh sidebar after creating conversation"))
                .ok();

                let needs_agent_workspace_refresh = cx
                    .update_global::<ConversationsStore, _>(|store, cx| {
                        let settings = cx.global::<ExecutionSettingsModel>();
                        store.get_conversation(&conv_id).map(|conv| {
                            let effective_workspace_dir = conv
                                .working_dir()
                                .cloned()
                                .or_else(|| settings.workspace_dir.as_ref().map(PathBuf::from));
                            let needs_refresh = agent_workspace_needs_refresh(
                                conv.agent_workspace_dir().map(|p| p.as_path()),
                                effective_workspace_dir.as_deref(),
                            );
                            if needs_refresh {
                                debug!(
                                    conv_id = %conv_id,
                                    agent_workspace_dir = ?conv.agent_workspace_dir(),
                                    effective_workspace_dir = ?effective_workspace_dir,
                                    "Workspace directory changed, agent rebuild needed"
                                );
                            }
                            needs_refresh
                        })
                    })
                    .map_err(|e| anyhow::anyhow!(e.to_string()))?
                    .unwrap_or(false);

                if needs_agent_workspace_refresh {
                    info!(
                        conv_id = %conv_id,
                        "Refreshing conversation agent before send to apply latest workspace"
                    );
                    rebuild_conversation_agent(&conv_id, cx).await?;
                }

                // Extract capabilities synchronously; the session snapshots
                // the history itself when the turn begins.
                let (provider_supports_pdf, provider_supports_images, assistant_att_paths) = cx
                    .update_global::<ConversationsStore, _>(|store, cx| {
                        if let Some(conv) = store.get_conversation(&conv_id) {
                            let model_id = conv.model_id().to_string();

                            // Get capabilities from ModelsModel
                            let (supports_pdf, supports_images) = cx
                                .global::<ModelsModel>()
                                .get_model(&model_id)
                                .map(|m| (m.supports_pdf, m.supports_images))
                                .unwrap_or((false, false)); // Safe fallback if model not found

                            // Clear any leftover artifacts from a previous stream
                            if let Ok(mut artifacts) = conv.pending_artifacts().lock() {
                                artifacts.clear();
                            }

                            // Computed inside the store borrow so we don't have to
                            // clone every MessageEntry (trace JSON included) just to
                            // read one entry's attachment paths (finding B1, AGE-219).
                            let assistant_att_paths = select_recent_assistant_attachments(
                                conv.entries(),
                                supports_images,
                                supports_pdf,
                            );

                            Ok((supports_pdf, supports_images, assistant_att_paths))
                        } else {
                            Err(anyhow::anyhow!(
                                "Could not find conversation after creation/lookup"
                            ))
                        }
                    })
                    .map_err(|e| anyhow::anyhow!(e.to_string()))??;

                // PHASE 3: Prepare user content and start LLM stream
                let mut contents = vec![rig_core::message::UserContent::Text(
                    rig_core::completion::message::Text::new(message.clone()),
                )];
                // The terminal snapshot is part of the user turn, after the
                // typed text, and persisted with it (AGE-587).
                // Dragged files and the open artifact: each its own part
                // after the typed text, before the terminal snapshot.
                for block in context_blocks {
                    contents.push(rig_core::message::UserContent::Text(
                        rig_core::completion::message::Text::new(block),
                    ));
                }
                if let Some(block) = terminal_context {
                    info!(
                        tokens = chatty_core::token_budget::counter::TokenCounter::for_model("")
                            .count(&block),
                        "Attaching terminal context"
                    );
                    contents.push(rig_core::message::UserContent::Text(
                        rig_core::completion::message::Text::new(block),
                    ));
                }

                // Convert file attachments to UserContent
                // Filter based on model capabilities to prevent panics in rig-core
                for path in &attachments {
                    let is_pdf = is_pdf_path(path);
                    if is_pdf && !provider_supports_pdf {
                        warn!(?path, "Skipping PDF attachment: provider does not support PDFs");
                        continue;
                    }
                    if !is_pdf && !provider_supports_images {
                        warn!(?path, "Skipping image attachment: provider does not support images");
                        continue;
                    }
                    match attachment_to_user_content(path).await {
                        Ok(content) => contents.push(content),
                        Err(e) => warn!(?path, error = ?e, "Failed to convert attachment"),
                    }
                }

                // Include the most recent assistant-generated attachments (from the
                // immediately preceding turn only) so the LLM can reference displayed
                // images/PDFs in follow-up questions. These are sent to the LLM but kept
                // out of the persisted user message — otherwise every later turn would
                // carry and re-persist another copy of the same artifact (finding F2).
                let mut extra_llm_contents = Vec::with_capacity(assistant_att_paths.len());
                for path in &assistant_att_paths {
                    match attachment_to_user_content(path).await {
                        Ok(content) => extra_llm_contents.push(content),
                        Err(e) => warn!(
                            ?path,
                            error = ?e,
                            "Failed to include assistant attachment"
                        ),
                    }
                }

                // PHASE 4: Run shared LLM stream (approval setup, streaming, finalization)
                run_llm_stream(
                    LlmStreamParams {
                        conv_id,
                        input: TurnInput {
                            contents,
                            llm_only_contents: extra_llm_contents,
                            attachments,
                            // Only a human turn resets the todo protocol;
                            // an injected follow-up keeps its turn's state.
                            kind,
                            turn_budget: None,
                            delegation,
                            steer: steer_inbox,
                        },
                        chat_view,
                        stream_manager,
                        cancel_flag: cancel_flag_for_loop,
                        weak_ctrl,
                    },
                    cx,
                )
                .await
            }
            .await;
            let failed_conv = resolved_id_for_failure.lock().ok().and_then(|id| id.clone());
            cx.update(|app| {
                end_failed_task(
                    result,
                    failed_conv.as_deref(),
                    manager_for_failure.as_ref(),
                    Some((&chat_view_for_failure, typed_text)),
                    app,
                )
            })
            .map_err(|e| anyhow::anyhow!(e.to_string()))?
        });

        // Register stream with StreamManager (owns task + cancel flag)
        if let Some(manager) = cx.try_global::<GlobalStreamManager>().and_then(|g| g.get()) {
            if let Some(ref conv_id) = conv_id_for_task {
                manager.update(cx, |mgr, cx| {
                    mgr.register_stream(
                        conv_id.clone(),
                        task,
                        cancel_flag,
                        pending_artifacts_for_registration,
                        cx,
                    );
                });
            } else if needs_conversation_creation {
                // For new conversations, pending_artifacts will be available after
                // Conversation::new() creates them. We pass None here; the follow-up
                // logic falls back to checking the conversation's artifacts directly.
                manager.update(cx, |mgr, cx| {
                    mgr.register_pending_stream(task, resolved_id, cancel_flag, None, cx);
                });
                debug!("Registered pending stream until conversation is created");
            }
        } else {
            error!("StreamManager not available! Stream events will not be emitted.");
        }
    }

    /// Handle events from StreamManager for decoupled UI updates
    pub(super) fn handle_stream_manager_event(
        &mut self,
        event: &StreamManagerEvent,
        cx: &mut Context<Self>,
    ) {
        let chat_view = self.chat_view.clone();

        match event {
            StreamManagerEvent::StreamStarted { conversation_id } => {
                debug!(conv_id = %conversation_id, "StreamManager: stream started");

                // Protect this conversation from LRU eviction while streaming
                if conversation_id != "__pending__" {
                    cx.update_global::<ConversationsStore, _>(|store, _| {
                        store.mark_streaming(conversation_id);
                    });
                }
                // A new conversation's first turn: its shell exists now
                // (AGE-2363).
                self.wire_background(conversation_id, cx);

                // Set streaming UI state if this is the active conversation
                let conv_id = conversation_id.clone();
                cx.defer(move |cx| {
                    chat_view.update(cx, |view, cx| {
                        if view.conversation_id().map(|s| s.as_str()) == Some(conv_id.as_str())
                            || conv_id == "__pending__"
                        {
                            view.chat_input_state().update(cx, |input, cx| {
                                input.set_streaming(true, cx);
                            });
                            // A new stream folds a new swarm (TB-4).
                            view.reset_swarm_rows();
                        }
                    });
                });
            }
            StreamManagerEvent::TextChunk {
                conversation_id,
                text,
            } => {
                let text = text.clone();
                chat_view.update(cx, |view, cx| {
                    if view.conversation_id() == Some(conversation_id) {
                        view.append_assistant_text(&text, cx);
                    }
                });
            }
            StreamManagerEvent::ToolCallStarted {
                conversation_id,
                id,
                name,
            } => {
                let id = id.clone();
                let name = name.clone();

                if name == "invoke_agent" {
                    // Suppress ToolCallBlock in the UI — the sub-agent progress
                    // system will handle visualisation via the progress channel.
                    self.active_invoke_agent_ids.insert(id);
                } else {
                    let source = chatty_core::models::message_types::classify_tool_source(&name);
                    chat_view.update(cx, |view, cx| {
                        if view.conversation_id() == Some(conversation_id) {
                            view.handle_tool_call_started(id, name, source, cx);
                        }
                    });
                }
            }
            StreamManagerEvent::ToolCallInput {
                conversation_id,
                id,
                arguments,
            } => {
                let id = id.clone();
                let arguments = arguments.clone();

                if !self.active_invoke_agent_ids.contains(&id) {
                    chat_view.update(cx, |view, cx| {
                        if view.conversation_id() == Some(conversation_id) {
                            view.handle_tool_call_input(id, arguments, cx);
                        }
                    });
                }
            }
            StreamManagerEvent::ToolCallResult {
                conversation_id,
                id,
                result,
            } => {
                let id = id.clone();
                let result = result.clone();

                if self.active_invoke_agent_ids.remove(&id) {
                    // invoke_agent result — the delegation progress already
                    // finalized via the progress channel; skip creating a ToolCallBlock result.
                } else {
                    chat_view.update(cx, |view, cx| {
                        if view.conversation_id() == Some(conversation_id) {
                            view.handle_tool_call_result(id, result, cx);
                        }
                    });
                }
            }
            StreamManagerEvent::ToolCallError {
                conversation_id,
                id,
                error,
            } => {
                let id = id.clone();
                let error = error.clone();

                if self.active_invoke_agent_ids.remove(&id) {
                    // invoke_agent error — the delegation progress handles error
                    // finalization via the progress channel.
                } else {
                    chat_view.update(cx, |view, cx| {
                        if view.conversation_id() == Some(conversation_id) {
                            view.handle_tool_call_error(id, error, cx);
                        }
                    });
                }
            }
            StreamManagerEvent::ApprovalRequested {
                conversation_id,
                id,
                command,
                is_sandboxed,
                asker,
            } => {
                debug!(id = %id, command = %command, sandboxed = is_sandboxed, "StreamManager: approval requested");
                let id = id.clone();
                let command = command.clone();
                let is_sandboxed = *is_sandboxed;
                let asker = asker.clone();

                chat_view.update(cx, |view, cx| {
                    if view.conversation_id() == Some(conversation_id) {
                        view.handle_approval_requested(id, command, is_sandboxed, asker, cx);
                    }
                });
            }
            StreamManagerEvent::ClarificationRequested {
                conversation_id,
                id,
                questions,
            } => {
                debug!(id = %id, questions = questions.len(), "StreamManager: clarification requested");
                let id = id.clone();
                let questions = questions.clone();

                chat_view.update(cx, |view, cx| {
                    if view.conversation_id() == Some(conversation_id) {
                        view.handle_clarification_requested(id, questions, cx);
                    }
                });
            }
            StreamManagerEvent::ApprovalResolved {
                conversation_id,
                id,
                approved,
            } => {
                debug!(id = %id, approved = approved, "StreamManager: approval resolved");
                let id = id.clone();
                let approved = *approved;

                chat_view.update(cx, |view, cx| {
                    if view.conversation_id() == Some(conversation_id) {
                        view.handle_approval_resolved(&id, approved, cx);
                    }
                });
            }
            StreamManagerEvent::TokenUsage { .. } => {
                // Token usage is handled during stream finalization, not per-chunk
            }
            StreamManagerEvent::SteerDelivered {
                conversation_id,
                text,
            } => {
                let (conv_id, text) = (conversation_id.clone(), text.clone());
                self.steer_delivered(&conv_id, &text, cx);
            }
            StreamManagerEvent::TurnProgress {
                conversation_id,
                turn,
                tokens,
            } => {
                let (turn, tokens) = (*turn, *tokens);
                chat_view.update(cx, |view, cx| {
                    if view.conversation_id() == Some(conversation_id) {
                        view.chat_input_state().update(cx, |input, cx| {
                            input.record_turn_progress(turn, tokens, cx);
                        });
                        // The running indicator reads it on the next render.
                        cx.notify();
                    }
                });
            }
            StreamManagerEvent::SwarmTreeChanged {
                conversation_id,
                trace,
            } => {
                // Priced at the roster's current rates, as the session prices
                // the conversation's own lines (AGE-682).
                let book = cx
                    .try_global::<ModelsModel>()
                    .map(|models| models.price_book())
                    .unwrap_or_default();
                chat_view.update(cx, |view, cx| {
                    if view.conversation_id() == Some(conversation_id) {
                        view.set_swarm_trace(trace, &book, cx);
                    }
                });
            }
            StreamManagerEvent::StreamEnded {
                conversation_id,
                epoch,
                status,
                token_usage,
                trace_json,
                pending_artifacts,
            } => {
                debug!(conv_id = %conversation_id, epoch = *epoch, status = ?status, "StreamManager: stream ended");

                // `StreamEnded` is delivered on the next effect flush, but a
                // protocol follow-up registers the next stream synchronously
                // right after `finalize_stream` returns. Without this guard,
                // turn N's end event arrives after turn N+1 has started and
                // tears it down: the UI stops streaming, and the still-empty
                // response is committed as an empty assistant message
                // (AGE-151).
                let is_current = cx
                    .try_global::<GlobalStreamManager>()
                    .and_then(|g| g.get())
                    .map(|mgr| mgr.read(cx).is_current_epoch(conversation_id, *epoch))
                    .unwrap_or(true);
                if !is_current {
                    warn!(
                        conv_id = %conversation_id,
                        epoch = *epoch,
                        "Ignoring StreamEnded from a superseded stream"
                    );
                    return;
                }

                // Nothing more arrives for this stream's swarm: a run still
                // drawn as running was stopped with the turn (TB-4).
                chat_view.update(cx, |view, cx| {
                    if view.conversation_id() == Some(conversation_id) {
                        view.settle_swarm_trees(cx);
                    }
                });

                // Allow this conversation to be evicted again
                if conversation_id != "__pending__" {
                    cx.update_global::<ConversationsStore, _>(|store, _| {
                        store.unmark_streaming(conversation_id);
                    });
                }

                // Update UI streaming state
                chat_view.update(cx, |view, cx| {
                    if view.conversation_id() == Some(conversation_id)
                        || conversation_id == "__pending__"
                    {
                        view.chat_input_state().update(cx, |input, cx| {
                            input.set_streaming(false, cx);
                        });
                    }
                });

                match status {
                    StreamStatus::Completed => {
                        // Drain artifacts queued by AddAttachmentTool.
                        // Primary source: StreamState.pending_artifacts (set via set_pending_artifacts).
                        // Fallback: drain directly from the conversation's pending_artifacts
                        // (for edge cases where set_pending_artifacts wasn't wired).
                        let artifacts = pending_artifacts
                            .clone()
                            .or_else(|| {
                                cx.try_global::<ConversationsStore>()
                                    .and_then(|store| store.get_conversation(conversation_id))
                                    .and_then(|conv| {
                                        conv.pending_artifacts()
                                            .lock()
                                            .ok()
                                            .map(|mut v| v.drain(..).collect::<Vec<_>>())
                                    })
                                    .filter(|v| !v.is_empty())
                                    .inspect(|v| {
                                        warn!(
                                            conv_id = %conversation_id,
                                            count = v.len(),
                                            "Artifacts missing from event, recovered via fallback drain"
                                        );
                                    })
                            })
                            .unwrap_or_default();
                        let inline_attachments = inline_chat_attachments(artifacts);

                        self.finalize_completed_stream(
                            conversation_id,
                            token_usage.clone(),
                            trace_json.clone(),
                            inline_attachments.clone(),
                            cx,
                        );

                        // Update display message with attachment paths
                        if !inline_attachments.is_empty() {
                            chat_view.update(cx, |view, cx| {
                                if view.conversation_id() == Some(conversation_id)
                                    || conversation_id == "__pending__"
                                {
                                    view.set_last_assistant_attachments(inline_attachments, cx);
                                }
                            });
                        }
                    }
                    StreamStatus::Cancelled | StreamStatus::Error(_)
                        if conversation_id != "__pending__" =>
                    {
                        // Pending streams have no conversation yet — only UI
                        // reset (done above). An errored turn is finalized
                        // like a stopped one, so the session's turn is closed:
                        // a stall or a connection failure keeps the turn with
                        // a fixed note as its reply (AGE-1438), any other
                        // error rolls an empty turn back as before, so no
                        // user message is left dangling either way.
                        self.finalize_stopped_stream(
                            conversation_id,
                            status,
                            token_usage.clone(),
                            trace_json.clone(),
                            cx,
                        );
                    }
                    _ => {}
                }

                // Clear streaming message and trace from Conversation model
                cx.update_global::<ConversationsStore, _>(|store, _cx| {
                    if let Some(conv) = store.get_conversation_mut(conversation_id) {
                        conv.set_streaming_message(None);
                        conv.set_streaming_trace(None);
                        conv.clear_streaming_delegation_traces();
                        conv.set_streaming_turn_messages(None);
                    }
                });

                self.drain_mailbox(conversation_id, status, cx);
            }
        }
    }

    /// The turn ended: run the next queued message, if the mailbox says so
    /// (AGE-482). Only for the conversation on screen — `send_message_inner`
    /// sends to the active conversation, so a queue left behind by a switch
    /// waits until the user sends there again.
    fn drain_mailbox(&mut self, conv_id: &str, status: &StreamStatus, cx: &mut Context<Self>) {
        self.steering.remove(conv_id);
        if conv_id == "__pending__" || self.active_conversation_id(cx).as_deref() != Some(conv_id) {
            return;
        }
        let end = match status {
            StreamStatus::Completed => TurnEnd::Completed,
            StreamStatus::Cancelled => TurnEnd::Cancelled,
            _ => TurnEnd::Error,
        };
        let next = self
            .mailboxes
            .get_mut(conv_id)
            .and_then(|mailbox| mailbox.turn_ended(end));
        if let Some(next) = next {
            let kind = next.turn_kind();
            self.send_message_inner(next.message, kind, cx);
        }
        self.refresh_queue_view(conv_id, None, cx);
    }

    /// Stop the currently active stream for the current conversation.
    /// Queued messages stay queued: Stop means "be quiet", not "run the next
    /// one" (AGE-482).
    pub fn stop_stream(&mut self, cx: &mut Context<Self>) {
        if let Some(conv_id) = self.active_conversation_id(cx) {
            let active = self.turn_is_active(&conv_id, cx);
            if let Some(mailbox) = self.mailboxes.get_mut(&conv_id) {
                let _ = mailbox.arrive(Arrival::Stop, active);
            }
        }
        self.cancel_active_stream(cx);
    }

    /// Delegates to StreamManager which sets the cancellation token and emits StreamEnded.
    fn cancel_active_stream(&mut self, cx: &mut Context<Self>) {
        let conv_id = cx
            .try_global::<ConversationsStore>()
            .and_then(|store| store.active_id().cloned())
            .unwrap_or_else(|| "__pending__".to_string());

        debug!(conv_id = %conv_id, "stop_stream called");

        // Unblock any `ask_user` call still waiting on an answer, so cancelling
        // cannot leave a tool parked until its timeout.
        if let Some(session) = cx.global::<ConversationsStore>().get_session(&conv_id) {
            session.clarifications().cancel_all();
        }
        // A conversation running online is stopped by telling the server: the
        // cancel flag StreamManager sets below only stops this client draining
        // frames, and the server's loop would otherwise run the turn to its
        // end without us (AGE-298).
        if let Some(cancel) = cx
            .global::<ConversationsStore>()
            .get_hosted(&conv_id)
            .map(|hosted| hosted.cancel())
        {
            cx.background_spawn(cancel).detach();
        }
        self.chat_view.update(cx, |view, cx| {
            view.clear_pending_clarification(cx);
            view.clear_pending_approval(cx);
        });

        // Extract trace before stopping.
        // Try ChatView first, fall back to Conversation model streaming_trace.
        let trace_from_view = self
            .chat_view
            .update(cx, |view, _cx| view.extract_current_trace());
        let trace = trace_from_view.or_else(|| {
            cx.try_global::<ConversationsStore>()
                .and_then(|store| store.get_conversation(&conv_id))
                .and_then(|conv| conv.streaming_trace().cloned())
        });
        let trace_json = trace.and_then(|trace| match serde_json::to_value(&trace) {
            Ok(val) => Some(val),
            Err(e) => {
                error!(error = ?e, "Failed to serialize trace in stop_stream");
                None
            }
        });

        // Set trace on StreamManager so it's included in the StreamEnded event
        if let Some(manager) = cx.try_global::<GlobalStreamManager>().and_then(|g| g.get()) {
            manager.update(cx, |mgr, _cx| {
                mgr.set_trace(&conv_id, trace_json);
            });

            // Delegate cancellation to StreamManager
            // This sets cancel flag, drops task, emits StreamEnded(Cancelled)
            manager.update(cx, |mgr, cx| {
                mgr.stop_stream(&conv_id, cx);
            });
        }

        cx.notify();
    }

    /// Handle the finalization of a successfully completed stream.
    /// Called from handle_stream_manager_event when StreamEnded with Completed status.
    ///
    /// Reads the accumulated response text from `ConversationsStore.streaming_message`
    /// (the single source of truth for streaming content).
    ///
    /// Performs:
    /// 1. Finalize assistant message in UI (stop streaming animation)
    /// 2. Save response + trace to conversation model
    /// 3. Process token usage and calculate cost
    /// 4. Generate title for first exchange (async)
    /// 5. Update sidebar with title/cost
    /// 6. Persist conversation to disk
    fn finalize_completed_stream(
        &mut self,
        conversation_id: &str,
        token_usage: Option<TokenUsage>,
        trace_json: Option<serde_json::Value>,
        artifact_paths: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let chat_view = self.chat_view.clone();
        let sidebar = self.sidebar_view.clone();
        let conv_id = conversation_id.to_string();

        // 1. Finalize UI - stop streaming animation
        chat_view.update(cx, |view, cx| {
            if view.conversation_id().map(|s| s.as_str()) == Some(conv_id.as_str()) {
                view.finalize_assistant_message(cx);
            }
        });

        // 2. Hand the turn's usage to the session and finish the turn there
        //    under the one shared empty-turn rule (AGE-243 / D4). The session
        //    prices the usage at the barrier (AGE-351).
        let (should_generate_title, assistant_history_index, rolled_back_text) =
            cx.update_global::<ConversationsStore, _>(|store, _cx| {
                let Some(session) = store.get_session_mut(&conv_id) else {
                    error!(conv_id = %conv_id, "Could not find conversation to finalize");
                    return (false, None, None);
                };
                if let Some(usage) = token_usage.clone() {
                    session.record_turn_usage(usage);
                }
                let has_trace = trace_json.is_some();
                match session.finish_turn(trace_json, artifact_paths) {
                    None => {
                        warn!(conv_id = %conv_id, "Stream completed with no turn to finish");
                        (false, None, None)
                    }
                    Some(TurnOutcome::DroppedAndRolledBack(text)) => {
                        // A turn that produced neither text nor a trace has
                        // nothing to persist. Committing it wrote an empty
                        // assistant message into history — the
                        // billed-but-empty turn in AGE-151 — which is worse
                        // than no turn at all: it is indistinguishable from
                        // a real empty answer and it goes back to the
                        // provider on the next request.
                        warn!(
                            conv_id = %conv_id,
                            "Stream completed with no text and no trace; dropping the turn rather than persisting an empty message"
                        );
                        (false, None, Some(text))
                    }
                    Some(TurnOutcome::Persisted) => {
                        let should_gen = session.should_generate_title();
                        let (msg_count, traces_len) = session
                            .conversation()
                            .map(|conv| (conv.message_count(), conv.entries().len()))
                            .unwrap_or((0, 0));
                        // The assistant message was just pushed; its index is msg_count - 1
                        let assistant_idx = msg_count.saturating_sub(1);
                        debug!(conv_id = %conv_id, msg_count, traces_len, has_trace, should_gen, "Response finalized in conversation");
                        (should_gen, Some(assistant_idx), None)
                    }
                }
            });

        // On rollback, put the text back into the composer rather than
        // silently losing what the user typed (AGE-243).
        if let Some(text) = rolled_back_text {
            chat_view.update(cx, |view, cx| {
                restore_rolled_back_text(view, &conv_id, text, cx);
            });
        }

        // 2b. Set history_index on the last assistant DisplayMessage so feedback
        //     clicks on freshly-streamed messages are properly persisted.
        if let Some(h_idx) = assistant_history_index {
            chat_view.update(cx, |view, cx| {
                if view.conversation_id().map(|s| s.as_str()) == Some(conv_id.as_str()) {
                    view.set_last_assistant_history_index(h_idx, cx);
                }
            });
        }

        // 3. Token usage: recorded on the conversation by the session above;
        //    overlay the budget and sync the sidebar cost here.
        if let Some(usage) = token_usage {
            debug!(
                input_tokens = usage.input_tokens,
                output_tokens = usage.output_tokens,
                cache_read_tokens = usage.cache_read_tokens,
                cache_write_tokens = usage.cache_write_tokens,
                api_turn_count = usage.api_turn_count,
                "Processing token usage"
            );

            // The last request's prompt is the actual context size; the
            // exchange total sums every request in the turn and over-states
            // it by a factor of the tool-call count.
            let (actual_input, actual_output) = match usage.last_call() {
                Some(call) => (call.prompt_tokens(), usage.output_tokens),
                None => (usage.prompt_tokens(), usage.output_tokens),
            };

            cx.update_global::<ConversationsStore, _>(|store, _cx| {
                // Sync metadata so sidebar cost matches the live conversation cost
                // after every turn (not just the first turn where title is generated).
                let cost_and_title = store.get_conversation(&conv_id).map(|c| {
                    (
                        c.token_usage().total_estimated_cost_usd,
                        c.title().to_string(),
                    )
                });
                if let Some((cost, title)) = cost_and_title {
                    let now_ts = std::time::SystemTime::now()
                        .duration_since(std::time::SystemTime::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs() as i64;
                    store.upsert_metadata(&conv_id, &title, cost, now_ts);
                }
            });

            // Overlay the pre-send estimate with the actual API-reported token counts.
            // This lets the popover show both the estimate (computed before send) and the
            // real numbers from the provider in the same snapshot.
            if cx.has_global::<GlobalTokenBudget>() {
                cx.global::<GlobalTokenBudget>()
                    .update_with_actuals(actual_input, actual_output);
            }

            // 3c. Auto-summarize when context is critically full and the setting is enabled.
            // Reads the (now-patched) snapshot to check real utilization from the provider.
            let should_auto_summarize = cx
                .try_global::<TokenTrackingSettings>()
                .map(|s| s.auto_summarize)
                .unwrap_or(false);

            if should_auto_summarize {
                let is_critical = cx
                    .try_global::<GlobalTokenBudget>()
                    .and_then(|g| g.receiver.borrow().clone())
                    .map(|snap| snap.status().is_critical())
                    .unwrap_or(false);

                if is_critical {
                    let conv_id_for_summary = conv_id.clone();
                    cx.spawn(async move |_weak, cx| {
                        let data = cx
                            .update_global::<ConversationsStore, _>(|store, _cx| {
                                store
                                    .get_conversation(&conv_id_for_summary)
                                    .map(|conv| (conv.agent().clone(), conv.messages()))
                            })
                            .map_err(|e| anyhow::anyhow!(e.to_string()))?;

                        if let Some((agent, history)) = data {
                            // Compute midpoint from the captured snapshot so it stays
                            // consistent with the history slice passed to the LLM, even
                            // if new messages arrive while summarization is in flight.
                            let midpoint = history.len() / 2;
                            match summarize_oldest_half(&agent, &history).await {
                                Ok(result) => {
                                    info!(
                                        conv_id = %conv_id_for_summary,
                                        messages_summarized = result.messages_summarized,
                                        estimated_tokens_freed = result.estimated_tokens_freed,
                                        "Auto-summarization complete"
                                    );
                                    cx.update_global::<ConversationsStore, _>(|store, _cx| {
                                        if let Some(conv) =
                                            store.get_conversation_mut(&conv_id_for_summary)
                                        {
                                            conv.replace_history(result.new_history, midpoint);
                                        }
                                    })
                                    .map_err(
                                        |e| warn!(error = ?e, "Failed to apply auto-summarization"),
                                    )
                                    .ok();
                                }
                                Err(e) => {
                                    warn!(error = ?e, "Auto-summarization failed");
                                }
                            }
                        }

                        Ok::<_, anyhow::Error>(())
                    })
                    .detach();
                }
            }
        }

        // 4. Update sidebar with latest data
        self.refresh_sidebar(cx);

        // 5. Generate title for first exchange (async) + persist
        if should_generate_title {
            let conv_id_for_title = conv_id.clone();
            let sidebar_for_title = sidebar.clone();

            cx.spawn(async move |weak, cx| {
                // Get agent and history for title generation
                let title_data = cx
                    .update_global::<ConversationsStore, _>(|store, _cx| {
                        store
                            .get_conversation(&conv_id_for_title)
                            .map(|conv| (conv.agent().clone(), conv.messages()))
                    })
                    .map_err(|e| anyhow::anyhow!(e.to_string()))?;

                if let Some((agent, history)) = title_data {
                    match generate_title(&agent, &history).await {
                        Ok(new_title) => {
                            debug!(title = %new_title, "Generated title");

                            cx.update_global::<ConversationsStore, _>(|store, _cx| {
                                if let Some(conv) = store.get_conversation_mut(&conv_id_for_title) {
                                    conv.set_title(new_title.clone());
                                }
                                // Compute cost separately to avoid simultaneous borrow
                                let cost = store
                                    .get_conversation(&conv_id_for_title)
                                    .map(|c| c.token_usage().total_estimated_cost_usd)
                                    .unwrap_or(0.0);
                                let now_ts = std::time::SystemTime::now()
                                    .duration_since(std::time::SystemTime::UNIX_EPOCH)
                                    .unwrap_or_default()
                                    .as_secs() as i64;
                                // Also update metadata so sidebar reflects the new title
                                store.upsert_metadata(&conv_id_for_title, &new_title, cost, now_ts);
                            })
                            .map_err(|e| warn!(error = ?e, "Failed to update conversation title"))
                            .ok();

                            // Persist so the generated title survives a restart — the
                            // synchronous save later in send_message already ran by the
                            // time this completes (finding F7, AGE-218).
                            if let Some(app) = weak.upgrade() {
                                app.update(cx, |app, cx| {
                                    app.persist_conversation(&conv_id_for_title, cx);
                                    // The title reaches the account too (AGE-2124):
                                    // the push after the turn ran before it, and a
                                    // pull would otherwise put the account's "New
                                    // Chat" back over it.
                                    app.push_after_turn(&conv_id_for_title, cx);
                                })
                                .map_err(|e| {
                                    warn!(error = ?e, "Failed to persist conversation after title generation")
                                })
                                .ok();
                            }

                            // Update sidebar with new title from metadata
                            sidebar_for_title
                                .update(cx, |sidebar, cx| {
                                    let store = cx.global::<ConversationsStore>();
                                    let total = store.count();
                                    let convs = store.list_recent_metadata(sidebar.visible_limit());
                                    sidebar.set_conversations(convs, cx);
                                    sidebar.set_total_count(total);
                                })
                                .map_err(|e| {
                                    warn!(error = ?e, "Failed to update sidebar with new title")
                                })
                                .ok();
                        }
                        Err(e) => {
                            warn!(error = ?e, "Title generation failed");
                        }
                    }
                }

                Ok::<_, anyhow::Error>(())
            })
            .detach();
        }

        // 6-8. Persist to disk, and — if enabled in training settings — write
        // the ATIF / JSONL auto-exports from the same ConversationData built
        // for the save, instead of rebuilding it per export (finding F3,
        // AGE-220).
        let export_atif = cx
            .try_global::<TrainingSettingsModel>()
            .map(|s| s.atif_auto_export)
            .unwrap_or(false);
        let export_jsonl = cx
            .try_global::<TrainingSettingsModel>()
            .map(|s| s.jsonl_auto_export)
            .unwrap_or(false);
        self.persist_and_export_conversation(&conv_id, export_atif, export_jsonl, cx);

        // 9. A synced conversation this device holds goes up to the account.
        //    Queued here, sent on its own task: the turn never waits on it.
        self.push_after_turn(&conv_id, cx);
    }

    /// Handle the finalization of a stopped stream (partial response saving).
    /// Called from handle_stream_manager_event when StreamEnded with Cancelled status.
    ///
    /// Reads the accumulated partial response from `ConversationsStore.streaming_message`
    /// (the single source of truth for streaming content).
    fn finalize_stopped_stream(
        &mut self,
        conversation_id: &str,
        status: &StreamStatus,
        token_usage: Option<TokenUsage>,
        trace_json: Option<serde_json::Value>,
        cx: &mut Context<Self>,
    ) {
        let chat_view = self.chat_view.clone();
        let conv_id = conversation_id.to_string();

        // Close the assistant message in the UI: marked cancelled after a
        // Stop, simply finished after an error.
        let cancelled = matches!(status, StreamStatus::Cancelled);
        chat_view.update(cx, |view, cx| {
            if view.conversation_id().map(|s| s.as_str()) == Some(conv_id.as_str()) {
                if cancelled {
                    view.mark_message_cancelled(cx);
                } else {
                    view.finalize_assistant_message(cx);
                }
            }
        });

        // Finish the turn on the session under the one shared empty-turn
        // rule (AGE-243 / D4) — an empty assistant message would cause LLM
        // API errors (400 Bad Request) on the next request — except that a
        // stall or a connection failure keeps its turn, with a fixed note as
        // the reply when it had no text (AGE-1438). The session prices the
        // usage at the barrier (AGE-351).
        let (assistant_history_index, rolled_back_text, kept_note) =
            cx.update_global::<ConversationsStore, _>(|store, _cx| {
                let Some(session) = store.get_session_mut(&conv_id) else {
                    return (None, None, None);
                };
                if let Some(usage) = token_usage {
                    session.record_turn_usage(usage);
                }
                match session.finish_turn(trace_json, Vec::new()) {
                    None => (None, None, None),
                    Some(TurnOutcome::DroppedAndRolledBack(text)) => {
                        // No content was received before the turn ended. The
                        // user message that triggered this stream was rolled
                        // back to avoid a trailing user message with no
                        // assistant response, which would break the
                        // alternating User/Assistant pattern expected by LLM
                        // APIs.
                        debug!(
                            conv_id = %conv_id,
                            "Stream ended with no content — skipped empty assistant message"
                        );
                        (None, Some(text), None)
                    }
                    Some(TurnOutcome::Persisted) => {
                        let idx = session
                            .conversation()
                            .map(|conv| conv.message_count())
                            .unwrap_or(0)
                            .saturating_sub(1);
                        // A kept failed turn's reply is a fixed note the
                        // stream never carried; the view has to be told.
                        let kept_note = session
                            .conversation()
                            .and_then(|conv| conv.kept_failed_turn_note());
                        debug!(conv_id = %conv_id, "Partial response saved to conversation after stop");
                        (Some(idx), None, kept_note)
                    }
                }
            });

        // On rollback, put the text back into the composer rather than
        // silently losing what the user typed (AGE-243).
        if let Some(text) = rolled_back_text {
            chat_view.update(cx, |view, cx| {
                restore_rolled_back_text(view, &conv_id, text, cx);
            });
        }

        if let Some(note) = kept_note {
            chat_view.update(cx, |view, cx| {
                if view.conversation_id().map(|s| s.as_str()) == Some(conv_id.as_str()) {
                    view.show_kept_failed_turn_note(&note, cx);
                }
            });
        }

        // Set history_index on the cancelled assistant message for feedback persistence
        if let Some(h_idx) = assistant_history_index {
            chat_view.update(cx, |view, cx| {
                if view.conversation_id().map(|s| s.as_str()) == Some(conv_id.as_str()) {
                    view.set_last_assistant_history_index(h_idx, cx);
                }
            });
        }

        // Persist to disk
        self.persist_conversation(&conv_id, cx);
    }

    /// Handle feedback change: update ConversationsStore and persist
    pub(super) fn handle_feedback_changed(
        &self,
        history_index: usize,
        feedback: Option<MessageFeedback>,
        cx: &mut Context<Self>,
    ) {
        let conv_id = cx.global::<ConversationsStore>().active_id().cloned();

        if let Some(conv_id) = conv_id {
            cx.update_global::<ConversationsStore, _>(|store, _cx| {
                if let Some(conv) = store.get_conversation_mut(&conv_id) {
                    conv.set_message_feedback(history_index, feedback);
                }
            });
            self.persist_conversation(&conv_id, cx);
        }
    }

    /// Record a browser control handoff (AGE-156) in the active
    /// conversation's trace. Mid-stream it joins the streaming trace, which
    /// the stream's own finalization persists; once the turn has settled it
    /// is appended to the last assistant message and saved right away.
    pub(super) fn handle_browser_control_changed(
        &mut self,
        item: ToolCallBlock,
        streaming: bool,
        taken: bool,
        url: String,
        cx: &mut Context<Self>,
    ) {
        let Some(conv_id) = cx.global::<ConversationsStore>().active_id().cloned() else {
            return;
        };
        let recorded = cx.update_global::<ConversationsStore, _>(|store, _cx| {
            let Some(conv) = store.get_conversation_mut(&conv_id) else {
                return false;
            };
            if streaming {
                conv.ensure_streaming_trace().add_tool_call(item);
                false
            } else {
                conv.append_trace_item_to_last_assistant(TraceItem::ToolCall(item))
            }
        });
        if recorded {
            self.persist_conversation(&conv_id, cx);
        }

        // AGE-379: handing the browser back resumes the task. While the user
        // drove, every mutating browser tool refused with
        // `ControlHeldByUser`, so the turn that was running has either ended
        // or is about to; the trace row above only *records* the handback,
        // nothing tells the model the page moved. A release with no turn
        // running becomes an ordinary user message — visible in the
        // transcript as what resumed the agent, and in the model's history
        // so it re-snapshots instead of trusting stale element refs. A
        // release mid-stream is left to the running turn: its next tool call
        // succeeds now, and the row it just got says why.
        if !taken && !streaming {
            self.send_message(browser_handback_message(&url), vec![], None, Vec::new(), cx);
        }
    }

    /// Handle regeneration of the last assistant message.
    ///
    /// Records the original response as a DPO preference pair, removes the old
    /// assistant message from both model and UI, then re-streams using the existing
    /// conversation history (the user message is already in history, so it is NOT
    /// re-added). Uses the shared `run_llm_stream` helper for the streaming phase.
    pub(super) fn handle_regeneration(&mut self, history_index: usize, cx: &mut Context<Self>) {
        let conv_id = match cx.global::<ConversationsStore>().active_id().cloned() {
            Some(id) => id,
            None => return,
        };

        // PHASE 1: Remove old assistant message and record DPO pair
        let ok = cx.update_global::<ConversationsStore, _>(|store, _cx| {
            let conv = store.get_conversation_mut(&conv_id)?;

            if !is_regenerable_index(history_index, conv.message_count()) {
                return None;
            }

            let (original_text, original_timestamp) = conv.remove_last_assistant_message()?;

            conv.record_regeneration(
                history_index,
                original_text,
                original_timestamp.unwrap_or(0),
            );

            Some(())
        });

        if ok.is_none() {
            return;
        }

        // PHASE 2: Update UI — remove old assistant message, start fresh placeholder
        let chat_view = self.chat_view.clone();
        chat_view.update(cx, |view, cx| {
            view.remove_last_assistant_message(cx);
            view.start_assistant_message(cx);
        });

        // Persist the regeneration record before streaming
        self.persist_conversation(&conv_id, cx);

        // PHASE 3: Stream new response via shared helper
        let sidebar = self.sidebar_view.clone();
        let pending_artifacts = cx
            .global::<ConversationsStore>()
            .get_conversation(&conv_id)
            .map(|c| c.pending_artifacts());

        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_flag_for_loop = cancel_flag.clone();

        let stream_manager = cx.try_global::<GlobalStreamManager>().and_then(|g| g.get());

        let conv_id_for_task = conv_id.clone();
        let manager_for_failure = stream_manager.clone();
        let failed_conv = conv_id.clone();
        let task = cx.spawn(async move |weak_ctrl, cx| -> anyhow::Result<()> {
            let result: anyhow::Result<()> = async {
                debug!(conv_id = %conv_id, "Regeneration: starting new stream");

                // Force sidebar to re-render
                sidebar
                    .update(cx, |_sidebar, cx| {
                        cx.notify();
                    })
                    .map_err(|e| warn!(error = ?e, "Failed to refresh sidebar"))
                    .ok();

                cx.update_global::<ConversationsStore, _>(|store, _cx| {
                    if let Some(conv) = store.get_conversation(&conv_id)
                        && let Ok(mut artifacts) = conv.pending_artifacts().lock()
                    {
                        artifacts.clear();
                    }
                })
                .map_err(|e| anyhow::anyhow!(e.to_string()))?;

                // Re-run the user message at the tail of history: the session
                // takes it from there rather than adding it again.
                run_llm_stream(
                    LlmStreamParams {
                        conv_id,
                        input: TurnInput::regenerate(),
                        chat_view,
                        stream_manager,
                        cancel_flag: cancel_flag_for_loop,
                        weak_ctrl,
                    },
                    cx,
                )
                .await
            }
            .await;
            cx.update(|app| {
                end_failed_task(
                    result,
                    Some(&failed_conv),
                    manager_for_failure.as_ref(),
                    None,
                    app,
                )
            })
            .map_err(|e| anyhow::anyhow!(e.to_string()))?
        });

        // Register stream with StreamManager
        if let Some(manager) = cx.try_global::<GlobalStreamManager>().and_then(|g| g.get()) {
            manager.update(cx, |mgr, cx| {
                mgr.register_stream(conv_id_for_task, task, cancel_flag, pending_artifacts, cx);
            });
        } else {
            error!("StreamManager not available for regeneration stream");
        }
    }
}

/// Whether a rolled-back turn's text goes back into the composer: only when
/// the conversation that ended is the one on screen (AGE-3604).
fn should_restore_composer(view_conversation: Option<&str>, ended_conversation: &str) -> bool {
    view_conversation == Some(ended_conversation)
}

fn restore_rolled_back_text(
    view: &mut ChatView,
    conv_id: &str,
    text: String,
    cx: &mut Context<ChatView>,
) {
    if should_restore_composer(view.conversation_id().map(String::as_str), conv_id) {
        view.chat_input_state().update(cx, |input, cx| {
            input.restore_draft_text(text, cx);
        });
    } else {
        info!(
            conv_id = %conv_id,
            "Rolled-back text not restored: another conversation is on screen"
        );
    }
}

/// Whether the clicked reply may be regenerated: only the last history entry
/// is, because regeneration replaces the newest reply (AGE-3604).
fn is_regenerable_index(history_index: usize, message_count: usize) -> bool {
    history_index > 0 && history_index + 1 == message_count
}

/// The end of a send or regeneration task. A task that returned an error
/// never reached a `StreamEnded`; end its stream here so the conversation is
/// not left streaming for good, and give the typed text back (AGE-3604).
fn end_failed_task(
    result: anyhow::Result<()>,
    conv_id: Option<&str>,
    manager: Option<&Entity<crate::chatty::models::stream_manager::StreamManager>>,
    restore: Option<(&Entity<ChatView>, String)>,
    cx: &mut App,
) -> anyhow::Result<()> {
    let Err(e) = &result else {
        return result;
    };
    error!(conv_id = ?conv_id, error = ?e, "Turn task failed before it ended its stream");
    let Some(conv_id) = conv_id else {
        return result;
    };
    if let Some(manager) = manager {
        manager.update(cx, |mgr, cx| mgr.fail_stream(conv_id, cx));
    }
    if let Some((view, text)) = restore {
        view.update(cx, |view, cx| {
            restore_rolled_back_text(view, conv_id, text, cx)
        });
    }
    result
}

/// The user message a browser handback turns into (AGE-379). Written to the
/// model as much as to the person reading the transcript: it names the page
/// the user left the browser on and asks for a fresh look at it, because
/// every element ref the agent held is stale after a takeover.
fn browser_handback_message(url: &str) -> String {
    if url.is_empty() {
        "I've handed the browser back to you. Take a fresh look at the page and continue \
         from where I left it."
            .to_string()
    } else {
        format!(
            "I've handed the browser back to you at {url}. Take a fresh look at the page and \
             continue from where I left it."
        )
    }
}

#[cfg(test)]
mod browser_handback_tests {
    use super::browser_handback_message;

    #[test]
    fn names_the_page_the_user_left_the_browser_on() {
        let message = browser_handback_message("https://example.com/account");
        assert!(message.contains("https://example.com/account"));
        assert!(message.contains("fresh look"));
    }

    #[test]
    fn reads_without_a_url() {
        let message = browser_handback_message("");
        assert!(!message.contains("at ."));
        assert!(message.contains("handed the browser back"));
    }
}

#[cfg(test)]
mod follow_up_tests {
    use super::{FollowUpPlacement, QueuedSend, place_follow_up};
    use chatty_core::session::{Arrival, Decision, Mailbox, Refusal};
    use core::prelude::rust_2021::test;
    use std::collections::HashMap;

    fn send(text: &str) -> QueuedSend {
        QueuedSend {
            message: text.to_string(),
            attachments: vec![],
            terminal_context: None,
            context_blocks: Vec::new(),
            delegation: None,
        }
    }

    #[test]
    fn a_background_follow_up_waits_in_its_own_mailbox() {
        let mut mailboxes: HashMap<String, Mailbox<QueuedSend>> = HashMap::new();
        // B is on screen and has a message of its own waiting.
        let b = mailboxes.entry("B".to_string()).or_default();
        b.arrive(Arrival::Message(send("b's message")), true);
        // A queued something before its turn ended.
        mailboxes
            .entry("A".to_string())
            .or_default()
            .arrive(Arrival::Message(send("a's message")), true);

        let placed = place_follow_up(&mut mailboxes, "A", false, false, send("continue"));
        assert!(
            matches!(
                placed,
                FollowUpPlacement::Held(Decision::Queued { position: 1, .. })
            ),
            "{placed:?}"
        );

        let a: Vec<_> = mailboxes["A"].pending().collect();
        assert_eq!(a.len(), 2);
        assert_eq!(a[0].message.message, "continue");
        assert!(a[0].follow_up && !a[0].notice);
        assert_eq!(a[1].message.message, "a's message");

        let b: Vec<_> = mailboxes["B"].pending().collect();
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].message.message, "b's message");
        assert!(!b[0].follow_up);
    }

    #[test]
    fn a_second_background_follow_up_is_refused() {
        let mut mailboxes: HashMap<String, Mailbox<QueuedSend>> = HashMap::new();
        place_follow_up(&mut mailboxes, "A", false, false, send("one"));
        let placed = place_follow_up(&mut mailboxes, "A", false, false, send("two"));
        assert!(matches!(
            placed,
            FollowUpPlacement::Held(Decision::Refused(Refusal::FollowUpAlreadyQueued))
        ));
        assert_eq!(mailboxes["A"].len(), 1);
    }

    #[test]
    fn a_follow_up_on_screen_goes_through_route_and_dispatches_when_idle() {
        let mut mailboxes: HashMap<String, Mailbox<QueuedSend>> = HashMap::new();
        let placed = place_follow_up(&mut mailboxes, "B", true, false, send("continue"));
        let FollowUpPlacement::Route(send) = placed else {
            panic!("expected Route, got {placed:?}");
        };
        assert!(mailboxes.is_empty(), "the helper itself queued nothing");
        // What `route` then does with it while B is idle: dispatch.
        match mailboxes
            .entry("B".to_string())
            .or_default()
            .arrive(Arrival::FollowUp(send), false)
        {
            Decision::Dispatch(q) => {
                assert!(q.follow_up);
                assert_eq!(q.message.message, "continue");
            }
            other => panic!("expected Dispatch, got {other:?}"),
        }
    }

    #[test]
    fn a_follow_up_for_a_streaming_background_turn_goes_through_route() {
        let mut mailboxes: HashMap<String, Mailbox<QueuedSend>> = HashMap::new();
        let placed = place_follow_up(&mut mailboxes, "A", false, true, send("continue"));
        assert!(matches!(placed, FollowUpPlacement::Route(_)));
        assert!(mailboxes.is_empty());
    }
}

#[cfg(test)]
mod failed_turn_tests {
    use super::{end_failed_task, is_regenerable_index, should_restore_composer};
    use crate::chatty::models::stream_manager::StreamManager;
    use gpui::AppContext as _;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn composer_restores_only_on_the_conversation_that_ended() {
        assert!(!should_restore_composer(Some("B"), "A"));
        assert!(!should_restore_composer(None, "A"));
        assert!(should_restore_composer(Some("A"), "A"));
    }

    #[test]
    fn only_the_last_entry_can_be_regenerated() {
        assert!(!is_regenerable_index(1, 4));
        assert!(is_regenerable_index(3, 4));
        assert!(!is_regenerable_index(0, 1));
        assert!(!is_regenerable_index(4, 4));
    }

    #[gpui::test]
    async fn a_task_that_fails_at_once_ends_its_stream(cx: &mut gpui::TestAppContext) {
        let manager = cx.update(|cx| cx.new(|_cx| StreamManager::new()));
        cx.update(|cx| {
            manager.update(cx, |mgr, cx| {
                let task = cx.background_executor().spawn(async { Ok(()) });
                mgr.register_stream(
                    "c1".into(),
                    task,
                    Arc::new(AtomicBool::new(false)),
                    None,
                    cx,
                );
            });
        });
        assert!(manager.read_with(cx, |m, _| m.is_streaming("c1")));
        let result = cx.update(|cx| {
            end_failed_task(
                Err(anyhow::anyhow!("boom")),
                Some("c1"),
                Some(&manager),
                None,
                cx,
            )
        });
        assert!(result.is_err());
        assert!(!manager.read_with(cx, |m, _| m.is_streaming("c1")));
    }
}
