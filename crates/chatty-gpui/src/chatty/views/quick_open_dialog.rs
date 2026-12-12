//! Cmd/Ctrl+P quick-open (AGE-480): a fuzzy picker over every file in the
//! active workspace, respecting the same `.git`-hidden rule as the sidebar's
//! tree. Selecting an entry opens it as an artifact tab — the zero-layout
//! cost path for "open the file the agent just wrote", and the fallback
//! when the sidebar is collapsed.
//!
//! Structurally this mirrors [`super::search_conversations_dialog`]: a
//! stateful view holding the input and a snapshot taken when the dialog
//! opened, filtered live as the query changes. Escape closes it via the
//! `Dialog` component's own binding (see `gpui_component::dialog`); there is
//! nothing to wire up here for that.

use std::path::PathBuf;

use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::{
    ActiveTheme, WindowExt, h_flex,
    input::{Input, InputEvent, InputState},
    scroll::ScrollableElement,
    v_flex,
};

use crate::chatty::controllers::GlobalChattyApp;
use crate::chatty::views::sidebar_view::active_workspace_root;
use crate::chatty::views::transcript::file_tree::walk_files;
use crate::chatty::views::transcript::read_artifact_source;

/// How many ranked matches are shown; the workspace can have thousands of
/// files and only the top handful are ever useful.
const MAX_RESULTS: usize = 200;

/// A minimal fuzzy match: every character of `needle` must appear in
/// `haystack` in order, case-insensitively. The score rewards long
/// contiguous runs and an earlier first match — plain fuzzy ranking on the
/// relative path is all v1 asks for (no recency weighting).
fn fuzzy_score(needle: &str, haystack: &str) -> Option<i64> {
    if needle.is_empty() {
        return Some(0);
    }
    let hay_lower: Vec<char> = haystack.to_lowercase().chars().collect();
    let mut search_from = 0usize;
    let mut first_match: Option<usize> = None;
    let mut last_matched: Option<usize> = None;
    let mut run: i64 = 0;
    let mut best_run: i64 = 0;
    for needle_char in needle.to_lowercase().chars() {
        let found = hay_lower[search_from..]
            .iter()
            .position(|&c| c == needle_char)
            .map(|ix| ix + search_from)?;
        if first_match.is_none() {
            first_match = Some(found);
        }
        run = if last_matched == Some(found.wrapping_sub(1)) {
            run + 1
        } else {
            1
        };
        best_run = best_run.max(run);
        last_matched = Some(found);
        search_from = found + 1;
    }
    let first = first_match.unwrap_or(0) as i64;
    Some(best_run * 100 - first)
}

/// Open `path` as an artifact tab through the live `ChattyApp`, the way
/// [`super::sidebar_view::SidebarEvent::OpenFile`] does for the sidebar's
/// tree — the quick-open picker has no sidebar entity to route an event
/// through, so it reaches the artifact panel directly.
fn open_as_artifact(path: PathBuf, root: &std::path::Path, cx: &mut App) {
    let Some(app) = cx
        .try_global::<GlobalChattyApp>()
        .and_then(|g| g.try_upgrade())
    else {
        return;
    };
    let source = read_artifact_source(&path);
    let workspace = Some(root.display().to_string());
    app.update(cx, |app, cx| {
        let artifact_view = app.chat_view.read(cx).artifact_view().clone();
        artifact_view.update(cx, |view, cx| {
            view.open_from_sidebar(path, source, workspace, cx);
        });
    });
}

/// The files the picker ranks and the ranked list it shows, kept apart
/// from the view so ranking runs only when its inputs change (AGE-544):
/// a new query, or the background walk finishing — never on render or
/// hover.
struct MatchCache {
    root: PathBuf,
    /// Every file under `root` once the walk finished; `None` while it
    /// still runs. Workspaces large enough for this snapshot to go stale
    /// mid-session are rare enough that a fresh Cmd+P (which re-walks) is
    /// an adequate fix.
    all: Option<Vec<PathBuf>>,
    query: String,
    matches: Vec<(PathBuf, String)>,
    /// How many times the matches were ranked; pins in tests that render
    /// does not re-rank.
    ranks: usize,
}

impl MatchCache {
    fn new(root: PathBuf) -> Self {
        Self {
            root,
            all: None,
            query: String::new(),
            matches: Vec::new(),
            ranks: 0,
        }
    }

    fn is_indexing(&self) -> bool {
        self.all.is_none()
    }

    /// The walk finished: keep the files and rank them.
    fn set_files(&mut self, files: Vec<PathBuf>) {
        self.all = Some(files);
        self.rerank();
    }

    /// The query changed: rank again, unless it is the same text.
    fn set_query(&mut self, query: String) {
        if query == self.query {
            return;
        }
        self.query = query;
        if !self.is_indexing() {
            self.rerank();
        }
    }

    /// Ranked (path, relative display), best first, ties broken
    /// alphabetically so an empty query lists the workspace in a stable
    /// order rather than filesystem order.
    fn rerank(&mut self) {
        self.ranks += 1;
        let all = self.all.as_deref().unwrap_or_default();
        let mut scored: Vec<(PathBuf, String, i64)> = all
            .iter()
            .filter_map(|path| {
                let rel = path
                    .strip_prefix(&self.root)
                    .unwrap_or(path)
                    .display()
                    .to_string();
                let score = fuzzy_score(&self.query, &rel)?;
                Some((path.clone(), rel, score))
            })
            .collect();
        scored.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.1.cmp(&b.1)));
        scored.truncate(MAX_RESULTS);
        self.matches = scored
            .into_iter()
            .map(|(path, rel, _)| (path, rel))
            .collect();
    }
}

struct QuickOpenView {
    input: Entity<InputState>,
    cache: MatchCache,
    _sub: Subscription,
    _walk: Task<()>,
}

impl QuickOpenView {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Go to file…"));
        let root = active_workspace_root(cx);

        // The walk can take seconds in a large folder: run it off the UI
        // thread and fill the list when it returns (AGE-544).
        let walk_root = root.clone();
        let _walk = cx.spawn(async move |this, cx| {
            let files = cx
                .background_spawn(async move { walk_files(&walk_root) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.cache.set_files(files);
                cx.notify();
            });
        });

        let _sub = cx.subscribe(
            &input,
            |this: &mut Self, input, event: &InputEvent, cx| match event {
                InputEvent::Change => {
                    let query = input.read(cx).value().to_string();
                    this.cache.set_query(query);
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    this.open_first_match(cx);
                }
                _ => {}
            },
        );

        Self {
            input,
            cache: MatchCache::new(root),
            _sub,
            _walk,
        }
    }

    fn open_first_match(&mut self, cx: &mut Context<Self>) {
        let Some((path, _)) = self.cache.matches.first().cloned() else {
            return;
        };
        let root = self.cache.root.clone();
        open_as_artifact(path, &root, cx);
        // `PressEnter` fires from a subscription, which has no `Window` of
        // its own (unlike a row's `on_mouse_down`) — reach the active
        // window the same way the Cmd+P action itself does.
        if let Some(handle) = cx.active_window() {
            let _ = handle.update(cx, |_root, window, cx| window.close_dialog(cx));
        }
    }
}

impl Render for QuickOpenView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let root = self.cache.root.clone();
        let matches = self.cache.matches.clone();
        let is_empty = matches.is_empty();
        let empty_label = if self.cache.is_indexing() {
            "Indexing…"
        } else if self.cache.query.is_empty() {
            "This workspace has no files."
        } else {
            "No matches."
        };

        v_flex()
            .size_full()
            .gap_2()
            .child(Input::new(&self.input))
            .child(
                v_flex()
                    .id("quick-open-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .when(is_empty, |this| {
                        this.child(
                            div()
                                .px_3()
                                .py_4()
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .child(empty_label),
                        )
                    })
                    .children(matches.into_iter().enumerate().map(|(ix, (path, rel))| {
                        let root = root.clone();
                        div()
                            .id(ix)
                            .px_3()
                            .py_2()
                            .rounded_md()
                            .cursor_pointer()
                            .hover(|style| style.bg(cx.theme().secondary))
                            .child(
                                h_flex().w_full().items_center().gap_2().child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_sm()
                                        .text_ellipsis()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_color(cx.theme().foreground)
                                        .child(rel),
                                ),
                            )
                            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                                open_as_artifact(path.clone(), &root, cx);
                                window.close_dialog(cx);
                            })
                    })),
            )
    }
}

/// Static helper that opens the Cmd/Ctrl+P quick-open dialog. Mirrors
/// [`super::SearchConversationsDialog::open`].
pub struct QuickOpenDialog;

impl QuickOpenDialog {
    pub fn open(window: &mut Window, cx: &mut App) {
        let view = cx.new(|cx| QuickOpenView::new(window, cx));
        let input = view.read(cx).input.clone();
        window.open_dialog(cx, move |dialog, _window, _cx| {
            dialog
                .title("Go to File")
                .w(px(560.))
                .h(px(440.))
                .child(view.clone())
        });
        // Type-to-filter right after Cmd/Ctrl+P (AGE-570). Deferred so the
        // dialog's own focus handling on open runs first and does not take
        // focus back from the input.
        window.defer(cx, move |window, cx| {
            input.update(cx, |input, cx| input.focus(window, cx));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_RESULTS, MatchCache};
    use std::path::PathBuf;

    fn cache() -> MatchCache {
        MatchCache::new(PathBuf::from("/ws"))
    }

    #[test]
    fn match_cache_ranks_only_when_walk_finishes_or_query_changes() {
        let mut cache = cache();
        assert!(cache.is_indexing());
        // Typing while the walk runs ranks nothing (there is nothing yet).
        cache.set_query("ma".into());
        assert_eq!(cache.ranks, 0);
        assert!(cache.matches.is_empty());

        cache.set_files(vec![
            PathBuf::from("/ws/src/main.rs"),
            PathBuf::from("/ws/README.md"),
            PathBuf::from("/ws/Cargo.toml"),
        ]);
        assert!(!cache.is_indexing());
        assert_eq!(cache.ranks, 1);
        let rels: Vec<&str> = cache.matches.iter().map(|(_, r)| r.as_str()).collect();
        assert_eq!(rels, vec!["src/main.rs"]);

        // Same text again (e.g. a cursor move): no re-rank.
        cache.set_query("ma".into());
        assert_eq!(cache.ranks, 1);

        cache.set_query(String::new());
        assert_eq!(cache.ranks, 2);
        let rels: Vec<&str> = cache.matches.iter().map(|(_, r)| r.as_str()).collect();
        assert_eq!(rels, vec!["Cargo.toml", "README.md", "src/main.rs"]);
    }

    #[test]
    fn match_cache_keeps_at_most_max_results() {
        let mut cache = cache();
        let files = (0..MAX_RESULTS + 50)
            .map(|i| PathBuf::from(format!("/ws/f{i}.txt")))
            .collect();
        cache.set_files(files);
        assert_eq!(cache.matches.len(), MAX_RESULTS);
    }
}
