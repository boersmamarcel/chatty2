//! The agent's background shell commands under the transcript (AGE-2363):
//! the command running in the foreground with "Move to background", and
//! each background task with how long it has run and a stop button.
//!
//! Read straight from the conversation's shell session on every render; a
//! one-second tick keeps the clocks moving while anything runs.

use std::sync::Arc;
use std::time::Duration;

use chatty_core::services::shell_service::{ShellSession, TaskStatus};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::{ActiveTheme, Sizable};

use super::{ChatView, ChatViewEvent};

/// How often the clocks redraw while something runs.
const CLOCK_TICK: Duration = Duration::from_secs(1);

/// `m:ss`, or `h:mm:ss` past an hour.
fn clock(seconds: u64) -> String {
    let (h, m, s) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// A long command, shortened for one row.
fn short(command: &str) -> String {
    let line = command.lines().next().unwrap_or_default();
    let mut shown: String = line.chars().take(80).collect();
    if shown.len() < command.len() {
        shown.push('…');
    }
    shown
}

impl ChatView {
    /// The shell of the conversation on screen, when its background tasks
    /// report to the app (an interactive, local conversation).
    fn background_shell(&self, cx: &App) -> Option<Arc<ShellSession>> {
        let id = self.conversation_id()?;
        let shell = cx
            .try_global::<chatty_core::session::ConversationsStore>()?
            .get_conversation(id)?
            .shell_session()?;
        shell.background_available().then_some(shell)
    }

    pub(super) fn render_background_strip(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let shell = self.background_shell(cx)?;
        let foreground = shell.foreground_command();
        let tasks: Vec<_> = shell
            .background_tasks()
            .into_iter()
            .filter(|t| t.status == TaskStatus::Running)
            .collect();
        if foreground.is_none() && tasks.is_empty() {
            return None;
        }
        if !self.background_tick {
            self.background_tick = true;
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(CLOCK_TICK).await;
                let _ = this.update(cx, |view, cx| {
                    view.background_tick = false;
                    cx.notify();
                });
            })
            .detach();
        }

        let entity = cx.entity();
        let caption = cx.theme().muted_foreground;
        let row_bg = cx.theme().secondary;
        let row = |id: ElementId| {
            div()
                .id(id)
                .w_full()
                .px_3()
                .py_2()
                .rounded_lg()
                .bg(row_bg)
                .flex()
                .flex_row()
                .items_center()
                .gap_3()
                .text_sm()
        };
        let strip = div()
            .w_full()
            .px_4()
            .pb_2()
            .flex()
            .flex_col()
            .gap_2()
            .when_some(foreground, |strip, command| {
                let move_it = entity.clone();
                strip.child(
                    row("background-foreground".into())
                        .child(div().flex_shrink_0().text_color(caption).child("Running"))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .font_family("monospace")
                                .truncate()
                                .child(short(&command)),
                        )
                        .child(
                            Button::new("move-to-background")
                                .small()
                                .label("Move to background")
                                .tooltip("Keep it running and let the agent go on")
                                .on_click(move |_, _, cx| {
                                    move_it.update(cx, |_, cx| {
                                        cx.emit(ChatViewEvent::MoveToBackground)
                                    });
                                }),
                        ),
                )
            })
            .children(tasks.into_iter().enumerate().map(|(ix, task)| {
                let stop = entity.clone();
                let id = task.id.clone();
                row(("background-task", ix).into())
                    .child(div().flex_shrink_0().text_color(caption).child(format!(
                        "{} · {}",
                        task.id,
                        clock(task.seconds)
                    )))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_family("monospace")
                            .truncate()
                            .child(short(&task.command)),
                    )
                    .child(
                        Button::new(("stop-background-task", ix))
                            .small()
                            .danger()
                            .label("Stop")
                            .tooltip("Stop it (its whole process group)")
                            .on_click(move |_, _, cx| {
                                let id = id.clone();
                                stop.update(cx, |_, cx| {
                                    cx.emit(ChatViewEvent::StopBackgroundTask(id))
                                });
                            }),
                    )
            }));
        Some(strip.into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::{clock, short};

    #[test]
    fn clocks_and_short_commands() {
        assert_eq!(clock(7), "0:07");
        assert_eq!(clock(125), "2:05");
        assert_eq!(clock(3_725), "1:02:05");
        assert_eq!(short("cargo test"), "cargo test");
        assert_eq!(short("make\nmore"), "make…");
    }
}
