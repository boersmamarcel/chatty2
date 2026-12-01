//! Steering a running turn (AGE-2329): a message the user sends while the
//! agent works lands at the turn's next step, not after the whole turn.
//!
//! The model request in flight cannot change, so the message waits for the
//! next boundary: after the current tool call returns, before the next
//! model call. [`SteerHook`] watches both sides of it for a turn whose owner
//! handed it a [`SteerInbox`](crate::session::SteerInbox):
//!
//! * `on_dispatch`: a tool call of the same batch that has not started
//!   while a message waits is skipped with [`STEER_SKIP_NOTE`], so the agent
//!   sees the message soon. The batch's first call always runs, and a call
//!   that already started finishes.
//! * `on_completion_call`, after a tool round (turn > 1): the waiting
//!   message is claimed and the run stops with [`STEER_STOP`].
//!   `stream_prompt` then starts the next run on the run's whole history
//!   with the message as its prompt — a real user message in the history,
//!   which rig's hooks cannot add themselves (a `RequestPatch::history` is
//!   for one request only and is never persisted).
//!
//! A message no boundary claimed stays in the mailbox and runs as the next
//! turn when this one ends.

use std::sync::Arc;

use rig_agent::agent::{
    AgentHook, CompletionCallAction, CompletionCallEvent, DispatchAction, DispatchEvent,
    HookContext,
};
use rig_core::effect::EffectKind;

use crate::session::SteerInbox;

/// The result a skipped tool call gets: the call did not run because the
/// user sent a message the agent should read first.
pub const STEER_SKIP_NOTE: &str = "Skipped: the user sent a new message while this call waited, \
     so it did not run. Read the message, then decide whether to make the call again.";

/// The reason the steer hook stops a run with; `stream_prompt` continues
/// the turn with the claimed messages.
pub(crate) const STEER_STOP: &str = "chatty:steer: a user message is waiting";

/// What a turn needs to take steered messages in.
#[derive(Clone, Debug)]
pub struct Steer {
    pub inbox: SteerInbox,
    /// Deliver every waiting message at one boundary, instead of one per
    /// model call (`ExecutionSettingsModel::steer_all_at_once`).
    pub all_at_once: bool,
}

/// The rig hook of one run; see the module docs.
#[derive(Clone)]
pub(crate) struct SteerHook {
    steer: Steer,
    /// The turn whose batch has dispatched its first call.
    batch_turn: Arc<parking_lot::Mutex<Option<usize>>>,
    /// What the hook claimed before it stopped the run.
    claimed: Arc<parking_lot::Mutex<Vec<String>>>,
}

impl SteerHook {
    pub(crate) fn new(steer: Steer) -> Self {
        Self {
            steer,
            batch_turn: Arc::default(),
            claimed: Arc::default(),
        }
    }

    /// The messages the run stopped for, taken.
    pub(crate) fn take_claimed(&self) -> Vec<String> {
        std::mem::take(&mut self.claimed.lock())
    }
}

impl AgentHook for SteerHook {
    async fn on_dispatch(&self, _ctx: &HookContext, event: DispatchEvent<'_>) -> DispatchAction {
        if !matches!(event.kind, EffectKind::ToolCall { .. }) {
            return DispatchAction::Proceed;
        }
        let mut batch_turn = self.batch_turn.lock();
        if *batch_turn != Some(event.turn) {
            // The batch's first call runs: the boundary is after a call.
            *batch_turn = Some(event.turn);
            return DispatchAction::Proceed;
        }
        drop(batch_turn);
        if self.steer.inbox.has_pending() {
            tracing::info!(
                turn = event.turn,
                "A user message is waiting; skipping a tool call that has not started"
            );
            return DispatchAction::skip(STEER_SKIP_NOTE);
        }
        DispatchAction::Proceed
    }

    async fn on_completion_call(
        &self,
        _ctx: &HookContext,
        event: CompletionCallEvent<'_>,
    ) -> CompletionCallAction {
        // The run's first call answers its own prompt; a message waiting
        // then lands after that call's tools.
        if event.turn <= 1 {
            return CompletionCallAction::Continue;
        }
        let texts = self.steer.inbox.claim(self.steer.all_at_once);
        if texts.is_empty() {
            return CompletionCallAction::Continue;
        }
        tracing::info!(
            turn = event.turn,
            messages = texts.len(),
            "Delivering the user's message before the next model call"
        );
        self.claimed.lock().extend(texts);
        CompletionCallAction::stop(STEER_STOP)
    }
}
