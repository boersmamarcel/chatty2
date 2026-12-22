//! The panel around the artifact: header, file tab bar, text body and the
//! "changed on disk" banner. `render` in `mod.rs` picks the body and wraps
//! these in the outer panel.

use super::super::artifact_header::ArtifactTabSpec;
use super::*;

/// What `render` works out about the open artifact once, and the pieces of
/// the panel need to agree on.
pub(super) struct PanelView {
    pub(super) is_browser: bool,
    pub(super) is_pdf: bool,
    pub(super) is_pptx: bool,
    pub(super) is_chart: bool,
    pub(super) is_image: bool,
    pub(super) is_tabular: bool,
    pub(super) nothing_open: bool,
    pub(super) session_review: bool,
    pub(super) full: bool,
    pub(super) header_tabs: Vec<ArtifactTabSpec>,
    pub(super) visible_tab: usize,
    pub(super) show_outline: bool,
}

impl ArtifactView {
    /// The title text of the panel header.
    pub(super) fn panel_title(&self, view: &PanelView) -> String {
        let nothing_open = view.nothing_open;
        let session_review = view.session_review;
        let is_browser = view.is_browser;
        if nothing_open {
            "Explorer".to_string()
        } else if session_review {
            format!("Review · {} files", self.files.len())
        } else if is_browser {
            "Browser".to_string()
        } else {
            self.chart
                .as_ref()
                .and_then(|spec| spec.title.clone())
                .or_else(|| self.path.as_ref().map(|p| artifact_panel_title(p)))
                .or_else(|| {
                    if let TabularPreview::Ready(preview) = &self.tabular {
                        Some(preview.title.clone())
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| {
                    if self.chart.is_some() {
                        "Chart".to_string()
                    } else {
                        "Document".to_string()
                    }
                })
        }
    }

    /// The `artifact-files` tab bar (AGE-473): the open files and browser
    /// tabs together. `None` while a single file is open (no bar needed).
    pub(super) fn render_file_tab_bar(&self, entity: &Entity<Self>, cx: &App) -> Option<TabBar> {
        let session_review = self.session_review;
        // AGE-473: one header tab bar carries the open files and the open
        // browser tabs together — a file/table/chart entry, then a page
        // entry per browser tab (globe, blocked marker, its own × ).
        let selected_file = self
            .path
            .as_ref()
            .and_then(|active| self.files.iter().position(|(path, _, _)| path == active));
        let (tab_entries, selected_tab) = artifact_tab_model(
            &self.files,
            &self.browser_tabs,
            selected_file,
            self.browser_shown,
        );
        // A single open file needs no bar; the bar carries its dot/× once a
        // second file (or browser tab) is open.
        let show_file_tabs = !session_review && tab_entries.len() > 1;
        show_file_tabs.then(|| {
            let targets: Vec<ArtifactTabTarget> = tab_entries
                .iter()
                .map(|entry| entry.target.clone())
                .collect();
            TabBar::new("artifact-files")
                .small()
                .menu(true)
                .when_some(selected_tab, |this, ix| this.selected_index(ix))
                .on_click({
                    let entity = entity.clone();
                    let targets = targets.clone();
                    move |ix, _, cx| {
                        let Some(target) = targets.get(*ix).cloned() else {
                            return;
                        };
                        entity.update(cx, |this, cx| this.select_artifact_tab(target, cx));
                    }
                })
                .children(tab_entries.iter().map(|entry| {
                    let mut tab = Tab::new().label(entry.label.clone());
                    if let ArtifactTabTarget::File(ix) = entry.target {
                        // A file tab gets a dot while it carries unsaved
                        // edits and its own × (AGE-476), laid out like the
                        // browser tab's close button below.
                        let is_dirty = self.file_tab_dirty(ix);
                        tab = tab.suffix(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .when(is_dirty, |this| {
                                    this.child(
                                        div()
                                            .w(px(6.))
                                            .h(px(6.))
                                            .rounded_full()
                                            .bg(cx.theme().foreground),
                                    )
                                })
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "artifact-file-tab-close-{ix}"
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .icon(Icon::new(IconName::Close).size_3())
                                    .tooltip("Close")
                                    .on_click({
                                        let entity = entity.clone();
                                        move |_, window, cx| {
                                            cx.stop_propagation();
                                            entity.update(cx, |this, cx| {
                                                this.close_file_tab(ix, window, cx)
                                            });
                                        }
                                    }),
                                ),
                        );
                    }
                    if let Some(blocked) = entry.browser_blocked {
                        let icon = if blocked {
                            IconName::CircleX
                        } else {
                            IconName::Globe
                        };
                        tab = tab.prefix(Icon::new(icon).size_3());
                        if let ArtifactTabTarget::Browser(id) = &entry.target {
                            let id = id.clone();
                            tab = tab.suffix(
                                Button::new(SharedString::from(format!(
                                    "artifact-browser-tab-close-{id}"
                                )))
                                .ghost()
                                .xsmall()
                                .icon(Icon::new(IconName::Close).size_3())
                                .tooltip("Close tab")
                                .on_click({
                                    let entity = entity.clone();
                                    move |_, _, cx| {
                                        // The click must not bubble on to the
                                        // tab underneath, or closing a tab
                                        // would also select it first.
                                        cx.stop_propagation();
                                        let id = id.clone();
                                        entity
                                            .update(cx, |this, cx| this.close_browser_tab(id, cx));
                                    }
                                }),
                            );
                        }
                    }
                    tab
                }))
        })
    }

    /// The copy button or copy menu, or nothing for an artifact without text.
    pub(super) fn render_copy_control(
        &self,
        view: &PanelView,
        entity: &Entity<Self>,
        copy_control: ArtifactCopy,
    ) -> Option<AnyElement> {
        let session_review = view.session_review;
        let nothing_open = view.nothing_open;
        let is_tabular = view.is_tabular;
        // One button where there is one payload, a menu only where
        // source and rendered genuinely differ, nothing at all for
        // an artifact with no text (AGE-181).
        if !session_review && !nothing_open && matches!(copy_control, ArtifactCopy::Source) {
            return Some(
                Button::new("artifact-copy-main")
                    .ghost()
                    .small()
                    .icon(Icon::new(IconName::Copy).size_3())
                    .tooltip("Copy file contents")
                    .on_click({
                        let entity = entity.clone();
                        move |_, _, cx| {
                            entity.update(cx, |this, cx| {
                                this.copy_kind(ArtifactCopyKind::Source, cx);
                            });
                        }
                    })
                    .into_any_element(),
            );
        }
        if !session_review && !nothing_open && matches!(copy_control, ArtifactCopy::Menu) {
            let rendered_label = if is_tabular {
                "Copy table"
            } else {
                "Copy text"
            };
            return Some(
                DropdownButton::new("artifact-copy")
                    .small()
                    .ghost()
                    .button(
                        Button::new("artifact-copy-main")
                            .ghost()
                            .small()
                            .label("Copy")
                            .tooltip("Copy the file's source")
                            .on_click({
                                let entity = entity.clone();
                                move |_, _, cx| {
                                    entity.update(cx, |this, cx| {
                                        this.copy_kind(ArtifactCopyKind::Source, cx);
                                    });
                                }
                            }),
                    )
                    .dropdown_menu({
                        let entity = entity.clone();
                        move |menu, _, _| {
                            menu.item(PopupMenuItem::new("Copy source").on_click({
                                let entity = entity.clone();
                                move |_, _, cx| {
                                    entity.update(cx, |this, cx| {
                                        this.copy_kind(ArtifactCopyKind::Source, cx);
                                    });
                                }
                            }))
                            .item(
                                PopupMenuItem::new(rendered_label).on_click({
                                    let entity = entity.clone();
                                    move |_, _, cx| {
                                        entity.update(cx, |this, cx| {
                                            this.copy_kind(ArtifactCopyKind::Rendered, cx);
                                        });
                                    }
                                }),
                            )
                        }
                    })
                    .into_any_element(),
            );
        }
        None
    }

    /// The title row (format token, copy, save, reveal, expand, close) with
    /// the file tab bar under it.
    pub(super) fn render_header(
        &self,
        view: &PanelView,
        copy_control: ArtifactCopy,
        entity: &Entity<Self>,
        cx: &mut Context<Self>,
    ) -> Div {
        let session_review = view.session_review;
        let full = view.full;
        let (is_pdf, is_chart, is_image) = (view.is_pdf, view.is_chart, view.is_image);
        let dirty = self.dirty;
        let title = self.panel_title(view);
        let format_token = self
            .path
            .as_ref()
            .map(|p| artifact_format_token(p))
            .unwrap_or_default();
        let file_tab_bar = self.render_file_tab_bar(entity, cx);
        let copy = self.render_copy_control(view, entity, copy_control);

        let expand_icon = if full {
            IconName::Minimize
        } else {
            IconName::Maximize
        };
        let expand_tooltip = if full { "Collapse" } else { "Full window" };

        div()
            .flex()
            .flex_col()
            .gap_1()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(title),
                    )
                    .when(
                        !session_review
                            && !format_token.is_empty()
                            && (is_pdf || is_chart || is_image),
                        |this| {
                            this.child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format_token),
                            )
                        },
                    )
                    .when_some(copy, |this, copy| this.child(copy))
                    .when(!session_review && dirty, |this| {
                        this.child(
                            Button::new("artifact-save")
                                .primary()
                                .small()
                                .label("Save")
                                .tooltip(if cfg!(target_os = "macos") {
                                    "Save (⌘S)"
                                } else {
                                    "Save (Ctrl+S)"
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.save_current(cx);
                                })),
                        )
                    })
                    .when(!session_review, |this| {
                        this.when_some(self.path.clone(), |this, path| {
                            this.child(
                                Button::new("artifact-reveal")
                                    .ghost()
                                    .small()
                                    .icon(Icon::new(IconName::ExternalLink).size_3())
                                    .tooltip("Reveal")
                                    .on_click(move |_, _, cx| {
                                        reveal_path_in_os(&path, cx);
                                    }),
                            )
                        })
                    })
                    .child(
                        Button::new("artifact-expand")
                            .ghost()
                            .small()
                            .icon(Icon::new(expand_icon).size_3())
                            .tooltip(expand_tooltip)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_full(cx);
                            })),
                    )
                    .child(
                        Button::new("artifact-close")
                            .ghost()
                            .small()
                            .icon(Icon::new(IconName::Close).size_3())
                            .tooltip("Close")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.close_panel(cx);
                            })),
                    ),
            )
            .when_some(file_tab_bar, |this, tabs| this.child(tabs))
    }

    /// The view tabs, the outline and the rendered, source and diff views of
    /// a text-like artifact.
    pub(super) fn render_text_body(
        &self,
        view: &PanelView,
        entity: &Entity<Self>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let full = view.full;
        let (is_tabular, is_pptx) = (view.is_tabular, view.is_pptx);
        let (visible_tab, show_outline) = (view.visible_tab, view.show_outline);
        let header_tabs = &view.header_tabs;
        let source = self.source.clone();
        let old = self.old.clone();
        let has_diff = !old.is_empty() && old != source;
        let path_ref = self.path.clone();
        let rendered_parts = self.rendered_doc.parts.clone();
        let pptx = self.pptx.clone();
        let tabular = self.tabular.clone();
        let pdf_panel_width = self.pdf_panel_width.clone();
        let editor = self.editor.clone();
        let outline = self.outline.clone();

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .h_full()
            .w_full()
            .when(!header_tabs.is_empty(), |this| {
                let selected = header_tabs
                    .iter()
                    .position(|spec| spec.index == visible_tab)
                    .unwrap_or(0);
                let indices: Vec<usize> = header_tabs.iter().map(|spec| spec.index).collect();
                this.child(
                    TabBar::new("artifact-modes")
                        .segmented()
                        .children(
                            header_tabs
                                .iter()
                                .map(|spec| Tab::new().label(spec.label))
                                .collect::<Vec<_>>(),
                        )
                        .selected_index(selected)
                        .on_click({
                            let entity = entity.clone();
                            move |ix, window, cx| {
                                // Map the visible position back to the
                                // viewer's own view index, which does not
                                // change with which tabs are shown.
                                let next = indices.get(*ix).copied().unwrap_or(0);
                                entity.update(cx, |this, cx| {
                                    this.select_tab(next, window, cx);
                                });
                            }
                        }),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h_0()
                    .h_full()
                    .w_full()
                    .when(show_outline, |this| {
                        this.child(
                            div()
                                .w(px(OUTLINE_WIDTH))
                                .h_full()
                                .min_h_0()
                                .border_r_1()
                                .border_color(cx.theme().border)
                                .p_1()
                                .child(tree(&outline, |_ix, entry, _selected, _, cx| {
                                    // AGE-486: one ellipsized line per entry, so a
                                    // wrapped heading can't paint over the row below
                                    // it (see `OUTLINE_LABEL_WIDTH`).
                                    ListItem::new(entry.item().id.clone()).child(
                                        div()
                                            .w(px(OUTLINE_LABEL_WIDTH))
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .pl(px(8.) * entry.depth() as f32)
                                            .truncate()
                                            .child(entry.item().label.clone()),
                                    )
                                })),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_h_0()
                            .h_full()
                            .w_full()
                            .when(visible_tab == 0, |this| {
                                if is_tabular {
                                    this.flex_1()
                                        .min_h_0()
                                        .p_2()
                                        .child(tabular_rendered_body(&tabular, cx))
                                } else if is_pptx {
                                    this.flex_1().min_h_0().p_2().child(pptx_rendered_body(
                                        &pptx,
                                        pdf_panel_width.clone(),
                                        entity.clone(),
                                        cx,
                                    ))
                                } else {
                                    this.flex_1()
                                        .min_h_0()
                                        .h_full()
                                        .child(artifact_primary_body(
                                            path_ref.as_ref(),
                                            &rendered_parts,
                                            &editor,
                                            full,
                                            window,
                                            cx,
                                        ))
                                }
                            })
                            .when(visible_tab == 1, |this| {
                                this.flex_1()
                                    .min_h_0()
                                    .h_full()
                                    .child(artifact_source_input(&editor))
                            })
                            .when(has_diff && visible_tab == 2, |this| {
                                this.p_2().child(
                                    div()
                                        .id("artifact-diff-scroll")
                                        .flex_1()
                                        .min_h_0()
                                        .overflow_y_scroll()
                                        .child(DiffHunkList::new("artifact-diff", old, source)),
                                )
                            }),
                    ),
            )
            .into_any_element()
    }

    /// The "This file changed on disk." banner, with its Reload button.
    pub(super) fn render_stale_banner(&self, cx: &mut Context<Self>) -> Option<Div> {
        self.stale.then(|| {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .px_2()
                .child(
                    Alert::warning("artifact-stale", "This file changed on disk.")
                        .banner()
                        .flex_1(),
                )
                .child(
                    Button::new("artifact-reload")
                        .small()
                        .primary()
                        .label("Reload")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.reload_from_disk(cx);
                        })),
                )
        })
    }
}
