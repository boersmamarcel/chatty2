use super::*;

/// How many of a leader's tool calls in one response run at once.
///
/// Only a delegating agent gets more than one: the calls it runs side by
/// side are `invoke_agent`s, each a worker in its own process, and the
/// broker's per-endpoint budget (ADR-0011 C6) still bounds what reaches the
/// model server. Any other agent's tools touch one workspace and one approval
/// queue, so they stay in call order.
const MAX_PARALLEL_DELEGATIONS: usize = 4;

fn tool_concurrency(agent: &AgentClient) -> usize {
    if agent.delegator().is_some() {
        MAX_PARALLEL_DELEGATIONS
    } else {
        1
    }
}

/// Stream a prompt with an agent
///
/// # Arguments
/// * `agent` - The agent client to use
/// * `history` - Previous conversation messages, moved into rig's `.history(..)`
/// * `contents` - The user content to send
/// * `approval_rx` - Optional receiver for approval notifications
/// * `resolution_rx` - Optional receiver for approval resolution notifications
/// * `clarification_rx` - Optional receiver for clarifying-question notifications
/// * `turn_budget` - The tool-turn budget of this call (`TurnBudget::new(max_agent_turns)`
///   unless the caller runs it as one pass of a longer run)
///
/// # Returns
/// The response stream. The caller already owns the `Vec<Message>` it built
/// for `history` and the `UserContent` it built for `contents`, so this no
/// longer hands back the `Message` it assembled from the latter.
pub async fn stream_prompt(
    agent: &AgentClient,
    history: Vec<Message>,
    contents: Vec<UserContent>,
    approval_rx: Option<mpsc::UnboundedReceiver<ApprovalNotification>>,
    resolution_rx: Option<mpsc::UnboundedReceiver<ApprovalResolution>>,
    clarification_rx: Option<mpsc::UnboundedReceiver<ClarificationNotification>>,
    turn_budget: TurnBudget,
) -> Result<ResponseStream> {
    stream_prompt_steered(
        agent,
        history,
        contents,
        approval_rx,
        resolution_rx,
        clarification_rx,
        turn_budget,
        None,
    )
    .await
}

/// [`stream_prompt`] for a turn that takes in the messages the user sends
/// while it runs (AGE-2329): `steer`'s inbox is read at each step, and a
/// message waiting there is sent before the next model call, as a user
/// message, announced by [`StreamChunk::SteerDelivered`]. `None` is
/// [`stream_prompt`]: such messages wait for the turn to end.
#[allow(clippy::too_many_arguments)]
pub async fn stream_prompt_steered(
    agent: &AgentClient,
    history: Vec<Message>,
    contents: Vec<UserContent>,
    approval_rx: Option<mpsc::UnboundedReceiver<ApprovalNotification>>,
    resolution_rx: Option<mpsc::UnboundedReceiver<ApprovalResolution>>,
    clarification_rx: Option<mpsc::UnboundedReceiver<ClarificationNotification>>,
    turn_budget: TurnBudget,
    steer: Option<Steer>,
) -> Result<ResponseStream> {
    // A model switch mid-conversation (history built for a vision model, now
    // sent to a text-only one) or an image-producing tool result would
    // otherwise reach a model configured as text-only as-is and come back as
    // a raw 400 (e.g. "At most 0 image(s) may be provided") instead of
    // something the model or the user can act on. Strip images up front and
    // tell the model instead. This trusts `ModelConfig::supports_images`: a
    // text-only model wrongly flagged `true` (OpenRouter's blanket default)
    // still sends its images, and a vision model flagged `false` loses them.
    let (history, contents) = strip_unsupported_images(history, contents, agent.supports_images());
    let user_message = Message::User { content: contents };
    let semantics = agent.provider().usage_semantics();
    let model = agent.model_ref();
    let context_shaper = agent.context_shaper().clone();
    let history_len = history.len();
    let request_recorder = agent.request_recorder().clone();
    request_recorder.clear();
    let plugin_usage = agent.plugin_usage().to_vec();

    // The turn budget sets rig's call cap (the tool turns plus one tool-free
    // wrap-up call) and tells the model how many tool turns it has left.
    // A leader that asks for several delegations in one response gets them
    // run side by side; every other agent keeps its tools in call order.
    // A budget stop belongs to the run it happened in: a new run may
    // delegate again, and is refused again if the budget is still spent.
    if let Some(delegator) = agent.delegator() {
        delegator.clear_budget_stop();
    }
    let rig_agent = agent.agent.clone();
    let images_refused = agent.images_refused();
    let round_limit = agent.round_limit().clone();
    let concurrency = tool_concurrency(agent);
    let cut_offs = CutOffCalls::default();
    let todo_reminder = TodoReminder(agent.task_controller());
    let mut steer_hook = steer.clone().map(SteerHook::new);
    let mut agent_stream = start_run(
        &rig_agent,
        concurrency,
        history,
        user_message,
        turn_budget,
        round_limit.clone(),
        &cut_offs,
        &todo_reminder,
        steer_hook.as_ref(),
    );

    // A caller that does not wire a channel is treated the same as one whose
    // sender already dropped: `recv()` resolves to `None` immediately, which
    // disables that `select!` arm for the rest of the stream.
    let mut approval_rx = approval_rx.unwrap_or_else(|| mpsc::unbounded_channel().1);
    let mut resolution_rx = resolution_rx.unwrap_or_else(|| mpsc::unbounded_channel().1);
    let mut clarification_rx = clarification_rx.unwrap_or_else(|| mpsc::unbounded_channel().1);

    let stream: ResponseStream = Box::pin(async_stream::stream! {
        // Whether the model call in flight has said anything yet.
        let mut text_in_last_call = false;
        // Whether the latest model call ended at the output cap (AGE-936).
        let mut last_call_cut_off = false;
        let mut clock = UsageClock::new(model);
        // A cut-off tool call answered in-run (AGE-983): how many this turn,
        // the model calls spent so far (for the continued run's budget), the
        // text and the arguments of the call in flight, and the messages of
        // the runs before the current one, which its final record lacks.
        let mut recoveries = 0;
        let mut calls = 0;
        let mut said = String::new();
        let mut arguments = ArgumentTail::default();
        let mut earlier_runs: Vec<Message> = Vec::new();
        let mut image_refusals = 0;
        loop {
            tokio::select! {
                item = agent_stream.next() => {
                    // A compaction runs in the hook ahead of a model call, so
                    // its summary call has finished by the time anything that
                    // call produces arrives (AGE-683).
                    for call in context_shaper.take_compaction_usage() {
                        clock.exclude(&call);
                        yield Ok(StreamChunk::CompactionUsage(call));
                    }
                    // A plugin's calls ran inside a tool, which has returned
                    // by the time anything after it arrives; the last ones
                    // are drained by the end of the stream (`None`).
                    for (plugin, usage) in &plugin_usage {
                        for call in usage.take() {
                            yield Ok(StreamChunk::PluginUsage { plugin: plugin.clone(), call });
                        }
                    }
                    match item {
                        Some(result) => {
                            // A cut-off call this turn can no longer answer
                            // ends it as a malformed tool call.
                            let mut cut_unanswered = false;
                            if result.is_err()
                                && let Some(cut) = cut_offs.take()
                            {
                                // A call whose arguments never parsed, which
                                // `CutOffCalls` failed the run on.
                                warn!(
                                    tool = %cut.tool,
                                    reason = %cut.reason,
                                    finish_reason = "not length: tool_calls, stop, unknown or none",
                                    argument_chars = arguments.chars(),
                                    argument_tail = %arguments.tail(),
                                    recovery = recoveries + 1,
                                    max = MAX_CUT_OFF_RECOVERIES,
                                    "Tool call cut off before its arguments were complete"
                                );
                                let sent = if recoveries < MAX_CUT_OFF_RECOVERIES {
                                    request_recorder.take()
                                } else {
                                    None
                                };
                                if let Some(sent) = sent {
                                    recoveries += 1;
                                    calls += 1;
                                    let id = format!("call_cut_off_{}", uuid::Uuid::new_v4().simple());
                                    let (call, result) = cut.messages(&id, &said);
                                    for chunk in [
                                        StreamChunk::ToolCallStarted { id: id.clone(), name: cut.tool.clone() },
                                        StreamChunk::ToolCallInput { id: id.clone(), arguments: "{}".to_string() },
                                        StreamChunk::ToolCallError { id, error: cut.tool_result() },
                                    ] {
                                        yield Ok(chunk);
                                    }
                                    text_in_last_call = false;
                                    last_call_cut_off = false;
                                    said.clear();
                                    arguments.clear();
                                    earlier_runs = sent.get(history_len..).unwrap_or_default().to_vec();
                                    earlier_runs.push(call.clone());
                                    let mut history = sent;
                                    history.push(call);
                                    let budget = turn_budget.continued(calls);
                                    steer_hook = steer.clone().map(SteerHook::new);
                                    agent_stream =
                                        start_run(&rig_agent, concurrency, history, result, budget, round_limit.clone(), &cut_offs, &todo_reminder, steer_hook.as_ref());
                                    continue;
                                }
                                cut_unanswered = true;
                            }
                            // The provider refused the images this request
                            // carries (AGE-2178): send it again without them,
                            // and treat the model as text-only from now on.
                            if let Err(e) = &result
                                && image_refusals < MAX_IMAGE_REFUSAL_RECOVERIES
                                && is_image_refusal(e)
                                && let Some(sent) = request_recorder.take()
                            {
                                match without_images(sent) {
                                    Ok((history, prompt)) => {
                                        image_refusals += 1;
                                        warn!(
                                            error = %e,
                                            recovery = image_refusals,
                                            max = MAX_IMAGE_REFUSAL_RECOVERIES,
                                            "Provider refused image input; sending the request again without images"
                                        );
                                        images_refused.store(true, std::sync::atomic::Ordering::Relaxed);
                                        text_in_last_call = false;
                                        last_call_cut_off = false;
                                        said.clear();
                                        arguments.clear();
                                        earlier_runs = history.get(history_len..).unwrap_or_default().to_vec();
                                        let budget = turn_budget.continued(calls);
                                        steer_hook = steer.clone().map(SteerHook::new);
                                        agent_stream =
                                            start_run(&rig_agent, concurrency, history, prompt, budget, round_limit.clone(), &cut_offs, &todo_reminder, steer_hook.as_ref());
                                        continue;
                                    }
                                    // Not about this request's images: keep
                                    // it for the failed run's record.
                                    Err(sent) => request_recorder
                                        .record(sent.into_iter().map(std::sync::Arc::new).collect()),
                                }
                            }
                            // A user message is waiting (AGE-2329): the run
                            // stopped before its next model call, with every
                            // tool call answered. The turn goes on in a new
                            // run on the whole history, the message its
                            // prompt.
                            if let Err(PromptError::Cancelled { chat_history, reason }) = &result
                                && reason == STEER_STOP
                                && let Some(texts) = steer_hook
                                    .as_ref()
                                    .map(SteerHook::take_claimed)
                                    .filter(|texts| !texts.is_empty())
                            {
                                let history = split_steered(chat_history.to_vec());
                                earlier_runs = history.get(history_len..).unwrap_or_default().to_vec();
                                for text in &texts {
                                    yield Ok(StreamChunk::SteerDelivered(text.clone()));
                                }
                                let prompt = Message::User {
                                    content: texts.into_iter().map(UserContent::text).collect(),
                                };
                                text_in_last_call = false;
                                last_call_cut_off = false;
                                said.clear();
                                arguments.clear();
                                let budget = turn_budget.continued(calls);
                                steer_hook = steer.clone().map(SteerHook::new);
                                agent_stream =
                                    start_run(&rig_agent, concurrency, history, prompt, budget, round_limit.clone(), &cut_offs, &todo_reminder, steer_hook.as_ref());
                                continue;
                            }
                            if let Err(e) = &result
                                && let Some(chunks) = budget_spent_end(e, history_len, text_in_last_call)
                                    .or_else(|| worker_start_end(e, history_len, text_in_last_call))
                                    .or_else(|| budget_stop_end(e, history_len, text_in_last_call))
                            {
                                for chunk in chunks {
                                    yield Ok(chunk);
                                }
                                return;
                            }
                            if let Err(e) = &result
                                && let Some(chunk) = failed_run_messages(e, &request_recorder, history_len)
                            {
                                yield Ok(chunk);
                            }
                            // Whether the run's latest model call was cut
                            // off at the output cap; read when the run ends.
                            match &result {
                                Ok(MultiTurnStreamItem::CompletionCall(call)) => {
                                    calls += 1;
                                    last_call_cut_off = call.finish_reason
                                        == Some(rig_core::completion::FinishReason::Length);
                                }
                                // The arguments of the call in flight, for
                                // the log line should it be cut off.
                                Ok(MultiTurnStreamItem::StreamAssistantItem(Item::Event(
                                    StreamEvent::Start { kind: PartKind::ToolCall, .. },
                                ))) => arguments.clear(),
                                Ok(MultiTurnStreamItem::StreamAssistantItem(Item::Event(
                                    StreamEvent::Arguments { json, .. },
                                ))) => arguments.push(json),
                                Ok(MultiTurnStreamItem::FinalResponse(_))
                                    if last_call_cut_off && text_in_last_call =>
                                {
                                    yield Ok(StreamChunk::Text(TRUNCATION_NOTE.to_string()));
                                }
                                _ => {}
                            }
                            let (chunks, stop) = map_stream_result(result, semantics);
                            for mut chunk in chunks {
                                clock.stamp(&mut chunk);
                                // A continued run's record starts at the
                                // cut-off call's result: the runs before it
                                // go first, so the turn is persisted whole.
                                if let StreamChunk::TurnMessages(messages) = &mut chunk {
                                    if !earlier_runs.is_empty() {
                                        messages.splice(0..0, earlier_runs.iter().cloned());
                                    }
                                    *messages = split_steered(std::mem::take(messages));
                                }
                                if let StreamChunk::Error(error) = &mut chunk
                                    && cut_unanswered
                                {
                                    error.kind = StreamErrorKind::MalformedToolCall;
                                }
                                if let StreamChunk::Error(error) = &mut chunk
                                    && is_cut_off_without_answer(error)
                                    && context_shaper.window_exhausted()
                                {
                                    error.message = WINDOW_EXHAUSTED_ERROR.to_string();
                                }
                                match &chunk {
                                    StreamChunk::Text(text) => {
                                        said.push_str(text);
                                        if !text.trim().is_empty() {
                                            text_in_last_call = true;
                                        }
                                    }
                                    // The next call starts after the results.
                                    StreamChunk::ToolCallResult { .. }
                                    | StreamChunk::ToolCallError { .. } => {
                                        text_in_last_call = false;
                                        said.clear();
                                    }
                                    _ => {}
                                }
                                yield Ok(chunk);
                            }
                            if stop {
                                return;
                            }
                        }
                        None => {
                            yield Ok(StreamChunk::Done);
                            return;
                        }
                    }
                }

                // Process approval notifications
                Some(approval) = approval_rx.recv() => {
                    debug!(
                        id = %approval.id,
                        command = %approval.command,
                        sandboxed = approval.is_sandboxed,
                        "Stream received approval notification, emitting ApprovalRequested chunk"
                    );
                    yield Ok(approval_chunk(approval));
                }

                // Process resolution notifications
                Some(resolution) = resolution_rx.recv() => {
                    debug!(
                        id = %resolution.id,
                        approved = resolution.approved,
                        "Stream received resolution notification, emitting ApprovalResolved chunk"
                    );
                    for chunk in requests_before_resolution(&mut approval_rx, resolution) {
                        yield Ok(chunk);
                    }
                }

                // Process clarifying-question notifications
                Some(clarification) = clarification_rx.recv() => {
                    debug!(
                        id = %clarification.id,
                        questions = clarification.questions.len(),
                        "Stream received clarification notification, emitting ClarificationRequested chunk"
                    );
                    yield Ok(StreamChunk::ClarificationRequested {
                        id: clarification.id,
                        questions: clarification.questions,
                    });
                }
            }
        }
    });

    Ok(stream)
}

fn approval_chunk(approval: ApprovalNotification) -> StreamChunk {
    StreamChunk::ApprovalRequested {
        id: approval.id,
        command: approval.command,
        is_sandboxed: approval.is_sandboxed,
        detail: approval.detail,
    }
}

/// The chunks for a resolution just received: every approval request already
/// queued first, then the resolution. The two channels are raced by a
/// non-biased `select!`, and a request answered at once (an unattended run,
/// AGE-917) would otherwise be resolved before it was shown, leaving its
/// block pending for good.
pub(super) fn requests_before_resolution(
    approval_rx: &mut mpsc::UnboundedReceiver<ApprovalNotification>,
    resolution: ApprovalResolution,
) -> Vec<StreamChunk> {
    let mut chunks = Vec::new();
    while let Ok(approval) = approval_rx.try_recv() {
        chunks.push(approval_chunk(approval));
    }
    chunks.push(StreamChunk::ApprovalResolved {
        id: resolution.id,
        approved: resolution.approved,
    });
    chunks
}
