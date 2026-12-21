//! Conversation-history loading for `ChatView`.
//!
//! # What lives here
//!
//! Just `load_history` — replaces all in-view state with messages
//! deserialized from a `chatty_core::models::MessageEntry` slice. Run
//! when the user switches to a different conversation or reopens the
//! app.
//!
//! # What does NOT live here
//!
//! - Adding a single message during a live stream — `add_user_message`,
//!   `start_assistant_message`, etc. in `mod.rs`.
//! - Persisting messages — that's `Conversation` / `ConversationRepository`
//!   in `chatty-core`; this view only consumes the data.

use gpui::*;

use super::super::message_component::{DisplayMessage, MessageRole, TriggeredFold};
use super::super::message_types::{SystemTrace, UserMessage};
use super::super::transcript::inline_chat_attachments;
use super::ChatView;

impl ChatView {
    /// Load message history from a conversation
    pub fn load_history(
        &mut self,
        entries: &[chatty_core::models::MessageEntry],
        cx: &mut Context<Self>,
    ) {
        use rig_core::completion::Message;

        // Clear any pending approval from previous conversation
        self.pending_approval = None;
        self.pending_clarification = None;
        self.connector_sign_ins.clear();
        self.artifact_dismissed = false;
        self.artifact_view.update(cx, |view, cx| {
            view.set_mode(crate::chatty::views::transcript::ArtifactMode::Closed, cx);
        });
        self.clear_agent_task_snapshot(cx);

        // Clear collapsed tool calls state from previous conversation
        self.collapsed_tool_calls.clear();
        self.triggered_folds.clear();
        self.diff_expanded.clear();
        self.collapsed_turns.clear();
        self.activity_expanded.clear();
        self.session_review_dismissed = false;
        self.session_bar_expanded = false;
        self.stream_started_at = None;
        self.user_scrolled_away = false;

        // Clear parsed content cache from previous conversation
        self.parsed_cache.clear();

        // Reset sub-agent tracking (sub-agent progress is UI-only, not in history)
        self.delegation_progress_msg_idx = None;
        self.delegation_started_at.clear();
        self.delegation_rows.clear();
        self.swarm_rows.clear();
        self.delegation_runs.clear();

        self.messages.clear();
        // Files and prompts of the previous conversation do not carry over (HX-22).
        self.cloud_outputs.clear();
        self.follow_up = None;
        self.reset_transcript_list();
        self.last_auto_opened_table_id = None;
        self.last_auto_opened_chart_id = None;
        // Tool-call IDs are per-turn sequential (e.g. "browser_navigate:0"),
        // not globally unique, so a stale value here can collide with the
        // new conversation's own first browser call and wrongly look
        // already-opened — the panel then never reconnects for this chat.
        self.last_auto_opened_browser_tool_id = None;

        for (idx, entry) in entries.iter().enumerate() {
            // Tool round-trips are persisted for the model (AGE-247); the
            // transcript renders tool activity from the trace on the final
            // text message, and `history_index` stays the entry index.
            if chatty_core::services::is_tool_message(&entry.message) {
                continue;
            }
            let feedback = entry.feedback.clone();
            match &entry.message {
                Message::User { content, .. } => {
                    let user_msg = UserMessage::from_rig_content(content);
                    let attachments = inline_chat_attachments(entry.attachment_paths.clone());
                    if chatty_core::services::is_protocol_follow_up_text(&user_msg.text) {
                        // Protocol nudges stay in the LLM history but are not
                        // rendered as user bubbles (plan UI covers todo protocol).
                        continue;
                    }
                    // A turn an automation started shows as a note with its
                    // labelled text folded, never as a user bubble (AGE-3407).
                    if let Some(mark) = chatty_core::models::message_types::triggered_of(entry) {
                        self.triggered_folds
                            .insert(idx, TriggeredFold::new(&mark, user_msg.text.clone()));
                    }
                    if !user_msg.text.is_empty() || !attachments.is_empty() {
                        self.messages.push(DisplayMessage {
                            role: MessageRole::User,
                            content: user_msg.text,
                            is_streaming: false,
                            system_trace_view: None,
                            live_trace: None,
                            is_markdown: true,
                            attachments,
                            feedback: None,
                            history_index: Some(idx),
                            swarm_tree: None,
                            is_notice: false,
                        });
                    }
                }
                Message::Assistant(rig_core::message::AssistantMessage { content, .. }) => {
                    let assistant_msg =
                        super::super::message_types::AssistantMessage::from_rig_content(content);

                    // Eagerly create trace view from persisted JSON so tool traces
                    // are visible when reopening a conversation.
                    let system_trace_view = entry.system_trace.as_ref().and_then(|trace_json| {
                        match serde_json::from_value::<SystemTrace>(trace_json.clone()) {
                            Ok(trace) if trace.has_items() => Some(cx.new(|_cx| {
                                super::super::trace_components::SystemTraceView::new(trace)
                            })),
                            Ok(_) => None, // trace exists but has no items
                            Err(e) => {
                                tracing::warn!(
                                    idx,
                                    error = ?e,
                                    json_preview = %format!("{:.200}", trace_json),
                                    "Failed to deserialize SystemTrace in load_history"
                                );
                                None
                            }
                        }
                    });

                    let attachments = inline_chat_attachments(entry.attachment_paths.clone());
                    if !assistant_msg.text.is_empty() || !attachments.is_empty() {
                        self.messages.push(DisplayMessage {
                            role: MessageRole::Assistant,
                            content: assistant_msg.text.clone(),
                            is_streaming: false,
                            system_trace_view,
                            live_trace: None,
                            is_markdown: true,
                            attachments,
                            feedback,
                            history_index: Some(idx),
                            swarm_tree: None,
                            is_notice: false,
                        });
                    }
                }
                Message::System { .. } => {
                    // System messages are not rendered in the chat view
                }
            }
        }

        self.activate_sticky_scroll();
        cx.notify();
    }
}
