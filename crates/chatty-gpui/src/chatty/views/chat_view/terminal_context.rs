//! Terminal dock context: syncing, toggling and opening terminals.

use super::*;

impl ChatView {
    /// The dock changed: poll the terminal for the composer's snapshot chip
    /// while it is open, and drop the chip once it is hidden (AGE-587).
    pub fn sync_terminal_context(&mut self, cx: &mut Context<Self>) {
        if !self.terminal_dock.read(cx).is_open() {
            self.terminal_context_poll = None;
            self.terminal_context_key = None;
            self.chat_input_state
                .update(cx, |state, cx| state.set_terminal_context(None, cx));
            return;
        }
        self.refresh_terminal_context(cx);
        if self.terminal_context_poll.is_none() {
            self.terminal_context_poll = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(TERMINAL_CONTEXT_POLL).await;
                    if this
                        .update(cx, |view, cx| view.refresh_terminal_context(cx))
                        .is_err()
                    {
                        break;
                    }
                }
            }));
        }
    }

    /// Recompute the snapshot the next message would carry: the dock's
    /// readable terminal, unless the setting is off or the conversation's
    /// last attached snapshot is the same (AGE-587).
    pub fn refresh_terminal_context(&mut self, cx: &mut Context<Self>) {
        use crate::chatty::models::ConversationsStore;
        use chatty_core::services::terminal::context::to_attach;
        use std::hash::{Hash, Hasher};

        let enabled = cx
            .try_global::<GeneralSettingsModel>()
            .is_none_or(|settings| settings.terminal.auto_attach_context);
        let source = if enabled {
            self.terminal_dock.read(cx).context_source(cx)
        } else {
            None
        };
        let store = cx.try_global::<ConversationsStore>();
        let conversation = store
            .and_then(|store| store.active_id())
            .and_then(|id| store.and_then(|store| store.get_conversation(id)));

        let key = source.as_ref().map(|source| {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            std::sync::Arc::as_ptr(&source.handle).hash(&mut hasher);
            source.handle.generation().hash(&mut hasher);
            source.tab.hash(&mut hasher);
            source.cwd.hash(&mut hasher);
            conversation
                .map(|c| (c.id(), c.entries().len()))
                .hash(&mut hasher);
            hasher.finish()
        });
        if key == self.terminal_context_key {
            return;
        }
        self.terminal_context_key = key;

        let context = source
            .as_ref()
            .map(crate::chatty::views::terminal::context::read_context);
        let context = match conversation {
            Some(conversation) => {
                to_attach(context, conversation.entries().iter().map(|e| &e.message))
            }
            None => context,
        };
        self.chat_input_state
            .update(cx, |state, cx| state.set_terminal_context(context, cx));
    }

    /// Ctrl/Cmd+J, Ctrl+`: open the dock and focus its terminal (starting
    /// one if it has none), or close it and give the keyboard back to the
    /// composer. As in VS Code and Zed, the toggle closes the dock whether
    /// or not the terminal has focus.
    pub fn toggle_terminal_dock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.terminal_dock.read(cx).is_open() {
            self.terminal_dock.update(cx, |dock, cx| dock.hide(cx));
            self.focus_composer(window, cx);
        } else {
            self.terminal_dock
                .update(cx, |dock, cx| dock.show(window, cx));
        }
        cx.notify();
    }

    /// "Show in terminal" on a shell tool row: the dock on the Agent tab,
    /// scrolled to `command`.
    pub fn show_in_terminal(&mut self, command: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.terminal_dock
            .update(cx, |dock, cx| dock.show_agent_command(command, window, cx));
        cx.notify();
    }

    /// Ctrl+Shift+`: a new terminal tab, dock shown and focused.
    pub fn new_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.terminal_dock
            .update(cx, |dock, cx| dock.new_terminal(window, cx));
        cx.notify();
    }
}
