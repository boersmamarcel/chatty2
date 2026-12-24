//! The session's [`StreamChunkHandler`]: maps each [`StreamChunk`] and
//! sub-agent progress event onto a [`SessionEvent`], and owns the per-turn
//! protocol state that used to be written once per frontend — the todo
//! protocol's follow-up, the loop guard, the malformed-tool-call retry and
//! the folding of per-request usage into the turn's record.
//!
//! Nothing here knows about a UI. The handler emits through a plain
//! `FnMut(SessionEvent)`, so the TUI hands it a channel sender and the desktop
//! a closure over its `AsyncApp`; the loop it runs under is
//! [`run_stream_loop`](crate::services::run_stream_loop), which places no
//! `Send` bound on it.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use rig_core::completion::Message;
use rig_core::message::{
    AssistantContent, CallId, ProviderCallId, Text, ToolCall, ToolFunction, ToolName,
    ToolResultContent, UserContent,
};

use crate::models::token_usage::{ApiCallUsage, TokenUsage};
use crate::services::budget_stop::{can_budget_stop, find_budget_exhausted};
use crate::services::llm_service::{StreamChunk, is_cut_off_without_answer};
use crate::services::{
    AgentLoopGuard, AgentTaskController, ChunkAction, HeartbeatThrottle, RecoveryAction,
    StreamChunkHandler, StreamError, StreamErrorKind, StreamSurface, decide_recovery,
    heartbeat_interval, kept_failed_turn_note,
};
use crate::tools::invoke_agent_tool::InvokeAgentProgress;

use super::SessionEvent;

/// Injected once when a provider rejects a tool call for malformed JSON.
///
/// The `Agent protocol follow-up:` prefix is what
/// [`is_protocol_follow_up_text`](crate::services::is_protocol_follow_up_text)
/// matches on, which keeps this hidden from the transcript like every other
/// injected nudge, and is what [`TurnPolicy::already_asked_to_retry`] is
/// computed from.
pub const MALFORMED_TOOL_CALL_FOLLOW_UP: &str = "Agent protocol follow-up: your last tool call was rejected because its JSON arguments \
     were malformed or truncated. Make the same call again, keeping the arguments small and \
     fully closed. If the arguments were large, write the content to a file in smaller steps \
     instead.";

/// The fixed opening of the unknown-tool-call nudge. The rest of the text
/// carries the per-call error message, so recognising the nudge on a later
/// turn means matching this prefix.
pub const UNKNOWN_TOOL_CALL_FOLLOW_UP_PREFIX: &str =
    "Agent protocol follow-up: your last tool call failed";

/// Injected when the model calls a tool name that isn't registered or isn't
/// allowed this turn — an easy one-token mistake (`web_search` for
/// `search_web`) that used to end the run outright (AGE-497). `error_message`
/// is rig's own `UnknownToolCall` display text, which already lists the
/// available and allowed tool names for this turn.
fn unknown_tool_call_follow_up(error_message: &str) -> String {
    format!(
        "{UNKNOWN_TOOL_CALL_FOLLOW_UP_PREFIX} — {error_message} Call one of \
         the listed available tools with its exact name instead."
    )
}

/// What ends the turn when the model's final completion is empty even after
/// [`EmptyTurnRetry`](crate::factories::agent_factory::EmptyTurnRetry)
/// nudged it once inside the turn (AGE-401). Reported as
/// [`StreamErrorKind::EmptyCompletion`] so a headless run exits non-zero and
/// a delegated task ends `failed` instead of passing silence up the chain as
/// success.
pub const EMPTY_COMPLETION_ERROR: &str = "The model returned an empty response twice: no text and no tool call. \
     A thinking model on Ollama may be writing its tool call inside the thinking channel; \
     set `extra_params.think` to \"false\" on that model.";

/// The same, for a model whose `extra_params.think` is already `"false"`
/// (AGE-404): the thinking channel cannot be the cause, and the likely one
/// is a call to a tool the model does not have, which Ollama drops.
pub const EMPTY_COMPLETION_ERROR_THINK_OFF: &str = "The model produced no text and no known tool call, twice. \
     Thinking is already off for this model; the likely cause is a call to a tool that \
     does not exist for this agent (check the tool list in its preamble).";

/// The text an empty final completion ends the turn with, given whether the
/// model's thinking channel is already switched off.
pub fn empty_completion_error(think_disabled: bool) -> &'static str {
    if think_disabled {
        EMPTY_COMPLETION_ERROR_THINK_OFF
    } else {
        EMPTY_COMPLETION_ERROR
    }
}

/// What ends a turn whose run ran out of output before it answered anything
/// once the in-turn cut-off ladder (`EmptyTurnRetry`: thinking off, room
/// for the reply) is spent (AGE-967): a `FollowUp` that continues the task
/// in a fresh run, instead of an `EmptyCompletion` error that ends it. The
/// turn's tool round-trips are persisted first (the failed run's record),
/// so the follow-up sees the work done so far. Bounded like the
/// malformed-tool-call retry: a follow-up turn that starts with this text
/// and is cut off again ends with the error. The `Agent protocol
/// follow-up:` prefix keeps it out of the transcript.
pub const CUT_OFF_FOLLOW_UP: &str = "Agent protocol follow-up: your last response ran out of room \
     in the model's context window while reasoning, before it gave an answer or a tool call. \
     Continue the task from your notes, the plan and the results so far. Think briefly: make \
     the next tool call, or give your answer, right away.";

/// Injected after a text-only response that ran past the loop guard's
/// verbosity limit.
pub const BREVITY_FOLLOW_UP: &str = "You produced a long response without any tool call. \
     If you have enough information, give your final answer now. \
     Otherwise, make a single focused tool call to get what you need.";

/// Per-turn decisions the handler makes on the session's behalf. Built by
/// [`AgentSession`](super::AgentSession) from its config and history, so the
/// handler itself reads no settings and no globals.
#[derive(Clone, Debug)]
pub struct TurnPolicy {
    /// Which recovery table applies to a stream-ending error.
    pub surface: StreamSurface,
    /// `ExecutionSettingsModel::max_agent_turns`; sizes the loop guard.
    pub max_agent_turns: usize,
    /// Whether to run [`AgentLoopGuard`] over the turn's tool calls and text.
    /// The desktop does; the interactive TUI does not, and headless runs its
    /// own (AGE-196 decides whether that one folds in here).
    pub loop_guard: bool,
    /// Whether the message this turn sends is already a one-shot recovery
    /// follow-up — the malformed-tool-call retry, the cut-off follow-up
    /// ([`CUT_OFF_FOLLOW_UP`]), or the unknown-tool-call nudge
    /// ([`UNKNOWN_TOOL_CALL_FOLLOW_UP_PREFIX`]) — which bounds each to one
    /// attempt.
    ///
    /// One flag serves all three recoveries, so a turn started by any of
    /// them gets none of the others: e.g. a turn started by the cut-off
    /// follow-up gets no malformed-tool-call nudge (a malformed call there
    /// ends the turn with its error), and a turn started by the
    /// malformed-tool-call retry that is cut off ends with the
    /// `EmptyCompletion` error, not a follow-up.
    pub already_asked_to_retry: bool,
    /// Whether the bound model's `extra_params.think` is `"false"`, which
    /// picks the empty-completion error text (AGE-404).
    pub think_disabled: bool,
    /// Whether a caller is listening for this turn's liveness: a delegated
    /// worker's turn, whose unrendered model output (reasoning, tool-call
    /// deltas) becomes a rate-limited [`InvokeAgentProgress::Heartbeat`]
    /// its mapper sends up (AGE-932). Off for a root's turn, where nobody
    /// listens and a hosted frontend would read the event as a delegation.
    pub report_liveness: bool,
}

/// Turn-orchestration logic shared by every frontend. See the module docs.
pub struct SessionStreamHandler<F: FnMut(SessionEvent)> {
    emit: F,
    task_controller: AgentTaskController,
    loop_guard: Option<AgentLoopGuard>,
    cancel_flag: Arc<AtomicBool>,
    surface: StreamSurface,
    already_asked_to_retry: bool,
    think_disabled: bool,
    /// id → name and id → arguments for the tool calls in flight.
    pending_tool_names: HashMap<String, String>,
    pending_tool_args: HashMap<String, String>,
    /// A loop-guard pivot detected while siblings from the same parallel
    /// tool-call batch are still in flight (AGE-485): held here instead of
    /// acted on immediately, so the turn cancels only once every call in the
    /// batch has its result chunk consumed — never with some of them still
    /// dangling in the persisted history.
    loop_guard_pivot: Option<String>,
    /// One record per completed provider request; folded into the turn's
    /// `TokenUsage` when the aggregate arrives.
    calls: Vec<ApiCallUsage>,
    /// Calls the turn made outside the model loop (a compaction's summary,
    /// AGE-683): counted with the turn, but not part of what the provider's
    /// aggregate covers.
    compaction_calls: Vec<ApiCallUsage>,
    /// The `llm::complete` calls each plugin made during the turn (PL-U2),
    /// by plugin name: one `PluginUsage` line each when the turn ends.
    plugin_calls: BTreeMap<String, Vec<ApiCallUsage>>,
    /// The prompt to emit as `FollowUp` once the turn has ended. First one
    /// queued wins, except that a loop-guard pivot always replaces it: the
    /// pivot cancels the turn, so whatever was queued before is moot.
    pending_follow_up: Option<String>,
    text_overflow: bool,
    /// Whether the provider request in flight has produced anything the
    /// turn can stand on: text, a tool call, or a question for the user.
    /// Reset at each request boundary (`ApiCallUsage`).
    output_in_call: bool,
    /// The same, for the last request that completed. `true` until one
    /// has, so a stream that yields nothing at all counts as empty.
    last_call_empty: bool,
    /// Whether rig handed back its own record of the turn (`TurnMessages`).
    turn_messages_seen: bool,
    /// The turn's round-trips as they streamed by, for a turn cancelled
    /// before rig's record arrives (AGE-864).
    seen: SeenRoundTrips,
    /// The turn stopped on a spent budget (AGE-903): its own model call was
    /// refused, or a delegation came back budget-stopped. No follow-up
    /// prompt goes out after it — each would be another paid call.
    budget_stopped: bool,
    /// The rate limit on the heartbeats this turn's own unrendered model
    /// output sends (AGE-932); `None` when nobody listens
    /// ([`TurnPolicy::report_liveness`]).
    heartbeat: Option<HeartbeatThrottle>,
}

/// The tool round-trips of a turn, rebuilt from its stream events.
///
/// rig hands back its record of the turn (`TurnMessages`) only when the run
/// ends on its own. A cancelled turn (the headless runner's stop once
/// `final_answer` wrote the answer file, a loop-guard pivot, a user's stop)
/// drops the stream first, and every round-trip it made would be lost to
/// the history and the ATIF export (AGE-864). This is the same record in
/// rig's shape: per model call, an assistant message with its text and the
/// tool calls that got a result, then a user message with those results.
#[derive(Default)]
struct SeenRoundTrips {
    messages: Vec<Message>,
    text: String,
    /// (id, name) of the current model call's tool calls, in order.
    calls: Vec<(String, String)>,
    args: HashMap<String, String>,
    results: Vec<(String, String)>,
}

impl SeenRoundTrips {
    fn text(&mut self, text: &str) {
        if !self.results.is_empty() {
            self.flush();
        }
        self.text.push_str(text);
    }

    fn call(&mut self, id: String, name: String) {
        if !self.results.is_empty() {
            self.flush();
        }
        self.calls.push((id, name));
    }

    fn input(&mut self, id: &str, arguments: &str) {
        self.args
            .entry(id.to_string())
            .or_default()
            .push_str(arguments);
    }

    fn result(&mut self, id: String, content: String) {
        self.results.push((id, content));
    }

    /// A user message the turn took in after its last tool round
    /// (AGE-2329): it follows that round's results.
    fn steer(&mut self, text: String) {
        self.flush();
        self.messages.push(Message::user(text));
    }

    /// Close the current model call: its answered calls and their results.
    fn flush(&mut self) {
        let results = std::mem::take(&mut self.results);
        let calls = std::mem::take(&mut self.calls);
        let text = std::mem::take(&mut self.text);
        let mut content = Vec::new();
        if !text.trim().is_empty() {
            content.push(AssistantContent::Text(Text::new(text)));
        }
        let mut answers = Vec::new();
        for (id, name) in calls {
            let Some((_, output)) = results.iter().find(|(r, _)| *r == id) else {
                continue;
            };
            let Some(call_id) = ProviderCallId::new(id.clone()).map(CallId::from) else {
                continue;
            };
            let Ok(name) = ToolName::new(name) else {
                continue;
            };
            let raw = self.args.remove(&id).unwrap_or_default();
            let arguments = serde_json::from_str(&raw)
                .unwrap_or_else(|_| serde_json::Value::String(raw.clone()));
            content.push(AssistantContent::ToolCall(ToolCall::new(
                call_id.clone(),
                ToolFunction::new(name.clone(), arguments),
            )));
            answers.push(UserContent::tool_result(
                call_id,
                name,
                vec![ToolResultContent::text(output.clone())],
            ));
        }
        if answers.is_empty() {
            return;
        }
        self.messages.push(Message::Assistant(
            rig_core::message::AssistantMessage::new(content),
        ));
        self.messages.push(Message::User { content: answers });
    }

    /// The turn's round-trips so far; `None` when it made none.
    fn finish(mut self) -> Option<Vec<Message>> {
        self.flush();
        (!self.messages.is_empty()).then_some(self.messages)
    }
}

impl<F: FnMut(SessionEvent)> SessionStreamHandler<F> {
    pub fn new(
        emit: F,
        task_controller: AgentTaskController,
        cancel_flag: Arc<AtomicBool>,
        policy: TurnPolicy,
    ) -> Self {
        Self {
            emit,
            task_controller,
            loop_guard: policy
                .loop_guard
                .then(|| AgentLoopGuard::new(policy.max_agent_turns, false)),
            cancel_flag,
            surface: policy.surface,
            already_asked_to_retry: policy.already_asked_to_retry,
            think_disabled: policy.think_disabled,
            pending_tool_names: HashMap::new(),
            pending_tool_args: HashMap::new(),
            loop_guard_pivot: None,
            calls: Vec::new(),
            compaction_calls: Vec::new(),
            plugin_calls: BTreeMap::new(),
            pending_follow_up: None,
            text_overflow: false,
            output_in_call: false,
            last_call_empty: true,
            turn_messages_seen: false,
            seen: SeenRoundTrips::default(),
            budget_stopped: false,
            heartbeat: policy
                .report_liveness
                .then(|| HeartbeatThrottle::every(heartbeat_interval())),
        }
    }

    /// AGE-401: whether the completion that ended the turn carried nothing.
    /// rig emits each request's `ApiCallUsage` after that request's content,
    /// so at `Done` the request in flight has either produced output since
    /// the last boundary or the last completed request is the final one.
    fn final_completion_is_empty(&self) -> bool {
        !self.output_in_call && self.last_call_empty
    }

    /// The loop guard's reaction to a finished tool call, success or error.
    ///
    /// A loop-guard pivot cancels the in-flight turn: it fires precisely
    /// because the agent is going in circles, so letting the turn run on is
    /// the thing being prevented. (The todo protocol never cancels; its only
    /// follow-up is queued once the stream ends, AGE-151.)
    ///
    /// The pivot is only ever *acted on* once `pending_tool_names` is empty
    /// (AGE-485): the guard is evaluated per individual tool call, but when
    /// the model makes several in parallel, cancelling as soon as the first
    /// or second sibling completes left `run_stream_loop_with` breaking out
    /// before the remaining siblings' `ToolCallResult`/`ToolCallError`
    /// chunks were ever consumed — persisting an assistant `tool_calls`
    /// message with some ids never answered, which every OpenAI-compatible
    /// provider rejects on the next request. Deferring to the end of the
    /// batch still stops the repeating loop; it just does so without
    /// truncating the in-flight batch.
    fn on_tool_completed(&mut self, id: &str) {
        let tool_name = self.pending_tool_names.remove(id).unwrap_or_default();
        let tool_args = self.pending_tool_args.remove(id).unwrap_or_default();

        if let Some(guard) = self.loop_guard.as_mut()
            && let Some(pivot) = guard.on_tool_completed(&tool_name, &tool_args)
        {
            tracing::debug!(pivot = %pivot, "AgentLoopGuard loop detected; deferring cancellation to the end of the batch");
            self.loop_guard_pivot.get_or_insert(pivot);
        }

        if self.pending_tool_names.is_empty()
            && let Some(pivot) = self.loop_guard_pivot.take()
        {
            tracing::debug!(pivot = %pivot, "AgentLoopGuard loop detected; cancelling the turn");
            self.cancel_flag.store(true, Ordering::Relaxed);
            self.pending_follow_up = Some(pivot);
        }
    }

    /// Fold the turn's per-request records into its usage. The records are
    /// the source of truth (cache hit rate is per request); the provider's
    /// aggregate only stands in when none arrived. A compaction's summary
    /// calls go in ahead of the model's own (AGE-683), so the last call is
    /// still the one whose prompt is the context fill, and the line names
    /// the turn's model even when the calls name more than one.
    fn fold_usage(&mut self, aggregate: ApiCallUsage) -> TokenUsage {
        let compaction = std::mem::take(&mut self.compaction_calls);
        if self.calls.is_empty() && compaction.is_empty() {
            let mut usage = TokenUsage::new(aggregate.input_tokens, aggregate.output_tokens);
            usage.cache_read_tokens = aggregate.cache_read_tokens;
            usage.cache_write_tokens = aggregate.cache_write_tokens;
            usage.model = aggregate.model;
            usage.at = aggregate.at;
            usage.duration_ms = aggregate.duration_ms;
            return usage;
        }
        let own = std::mem::take(&mut self.calls);
        if !own.is_empty() {
            let summed = TokenUsage::from_calls(own.clone());
            if summed.input_tokens != aggregate.input_tokens
                || summed.output_tokens != aggregate.output_tokens
            {
                tracing::warn!(
                    summed_input = summed.input_tokens,
                    reported_input = aggregate.input_tokens,
                    summed_output = summed.output_tokens,
                    reported_output = aggregate.output_tokens,
                    "Per-call usage does not sum to the provider's aggregate"
                );
            }
        }
        let turn_model = aggregate.model.clone();
        let own = if own.is_empty() { vec![aggregate] } else { own };
        let mut usage = TokenUsage::from_calls(compaction.into_iter().chain(own).collect());
        if usage.model.is_none() {
            usage.model = turn_model;
        }
        usage
    }

    /// The turn's calls so far as one `TokenUsage`, for a turn that ends
    /// without the provider's aggregate (cancelled, stopped on a spent budget,
    /// or ended on a stream error). Nothing when it made none.
    fn emit_calls_usage(&mut self) {
        let calls: Vec<ApiCallUsage> = std::mem::take(&mut self.compaction_calls)
            .into_iter()
            .chain(std::mem::take(&mut self.calls))
            .collect();
        if !calls.is_empty() {
            (self.emit)(SessionEvent::TokenUsage(TokenUsage::from_calls(calls)));
        }
    }

    /// What to do about a stream-ending error, per the shared policy table
    /// (AGE-244 / D5). The only recovery a turn can carry out itself is the
    /// malformed-tool-call nudge; the rest is logged or left to the frontend.
    fn on_stream_error(&mut self, error: &StreamError) {
        tracing::error!(error = %error.message, kind = ?error.kind, "Stream error");
        if error.kind == StreamErrorKind::BudgetExhausted {
            self.budget_stopped = true;
        }
        match decide_recovery(error.kind, self.surface, 0) {
            RecoveryAction::Retry { .. } if error.kind == StreamErrorKind::Auth => {
                // The Entra token is attached fresh to every request
                // (AGE-245), so an auth rejection is a credential problem with
                // nothing left for the turn to refresh.
                tracing::warn!(
                    "Authentication rejected - check the configured API key/header, or the Entra ID credential (az login, managed identity or service principal)"
                );
            }
            // A transport retry is the surface's own loop (headless
            // `recovery.rs`), driven from the `Error` event after the turn.
            RecoveryAction::Retry { .. } => {}
            RecoveryAction::Nudge => {
                // The cap lives in conversation history, not in a field: the
                // handler is rebuilt for every injected follow-up, so a flag
                // here would reset each time and the retry would never
                // terminate (AGE-150 Defect 2).
                if self.pending_follow_up.is_none() && !self.already_asked_to_retry {
                    let follow_up = if error.kind == StreamErrorKind::UnknownToolCall {
                        tracing::warn!(error = %error.message, "Unknown tool call; asking the model to retry with a real tool");
                        unknown_tool_call_follow_up(&error.message)
                    } else {
                        tracing::warn!(error = %error.message, "Malformed tool-call JSON; asking the model to retry");
                        MALFORMED_TOOL_CALL_FOLLOW_UP.to_string()
                    };
                    self.pending_follow_up = Some(follow_up);
                }
            }
            RecoveryAction::Stop => {}
        }
    }

    /// The turn's round-trips as they streamed by, as its `TurnMessages`,
    /// when rig handed back no record of its own: a cancelled turn
    /// (AGE-864), or one a stall or a connection failure ended (AGE-1438) —
    /// the stall watchdog drops the stream, and a provider error carries
    /// the run's messages only when its last request was recorded
    /// (`failed_run_messages`). A tool call whose result
    /// never arrived is left out, its call with it, so the history the next
    /// request is built from answers every call it holds.
    fn emit_seen_round_trips(&mut self) {
        let seen = std::mem::take(&mut self.seen);
        if !self.turn_messages_seen
            && let Some(messages) = seen.finish()
        {
            self.turn_messages_seen = true;
            (self.emit)(SessionEvent::TurnMessages(messages));
        }
    }

    /// As [`Self::emit_seen_round_trips`], but a `TurnMessages` goes out
    /// even when the turn made no round-trip (an empty list). A cut-off
    /// first call has none, and this event is the owner's signal that the
    /// turn was a recoverable cut-off whose task must stay in the history.
    /// rig's own record wins when it already arrived.
    fn emit_seen_round_trips_always(&mut self) {
        let seen = std::mem::take(&mut self.seen);
        if !self.turn_messages_seen {
            self.turn_messages_seen = true;
            (self.emit)(SessionEvent::TurnMessages(
                seen.finish().unwrap_or_default(),
            ));
        }
    }
}

impl<F: FnMut(SessionEvent)> StreamChunkHandler for SessionStreamHandler<F> {
    fn on_stream_started(&mut self) {
        (self.emit)(SessionEvent::TurnStarted);
    }

    fn on_chunk(&mut self, chunk: Result<StreamChunk>) -> Result<ChunkAction> {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            // The generic `ResponseStream` contract's transport `Err`. rig
            // errors always arrive typed as `StreamChunk::Error` (see
            // `map_stream_result` in llm_service), so this arm is reached by
            // test fixtures modelling a raw stream failure. It ends the turn
            // the same way a typed error does: with an `Error` event the
            // frontend can show, never by propagating out of the loop.
            Err(e) => {
                let error = StreamError::new(StreamErrorKind::Other, e.to_string());
                self.on_stream_error(&error);
                self.emit_calls_usage();
                (self.emit)(SessionEvent::Error(error));
                return Ok(ChunkAction::Break);
            }
        };

        match chunk {
            StreamChunk::Text(text) => {
                if !text.trim().is_empty() {
                    self.output_in_call = true;
                }
                if let Some(guard) = self.loop_guard.as_mut()
                    && !self.text_overflow
                    && guard.on_text_chunk(text.len())
                {
                    self.text_overflow = true;
                    tracing::debug!(
                        "Text-only response exceeded the verbosity limit; a brevity prompt follows the turn"
                    );
                }
                self.seen.text(&text);
                (self.emit)(SessionEvent::Text(text));
            }
            // Liveness only (AGE-453): the stream loop already reset its
            // stall watchdog on the way here. Neither is rendered, and
            // neither counts as output — a call that only thinks and then
            // answers nothing is still the empty completion AGE-401 nudges.
            // A worker's caller hears nothing else while it lasts, so it
            // becomes a rate-limited heartbeat its mapper sends up (AGE-932).
            StreamChunk::Reasoning(_) | StreamChunk::ToolCallDelta => {
                if let Some(heartbeat) = self.heartbeat.as_mut()
                    && heartbeat.due(std::time::Instant::now())
                {
                    (self.emit)(SessionEvent::Delegation(InvokeAgentProgress::Heartbeat));
                }
            }
            StreamChunk::ToolCallStarted { id, name } => {
                self.output_in_call = true;
                self.pending_tool_names.insert(id.clone(), name.clone());
                self.seen.call(id.clone(), name.clone());
                (self.emit)(SessionEvent::ToolCallStarted { id, name });
            }
            StreamChunk::ToolCallInput { id, arguments } => {
                self.pending_tool_args
                    .entry(id.clone())
                    .or_default()
                    .push_str(&arguments);
                self.seen.input(&id, &arguments);
                (self.emit)(SessionEvent::ToolCallInput { id, arguments });
            }
            StreamChunk::ToolCallResult { id, result } => {
                self.seen.result(id.clone(), result.clone());
                // Forward first: the result is always delivered, whatever the
                // protocol decides to queue for after the turn.
                (self.emit)(SessionEvent::ToolCallResult {
                    id: id.clone(),
                    result,
                });
                self.on_tool_completed(&id);
            }
            StreamChunk::ToolCallError { id, error } => {
                if self
                    .pending_tool_names
                    .get(&id)
                    .is_some_and(|name| can_budget_stop(name))
                    && find_budget_exhausted(&error).is_some()
                {
                    self.budget_stopped = true;
                }
                self.seen.result(id.clone(), error.clone());
                (self.emit)(SessionEvent::ToolCallError {
                    id: id.clone(),
                    error,
                });
                self.on_tool_completed(&id);
            }
            StreamChunk::ApprovalRequested {
                id,
                command,
                is_sandboxed,
                detail,
            } => {
                self.output_in_call = true;
                (self.emit)(SessionEvent::ApprovalRequested {
                    id,
                    command,
                    is_sandboxed,
                    detail,
                })
            }
            StreamChunk::ApprovalResolved { id, approved } => {
                (self.emit)(SessionEvent::ApprovalResolved { id, approved })
            }
            StreamChunk::ClarificationRequested { id, questions } => {
                self.output_in_call = true;
                (self.emit)(SessionEvent::ClarificationRequested { id, questions })
            }
            StreamChunk::ApiCallUsage(call) => {
                self.last_call_empty = !self.output_in_call;
                self.output_in_call = false;
                self.calls.push(call.clone());
                (self.emit)(SessionEvent::ApiCallUsage(call));
            }
            StreamChunk::CompactionUsage(call) => {
                self.compaction_calls.push(call.clone());
                (self.emit)(SessionEvent::ApiCallUsage(call));
            }
            StreamChunk::PluginUsage { plugin, call } => {
                self.plugin_calls.entry(plugin).or_default().push(call);
            }
            StreamChunk::TurnUsage(aggregate) => {
                let usage = self.fold_usage(aggregate);
                (self.emit)(SessionEvent::TokenUsage(usage));
            }
            StreamChunk::TurnMessages(messages) => {
                self.turn_messages_seen = true;
                (self.emit)(SessionEvent::TurnMessages(messages));
            }
            StreamChunk::SteerDelivered(text) => {
                self.seen.steer(text.clone());
                (self.emit)(SessionEvent::SteerDelivered(text));
            }
            StreamChunk::Done => {
                if self.final_completion_is_empty() {
                    // The in-turn nudge (`EmptyTurnRetry`) already had its
                    // one attempt; what reaches here is the second silence.
                    let error = StreamError::new(
                        StreamErrorKind::EmptyCompletion,
                        empty_completion_error(self.think_disabled),
                    );
                    self.on_stream_error(&error);
                    self.emit_calls_usage();
                    (self.emit)(SessionEvent::Error(error));
                    return Ok(ChunkAction::Break);
                }
                if self.text_overflow && self.pending_follow_up.is_none() {
                    self.pending_follow_up = Some(BREVITY_FOLLOW_UP.to_string());
                }
                if self.pending_follow_up.is_none() {
                    self.pending_follow_up = self.task_controller.stream_end_follow_up();
                }
                return Ok(ChunkAction::Break);
            }
            StreamChunk::Error(error)
                if is_cut_off_without_answer(&error)
                    && !self.already_asked_to_retry
                    && !self.budget_stopped =>
            {
                // A recoverable cut-off: the turn ends cleanly and the task
                // goes on in a follow-up (AGE-967). The run's round-trips
                // arrived as `TurnMessages` ahead of this chunk.
                tracing::warn!(
                    error = %error.message,
                    "Model ran out of output before answering, after the in-turn retries; \
                     continuing the task in a follow-up"
                );
                self.emit_seen_round_trips_always();
                self.emit_calls_usage();
                // As in the `Done` arm: a follow-up already queued (a
                // loop-guard pivot, which always wins) is not overwritten.
                if self.pending_follow_up.is_none() {
                    self.pending_follow_up = Some(CUT_OFF_FOLLOW_UP.to_string());
                }
                return Ok(ChunkAction::Break);
            }
            StreamChunk::Error(error) => {
                self.on_stream_error(&error);
                // A stall or a connection failure keeps the round-trips the
                // turn completed (AGE-1438); other errors roll back as before.
                if kept_failed_turn_note(error.kind).is_some() {
                    self.emit_seen_round_trips();
                }
                // Every terminal error sends what the turn's calls spent so
                // far, a budget stop included (AGE-903).
                self.emit_calls_usage();
                (self.emit)(SessionEvent::Error(error));
                return Ok(ChunkAction::Break);
            }
        }
        Ok(ChunkAction::Continue)
    }

    fn on_progress(&mut self, progress: InvokeAgentProgress) {
        (self.emit)(match progress {
            InvokeAgentProgress::Swarm(event) => SessionEvent::SwarmEvent(event),
            progress => SessionEvent::Delegation(progress),
        });
    }

    /// A cancelled turn never gets rig's record of it nor the provider's
    /// usage aggregate: the stream is dropped first. What it did and spent
    /// is persisted all the same, from what streamed by (AGE-864), ahead of
    /// the `Cancelled` that makes the owner finish the turn.
    fn on_cancelled(&mut self) {
        self.emit_seen_round_trips();
        self.emit_calls_usage();
        (self.emit)(SessionEvent::Cancelled);
    }

    /// A tool (often a worker's `invoke_agent`) runs in silence: keep the
    /// caller's watchdog fed with the same rate-limited heartbeat (AGE-3598).
    fn on_tool_wait(&mut self) {
        if let Some(heartbeat) = self.heartbeat.as_mut()
            && heartbeat.due(std::time::Instant::now())
        {
            (self.emit)(SessionEvent::Delegation(InvokeAgentProgress::Heartbeat));
        }
    }

    fn on_stream_ended(&mut self) {
        // A stream that ended with calls recorded but no aggregate (AGE-531)
        // still reports what they spent. Empty after any path that already did.
        self.emit_calls_usage();
        // Whatever the turn's plugins spent counts however the turn ended.
        for (plugin, calls) in std::mem::take(&mut self.plugin_calls) {
            (self.emit)(SessionEvent::PluginUsage(TokenUsage {
                plugin: Some(plugin),
                ..TokenUsage::from_calls(calls)
            }));
        }
        (self.emit)(SessionEvent::TurnEnded);
        if self.budget_stopped {
            self.pending_follow_up = None;
        }
        if let Some(prompt) = self.pending_follow_up.take() {
            (self.emit)(SessionEvent::FollowUp(prompt));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::llm_service::StreamChunk;
    use crate::services::{ChunkAction, StreamChunkHandler};

    fn test_policy() -> TurnPolicy {
        TurnPolicy {
            surface: StreamSurface::Headless,
            max_agent_turns: 20,
            loop_guard: true,
            already_asked_to_retry: false,
            think_disabled: false,
            report_liveness: true,
        }
    }

    fn started(id: &str, name: &str) -> StreamChunk {
        StreamChunk::ToolCallStarted {
            id: id.to_string(),
            name: name.to_string(),
        }
    }

    fn result(id: &str) -> StreamChunk {
        StreamChunk::ToolCallResult {
            id: id.to_string(),
            result: "ok".to_string(),
        }
    }

    /// AGE-1439: a `search_web` error that is a typed budget stop ends the
    /// turn like an `invoke_agent` one; another tool's, or another
    /// `search_web` error, does not.
    #[test]
    fn a_search_web_budget_error_marks_the_turn_budget_stopped() {
        let stopped = |name: &str, error: &str| {
            let mut handler = SessionStreamHandler::new(
                |_| {},
                AgentTaskController::new(),
                Arc::new(AtomicBool::new(false)),
                test_policy(),
            );
            handler.on_chunk(Ok(started("c1", name))).unwrap();
            handler
                .on_chunk(Ok(StreamChunk::ToolCallError {
                    id: "c1".into(),
                    error: error.into(),
                }))
                .unwrap();
            handler.budget_stopped
        };
        let typed =
            "Error: search_web: budget_exhausted: Budget spent; the endpoint refused the call";
        assert!(stopped("search_web", typed));
        assert!(stopped("fetch", &typed.replace("search_web", "fetch")));
        assert!(!stopped(
            "read_file",
            &typed.replace("search_web", "read_file")
        ));
        assert!(!stopped(
            "search_web",
            "Error: search_web: Tavily API returned 402 Payment Required: {}"
        ));
    }

    /// AGE-932: a model busy thinking or writing a tool call's arguments
    /// sends one heartbeat per interval, not one per delta — none before
    /// the first interval is up — and it never counts as the call's output.
    #[test]
    fn unrendered_output_sends_one_heartbeat_per_interval() {
        let mut events = Vec::new();
        let mut handler = SessionStreamHandler::new(
            |event| events.push(event),
            AgentTaskController::new(),
            Arc::new(AtomicBool::new(false)),
            test_policy(),
        );
        handler.heartbeat = Some(HeartbeatThrottle::every(std::time::Duration::from_millis(
            50,
        )));
        let deltas = |handler: &mut SessionStreamHandler<_>| {
            for _ in 0..50 {
                handler
                    .on_chunk(Ok(StreamChunk::Reasoning("hmm ".to_string())))
                    .unwrap();
                handler.on_chunk(Ok(StreamChunk::ToolCallDelta)).unwrap();
            }
        };
        deltas(&mut handler);
        std::thread::sleep(std::time::Duration::from_millis(60));
        deltas(&mut handler);
        assert!(!handler.output_in_call, "a heartbeat is not output");
        drop(handler);

        let heartbeats = events
            .iter()
            .filter(|e| matches!(e, SessionEvent::Delegation(InvokeAgentProgress::Heartbeat)))
            .count();
        assert_eq!(heartbeats, 1, "{events:?}");
        assert_eq!(events.len(), 1, "nothing else is emitted: {events:?}");
    }

    /// AGE-3598: a tool running in silence sends a heartbeat when due, and a
    /// turn without liveness reporting sends none.
    #[test]
    fn on_tool_wait_sends_a_heartbeat_only_when_reporting_liveness() {
        let interval = std::time::Duration::from_millis(50);
        let mut events = Vec::new();
        let mut handler = SessionStreamHandler::new(
            |event| events.push(event),
            AgentTaskController::new(),
            Arc::new(AtomicBool::new(false)),
            test_policy(),
        );
        let start = std::time::Instant::now()
            .checked_sub(interval)
            .expect("monotonic clock is past one interval");
        handler.heartbeat = Some(HeartbeatThrottle::starting_at(start, interval));
        handler.on_tool_wait();
        drop(handler);
        assert!(
            matches!(
                events.as_slice(),
                [SessionEvent::Delegation(InvokeAgentProgress::Heartbeat)]
            ),
            "{events:?}"
        );

        let mut events = Vec::new();
        let mut handler = SessionStreamHandler::new(
            |event| events.push(event),
            AgentTaskController::new(),
            Arc::new(AtomicBool::new(false)),
            TurnPolicy {
                report_liveness: false,
                ..test_policy()
            },
        );
        handler.on_tool_wait();
        drop(handler);
        assert!(events.is_empty(), "{events:?}");
    }

    /// AGE-932: a turn nobody listens to for liveness — a root's — emits no
    /// heartbeat, however long its model thinks.
    #[test]
    fn a_root_turn_emits_no_heartbeat() {
        let mut events = Vec::new();
        let mut handler = SessionStreamHandler::new(
            |event| events.push(event),
            AgentTaskController::new(),
            Arc::new(AtomicBool::new(false)),
            TurnPolicy {
                report_liveness: false,
                ..test_policy()
            },
        );
        assert!(handler.heartbeat.is_none());
        for _ in 0..50 {
            handler
                .on_chunk(Ok(StreamChunk::Reasoning("hmm ".to_string())))
                .unwrap();
            handler.on_chunk(Ok(StreamChunk::ToolCallDelta)).unwrap();
        }
        drop(handler);
        assert!(events.is_empty(), "{events:?}");
    }

    /// AGE-864: a turn cancelled mid-loop (the headless stop after
    /// `final_answer`) still hands its owner every answered round-trip and
    /// what its calls spent, ahead of `Cancelled`. A call with no result yet
    /// is left out, never persisted dangling.
    #[test]
    fn cancelled_turn_emits_its_round_trips_and_usage() {
        let mut events = Vec::new();
        let mut handler = SessionStreamHandler::new(
            |event| events.push(event),
            AgentTaskController::new(),
            Arc::new(AtomicBool::new(false)),
            test_policy(),
        );
        let usage = |input| {
            StreamChunk::ApiCallUsage(ApiCallUsage {
                input_tokens: input,
                output_tokens: 5,
                ..ApiCallUsage::default()
            })
        };
        for chunk in [
            StreamChunk::Text("Looking.".to_string()),
            started("a", "read_file"),
            StreamChunk::ToolCallInput {
                id: "a".to_string(),
                arguments: "{\"path\":\"x\"}".to_string(),
            },
            usage(100),
            result("a"),
            started("b", "final_answer"),
            usage(200),
            result("b"),
            started("c", "list_directory"),
        ] {
            handler.on_chunk(Ok(chunk)).unwrap();
        }
        handler.on_cancelled();
        drop(handler);

        let tail: Vec<&SessionEvent> = events.iter().rev().take(3).rev().collect();
        let SessionEvent::TurnMessages(messages) = tail[0] else {
            panic!("round-trips first: {tail:?}");
        };
        let SessionEvent::TokenUsage(spent) = tail[1] else {
            panic!("then usage: {tail:?}");
        };
        assert!(matches!(tail[2], SessionEvent::Cancelled), "{tail:?}");
        assert_eq!((spent.input_tokens, spent.output_tokens), (300, 10));

        assert_eq!(messages.len(), 4, "{messages:?}");
        let calls: Vec<(String, serde_json::Value)> = messages
            .iter()
            .filter_map(|m| match m {
                Message::Assistant(rig_core::message::AssistantMessage { content, .. }) => {
                    Some(content.iter())
                }
                _ => None,
            })
            .flatten()
            .filter_map(|c| match c {
                AssistantContent::ToolCall(call) => Some((
                    call.function.name.to_string(),
                    call.function.arguments_value(),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            calls,
            [
                ("read_file".to_string(), serde_json::json!({ "path": "x" })),
                // rig 0.46 keeps a call's arguments as an object: an
                // empty argument string is `{}` (AGE-1151).
                ("final_answer".to_string(), serde_json::json!({})),
            ]
        );
        let Message::Assistant(rig_core::message::AssistantMessage { content, .. }) = &messages[0]
        else {
            panic!("{messages:?}");
        };
        assert!(matches!(&content[0], AssistantContent::Text(t) if t.text == "Looking."));
    }

    /// AGE-989: a turn that ends on a stream error still reports what its
    /// completed calls spent, ahead of `Error`.
    #[test]
    fn a_turn_ending_on_a_stream_error_still_sends_its_calls_usage() {
        let mut events = Vec::new();
        let mut handler = SessionStreamHandler::new(
            |event| events.push(event),
            AgentTaskController::new(),
            Arc::new(AtomicBool::new(false)),
            test_policy(),
        );
        for input in [100, 200] {
            handler
                .on_chunk(Ok(StreamChunk::ApiCallUsage(ApiCallUsage {
                    input_tokens: input,
                    output_tokens: 5,
                    ..ApiCallUsage::default()
                })))
                .unwrap();
        }
        let error = StreamError::new(StreamErrorKind::ProviderStatus(400), "bad request");
        handler.on_chunk(Ok(StreamChunk::Error(error))).unwrap();
        handler.on_stream_ended();
        drop(handler);

        let tail: Vec<&SessionEvent> = events.iter().rev().take(3).rev().collect();
        let SessionEvent::TokenUsage(spent) = tail[0] else {
            panic!("usage first: {tail:?}");
        };
        assert_eq!((spent.input_tokens, spent.output_tokens), (300, 10));
        assert!(matches!(tail[1], SessionEvent::Error(_)), "{tail:?}");
        assert!(matches!(tail[2], SessionEvent::TurnEnded), "{tail:?}");
    }

    fn usage_call(input: u32) -> StreamChunk {
        StreamChunk::ApiCallUsage(ApiCallUsage {
            input_tokens: input,
            output_tokens: 5,
            ..ApiCallUsage::default()
        })
    }

    fn usage_events(events: &[SessionEvent]) -> Vec<(u32, u32)> {
        events
            .iter()
            .filter_map(|e| match e {
                SessionEvent::TokenUsage(u) => Some((u.input_tokens, u.output_tokens)),
                _ => None,
            })
            .collect()
    }

    /// AGE-531: a stream that ends with no error, cancel or aggregate still
    /// reports its calls, ahead of `TurnEnded`.
    #[test]
    fn a_stream_ending_without_an_aggregate_sends_its_calls_usage() {
        let mut events = Vec::new();
        let mut handler = SessionStreamHandler::new(
            |event| events.push(event),
            AgentTaskController::new(),
            Arc::new(AtomicBool::new(false)),
            test_policy(),
        );
        for input in [100, 200] {
            handler.on_chunk(Ok(usage_call(input))).unwrap();
        }
        handler.on_stream_ended();
        drop(handler);
        let tail: Vec<&SessionEvent> = events.iter().rev().take(2).rev().collect();
        assert!(matches!(tail[0], SessionEvent::TokenUsage(_)), "{tail:?}");
        assert!(matches!(tail[1], SessionEvent::TurnEnded), "{tail:?}");
        assert_eq!(usage_events(&events), [(300, 10)]);
    }

    /// AGE-531: usage is sent once per turn. An aggregate that arrived has
    /// consumed the calls, so a later cancel, error or stream end adds none.
    #[test]
    fn usage_is_never_sent_twice_for_one_turn() {
        for end in ["cancel", "error"] {
            let mut events = Vec::new();
            let mut handler = SessionStreamHandler::new(
                |event| events.push(event),
                AgentTaskController::new(),
                Arc::new(AtomicBool::new(false)),
                test_policy(),
            );
            handler.on_chunk(Ok(usage_call(100))).unwrap();
            handler
                .on_chunk(Ok(StreamChunk::TurnUsage(ApiCallUsage {
                    input_tokens: 100,
                    output_tokens: 5,
                    ..ApiCallUsage::default()
                })))
                .unwrap();
            if end == "cancel" {
                handler.on_cancelled();
            } else {
                let error = StreamError::new(StreamErrorKind::ProviderStatus(400), "bad");
                handler.on_chunk(Ok(StreamChunk::Error(error))).unwrap();
            }
            handler.on_stream_ended();
            drop(handler);
            assert_eq!(usage_events(&events), [(100, 5)], "{end}: {events:?}");
        }
    }

    /// AGE-531: a cancelled turn sends its calls once, ahead of `TurnEnded`.
    #[test]
    fn a_cancelled_turn_sends_its_calls_usage_once_before_turn_ended() {
        let mut events = Vec::new();
        let mut handler = SessionStreamHandler::new(
            |event| events.push(event),
            AgentTaskController::new(),
            Arc::new(AtomicBool::new(false)),
            test_policy(),
        );
        for input in [100, 200] {
            handler.on_chunk(Ok(usage_call(input))).unwrap();
        }
        handler.on_cancelled();
        handler.on_stream_ended();
        drop(handler);
        assert_eq!(usage_events(&events), [(300, 10)]);
        let usage_at = events
            .iter()
            .position(|e| matches!(e, SessionEvent::TokenUsage(_)))
            .unwrap();
        let ended_at = events
            .iter()
            .position(|e| matches!(e, SessionEvent::TurnEnded))
            .unwrap();
        assert!(usage_at < ended_at, "{events:?}");
    }

    /// AGE-531: the empty-completion error sends the calls' usage ahead of
    /// `Error`, like every other terminal error, never after it.
    #[test]
    fn an_empty_completion_error_sends_its_calls_usage_before_the_error() {
        let mut events = Vec::new();
        let mut handler = SessionStreamHandler::new(
            |event| events.push(event),
            AgentTaskController::new(),
            Arc::new(AtomicBool::new(false)),
            test_policy(),
        );
        handler.on_chunk(Ok(usage_call(100))).unwrap();
        handler.on_chunk(Ok(StreamChunk::Done)).unwrap();
        handler.on_stream_ended();
        drop(handler);
        assert_eq!(usage_events(&events), [(100, 5)], "{events:?}");
        let usage_at = events
            .iter()
            .position(|e| matches!(e, SessionEvent::TokenUsage(_)))
            .unwrap();
        let error_at = events
            .iter()
            .position(|e| matches!(e, SessionEvent::Error(_)))
            .expect("the empty completion ends in an Error");
        assert!(usage_at < error_at, "{events:?}");
    }

    /// A turn that ends on its own keeps rig's record; nothing is rebuilt.
    #[test]
    fn rigs_record_wins_over_the_rebuilt_one() {
        let mut events = Vec::new();
        let mut handler = SessionStreamHandler::new(
            |event| events.push(event),
            AgentTaskController::new(),
            Arc::new(AtomicBool::new(false)),
            test_policy(),
        );
        handler.on_chunk(Ok(started("a", "read_file"))).unwrap();
        handler.on_chunk(Ok(result("a"))).unwrap();
        handler
            .on_chunk(Ok(StreamChunk::TurnMessages(vec![Message::assistant(
                "rig",
            )])))
            .unwrap();
        handler.on_cancelled();
        drop(handler);
        let records = events
            .iter()
            .filter(|e| matches!(e, SessionEvent::TurnMessages(_)))
            .count();
        assert_eq!(records, 1);
    }

    /// A stream error after rig's record of the turn (a provider error's
    /// `failed_run_messages`): rig's record wins, nothing is rebuilt and
    /// nothing is sent twice (AGE-1438).
    #[test]
    fn rigs_record_wins_over_the_rebuilt_one_on_an_error() {
        let mut events = Vec::new();
        let mut handler = SessionStreamHandler::new(
            |event| events.push(event),
            AgentTaskController::new(),
            Arc::new(AtomicBool::new(false)),
            test_policy(),
        );
        handler.on_chunk(Ok(started("a", "read_file"))).unwrap();
        handler.on_chunk(Ok(result("a"))).unwrap();
        let rig = vec![Message::assistant("rig")];
        handler
            .on_chunk(Ok(StreamChunk::TurnMessages(rig.clone())))
            .unwrap();
        handler
            .on_chunk(Ok(StreamChunk::Error(StreamError::new(
                StreamErrorKind::Transport,
                "error sending request",
            ))))
            .unwrap();
        handler.on_stream_ended();
        drop(handler);
        let records: Vec<&Vec<Message>> = events
            .iter()
            .filter_map(|e| match e {
                SessionEvent::TurnMessages(messages) => Some(messages),
                _ => None,
            })
            .collect();
        assert_eq!(records, [&rig], "{events:?}");
    }

    /// Without rig's record, a stall or a connection failure sends the
    /// round-trips the turn completed, ahead of its `Error`; any other
    /// error sends none, and the turn rolls back as before (AGE-1438).
    #[test]
    fn only_a_kept_error_sends_the_rebuilt_record() {
        for (kind, kept) in [
            (StreamErrorKind::Stalled, true),
            (StreamErrorKind::Transport, true),
            (StreamErrorKind::Auth, false),
            (StreamErrorKind::ProviderStatus(500), false),
            (StreamErrorKind::Other, false),
        ] {
            let mut events = Vec::new();
            let mut handler = SessionStreamHandler::new(
                |event| events.push(event),
                AgentTaskController::new(),
                Arc::new(AtomicBool::new(false)),
                test_policy(),
            );
            handler.on_chunk(Ok(started("a", "read_file"))).unwrap();
            handler.on_chunk(Ok(result("a"))).unwrap();
            handler
                .on_chunk(Ok(StreamChunk::Error(StreamError::new(kind, "boom"))))
                .unwrap();
            handler.on_stream_ended();
            drop(handler);
            let record_at = events
                .iter()
                .position(|e| matches!(e, SessionEvent::TurnMessages(_)));
            let error_at = events
                .iter()
                .position(|e| matches!(e, SessionEvent::Error(_)))
                .unwrap();
            assert_eq!(record_at.is_some(), kept, "{kind:?}: {events:?}");
            assert!(record_at.is_none_or(|at| at < error_at), "{events:?}");
        }
    }

    /// AGE-485: three parallel tool calls, the first two identical (name and
    /// arguments), which is exactly what trips `AgentLoopGuard`'s repeat-call
    /// pivot on the second one's completion. The turn must not cancel until
    /// the third (unrelated) sibling's result has also been consumed —
    /// cancelling the moment the pivot is detected would leave call 3's
    /// `ToolCallResult` chunk unread and its id unanswered in the persisted
    /// history.
    #[test]
    fn loop_guard_pivot_waits_for_the_whole_batch() {
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let mut handler = SessionStreamHandler::new(
            |_event| {},
            AgentTaskController::new(),
            cancel_flag.clone(),
            test_policy(),
        );

        for (id, name) in [("1", "read_file"), ("2", "read_file"), ("3", "list_dir")] {
            handler.on_chunk(Ok(started(id, name))).unwrap();
            handler
                .on_chunk(Ok(StreamChunk::ToolCallInput {
                    id: id.to_string(),
                    arguments: "{\"path\":\"/tmp\"}".to_string(),
                }))
                .unwrap();
        }

        assert!(matches!(
            handler.on_chunk(Ok(result("1"))).unwrap(),
            ChunkAction::Continue
        ));
        assert!(
            !cancel_flag.load(Ordering::Relaxed),
            "no pivot yet: only one call has completed"
        );

        assert!(matches!(
            handler.on_chunk(Ok(result("2"))).unwrap(),
            ChunkAction::Continue
        ));
        assert!(
            !cancel_flag.load(Ordering::Relaxed),
            "pivot detected on call 2, but call 3 is still in flight — must not cancel yet"
        );

        assert!(matches!(
            handler.on_chunk(Ok(result("3"))).unwrap(),
            ChunkAction::Continue
        ));
        assert!(
            cancel_flag.load(Ordering::Relaxed),
            "the batch is done and the pivot fired during it — now it must cancel"
        );
    }

    /// A pivot that never fires (all three calls distinct) leaves the turn
    /// running: the deferred-cancel change must not turn every batch into a
    /// cancellation.
    #[test]
    fn no_pivot_no_cancel() {
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let mut handler = SessionStreamHandler::new(
            |_event| {},
            AgentTaskController::new(),
            cancel_flag.clone(),
            test_policy(),
        );

        for (id, name) in [("1", "read_file"), ("2", "list_dir"), ("3", "grep")] {
            handler.on_chunk(Ok(started(id, name))).unwrap();
            handler
                .on_chunk(Ok(StreamChunk::ToolCallInput {
                    id: id.to_string(),
                    arguments: "{}".to_string(),
                }))
                .unwrap();
            handler.on_chunk(Ok(result(id))).unwrap();
        }

        assert!(!cancel_flag.load(Ordering::Relaxed));
    }

    /// AGE-497: a hallucinated tool name (`web_search` for `search_web`)
    /// used to fall into `StreamErrorKind::Other`, which only ever `Stop`s —
    /// the turn ended outright instead of asking the model to retry with a
    /// real tool name.
    #[test]
    fn unknown_tool_call_queues_a_corrective_follow_up_instead_of_stopping() {
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let events_clone = events.clone();
        let mut handler = SessionStreamHandler::new(
            move |event| events_clone.lock().unwrap().push(event),
            AgentTaskController::new(),
            cancel_flag,
            test_policy(),
        );

        let error = StreamError::new(
            StreamErrorKind::UnknownToolCall,
            "UnknownToolCall: model attempted to call unknown or disallowed tool `web_search`. \
             Available tools: [\"search_web\"]. Allowed tools for this turn: [\"search_web\"]"
                .to_string(),
        );
        handler.on_chunk(Ok(StreamChunk::Error(error))).unwrap();
        handler.on_stream_ended();

        let events = events.lock().unwrap();
        let follow_up = events
            .iter()
            .find_map(|event| match event {
                SessionEvent::FollowUp(prompt) => Some(prompt.clone()),
                _ => None,
            })
            .expect("an unknown-tool-call error must queue a corrective follow-up, not just stop");
        assert!(follow_up.contains("web_search"));
        assert!(follow_up.contains("search_web"));
    }
}
