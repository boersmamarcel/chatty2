use crate::assets::CustomIcon;
use chatty_core::session::CloudMark;
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::popover::Popover;
use gpui_component::{
    ActiveTheme, Collapsible, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    kbd::Kbd,
};
use std::sync::Arc;

/// Callback type for conversation actions
pub type ConversationActionCallback = Arc<dyn Fn(&str, &mut App) + Send + Sync>;

/// Callback for a rename: the conversation's id and its new title.
pub type ConversationRenameCallback = Arc<dyn Fn(&str, String, &mut App) + Send + Sync>;

/// A single conversation item in the sidebar
#[derive(IntoElement, Clone)]
pub struct ConversationItem {
    id: String,
    title: String,
    is_active: bool,
    on_click: Option<ConversationActionCallback>,
    on_delete: Option<ConversationActionCallback>,
    on_export: Option<ConversationActionCallback>,
    on_move: Option<ConversationActionCallback>,
    /// "Keep on this device only", offered for a conversation synced to the
    /// account (AGE-2096).
    on_keep_local: Option<ConversationActionCallback>,
    on_rename: Option<ConversationRenameCallback>,
    is_collapsed: bool,
    cost_usd: Option<f64>,
    /// Runs on a `chatty-server` rather than in this process (AGE-298).
    is_hosted: bool,
    /// What the cloud run is doing, when it is news (HX-10).
    cloud_mark: Option<CloudMark>,
}

impl ConversationItem {
    pub fn new(id: String, title: String) -> Self {
        Self {
            id,
            title,
            is_active: false,
            on_click: None,
            on_delete: None,
            on_export: None,
            on_move: None,
            on_keep_local: None,
            on_rename: None,
            is_collapsed: false,
            cost_usd: None,
            is_hosted: false,
            cloud_mark: None,
        }
    }

    pub fn cost(mut self, cost_usd: Option<f64>) -> Self {
        self.cost_usd = cost_usd;
        self
    }

    pub fn active(mut self, is_active: bool) -> Self {
        self.is_active = is_active;
        self
    }

    pub fn on_click<F>(mut self, callback: F) -> Self
    where
        F: Fn(&str, &mut App) + Send + Sync + 'static,
    {
        self.on_click = Some(Arc::new(callback));
        self
    }

    pub fn on_delete<F>(mut self, callback: F) -> Self
    where
        F: Fn(&str, &mut App) + Send + Sync + 'static,
    {
        self.on_delete = Some(Arc::new(callback));
        self
    }

    pub fn on_export<F>(mut self, callback: F) -> Self
    where
        F: Fn(&str, &mut App) + Send + Sync + 'static,
    {
        self.on_export = Some(Arc::new(callback));
        self
    }

    /// Take this conversation online, or bring it back (AGE-298). Which of
    /// the two the menu offers follows [`hosted`](Self::hosted).
    pub fn on_move<F>(mut self, callback: F) -> Self
    where
        F: Fn(&str, &mut App) + Send + Sync + 'static,
    {
        self.on_move = Some(Arc::new(callback));
        self
    }

    /// Stop syncing this conversation and keep it on this device only.
    pub fn on_keep_local<F>(mut self, callback: F) -> Self
    where
        F: Fn(&str, &mut App) + Send + Sync + 'static,
    {
        self.on_keep_local = Some(Arc::new(callback));
        self
    }

    /// Rename the conversation (AGE-2129). The menu's "Rename…" asks for
    /// the new title and hands it to `callback`.
    pub fn on_rename<F>(mut self, callback: F) -> Self
    where
        F: Fn(&str, String, &mut App) + Send + Sync + 'static,
    {
        self.on_rename = Some(Arc::new(callback));
        self
    }

    pub fn hosted(mut self, is_hosted: bool) -> Self {
        self.is_hosted = is_hosted;
        self
    }

    /// The cloud run's status mark: running, waiting for the user, done or
    /// failed (HX-10).
    pub fn cloud_mark(mut self, mark: Option<CloudMark>) -> Self {
        self.cloud_mark = mark;
        self
    }
}

impl Collapsible for ConversationItem {
    fn collapsed(mut self, collapsed: bool) -> Self {
        self.is_collapsed = collapsed;
        self
    }

    fn is_collapsed(&self) -> bool {
        self.is_collapsed
    }
}

impl RenderOnce for ConversationItem {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let id_for_click = self.id.clone();
        let id_for_delete = self.id.clone();
        let id_for_export = self.id.clone();
        let id_for_move = self.id.clone();
        let id_for_keep = self.id.clone();
        let on_click = self.on_click.clone();
        let on_delete = self.on_delete.clone();
        let on_export = self.on_export.clone();
        let on_move = self.on_move.clone();
        let on_keep_local = self.on_keep_local.clone();
        let on_rename = self.on_rename.clone();
        let id_for_rename = self.id.clone();
        let title_for_rename = self.title.clone();
        let is_hosted = self.is_hosted;

        let bg_color = if self.is_active {
            cx.theme().background
        } else {
            cx.theme().sidebar
        };

        div()
            .id(ElementId::Name(self.id.clone().into()))
            .w_full()
            .px_3()
            .py_2()
            .rounded_md()
            .bg(bg_color)
            .hover(|style| style.bg(cx.theme().secondary))
            .cursor_pointer()
            .flex()
            .items_center()
            .gap_2()
            .child(
                // Conversation title with optional cost below
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .flex_1()
                    .overflow_hidden()
                    .on_mouse_down(MouseButton::Left, move |_event, _window, cx| {
                        if let Some(callback) = &on_click {
                            callback(&id_for_click, cx);
                        }
                    })
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .overflow_hidden()
                            .when(is_hosted, |d| {
                                // A hosted conversation is badged even when
                                // the sidebar is collapsed: which machine a
                                // turn runs on decides what it can reach, so
                                // it is not a detail to hide behind a hover.
                                d.child(
                                    Icon::new(IconName::Globe)
                                        .size(px(11.0))
                                        .text_color(cx.theme().muted_foreground),
                                )
                            })
                            .when_some(self.cloud_mark, |d, mark| {
                                // Shown even when collapsed, like the globe:
                                // a run waiting for an answer is the reason
                                // to open the sidebar at all.
                                let (label, color) = cloud_mark_look(mark, cx);
                                d.child(
                                    div()
                                        .id(ElementId::Name(format!("cloud-mark-{}", self.id).into()))
                                        .flex_shrink_0()
                                        .size(px(8.0))
                                        .rounded_full()
                                        .bg(color)
                                        .tooltip(move |window, cx| {
                                            gpui_component::tooltip::Tooltip::new(label)
                                                .build(window, cx)
                                        }),
                                )
                            })
                            .child(
                                div()
                                    .text_sm()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .when(self.is_collapsed, |d| d.child("•"))
                                    .when(!self.is_collapsed, |d| d.child(self.title.clone())),
                            ),
                    )
                    .when(!self.is_collapsed && self.cost_usd.is_some(), |parent| {
                        let cost = self.cost_usd.unwrap();
                        if cost <= 0.0 {
                            return parent;
                        }

                        let cost_text = row_cost(cost);

                        parent.child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(cost_text),
                        )
                    }),
            )
            .when(
                !self.is_collapsed
                    && (on_delete.is_some()
                        || on_rename.is_some()
                        || on_export.is_some()
                        || on_move.is_some()
                        || on_keep_local.is_some()),
                |this| {
                    // "…" button that opens a popover with Download / Delete actions
                    let trigger = Button::new(ElementId::Name(format!("menu-{}", self.id).into()))
                        .icon(Icon::new(IconName::Ellipsis))
                        .xsmall()
                        .ghost();

                    let export_btn_id = SharedString::from(format!("export-{}", self.id));
                    let delete_btn_id = SharedString::from(format!("delete-{}", self.id));
                    let move_btn_id = SharedString::from(format!("move-{}", self.id));
                    let keep_btn_id = SharedString::from(format!("keep-{}", self.id));
                    let rename_btn_id = SharedString::from(format!("rename-{}", self.id));

                    this.child(
                        Popover::new(SharedString::from(format!("conv-menu-{}", self.id)))
                            .trigger(trigger)
                            .appearance(false)
                            .content(move |_, _window, cx| {
                                let on_delete = on_delete.clone();
                                let on_export = on_export.clone();
                                let on_move = on_move.clone();
                                let on_keep_local = on_keep_local.clone();
                                let on_rename = on_rename.clone();
                                let id_ren = id_for_rename.clone();
                                let title_ren = title_for_rename.clone();
                                let rename_btn_id = rename_btn_id.clone();
                                // Every action closes the menu (AGE-2129): it
                                // stayed open, and floated loose once the list
                                // scrolled.
                                let popover = cx.entity();
                                let (pop_exp, pop_mov, pop_keep, pop_del, pop_ren) = (
                                    popover.clone(),
                                    popover.clone(),
                                    popover.clone(),
                                    popover.clone(),
                                    popover,
                                );
                                let id_keep = id_for_keep.clone();
                                let keep_btn_id = keep_btn_id.clone();
                                let id_del = id_for_delete.clone();
                                let id_exp = id_for_export.clone();
                                let id_mov = id_for_move.clone();
                                let export_btn_id = export_btn_id.clone();
                                let delete_btn_id = delete_btn_id.clone();
                                let move_btn_id = move_btn_id.clone();

                                div()
                                    .flex()
                                    .flex_col()
                                    .bg(cx.theme().background)
                                    .border_1()
                                    .border_color(cx.theme().border)
                                    .rounded_md()
                                    .shadow_md()
                                    .p_1()
                                    .min_w(px(120.))
                                    .when_some(on_export, |this, cb| {
                                        this.child(
                                             Button::new(export_btn_id)
                                                 .ghost()
                                                 .xsmall()
                                                 .w_full()
                                                 .justify_start()
                                                 .child(
                                                     h_flex()
                                                         .w_full()
                                                         .items_center()
                                                          .gap_2()
                                                          .child(
                                                              h_flex()
                                                                .gap_2()
                                                                .items_center()
                                                                .child(
                                                                    Icon::new(CustomIcon::Download)
                                                                        .size(px(12.0)),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .text_xs()
                                                                        .child("Download"),
                                                                ),
                                                        ),
                                                )
                                                .on_click(move |_event, window, cx| {
                                                    cx.stop_propagation();
                                                    pop_exp.update(cx, |state, cx| state.dismiss(window, cx));
                                                    cb(&id_exp, cx);
                                                }),
                                        )
                                    })
                                    .when_some(on_move, |this, cb| {
                                        // The label names the direction, so the
                                        // menu never asks the user to remember
                                        // where this conversation runs.
                                        let label = if is_hosted {
                                            "Continue on this device…"
                                        } else {
                                            "Send to the cloud…"
                                        };
                                        this.child(
                                            Button::new(move_btn_id)
                                                .ghost()
                                                .xsmall()
                                                .w_full()
                                                .justify_start()
                                                .child(
                                                    h_flex()
                                                        .w_full()
                                                        .items_center()
                                                        .gap_2()
                                                        .child(
                                                            Icon::new(IconName::Globe)
                                                                .size(px(12.0)),
                                                        )
                                                        .child(div().text_xs().child(label)),
                                                )
                                                .on_click(move |_event, window, cx| {
                                                    cx.stop_propagation();
                                                    pop_mov.update(cx, |state, cx| state.dismiss(window, cx));
                                                    cb(&id_mov, cx);
                                                }),
                                        )
                                    })
                                    .when_some(on_keep_local, |this, cb| {
                                        this.child(
                                            Button::new(keep_btn_id)
                                                .ghost()
                                                .xsmall()
                                                .w_full()
                                                .justify_start()
                                                .child(
                                                    h_flex()
                                                        .w_full()
                                                        .items_center()
                                                        .gap_2()
                                                        .child(
                                                            Icon::new(CustomIcon::Laptop)
                                                                .size(px(12.0)),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .child("Keep on this device only"),
                                                        ),
                                                )
                                                .on_click(move |_event, window, cx| {
                                                    cx.stop_propagation();
                                                    pop_keep.update(cx, |state, cx| state.dismiss(window, cx));
                                                    cb(&id_keep, cx);
                                                }),
                                        )
                                    })
                                    .when_some(on_rename, |this, cb| {
                                        this.child(
                                            Button::new(rename_btn_id)
                                                .ghost()
                                                .xsmall()
                                                .w_full()
                                                .justify_start()
                                                .child(
                                                    h_flex()
                                                        .w_full()
                                                        .items_center()
                                                        .gap_2()
                                                        .child(
                                                            Icon::new(IconName::Replace)
                                                                .size(px(12.0)),
                                                        )
                                                        .child(div().text_xs().child("Rename…")),
                                                )
                                                .on_click(move |_event, window, cx| {
                                                    cx.stop_propagation();
                                                    pop_ren.update(cx, |state, cx| {
                                                        state.dismiss(window, cx)
                                                    });
                                                    show_rename_dialog(
                                                        id_ren.clone(),
                                                        title_ren.clone(),
                                                        cb.clone(),
                                                        window,
                                                        cx,
                                                    );
                                                }),
                                        )
                                    })
                                    .when_some(on_delete, |this, cb| {
                                        this.child(
                                             Button::new(delete_btn_id)
                                                 .ghost()
                                                 .xsmall()
                                                 .w_full()
                                                 .justify_start()
                                                 .child(
                                                     h_flex()
                                                         .w_full()
                                                          .justify_between()
                                                        .items_center()
                                                        .gap_2()
                                                        .child(
                                                            h_flex()
                                                                .gap_2()
                                                                .items_center()
                                                                .child(
                                                                    Icon::new(IconName::Close)
                                                                        .size(px(12.0)),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .text_xs()
                                                                        .child("Delete"),
                                                                ),
                                                        )
                                                        .child(Kbd::new(
                                                            Keystroke::parse("alt-backspace")
                                                                .expect(
                                                                    "alt-backspace delete shortcut should parse",
                                                                ),
                                                        )),
                                                )
                                                .on_click(move |_event, window, cx| {
                                                    cx.stop_propagation();
                                                    pop_del.update(cx, |state, cx| state.dismiss(window, cx));
                                                    cb(&id_del, cx);
                                                }),
                                        )
                                    })
                            }),
                    )
                },
            )
    }
}

/// What a cloud mark says and the colour it is drawn in.
pub fn cloud_mark_look(mark: CloudMark, cx: &App) -> (&'static str, Hsla) {
    match mark {
        CloudMark::Running => (mark.label(), cx.theme().info),
        CloudMark::WaitingForYou => (mark.label(), cx.theme().warning),
        CloudMark::Interrupted => (mark.label(), cx.theme().warning),
        CloudMark::Done => (mark.label(), cx.theme().success),
        CloudMark::Failed => (mark.label(), cx.theme().danger),
    }
}

/// Ask for a conversation's new title. Saving an empty title keeps the old
/// one.
fn show_rename_dialog(
    id: String,
    title: String,
    on_rename: ConversationRenameCallback,
    window: &mut Window,
    cx: &mut App,
) {
    use gpui_component::WindowExt;
    use gpui_component::input::{Input, InputState};

    let input = cx.new(|cx| InputState::new(window, cx).default_value(title));
    let focus = input.clone();
    window.open_dialog(cx, move |dialog, _window, _cx| {
        dialog
            .title("Rename conversation")
            .w(px(420.))
            .child(Input::new(&input))
            .child(
                Button::new("rename-conversation-save")
                    .primary()
                    .label("Save")
                    .on_click({
                        let input = input.clone();
                        let id = id.clone();
                        let on_rename = on_rename.clone();
                        move |_, window, cx| {
                            let title = input.read(cx).value().trim().to_string();
                            if !title.is_empty() {
                                on_rename(&id, title, cx);
                            }
                            window.close_dialog(cx);
                        }
                    }),
            )
    });
    // Opening the dialog focuses the dialog itself; the title field takes
    // it after, so the person can type at once.
    window.defer(cx, move |window, cx| {
        focus.update(cx, |state, cx| state.focus(window, cx));
    });
}

/// A conversation's cost as the sidebar shows it: cents, or "< $0.01" for
/// less. Four decimals ("$0.0000") read as broken next to "$0.45"
/// (AGE-2129).
fn row_cost(cost: f64) -> String {
    if cost >= 0.01 {
        format!("${cost:.2}")
    } else {
        "< $0.01".to_string()
    }
}

#[cfg(test)]
mod row_cost_tests {
    use super::row_cost;

    #[test]
    fn a_rows_cost_has_one_format() {
        assert_eq!(row_cost(0.45), "$0.45");
        assert_eq!(row_cost(0.0123), "$0.01");
        assert_eq!(row_cost(0.00003), "< $0.01");
    }
}
