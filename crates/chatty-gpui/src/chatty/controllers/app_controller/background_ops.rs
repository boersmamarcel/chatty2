//! The agent's background shell commands on the desktop (AGE-2363).
//!
//! A conversation's shell reports its background tasks here once a turn of
//! it starts; a finished task's note goes to the conversation's mailbox as
//! an `Arrival::Notice`, which lands it at the running turn's next step
//! (the drain point of AGE-2329) or starts a continuation turn. A
//! conversation off screen with no turn running keeps the note queued until
//! the user sends there again, like the rest of its queue: a turn only
//! starts in the conversation on screen.

use std::sync::Arc;

use chatty_core::services::shell_service::{BackgroundEvent, ShellSession, StopBy};
use chatty_core::session::Arrival;
use tracing::{debug, info, warn};

use super::message_ops::QueuedSend;
use super::*;

impl ChattyApp {
    /// `conv_id`'s shell, when its background tasks report here.
    fn background_shell(&self, conv_id: &str, cx: &App) -> Option<Arc<ShellSession>> {
        let wired = self.background_shells.get(conv_id)?.upgrade()?;
        let current = cx
            .try_global::<ConversationsStore>()?
            .get_conversation(conv_id)?
            .shell_session()?;
        Arc::ptr_eq(&wired, &current).then_some(current)
    }

    /// Have `conv_id`'s shell report its background tasks here, so the
    /// agent can run commands in the background. A hosted conversation has
    /// no local shell.
    pub(super) fn wire_background(&mut self, conv_id: &str, cx: &mut Context<Self>) {
        if conv_id == "__pending__" || self.background_shell(conv_id, cx).is_some() {
            return;
        }
        let Some(shell) = cx
            .try_global::<ConversationsStore>()
            .and_then(|store| store.get_conversation(conv_id))
            .and_then(|conversation| conversation.shell_session())
        else {
            return;
        };
        let mut events = shell.enable_background();
        self.background_shells
            .insert(conv_id.to_string(), Arc::downgrade(&shell));
        let conv_id = conv_id.to_string();
        cx.spawn(async move |this, cx| {
            while let Some(event) = events.recv().await {
                let conv_id = conv_id.clone();
                if this
                    .update(cx, |app, cx| app.on_background_event(conv_id, event, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn on_background_event(
        &mut self,
        conv_id: String,
        event: BackgroundEvent,
        cx: &mut Context<Self>,
    ) {
        let note = match event {
            BackgroundEvent::Changed => {
                self.chat_view.update(cx, |_, cx| cx.notify());
                return;
            }
            BackgroundEvent::Finished { note, .. } => note,
        };
        debug!(conv_id = %conv_id, "A background task ended");
        let send = QueuedSend {
            message: note.clone(),
            attachments: Vec::new(),
            terminal_context: None,
            context_blocks: Vec::new(),
            delegation: None,
        };
        let on_screen = self.active_conversation_id(cx).as_deref() == Some(conv_id.as_str());
        if on_screen || self.turn_is_active(&conv_id, cx) {
            self.route(
                &conv_id,
                Arrival::Notice {
                    message: send,
                    text: note,
                },
                cx,
            );
        } else {
            self.mailboxes.entry(conv_id).or_default().park(send);
        }
        self.chat_view.update(cx, |_, cx| cx.notify());
    }

    /// Move the running foreground command of `conv_id`, if any, to the
    /// background ("Move to background", and before a "send now" cancels
    /// the turn). Whether one moved.
    pub(super) fn detach_running_command(&mut self, conv_id: &str, cx: &mut Context<Self>) -> bool {
        let Some(task) = self
            .background_shell(conv_id, cx)
            .and_then(|shell| shell.detach_foreground())
        else {
            return false;
        };
        info!(conv_id, task = %task.id, "Moved the running command to the background");
        self.chat_view.update(cx, |_, cx| cx.notify());
        true
    }

    /// "Move to background" on the conversation on screen.
    pub(super) fn move_to_background(&mut self, cx: &mut Context<Self>) {
        if let Some(conv_id) = self.active_conversation_id(cx)
            && !self.detach_running_command(&conv_id, cx)
        {
            warn!(conv_id, "No running command to move to the background");
        }
    }

    /// "Stop" on a background task of the conversation on screen.
    pub(super) fn stop_background_task(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(shell) = self
            .active_conversation_id(cx)
            .and_then(|conv_id| self.background_shell(&conv_id, cx))
        else {
            return;
        };
        if let Err(e) = shell.stop_background(id, StopBy::User) {
            warn!(task = id, error = %e, "Could not stop a background task");
        }
        self.chat_view.update(cx, |_, cx| cx.notify());
    }
}
