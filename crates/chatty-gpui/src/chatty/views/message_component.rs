use crate::assets::CustomIcon;
use crate::chatty::models::MessageFeedback;
use crate::chatty::views::transcript::{INLINE_IMAGE_MAX_PX, inline_chat_attachments};
use chatty_core::services::worker_start;
use gpui::*;
use gpui_component::ActiveTheme;
use gpui_component::Icon;
use gpui_component::alert::Alert;
use std::path::PathBuf;
use tracing::debug;

use super::code_block_component::CodeBlockComponent;
use super::mermaid_component::MermaidComponent;
use super::message_math_render::render_math_segments;
use super::message_parsing::{build_cached_parse_result, build_streaming_parse_result};
use super::message_types::SystemTrace;
use super::parsed_cache::{
    CachedContentSegment, CachedMarkdownSegment, CachedParseResult, ContentCacheKey,
    ParsedContentCache, StreamingParseState, ThemeKey,
};
use super::trace_components::SystemTraceView;
use super::transcript::{MessageActionBar, OpenTable};

/// Message role indicator
#[derive(Clone, Debug)]
pub enum MessageRole {
    User,
    Assistant,
}

/// Display message structure used in chat view
#[derive(Clone)]
pub struct DisplayMessage {
    pub role: MessageRole,
    pub content: String,
    pub is_streaming: bool,
    pub system_trace_view: Option<Entity<SystemTraceView>>,
    // Track live trace during streaming
    pub live_trace: Option<SystemTrace>,
    // Track if this message should render as markdown
    pub is_markdown: bool,
    // File attachments (images/PDFs) for this message
    pub attachments: Vec<PathBuf>,
    // User feedback signal (thumbs up/down) for assistant messages
    pub feedback: Option<MessageFeedback>,
    // Index into the conversation's history (parallel arrays) for this message
    pub history_index: Option<usize>,
    /// A note from the app, not a reply from the model (the hand-off's
    /// "This conversation now runs in the cloud", a slash command's answer):
    /// set off by a line, with no feedback or regenerate (AGE-2129).
    pub is_notice: bool,
    /// A delegation row's runs, when its callee delegated in turn (TB-4).
    /// Live-only: built from the turn's forwarded events, never persisted.
    pub swarm_tree: Option<std::sync::Arc<super::transcript::SwarmTree>>,
}

/// A user entry an automation started (AGE-3407), as `ChatView` keeps it by
/// the entry's `history_index`: the note shown in the bubble's place, the
/// full labelled text behind a fold, and whether the fold is open.
#[derive(Clone, Debug, PartialEq)]
pub struct TriggeredFold {
    pub note: String,
    pub text: String,
    pub open: bool,
}

impl TriggeredFold {
    /// The note for `mark`, with `text` folded and the fold closed.
    pub fn new(mark: &chatty_core::models::message_types::TriggeredMark, text: String) -> Self {
        Self {
            note: format!(
                "Started by an automation ({}: {})",
                mark.source, mark.event_type
            ),
            text,
            open: false,
        }
    }
}

/// The system note of a triggered entry: a line-set row that opens and
/// closes the labelled text under it.
fn render_triggered_fold<T>(
    fold: &TriggeredFold,
    history_index: usize,
    on_toggle: T,
    cx: &App,
) -> AnyElement
where
    T: Fn(usize, &mut App) + 'static,
{
    let chevron = if fold.open {
        gpui_component::IconName::ChevronDown
    } else {
        gpui_component::IconName::ChevronRight
    };
    let header = div()
        .id(ElementId::NamedInteger(
            "triggered-fold".into(),
            history_index as u64,
        ))
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .cursor_pointer()
        .text_sm()
        .text_color(cx.theme().muted_foreground)
        .on_click(move |_, _, cx| on_toggle(history_index, cx))
        .child(Icon::new(chevron).size_3())
        .child(fold.note.clone());
    let mut note = div()
        .w_full()
        .flex()
        .flex_col()
        .gap_2()
        .pl_3()
        .py_1()
        .border_l_2()
        .border_color(cx.theme().border)
        .child(header);
    if fold.open {
        note = note.child(
            div()
                .w_full()
                .p_2()
                .rounded_md()
                .bg(cx.theme().muted)
                .text_xs()
                .text_color(cx.theme().foreground)
                .whitespace_normal()
                .children(fold.text.lines().map(|line| div().child(line.to_string()))),
        );
    }
    note.into_any_element()
}

/// Build GPUI elements from pre-parsed cached content.
///
/// Mirrors the logic of the thinking-block + code-block + math rendering paths
/// but reads from the cache instead of re-parsing.
fn render_from_cached(cached: &CachedParseResult, index: usize, cx: &App) -> Vec<AnyElement> {
    cached
        .segments
        .iter()
        .enumerate()
        .flat_map(|(seg_idx, segment)| match segment {
            CachedContentSegment::Thinking(content) => {
                vec![render_thinking_block(content, index, seg_idx, cx).into_any_element()]
            }
            CachedContentSegment::Text(md_segments) => {
                render_cached_markdown_segments(md_segments, index * 100 + seg_idx)
            }
        })
        .collect()
}

/// Render cached markdown segments (code blocks with pre-highlighted spans,
/// text with pre-parsed math segments).
fn render_cached_markdown_segments(
    segments: &[CachedMarkdownSegment],
    base_index: usize,
) -> Vec<AnyElement> {
    let mut elements = Vec::new();
    let mut code_block_index = 0;

    for segment in segments {
        match segment {
            CachedMarkdownSegment::CodeBlock(cached_cb) => {
                let block = CodeBlockComponent::with_highlighted_styles(
                    cached_cb.language.clone(),
                    cached_cb.code.clone(),
                    cached_cb.styles.clone(),
                    base_index * 100 + code_block_index,
                );
                elements.push(block.into_any_element());
                code_block_index += 1;
            }
            CachedMarkdownSegment::TextWithMath(math_segments) => {
                let math_elements = render_math_segments(math_segments, base_index);
                elements.extend(math_elements);
            }
            CachedMarkdownSegment::IncompleteCodeBlock { language, code } => {
                let block = CodeBlockComponent::streaming(
                    language.clone(),
                    code.clone(),
                    base_index * 100 + code_block_index,
                );
                elements.push(block.into_any_element());
                code_block_index += 1;
            }
            CachedMarkdownSegment::UnclosedCodeBlock { language, code } => {
                let block = CodeBlockComponent::plain(
                    language.clone(),
                    code.clone(),
                    base_index * 100 + code_block_index,
                );
                elements.push(block.into_any_element());
                code_block_index += 1;
            }
            CachedMarkdownSegment::MermaidDiagram { source, svg_path } => {
                let element_id =
                    ElementId::Name(format!("mermaid-{}-{}", base_index, code_block_index).into());
                let mermaid_elem = match svg_path {
                    Some(path) => {
                        MermaidComponent::with_svg_path(source.clone(), element_id, path.clone())
                    }
                    None => MermaidComponent::new(source.clone(), element_id),
                };
                elements.push(mermaid_elem.into_any_element());
                code_block_index += 1;
            }
            CachedMarkdownSegment::PlainTail(text) => {
                // The line still streaming: plain text, no markdown parse
                // behind it, so a text batch costs one string (AGE-167).
                elements.push(div().w_full().child(text.clone()).into_any_element());
            }
        }
    }

    elements
}

/// Render a thinking block with special styling
fn render_thinking_block(
    content: &str,
    index: usize,
    segment_index: usize,
    cx: &App,
) -> Stateful<Div> {
    let border_color = cx.theme().border;
    let muted_text = cx.theme().muted_foreground;
    let bg_color = cx.theme().muted;

    div()
        .id(ElementId::Name(
            format!("msg-{}-thinking-{}", index, segment_index).into(),
        ))
        .mb_3()
        .p_3()
        .bg(bg_color)
        .border_l_4()
        .border_color(border_color)
        .rounded_md()
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .mb_2()
                .child(Icon::new(CustomIcon::Brain).size_3().text_color(muted_text))
                .child(
                    div()
                        .text_xs()
                        .text_color(muted_text)
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("Thinking"),
                ),
        )
        .child(
            div()
                .text_sm()
                .text_color(muted_text)
                .child(content.to_string()),
        )
}

const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "svg", "bmp"];

fn is_image_file(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| IMAGE_EXTENSIONS.contains(&e.to_lowercase().as_str()))
        .unwrap_or(false)
}

/// Render attachment images as thumbnails above the message text
fn render_attachments(attachments: &[PathBuf], id_prefix: &str, cx: &App) -> Div {
    let attachments = inline_chat_attachments(attachments.iter().cloned());
    if attachments.is_empty() {
        return div();
    }

    let border_color = cx.theme().border;

    div()
        .flex()
        .flex_wrap()
        .gap_2()
        .mb_2()
        .children(attachments.iter().enumerate().map(|(i, path)| {
            let element_id = ElementId::Name(format!("{}-att-{}", id_prefix, i).into());

            if is_image_file(path) {
                // Render image thumbnail. The clamp lives on the wrapper, not
                // only on the `img`: gpui resolves an auto-sized image to its
                // natural size and sets an aspect ratio, so a tall full-page
                // screenshot keeps growing past the image's own `max_h`. The
                // wrapper's bound is what the transcript estimator reserves.
                div()
                    .id(element_id)
                    .rounded_md()
                    .border_1()
                    .border_color(border_color)
                    .max_w(px(INLINE_IMAGE_MAX_PX))
                    .max_h(px(INLINE_IMAGE_MAX_PX))
                    .overflow_hidden()
                    .child(
                        img(path.clone())
                            .max_w(px(INLINE_IMAGE_MAX_PX))
                            .max_h(px(INLINE_IMAGE_MAX_PX))
                            .rounded_md(),
                    )
            } else {
                // Non-image attachment (PDF etc) - show filename
                let filename = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("file")
                    .to_string();

                div()
                    .id(element_id)
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .border_1()
                    .border_color(border_color)
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(Icon::new(CustomIcon::Paperclip).size_4())
                    .child(div().text_sm().child(filename))
            }
        }))
}

/// Extract the file path from an `add_attachment` tool call output JSON.
/// Returns `None` if the output is missing, not valid JSON, or lacks a `"path"` field.
fn extract_attachment_path(tool_call: &super::message_types::ToolCallBlock) -> Option<PathBuf> {
    let output = tool_call.output.as_ref()?;
    let json: serde_json::Value = serde_json::from_str(output).ok()?;
    let path_str = json.get("path")?.as_str()?;
    Some(PathBuf::from(path_str))
}

/// Extract image paths from a `pdf_to_image` tool call output JSON.
/// The output has the shape `{"images": ["/path/to/page0.png", ...], ...}`.
fn extract_pdf_image_paths(
    tool_call: &super::message_types::ToolCallBlock,
) -> Option<Vec<PathBuf>> {
    let output = tool_call.output.as_ref()?;
    let json: serde_json::Value = serde_json::from_str(output).ok()?;
    let images = json.get("images")?.as_array()?;
    let paths: Vec<PathBuf> = images
        .iter()
        .filter_map(|v| v.as_str())
        .map(PathBuf::from)
        .collect();
    Some(paths).filter(|v| !v.is_empty())
}

/// Extract downloaded file paths from a `daytona_run` tool call output JSON.
/// The output has the shape `{"downloaded_files": ["/local/path/chart.png", ...], ...}`.
fn extract_daytona_downloaded_files(
    tool_call: &super::message_types::ToolCallBlock,
) -> Option<Vec<PathBuf>> {
    let output = tool_call.output.as_ref()?;
    let json: serde_json::Value = serde_json::from_str(output).ok()?;
    let files = json.get("downloaded_files")?.as_array()?;
    let paths: Vec<PathBuf> = files
        .iter()
        .filter_map(|v| v.as_str())
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .collect();
    Some(paths).filter(|v| !v.is_empty())
}

/// Mutable render caches passed through message rendering functions.
pub struct MessageRenderCaches<'a> {
    pub parsed: &'a mut ParsedContentCache,
    pub streaming: &'a mut Option<StreamingParseState>,
}

/// A start-failure card ([`worker_start::parse_card`]) as an error alert:
/// the title, then what failed and what to do.
fn render_error_card(card: &str, base_index: usize) -> AnyElement {
    let (title, body) = worker_start::parse_card(card).unwrap_or((card, ""));
    // The alert draws its own icon; the card's text mark is for plain text.
    let title = title.trim_start_matches('\u{26d4}').trim_start();
    div()
        .w_full()
        .py_1()
        .child(
            Alert::error(
                ElementId::Name(format!("start-failure-{base_index}").into()),
                body.to_string(),
            )
            .title(title.to_string()),
        )
        .into_any_element()
}

/// Render a text segment using the cache, handling embedded `<thinking>` blocks.
///
/// For finalized markdown content, uses the persistent cache to avoid re-parsing.
/// For streaming markdown, uses `build_streaming_parse_result` which reuses
/// code block highlighting from the previous render to avoid O(n²) re-highlighting.
fn render_text_segment_cached(
    text_segment: &str,
    base_index: usize,
    is_markdown: bool,
    is_streaming: bool,
    theme: ThemeKey,
    caches: &mut MessageRenderCaches<'_>,
    cx: &App,
) -> Vec<AnyElement> {
    // A worker that could not start, or an `/agent` refused before it
    // started anything, ends the text with a card (AGE-822): drawn as an
    // error alert, after whatever the turn said before it.
    if !is_streaming && let Some(at) = text_segment.find(worker_start::CARD_TITLE) {
        let (before, card) = text_segment.split_at(at);
        let mut elements = if before.trim().is_empty() {
            Vec::new()
        } else {
            render_text_segment_cached(before, base_index, is_markdown, false, theme, caches, cx)
        };
        elements.push(render_error_card(card, base_index));
        return elements;
    }
    if is_markdown && !is_streaming {
        // Finalized: use cache to avoid re-parsing on every render
        let cache_key = ContentCacheKey::new(text_segment, theme);
        if caches.parsed.get(&cache_key).is_none() {
            let result = build_cached_parse_result(text_segment, cx);
            caches.parsed.insert(cache_key, result);
        }
        let cached = caches.parsed.get(&cache_key).unwrap();
        render_from_cached(cached, base_index, cx)
    } else if is_markdown {
        // Streaming: incremental parse with stable prefix reuse
        let state = build_streaming_parse_result(text_segment, caches.streaming.as_ref(), cx);
        let elements = render_from_cached(&state.result, base_index, cx);
        *caches.streaming = Some(state);
        // Wrap in single container — same blank-space-during-streaming fix
        // as the main assistant rendering path.
        vec![
            div()
                .flex()
                .flex_col()
                .w_full()
                .children(elements)
                .into_any_element(),
        ]
    } else {
        vec![div().child(text_segment.to_string()).into_any_element()]
    }
}

/// Render interleaved content: text segments mixed with tool calls
#[allow(clippy::too_many_arguments)] // Rendering function with generic callbacks
fn render_interleaved_content<F, D>(
    msg: &DisplayMessage,
    index: usize,
    mut container: Div,
    collapsed_tool_calls: &std::collections::HashMap<(usize, usize), bool>,
    diff_expanded: &std::collections::HashMap<(usize, usize), bool>,
    caches: &mut MessageRenderCaches<'_>,
    on_toggle_tool: F,
    on_toggle_diff: D,
    on_open_table: Option<OpenTable>,
    cx: &App,
) -> Div
where
    F: Fn(usize, usize, &mut App) + 'static + Clone,
    D: Fn(usize, usize, &mut App) + 'static + Clone,
{
    use super::message_types::TraceItem;

    let theme = ThemeKey::current(cx);

    // Get the trace items from the trace view
    let trace_items = msg
        .system_trace_view
        .as_ref()
        .map(|view_entity| view_entity.read(cx).get_trace().items.clone())
        .unwrap_or_default();

    if trace_items.is_empty() {
        // No tool calls, but still handle any thinking blocks in the content
        let elements = render_text_segment_cached(
            &msg.content,
            index,
            msg.is_markdown,
            msg.is_streaming,
            theme,
            caches,
            cx,
        );
        return container.children(elements);
    }

    // Track position in message content
    let mut last_text_end = 0;
    let full_content = &msg.content;

    for (tool_idx, item) in trace_items.iter().enumerate() {
        if let TraceItem::ToolCall(tool_call) = item {
            // Render text that came before this tool call
            let text_before = &tool_call.text_before;

            tracing::trace!(
                target: "chatty_gpui::render::message",
                event = "interleave_segment",
                msg_index = index,
                tool_idx = tool_idx,
                tool_name = %tool_call.tool_name,
                text_before_len = text_before.len(),
                last_text_end = last_text_end,
                will_render_segment = text_before.len() > last_text_end,
                "interleave_segment: tool call",
            );

            debug!(
                tool_idx = tool_idx,
                tool_name = %tool_call.tool_name,
                text_before_len = text_before.len(),
                last_text_end = last_text_end,
                condition = text_before.len() > last_text_end,
                "Processing tool call for interleaving"
            );

            // Only render if there's new text since the last segment.
            // text_before is frozen (captured when the tool call started), so
            // treat it as non-streaming to use the persistent parsed_cache
            // instead of the streaming cache.  Sharing a single streaming
            // cache across multiple independent text segments corrupts its
            // incremental-reuse state, producing wrong elements and blank space.
            if text_before.len() > last_text_end {
                let text_segment = &text_before[last_text_end..];
                if !text_segment.is_empty() {
                    let elements = render_text_segment_cached(
                        text_segment,
                        index * 100 + tool_idx,
                        msg.is_markdown,
                        false, // frozen content — use persistent cache
                        theme,
                        &mut MessageRenderCaches {
                            parsed: caches.parsed,
                            streaming: &mut None, // don't pollute the streaming cache
                        },
                        cx,
                    );
                    container = container.children(elements);
                }
                last_text_end = text_before.len();
            }

            // Render the tool call using trace_components
            let is_collapsed = collapsed_tool_calls
                .get(&(index, tool_idx))
                .copied()
                .unwrap_or(true); // Default to collapsed

            let on_toggle_clone = on_toggle_tool.clone();
            let msg_idx = index;
            let toggle_callback =
                move |_event: &MouseDownEvent, _window: &mut Window, cx: &mut App| {
                    on_toggle_clone(msg_idx, tool_idx, cx);
                };

            let is_diff_expanded = diff_expanded
                .get(&(index, tool_idx))
                .copied()
                .unwrap_or(false);

            let on_diff_clone = on_toggle_diff.clone();
            let diff_callback =
                move |_event: &MouseDownEvent, _window: &mut Window, cx: &mut App| {
                    on_diff_clone(msg_idx, tool_idx, cx);
                };

            container = container.child(div().mt_2().mb_2().w_full().child(
                super::trace_components::render_tool_call_inline(
                    super::trace_components::InlineToolCallRenderArgs {
                        tool_call,
                        message_index: index,
                        tool_index: tool_idx,
                        collapsed: is_collapsed,
                        on_toggle: toggle_callback,
                        diff_expanded: is_diff_expanded,
                        on_expand_diff: diff_callback,
                    },
                    cx,
                ),
            ));

            // If this is a successful add_attachment call, render the image/PDF inline
            if tool_call.tool_name == "add_attachment"
                && matches!(
                    tool_call.state,
                    super::message_types::ToolCallState::Success
                )
                && let Some(path) = extract_attachment_path(tool_call)
            {
                container = container.child(render_attachments(
                    &[path],
                    &format!("msg-{index}-tool-{tool_idx}"),
                    cx,
                ));
            }

            // If this is a successful pdf_to_image call, render the page images inline
            if tool_call.tool_name == "pdf_to_image"
                && matches!(
                    tool_call.state,
                    super::message_types::ToolCallState::Success
                )
                && let Some(paths) = extract_pdf_image_paths(tool_call)
            {
                container = container.child(render_attachments(
                    &paths,
                    &format!("msg-{index}-tool-{tool_idx}"),
                    cx,
                ));
            }

            // If this is a successful create_chart call, render the chart inline
            if tool_call.tool_name == "create_chart"
                && matches!(
                    tool_call.state,
                    super::message_types::ToolCallState::Success
                )
                && let Some(chart_spec) = super::chart_renderer::extract_chart_spec(tool_call)
            {
                container = container.child(super::chart_renderer::render_chart(
                    chart_spec, index, tool_idx, cx,
                ));
            }

            // If this is a successful query_data call, render the table preview inline
            if tool_call.tool_name == "query_data"
                && matches!(
                    tool_call.state,
                    super::message_types::ToolCallState::Success
                )
                && let Some(preview) = super::transcript::extract_table_preview(tool_call)
            {
                container = container.child(super::transcript::render_table_preview_card(
                    preview,
                    index,
                    tool_idx,
                    on_open_table.clone(),
                    cx,
                ));
            }

            // If this is a successful daytona_run call with downloaded files, render them inline
            if tool_call.tool_name == "daytona_run"
                && matches!(
                    tool_call.state,
                    super::message_types::ToolCallState::Success
                )
                && let Some(paths) = extract_daytona_downloaded_files(tool_call)
                && !paths.is_empty()
            {
                container = container.child(render_attachments(
                    &paths,
                    &format!("msg-{index}-tool-{tool_idx}"),
                    cx,
                ));
            }
        }
    }

    // Render any remaining text after the last tool call
    let remaining_after_tools_len = full_content.len().saturating_sub(last_text_end);
    tracing::trace!(
        target: "chatty_gpui::render::message",
        event = "interleave_segment",
        msg_index = index,
        kind = "remaining",
        last_text_end = last_text_end,
        full_content_len = full_content.len(),
        remaining_after_tools_len = remaining_after_tools_len,
        "interleave_segment: remaining text after last tool call",
    );
    if last_text_end < full_content.len() {
        let remaining_text = &full_content[last_text_end..];
        if !remaining_text.is_empty() {
            let elements = render_text_segment_cached(
                remaining_text,
                index * 1000,
                msg.is_markdown,
                msg.is_streaming,
                theme,
                caches,
                cx,
            );
            container = container.children(elements);
        }
    }

    container
}

/// Render the action row (copy + feedback + regenerate buttons) for assistant messages
fn render_assistant_actions<G, R>(
    content: &str,
    feedback: &Option<MessageFeedback>,
    index: usize,
    is_last_message: bool,
    on_feedback: G,
    on_regenerate: R,
    _cx: &App,
) -> impl IntoElement
where
    G: Fn(usize, Option<MessageFeedback>, &mut App) + 'static + Clone,
    R: Fn(usize, &mut App) + 'static + Clone,
{
    MessageActionBar::new(format!("msg-{index}"), content)
        .feedback(feedback.clone())
        .always_visible(is_last_message)
        .on_feedback({
            let on_feedback = on_feedback.clone();
            move |next, cx| on_feedback(index, next, cx)
        })
        .on_regenerate({
            let on_regenerate = on_regenerate.clone();
            move |cx| on_regenerate(index, cx)
        })
}

#[allow(clippy::too_many_arguments)] // Rendering function with 6 generic callbacks
pub fn render_message<F, D, G, R, T>(
    msg: &DisplayMessage,
    index: usize,
    is_last_message: bool,
    collapsed_tool_calls: &std::collections::HashMap<(usize, usize), bool>,
    diff_expanded: &std::collections::HashMap<(usize, usize), bool>,
    triggered_folds: &std::collections::HashMap<usize, TriggeredFold>,
    caches: &mut MessageRenderCaches<'_>,
    on_toggle_tool: F,
    on_toggle_diff: D,
    on_feedback: G,
    on_regenerate: R,
    on_toggle_triggered: T,
    on_open_table: Option<OpenTable>,
    cx: &App,
) -> AnyElement
where
    F: Fn(usize, usize, &mut App) + 'static + Clone,
    D: Fn(usize, usize, &mut App) + 'static + Clone,
    G: Fn(usize, Option<MessageFeedback>, &mut App) + 'static + Clone,
    R: Fn(usize, &mut App) + 'static + Clone,
    T: Fn(usize, &mut App) + 'static,
{
    // A user entry an automation started renders as a note, never as a
    // user bubble (AGE-3407).
    if matches!(msg.role, MessageRole::User)
        && let Some(history_index) = msg.history_index
        && let Some(fold) = triggered_folds.get(&history_index)
    {
        return render_triggered_fold(fold, history_index, on_toggle_triggered, cx);
    }

    let theme = ThemeKey::current(cx);

    // Full render for messages in viewport.
    //
    // The container is `flex_col` so the layout context is identical between
    // the streaming and finalized render branches. Without this, finalizing
    // a streaming markdown message would switch the container from "flex
    // column with a wrapped flex_col child" to "block with N direct
    // children", which produced a one-frame layout reflow that has been
    // observed as overlapping rendering. See the Debug how-to
    // (`docs-site/src/dev/guides/debug.md`).
    let mut container = div()
        .max_w(relative(1.)) // Max 100% of container width
        .flex()
        .flex_col()
        .w_full()
        .p_3()
        .rounded_lg();

    // Only apply background color to user messages
    // Assistant/system messages use the main background (no additional background)
    container = match msg.role {
        MessageRole::User => container.bg(cx.theme().secondary),
        MessageRole::Assistant => container, // No background, uses main bg
    };

    // Check if we should render interleaved content (tool calls mixed with text)
    let should_interleave =
        matches!(msg.role, MessageRole::Assistant) && msg.system_trace_view.is_some();

    // Render attachments (images/PDFs) if present.
    // For assistant messages with interleaved tool calls, attachments are rendered
    // inline after the `add_attachment` tool call that produced them (see render_interleaved_content).
    if !msg.attachments.is_empty() && !should_interleave {
        container = container.child(render_attachments(
            &msg.attachments,
            &format!("msg-{index}"),
            cx,
        ));
    }

    // For non-interleaved assistant messages with markdown, use optimized render paths:
    // - Finalized: cache the parse result to avoid re-parsing on every render
    // - Streaming: reuse code block highlights from the previous render
    if matches!(msg.role, MessageRole::Assistant) && !should_interleave && msg.is_markdown {
        let children = if !msg.is_streaming && msg.content.contains(worker_start::CARD_TITLE) {
            render_text_segment_cached(&msg.content, index, true, false, theme, caches, cx)
        } else if !msg.is_streaming {
            // Finalized: use cached parse result
            let cache_key = ContentCacheKey::new(&msg.content, theme);
            if caches.parsed.get(&cache_key).is_none() {
                let result = build_cached_parse_result(&msg.content, cx);
                caches.parsed.insert(cache_key, result);
            }
            let cached = caches.parsed.get(&cache_key).unwrap();
            render_from_cached(cached, index, cx)
        } else {
            // Streaming: incremental parse with stable prefix reuse
            let state = build_streaming_parse_result(&msg.content, caches.streaming.as_ref(), cx);
            let elements = render_from_cached(&state.result, index, cx);
            *caches.streaming = Some(state);
            // Wrap all streaming elements in a single container to prevent the
            // blank-space-during-streaming layout bug.  When multiple top-level
            // elements (code blocks, math, mermaid, text) are added/resized
            // rapidly, GPUI's layout engine produces incorrect intermediate
            // sizes.  A single wrapper means the parent always sees one child
            // whose internal layout changes are resolved in a single pass.
            vec![
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .children(elements)
                    .into_any_element(),
            ]
        };

        let message_with_content = container.children(children);

        // Wrap with action buttons for finalized assistant messages
        let is_finalized = !msg.is_streaming && msg.live_trace.is_none();
        return match msg.role {
            MessageRole::Assistant if is_finalized && !msg.content.is_empty() && !msg.is_notice => {
                div()
                    .child(message_with_content)
                    .child(render_assistant_actions(
                        &msg.content,
                        &msg.feedback,
                        index,
                        is_last_message,
                        on_feedback,
                        on_regenerate,
                        cx,
                    ))
                    .into_any_element()
            }
            // A note from the app: set off by a line, no actions (AGE-2129).
            MessageRole::Assistant if msg.is_notice => div()
                .w_full()
                .pl_3()
                .border_l_2()
                .border_color(cx.theme().border)
                .child(message_with_content)
                .into_any_element(),
            _ => message_with_content.into_any_element(),
        };
    }

    // Render content based on whether it's markdown (no thinking blocks found)
    // Markdown is rendered through the full pipeline for both streaming and finalized;
    // finalized content is cached, streaming content is parsed fresh each render.

    let trace_items_count = msg
        .live_trace
        .as_ref()
        .map(|t| t.items.len())
        .or_else(|| {
            msg.system_trace_view
                .as_ref()
                .map(|v| v.read(cx).get_trace().items.len())
        })
        .unwrap_or(0);

    tracing::trace!(
        target: "chatty_gpui::render::message",
        index = index,
        role = ?msg.role,
        is_streaming = msg.is_streaming,
        is_markdown = msg.is_markdown,
        should_interleave = should_interleave,
        content_len = msg.content.len(),
        trace_items = trace_items_count,
        attachments = msg.attachments.len(),
        "render_message",
    );

    debug!(
        index = index,
        is_markdown = msg.is_markdown,
        is_streaming = msg.is_streaming,
        content_len = msg.content.len(),
        should_interleave = should_interleave,
        "render_message: deciding markdown path"
    );

    // A user message's terminal snapshot (AGE-587) shows as a chip under
    // the text, not as the block itself.
    let (user_text, terminal_context) = match msg.role {
        MessageRole::User => {
            chatty_core::services::terminal::context::split_terminal_context(&msg.content)
        }
        MessageRole::Assistant => (msg.content.as_str(), None),
    };
    // Dragged files and the open artifact sit between the text and the
    // snapshot, also as chips.
    let (user_text, composer_context) = match msg.role {
        MessageRole::User => {
            chatty_core::services::composer_context::split_composer_context(user_text)
        }
        MessageRole::Assistant => (user_text, Vec::new()),
    };

    let final_container = if should_interleave {
        // Render interleaved content (text mixed with tool calls)
        render_interleaved_content(
            msg,
            index,
            container,
            collapsed_tool_calls,
            diff_expanded,
            caches,
            on_toggle_tool,
            on_toggle_diff,
            on_open_table,
            cx,
        )
    } else if msg.is_markdown {
        // Markdown content — use cache for finalized, streaming parse for streaming
        let content_elements = render_text_segment_cached(
            user_text,
            index,
            msg.is_markdown,
            msg.is_streaming,
            theme,
            caches,
            cx,
        );
        container.children(content_elements)
    } else {
        // Non-markdown plain text
        container.child(user_text.to_string())
    };
    let final_container = if composer_context.is_empty() {
        final_container
    } else {
        final_container.child(super::chat_input::render_sent_context_chips(
            &format!("msg-{index}-composer-context"),
            &composer_context,
            cx,
        ))
    };
    let final_container = match terminal_context {
        Some(context) => final_container.child(div().flex().flex_row().mt_2().child(
            super::terminal::context::render_context_chip(
                format!("msg-{index}-terminal-context"),
                &context,
                None,
                cx,
            ),
        )),
        None => final_container,
    };

    // Wrap with action buttons for finalized assistant messages
    // (hide feedback row while still streaming or content is empty)
    let is_finalized = !msg.is_streaming && msg.live_trace.is_none();
    match msg.role {
        MessageRole::Assistant if is_finalized && !msg.content.is_empty() && !msg.is_notice => {
            div()
                .w_full()
                .flex()
                .flex_col()
                .child(final_container)
                .child(render_assistant_actions(
                    &msg.content,
                    &msg.feedback,
                    index,
                    is_last_message,
                    on_feedback,
                    on_regenerate,
                    cx,
                ))
                .into_any_element()
        }
        // A note from the app reads as one: set off by a muted line at its
        // left, and no actions (markdown sets its own text colour).
        MessageRole::Assistant if msg.is_notice => div()
            .w_full()
            .pl_3()
            .border_l_2()
            .border_color(cx.theme().border)
            .child(final_container)
            .into_any_element(),
        _ => final_container.into_any_element(),
    }
}

#[cfg(test)]
mod tests {
    // Re-import standard #[test] to shadow gpui::test from `use gpui::*`
    use core::prelude::rust_2021::test;

    use super::*;
    use crate::chatty::services::MathRendererService;
    use crate::chatty::views::parsed_cache::CachedMathSegment;
    use std::time::Duration;

    /// Helper to build a ToolCallBlock with the given output.
    fn make_tool_call(output: Option<&str>) -> super::super::message_types::ToolCallBlock {
        super::super::message_types::ToolCallBlock {
            id: "test-id".to_string(),
            tool_name: "add_attachment".to_string(),
            display_name: "add_attachment".to_string(),
            input: "{}".to_string(),
            output: output.map(|s| s.to_string()),
            output_preview: None,
            state: super::super::message_types::ToolCallState::Success,
            duration: Some(Duration::from_millis(100)),
            text_before: String::new(),
            source: super::super::message_types::ToolSource::Local,
            execution_engine: None,
        }
    }

    #[test]
    fn extract_attachment_path_valid_json() {
        let tc = make_tool_call(Some(
            r#"{"path": "/tmp/output/chart.png", "file_type": "image", "message": "ok"}"#,
        ));
        assert_eq!(
            extract_attachment_path(&tc),
            Some(PathBuf::from("/tmp/output/chart.png"))
        );
    }

    #[test]
    fn extract_attachment_path_no_output() {
        let tc = make_tool_call(None);
        assert_eq!(extract_attachment_path(&tc), None);
    }

    #[test]
    fn extract_attachment_path_invalid_json() {
        let tc = make_tool_call(Some("not json at all"));
        assert_eq!(extract_attachment_path(&tc), None);
    }

    #[test]
    fn extract_attachment_path_missing_path_field() {
        let tc = make_tool_call(Some(r#"{"file_type": "image", "message": "ok"}"#));
        assert_eq!(extract_attachment_path(&tc), None);
    }

    #[test]
    fn extract_attachment_path_path_not_string() {
        let tc = make_tool_call(Some(r#"{"path": 42}"#));
        assert_eq!(extract_attachment_path(&tc), None);
    }

    #[test]
    fn extract_attachment_path_empty_json_object() {
        let tc = make_tool_call(Some("{}"));
        assert_eq!(extract_attachment_path(&tc), None);
    }

    fn finalized_math_message() -> DisplayMessage {
        let mut content = String::from("# Math\n\nInline $x^2$ and $\\alpha$ here.\n\n");
        for i in 0..3 {
            content.push_str(&format!(
                "$$\n\\frac{{{i}}}{{{i}+1}}\n$$\n\nThen $y_{i}$.\n\n"
            ));
        }
        content.push_str("```rust\nfn f() {}\n```\n\n```mermaid\ngraph TD; A-->B;\n```\n");
        DisplayMessage {
            role: MessageRole::Assistant,
            content,
            is_streaming: false,
            system_trace_view: None,
            live_trace: None,
            is_markdown: true,
            attachments: Vec::new(),
            feedback: None,
            history_index: Some(1),
            swarm_tree: None,
            is_notice: false,
        }
    }

    fn render_finalized(msg: &DisplayMessage, parsed: &mut ParsedContentCache, cx: &App) {
        let mut streaming = None;
        let _ = render_message(
            msg,
            1,
            true,
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
            &mut MessageRenderCaches {
                parsed,
                streaming: &mut streaming,
            },
            |_, _, _| {},
            |_, _, _| {},
            |_, _, _| {},
            |_, _| {},
            |_, _| {},
            None,
            cx,
        );
    }

    /// AGE-394: once a finalized message's parse result is cached, re-rendering
    /// it (every frame while it is on screen) must not touch the math service
    /// — no `render_*` call, hence no digest, no `stat`, no Typst compile,
    /// however many equations it has. The stub panics on any such call.
    #[gpui::test]
    fn rendering_a_cached_message_never_calls_the_math_service(cx: &mut gpui::TestAppContext) {
        let cache_dir = tempfile::tempdir().unwrap();
        let msg = finalized_math_message();
        let mut parsed = ParsedContentCache::new();

        cx.update(|cx| {
            cx.set_global(gpui_component::Theme::default());
            cx.set_global(MathRendererService::with_cache_dir(
                cache_dir.path().to_path_buf(),
            ));

            // First render parses and resolves every equation's SVG path.
            render_finalized(&msg, &mut parsed, cx);
            let key = ContentCacheKey::new(&msg.content, ThemeKey::current(cx));
            let cached = parsed.get(&key).expect("first render fills the cache");
            let mut equations = 0;
            for seg in &cached.segments {
                if let CachedContentSegment::Text(mds) = seg {
                    for md in mds {
                        if let CachedMarkdownSegment::TextWithMath(maths) = md {
                            for m in maths {
                                match m {
                                    CachedMathSegment::InlineMath { svg_path, .. }
                                    | CachedMathSegment::BlockMath { svg_path, .. } => {
                                        equations += 1;
                                        assert!(
                                            svg_path.as_ref().is_some_and(|p| p.exists()),
                                            "every equation's styled SVG is resolved at parse time"
                                        );
                                    }
                                    CachedMathSegment::Text(_) => {}
                                }
                            }
                        }
                    }
                }
            }
            assert_eq!(equations, 8, "2 inline + 3 block + 3 inline");

            // Every later frame renders from the cache: the service is never asked.
            cx.set_global(MathRendererService::panicking_stub());
            for _ in 0..3 {
                render_finalized(&msg, &mut parsed, cx);
            }
        });
    }

    /// A triggered entry's note names the source and event, and its labelled
    /// text starts folded (AGE-3407).
    #[test]
    fn a_triggered_fold_names_the_event_and_starts_closed() {
        let mark = chatty_core::models::message_types::TriggeredMark {
            source: "github".to_string(),
            event_type: "issue_comment.created".to_string(),
            trust: chatty_core::session::Trust::VerifiedExternal,
        };
        let fold = TriggeredFold::new(&mark, "the labelled text".to_string());
        assert_eq!(
            fold.note,
            "Started by an automation (github: issue_comment.created)"
        );
        assert_eq!(fold.text, "the labelled text");
        assert!(!fold.open);
    }
}
