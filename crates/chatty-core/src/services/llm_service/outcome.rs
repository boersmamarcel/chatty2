use super::*;

/// Classify a provider's failure: a malformed reply, a turn cut off with no
/// answer, or a transport failure. The HTTP status and a budget refusal are
/// read first, by [`classify_streaming_error`].
fn classify_provider_failure(kind: ErrorKind, message: &str) -> StreamErrorKind {
    match kind {
        // A malformed tool call surfaces from rig as a JSON parse failure on
        // the provider's response, not an HTTP status.
        ErrorKind::Json => StreamErrorKind::MalformedToolCall,
        // rig ends a run whose last turn answered nothing *and* was cut off
        // (at the output cap, or by a content filter) with this error. It is
        // an empty completion, not a transport failure: re-running the turn
        // hits the same cap, so headless must stop rather than retry it five
        // times (AGE-936). The in-turn retry (`EmptyTurnRetry`) had its go.
        _ if message.contains(NO_ANSWER_CUT_OFF) => StreamErrorKind::EmptyCompletion,
        ErrorKind::Cancelled => StreamErrorKind::Other,
        _ => StreamErrorKind::Transport,
    }
}

/// What rig's error says when a run's last turn produced no answer and its
/// provider cut it off. This matches rig-core 0.46's error text
/// (`FinishReason::no_answer_message`) verbatim and must be revisited on
/// every rig bump: rig has no typed variant for it. The session test
/// `a_capped_turn_with_no_answer_stops_without_a_loop` drives the real error
/// through this, so a rig that rewords it fails there.
const NO_ANSWER_CUT_OFF: &str = "produced no answer and stopped with finish_reason=";

/// The cut-off error's text when the request filled the model's configured
/// window: rig's "raise max_tokens" would send the reader the wrong way.
/// It keeps rig's own phrase, so [`is_cut_off_without_answer`] (and the
/// follow-up it leads to) still holds (AGE-967).
pub const WINDOW_EXHAUSTED_ERROR: &str = "the model produced no answer and stopped with \
     finish_reason=Length: the context window is exhausted — the request left the reply less \
     than 1024 tokens, so raising max_tokens cannot help; the history has to shrink";

/// Whether `error` is a run rig ended because its last turn ran out of
/// output (`finish_reason=Length`) before it answered anything, after the
/// in-turn cut-off ladder (`EmptyTurnRetry`, AGE-967) was spent. A content
/// filter's cut-off is not one: continuing would only meet the filter again.
pub fn is_cut_off_without_answer(error: &StreamError) -> bool {
    error.kind == StreamErrorKind::EmptyCompletion
        && error
            .message
            .contains(&format!("{NO_ANSWER_CUT_OFF}Length"))
}

/// Appended to a turn's answer when the run ended on a model call the
/// provider cut off at its output cap (`finish_reason: length`) and the text
/// was accepted as the answer — the retry in `EmptyTurnRetry` was already
/// spent (AGE-936). Without it a worker's partial answer reaches its leader,
/// and a human, as a complete success. The cap is not named: the hosted
/// egress may lower a call's `max_tokens` on its way out, so chatty does not
/// know the number that applied.
pub const TRUNCATION_NOTE: &str =
    "\n\n[Note: this answer was cut off at the output limit and may be incomplete.]";

/// The typed `budget_exhausted` text for a provider's `402` refusal on a
/// spent budget (AGE-903), read from its status and body.
fn budget_refusal(err: &PromptError) -> Option<String> {
    endpoint_refusal(
        err.provider_response_status()?.as_u16(),
        err.provider_response_body()?,
    )
}

/// Classify the error that ends rig's stream (AGE-244 / D5) into a
/// [`StreamErrorKind`], using the HTTP status the provider returned when
/// there is one.
pub(super) fn classify_streaming_error(err: &PromptError) -> StreamErrorKind {
    if budget_refusal(err).is_some() {
        return StreamErrorKind::BudgetExhausted;
    }
    if let Some(status) = err.provider_response_status() {
        return match status.as_u16() {
            401 | 403 => StreamErrorKind::Auth,
            429 => StreamErrorKind::RateLimited,
            code => StreamErrorKind::ProviderStatus(code),
        };
    }
    match err {
        PromptError::Provider(error) => {
            classify_provider_failure(rig_core::ErrorReport::from(error).kind, &error.to_string())
        }
        PromptError::Report(report) => classify_provider_failure(report.kind, &report.message),
        // A one-token tool-name mistake (AGE-497): worth a nudge, not an
        // outright stop, since rig's own error text already lists the
        // available/allowed tools the model can retry with.
        PromptError::UnknownToolCall { .. } => StreamErrorKind::UnknownToolCall,
        // Exhausted its turn budget, or was cancelled: neither is a
        // provider transport failure, and neither is worth a nudge.
        _ => StreamErrorKind::Other,
    }
}

/// Start one rig run of `agent` on `history` and `prompt` under `budget`,
/// with the hooks every run of `stream_prompt` carries.
#[allow(clippy::too_many_arguments)]
pub(super) fn start_run(
    agent: &rig_agent::agent::Agent,
    concurrency: usize,
    history: Vec<Message>,
    prompt: Message,
    budget: TurnBudget,
    rounds: RoundLimit,
    cut_offs: &CutOffCalls,
    todos: &TodoReminder,
    steer: Option<&SteerHook>,
) -> rig_agent::agent::StreamingResult {
    // A delegation whose worker never started ends the run (AGE-822), and
    // so does one that came back with a spent budget (AGE-903). A tool call
    // whose arguments never parsed ends it too, for `stream_prompt` to
    // answer (AGE-983).
    let runner = budget.apply(agent.prompt(prompt).history(history));
    // A message the user sends meanwhile lands at the next step (AGE-2329);
    // a turn without an inbox keeps it queued for after the turn.
    let runner = match steer {
        Some(hook) => runner.add_hook(hook.clone()),
        None => runner,
    };
    runner
        .tool_concurrency(concurrency)
        .add_hook(StopOnWorkerStartFailure)
        .add_hook(StopOnBudgetExhausted)
        // A `[swarm.rounds]` cap (AGE-910); a no-op without one.
        .add_hook(rounds)
        .add_hook(cut_offs.clone())
        // The mid-turn todo reminder (AGE-2189); quiet for an agent that
        // is not offered `write_todos`.
        .add_hook(todos.clone())
        .stream()
}

/// Map one line of the agent's stream — an item, or the transport `Err` that
/// ends it — into the chunks it produces, and whether the caller should stop
/// reading further items.
pub(super) fn map_stream_result(
    item: Result<MultiTurnStreamItem, PromptError>,
    semantics: UsageSemantics,
) -> (Vec<StreamChunk>, bool) {
    match item {
        Ok(item) => (map_item(item, semantics), false),
        Err(e) => {
            let kind = classify_streaming_error(&e);
            (
                vec![StreamChunk::Error(StreamError::new(
                    kind,
                    describe_streaming_error(&e),
                ))],
                true,
            )
        }
    }
}

/// Whether rig ended the run because a provider's response stream closed
/// before its end-of-stream marker (`[DONE]`, a `finish_reason`, Ollama's
/// `done: true`).
fn is_truncated_stream(err: &PromptError) -> bool {
    match err {
        PromptError::Provider(ProviderError::Truncated) => true,
        PromptError::Report(report) => report.message == ProviderError::Truncated.to_string(),
        _ => false,
    }
}

/// The error text shown to the user: rig's own, except for a stream cut
/// short, whose wording names rig internals rather than what happened.
fn describe_streaming_error(err: &PromptError) -> String {
    if let Some(refusal) = budget_refusal(err) {
        return refusal;
    }
    let raw = err.to_string();
    if is_truncated_stream(err) {
        format!(
            "The connection to the model provider closed before the reply finished. \
             This is usually a network, VPN/proxy or provider-side interruption; try again. \
             ({raw})"
        )
    } else {
        raw
    }
}

/// Shown when a run's tool-free last call asked for a tool instead of
/// answering and produced no text of its own.
pub const BUDGET_SPENT_NOTE: &str = "[Stopped: this response's turn or time budget is spent and \
     tools were disabled for a final answer, but the model asked for another tool call instead \
     of answering.]";

/// The normal end of a run whose tool-free wrap-up call asked for a tool
/// anyway (see [`crate::services::turn_budget`]): rig reports it as
/// `MaxTurns` (a tool call left in the reasoning channel trips
/// `EmptyTurnRetry` into one call past the budget; "reached max turns
/// limit: 51" under `--max-agent-turns 50`) or as the budget hook's own
/// stop. Either way the model had its last word, so the run ends with it:
/// rig's record of this run's messages (past the `history_len` it started
/// with), a note when the last call gave no text, then `Done`. `None` for
/// every other error.
pub(super) fn budget_spent_end(
    err: &PromptError,
    history_len: usize,
    text_in_last_call: bool,
) -> Option<Vec<StreamChunk>> {
    let history: &[Message] = match err {
        PromptError::MaxTurns { chat_history, .. } => chat_history,
        PromptError::Cancelled {
            chat_history,
            reason,
        } if reason == WRAP_UP_TOOL_CALL_STOP => chat_history,
        _ => return None,
    };
    warn!(error = %err, "Budget spent on a call that asked for a tool; ending the run normally");
    let mut chunks = Vec::new();
    if let Some(messages) = history.get(history_len..).filter(|m| !m.is_empty()) {
        chunks.push(StreamChunk::TurnMessages(split_steered(messages.to_vec())));
    }
    if !text_in_last_call {
        chunks.push(StreamChunk::Text(BUDGET_SPENT_NOTE.to_string()));
    }
    chunks.push(StreamChunk::Done);
    Some(chunks)
}

/// The end of a run whose `invoke_agent` call could not start its worker
/// (see [`crate::services::worker_start`]): the run's messages so far, the
/// card the hook stopped it with as its text — after a blank line when the
/// last call already said something — then `Done`. A normal end, not an
/// error: the card is the answer, which the user reads and a sub-leader's
/// caller is handed. `None` for every other error.
pub(super) fn worker_start_end(
    err: &PromptError,
    history_len: usize,
    text_in_last_call: bool,
) -> Option<Vec<StreamChunk>> {
    let PromptError::Cancelled {
        chat_history,
        reason,
    } = err
    else {
        return None;
    };
    let card = reason.strip_prefix(WORKER_START_STOP)?;
    let mut chunks = Vec::new();
    if let Some(messages) = chat_history.get(history_len..).filter(|m| !m.is_empty()) {
        chunks.push(StreamChunk::TurnMessages(split_steered(messages.to_vec())));
    }
    let separator = if text_in_last_call { "\n\n" } else { "" };
    chunks.push(StreamChunk::Text(format!("{separator}{card}")));
    chunks.push(StreamChunk::Done);
    Some(chunks)
}

/// The end of a run whose `invoke_agent` call came back with a spent budget
/// (see [`crate::services::budget_stop`]): as [`worker_start_end`], with the
/// final message the hook wrote — no model call — as the run's text.
pub(super) fn budget_stop_end(
    err: &PromptError,
    history_len: usize,
    text_in_last_call: bool,
) -> Option<Vec<StreamChunk>> {
    let PromptError::Cancelled {
        chat_history,
        reason,
    } = err
    else {
        return None;
    };
    let message = reason.strip_prefix(BUDGET_STOP)?;
    let mut chunks = Vec::new();
    if let Some(messages) = chat_history.get(history_len..).filter(|m| !m.is_empty()) {
        chunks.push(StreamChunk::TurnMessages(split_steered(messages.to_vec())));
    }
    let separator = if text_in_last_call { "\n\n" } else { "" };
    chunks.push(StreamChunk::Text(format!("{separator}{message}")));
    chunks.push(StreamChunk::Done);
    Some(chunks)
}
