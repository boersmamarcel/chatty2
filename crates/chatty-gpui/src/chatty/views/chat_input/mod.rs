//! Chat input field — the bottom composition area of the chat view.
//!
//! # What lives here
//!
//! - `ChatInputState` entity — text buffer, attachment list, selected
//!   model/provider, capabilities (image/PDF support), slash-command and
//!   skill (`@`-mention) popovers.
//! - `ChatInputEvent` — events emitted to `ChattyApp` / `ChatView`
//!   (send, model change, attachment added/removed, slash command, …).
//! - Keyboard handling, drag-and-drop, paste of images/files, autocomplete
//!   popovers, and the model picker.
//! - `PrStatusBarView` — the GitHub pull-request bar rendered directly
//!   above the composer (`pr_status_bar_view.rs`).
//!
//! # What does NOT live here
//!
//! - Message rendering / scrolling — `chat_view.rs`.
//! - Slash-command dispatch — `chatty::controllers::app_controller::slash_commands`.
//! - Capability data — looked up from `ModelsModel` (chatty-core).
//!
//! Capability propagation flows `ModelsModel -> set_capabilities() ->
//! UI button visibility -> send-time filter` (see CLAUDE.md "Model
//! Capability Architecture").

mod at_mention;
mod pr_status_bar_view;
mod render;
pub use render::render_sent_context_chips;
mod slash;

// Re-export the public surface for external callers and the unit-test
// module so the `chat_input::*` namespace is unchanged after the
// directory split.
#[cfg(test)]
pub use at_mention::{apply_at_to_input, at_menu_items_for, at_query_from};
pub use pr_status_bar_view::PrStatusBarView;
pub use slash::AgentPickerEntry;
pub use slash::SkillEntry;
#[cfg(test)]
pub use slash::slash_menu_items_for;
#[cfg(test)]
pub use slash::{SlashMenuItem, agent_menu_items, slash_menu_items, slash_menu_items_with_skills};

use gpui::*;
use gpui_component::input::InputState;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::{debug, warn};

use super::attachment_validation::validate_attachment;
use crate::chatty::services::pdf_thumbnail::render_pdf_thumbnail;
use crate::settings::models::providers_store::ProviderType;
use chatty_core::at_mention::{AtFiles, mention_blocks};
use chatty_core::services::composer_context::{
    BlockKind, ContextBlock, OpenArtifact, display_path, split_composer_context,
};
use chatty_core::services::recent_folders::FolderInfo;
use chatty_core::services::team_choices::TeamChoice;
use chatty_core::services::terminal::context::{TerminalContext, split_terminal_context};
use chatty_core::token_budget::counter::TokenCounter;
use std::collections::HashMap;
use tokio::sync::RwLock;

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

/// Events emitted by ChatInputState for entity-to-entity communication
#[derive(Clone, Debug)]
pub enum ChatInputEvent {
    Send {
        message: String,
        attachments: Vec<PathBuf>,
        /// The terminal snapshot block to attach (AGE-587).
        terminal_context: Option<String>,
        /// Dragged files and the open artifact, as `<file_context>` /
        /// `<artifact_open>` blocks, in order.
        context_blocks: Vec<String>,
    },
    ModelChanged(String),
    Stop,
    /// A slash command that should be executed immediately (no args required).
    SlashCommandSelected(String),
    WorkingDirChanged(Option<PathBuf>),
    /// The `/` picker just opened; the skill list should be rescanned so a
    /// skill added on disk since the last scan appears in it.
    SlashMenuOpened,
}

impl EventEmitter<ChatInputEvent> for ChatInputState {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelOption {
    pub id: String,
    pub name: String,
    pub provider_type: ProviderType,
}

impl ModelOption {
    pub fn new(id: String, name: String, provider_type: ProviderType) -> Self {
        Self {
            id,
            name,
            provider_type,
        }
    }
}

/// State for the chat input component
/// Cache for PDF thumbnails: maps PDF path -> thumbnail path or error
pub(super) type ThumbnailCache = Arc<RwLock<HashMap<PathBuf, Result<PathBuf, String>>>>;

pub struct ChatInputState {
    pub input: Entity<InputState>,
    attachments: Vec<PathBuf>,
    should_clear: bool,
    selected_model_id: Option<String>,
    /// While the conversation is hosted, the chip's text: the server's model
    /// (AGE-849). `Some` also means there is no local picker.
    hosted_model_label: Option<String>,
    available_models: Vec<ModelOption>,
    supports_images: bool,
    supports_pdf: bool,
    thumbnail_cache: ThumbnailCache,
    is_streaming: bool,
    /// The most recent provider round-trip's index (`ApiCallUsage::turn`)
    /// and its own token total, updated live from `StreamManagerEvent::TurnProgress`.
    turn_progress: Option<(u32, u32)>,
    /// Selection and filter state of the slash-command picker (shared with
    /// the TUI, see `chatty_core::slash_commands::SlashMenu`).
    slash_menu: chatty_core::slash_commands::SlashMenu,
    /// Scroll state for the slash-command picker so keyboard navigation can
    /// keep the selected item visible.
    slash_menu_scroll_handle: ScrollHandle,
    /// When set, the value is written into the input on the next render frame
    /// (requires Window access, deferred from the subscription closure).
    pending_slash_insert: Option<String>,
    /// Per-conversation working directory override (None = use global workspace_dir setting)
    working_dir: Option<PathBuf>,
    /// Filesystem skills loaded from the project and global skill directories
    /// directories.  Updated whenever the working directory changes.
    available_skills: Vec<SkillEntry>,
    /// The agents the `/agent ` picker offers, re-read each time it opens
    /// (AGE-761).
    available_agents: Vec<AgentPickerEntry>,
    /// Whether the last input change left the `/agent ` picker in play, so
    /// the agents are re-read only when it opens.
    agent_picker_open: bool,
    /// The text Escape dismissed the `/agent ` picker at; it stays closed
    /// until the text changes.
    agent_picker_dismissed_for: Option<String>,
    /// The `@` picker's index of the working folder, reloaded in the
    /// background each time the picker opens (AGE-2192).
    at_menu_files: AtFiles,
    /// Whether the last input change left an `@` query in play, so the
    /// index is reloaded only when the picker opens.
    at_menu_was_open: bool,
    /// The reload in flight; replacing it drops (cancels) the older one.
    at_menu_load: Option<Task<()>>,
    /// Index of the highlighted item in the `@` mention picker.
    at_menu_selected: usize,
    /// Scroll state for the `@` mention picker so keyboard navigation can keep
    /// the selected item visible.
    at_menu_scroll_handle: ScrollHandle,
    /// Last `@` query seen when `at_menu_selected` was reset (change detection).
    last_at_query: Option<String>,
    /// When set, this text is written into the input on the next render frame.
    pending_at_insert: Option<String>,
    /// When set, this text is written into the input on the next render frame,
    /// restoring a message whose turn was dropped and rolled back
    /// (`TurnOutcome::DroppedAndRolledBack`) so the user doesn't lose what
    /// they typed (AGE-243).
    pending_restore_text: Option<String>,
    /// The terminal snapshot the next message carries, shown as a chip
    /// (AGE-587). Kept current by the chat view while the dock is open.
    terminal_context: Option<TerminalContext>,
    /// The block last removed with × or sent: not offered again until the
    /// terminal shows something else.
    terminal_context_done: Option<String>,
    /// Files and folders dragged in from the file tree, read when the
    /// message is sent.
    context_paths: Vec<PathBuf>,
    /// What the artifact viewer shows, kept current by the chat view.
    open_artifact: Option<OpenArtifact>,
    /// The open artifact × was pressed on: left out until the viewer shows
    /// something else.
    open_artifact_dismissed: Option<OpenArtifact>,
    /// The team picked in the Team chip; a message is sent to its leader
    /// (AGE-2359). `None`: one agent, as before.
    selected_team: Option<TeamChoice>,
    /// The teams the Team chip lists, read when the composer first draws and
    /// again when the working folder changes.
    team_choices: Vec<TeamChoice>,
    /// The folders the Project chip lists: recent ones, each with its branch.
    recent_folders: Vec<FolderInfo>,
    /// The branch of the folder this chat works in, for the chip's label.
    folder_branch: Option<String>,
    /// The chip lists need reading again.
    choices_stale: bool,
    /// The folder the lists were last read for: the global one may load
    /// after the first frame.
    choices_dir: Option<PathBuf>,
}

/// What the text sent from the composer is, with `team` picked: a message to
/// the team's leader, as `/agent <leader> <prompt>`. A slash command, or
/// nothing, goes as typed.
pub fn message_for_team(team: Option<&TeamChoice>, message: &str) -> String {
    match team {
        Some(team) if !message.trim().is_empty() && !message.trim_start().starts_with('/') => {
            team.command_for(message)
        }
        _ => message.to_string(),
    }
}

impl ChatInputState {
    pub fn new(input: Entity<InputState>) -> Self {
        Self {
            input,
            attachments: Vec::new(),
            should_clear: false,
            selected_model_id: None,
            hosted_model_label: None,
            thumbnail_cache: Arc::new(RwLock::new(HashMap::new())),
            available_models: Vec::new(),
            supports_images: false,
            supports_pdf: false,
            is_streaming: false,
            turn_progress: None,
            slash_menu: chatty_core::slash_commands::SlashMenu::new(
                chatty_core::slash_commands::MenuWrap::Wrap,
            ),
            slash_menu_scroll_handle: ScrollHandle::new(),
            pending_slash_insert: None,
            working_dir: None,
            available_skills: Vec::new(),
            available_agents: Vec::new(),
            agent_picker_open: false,
            agent_picker_dismissed_for: None,
            at_menu_files: AtFiles::default(),
            at_menu_was_open: false,
            at_menu_load: None,
            at_menu_selected: 0,
            at_menu_scroll_handle: ScrollHandle::new(),
            last_at_query: None,
            pending_at_insert: None,
            pending_restore_text: None,
            terminal_context: None,
            terminal_context_done: None,
            context_paths: Vec::new(),
            open_artifact: None,
            open_artifact_dismissed: None,
            selected_team: None,
            team_choices: Vec::new(),
            recent_folders: Vec::new(),
            folder_branch: None,
            choices_stale: true,
            choices_dir: None,
        }
    }

    /// The team the next message goes to, if one is picked.
    pub fn selected_team(&self) -> Option<&TeamChoice> {
        self.selected_team.as_ref()
    }

    /// Pick a team (or `None` for one agent) from the Team chip or a tile on
    /// the start screen.
    pub fn select_team(&mut self, team: Option<TeamChoice>, cx: &mut Context<Self>) {
        // A roster declared in Settings must serve the team's agents.
        if let Some(team) = &team {
            crate::settings::controllers::teams_controller::serve_team(team, cx);
        }
        self.selected_team = team;
        cx.notify();
    }

    /// The teams the Team chip lists.
    pub fn team_choices(&self) -> &[TeamChoice] {
        &self.team_choices
    }

    /// The folders the Project chip lists, the current one first.
    pub fn recent_folders(&self) -> &[FolderInfo] {
        &self.recent_folders
    }

    /// The branch of the folder this chat works in.
    pub fn folder_branch(&self) -> Option<&str> {
        self.folder_branch.as_deref()
    }

    /// Whether the lists should be read again for `current`.
    pub(super) fn choices_outdated(&self, current: Option<&Path>) -> bool {
        self.choices_stale || self.choices_dir.as_deref() != current
    }

    /// Read the teams, the recent folders and the current folder's branch.
    /// `current` is the folder this chat works in (its own, else the global
    /// one). Called when the composer first draws and when the folder
    /// changes, not on every frame.
    pub fn refresh_choices(&mut self, current: Option<&Path>) {
        let data_dir = dirs::data_dir();
        self.team_choices =
            chatty_core::services::team_choices::team_choices(current, data_dir.as_deref());
        let mut folders: Vec<PathBuf> = Vec::new();
        if let Some(current) = current {
            folders.push(current.to_path_buf());
        }
        if let Some(data_dir) = data_dir.as_deref() {
            for path in chatty_core::services::recent_folders::load_recent(data_dir) {
                if !folders.contains(&path) {
                    folders.push(path);
                }
            }
        }
        self.recent_folders = folders
            .iter()
            .map(|path| chatty_core::services::recent_folders::folder_info(path))
            .collect();
        self.folder_branch = self
            .recent_folders
            .first()
            .zip(current)
            .filter(|(first, current)| first.path == *current)
            .and_then(|(first, _)| first.branch.clone());
        self.choices_stale = false;
        self.choices_dir = current.map(Path::to_path_buf);
    }

    /// Files and folders dropped on the composer from the file tree. An
    /// image or PDF the model can take becomes an attachment; anything else
    /// goes in as its text (a folder as its listing).
    pub fn add_context_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        for path in paths {
            let ext = path
                .extension()
                .map(|ext| ext.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            let attachable = validate_attachment(&path).is_ok()
                && if ext == super::attachment_validation::PDF_EXTENSION {
                    self.supports_pdf
                } else {
                    // Send filters everything but a PDF as an image.
                    self.supports_images
                };
            if attachable {
                self.add_attachments(vec![path], cx);
            } else if !self.context_paths.contains(&path) {
                self.context_paths.push(path);
            }
        }
        cx.notify();
    }

    pub fn context_paths(&self) -> &[PathBuf] {
        &self.context_paths
    }

    /// × on a dragged file's chip.
    pub fn remove_context_path(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.context_paths.len() {
            self.context_paths.remove(index);
            cx.notify();
        }
    }

    /// What the viewer shows now (`None` when it is closed).
    pub fn set_open_artifact(&mut self, open: Option<OpenArtifact>, cx: &mut Context<Self>) {
        if open != self.open_artifact {
            if open != self.open_artifact_dismissed {
                self.open_artifact_dismissed = None;
            }
            self.open_artifact = open;
            cx.notify();
        }
    }

    /// The open artifact the next message refers to, unless dismissed.
    pub fn open_artifact(&self) -> Option<&OpenArtifact> {
        self.open_artifact
            .as_ref()
            .filter(|open| self.open_artifact_dismissed.as_ref() != Some(*open))
    }

    /// × on the "Viewing" chip: leave it out until the viewer shows
    /// something else.
    pub fn dismiss_open_artifact(&mut self, cx: &mut Context<Self>) {
        self.open_artifact_dismissed = self.open_artifact.clone();
        cx.notify();
    }

    /// The workspace dragged paths are shown relative to.
    pub fn context_root(&self, cx: &App) -> Option<PathBuf> {
        self.working_dir.clone().or_else(|| {
            cx.try_global::<crate::settings::models::execution_settings::ExecutionSettingsModel>()
                .and_then(|s| s.workspace_dir.clone())
                .map(PathBuf::from)
        })
    }

    /// The dragged files' blocks (read now), those of the small text files
    /// `message` `@`-mentions (AGE-2192), and the open artifact's.
    fn take_context_blocks(&mut self, message: &str, cx: &App) -> Vec<String> {
        let root = self.context_root(cx);
        let counter = TokenCounter::for_model("");
        let dragged = std::mem::take(&mut self.context_paths);
        let mut blocks: Vec<String> = dragged
            .iter()
            .map(|path| {
                let shown = display_path(path, root.as_deref());
                ContextBlock::for_path(path, &shown, &counter).block
            })
            .collect();
        // The folder the picker offered, so a chosen path resolves.
        if let Some(mention_root) = root.or_else(|| std::env::current_dir().ok()) {
            blocks.extend(
                mention_blocks(message, &mention_root, &dragged)
                    .into_iter()
                    .map(|block| block.block),
            );
        }
        if let Some(open) = self.open_artifact() {
            blocks.push(ContextBlock::for_open(open).block);
        }
        blocks
    }

    /// The snapshot the next message would carry (AGE-587), `None` when the
    /// dock shows nothing the agent may read or nothing changed.
    pub fn set_terminal_context(
        &mut self,
        context: Option<TerminalContext>,
        cx: &mut Context<Self>,
    ) {
        let context =
            context.filter(|c| self.terminal_context_done.as_deref() != Some(c.block.as_str()));
        if context != self.terminal_context {
            self.terminal_context = context;
            cx.notify();
        }
    }

    pub fn terminal_context(&self) -> Option<&TerminalContext> {
        self.terminal_context.as_ref()
    }

    /// × on the chip: this message goes without the snapshot.
    pub fn remove_terminal_context(&mut self, cx: &mut Context<Self>) {
        if let Some(context) = self.terminal_context.take() {
            self.terminal_context_done = Some(context.block);
            cx.notify();
        }
    }

    /// Replace the cached list of filesystem skills and notify GPUI to re-render.
    pub fn set_available_skills(&mut self, skills: Vec<SkillEntry>, cx: &mut Context<Self>) {
        self.available_skills = skills;
        cx.notify();
    }

    /// Return the currently loaded skills (used for rendering the menu).
    pub fn available_skills(&self) -> &[SkillEntry] {
        &self.available_skills
    }

    /// Set available models for selection and notify so the picker re-renders.
    ///
    /// If the current selection is missing from the new list (or was unset),
    /// falls back to `default_id` then the first model.
    pub fn set_available_models(
        &mut self,
        models: Vec<ModelOption>,
        default_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.selected_model_id =
            resolve_selected_model_id(self.selected_model_id.as_deref(), &models, default_id);
        self.available_models = models;
        cx.notify();
    }

    /// Get the available models list
    pub fn available_models(&self) -> &[ModelOption] {
        &self.available_models
    }

    /// Set the selected model ID
    pub fn set_selected_model_id(&mut self, model_id: String) {
        self.selected_model_id = Some(model_id);
    }

    /// Set model capabilities for the currently selected model
    pub fn set_capabilities(&mut self, supports_images: bool, supports_pdf: bool) {
        self.supports_images = supports_images;
        self.supports_pdf = supports_pdf;
    }

    /// Set streaming state
    pub fn set_streaming(&mut self, streaming: bool, cx: &mut Context<Self>) {
        self.is_streaming = streaming;
        self.turn_progress = None;
        cx.notify();
    }

    /// Check if currently streaming
    pub fn is_streaming(&self) -> bool {
        self.is_streaming
    }

    /// Record one provider round-trip of the active response (AGE: live run
    /// indicator). `turn` and `tokens` come straight off `ApiCallUsage`, so
    /// they need no further lookup at render time.
    pub fn record_turn_progress(&mut self, turn: u32, tokens: u32, cx: &mut Context<Self>) {
        self.turn_progress = Some((turn, tokens));
        cx.notify();
    }

    /// The active response's turn count and this turn's own token total,
    /// when at least one provider round-trip has completed.
    pub fn turn_progress(&self) -> Option<(u32, u32)> {
        self.turn_progress
    }

    /// Get the per-conversation working directory override currently shown in the input UI
    pub fn working_dir(&self) -> Option<&PathBuf> {
        self.working_dir.as_ref()
    }

    /// Set the per-conversation working directory override and emit event
    pub fn set_working_dir(&mut self, dir: Option<PathBuf>, cx: &mut Context<Self>) {
        self.working_dir = dir.clone();
        self.choices_stale = true;
        if let (Some(dir), Some(data_dir)) = (dir.as_deref(), dirs::data_dir()) {
            let _ = chatty_core::services::recent_folders::note_recent(&data_dir, dir);
        }
        // Invalidate the cached file list so it is reloaded from the new dir.
        self.at_menu_files = AtFiles::default();
        self.at_menu_load = None;
        self.at_menu_was_open = false;
        cx.emit(ChatInputEvent::WorkingDirChanged(dir));
        cx.notify();
    }

    /// Set the working directory without emitting an event (for restoring state on conversation load)
    pub fn set_working_dir_silent(&mut self, dir: Option<PathBuf>) {
        self.working_dir = dir;
        self.choices_stale = true;
    }

    /// Add file attachments with validation
    pub fn add_attachments(&mut self, paths: Vec<PathBuf>, _cx: &mut Context<Self>) {
        for path in paths {
            if self.attachments.contains(&path) {
                warn!(?path, "File already attached");
                continue;
            }

            match validate_attachment(&path) {
                Ok(()) => {
                    // Start thumbnail generation for PDFs immediately in background
                    if path
                        .extension()
                        .map(|ext| {
                            ext.to_string_lossy().to_lowercase()
                                == super::attachment_validation::PDF_EXTENSION
                        })
                        .unwrap_or(false)
                    {
                        self.start_thumbnail_generation_for_pdf(path.clone());
                    }
                    self.attachments.push(path);
                }
                Err(err) => {
                    warn!(?path, ?err, "File validation failed");
                }
            }
        }
    }

    /// Remove attachment by index
    pub fn remove_attachment(&mut self, index: usize) {
        if index < self.attachments.len() {
            self.attachments.remove(index);
        }
    }

    /// Get current attachments
    pub fn get_attachments(&self) -> &[PathBuf] {
        &self.attachments
    }

    /// Clear all attachments
    pub fn clear_attachments(&mut self) {
        self.attachments.clear();
    }

    /// Start background thumbnail generation for a PDF (called when attachment is added)
    fn start_thumbnail_generation_for_pdf(&self, pdf_path: PathBuf) {
        let cache = self.thumbnail_cache.clone();

        // Check if already cached or in progress
        if let Ok(guard) = cache.try_read()
            && guard.contains_key(&pdf_path)
        {
            return; // Already generating or cached
        }

        // Mark as in-progress immediately to prevent duplicate work
        if let Ok(mut cache_write) = cache.try_write() {
            cache_write
                .entry(pdf_path.clone())
                .or_insert_with(|| Err("Generating...".to_string()));
        }

        // Spawn background task on the tokio runtime
        let cache_for_task = cache.clone();
        let pdf_path_for_result = pdf_path.clone();
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                render_pdf_thumbnail(&pdf_path)
                    .map_err(|e| format!("Failed to generate thumbnail: {}", e))
            })
            .await;

            let thumbnail_result = match result {
                Ok(res) => res,
                Err(e) => Err(format!("Task error: {}", e)),
            };

            // Update cache with result
            if let Ok(mut cache_write) = cache_for_task.try_write() {
                cache_write.insert(pdf_path_for_result, thumbnail_result);
            }

            // Note: UI will be updated on next render when attachments are displayed
        });
    }

    /// Send the current message
    pub fn send_message(&mut self, cx: &mut Context<Self>) {
        let message = self.input.read(cx).text().to_string();
        let attachments = self.attachments.clone();

        debug!(message = %message, attachment_count = attachments.len(), "send_message called");

        if message.trim().is_empty() && attachments.is_empty() && self.context_paths.is_empty() {
            warn!("Message is empty and no attachments, not sending");
            return;
        }

        let terminal_context = self.terminal_context.take().map(|context| context.block);
        if terminal_context.is_some() {
            self.terminal_context_done = terminal_context.clone();
        }

        let context_blocks = self.take_context_blocks(&message, cx);

        // A picked team gets the message: its leader runs it (AGE-2359).
        let message = message_for_team(self.selected_team.as_ref(), &message);
        if let (Some(dir), Some(data_dir)) = (self.working_dir.as_deref(), dirs::data_dir()) {
            let _ = chatty_core::services::recent_folders::note_recent(&data_dir, dir);
        }

        debug!("Emitting ChatInputEvent::Send");
        cx.emit(ChatInputEvent::Send {
            message: message.clone(),
            attachments: attachments.clone(),
            terminal_context,
            context_blocks,
        });

        self.should_clear = true;
        self.clear_attachments();
        debug!("Marked input for clearing");
    }

    /// Stop the current stream
    pub fn stop_stream(&mut self, cx: &mut Context<Self>) {
        debug!("stop_stream called, emitting ChatInputEvent::Stop");
        cx.emit(ChatInputEvent::Stop);
    }

    /// Mark the input for clearing on next render (without sending)
    pub fn mark_for_clear(&mut self) {
        self.should_clear = true;
    }

    /// Restore `text` into the composer on the next render frame. Used when
    /// `Conversation::finalize_turn` rolled back the pending user message
    /// (`TurnOutcome::DroppedAndRolledBack`) so the user doesn't lose what
    /// they typed (AGE-243).
    pub fn restore_draft_text(&mut self, text: String, cx: &App) {
        // The terminal snapshot the message carried is not the user's text.
        // Its snapshot was rolled back with it: offer it again.
        let text = split_terminal_context(&text).0;
        // Dragged files come back as chips (AGE-2169); the open artifact's
        // reference is rebuilt from the viewer anyway.
        let (text, blocks) = split_composer_context(text);
        let root = self.context_root(cx);
        for block in blocks {
            if block.kind == BlockKind::Open {
                continue;
            }
            let path = PathBuf::from(&block.target);
            let path = match &root {
                Some(root) if path.is_relative() => root.join(path),
                _ => path,
            };
            if path.exists() && !self.context_paths.contains(&path) {
                self.context_paths.push(path);
            }
        }
        self.terminal_context_done = None;
        self.pending_restore_text = Some(text.to_string());
    }

    /// Clear the input if needed
    pub fn clear_if_needed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.should_clear {
            self.input.update(cx, |input, cx| {
                input.set_value("", window, cx);
            });
            self.should_clear = false;
        }
        // Apply a pending slash-command text insert (for commands that need arguments).
        // Use set_value("") + insert(text) instead of set_value(text) so that the
        // cursor lands at the END of the inserted text (set_value resets to offset 0
        // in multi-line/auto_grow mode).
        if let Some(text) = self.pending_slash_insert.take() {
            self.input.update(cx, |input, cx| {
                input.set_value("", window, cx); // clear → cursor at offset 0
                input.insert(&text, window, cx); // insert and move cursor to end
            });
        }
        // Apply a pending @ mention insert.
        if let Some(text) = self.pending_at_insert.take() {
            self.input.update(cx, |input, cx| {
                input.set_value("", window, cx);
                input.insert(&text, window, cx);
            });
        }
        // Apply a pending rolled-back-turn restore (AGE-243).
        if let Some(text) = self.pending_restore_text.take() {
            self.input.update(cx, |input, cx| {
                input.set_value("", window, cx);
                input.insert(&text, window, cx);
            });
        }
    }

    /// Follow the displayed conversation's placement: one whose turns run in
    /// the cloud shows the server's model and offers no local picker
    /// (AGE-849).
    pub fn set_conversation_sync(
        &mut self,
        sync: &chatty_core::models::conversation::ConversationSync,
    ) {
        self.hosted_model_label = sync.cloud_model_label();
    }

    /// Whether the composer offers the local model picker.
    pub fn local_model_picker_offered(&self) -> bool {
        self.hosted_model_label.is_none()
    }

    /// Get the selected model ID
    pub fn selected_model_id(&self) -> Option<&String> {
        self.selected_model_id.as_ref()
    }

    /// Get display name for selected model
    pub fn get_selected_model_display_name(&self) -> String {
        if let Some(label) = &self.hosted_model_label {
            return label.clone();
        }
        self.selected_model()
            .map(|model| format!("{} · {}", model.name, model.provider_type.display_name()))
            .unwrap_or_else(|| {
                if self.available_models.is_empty() {
                    "No models".to_string()
                } else {
                    "Select Model".to_string()
                }
            })
    }

    /// Model label for the composer button, capped so a long provider-prefixed
    /// name cannot push Send out of the row (AGE-184). The full name stays
    /// available in the button's tooltip.
    pub fn selected_model_button_label(&self) -> String {
        chatty_core::presentation::tool_verb::truncate(
            &self.get_selected_model_display_name(),
            MODEL_LABEL_MAX_CHARS,
        )
    }

    pub fn selected_model(&self) -> Option<&ModelOption> {
        self.selected_model_id
            .as_ref()
            .and_then(|id| self.available_models.iter().find(|model| model.id == *id))
    }
}

/// Longest model label the composer renders before eliding. Chosen so the
/// bottom row still fits Send at roughly half window width.
pub(crate) const MODEL_LABEL_MAX_CHARS: usize = 28;

/// Pick a model id after the available list changes.
///
/// Empty list clears the selection. A still-present selection is kept.
/// Otherwise fall back to `default_id` (if it is in the list) or the first model.
pub(crate) fn resolve_selected_model_id(
    current: Option<&str>,
    models: &[ModelOption],
    default_id: Option<String>,
) -> Option<String> {
    if models.is_empty() {
        return None;
    }
    if let Some(id) = current
        && models.iter().any(|model| model.id == id)
    {
        return Some(id.to_string());
    }
    default_id
        .filter(|id| models.iter().any(|model| model.id == *id))
        .or_else(|| models.first().map(|model| model.id.clone()))
}

/// Chat input component for rendering
#[derive(IntoElement)]
pub struct ChatInput {
    state: Entity<ChatInputState>,
}

impl ChatInput {
    pub fn new(state: Entity<ChatInputState>) -> Self {
        Self { state }
    }
}

#[cfg(test)]
#[path = "../chat_input_test.rs"]
mod tests;
