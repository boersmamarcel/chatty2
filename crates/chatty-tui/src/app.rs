use std::io;
use std::time::Duration;

use anyhow::Result;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    EventStream, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures::StreamExt;
use ratatui::DefaultTerminal;
use tokio::sync::mpsc;

use crate::engine::{ChatEngine, Command, EngineAction, MessageRole, NavigableList};
use crate::events::AppEvent;
use crate::ui::{self, InputState};

/// Lines to scroll per mouse-wheel tick.
const MOUSE_SCROLL_LINES: u16 = 3;

/// Run the interactive TUI application
pub async fn run(
    mut engine: ChatEngine,
    mut event_rx: mpsc::UnboundedReceiver<AppEvent>,
) -> Result<()> {
    let mut terminal = ratatui::init();

    // Chain a panic hook that disables mouse capture before ratatui's default
    // hook restores the terminal — otherwise a panic would leave the user's
    // terminal emulator stuck sending mouse escape sequences.
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = execute!(io::stdout(), DisableMouseCapture, DisableBracketedPaste);
        previous_hook(info);
    }));

    // Enable mouse capture so wheel events reach us. This disables the
    // terminal's native text selection — users can hold Shift to bypass capture
    // in most modern terminals (iTerm2, Kitty, Alacritty, WezTerm, GNOME).
    if let Err(e) = execute!(io::stdout(), EnableMouseCapture) {
        tracing::warn!(error = ?e, "Failed to enable mouse capture; continuing without mouse scroll");
    }

    // Without bracketed paste, a pasted block arrives as individual key events
    // and every newline in it lands on the `Enter` arm below — pasting 45 lines
    // sent 45 messages (AGE-341).
    if let Err(e) = execute!(io::stdout(), EnableBracketedPaste) {
        tracing::warn!(error = ?e, "Failed to enable bracketed paste; long pastes will arrive as key events");
    }

    // Only the interactive TUI takes background commands' notes in
    // (AGE-2363); headless, `--pipe` and worker runs stay foreground-only.
    engine.enable_background_tasks();
    let result = run_loop(&mut terminal, &mut engine, &mut event_rx).await;

    // Best-effort teardown — ignore errors since we're restoring anyway.
    let _ = execute!(io::stdout(), DisableMouseCapture, DisableBracketedPaste);
    ratatui::restore();
    result
}

async fn run_loop(
    terminal: &mut DefaultTerminal,
    engine: &mut ChatEngine,
    event_rx: &mut mpsc::UnboundedReceiver<AppEvent>,
) -> Result<()> {
    let mut input_state = InputState::new();

    // Pre-populate skills from the initial working directory
    refresh_skills(engine, &mut input_state);

    let mut crossterm_events = EventStream::new();
    let tick_rate = Duration::from_millis(100);
    let mut tick_interval = tokio::time::interval(tick_rate);

    // Whether the next loop iteration needs to redraw. Starts `true` so the
    // first frame always renders; after that, only a terminal event or an
    // engine event that reports `EngineAction::Redraw` sets it again — a bare
    // tick with nothing new to show does not force a rebuild (AGE-168).
    let mut dirty = true;
    // The elapsed second the status bar's run indicator last drew. A long
    // tool call or a slow first token sends no engine event, so without
    // this the clock would freeze until the next chunk arrives.
    let mut shown_run_second = None;

    loop {
        if dirty {
            terminal.draw(|frame| {
                ui::render(frame, engine, &mut input_state);
            })?;
            dirty = false;
        }

        // Multiplex event sources
        tokio::select! {
            // Terminal input events
            maybe_event = crossterm_events.next() => {
                match maybe_event {
                    Some(Ok(event)) => {
                        dirty = true;
                        match handle_terminal_event(event, engine, &mut input_state) {
                            KeyAction::Quit => return Ok(()),
                            KeyAction::SwitchModel(query) => {
                                match engine.prepare_model_switch(&query) {
                                    Ok(()) => {
                                        if let Err(e) = engine.init_conversation().await {
                                            engine.add_system_message(
                                                format!("Failed to initialize: {}", e),
                                            );
                                        }
                                    }
                                    Err(e) => {
                                        engine.add_system_message(e.to_string());
                                    }
                                }
                            }
                            KeyAction::OpenModelPicker => {
                                engine.open_model_picker();
                            }
                            KeyAction::OpenToolPicker => {
                                engine.open_tool_picker();
                            }
                            KeyAction::ToggleTool(name) => {
                                if engine.toggle_tool_by_name(&name)
                                    && let Err(e) = engine.init_conversation().await
                                {
                                    engine.add_system_message(
                                        format!("Failed to initialize: {}", e),
                                    );
                                }
                            }
                            KeyAction::ApplyToolChanges => {
                                engine.apply_tool_picker();
                                if let Err(e) = engine.init_conversation().await {
                                    engine.add_system_message(
                                        format!("Failed to initialize: {}", e),
                                    );
                                }
                            }
                            KeyAction::AddDirectory(directory) => {
                                match engine.add_allowed_directory(&directory) {
                                    Ok(_) => {
                                        if let Err(e) = engine.init_conversation().await {
                                            engine.add_system_message(
                                                format!("Failed to initialize: {}", e),
                                            );
                                        }
                                    }
                                    Err(e) => engine.add_system_message(e.to_string()),
                                }
                            }
                            KeyAction::LaunchAgent(prompt) => {
                                if let Err(e) = engine.launch_sub_agent(&prompt) {
                                    engine.add_system_message(e.to_string());
                                }
                            }
                            KeyAction::ClearConversation => {
                                engine.clear_conversation();
                                if let Err(e) = engine.init_conversation().await {
                                    engine.add_system_message(
                                        format!("Failed to initialize: {}", e),
                                    );
                                }
                            }
                            KeyAction::CompactConversation => {
                                if let Err(e) = engine.compact_conversation().await {
                                    engine.add_system_message(e.to_string());
                                }
                            }
                            KeyAction::MessageAgent(arg) => {
                                let outcome = engine.message_agent(&arg).await;
                                engine.add_system_message(outcome);
                            }
                            KeyAction::ShowContext => {
                                engine.add_system_message(engine.context_summary());
                            }
                            KeyAction::SendToCloud(arg) => {
                                engine.send_to_cloud_command(arg.as_deref()).await;
                            }
                            KeyAction::ContinueHere => {
                                engine.continue_here_command().await;
                            }
                            KeyAction::ListConversations => {
                                let list = engine.conversations_command().await;
                                engine.add_system_message(list);
                            }
                            KeyAction::OpenConversation(arg) => {
                                engine.open_command(&arg).await;
                            }
                            KeyAction::Login => {
                                // Leave the alternate screen so the prompts
                                // are plain terminal lines, then come back.
                                let _ = execute!(
                                    io::stdout(),
                                    DisableMouseCapture,
                                    DisableBracketedPaste,
                                    LeaveAlternateScreen
                                );
                                let _ = disable_raw_mode();
                                let outcome = crate::hive_auth::login().await;
                                engine.forget_cloud_sign_in();
                                let _ = enable_raw_mode();
                                let _ = execute!(
                                    io::stdout(),
                                    EnterAlternateScreen,
                                    EnableMouseCapture,
                                    EnableBracketedPaste
                                );
                                let _ = terminal.clear();
                                engine.add_system_message(match outcome {
                                    Ok(message) => message,
                                    Err(e) => format!("{e:#}"),
                                });
                            }
                            KeyAction::Logout => {
                                let outcome = crate::hive_auth::logout().await;
                                engine.forget_cloud_sign_in();
                                engine.add_system_message(outcome);
                            }
                            KeyAction::CopyLastResponse => {
                                if let Err(e) = engine.copy_last_response_to_clipboard() {
                                    engine.add_system_message(e.to_string());
                                }
                            }
                            KeyAction::UpdateCli => {
                                engine.update_cli_if_installed().await;
                            }
                            KeyAction::ShowWorkingDirectory => {
                                let cwd = engine.current_working_directory();
                                engine.add_system_message(format!("Working directory: {}", cwd));
                            }
                            KeyAction::ChangeWorkingDirectory(directory) => {
                                match engine.set_working_directory(&directory) {
                                    Ok(_) => {
                                        if let Err(e) = engine.init_conversation().await {
                                            engine.add_system_message(
                                                format!("Failed to initialize: {}", e),
                                            );
                                        }
                                        // Refresh skills and invalidate @ file cache for the new dir
                                        refresh_skills(engine, &mut input_state);
                                        input_state.invalidate_at_files();
                                    }
                                    Err(e) => engine.add_system_message(e.to_string()),
                                }
                            }
                            KeyAction::None => {}
                        }
                    }
                    Some(Err(e)) => {
                        tracing::error!(error = ?e, "Terminal event error");
                    }
                    None => {
                        // Event stream closed
                        return Ok(());
                    }
                }
            }
            // Async app events (streaming, lifecycle). Drain whatever else is
            // already queued behind this one — coalescing consecutive
            // `TextChunk`s — so a fast stream produces one redraw per drained
            // batch instead of one per chunk (AGE-168).
            Some(event) = event_rx.recv() => {
                if drain_and_coalesce_events(engine, event, event_rx) {
                    dirty = true;
                }
            }
            // Tick for animations (streaming cursor blink). Idle ticks are
            // free: `dirty` only flips back on when a terminal or engine
            // event actually changed something to show (AGE-168).
            _ = tick_interval.tick() => {
                if run_clock_advanced(engine, &mut shown_run_second) {
                    dirty = true;
                }
                if input_state.take_at_files_reload() {
                    dirty = true;
                }
            }
        }
    }
}

/// Whether the streaming run's elapsed clock has reached a new whole second
/// since the status bar last drew it, so an idle tick redraws once a second
/// while a response is in flight and never otherwise (AGE-168).
fn run_clock_advanced(engine: &ChatEngine, shown: &mut Option<u64>) -> bool {
    let second = engine
        .is_streaming
        .then(|| engine.turn_elapsed().map(|d| d.as_secs()))
        .flatten()
        // A background task's clock on the status bar ticks too (AGE-2363).
        .or_else(|| {
            engine
                .running_background_tasks()
                .first()
                .map(|task| task.seconds)
        });
    let advanced = second.is_some() && second != *shown;
    *shown = second;
    advanced
}

/// Time budget for draining events already queued behind the one that woke
/// the loop. Bounds how long a single burst can hold off the terminal-input
/// and tick branches of the `select!` above (AGE-168).
const DRAIN_TIME_SLICE: Duration = Duration::from_millis(16);

/// Apply one event to the engine, returning whether it asked for a redraw.
fn apply_engine_event(engine: &mut ChatEngine, event: AppEvent) -> bool {
    matches!(engine.handle_event(event), EngineAction::Redraw)
}

/// Apply `first`, then drain whatever is already queued behind it in
/// `event_rx` — merging consecutive `TextChunk`s into one appended update —
/// until the channel is empty or the time slice runs out. Non-text events
/// are applied individually, in the order they arrived: they are never
/// reordered or merged across, so interleaved tool calls and approvals still
/// land on the transcript exactly where they did before (AGE-168).
///
/// Returns whether any applied event asked for a redraw.
fn drain_and_coalesce_events(
    engine: &mut ChatEngine,
    first: AppEvent,
    event_rx: &mut mpsc::UnboundedReceiver<AppEvent>,
) -> bool {
    let deadline = tokio::time::Instant::now() + DRAIN_TIME_SLICE;
    let mut dirty = false;
    let mut pending_text: Option<String> = None;
    let mut next = Some(first);

    loop {
        let event = match next.take() {
            Some(event) => event,
            None => {
                if tokio::time::Instant::now() >= deadline {
                    break;
                }
                match event_rx.try_recv() {
                    Ok(event) => event,
                    Err(_) => break,
                }
            }
        };

        match event {
            AppEvent::TextChunk(text) => match &mut pending_text {
                Some(buf) => buf.push_str(&text),
                None => pending_text = Some(text),
            },
            other => {
                if let Some(text) = pending_text.take() {
                    dirty |= apply_engine_event(engine, AppEvent::TextChunk(text));
                }
                dirty |= apply_engine_event(engine, other);
            }
        }
    }

    if let Some(text) = pending_text.take() {
        dirty |= apply_engine_event(engine, AppEvent::TextChunk(text));
    }

    dirty
}

enum KeyAction {
    None,
    Quit,
    /// `/msg <agent> <text>` (TM-5).
    MessageAgent(String),
    SwitchModel(String),
    OpenModelPicker,
    OpenToolPicker,
    ToggleTool(String),
    ApplyToolChanges,
    AddDirectory(String),
    LaunchAgent(String),
    ClearConversation,
    CompactConversation,
    ShowContext,
    CopyLastResponse,
    UpdateCli,
    ShowWorkingDirectory,
    ChangeWorkingDirectory(String),
    /// `/send-to-cloud [confirm [model]]` (HX-19).
    SendToCloud(Option<String>),
    /// `/continue-here` (HX-19).
    ContinueHere,
    /// `/conversations` (HX-19).
    ListConversations,
    /// `/open <n|id>` (HX-19).
    OpenConversation(String),
    /// `/login` (AGE-2084).
    Login,
    /// `/logout` (AGE-2084).
    Logout,
}

fn handle_terminal_event(
    event: Event,
    engine: &mut ChatEngine,
    input_state: &mut InputState,
) -> KeyAction {
    match event {
        Event::Key(key) => {
            let menu_was_open = input_state.is_slash_menu_open();
            let action = handle_key_event(key, engine, input_state);
            // Rescan on every fresh `/` so a skill dropped into a skills
            // directory mid-session shows up without a restart.
            if !menu_was_open && input_state.is_slash_menu_open() {
                refresh_skills(engine, input_state);
            }
            action
        }
        Event::Mouse(mouse) => {
            handle_mouse_event(mouse, engine);
            KeyAction::None
        }
        Event::Paste(text) => {
            handle_paste(&text, engine, input_state);
            KeyAction::None
        }
        Event::Resize(_, _) => KeyAction::None,
        _ => KeyAction::None,
    }
}

/// Put a paste into the input box: short ones verbatim, long ones behind a
/// `[Pasted text #N +M lines]` reference the engine can expand on send.
fn handle_paste(text: &str, engine: &mut ChatEngine, input_state: &mut InputState) {
    let insert = engine.record_paste(text);
    input_state.insert_paste(&insert);
}

/// Route mouse events over the chat area: the wheel scrolls it, a click opens
/// or closes the tool line under the pointer.
fn handle_mouse_event(mouse: MouseEvent, engine: &mut ChatEngine) {
    let over_chat = is_point_in_rect(mouse.column, mouse.row, engine.last_chat_area);
    match mouse.kind {
        MouseEventKind::ScrollUp if over_chat => engine.scroll_up(MOUSE_SCROLL_LINES),
        MouseEventKind::ScrollDown if over_chat => engine.scroll_down(MOUSE_SCROLL_LINES),
        // A click on a tool line opens or closes it.
        MouseEventKind::Down(MouseButton::Left) if over_chat => {
            engine.click_tool(mouse.column, mouse.row);
        }
        _ => {}
    }
}

fn is_point_in_rect(x: u16, y: u16, rect: ratatui::layout::Rect) -> bool {
    rect.width > 0
        && rect.height > 0
        && x >= rect.x
        && x < rect.x.saturating_add(rect.width)
        && y >= rect.y
        && y < rect.y.saturating_add(rect.height)
}

fn handle_key_event(
    key: KeyEvent,
    engine: &mut ChatEngine,
    input_state: &mut InputState,
) -> KeyAction {
    // Model picker is open — handle picker-specific keys
    if let Some(ref mut picker) = engine.model_picker {
        match key.code {
            KeyCode::Up => {
                picker.move_up();
                return KeyAction::None;
            }
            KeyCode::Down => {
                picker.move_down();
                return KeyAction::None;
            }
            KeyCode::Enter => {
                let selected_id = picker.selected_id().map(|s| s.to_string());
                engine.close_model_picker();
                if let Some(id) = selected_id {
                    return KeyAction::SwitchModel(id);
                }
                return KeyAction::None;
            }
            KeyCode::Esc => {
                engine.close_model_picker();
                return KeyAction::None;
            }
            _ => return KeyAction::None,
        }
    }

    // Tool picker is open — handle picker-specific keys
    if let Some(ref mut picker) = engine.tool_picker {
        match key.code {
            KeyCode::Up => {
                picker.move_up();
                return KeyAction::None;
            }
            KeyCode::Down => {
                picker.move_down();
                return KeyAction::None;
            }
            KeyCode::Char(' ') => {
                picker.toggle_selected();
                return KeyAction::None;
            }
            KeyCode::Enter => {
                return KeyAction::ApplyToolChanges;
            }
            KeyCode::Esc => {
                engine.close_tool_picker();
                return KeyAction::None;
            }
            _ => return KeyAction::None,
        }
    }

    // Slash command menu is open while typing `/...` in input
    if input_state.is_slash_menu_open() {
        match key.code {
            KeyCode::Up => {
                input_state.move_slash_menu_up();
                return KeyAction::None;
            }
            KeyCode::Down => {
                input_state.move_slash_menu_down();
                return KeyAction::None;
            }
            KeyCode::Tab => {
                return apply_selected_slash_command(input_state, engine);
            }
            KeyCode::Enter if key.modifiers.is_empty() => {
                return apply_selected_slash_command(input_state, engine);
            }
            _ => {}
        }
    }

    // @ mention menu is open while typing `@<query>` in input
    if input_state.is_at_menu_open() {
        match key.code {
            KeyCode::Up => {
                input_state.move_at_menu_up();
                return KeyAction::None;
            }
            KeyCode::Down => {
                input_state.move_at_menu_down();
                return KeyAction::None;
            }
            KeyCode::Tab => {
                return apply_selected_at_mention(input_state);
            }
            KeyCode::Enter if key.modifiers.is_empty() => {
                return apply_selected_at_mention(input_state);
            }
            KeyCode::Esc => {
                // Allow Esc to fall through to the textarea so the user can
                // delete the `@` query naturally (the menu will close once the
                // `@` is removed from the input).
            }
            _ => {}
        }
    }

    // A pending clarification owns the keyboard until it is answered — except
    // for the Ctrl shortcuts handled below. Swallowing those would leave no way
    // to stop the stream or quit while the prompt is up, and `ask_user` blocks
    // for five minutes.
    if engine.pending_clarification.is_some() && !key.modifiers.contains(KeyModifiers::CONTROL) {
        let typing = engine
            .pending_clarification
            .as_ref()
            .is_some_and(|p| p.custom.is_some());

        if typing {
            match key.code {
                KeyCode::Enter => engine.commit_clarification_custom(),
                KeyCode::Esc => engine.cancel_clarification_custom(),
                KeyCode::Backspace => engine.pop_clarification_char(),
                // Shift is how capitals arrive, so only Alt is excluded here.
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::ALT) => {
                    engine.push_clarification_char(c)
                }
                _ => {}
            }
        } else {
            match key.code {
                // Options are shown 1-indexed.
                KeyCode::Char(c @ '1'..='9') if !key.modifiers.contains(KeyModifiers::ALT) => {
                    if let Some(ix) = c.to_digit(10) {
                        engine.answer_clarification_option(ix as usize - 1);
                    }
                }
                KeyCode::Char('t') | KeyCode::Char('T')
                    if !key.modifiers.contains(KeyModifiers::ALT) =>
                {
                    engine.start_clarification_custom()
                }
                _ => {}
            }
        }
        return KeyAction::None;
    }

    // If there's a pending approval, handle y/n first
    if let Some(pending) = engine.pending_approval.as_ref() {
        // Type-ahead guard (AGE-1277): a y/n that arrives before the prompt
        // has been on screen for a moment was meant for the draft, not for
        // this command.
        if !pending.is_armed() {
            return KeyAction::None;
        }
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                engine.approve();
                return KeyAction::None;
            }
            KeyCode::Char('n') | KeyCode::Char('N') => {
                engine.deny();
                return KeyAction::None;
            }
            _ => return KeyAction::None,
        }
    }

    // Ctrl+X then Enter sends after the running turn only (AGE-2329); any
    // other key in between drops the chord.
    let after_turn_only = std::mem::take(&mut input_state.after_turn_chord);
    match key.code {
        KeyCode::Char('x') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            input_state.after_turn_chord = true;
            KeyAction::None
        }
        // Esc while a turn runs: interrupt it, keep what it did, and send
        // what is queued right away (AGE-2329).
        KeyCode::Esc if engine.is_streaming => {
            engine.send_queued_now();
            KeyAction::None
        }
        // Up on an empty input takes the queued messages back for editing.
        KeyCode::Up
            if key.modifiers.is_empty() && input_state.is_empty() && engine.queued_count() > 0 =>
        {
            if let Some(text) = engine.take_back_queued() {
                input_state.set_input_text(&text);
            }
            KeyAction::None
        }
        // Ctrl+Enter while a turn runs: send now — the typed message instead
        // of the turn (as `/now`), or with nothing typed, what is queued.
        KeyCode::Enter if key.modifiers.contains(KeyModifiers::CONTROL) && engine.is_streaming => {
            if input_state.is_empty() {
                engine.send_queued_now();
            } else {
                let text = input_state.take_input();
                engine.interrupt(text);
            }
            KeyAction::None
        }
        // Ctrl+B: move the agent's running shell command to the background
        // (AGE-2363).
        KeyCode::Char('b') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            engine.move_to_background();
            KeyAction::None
        }
        // Ctrl+C: stop stream or quit
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            if engine.is_streaming {
                engine.stop_stream();
                KeyAction::None
            } else {
                KeyAction::Quit
            }
        }
        // Ctrl+Q: always quit
        KeyCode::Char('q') if key.modifiers.contains(KeyModifiers::CONTROL) => KeyAction::Quit,

        // Ctrl+R: show or fold the full tool-call payloads
        KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            announce_verbose_tools(engine);
            KeyAction::None
        }

        // Scroll: PageUp/PageDown, Shift+Up/Down
        KeyCode::PageUp => {
            engine.scroll_up(10);
            KeyAction::None
        }
        KeyCode::PageDown => {
            engine.scroll_down(10);
            KeyAction::None
        }
        KeyCode::Up if key.modifiers.contains(KeyModifiers::SHIFT) => {
            engine.scroll_up(1);
            KeyAction::None
        }
        KeyCode::Down if key.modifiers.contains(KeyModifiers::SHIFT) => {
            engine.scroll_down(1);
            KeyAction::None
        }
        // End: jump back to bottom and re-pin
        KeyCode::End => {
            engine.pin_to_bottom();
            KeyAction::None
        }

        // Enter: send message or handle command
        KeyCode::Enter if key.modifiers.is_empty() => {
            if !input_state.is_empty() {
                // Commands see the paste expanded, so a pasted argument still
                // reaches the command that was asked for it.
                let text = engine.expand_pastes(&input_state.peek_input());
                // While a turn runs, only the commands `allowed_during_turn`
                // names run; the others stay in the input with a notice.
                // /quit and /exit always work.
                match engine.try_handle_command(&text) {
                    Some(Command::Quit) => return KeyAction::Quit,
                    Some(cmd) if engine.is_streaming => {
                        if !allowed_during_turn(&cmd) {
                            notify_wait_for_turn(engine, &text);
                            return KeyAction::None;
                        }
                        input_state.take_input();
                        return map_command_to_action(cmd, engine).unwrap_or(KeyAction::None);
                    }
                    _ => {}
                }
                if !engine.is_streaming {
                    // Check for slash commands
                    if let Some(cmd) = engine.try_handle_command(&text) {
                        input_state.take_input(); // consume the input
                        return map_command_to_action(cmd, engine).unwrap_or(KeyAction::None);
                    }
                    if !engine.is_ready {
                        engine.add_system_message(
                            "The conversation is still starting up or failed to start. Your message is kept in the input; try again in a moment, or use /new or /model."
                                .to_string(),
                        );
                        return KeyAction::None;
                    }
                    let text = input_state.take_input();
                    engine.send_message(text);
                } else if engine.try_handle_command(&text).is_none() {
                    // A message typed mid-turn waits in the mailbox (AGE-482)
                    // and reaches the agent at its next step (AGE-2329), or
                    // after the turn when sent with Ctrl+X Enter. A slash
                    // command that may not run mid-turn never gets here: it
                    // stays in the input, with a notice.
                    let text = input_state.take_input();
                    if after_turn_only {
                        engine.send_after_turn(text);
                    } else {
                        engine.send_message(text);
                    }
                }
            }
            KeyAction::None
        }

        // All other keys: forward to textarea, then refresh @ file list if needed
        _ => {
            input_state.textarea.input(key);
            input_state.sync_paste_ranges();
            // Re-index the folder each time an @ query opens the picker.
            let cwd = engine.current_working_directory();
            input_state.refresh_at_files(std::path::Path::new(&cwd));
            KeyAction::None
        }
    }
}

/// Whether a slash command may run while a turn is streaming. No catch-all:
/// a new command makes the compiler ask which side it belongs on.
fn allowed_during_turn(cmd: &Command) -> bool {
    match cmd {
        // Address the running turn or its agents.
        Command::Quit
        | Command::Now(_)
        | Command::Unqueue
        | Command::Bg(_)
        | Command::Stop(_)
        | Command::Msg(_) => true,
        // Only show something.
        Command::Agents
        | Command::AgentsRunning
        | Command::Swarm
        | Command::Context
        | Command::Copy
        | Command::Paste(_)
        | Command::Verbose => true,
        Command::Cwd(arg) => arg.is_none(),
        // Change the conversation, the model, the tools or the session.
        Command::Model(_)
        | Command::Tools(_)
        | Command::Modules(_)
        | Command::AddDir(_)
        | Command::Agent(_)
        | Command::Clear
        | Command::Compact
        | Command::Update
        | Command::SendToCloud(_)
        | Command::ContinueHere
        | Command::Export(_)
        | Command::Conversations
        | Command::Open(_)
        | Command::Login
        | Command::Logout => false,
    }
}

/// Tell the person a command waits for the end of the turn. The same line is
/// not added twice in a row, so Enter on the same text stays quiet.
fn notify_wait_for_turn(engine: &mut ChatEngine, input: &str) {
    let name = input.split_whitespace().next().unwrap_or("/");
    let line = format!("{name} works when this turn is over. Ctrl+C stops the turn.");
    let already_shown = engine
        .transcript
        .messages
        .last()
        .is_some_and(|m| matches!(m.role, MessageRole::System) && m.text() == line);
    if !already_shown {
        engine.add_system_message(line);
    }
}

fn apply_selected_slash_command(
    input_state: &mut InputState,
    engine: &mut ChatEngine,
) -> KeyAction {
    let Some(item) = input_state.selected_slash_menu_item() else {
        return KeyAction::None;
    };

    input_state.set_input_text(&item.insert_text());

    if item.execute_immediately()
        && let Some(cmd) = engine.try_handle_command(&input_state.peek_input())
    {
        if engine.is_streaming && !allowed_during_turn(&cmd) {
            // The command stays in the input until the turn is over.
            let text = input_state.peek_input();
            notify_wait_for_turn(engine, &text);
            return KeyAction::None;
        }
        input_state.take_input();
        if let Some(action) = map_command_to_action(cmd, engine) {
            return action;
        }
    }

    KeyAction::None
}

fn apply_selected_at_mention(input_state: &mut InputState) -> KeyAction {
    if let Some(new_text) = input_state.apply_at_mention() {
        input_state.set_input_text(&new_text);
    }
    KeyAction::None
}

fn map_command_to_action(cmd: Command, engine: &mut ChatEngine) -> Option<KeyAction> {
    match cmd {
        Command::Model(Some(query)) => Some(KeyAction::SwitchModel(query)),
        Command::Model(None) => Some(KeyAction::OpenModelPicker),
        Command::Tools(Some(name)) => Some(KeyAction::ToggleTool(name)),
        Command::Tools(None) => Some(KeyAction::OpenToolPicker),
        Command::Modules(arg) => {
            match engine.handle_modules_command(arg.as_deref()) {
                Ok(changed) => {
                    if changed {
                        engine.spawn_init_conversation();
                    }
                }
                Err(e) => engine.add_system_message(e.to_string()),
            }
            None
        }
        Command::AddDir(Some(directory)) => Some(KeyAction::AddDirectory(directory)),
        Command::AddDir(None) => {
            engine.add_system_message("Usage: /add-dir <directory>".to_string());
            None
        }
        Command::Agent(Some(prompt)) => Some(KeyAction::LaunchAgent(prompt)),
        Command::Agent(None) => {
            engine.add_system_message(
                "Usage: /agent <prompt> or /agent <name> <prompt> (/agents lists the names)"
                    .to_string(),
            );
            None
        }
        Command::Agents => {
            let summary = engine.agents_summary();
            engine.add_system_message(summary);
            None
        }
        Command::AgentsRunning => {
            let summary = engine.running_agents_summary();
            engine.add_system_message(summary);
            None
        }
        Command::Swarm => {
            let summary = engine.swarm_summary();
            engine.add_system_message(summary);
            None
        }
        Command::Stop(Some(agent)) => {
            let outcome = engine.stop_agent(&agent);
            engine.add_system_message(outcome);
            None
        }
        Command::Msg(Some(arg)) => Some(KeyAction::MessageAgent(arg)),
        Command::Msg(None) => {
            engine.add_system_message(crate::engine::MSG_USAGE.to_string());
            None
        }
        Command::Stop(None) => {
            engine.add_system_message(
                "Usage: /stop <agent> (/swarm shows the running agents' names)".to_string(),
            );
            None
        }
        Command::Export(arg) => {
            let message = engine.export_command(arg.as_deref().unwrap_or_default());
            engine.add_system_message(message);
            None
        }
        Command::Clear => Some(KeyAction::ClearConversation),
        Command::Compact => Some(KeyAction::CompactConversation),
        Command::Context => Some(KeyAction::ShowContext),
        Command::Copy => Some(KeyAction::CopyLastResponse),
        Command::Update => Some(KeyAction::UpdateCli),
        Command::Cwd(Some(directory)) => Some(KeyAction::ChangeWorkingDirectory(directory)),
        Command::Cwd(None) => Some(KeyAction::ShowWorkingDirectory),
        Command::SendToCloud(arg) => Some(KeyAction::SendToCloud(arg)),
        Command::ContinueHere => Some(KeyAction::ContinueHere),
        Command::Verbose => {
            announce_verbose_tools(engine);
            None
        }
        Command::Paste(arg) => {
            show_paste(engine, arg.as_deref());
            None
        }
        Command::Now(Some(message)) => {
            engine.interrupt(message);
            None
        }
        Command::Now(None) => {
            engine.add_system_message("Usage: /now <message>".to_string());
            None
        }
        Command::Unqueue => {
            engine.unqueue();
            None
        }
        Command::Bg(arg) => {
            engine.background_command(arg.as_deref());
            None
        }
        Command::Conversations => Some(KeyAction::ListConversations),
        Command::Open(Some(arg)) => Some(KeyAction::OpenConversation(arg)),
        Command::Open(None) => {
            engine.add_system_message(
                "Usage: /open <number|id> (/conversations lists them)".to_string(),
            );
            None
        }
        Command::Login => Some(KeyAction::Login),
        Command::Logout => Some(KeyAction::Logout),
        Command::Quit => Some(KeyAction::Quit),
    }
}

/// Flip tool-call detail and tell the user which mode they are now in.
fn announce_verbose_tools(engine: &mut ChatEngine) {
    let message = if engine.toggle_verbose_tools() {
        "Tool detail: full payloads. Ctrl+R or /verbose to fold them again."
    } else {
        "Tool detail: folded summaries. Ctrl+R or /verbose to show full payloads."
    };
    engine.add_system_message(message.to_string());
}

/// Print an elided paste back to the transcript, so hiding it behind a
/// reference never means losing sight of what was pasted (AGE-341).
fn show_paste(engine: &mut ChatEngine, arg: Option<&str>) {
    let message = match arg.and_then(|arg| arg.trim().trim_start_matches('#').parse::<usize>().ok())
    {
        Some(id) => match engine.paste_text(id) {
            Some(text) => format!("Pasted text #{id}:\n{text}"),
            None => format!("No paste #{id} in this session."),
        },
        None => "Usage: /paste <n>, where n is the number in [Pasted text #n].".to_string(),
    };
    engine.add_system_message(message);
}

/// Load filesystem skills for the engine's current working directory and populate
/// the input state so they appear in the `/` slash-command picker.
fn refresh_skills(engine: &ChatEngine, input_state: &mut InputState) {
    use std::path::Path;
    let workspace_dir = engine.execution_settings().workspace_dir.as_deref();
    let skills = engine
        .skill_service()
        .list_all_skills_sync(workspace_dir.map(Path::new));
    input_state.set_available_skills(skills);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::ChatEngineConfig;
    use chatty_core::services::StreamSurface;
    use chatty_core::settings::models::models_store::ModelConfig;
    use chatty_core::settings::models::module_settings::ModuleSettingsModel;
    use chatty_core::settings::models::providers_store::{ProviderConfig, ProviderType};
    use chatty_core::settings::models::{ExecutionSettingsModel, ModelsModel};

    /// An engine with no conversation and no services — enough to route a
    /// slash command through `map_command_to_action`.
    fn test_engine(execution_settings: ExecutionSettingsModel) -> ChatEngine {
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        ChatEngine::new(
            ChatEngineConfig {
                model_config: ModelConfig::new(
                    "m1".to_string(),
                    "Test Model".to_string(),
                    ProviderType::Ollama,
                    "llama3.2".to_string(),
                ),
                provider_config: ProviderConfig::new("Ollama".to_string(), ProviderType::Ollama),
                execution_settings,
                module_settings: ModuleSettingsModel::default(),
                broker: None,
                models: ModelsModel::default(),
                providers: Vec::new(),
                mcp_service: None,
                memory_service: None,
                search_settings: None,
                embedding_service: None,
                user_secrets: Vec::new(),
                remote_agents: Vec::new(),
                spec: chatty_core::agent_spec::AgentSpec::named("chatty"),
                team: None,
                runs_as_spec: false,
                is_sub_agent: false,
                services_loaded: true,
                surface: StreamSurface::InteractiveTui,
            },
            event_tx,
        )
    }

    fn last_system_message(engine: &ChatEngine) -> String {
        engine
            .transcript
            .messages
            .last()
            .expect("the refusal is shown in the transcript")
            .text()
    }

    /// The hand-off commands map to their actions; the server checks the
    /// Hive sign-in.
    #[test]
    fn handoff_commands_map_to_their_actions() {
        let mut engine = test_engine(ExecutionSettingsModel::default());

        assert!(matches!(
            map_command_to_action(Command::SendToCloud(None), &mut engine),
            Some(KeyAction::SendToCloud(None))
        ));
        assert!(matches!(
            map_command_to_action(Command::ContinueHere, &mut engine),
            Some(KeyAction::ContinueHere)
        ));
    }

    fn long_paste(lines: usize) -> String {
        (1..=lines)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The bug this fixes: without bracketed paste every newline in the paste
    /// arrived as a bare `Enter` and sent the message (AGE-341).
    #[test]
    fn pasting_multiline_text_fills_the_input_instead_of_sending() {
        let mut engine = test_engine(ExecutionSettingsModel::default());
        let mut input_state = InputState::new();
        let pasted = long_paste(45);

        let action =
            handle_terminal_event(Event::Paste(pasted.clone()), &mut engine, &mut input_state);

        assert!(matches!(action, KeyAction::None));
        assert!(!engine.is_streaming, "a paste must not start a turn");
        assert!(
            engine.transcript.messages.is_empty(),
            "a paste must not push a user message"
        );
        assert_eq!(input_state.peek_input(), "[Pasted text #1 +45 lines]");
        assert_eq!(engine.expand_pastes(&input_state.peek_input()), pasted);
    }

    #[test]
    fn a_short_paste_lands_in_the_input_verbatim() {
        let mut engine = test_engine(ExecutionSettingsModel::default());
        let mut input_state = InputState::new();

        handle_terminal_event(
            Event::Paste("cargo test -p chatty-tui".to_string()),
            &mut engine,
            &mut input_state,
        );

        assert_eq!(input_state.peek_input(), "cargo test -p chatty-tui");
    }

    /// A reference is only safe to show if the text behind it stays reachable.
    #[test]
    fn paste_command_prints_the_elided_text() {
        let mut engine = test_engine(ExecutionSettingsModel::default());
        let mut input_state = InputState::new();
        let pasted = long_paste(7);
        handle_terminal_event(Event::Paste(pasted.clone()), &mut engine, &mut input_state);

        map_command_to_action(Command::Paste(Some("1".to_string())), &mut engine);
        assert_eq!(
            last_system_message(&engine),
            format!("Pasted text #1:\n{pasted}")
        );

        map_command_to_action(Command::Paste(Some("99".to_string())), &mut engine);
        assert_eq!(
            last_system_message(&engine),
            "No paste #99 in this session."
        );
    }

    /// AGE-168: a fast burst of `TextChunk`s must drain and coalesce in one
    /// call instead of needing one `drain_and_coalesce_events` call (and so
    /// one `terminal.draw`) per chunk — the bounded-draw-rate acceptance
    /// criterion, exercised at the unit that the main loop calls once per
    /// `select!` iteration.
    #[test]
    fn draining_a_burst_absorbs_every_queued_chunk_in_one_call() {
        let mut engine = test_engine(ExecutionSettingsModel::default());
        engine.transcript.start_assistant();

        let (tx, mut rx) = mpsc::unbounded_channel();
        for n in 1..=49 {
            tx.send(AppEvent::TextChunk(format!("chunk{n} "))).unwrap();
        }

        let dirty =
            drain_and_coalesce_events(&mut engine, AppEvent::TextChunk("chunk0 ".into()), &mut rx);

        assert!(dirty, "text chunks must ask for a redraw");
        assert!(
            rx.try_recv().is_err(),
            "every already-queued chunk must be drained in the one call"
        );
        let expected: String = (0..=49).map(|n| format!("chunk{n} ")).collect();
        assert_eq!(
            engine.transcript.messages.last().unwrap().text(),
            expected,
            "coalescing must not change the resulting text"
        );
    }

    /// AGE-168: coalescing merges consecutive `TextChunk`s only — tool calls
    /// and approvals interleaved with text must keep their relative order and
    /// must not be merged across, so visual correctness survives the change.
    #[test]
    fn draining_preserves_order_of_interleaved_tool_and_approval_events() {
        let mut engine = test_engine(ExecutionSettingsModel::default());
        engine.transcript.start_assistant();

        let (tx, mut rx) = mpsc::unbounded_channel();
        tx.send(AppEvent::ToolCallStarted {
            id: "t1".to_string(),
            name: "read_file".to_string(),
        })
        .unwrap();
        tx.send(AppEvent::TextChunk("b".to_string())).unwrap();
        tx.send(AppEvent::ApprovalRequested {
            id: "a1".to_string(),
            command: "rm -rf /tmp/x".to_string(),
            is_sandboxed: false,
            asker: None,
        })
        .unwrap();
        tx.send(AppEvent::TextChunk("c".to_string())).unwrap();

        let dirty =
            drain_and_coalesce_events(&mut engine, AppEvent::TextChunk("a".into()), &mut rx);

        assert!(dirty);
        let last = engine.transcript.messages.last().unwrap();
        assert_eq!(
            last.blocks.len(),
            5,
            "text/tool/text/approval/text — never merged across the tool call or the approval"
        );
        assert!(matches!(&last.blocks[0], crate::engine::MessageBlock::Text(t) if t == "a"));
        assert!(
            matches!(&last.blocks[1], crate::engine::MessageBlock::ToolCall(tc) if tc.id == "t1")
        );
        // The approval is a block in the stream (AGE-136), so "b" and "c"
        // stay on either side of it instead of coalescing across it.
        assert!(matches!(&last.blocks[2], crate::engine::MessageBlock::Text(t) if t == "b"));
        assert!(
            matches!(&last.blocks[3], crate::engine::MessageBlock::Approval(a) if a.id == "a1")
        );
        assert!(matches!(&last.blocks[4], crate::engine::MessageBlock::Text(t) if t == "c"));
        assert_eq!(
            engine.pending_approval.as_ref().map(|a| a.id.as_str()),
            Some("a1"),
            "the approval must still be recorded, in order, alongside the text"
        );
    }

    /// The status bar's run clock has to tick on its own: an idle tick
    /// redraws when the streaming run's elapsed second changes, once per
    /// second, and never while nothing is streaming.
    #[test]
    fn idle_tick_redraws_once_per_new_run_second_only_while_streaming() {
        let mut engine = test_engine(ExecutionSettingsModel::default());
        let mut shown = None;
        assert!(!run_clock_advanced(&engine, &mut shown));

        engine.handle_event(AppEvent::StreamStarted);
        assert!(run_clock_advanced(&engine, &mut shown));
        assert!(
            !run_clock_advanced(&engine, &mut shown),
            "the same second must not redraw again"
        );

        engine.is_streaming = false;
        assert!(!run_clock_advanced(&engine, &mut shown));
        assert_eq!(shown, None);
    }

    /// AGE-168: events the engine reports no visible change for (here,
    /// `TurnMessages`, which only updates trace bookkeeping) must not mark
    /// the loop dirty — this is what lets an idle tick skip its redraw.
    #[test]
    fn apply_engine_event_does_not_mark_dirty_for_a_no_op_event() {
        let mut engine = test_engine(ExecutionSettingsModel::default());
        engine.transcript.start_assistant();

        let dirty = apply_engine_event(&mut engine, AppEvent::TurnMessages(Vec::new()));

        assert!(
            !dirty,
            "an event with no visible effect must not force a redraw"
        );
    }

    fn press_enter(engine: &mut ChatEngine, input: &mut InputState) -> KeyAction {
        handle_key_event(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            engine,
            input,
        )
    }

    /// AGE-3521: a command that changes the conversation waits for the end
    /// of the turn, from the menu; the notice shows once.
    #[test]
    fn menu_commands_that_change_the_session_wait_during_a_turn() {
        for cmd in ["/clear", "/compact", "/model", "/tools"] {
            let mut engine = test_engine(ExecutionSettingsModel::default());
            engine.handle_event(AppEvent::StreamStarted);
            let mut input = InputState::new();
            input.set_input_text(cmd);
            assert!(input.is_slash_menu_open(), "{cmd}: menu open");
            let before = engine.transcript.messages.len();

            let action = press_enter(&mut engine, &mut input);
            assert!(matches!(action, KeyAction::None), "{cmd}");
            assert_eq!(input.peek_input(), cmd);
            assert_eq!(engine.transcript.messages.len(), before + 1, "{cmd}");
            assert!(last_system_message(&engine).contains("works when this turn is over"));

            let action = press_enter(&mut engine, &mut input);
            assert!(matches!(action, KeyAction::None), "{cmd}");
            assert_eq!(input.peek_input(), cmd);
            assert_eq!(
                engine.transcript.messages.len(),
                before + 1,
                "{cmd}: the notice shows once"
            );
        }
    }

    #[test]
    fn typed_clear_waits_during_a_turn() {
        let mut engine = test_engine(ExecutionSettingsModel::default());
        engine.handle_event(AppEvent::StreamStarted);
        let mut input = InputState::new();
        input.set_input_text("/clear now");
        let before = engine.transcript.messages.len();
        assert!(matches!(
            press_enter(&mut engine, &mut input),
            KeyAction::None
        ));
        assert_eq!(input.peek_input(), "/clear now");
        assert_eq!(engine.transcript.messages.len(), before + 1);
    }

    #[test]
    fn stop_and_msg_run_during_a_turn() {
        let mut engine = test_engine(ExecutionSettingsModel::default());
        engine.handle_event(AppEvent::StreamStarted);
        let mut input = InputState::new();
        input.set_input_text("/stop coder");
        let before = engine.transcript.messages.len();
        assert!(matches!(
            press_enter(&mut engine, &mut input),
            KeyAction::None
        ));
        assert!(input.peek_input().is_empty());
        assert_eq!(engine.transcript.messages.len(), before + 1);

        input.set_input_text("/msg coder hello");
        assert!(matches!(
            press_enter(&mut engine, &mut input),
            KeyAction::MessageAgent(_)
        ));
        assert!(input.peek_input().is_empty());
    }

    #[test]
    fn swarm_from_the_menu_runs_during_a_turn() {
        let mut engine = test_engine(ExecutionSettingsModel::default());
        engine.handle_event(AppEvent::StreamStarted);
        let mut input = InputState::new();
        input.set_input_text("/swarm");
        let before = engine.transcript.messages.len();
        press_enter(&mut engine, &mut input);
        assert!(input.peek_input().is_empty());
        assert!(engine.transcript.messages.len() > before);
    }

    #[test]
    fn clear_from_the_menu_without_a_turn_clears() {
        let mut engine = test_engine(ExecutionSettingsModel::default());
        let mut input = InputState::new();
        input.set_input_text("/clear");
        assert!(matches!(
            press_enter(&mut engine, &mut input),
            KeyAction::ClearConversation
        ));
    }

    #[test]
    fn enter_before_the_engine_is_ready_keeps_the_input() {
        let mut engine = test_engine(ExecutionSettingsModel::default());
        engine.is_ready = false;
        let before = engine.transcript.messages.len();
        let mut input = InputState::new();
        input.set_input_text("hello");
        press_enter(&mut engine, &mut input);
        assert_eq!(input.peek_input(), "hello");
        assert!(
            engine.transcript.messages.len() > before,
            "a notice is shown"
        );
        assert!(!engine.is_streaming);
        assert!(user_rows(&engine).is_empty());
    }

    #[test]
    fn slash_command_runs_before_the_engine_is_ready() {
        let mut engine = test_engine(ExecutionSettingsModel::default());
        engine.is_ready = false;
        let mut input = InputState::new();
        input.set_input_text("/clear");
        assert!(matches!(
            press_enter(&mut engine, &mut input),
            KeyAction::ClearConversation
        ));
    }

    #[test]
    fn plain_message_during_a_turn_is_still_taken_from_the_input() {
        let mut engine = test_engine(ExecutionSettingsModel::default());
        engine.handle_event(AppEvent::StreamStarted);
        let mut input = InputState::new();
        input.set_input_text("hello there");
        press_enter(&mut engine, &mut input);
        assert!(input.peek_input().is_empty());
    }

    /// An engine that can start a turn, so a stray send shows as a user row.
    async fn ready_engine() -> ChatEngine {
        use chatty_core::factories::agent_factory::{AgentBuildContext, AgentServices};
        let _ = chatty_core::init_repositories();
        let mut engine = test_engine(ExecutionSettingsModel::default());
        let model = ModelConfig::new(
            "m1".to_string(),
            "Test Model".to_string(),
            ProviderType::Ollama,
            "llama3.2".to_string(),
        );
        let provider = ProviderConfig::new("Ollama".to_string(), ProviderType::Ollama);
        let conversation = chatty_core::models::Conversation::new(
            "c1".to_string(),
            "New Chat".to_string(),
            &model,
            &provider,
            AgentBuildContext::from_services(AgentServices::default()),
        )
        .await
        .expect("conversation should build without network access");
        engine.session.set_conversation(Some(conversation));
        engine.is_ready = true;
        engine
    }

    fn user_rows(engine: &ChatEngine) -> Vec<String> {
        engine
            .transcript
            .messages
            .iter()
            .filter(|m| matches!(m.role, MessageRole::User))
            .map(|m| m.text())
            .collect()
    }

    /// AGE-3611: an idle `/bg` runs the command and stops; it never goes on
    /// to send the emptied input as a user message.
    #[tokio::test]
    async fn idle_bg_does_not_send_an_empty_message() {
        let mut engine = ready_engine().await;
        let mut input = InputState::new();
        input.set_input_text("/bg");
        press_enter(&mut engine, &mut input);
        assert!(user_rows(&engine).is_empty(), "{:?}", user_rows(&engine));
        assert!(!engine.is_streaming);
        assert!(input.peek_input().is_empty());
    }

    #[tokio::test]
    async fn idle_unqueue_withdraws_the_last_and_sends_nothing() {
        let mut engine = test_engine(ExecutionSettingsModel::default());
        engine.handle_event(AppEvent::StreamStarted);
        engine.send_message("a".to_string());
        engine.send_message("b".to_string());
        engine.stop_stream();
        engine.handle_event(AppEvent::StreamCancelled);
        engine.handle_event(AppEvent::StreamCompleted);
        assert!(!engine.is_streaming);
        assert_eq!(engine.queued_count(), 2);

        let queued_lines = |e: &ChatEngine| {
            e.transcript
                .messages
                .iter()
                .filter(|m| m.text().contains("Queued #"))
                .count()
        };
        let before = queued_lines(&engine);
        let mut input = InputState::new();
        input.set_input_text("/unqueue");
        press_enter(&mut engine, &mut input);

        assert_eq!(engine.take_back_queued().as_deref(), Some("a"));
        assert!(user_rows(&engine).is_empty(), "{:?}", user_rows(&engine));
        assert_eq!(queued_lines(&engine), before, "no new queued notice");
        assert!(input.peek_input().is_empty());
    }

    #[tokio::test]
    async fn idle_now_queues_no_extra_empty_message() {
        let mut engine = ready_engine().await;
        let mut input = InputState::new();
        input.set_input_text("/now fix it");
        press_enter(&mut engine, &mut input);
        assert_eq!(engine.queued_count(), 0);
        assert!(!user_rows(&engine).iter().any(|t| t.is_empty()));
        assert!(input.peek_input().is_empty());
    }

    #[tokio::test]
    async fn idle_plain_message_still_goes_to_the_engine() {
        let mut engine = ready_engine().await;
        let mut input = InputState::new();
        input.set_input_text("hello");
        press_enter(&mut engine, &mut input);
        assert!(input.peek_input().is_empty());
        assert_eq!(user_rows(&engine), ["hello"]);
    }
}
