//! Strips around the transcript: cloud outputs, follow-up and queued messages.

use super::*;

impl ChatView {
    pub(super) fn cloud_outputs_for(&self, msg: &DisplayMessage) -> &[PathBuf] {
        msg.history_index
            .and_then(|ix| self.cloud_outputs.get(&ix))
            .map_or(&[], Vec::as_slice)
    }

    /// The files a cloud run produced, by the turn they hang on. Replaces
    /// what was set before (HX-22).
    pub fn set_cloud_outputs(
        &mut self,
        outputs: std::collections::BTreeMap<usize, Vec<PathBuf>>,
        cx: &mut Context<Self>,
    ) {
        if self.cloud_outputs != outputs {
            self.cloud_outputs = outputs;
            cx.notify();
        }
    }

    /// Show, change or clear the take-it-back / resume line (HX-22).
    pub fn set_follow_up(&mut self, follow_up: Option<FollowUp>, cx: &mut Context<Self>) {
        if self.follow_up != follow_up {
            self.follow_up = follow_up;
            cx.notify();
        }
    }

    /// The line under the transcript: what to do next, and one button.
    pub(super) fn render_follow_up(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        use gpui_component::button::{Button, ButtonVariants};
        let (text, label, event) = match self.follow_up.as_ref()? {
            FollowUp::TakeItBack { message } => (
                message.clone(),
                "Continue here",
                ChatViewEvent::ContinueHere,
            ),
            FollowUp::Resume => (
                "This turn was interrupted. You can pick it up where it stopped.".to_string(),
                "Resume",
                ChatViewEvent::ResumeTurn,
            ),
            FollowUp::TooLargeToSync => (
                chatty_core::services::hive_sync::TOO_LARGE_TO_SYNC.to_string(),
                "New conversation",
                ChatViewEvent::StartNewConversation,
            ),
        };
        let entity = cx.entity();
        Some(
            div()
                .w_full()
                .px_4()
                .pb(TURN_GAP)
                .child(
                    div()
                        .w_full()
                        .p_3()
                        .rounded_lg()
                        .bg(cx.theme().secondary)
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_3()
                        .child(div().flex_1().min_w_0().text_sm().child(text))
                        .child(
                            Button::new("follow-up-button")
                                .primary()
                                .label(label)
                                .on_click(move |_, _, cx| {
                                    entity.update(cx, |_, cx| cx.emit(event.clone()));
                                }),
                        ),
                )
                .into_any_element(),
        )
    }

    /// What the controller knows about this conversation's mailbox (AGE-482).
    pub fn set_queued_messages(
        &mut self,
        queued: Vec<(chatty_core::session::QueuedId, String, bool)>,
        notice: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.queued_messages = queued;
        self.queue_notice = notice;
        cx.notify();
    }

    /// The messages waiting for the streaming reply to finish, drawn as the
    /// next user turns under the transcript: the same bubble as a sent
    /// message, with × (take it back) and ↑ (send it now) in front
    /// (AGE-482). Not part of the measured list — they are not turns yet.
    pub(super) fn render_queued_strip(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.queued_messages.is_empty() && self.queue_notice.is_none() {
            return None;
        }
        let entity = cx.entity();
        let bubble_bg = cx.theme().secondary;
        let caption = cx.theme().muted_foreground;
        let action = cx.theme().primary;
        let danger = cx.theme().danger;
        let strip =
            div()
                .w_full()
                .px_4()
                .pb(TURN_GAP)
                .flex()
                .flex_col()
                .gap(TURN_GAP)
                .children(self.queued_messages.iter().enumerate().map(
                    |(ix, (id, text, next_step))| {
                        let id = *id;
                        let next_step = *next_step;
                        let run = entity.clone();
                        let remove = entity.clone();
                        // The same bubble as a sent user message, with its two
                        // controls in front: × takes it back, ↑ sends it now.
                        div()
                            .w_full()
                            .p_3()
                            .rounded_lg()
                            .bg(bubble_bg)
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap_2()
                            .child(
                                div()
                                    .id(("queued-remove", ix))
                                    .flex_shrink_0()
                                    .cursor_pointer()
                                    .text_color(caption)
                                    .hover(move |style| style.text_color(danger))
                                    .tooltip(|window, cx| Tooltip::new("Remove").build(window, cx))
                                    .child(Icon::new(IconName::Close).size_4())
                                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                        remove.update(cx, |_, cx| {
                                            cx.emit(ChatViewEvent::WithdrawQueued(id));
                                        });
                                    }),
                            )
                            .child(
                                div()
                                    .id(("queued-send-now", ix))
                                    .flex_shrink_0()
                                    .cursor_pointer()
                                    .text_color(caption)
                                    .hover(move |style| style.text_color(action))
                                    .tooltip(|window, cx| {
                                        Tooltip::new("Send now, instead of the current reply")
                                            .build(window, cx)
                                    })
                                    .child(Icon::new(IconName::ArrowUp).size_4())
                                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                        run.update(cx, |_, cx| {
                                            cx.emit(ChatViewEvent::SendQueuedNow(id));
                                        });
                                    }),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .child(text.clone())
                                    .when(next_step, |body| {
                                        body.child(
                                            div()
                                                .text_xs()
                                                .text_color(caption)
                                                .child("Will be sent after the next tool call"),
                                        )
                                    }),
                            )
                    },
                ))
                .when_some(self.queue_notice.clone(), |strip, notice| {
                    strip.child(div().text_sm().text_color(danger).child(notice))
                });
        Some(strip.into_any_element())
    }
}
