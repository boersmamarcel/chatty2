//! Artifact panel: auto-opening and showing PDFs, charts, images, browser, tables and the session review.

use super::*;

impl ChatView {
    fn ensure_artifact_close_wired(&mut self, cx: &mut Context<Self>) {
        if self.artifact_close_wired {
            return;
        }
        self.artifact_close_wired = true;
        cx.subscribe(
            &self.artifact_view,
            |this, _, event: &ArtifactViewEvent, cx| {
                match event {
                    ArtifactViewEvent::Closed => this.artifact_dismissed = true,
                    ArtifactViewEvent::BrowserControlChanged { taken, url } => {
                        this.record_browser_control_change(*taken, url, cx);
                    }
                    ArtifactViewEvent::PresentationChanged => {}
                }
                cx.notify();
            },
        )
        .detach();
    }

    /// Latest PDF produced by a tool (Typst / write…pdf). Used to auto-dock
    /// the artifact panel — non-PDF produced files stay click-to-open only.
    pub(super) fn last_pdf_artifact(&self, cx: &App) -> Option<(PathBuf, String)> {
        for msg in self.messages.iter().rev() {
            let Some(trace) = message_trace(msg, cx) else {
                continue;
            };
            for item in trace.items.iter().rev() {
                let crate::chatty::views::message_types::TraceItem::ToolCall(tool) = item else {
                    continue;
                };
                if !matches!(
                    tool.state,
                    chatty_core::models::message_types::ToolCallState::Success
                ) || !is_pdf_artifact_tool(&tool.tool_name, &tool.input, tool.output.as_deref())
                {
                    continue;
                }
                let Some(path) = tool
                    .output
                    .as_deref()
                    .and_then(tool_file_path)
                    .or_else(|| tool_file_path(&tool.input))
                else {
                    continue;
                };
                if !is_pdf_path(&path) || !produced_path_is_openable(&path) {
                    continue;
                }
                return Some((path.clone(), read_artifact_source(&path)));
            }
        }
        None
    }

    pub(super) fn maybe_open_pdf_artifact(&mut self, cx: &mut Context<Self>) {
        self.ensure_artifact_close_wired(cx);
        if self.artifact_dismissed {
            return;
        }
        if self.artifact_view.read(cx).mode != ArtifactMode::Closed {
            return;
        }
        let Some((path, source)) = self.last_pdf_artifact(cx) else {
            return;
        };
        self.show_artifact(path, source, None, false, cx);
    }

    fn last_chart_spec(
        &self,
        cx: &App,
    ) -> Option<(String, chatty_core::tools::chart_tool::ChartSpec)> {
        for msg in self.messages.iter().rev() {
            if msg.is_streaming {
                continue;
            }
            let Some(trace) = message_trace(msg, cx) else {
                continue;
            };
            for item in trace.items.iter().rev() {
                let crate::chatty::views::message_types::TraceItem::ToolCall(tool) = item else {
                    continue;
                };
                if let Some(spec) = extract_chart_spec(tool) {
                    return Some((tool.id.clone(), spec));
                }
            }
        }
        None
    }

    pub(super) fn maybe_open_chart_artifact(&mut self, cx: &mut Context<Self>) {
        self.ensure_artifact_close_wired(cx);
        if let Some((tool_id, spec)) = self.last_chart_spec(cx) {
            self.try_auto_open_chart(&tool_id, spec, cx);
            return;
        }
        let Some((tool_id, path)) = self.last_attachment_image(cx) else {
            return;
        };
        self.try_auto_open_image_artifact(&tool_id, path, cx);
    }

    /// Latest Lane A browser tool call, streaming or not — unlike the chart
    /// and PDF triggers, this must fire while the call is still `Running`:
    /// the whole point of the screencast (AGE-155) is watching the agent
    /// drive the page live, not waiting for the turn to finish.
    fn last_browser_tool_call(&self, cx: &App) -> Option<String> {
        for msg in self.messages.iter().rev() {
            let Some(trace) = message_trace(msg, cx) else {
                continue;
            };
            for item in trace.items.iter().rev() {
                let crate::chatty::views::message_types::TraceItem::ToolCall(tool) = item else {
                    continue;
                };
                if is_lane_a_browser_tool(&tool.tool_name) {
                    return Some(tool.id.clone());
                }
            }
        }
        None
    }

    pub(super) fn maybe_open_browser_artifact(&mut self, cx: &mut Context<Self>) {
        self.ensure_artifact_close_wired(cx);
        // Deliberately not gated on `artifact_dismissed`, unlike the other
        // artifact kinds: this is a live session the human-takeover feature
        // (AGE-156) depends on being reachable, not a one-shot file preview.
        // Closing the panel hides it for now; the next browser tool call
        // (a fresh `tool_id`, deduped below) brings it back rather than
        // leaving the take-control lock permanently unreachable.
        let Some(tool_id) = self.last_browser_tool_call(cx) else {
            return;
        };
        if self.last_auto_opened_browser_tool_id.as_deref() == Some(tool_id.as_str()) {
            return;
        }
        let Some(conversation_id) = self.conversation_id.clone() else {
            return;
        };
        let Some(manager) = chatty_browser::browser::registry::for_conversation(&conversation_id)
        else {
            return;
        };
        self.last_auto_opened_browser_tool_id = Some(tool_id);
        self.artifact_dismissed = false;
        self.artifact_view.update(cx, |view, cx| {
            view.open_browser(manager, cx);
        });
        cx.notify();
    }

    fn last_attachment_image(&self, cx: &App) -> Option<(String, PathBuf)> {
        for msg in self.messages.iter().rev() {
            if msg.is_streaming {
                continue;
            }
            let Some(trace) = message_trace(msg, cx) else {
                continue;
            };
            for item in trace.items.iter().rev() {
                let crate::chatty::views::message_types::TraceItem::ToolCall(tool) = item else {
                    continue;
                };
                if let Some(path) = attachment_image_path(tool) {
                    return Some((tool.id.clone(), path));
                }
            }
        }
        None
    }

    pub(super) fn try_auto_open_chart(
        &mut self,
        tool_id: &str,
        spec: chatty_core::tools::chart_tool::ChartSpec,
        cx: &mut Context<Self>,
    ) {
        if self.last_auto_opened_chart_id.as_deref() == Some(tool_id) {
            return;
        }
        self.last_auto_opened_chart_id = Some(tool_id.to_string());
        self.show_chart(spec, cx);
    }

    pub(super) fn try_auto_open_image_artifact(
        &mut self,
        tool_id: &str,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        if self.last_auto_opened_chart_id.as_deref() == Some(tool_id) {
            return;
        }
        self.last_auto_opened_chart_id = Some(tool_id.to_string());
        self.show_artifact(path, String::new(), None, false, cx);
    }

    fn show_chart(
        &mut self,
        spec: chatty_core::tools::chart_tool::ChartSpec,
        cx: &mut Context<Self>,
    ) {
        self.ensure_artifact_close_wired(cx);
        self.artifact_dismissed = false;
        self.artifact_view.update(cx, |view, cx| {
            view.open_chart(spec, cx);
        });
        cx.notify();
    }

    fn last_query_table_preview(
        &self,
        cx: &App,
    ) -> Option<(String, chatty_tools_docs::data_query_tool::TablePreview)> {
        for msg in self.messages.iter().rev() {
            if msg.is_streaming {
                continue;
            }
            let Some(trace) = message_trace(msg, cx) else {
                continue;
            };
            for item in trace.items.iter().rev() {
                let crate::chatty::views::message_types::TraceItem::ToolCall(tool) = item else {
                    continue;
                };
                if tool.tool_name != "query_data" {
                    continue;
                }
                if !matches!(
                    tool.state,
                    chatty_core::models::message_types::ToolCallState::Success
                ) {
                    continue;
                }
                if let Some(preview) = extract_table_preview(tool) {
                    return Some((tool.id.clone(), preview));
                }
            }
        }
        None
    }

    pub(super) fn maybe_open_query_table(&mut self, cx: &mut Context<Self>) {
        self.ensure_artifact_close_wired(cx);
        let Some((tool_id, preview)) = self.last_query_table_preview(cx) else {
            return;
        };
        self.try_auto_open_query_table(&tool_id, preview, cx);
    }

    pub(super) fn try_auto_open_query_table(
        &mut self,
        tool_id: &str,
        preview: chatty_tools_docs::data_query_tool::TablePreview,
        cx: &mut Context<Self>,
    ) {
        if self.last_auto_opened_table_id.as_deref() == Some(tool_id) {
            return;
        }
        self.last_auto_opened_table_id = Some(tool_id.to_string());
        self.show_table(preview, cx);
    }

    /// Open a tool-produced document artifact (PDF, chart, table, …).
    ///
    /// `user_initiated` is true only for an explicit click on the artifact
    /// card / "Open in split" (`on_open` below) — never for the two
    /// auto-open paths (`maybe_open_pdf_artifact`,
    /// `try_auto_open_image_artifact`), which must keep leaving an
    /// already-`Full` panel alone when the same artifact reappears on its
    /// own. Only a user-initiated reopen of the artifact already shown
    /// `Full` docks the panel, so "Open in split" is never a no-op (AGE-487).
    pub(super) fn show_artifact(
        &mut self,
        path: PathBuf,
        source: String,
        old: Option<String>,
        user_initiated: bool,
        cx: &mut Context<Self>,
    ) {
        self.ensure_artifact_close_wired(cx);
        self.artifact_dismissed = false;
        // The workspace a tool actually wrote into is the per-conversation
        // working-dir override (set via the folder picker / `/dir`), not the
        // single app-wide execution-settings workspace — that setting can be
        // unset, or point at a different conversation's directory, while the
        // artifact's path is still relative to where the tool call ran
        // (AGE-487). Falls back to the global setting the same way
        // `render.rs`'s `effective_working_dir` and `sync_pr_status` do.
        let per_chat_working_dir = self.chat_input_state.read(cx).working_dir().cloned();
        let global_workspace_dir = cx
            .try_global::<ExecutionSettingsModel>()
            .and_then(|s| s.workspace_dir.clone())
            .map(PathBuf::from);
        let workspace = effective_artifact_workspace(per_chat_working_dir, global_workspace_dir);
        let resolved =
            crate::chatty::views::transcript::resolve_artifact_path(&path, workspace.as_deref());
        // `resolve_artifact_path` hands back the original path when it finds
        // the file nowhere, and the PDF viewer then asks pdfium to open it
        // relative to the process CWD — which is how a compile that never wrote
        // its file surfaced as "No such file or directory" in the panel.
        if !resolved.exists() {
            warn!(
                path = %path.display(),
                resolved = %resolved.display(),
                "Refusing to open an artifact that is not on disk"
            );
            return;
        }
        // Relative tool paths often yield an empty source; re-read after resolve.
        let source = {
            let from_disk = crate::chatty::views::transcript::read_artifact_source(&resolved);
            if from_disk.is_empty() {
                source
            } else {
                from_disk
            }
        };
        let workspace_root = workspace.map(|w| w.to_string_lossy().into_owned());
        self.artifact_view.update(cx, |view, cx| {
            let reopening_full = should_dock_on_reopen(
                user_initiated,
                view.mode == ArtifactMode::Full,
                view.path.as_ref() == Some(&resolved),
            );
            view.open(resolved, source, old, workspace_root, cx);
            if reopening_full {
                view.set_mode(ArtifactMode::Docked, cx);
            }
        });
        cx.notify();
    }

    pub(super) fn show_table(
        &mut self,
        preview: chatty_tools_docs::data_query_tool::TablePreview,
        cx: &mut Context<Self>,
    ) {
        self.ensure_artifact_close_wired(cx);
        self.artifact_dismissed = false;
        self.artifact_view.update(cx, |view, cx| {
            view.open_table(preview, cx);
        });
        cx.notify();
    }

    pub(super) fn session_file_changes(&self, cx: &App) -> Vec<FileChange> {
        let mut collected = Vec::new();
        for msg in &self.messages {
            let live = msg.live_trace.as_ref();
            let stored = msg
                .system_trace_view
                .as_ref()
                .map(|view| view.read(cx).get_trace());
            let trace = live.or(stored);
            if let Some(trace) = trace {
                for item in &trace.items {
                    if let crate::chatty::views::message_types::TraceItem::ToolCall(tool) = item
                        && let Some(change) = file_change_from_tool(tool)
                    {
                        collected.push(change);
                    }
                }
            }
        }
        merge_file_changes(collected)
    }

    pub(super) fn open_session_review(&mut self, focus: Option<PathBuf>, cx: &mut Context<Self>) {
        let workspace = cx
            .try_global::<ExecutionSettingsModel>()
            .and_then(|s| s.workspace_dir.clone());
        let workspace_path = workspace.as_ref().map(PathBuf::from);
        let focus_resolved = focus.map(|p| resolve_artifact_path(&p, workspace_path.as_deref()));
        let changes = self.session_file_changes(cx);
        let files: Vec<_> = changes
            .into_iter()
            .map(|change| {
                let resolved = resolve_artifact_path(&change.path, workspace_path.as_deref());
                let new = if change.new.is_empty() {
                    read_artifact_source(&resolved)
                } else {
                    change.new
                };
                let old = if change.old.is_empty() {
                    None
                } else {
                    Some(change.old)
                };
                (resolved, new, old)
            })
            .collect();
        if files.is_empty() {
            return;
        }
        self.ensure_artifact_close_wired(cx);
        self.artifact_dismissed = false;
        self.artifact_view.update(cx, |view, cx| {
            view.open_review(files, workspace, focus_resolved, cx);
        });
        cx.notify();
    }

    /// Tell the composer what the artifact panel shows, so the next message
    /// names it (a message about "this" then says which artifact it means).
    pub fn sync_open_artifact(&mut self, cx: &mut Context<Self>) {
        use crate::chatty::views::transcript::Showing;
        use chatty_core::services::composer_context::{OpenArtifact, display_path};

        let showing = self.artifact_view.read(cx).showing();
        let root = self.chat_input_state.read(cx).context_root(cx);
        let open = showing.map(|showing| match showing {
            Showing::File(path) => OpenArtifact::File {
                path: display_path(&path, root.as_deref()),
            },
            Showing::Browser(url) => OpenArtifact::Browser { url },
            Showing::Review => OpenArtifact::Review,
        });
        self.chat_input_state
            .update(cx, |state, cx| state.set_open_artifact(open, cx));
    }

    /// Unfold/fold the artifact panel — mirrors the sidebar's own
    /// fold/unfold toggle. Reveals whatever was last open; folding it away
    /// again stays available from the panel's own close button and Escape.
    pub fn toggle_artifact_panel(&mut self, cx: &mut Context<Self>) {
        self.artifact_view.update(cx, |view, cx| {
            let next = if view.mode == ArtifactMode::Closed {
                ArtifactMode::Docked
            } else {
                ArtifactMode::Closed
            };
            view.set_mode(next, cx);
        });
    }

    /// Manually start a browser session in the artifact panel — independent
    /// of any agent tool call, from the unfold button's "Browser" menu item.
    /// Reuses the conversation's existing session if the agent already
    /// built one this turn, rather than starting a second, disconnected one.
    pub fn open_manual_browser(&mut self, cx: &mut Context<Self>) {
        let Some(conv_id) = self.conversation_id.clone() else {
            return;
        };
        let manager =
            chatty_browser::browser::registry::for_conversation(&conv_id).unwrap_or_else(|| {
                let settings = cx.try_global::<ExecutionSettingsModel>();
                let workspace = settings
                    .and_then(|s| s.workspace_dir.clone())
                    .map(std::path::PathBuf::from);
                let internet_access = settings.map(|s| s.fetch_enabled).unwrap_or(true);
                let allow_private_network_access = settings
                    .map(|s| s.allow_private_network_access)
                    .unwrap_or(false);
                let manager = std::sync::Arc::new(if internet_access {
                    chatty_browser::browser::BrowserManager::open_web(
                        workspace,
                        allow_private_network_access,
                    )
                } else {
                    chatty_browser::browser::BrowserManager::lane_a(workspace)
                });
                chatty_browser::browser::registry::register(conv_id.clone(), manager.clone());
                manager
            });
        self.artifact_dismissed = false;
        self.ensure_artifact_close_wired(cx);
        self.artifact_view.update(cx, |view, cx| {
            view.open_browser(manager, cx);
        });
    }
}
