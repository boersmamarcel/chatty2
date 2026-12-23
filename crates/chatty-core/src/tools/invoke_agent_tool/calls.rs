use super::*;

impl InvokeAgentTool {
    /// Call an agent via streaming A2A protocol, forwarding progress events.
    pub(super) async fn call_streaming(
        &self,
        config: &A2aAgentConfig,
        prompt: &str,
        include_trace: bool,
    ) -> Result<InvokeAgentOutput, InvokeAgentError> {
        use futures::StreamExt;

        let mut stream = self
            .client
            .send_message_stream(config, prompt)
            .await
            .map_err(|e| {
                let err_text = format!("⚠️ Failed to invoke agent '{}': {}", config.name, e);
                self.send_progress(InvokeAgentProgress::Finished {
                    success: false,
                    result: Some(err_text),
                    usage: Vec::new(),
                });
                InvokeAgentError::InvocationFailed(format!(
                    "Failed to invoke agent '{}': {}",
                    config.name, e
                ))
            })?;

        let mut response = String::new();
        let mut success = true;
        let mut error_msg = None;
        let mut saw_terminal = false;
        let mut usage = Vec::new();
        let mut trace = None;
        let mut conversation = None;
        let mut handoff = HandoffReport::default();

        while let Some(event) = stream.next().await {
            match event {
                Ok(A2aStreamEvent::StatusUpdate {
                    task_id,
                    state,
                    message,
                    metadata,
                    ..
                }) => {
                    // The worker's spend rides on its terminal status; a
                    // failed task spent its tokens too (AGE-415).
                    let reported = usage_from_status_metadata(metadata.as_ref());
                    if !reported.is_empty() {
                        usage = reported
                            .into_iter()
                            .map(|line| line.delegated_by(&config.name))
                            .collect();
                    }
                    if state == "failed" || state == "completed" {
                        saw_terminal = true;
                        // The handoff rides the terminal status either way
                        // (TD-2, AGE-693).
                        handoff = HandoffReport::from_status_metadata(metadata.as_ref());
                    }
                    if state == "failed" {
                        success = false;
                        error_msg = message.clone();
                    } else if state == "working"
                        && let Some(ref msg) = message
                    {
                        self.send_progress(InvokeAgentProgress::Step(msg.clone()));
                    } else if state == "input-required"
                        && let Some(request) =
                            A2aClarificationRequest::from_status_metadata(metadata.as_ref())
                        && let Err(e) = self.answer_input_required(config, &task_id, request).await
                    {
                        // Dropping the stream on the way out cancels the
                        // parked task, which reaps the worker.
                        success = false;
                        error_msg = Some(e);
                        break;
                    } else if state == "completed" && include_trace {
                        // The worker's trace rides the same terminal
                        // status as its usage (AGE-467); a failed task
                        // never reaches this branch, so it never
                        // returns one.
                        trace = trace_from_status_metadata(metadata.as_ref());
                    }
                    // A remote agent may answer in the completed status
                    // message and send no artifact; keep it unless an
                    // artifact already filled the response.
                    if state == "completed"
                        && response.is_empty()
                        && let Some(ref msg) = message
                        && !msg.is_empty()
                    {
                        self.send_progress(InvokeAgentProgress::Text(msg.clone()));
                        response.push_str(msg);
                    }
                    // The worker's captured conversation rides its terminal
                    // status (RC-0, AGE-649), failed or not: capture is a
                    // broker-side decision this call has no argument for.
                    if conversation.is_none() {
                        conversation = captured_from_status_metadata(metadata.as_ref());
                    }
                    // An "input-required" without a request is an approval
                    // the worker is waiting on, which the worker settles
                    // itself; nothing to do here.
                }
                Ok(A2aStreamEvent::ArtifactUpdate { text, .. }) => {
                    if !text.is_empty() {
                        self.send_progress(InvokeAgentProgress::Text(text.clone()));
                        response.push_str(&text);
                    }
                }
                Err(e) => {
                    warn!(agent = %config.name, error = %e, "Stream error");
                    success = false;
                    error_msg = Some(e.to_string());
                    break;
                }
            }
        }

        if !saw_terminal && success {
            success = false;
            error_msg = Some("stream ended before the task finished".into());
        }

        self.finish(
            &config.name,
            response,
            success,
            error_msg,
            usage,
            trace,
            conversation,
            handoff,
            Vec::new(),
        )
    }

    /// Delegate to local role `agent` over `transport` (ADR-0020, BI-4):
    /// the same progress, answer and failures as the A2A path, from the
    /// broker's call frames instead of an SSE stream.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn call_over_fabric(
        &self,
        transport: &dyn Transport,
        agent: &str,
        prompt: &str,
        include_trace: bool,
        handle: Option<String>,
        files: Option<Vec<String>>,
        model: Option<String>,
    ) -> Result<InvokeAgentOutput, InvokeAgentError> {
        use futures::StreamExt;

        let request = CallRequest::InvokeAgent(InvokeAgentParams {
            agent: agent.to_string(),
            prompt: prompt.to_string(),
            handle,
            include_trace,
            spawn_context: None,
            remaining: self.remaining(),
            run: None,
            files,
            model,
        });
        let mut stream = transport.call(request).await.map_err(|e| {
            let err_text = format!("\u{26a0}\u{fe0f} Failed to invoke agent '{agent}': {e}");
            self.send_progress(InvokeAgentProgress::Finished {
                success: false,
                result: Some(err_text),
                usage: Vec::new(),
            });
            InvokeAgentError::InvocationFailed(format!("Failed to invoke agent '{agent}': {e}"))
        })?;

        let mut outcome = None;
        let mut failure = None;
        // The questions and approvals the broker delivered to this root call
        // (EN-2a, EN-2b), each being answered here while the call goes on —
        // so a call that ends, or a request withdrawn below (TB-7), drops
        // the copy raised on this agent's store, which withdraws it. Keyed
        // by the broker's id.
        let mut parked = futures::stream::FuturesUnordered::new();
        let mut withdraw: std::collections::HashMap<String, tokio::sync::oneshot::Sender<()>> =
            std::collections::HashMap::new();
        loop {
            let event = tokio::select! {
                Some((id, answered)) = parked.next(), if !parked.is_empty() => {
                    self.send_progress(InvokeAgentProgress::Resumed { id });
                    if let Err(e) = answered {
                        // Dropping the stream on the way out cancels the
                        // call, which reaps the worker.
                        failure = Some(e);
                        break;
                    }
                    continue;
                }
                event = stream.next() => match event {
                    Some(event) => event,
                    None => break,
                },
                // A sibling ran out of budget (AGE-903): hang up, which
                // makes the broker reap this callee's subtree (TB-7).
                headline = self.budget_stopped() => {
                    info!(agent = %agent, "Stopping a running delegation: the budget is spent");
                    failure = Some(budget_exhausted(&headline));
                    break;
                }
            };
            match event {
                Ok(CallEvent::Progress(progress)) => {
                    self.send_progress(progress.into());
                }
                Ok(CallEvent::Swarm(event)) => {
                    self.send_progress(InvokeAgentProgress::Swarm(event));
                }
                Ok(event @ (CallEvent::Ask { .. } | CallEvent::Approve { .. })) => {
                    let Some((key, waiting)) = Parked::from_event(event) else {
                        continue;
                    };
                    let (withdrawn_tx, withdrawn) = tokio::sync::oneshot::channel::<()>();
                    // Who waits on the human, for the running-agents
                    // overview (TB-6) — until the future below ends.
                    self.send_progress(waiting.waiting(&key, agent));
                    let answer = self.answer_parked(transport, agent, waiting);
                    withdraw.insert(key.clone(), withdrawn_tx);
                    parked.push(Box::pin(async move {
                        let answered = tokio::select! {
                            answered = answer => answered,
                            // Withdrawn below: nothing to answer.
                            _ = withdrawn => Ok(()),
                        };
                        (key, answered)
                    }));
                }
                Ok(CallEvent::InputWithdrawn { id }) => {
                    withdraw.remove(&id);
                }
                Ok(CallEvent::Result(CallResult::Invoked(invoked))) => {
                    outcome = Some(Ok(invoked));
                    break;
                }
                Ok(CallEvent::Result(other)) => {
                    outcome = Some(Err(format!(
                        "the broker's result for '{agent}' is not an invoke_agent result: {other:?}"
                    )));
                    break;
                }
                Err(CallError::Delegation(refusal)) => {
                    // A refusal is the tool's error, not a failed task: the
                    // model reads the typed reason, as it does `CapExceeded`.
                    warn!(agent = %agent, %refusal, "The broker refused the delegation");
                    // A spent dollar budget stops the run (AGE-903, DP-3).
                    if let Refusal::BudgetSpent { what } = &refusal
                        && what == "usd"
                        && let Some(headline) = find_budget_exhausted(&refusal.to_string())
                    {
                        self.stop_on_budget(&headline);
                    }
                    self.send_progress(InvokeAgentProgress::Finished {
                        success: false,
                        result: Some(format!("\u{26a0}\u{fe0f} {refusal}")),
                        usage: Vec::new(),
                    });
                    return Err(InvokeAgentError::Refused(refusal));
                }
                Err(e) => {
                    warn!(agent = %agent, error = %e, "Fabric call failed");
                    failure = Some(e.to_string());
                    break;
                }
            }
        }

        // Whatever is still parked is withdrawn before the model reads the
        // result.
        drop(parked);
        drop(withdraw);

        let outcome = match (failure, outcome) {
            (Some(reason), _) | (None, Some(Err(reason))) => InvokeAgentOutcome {
                success: false,
                response: String::new(),
                error: Some(reason),
                metadata: None,
                messages: Vec::new(),
                cancelled_by_user: false,
                handle: None,
                behind_by: None,
            },
            (None, Some(Ok(outcome))) => outcome,
            (None, None) => InvokeAgentOutcome {
                success: false,
                response: String::new(),
                error: Some("the broker ended the call without a result".to_string()),
                metadata: None,
                messages: Vec::new(),
                cancelled_by_user: false,
                handle: None,
                behind_by: None,
            },
        };

        if outcome.cancelled_by_user {
            info!(agent = %agent, "The user stopped the delegated agent");
            self.send_progress(InvokeAgentProgress::Finished {
                success: false,
                result: Some(STOPPED_BY_USER.to_string()),
                usage: Vec::new(),
            });
            return Err(InvokeAgentError::CancelledByUser {
                agent: agent.to_string(),
                messages: outcome.messages,
            });
        }

        let metadata = outcome.metadata.as_deref();
        let handoff = HandoffReport::from_task_metadata(metadata);
        // The worker's spend rides on its terminal status; a failed task
        // spent its tokens too (AGE-415).
        let usage = metadata
            .and_then(|metadata| metadata.usage.as_ref())
            .map(usage_from_wire)
            .unwrap_or_default()
            .into_iter()
            .map(|line| line.delegated_by(agent))
            .collect();
        let trace = if outcome.success {
            include_trace
                .then(|| metadata.and_then(|metadata| metadata.trace.clone()))
                .flatten()
        } else {
            None
        };
        // Failed or not, the run's conversation is the export's (AGE-859).
        let conversation = metadata.and_then(CapturedConversation::from_metadata);
        let (handle, behind_by) = (outcome.handle, outcome.behind_by);
        self.finish(
            agent,
            outcome.response,
            outcome.success,
            outcome.error,
            usage,
            trace,
            conversation,
            handoff,
            outcome.messages,
        )
        .map(|output| InvokeAgentOutput {
            handle,
            behind_by,
            ..output
        })
    }

    /// Report how a delegation ended, to the progress channel and to the
    /// model — the one ending both the A2A and the fabric path share.
    /// `messages` are the caller's delivered tree messages: on the output
    /// when the delegation succeeded, after the error when it failed, so a
    /// failed delegation still delivers them.
    #[allow(clippy::too_many_arguments)]
    fn finish(
        &self,
        agent: &str,
        response: String,
        success: bool,
        error_msg: Option<String>,
        usage: Vec<TokenUsage>,
        trace: Option<String>,
        conversation: Option<CapturedConversation>,
        handoff: HandoffReport,
        messages: Vec<String>,
    ) -> Result<InvokeAgentOutput, InvokeAgentError> {
        // What the callee spent is this run's spend (AGE-415), priced on
        // read at the models it names (DP-3).
        if let Some(budget) = self.run_budget.as_ref() {
            budget.spend().record(usage.iter().cloned());
        }
        let response = response.trim().to_string();
        let handoff_value = if success { handoff.handoff } else { None };
        if let Some(conversation) = conversation.as_ref() {
            self.send_progress(InvokeAgentProgress::Conversation(conversation.clone()));
        }
        if let Some(ledger) = self.handoff_ledger.as_ref() {
            ledger.record(agent, handoff.invalid_count, handoff_value.as_ref());
        }
        // A note the host keeps in the workspace reaches the lead as a
        // reference (AGE-1295). A note that cannot be written stays in the
        // result, as it was.
        let (response, handoff_value, note) = match (self.note_store.as_ref(), handoff_value) {
            (Some(store), Some(value))
                if success && store.agent() == agent && research_notes::is_note(&value) =>
            {
                match store.store(&value) {
                    Ok(file) => (
                        research_notes::reference_text(&file, &value),
                        None,
                        Some(research_notes::reference(&file, &value)),
                    ),
                    Err(error) => {
                        warn!(agent, %error, "Could not keep the note in the workspace");
                        (response, Some(value), None)
                    }
                }
            }
            (_, value) => (response, value, None),
        };

        if !success {
            // The budget is spent, at the callee or under it (AGE-903):
            // terminal for this run, and its siblings stop too. What the
            // callee streamed before it stopped goes with it.
            if let Some(headline) = error_msg.as_deref().and_then(find_budget_exhausted) {
                self.stop_on_budget(&headline);
                self.send_progress(InvokeAgentProgress::Finished {
                    success: false,
                    result: Some(format!("\u{26d4} {}", budget_exhausted(&headline))),
                    usage,
                });
                return Err(InvokeAgentError::BudgetExhausted {
                    agent: agent.to_string(),
                    headline,
                    partial: response,
                    messages,
                });
            }
            // A worker that never started, here or anywhere below the
            // callee: terminal for this caller and shown to the user
            // (AGE-822).
            if let Some(failure) = error_msg.as_deref().and_then(WorkerStartFailure::find) {
                self.send_progress(InvokeAgentProgress::Finished {
                    success: false,
                    result: Some(failure.card()),
                    usage,
                });
                return Err(InvokeAgentError::WorkerStartFailed(failure));
            }
            let err_text = error_msg
                .as_ref()
                .map(|m| format!("⚠️ {m}"))
                .unwrap_or_else(|| "⚠️ Agent failed".to_string());
            self.send_progress(InvokeAgentProgress::Finished {
                success: false,
                result: Some(err_text),
                usage,
            });
            if let Some((role, errors)) = handoff.invalid {
                return Err(InvokeAgentError::HandoffInvalid {
                    role,
                    errors,
                    messages,
                });
            }
            let mut failure = format!(
                "Agent '{}' reported failure{}",
                agent,
                error_msg.map(|m| format!(": {}", m)).unwrap_or_default()
            );
            failure.push_str(&delivered_after_error(&messages));
            return Err(InvokeAgentError::InvocationFailed(failure));
        }

        // Emit Finished with the full result so the sub-agent trace block
        // shows the response (identical to /agent visualisation).
        self.send_progress(InvokeAgentProgress::Finished {
            success: true,
            result: if response.is_empty() {
                None
            } else {
                Some(response.clone())
            },
            usage: usage.clone(),
        });

        debug!(agent = %agent, response_len = response.len(), "Agent responded");

        // Return the actual agent output to the parent model as well. This keeps
        // the sub-agent trace useful for transparency while still giving the
        // calling model the concrete result it needs to answer correctly.
        Ok(InvokeAgentOutput {
            agent: agent.to_string(),
            response: if response.is_empty() {
                format!("Agent '{}' completed successfully.", agent)
            } else {
                response
            },
            success: true,
            trace,
            conversation,
            handoff: handoff_value,
            note,
            messages,
            usage,
            handle: None,
            behind_by: None,
        })
    }
}
