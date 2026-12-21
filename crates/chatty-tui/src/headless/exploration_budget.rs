//! The tool-budget counters and stop flags of the headless loop.
//!
//! An answer-file run may spend only so many tool results (and so many failed
//! ones) before headless stops the stream for a compact finalization pass.
//! The counters, the "stop already requested" flags and the decision live
//! here so they can be tested without a model or an engine.

use super::{MAX_FAILED_TOOL_RESULTS_BEFORE_FINALIZATION, MAX_FINALIZATION_ATTEMPTS};

/// Why exploration is stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BudgetStop {
    /// Too many tool results without an answer file.
    ToolBudget,
    /// Too many failed tool results without an answer file.
    FailedTools,
}

impl BudgetStop {
    /// The text printed on stderr when the stop is requested.
    pub(super) fn message(self) -> &'static str {
        match self {
            BudgetStop::ToolBudget => {
                "Answer file was not created after many tool calls; stopping exploration for a compact finalization pass."
            }
            BudgetStop::FailedTools => {
                "Several tool calls failed without creating an answer file; stopping exploration for a compact finalization pass."
            }
        }
    }
}

#[derive(Debug)]
pub(super) struct ExplorationBudget {
    tool_budget: usize,
    tool_results: usize,
    failed_tool_results: usize,
    tool_stop_requested: bool,
    failure_stop_requested: bool,
}

impl ExplorationBudget {
    pub(super) fn new(tool_budget: usize) -> Self {
        Self {
            tool_budget,
            tool_results: 0,
            failed_tool_results: 0,
            tool_stop_requested: false,
            failure_stop_requested: false,
        }
    }

    /// One more tool result, and one more failed result when `failed`.
    pub(super) fn record(&mut self, failed: bool) {
        self.tool_results += 1;
        if failed {
            self.failed_tool_results += 1;
        }
    }

    /// Both counters to zero and both flags off.
    pub(super) fn reset(&mut self) {
        self.clear_counts();
        self.tool_stop_requested = false;
        self.failure_stop_requested = false;
    }

    /// Only the two counters; the flags stay as they are.
    pub(super) fn clear_counts(&mut self) {
        self.tool_results = 0;
        self.failed_tool_results = 0;
        self.tool_stop_requested = false;
        self.failure_stop_requested = false;
    }

    /// Only the counter of all tool results.
    pub(super) fn clear_tool_results(&mut self) {
        self.tool_results = 0;
    }

    /// The stop to request now, if any. The tool budget goes first. The
    /// matching flag is set when a stop is returned, so the same stop is not
    /// returned again before a `reset`. `answer_file_exists` runs last, only
    /// when every other condition holds.
    pub(super) fn take_stop(
        &mut self,
        answer_file_required: bool,
        finalization_attempts: usize,
        answer_file_exists: impl FnOnce() -> bool,
    ) -> Option<BudgetStop> {
        if !answer_file_required || finalization_attempts >= MAX_FINALIZATION_ATTEMPTS {
            return None;
        }
        let tool_due = !self.tool_stop_requested && self.tool_results >= self.tool_budget;
        let failed_due = !self.failure_stop_requested
            && self.failed_tool_results >= MAX_FAILED_TOOL_RESULTS_BEFORE_FINALIZATION;
        if !(tool_due || failed_due) || answer_file_exists() {
            return None;
        }
        if tool_due {
            self.tool_stop_requested = true;
            Some(BudgetStop::ToolBudget)
        } else {
            self.failure_stop_requested = true;
            Some(BudgetStop::FailedTools)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_file() -> bool {
        false
    }

    #[test]
    fn tool_budget_stops_at_the_limit_and_not_one_result_earlier() {
        let mut b = ExplorationBudget::new(5);
        for _ in 0..4 {
            b.record(false);
        }
        assert_eq!(b.take_stop(true, 0, no_file), None);
        b.record(false);
        assert_eq!(b.take_stop(true, 0, no_file), Some(BudgetStop::ToolBudget));
    }

    #[test]
    fn failed_results_stop_at_the_failed_limit() {
        let mut b = ExplorationBudget::new(1000);
        for _ in 0..MAX_FAILED_TOOL_RESULTS_BEFORE_FINALIZATION - 1 {
            b.record(true);
        }
        assert_eq!(b.take_stop(true, 0, no_file), None);
        b.record(true);
        assert_eq!(b.take_stop(true, 0, no_file), Some(BudgetStop::FailedTools));
    }

    #[test]
    fn tool_budget_wins_when_both_limits_are_reached() {
        let mut b = ExplorationBudget::new(MAX_FAILED_TOOL_RESULTS_BEFORE_FINALIZATION);
        for _ in 0..MAX_FAILED_TOOL_RESULTS_BEFORE_FINALIZATION {
            b.record(true);
        }
        assert_eq!(b.take_stop(true, 0, no_file), Some(BudgetStop::ToolBudget));
        // The failed-tools stop is still due on the next call.
        assert_eq!(b.take_stop(true, 0, no_file), Some(BudgetStop::FailedTools));
        assert_eq!(b.take_stop(true, 0, no_file), None);
    }

    #[test]
    fn no_stop_without_required_file_with_existing_file_or_at_max_attempts() {
        let mut b = ExplorationBudget::new(1);
        b.record(false);
        assert_eq!(b.take_stop(false, 0, no_file), None);
        assert_eq!(b.take_stop(true, 0, || true), None);
        assert_eq!(b.take_stop(true, MAX_FINALIZATION_ATTEMPTS, no_file), None);
        // None of those set a flag.
        assert_eq!(b.take_stop(true, 0, no_file), Some(BudgetStop::ToolBudget));
    }

    #[test]
    fn the_file_check_runs_last() {
        let mut b = ExplorationBudget::new(10);
        b.record(false);
        let out = b.take_stop(true, 0, || panic!("checked the file too early"));
        assert_eq!(out, None);
    }

    #[test]
    fn a_stop_is_returned_once_and_again_only_after_reset() {
        let mut b = ExplorationBudget::new(1);
        b.record(false);
        assert_eq!(b.take_stop(true, 0, no_file), Some(BudgetStop::ToolBudget));
        assert_eq!(b.take_stop(true, 0, no_file), None);
        b.reset();
        assert_eq!(b.take_stop(true, 0, no_file), None);
        b.record(false);
        assert_eq!(b.take_stop(true, 0, no_file), Some(BudgetStop::ToolBudget));
    }

    #[test]
    fn clear_counts_keeps_the_flags() {
        let mut b = ExplorationBudget::new(1);
        b.record(false);
        assert_eq!(b.take_stop(true, 0, no_file), Some(BudgetStop::ToolBudget));
        b.clear_counts();
        b.record(false);
        assert_eq!(b.take_stop(true, 0, no_file), None);
    }

    #[test]
    fn clear_tool_results_keeps_the_failed_count() {
        let mut b = ExplorationBudget::new(1000);
        for _ in 0..MAX_FAILED_TOOL_RESULTS_BEFORE_FINALIZATION - 1 {
            b.record(true);
        }
        b.clear_tool_results();
        b.record(true);
        assert_eq!(b.take_stop(true, 0, no_file), Some(BudgetStop::FailedTools));
    }

    #[test]
    fn messages_are_the_stderr_texts() {
        assert_eq!(
            BudgetStop::ToolBudget.message(),
            "Answer file was not created after many tool calls; stopping exploration for a compact finalization pass."
        );
        assert_eq!(
            BudgetStop::FailedTools.message(),
            "Several tool calls failed without creating an answer file; stopping exploration for a compact finalization pass."
        );
    }
}
