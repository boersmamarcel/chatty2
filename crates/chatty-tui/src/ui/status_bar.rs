use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use chatty_core::services::github_pr_service::{CheckState, PrState};

use crate::APP_VERSION;
use crate::engine::ChatEngine;
use crate::ui::{plan, theme, verb};

/// Widest the status indicator gets (`● loading services…`), reserved so the
/// plan segment never pushes it off the bar.
const STATUS_INDICATOR_WIDTH: usize = 20;

fn pr_state_label(state: PrState) -> &'static str {
    match state {
        PrState::Open => "open",
        PrState::Draft => "draft",
        PrState::Merged => "merged",
        PrState::Closed => "closed",
    }
}

fn check_symbol(state: CheckState) -> &'static str {
    match state {
        CheckState::Pending => "•",
        CheckState::Passing => "✓",
        CheckState::Failing => "✗",
    }
}

fn check_style(state: CheckState) -> ratatui::style::Style {
    match state {
        CheckState::Pending => theme::muted(),
        CheckState::Passing => theme::success(),
        CheckState::Failing => theme::warning(),
    }
}

pub fn render_status_bar(frame: &mut Frame, area: Rect, engine: &ChatEngine) {
    let model_name = &engine.model_config.name;
    let mut reserved: u16 = if engine.git_branch.is_some() { 40 } else { 24 };
    if engine.pull_request.is_some() {
        reserved += 14;
    }
    let cwd_max_len = usize::from(area.width.saturating_sub(reserved)).clamp(12, 48);
    let working_dir = truncate_middle(&engine.current_working_directory(), cwd_max_len);

    let mut spans = vec![
        Span::styled(format!(" {} ", model_name), theme::text_bold()),
        Span::styled(" │ ", theme::muted()),
        Span::styled(format!("v{}", APP_VERSION), theme::text_subtle()),
        Span::styled(" │ ", theme::muted()),
        Span::styled("cwd ", theme::text_subtle()),
        Span::styled(working_dir, theme::text()),
    ];

    if let Some(branch) = engine.git_branch.as_deref() {
        spans.push(Span::styled(" │ ", theme::muted()));
        spans.push(Span::styled("git ", theme::text_subtle()));
        spans.push(Span::styled(
            truncate_middle(branch, 18),
            theme::tool_bold(),
        ));
    }

    // One-line equivalent of the desktop PR status bar: number, state, CI.
    if let Some(pr) = engine.pull_request.as_ref() {
        spans.push(Span::styled(" │ ", theme::muted()));
        spans.push(Span::styled(format!("#{}", pr.number), theme::tool_bold()));
        spans.push(Span::styled(
            format!(" {}", pr_state_label(pr.state)),
            theme::text_subtle(),
        ));
        if let Some(state) = pr.checks_state() {
            spans.push(Span::styled(
                format!(" {}", check_symbol(state)),
                check_style(state),
            ));
        }
    }

    spans.push(Span::styled(" │ ", theme::muted()));

    // Token count
    if engine.total_input_tokens > 0 || engine.total_output_tokens > 0 {
        spans.push(Span::styled(
            format!(
                "{}↑ {}↓",
                format_tokens(engine.total_input_tokens),
                format_tokens(engine.total_output_tokens),
            ),
            theme::muted(),
        ));
        spans.push(Span::styled(" │ ", theme::muted()));
    }

    // Where the agent is in its plan, so the position survives scrolling past
    // the plan card (AGE-342).
    if let Some(snapshot) = engine.transcript.plan.as_ref() {
        let used: usize = spans.iter().map(|s| s.content.chars().count()).sum();
        let budget = usize::from(area.width).saturating_sub(used + STATUS_INDICATOR_WIDTH + 3);
        if budget >= plan::MIN_STATUS_WIDTH {
            spans.push(Span::styled(
                plan::status_line(snapshot, budget),
                theme::text_subtle(),
            ));
            spans.push(Span::styled(" │ ", theme::muted()));
        }
    }

    // The change tray as a footer segment (AGE-136): `4 files +58 −4` across
    // every edit the conversation made.
    if let Some(label) = verb::change_tray_label(
        engine
            .transcript
            .messages
            .iter()
            .flat_map(|m| m.tool_calls()),
    ) {
        spans.push(Span::styled(label, theme::text_subtle()));
        spans.push(Span::styled(" │ ", theme::muted()));
    }

    // Status indicator
    if !engine.is_ready {
        spans.push(Span::styled("● initializing…", theme::accent()));
    } else if !engine.services_loaded {
        spans.push(Span::styled("● loading services…", theme::accent()));
    } else if engine.is_streaming {
        spans.push(Span::styled("● streaming", theme::warning()));
        if let Some(suffix) = format_run_suffix(engine.current_turn, engine.turn_elapsed()) {
            spans.push(Span::styled(suffix, theme::muted()));
        }
        let queued = engine.queued_count();
        if queued > 0 {
            // Pending for the agent's next step (AGE-2329), or for the turn.
            let label = match engine.steering_count() {
                0 => format!(" · {queued} queued"),
                _ => format!(" · {queued} queued, sent after the next tool call"),
            };
            spans.push(Span::styled(label, theme::warning()));
        }
    } else {
        spans.push(Span::styled("● ready", theme::success()));
    }

    // The agent's background shell commands (AGE-2363): what runs and for
    // how long; Ctrl+B moves a running command here, /bg stop <id> stops one.
    let background = engine.running_background_tasks();
    if let Some(first) = background.first() {
        let command: String = first.command.chars().take(32).collect();
        let more = match background.len() {
            1 => String::new(),
            n => format!(" +{}", n - 1),
        };
        spans.push(Span::styled(
            format!(
                " · ⧗ {} {command} {}{more} (/bg stop {})",
                first.id,
                crate::engine::format_seconds(first.seconds),
                first.id
            ),
            theme::accent(),
        ));
    }

    // Right-aligned scroll indicator (only when not pinned)
    if !engine.pinned_to_bottom {
        let indicator = format!(" ↑ {} lines", engine.scroll_offset);
        let left_len: u16 = spans.iter().map(|s| s.content.chars().count() as u16).sum();
        let ind_len = indicator.len() as u16;
        if left_len + ind_len < area.width {
            let padding = area.width.saturating_sub(left_len + ind_len);
            spans.push(Span::raw(" ".repeat(padding as usize)));
            spans.push(Span::styled(indicator, theme::accent()));
        }
    }

    let status_line = Paragraph::new(Line::from(spans)).style(theme::status_bar());

    frame.render_widget(status_line, area);
}

/// Format the "streaming" status indicator's turn/elapsed suffix, e.g.
/// " · turn 3 · 1:15". `None` while no round-trip has completed yet and less
/// than a second has elapsed, so the indicator doesn't flicker into view for
/// an instant reply.
fn format_run_suffix(turn: Option<u32>, elapsed: Option<std::time::Duration>) -> Option<String> {
    let elapsed_secs = elapsed.filter(|d| d.as_secs() >= 1).map(|d| d.as_secs());
    if turn.is_none() && elapsed_secs.is_none() {
        return None;
    }

    let mut parts = Vec::new();
    if let Some(turn) = turn {
        parts.push(format!("turn {turn}"));
    }
    if let Some(secs) = elapsed_secs {
        parts.push(format!("{}:{:02}", secs / 60, secs % 60));
    }
    Some(format!(" · {}", parts.join(" · ")))
}

fn format_tokens(count: u32) -> String {
    if count >= 1_000_000 {
        format!("{:.1}M", count as f64 / 1_000_000.0)
    } else if count >= 1_000 {
        format!("{:.1}k", count as f64 / 1_000.0)
    } else {
        count.to_string()
    }
}

fn truncate_middle(value: &str, max_len: usize) -> String {
    if value.chars().count() <= max_len || max_len <= 3 {
        return value.to_string();
    }

    let keep = (max_len - 1) / 2;
    let prefix: String = value.chars().take(keep).collect();
    let suffix: String = value
        .chars()
        .rev()
        .take(max_len - keep - 1)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    format!("{prefix}…{suffix}")
}

#[cfg(test)]
mod tests {
    use super::format_run_suffix;

    #[test]
    fn no_suffix_before_a_turn_or_a_full_second() {
        assert_eq!(format_run_suffix(None, None), None);
        assert_eq!(
            format_run_suffix(None, Some(std::time::Duration::from_millis(200))),
            None
        );
    }

    #[test]
    fn shows_turn_once_a_round_trip_completes() {
        assert_eq!(
            format_run_suffix(Some(2), None),
            Some(" · turn 2".to_string())
        );
    }

    #[test]
    fn shows_elapsed_time_past_one_second() {
        assert_eq!(
            format_run_suffix(Some(1), Some(std::time::Duration::from_secs(65))),
            Some(" · turn 1 · 1:05".to_string())
        );
    }

    #[test]
    fn shows_elapsed_alone_before_the_first_round_trip() {
        assert_eq!(
            format_run_suffix(None, Some(std::time::Duration::from_secs(3))),
            Some(" · 0:03".to_string())
        );
    }
}
