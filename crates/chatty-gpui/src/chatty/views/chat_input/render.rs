//! `RenderOnce` implementation for the `ChatInput` element.
//!
//! # What lives here
//!
//! - `impl RenderOnce for ChatInput` — the giant element tree for the
//!   composition area (text input + attachment chips + send/stop +
//!   model picker + slash/at popovers).
//! - `render_file_chip` — single-attachment thumbnail with remove button.
//! - Local helpers `is_image`, `is_pdf`, `provider_icon`.
//!
//! This is split out so the visual layout can be reviewed and modified
//! without scrolling past 1000 lines of state-management code. The
//! actual *behaviour* (events, mutations) all lives in `mod.rs` and
//! the slash/at submodules; this file is pure rendering.

use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::ActiveTheme;
use gpui_component::Icon;
use gpui_component::Sizable;
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::Input;
use gpui_component::popover::Popover;
use gpui_component::scroll::ScrollableElement;
use gpui_component::tooltip::Tooltip;
use std::path::{Path, PathBuf};

use crate::assets::CustomIcon;
use crate::settings::models::providers_store::ProviderType;

use super::super::attachment_validation::{PDF_EXTENSION, is_image_extension};
use super::super::sidebar_file_tree::DraggedEntries;
use super::super::terminal::context::{ChipSpec, render_chip, render_context_chip};
use super::ThumbnailCache;
use super::at_mention::render_at_menu;
use super::slash::render_slash_menu;
use super::{ChatInput, ChatInputEvent, ChatInputState};
use crate::settings::models::execution_settings::ExecutionSettingsModel;
use chatty_core::services::composer_context::{
    BlockKind, ContextBlock, OpenArtifact, display_path,
};
use chatty_core::services::recent_folders::FolderInfo;
use chatty_core::services::team_choices::TeamChoice;

// ---------------------------------------------------------------------------
// Path / type helpers
// ---------------------------------------------------------------------------

fn is_image(path: &Path) -> bool {
    path.extension()
        .map(|ext| is_image_extension(&ext.to_string_lossy()))
        .unwrap_or(false)
}

fn is_pdf(path: &Path) -> bool {
    path.extension()
        .map(|ext| ext.to_string_lossy().to_lowercase() == PDF_EXTENSION)
        .unwrap_or(false)
}

/// The chips for the dragged files and the open artifact. The preview of a
/// dragged file shows its path; its text is read when the message is sent.
fn render_composer_context_chips(
    state: &Entity<ChatInputState>,
    paths: &[PathBuf],
    open: Option<&OpenArtifact>,
    root: Option<&Path>,
    cx: &App,
) -> AnyElement {
    let files = paths.iter().enumerate().map(|(index, path)| {
        let shown = display_path(path, root);
        let folder = path.is_dir();
        let state = state.clone();
        render_chip(
            format!("composer-context-{index}"),
            ChipSpec {
                icon: if folder {
                    gpui_component::IconName::FolderClosed
                } else {
                    gpui_component::IconName::File
                },
                label: path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| shown.clone())
                    + if folder { "/" } else { "" },
                tooltip: "Sent with this message. Click to see the path.",
                remove_tooltip: "Don't send this with the message",
                preview: shown,
            },
            Some(std::rc::Rc::new(move |cx: &mut App| {
                state.update(cx, |state, cx| state.remove_context_path(index, cx));
            })),
            cx,
        )
    });
    let open = open.map(|open| {
        let block = ContextBlock::for_open(open);
        let state = state.clone();
        render_chip(
            "composer-context-open",
            ChipSpec {
                icon: gpui_component::IconName::Eye,
                label: block.label(),
                tooltip: "What you have open is named in this message, so the agent knows what you mean. Click to see it.",
                remove_tooltip: "Don't name the open item in this message",
                preview: block.block,
            },
            Some(std::rc::Rc::new(move |cx: &mut App| {
                state.update(cx, |state, cx| state.dismiss_open_artifact(cx));
            })),
            cx,
        )
    });
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap_1()
        .px_2()
        .mt_2()
        .children(files)
        .children(open)
        .into_any_element()
}

/// The chips for a sent message's context blocks (no ×).
pub fn render_sent_context_chips(id: &str, blocks: &[ContextBlock], cx: &App) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap_1()
        .mt_2()
        .children(blocks.iter().enumerate().map(|(index, block)| {
            render_chip(
                format!("{id}-{index}"),
                ChipSpec {
                    icon: match block.kind {
                        BlockKind::File => gpui_component::IconName::File,
                        BlockKind::Folder => gpui_component::IconName::FolderClosed,
                        BlockKind::Open => gpui_component::IconName::Eye,
                    },
                    label: block.label(),
                    tooltip: "Sent with this message. Click to see it.",
                    remove_tooltip: "",
                    preview: block.block.clone(),
                },
                None,
                cx,
            )
        }))
        .into_any_element()
}

fn provider_icon(provider_type: &ProviderType) -> CustomIcon {
    match provider_type {
        ProviderType::Ollama => CustomIcon::Ollama,
        ProviderType::OpenRouter => CustomIcon::OpenRouter,
        ProviderType::AzureOpenAI => CustomIcon::Azure,
    }
}

fn render_file_chip(
    path: &Path,
    index: usize,
    state: &Entity<ChatInputState>,
    thumbnail_cache: &ThumbnailCache,
) -> impl IntoElement {
    let state_clone = state.clone();

    // Determine display path based on file type
    let display_path = if is_image(path) {
        // Images can be displayed directly
        Some(path.to_path_buf())
    } else if is_pdf(path) {
        // For PDFs, check cache (generation started in add_attachments)
        // Use blocking read since we're not in a window context
        // Check the thumbnail cache (non-blocking)
        thumbnail_cache
            .try_read()
            .ok()
            .and_then(|guard| guard.get(path).and_then(|r| r.as_ref().ok()).cloned())
    } else {
        None
    };

    div()
        .relative()
        .w_16()
        .h_16()
        .flex()
        .items_center()
        .justify_center()
        .overflow_hidden()
        .rounded_md()
        .when_some(display_path.clone(), |div, img_path| {
            div.child(
                img(img_path)
                    .w_full()
                    .h_full()
                    .object_fit(gpui::ObjectFit::Cover),
            )
        })
        .when(display_path.is_none(), |d| {
            // Show placeholder for PDFs (loading or no preview)
            d.child(
                div()
                    .w_full()
                    .h_full()
                    .bg(rgb(0xe5e7eb))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_xs()
                    .text_color(rgb(0x6b7280))
                    .child("PDF"),
            )
        })
        .child(
            div()
                .absolute()
                .top_0()
                .right_0()
                .w_5()
                .h_5()
                .bg(rgb(0x374151))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .text_color(rgb(0xffffff))
                .text_xs()
                .hover(|style| style.bg(rgb(0x111827)))
                .child("×")
                .on_mouse_down(MouseButton::Left, move |_event, _window, cx| {
                    state_clone.update(cx, |state, _cx| {
                        state.remove_attachment(index);
                    });
                }),
        )
}

// ---------------------------------------------------------------------------
// Team and Project chips (AGE-2359)
// ---------------------------------------------------------------------------

fn team_icon(id: &str) -> CustomIcon {
    match id {
        "video" => CustomIcon::Clapperboard,
        "deep-research" => CustomIcon::Telescope,
        "deck" => CustomIcon::Presentation,
        _ => CustomIcon::Users,
    }
}

/// The folder dialog: the folder this chat works in.
fn choose_folder(state: Entity<ChatInputState>, cx: &mut App) {
    cx.spawn(async move |cx| {
        let receiver = cx
            .update(|cx| {
                cx.prompt_for_paths(PathPromptOptions {
                    files: false,
                    directories: true,
                    multiple: false,
                    prompt: Some("Select Working Directory".into()),
                })
            })
            .ok()?;
        if let Ok(Some(paths)) = receiver.await.ok()?
            && let Some(path) = paths.into_iter().next()
        {
            state
                .update(cx, |state, cx| state.set_working_dir(Some(path), cx))
                .ok()?;
        }
        Some(())
    })
    .detach();
}

/// One row of a chip's list.
fn chip_row(id: SharedString, selected: bool, cx: &App) -> Stateful<Div> {
    div()
        .id(id)
        .px_3()
        .py_2()
        .rounded_sm()
        .cursor_pointer()
        .when(selected, |d| d.bg(cx.theme().secondary))
        .hover(|style| style.bg(cx.theme().secondary))
}

/// The Team chip: who works on the next message. Picking one sends it to
/// that team's leader.
fn render_team_chip(
    state: &Entity<ChatInputState>,
    selected: Option<TeamChoice>,
    choices: Vec<TeamChoice>,
) -> impl IntoElement + use<> {
    let (label, icon) = match &selected {
        Some(team) => (
            format!("{} \u{b7} {} agents", team.name, team.agent_count()),
            team_icon(&team.id),
        ),
        None => ("No team".to_string(), CustomIcon::Bot),
    };
    let button = Button::new("team-chip")
        .ghost()
        .small()
        .label(label)
        .icon(Icon::new(icon).size_3())
        .tooltip("Run the next message with a team of agents");
    let state = state.clone();
    Popover::new("team-menu")
        .anchor(Corner::BottomLeft)
        .trigger(button)
        .appearance(false)
        .content(move |_popover, _window, cx| {
            let popover_entity = cx.entity();
            let selected_id = selected.as_ref().map(|team| team.id.clone());
            let none_state = state.clone();
            let none_popover = popover_entity.clone();
            div()
                .flex()
                .flex_col()
                .bg(cx.theme().background)
                .border_1()
                .border_color(cx.theme().border)
                .rounded_md()
                .shadow_md()
                .p_1()
                .w(px(460.0))
                .max_h(px(420.0))
                .overflow_y_scrollbar()
                .child(
                    chip_row("team-none".into(), selected_id.is_none(), cx)
                        .child(div().text_sm().child("No team"))
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child("One agent, the model you picked"),
                        )
                        .on_mouse_down(MouseButton::Left, move |_event, window, cx| {
                            none_state.update(cx, |s, cx| s.select_team(None, cx));
                            none_popover.update(cx, |p, cx| p.dismiss(window, cx));
                        }),
                )
                .children(choices.iter().map(|team| {
                    let pick = team.clone();
                    let state = state.clone();
                    let popover_entity = popover_entity.clone();
                    let members = team.members.join(" \u{b7} ");
                    chip_row(
                        SharedString::from(format!("team-{}", team.id)),
                        selected_id.as_deref() == Some(team.id.as_str()),
                        cx,
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(Icon::new(team_icon(&team.id)).size_4())
                            .child(div().text_sm().child(team.name.clone()))
                            .when(team.experimental, |d| {
                                d.child(
                                    div()
                                        .text_xs()
                                        .px_1()
                                        .rounded_sm()
                                        .border_1()
                                        .border_color(cx.theme().border)
                                        .text_color(cx.theme().muted_foreground)
                                        .child("experimental"),
                                )
                            }),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(team.description.clone()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(format!("{} \u{b7} {members}", team.leader)),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        move |_event, window, cx| {
                            state.update(cx, |s, cx| {
                                // An empty box gets the team's example prompt to edit.
                                if let Some(example) = pick.example_prompt.clone()
                                    && s.input.read(cx).text().len() == 0
                                {
                                    s.restore_draft_text(example, cx);
                                }
                                s.select_team(Some(pick.clone()), cx);
                            });
                            popover_entity.update(cx, |p, cx| p.dismiss(window, cx));
                        },
                    )
                }))
        })
}

/// The Project chip: the folder this chat works in and its branch; opens
/// the recent folders and the folder dialog.
fn render_project_chip(
    state: &Entity<ChatInputState>,
    current: Option<&Path>,
    branch: Option<String>,
    folders: Vec<FolderInfo>,
) -> impl IntoElement + use<> {
    let (label, tooltip) = match current {
        // A folder that no longer exists says so, rather than looking ready (AGE-2129).
        Some(dir) if !dir.is_dir() => (
            format!(
                "{} (missing)",
                dir.file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| dir.to_string_lossy().to_string())
            ),
            format!("{} no longer exists: choose another folder", dir.display()),
        ),
        Some(dir) => {
            let name = dir
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| dir.to_string_lossy().to_string());
            (
                match &branch {
                    Some(branch) => format!("{name} \u{b7} {branch}"),
                    None => name,
                },
                dir.display().to_string(),
            )
        }
        // Without a folder the chip still shows, as the place to pick one:
        // `/agent` refuses to start a team without it (AGE-822).
        None => (
            "Choose folder".to_string(),
            "No folder: choose the one this chat and its agents work in".to_string(),
        ),
    };
    let current = current.map(Path::to_path_buf);
    let button = Button::new("working-dir-selector")
        .ghost()
        .small()
        .label(label)
        .icon(Icon::new(CustomIcon::FolderOpen).size_3())
        .tooltip(tooltip);
    let state = state.clone();
    Popover::new("project-menu")
        .anchor(Corner::BottomLeft)
        .trigger(button)
        .appearance(false)
        .content(move |_popover, _window, cx| {
            let popover_entity = cx.entity();
            let choose_state = state.clone();
            let choose_popover = popover_entity.clone();
            div()
                .flex()
                .flex_col()
                .bg(cx.theme().background)
                .border_1()
                .border_color(cx.theme().border)
                .rounded_md()
                .shadow_md()
                .p_1()
                .w(px(420.0))
                .max_h(px(360.0))
                .overflow_y_scrollbar()
                .children(folders.iter().enumerate().map(|(index, folder)| {
                    let path = folder.path.clone();
                    let state = state.clone();
                    let popover_entity = popover_entity.clone();
                    let is_current = current.as_deref() == Some(folder.path.as_path());
                    chip_row(
                        SharedString::from(format!("folder-{index}")),
                        is_current,
                        cx,
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(Icon::new(CustomIcon::FolderOpen).size_4())
                            .child(div().text_sm().child(folder.name.clone()))
                            .when_some(folder.branch.clone(), |d, branch| {
                                d.child(
                                    div()
                                        .text_xs()
                                        .px_1()
                                        .rounded_sm()
                                        .border_1()
                                        .border_color(cx.theme().border)
                                        .text_color(cx.theme().muted_foreground)
                                        .child(branch),
                                )
                            }),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(folder.path.display().to_string()),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        move |_event, window, cx| {
                            state.update(cx, |s, cx| s.set_working_dir(Some(path.clone()), cx));
                            popover_entity.update(cx, |p, cx| p.dismiss(window, cx));
                        },
                    )
                }))
                .child(
                    chip_row("folder-choose".into(), false, cx)
                        .child(div().text_sm().child("Choose another folder\u{2026}"))
                        .on_mouse_down(MouseButton::Left, move |_event, window, cx| {
                            choose_popover.update(cx, |p, cx| p.dismiss(window, cx));
                            choose_folder(choose_state.clone(), cx);
                        }),
                )
        })
}

// ---------------------------------------------------------------------------
// RenderOnce impl
// ---------------------------------------------------------------------------

impl RenderOnce for ChatInput {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let state_for_send = self.state.clone();
        let state_for_queue = self.state.clone();
        let state_for_stop = self.state.clone();
        let state_for_model = self.state.clone();
        let state_for_image = self.state.clone();
        let state_for_pdf = self.state.clone();
        let state_for_dir_reset = self.state.clone();
        let input_entity = self.state.read(cx).input.clone();

        // Read capabilities and attachments
        let supports_images = self.state.read(cx).supports_images;
        let supports_pdf = self.state.read(cx).supports_pdf;
        let show_attachment_button = supports_images || supports_pdf;
        let attachments = self.state.read(cx).get_attachments().to_vec();
        let terminal_context = self.state.read(cx).terminal_context().cloned();
        let context_paths = self.state.read(cx).context_paths().to_vec();
        let open_artifact = self.state.read(cx).open_artifact().cloned();
        let state_for_terminal_context = self.state.clone();
        let is_streaming = self.state.read(cx).is_streaming();

        // Read thumbnail cache (for PDF previews)
        let thumbnail_cache = self.state.read(cx).thumbnail_cache.clone();

        // Working directory: per-chat override or global default
        let per_chat_working_dir = self.state.read(cx).working_dir.clone();
        let global_workspace_dir = cx
            .try_global::<ExecutionSettingsModel>()
            .and_then(|s| s.workspace_dir.clone())
            .map(PathBuf::from);
        let effective_working_dir = per_chat_working_dir.clone().or(global_workspace_dir);
        let context_root = effective_working_dir.clone();
        let has_working_dir_override = per_chat_working_dir.is_some();

        // The Team and Project chips' lists are read when the composer first
        // draws and when the folder changes, not on every frame (AGE-2359).
        if self
            .state
            .read(cx)
            .choices_outdated(effective_working_dir.as_deref())
        {
            let current = effective_working_dir.clone();
            self.state
                .update(cx, |state, _| state.refresh_choices(current.as_deref()));
        }
        let selected_team = self.state.read(cx).selected_team().cloned();
        let team_choices = self.state.read(cx).team_choices().to_vec();
        let recent_folders = self.state.read(cx).recent_folders().to_vec();
        let folder_branch = self.state.read(cx).folder_branch().map(str::to_string);
        let team_chip = render_team_chip(&self.state, selected_team, team_choices);
        let project_chip = render_project_chip(
            &self.state,
            effective_working_dir.as_deref(),
            folder_branch,
            recent_folders,
        );

        // Model display name: full text for the tooltip, elided text for the
        // button label (AGE-184).
        let model_display_full = self.state.read(cx).get_selected_model_display_name();
        let model_display = self.state.read(cx).selected_model_button_label();
        let selected_model = self.state.read(cx).selected_model().cloned();
        let local_picker_offered = self.state.read(cx).local_model_picker_offered();
        let _no_models = self.state.read(cx).available_models.is_empty();

        // --- Slash menu ---
        let input_text = input_entity.read(cx).text().to_string();
        let menu_items = self.state.read(cx).slash_menu_items(&input_text);
        let slash_menu_selected = self.state.read(cx).slash_menu_selected();

        // --- @ mention menu ---
        let at_items: Vec<String> = {
            let state = self.state.read(cx);
            state
                .at_menu_items_for_text(&input_text)
                .into_iter()
                .cloned()
                .collect()
        };
        let at_menu_selected = self.state.read(cx).at_menu_selected();

        // Model dropdown button. The label is the widest and most variable
        // element in the composer's bottom row, so it is the one that gives up
        // space when the row runs out (AGE-184) — never Send.
        let model_button = if let Some(model) = selected_model {
            Button::new("model-select")
                .label(model_display.clone())
                .icon(Icon::new(provider_icon(&model.provider_type)).size_3())
        } else {
            Button::new("model-select").label(model_display.clone())
        };
        let model_tooltip = model_display_full;

        // Model popover
        // The composer sits at the bottom of the window: its menus open
        // upward, or they ran off the window and their trigger's tooltip
        // covered them (AGE-2129).
        let model_popover = Popover::new("model-menu")
            .anchor(Corner::BottomRight)
            .trigger(model_button)
            .appearance(false)
            .content(move |_popover, _window, cx| {
                let popover_entity = cx.entity();
                let state = state_for_model.clone();
                let models = state.read(cx).available_models.clone();
                let selected_id = state.read(cx).selected_model_id.clone();

                div()
                    .flex()
                    .flex_col()
                    .bg(cx.theme().background)
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded_md()
                    .shadow_md()
                    .p_1()
                    .min_w(px(200.0))
                    .when(models.is_empty(), |d| {
                        d.child(
                            div()
                                .px_3()
                                .py_2()
                                .text_sm()
                                .text_color(rgb(0x6b7280))
                                .child("No Models Available"),
                        )
                    })
                    .when(!models.is_empty(), |d| {
                        d.child(
                            div()
                                .max_h(px(300.0))
                                .overflow_y_scrollbar()
                                .flex()
                                .flex_col()
                                .children(models.iter().map(|model| {
                                    let id_clone = model.id.clone();
                                    let provider_name =
                                        model.provider_type.display_name().to_string();
                                    let state_for_click = state.clone();
                                    let popover_entity = popover_entity.clone();
                                    let is_selected = selected_id.as_ref() == Some(&model.id);

                                    div()
                                        .px_3()
                                        .py_2()
                                        .rounded_sm()
                                        .cursor_pointer()
                                        .when(is_selected, |d| d.bg(cx.theme().secondary))
                                        .hover(|style| style.bg(cx.theme().secondary))
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .justify_between()
                                                .gap_3()
                                                .child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .gap_2()
                                                        .child(
                                                            Icon::new(provider_icon(
                                                                &model.provider_type,
                                                            ))
                                                            .size_3(),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_sm()
                                                                .child(model.name.clone()),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(cx.theme().muted_foreground)
                                                        .child(provider_name),
                                                ),
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            move |_event, window, cx| {
                                                state_for_click.update(cx, |s, cx| {
                                                    s.selected_model_id = Some(id_clone.clone());
                                                    cx.emit(ChatInputEvent::ModelChanged(
                                                        id_clone.clone(),
                                                    ));
                                                    cx.notify();
                                                });
                                                popover_entity.update(cx, |state, cx| {
                                                    state.dismiss(window, cx);
                                                });
                                            },
                                        )
                                })),
                        )
                    })
            });

        // Attachment button with popover (only shown when model supports it)
        let attachment_popover = if show_attachment_button {
            let attach_button = Button::new("attach").label("+").tooltip("Add attachments");

            Some(
                Popover::new("attachment-menu")
                    .anchor(Corner::BottomLeft)
                    .trigger(attach_button)
                    .appearance(false)
                    .content(move |_, _window, cx| {
                        let state_img = state_for_image.clone();
                        let state_pdf = state_for_pdf.clone();

                        div()
                            .flex()
                            .flex_col()
                            .bg(cx.theme().background)
                            .border_1()
                            .border_color(cx.theme().border)
                            .rounded_md()
                            .shadow_md()
                            .p_1()
                            .when(supports_images, |d| {
                                d.child(
                                    div()
                                        .px_3()
                                        .py_2()
                                        .rounded_sm()
                                        .cursor_pointer()
                                        .hover(|style| style.bg(cx.theme().secondary))
                                        .text_sm()
                                        .child("Image")
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            move |_event, _window, cx| {
                                                let state = state_img.clone();
                                                cx.spawn(async move |cx| {
                                                    let receiver = cx
                                                        .update(|cx| {
                                                            cx.prompt_for_paths(PathPromptOptions {
                                                                files: true,
                                                                directories: false,
                                                                multiple: true,
                                                                prompt: Some(
                                                                    "Select Images".into(),
                                                                ),
                                                            })
                                                        })
                                                        .ok()?;

                                                    if let Ok(Some(paths)) = receiver.await.ok()? {
                                                        state
                                                            .update(cx, |state, cx| {
                                                                state.add_attachments(paths, cx);
                                                            })
                                                            .ok()?;
                                                    }
                                                    Some(())
                                                })
                                                .detach();
                                            },
                                        ),
                                )
                            })
                            .when(supports_pdf, |d| {
                                d.child(
                                    div()
                                        .px_3()
                                        .py_2()
                                        .rounded_sm()
                                        .cursor_pointer()
                                        .hover(|style| style.bg(cx.theme().secondary))
                                        .text_sm()
                                        .child("PDF")
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            move |_event, _window, cx| {
                                                let state = state_pdf.clone();
                                                cx.spawn(async move |cx| {
                                                    let receiver = cx
                                                        .update(|cx| {
                                                            cx.prompt_for_paths(PathPromptOptions {
                                                                files: true,
                                                                directories: false,
                                                                multiple: true,
                                                                prompt: Some(
                                                                    "Select PDF Files".into(),
                                                                ),
                                                            })
                                                        })
                                                        .ok()?;

                                                    if let Ok(Some(paths)) = receiver.await.ok()? {
                                                        state
                                                            .update(cx, |state, cx| {
                                                                state.add_attachments(paths, cx);
                                                            })
                                                            .ok()?;
                                                    }
                                                    Some(())
                                                })
                                                .detach();
                                            },
                                        ),
                                )
                            })
                    }),
            )
        } else {
            None
        };

        // The outer wrapper uses flex-col so the slash/@ menus appear above the input box.
        div()
            .flex()
            .flex_col()
            .w_full()
            .gap_1()
            // Slash-command menu (visible when input starts with "/")
            .when(!menu_items.is_empty(), |d| {
                let state_for_menu = self.state.clone();
                d.child(render_slash_menu(
                    &menu_items,
                    slash_menu_selected,
                    &state_for_menu,
                    &self.state.read(cx).slash_menu_scroll_handle,
                    cx,
                ))
            })
            // @ mention menu (visible when input ends with "@<query>")
            .when(!at_items.is_empty(), |d| {
                let state_for_at = self.state.clone();
                d.child(render_at_menu(
                    &at_items,
                    at_menu_selected,
                    &state_for_at,
                    &self.state.read(cx).at_menu_scroll_handle,
                    cx,
                ))
            })
            // Main input box. Files dragged from the file tree, or from
            // the file manager outside the app, drop here as context.
            .child(
                div()
                    .id("composer-drop-target")
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .rounded_2xl()
                    .border_1()
                    .border_color(cx.theme().border)
                    .drag_over::<DraggedEntries>(|style, _, _, cx| {
                        style
                            .border_color(cx.theme().drag_border)
                            .bg(cx.theme().drop_target)
                    })
                    .on_drop::<DraggedEntries>({
                        let state = self.state.clone();
                        move |dragged, window, cx| {
                            let paths = dragged.paths.clone();
                            state.update(cx, |state, cx| {
                                state.add_context_paths(paths, cx);
                                state.input.update(cx, |input, cx| input.focus(window, cx));
                            });
                        }
                    })
                    .drag_over::<ExternalPaths>(|style, _, _, cx| {
                        style
                            .border_color(cx.theme().drag_border)
                            .bg(cx.theme().drop_target)
                    })
                    .on_drop::<ExternalPaths>({
                        let state = self.state.clone();
                        move |dropped, window, cx| {
                            let paths = dropped.paths().to_vec();
                            state.update(cx, |state, cx| {
                                state.add_context_paths(paths, cx);
                                state.input.update(cx, |input, cx| input.focus(window, cx));
                            });
                        }
                    })
                    .child(
                        div().w_full().px_3().py_3().bg(cx.theme().secondary).child(
                            div()
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .child(Input::new(&input_entity).appearance(false)),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .w_full()
                                        .min_w_0()
                                        .items_center()
                                        .gap_2()
                                        .when_some(attachment_popover, |d, popover| {
                                            // Attach reserves its space like Send.
                                            d.child(div().flex_shrink_0().child(popover))
                                        })
                                        .child(team_chip)
                                        .child(project_chip)
                                        .when(has_working_dir_override, |d| {
                                            d.child(
                                                div()
                                                    .id("working-dir-reset")
                                                    .px_1()
                                                    .py_1()
                                                    .rounded_sm()
                                                    .cursor_pointer()
                                                    .text_xs()
                                                    .text_color(rgb(0x9ca3af))
                                                    .hover(|s| s.bg(rgb(0xe5e7eb)))
                                                    .tooltip(|window, cx| {
                                                        Tooltip::new(
                                                            "Reset to global working directory",
                                                        )
                                                        .build(window, cx)
                                                    })
                                                    .child("\u{d7}")
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        move |_event, _window, cx| {
                                                            state_for_dir_reset.update(
                                                                cx,
                                                                |state, cx| {
                                                                    state.set_working_dir(None, cx);
                                                                },
                                                            );
                                                        },
                                                    ),
                                            )
                                        })
                                        .child(div().flex_grow())
                                        .child(
                                            // The model selector is the flexible
                                            // element: it shrinks and clips before
                                            // Send ever loses space (AGE-184).
                                            div()
                                                .id("model-selector-slot")
                                                .flex()
                                                .min_w_0()
                                                .flex_shrink()
                                                .overflow_hidden()
                                                .tooltip(move |window, cx| {
                                                    Tooltip::new(model_tooltip.clone())
                                                        .build(window, cx)
                                                })
                                                .child(if local_picker_offered {
                                                    model_popover.into_any_element()
                                                } else {
                                                    // Hosted: the server's model, a label and not a
                                                    // picker (AGE-849).
                                                    div()
                                                        .id("model-hosted")
                                                        .px_2()
                                                        .text_sm()
                                                        .truncate()
                                                        .text_color(cx.theme().muted_foreground)
                                                        .child(model_display.clone())
                                                        .into_any_element()
                                                }),
                                        )
                                        .when(is_streaming, |row| {
                                            // Send stays while a reply streams: the
                                            // message waits in the conversation's
                                            // mailbox and runs when the reply ends
                                            // (AGE-482). Enter does the same.
                                            row.child(
                                                div()
                                                    .id("send-queued")
                                                    .flex_shrink_0()
                                                    .px_3()
                                                    .py_1()
                                                    .rounded_sm()
                                                    .text_color(cx.theme().primary_foreground)
                                                    .cursor_pointer()
                                                    .bg(cx.theme().primary)
                                                    .hover(|style| {
                                                        style.bg(cx.theme().primary_hover)
                                                    })
                                                    .tooltip(|window, cx| {
                                                        Tooltip::new(
                                                            "Sent after the current reply finishes",
                                                        )
                                                        .build(window, cx)
                                                    })
                                                    .child("Send")
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        move |_event, _window, cx| {
                                                            state_for_queue.update(
                                                                cx,
                                                                |state, cx| {
                                                                    state.send_message(cx);
                                                                },
                                                            );
                                                        },
                                                    ),
                                            )
                                        })
                                        .child(
                                            // Send/Stop button (conditional based on streaming state).
                                            // Fixed size, never shrinks: it must stay
                                            // fully rendered and hit-testable.
                                            div()
                                                .flex_shrink_0()
                                                .px_3()
                                                .py_1()
                                                .rounded_sm()
                                                .text_color(cx.theme().primary_foreground)
                                                .cursor_pointer()
                                                .when(is_streaming, |div| {
                                                    // Stop button when streaming
                                                    div.bg(cx.theme().danger)
                                                        .hover(|style| {
                                                            style.bg(cx.theme().danger_hover)
                                                        })
                                                        .child("Stop")
                                                        .on_mouse_down(
                                                            MouseButton::Left,
                                                            move |_event, _window, cx| {
                                                                state_for_stop.update(
                                                                    cx,
                                                                    |state, cx| {
                                                                        state.stop_stream(cx);
                                                                    },
                                                                );
                                                            },
                                                        )
                                                })
                                                .when(!is_streaming, |div| {
                                                    // Send button when not streaming
                                                    div.bg(cx.theme().primary)
                                                        .hover(|style| {
                                                            style.bg(cx.theme().primary_hover)
                                                        })
                                                        .child("Send")
                                                        .on_mouse_down(
                                                            MouseButton::Left,
                                                            move |_event, _window, cx| {
                                                                state_for_send.update(
                                                                    cx,
                                                                    |state, cx| {
                                                                        state.send_message(cx);
                                                                    },
                                                                );
                                                            },
                                                        )
                                                }),
                                        ),
                                )
                                .when(!attachments.is_empty(), |d| {
                                    d.child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .gap_2()
                                            .p_2()
                                            .mt_2()
                                            .rounded_lg()
                                            .children(attachments.iter().enumerate().map(
                                                |(index, path)| {
                                                    render_file_chip(
                                                        path,
                                                        index,
                                                        &self.state,
                                                        &thumbnail_cache,
                                                    )
                                                },
                                            )),
                                    )
                                })
                                .when(!context_paths.is_empty() || open_artifact.is_some(), |d| {
                                    d.child(render_composer_context_chips(
                                        &self.state,
                                        &context_paths,
                                        open_artifact.as_ref(),
                                        context_root.as_deref(),
                                        cx,
                                    ))
                                })
                                .when_some(terminal_context, |d, context| {
                                    let state = state_for_terminal_context.clone();
                                    d.child(div().flex().flex_row().px_2().mt_2().child(
                                        render_context_chip(
                                            "composer-terminal-context",
                                            &context,
                                            Some(std::rc::Rc::new(move |cx: &mut App| {
                                                state.update(cx, |state, cx| {
                                                    state.remove_terminal_context(cx)
                                                });
                                            })),
                                            cx,
                                        ),
                                    ))
                                }),
                        ),
                    ),
            )
    }
}

// ---------------------------------------------------------------------------
