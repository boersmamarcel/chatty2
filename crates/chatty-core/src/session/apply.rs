use super::*;

impl AgentSession {
    /// Fold the UI-agnostic part of an event into the session: streaming
    /// text, the turn's trace (tool calls, approvals, clarifications,
    /// sub-agent progress), the turn's messages, the todo snapshot after a
    /// todo tool, and usage. Display state is the caller's, after this. An
    /// owner whose channel already carries its own event type calls the
    /// narrower methods below instead.
    ///
    /// Returns the agent's todo snapshot when this event changed it, for the
    /// owner's plan UI.
    pub fn apply(&mut self, event: &SessionEvent) -> Option<AgentTaskSnapshot> {
        match event {
            SessionEvent::Text(text) => self.append_streaming_text(text),
            SessionEvent::ToolCallStarted { id, name } => self.note_tool_started(id, name),
            SessionEvent::ToolCallInput { id, arguments } => self.note_tool_input(id, arguments),
            SessionEvent::ToolCallResult { id, result } => {
                return self.note_tool_result(id, result);
            }
            SessionEvent::ToolCallError { id, error } => return self.note_tool_error(id, error),
            SessionEvent::ApprovalRequested {
                id,
                command,
                is_sandboxed,
                detail,
            } => self.note_approval_requested(id, command, *is_sandboxed, detail.asker.clone()),
            SessionEvent::ApprovalResolved { id, approved } => {
                self.note_approval_resolved(id, *approved)
            }
            SessionEvent::ClarificationRequested { id, questions } => {
                self.note_clarification_requested(id, questions)
            }
            SessionEvent::Delegation(progress) => self.note_delegation(progress),
            SessionEvent::TurnMessages(messages) => self.set_turn_messages(messages.clone()),
            SessionEvent::TokenUsage(usage) => self.record_turn_usage(usage.clone()),
            SessionEvent::PluginUsage(usage) => self.note_plugin_usage(usage.clone()),
            SessionEvent::SwarmEvent(batch) => self.note_swarm_event(batch),
            SessionEvent::Error(error) => self.note_turn_error(error),
            SessionEvent::Cancelled => self.note_turn_cancelled(),
            _ => {}
        }
        None
    }

    /// `SessionEvent::Error`: the turn in flight ended on a stream error.
    /// A stall or a connection failure makes `finish_turn` keep the turn
    /// (AGE-1438, see [`kept_failed_turn_note`]); any other error is
    /// finalized under the empty-turn rule, as before.
    pub fn note_turn_error(&mut self, error: &StreamError) {
        if self.is_turn_active() {
            self.turn_ended_badly = true;
            self.kept_failed_turn_note = kept_failed_turn_note(error.kind);
        }
    }

    /// `SessionEvent::Cancelled`: the turn in flight was cancelled, so an
    /// empty turn is rolled back, never kept as a cut-off.
    pub fn note_turn_cancelled(&mut self) {
        if self.is_turn_active() {
            self.turn_ended_badly = true;
        }
    }

    /// `SessionEvent::Text`: extend the reply in flight.
    pub fn append_streaming_text(&mut self, text: &str) {
        if let Some(conversation) = self.conversation.as_mut() {
            conversation.append_streaming_content(text);
        }
    }

    /// `SessionEvent::ToolCallStarted`: open the tool call in the turn's
    /// trace and remember its name, so its result can be told apart from any
    /// other's.
    pub fn note_tool_started(&mut self, id: &str, name: &str) {
        self.swarm.apply(&SessionEvent::ToolCallStarted {
            id: id.to_string(),
            name: name.to_string(),
        });
        self.pending_tool_names
            .insert(id.to_string(), name.to_string());
        if let Some(conversation) = self.conversation.as_mut() {
            let text_before = conversation
                .streaming_message()
                .cloned()
                .unwrap_or_default();
            let tool_call = ToolCallBlock {
                id: id.to_string(),
                tool_name: name.to_string(),
                display_name: friendly_tool_name(name),
                input: String::new(),
                output: None,
                output_preview: None,
                state: ToolCallState::Running,
                duration: None,
                text_before,
                source: classify_tool_source(name),
                execution_engine: classify_initial_execution_engine(name),
            };
            let trace = conversation.ensure_streaming_trace();
            let index = trace.items.len();
            trace.add_tool_call(tool_call);
            trace.set_active_tool(index);
        }
    }

    /// `SessionEvent::ToolCallInput`: the call's arguments, in the trace.
    pub fn note_tool_input(&mut self, id: &str, arguments: &str) {
        self.swarm.apply(&SessionEvent::ToolCallInput {
            id: id.to_string(),
            arguments: arguments.to_string(),
        });
        if let Some(trace) = self
            .conversation
            .as_mut()
            .and_then(|c| c.streaming_trace_mut())
        {
            trace.update_tool_call(id, |tc| {
                tc.execution_engine =
                    predict_execution_engine(&tc.tool_name, arguments).or(tc.execution_engine);
                tc.input = arguments.to_string();
            });
        }
    }

    /// `SessionEvent::ToolCallResult`: close the call in the trace and, after
    /// a todo tool, take the agent's new todo snapshot onto the conversation
    /// and return it for the owner's plan UI.
    pub fn note_tool_result(&mut self, id: &str, result: &str) -> Option<AgentTaskSnapshot> {
        self.swarm.apply(&SessionEvent::ToolCallResult {
            id: id.to_string(),
            result: result.to_string(),
        });
        if let Some(trace) = self
            .conversation
            .as_mut()
            .and_then(|c| c.streaming_trace_mut())
        {
            let denied = is_denial_result(result);
            trace.update_tool_call(id, |tc| {
                tc.execution_engine = detect_execution_engine(&tc.tool_name, result);
                tc.output = Some(result.to_string());
                tc.state = if denied {
                    ToolCallState::Error("Denied by user".to_string())
                } else {
                    ToolCallState::Success
                };
            });
            trace.clear_active_tool();
        }
        self.note_tool_finished(id)
    }

    /// `SessionEvent::ToolCallError`: close the call as failed in the trace;
    /// otherwise as [`note_tool_result`](Self::note_tool_result).
    pub fn note_tool_error(&mut self, id: &str, error: &str) -> Option<AgentTaskSnapshot> {
        self.swarm.apply(&SessionEvent::ToolCallError {
            id: id.to_string(),
            error: error.to_string(),
        });
        if let Some(trace) = self
            .conversation
            .as_mut()
            .and_then(|c| c.streaming_trace_mut())
        {
            trace.update_tool_call(id, |tc| {
                tc.state = ToolCallState::Error(error.to_string());
            });
            trace.clear_active_tool();
        }
        self.note_tool_finished(id)
    }

    fn note_tool_finished(&mut self, id: &str) -> Option<AgentTaskSnapshot> {
        let name = self.pending_tool_names.remove(id)?;
        let conversation = self.conversation.as_mut()?;
        if !is_agent_todo_tool(&name) {
            return None;
        }
        let snapshot = match &self.turn_task_controller {
            Some(controller) => controller.snapshot(),
            None => conversation.agent().task_controller().snapshot(),
        };
        conversation.set_agent_task_snapshot(Some(snapshot.clone()));
        Some(snapshot)
    }

    /// `SessionEvent::ApprovalRequested`: the pending approval, in the trace.
    pub fn note_approval_requested(
        &mut self,
        id: &str,
        command: &str,
        is_sandboxed: bool,
        asker: Option<crate::models::execution_approval_store::ApprovalAsker>,
    ) {
        if let Some(conversation) = self.conversation.as_mut() {
            let trace = conversation.ensure_streaming_trace();
            let index = trace.items.len();
            trace.add_approval(ApprovalBlock {
                id: id.to_string(),
                command: command.to_string(),
                is_sandboxed,
                state: ApprovalState::Pending,
                created_at: std::time::SystemTime::now(),
                asker,
            });
            trace.set_active_tool(index);
        }
    }

    /// `SessionEvent::ApprovalResolved`: the decision, in the trace.
    pub fn note_approval_resolved(&mut self, id: &str, approved: bool) {
        if let Some(trace) = self
            .conversation
            .as_mut()
            .and_then(|c| c.streaming_trace_mut())
        {
            trace.update_approval_state(
                id,
                if approved {
                    ApprovalState::Approved
                } else {
                    ApprovalState::Denied
                },
            );
            trace.clear_active_tool();
        }
    }

    /// `SessionEvent::ClarificationRequested`: the questions, in the trace.
    /// The answers are the owner's to record, since it collects them.
    pub fn note_clarification_requested(&mut self, id: &str, questions: &[ClarifyingQuestion]) {
        if let Some(conversation) = self.conversation.as_mut() {
            let trace = conversation.ensure_streaming_trace();
            let index = trace.items.len();
            trace.add_clarification(ClarificationBlock {
                id: id.to_string(),
                questions: questions.to_vec(),
                answers: Vec::new(),
                state: ClarificationState::Pending,
                created_at: std::time::SystemTime::now(),
            });
            trace.set_active_tool(index);
        }
    }

    /// The `invoke_agent` call the delegation progress seen last belongs to
    /// ([`UNTAGGED_CALL`] before any is tagged): what a frontend keys the
    /// row of that progress by.
    pub fn delegation_call(&self) -> u64 {
        self.delegation_call
    }

    /// `SessionEvent::Delegation`: the sub-agent's row on the conversation.
    pub fn note_delegation(&mut self, progress: &InvokeAgentProgress) {
        self.swarm
            .apply(&SessionEvent::Delegation(progress.clone()));
        if let InvokeAgentProgress::Call(call) = progress {
            self.delegation_call = *call;
        }
        let call = self.delegation_call;
        let Some(conversation) = self.conversation.as_mut() else {
            return;
        };
        match progress {
            InvokeAgentProgress::Started {
                agent_name,
                prompt,
                source,
            } => {
                conversation.start_delegation_progress(
                    call,
                    &format!("[Agent: {agent_name}] {prompt}"),
                    source.clone(),
                );
            }
            InvokeAgentProgress::Text(text) | InvokeAgentProgress::Step(text) => {
                conversation.append_delegation_progress(call, text)
            }
            InvokeAgentProgress::Finished {
                success,
                result,
                usage,
            } => {
                conversation.finalize_delegation_progress(call, *success, result.clone());
                // The bill follows the bearer (AGE-415): what the worker
                // spent is this conversation's spend, priced at the models
                // it was spent on (AGE-682).
                self.side_usages.extend(usage.iter().cloned());
            }
            // The handler emits these as `SessionEvent::SwarmEvent`: a
            // nested run's events are not this delegation's row (TB-1).
            InvokeAgentProgress::Swarm(_) => {}
            // Nothing to render here: the conversation's delegation row
            // has no per-call identity. `SwarmTrace` is what a stop
            // targets by name (AGE-762).
            InvokeAgentProgress::Admitted(_) => {}
            // Who waits on the human: the running-agents overview's, read
            // off `SwarmTrace` (TB-6); the cards are the approval's own.
            InvokeAgentProgress::Waiting { .. } | InvokeAgentProgress::Resumed { .. } => {}
            // Kept by the turn's swarm trace, for the export (AGE-859).
            InvokeAgentProgress::Conversation(_) => {}
            // Named above, for the events that follow.
            InvokeAgentProgress::Call(_) => {}
            // Liveness for the stall watchdog only, never a row (AGE-932).
            InvokeAgentProgress::Heartbeat => {}
        }
    }

    /// `SessionEvent::SwarmEvent`: what a run nested under one of the
    /// turn's delegations did (TB-1), kept for the export (AGE-859).
    pub fn note_swarm_event(&mut self, batch: &chatty_fabric::SwarmEvent) {
        self.swarm.apply_swarm(batch);
    }

    /// `SessionEvent::PluginUsage`: what one of the agent's plugins spent
    /// through `llm::complete` this turn (PL-U2), recorded on the
    /// conversation by `finish_turn` as a line of its own, priced at the
    /// model each call names.
    pub fn note_plugin_usage(&mut self, usage: TokenUsage) {
        self.side_usages.push(usage);
    }

    /// `SessionEvent::TurnMessages`: keep rig's record of the turn until
    /// `finish_turn` persists it (AGE-247).
    pub fn set_turn_messages(&mut self, messages: Vec<Message>) {
        self.turn_messages_arrived = true;
        if let Some(conversation) = self.conversation.as_mut() {
            conversation.set_streaming_turn_messages(Some(messages));
        }
    }

    /// `SessionEvent::TokenUsage`: the turn's usage, recorded on the
    /// conversation by `finish_turn`.
    pub fn record_turn_usage(&mut self, usage: TokenUsage) {
        self.last_turn_usage = Some(usage);
    }

    /// The turn's trace as the session recorded it, for an owner that wants
    /// to render or persist it itself. `None` until something is in it.
    pub fn trace_json(&self) -> Option<serde_json::Value> {
        self.conversation
            .as_ref()
            .and_then(|c| c.streaming_trace())
            .filter(|trace| trace.has_items())
            .and_then(|trace| serde_json::to_value(trace).ok())
    }

    /// Commit the turn under the shared empty-turn rule (AGE-243 / D4) and
    /// clear per-turn state. `artifacts` are the files `add_attachment`
    /// queued. `trace` is an owner-rendered trace to persist instead of the
    /// session's own (the desktop's carries the user's clarification
    /// answers); `None` persists the trace the session recorded from the
    /// turn's events, when it has anything in it (AGE-274).
    ///
    /// This is also the turn barrier for the conversation's totals (AGE-351):
    /// every usage line is priced at the model it names, from the session's
    /// price book plus the bound model (AGE-682) — here and nowhere else,
    /// so every frontend gets the same `estimated_cost_usd` — and the turn's
    /// tool calls, counted from the trace the session recorded, go onto the
    /// lifetime total. A line whose model has no prices is unpriced: its
    /// cost stays `None` and the conversation's total unchanged. What the
    /// turn's delegated agents spent goes on ahead of the turn's own usage,
    /// one line per model they reported (AGE-415), and so does what its
    /// plugins spent, one line per plugin (PL-U2), so the totals carry the
    /// whole tree while `last_usage` stays this agent's own.
    ///
    /// Returns `None` when there is no conversation or no turn to finish: a
    /// second call for the same turn is a no-op, so an owner that finalizes
    /// on both `Cancelled` and `TurnEnded` commits once. A
    /// `DroppedAndRolledBack` outcome carries the text of the user message
    /// that was rolled back, for the caller to put back into its composer.
    pub fn finish_turn(
        &mut self,
        trace: Option<serde_json::Value>,
        artifacts: Vec<PathBuf>,
    ) -> Option<TurnOutcome> {
        if !self.is_turn_active() {
            return None;
        }
        self.cancel_flag = None;
        self.pending_tool_names.clear();
        let turn_controller = self.turn_task_controller.take();
        // Unblock any `ask_user` still waiting, so a cancelled turn cannot
        // leave a tool parked until its timeout.
        self.clarifications.cancel_all();

        let trace = with_agents(
            trace.or_else(|| self.trace_json()),
            std::mem::take(&mut self.swarm),
        );
        let conversation = self.conversation.as_mut()?;
        let response = conversation
            .streaming_message()
            .cloned()
            .unwrap_or_default();
        // Counted from the session's own record of the turn, which every
        // owner feeds (`apply` / `note_tool_started`), whichever trace it
        // chooses to persist.
        let tool_calls = conversation
            .streaming_trace()
            .map(|trace| {
                trace
                    .items
                    .iter()
                    .filter(|item| matches!(item, TraceItem::ToolCall(_)))
                    .count() as u32
            })
            .unwrap_or(0);
        // A cut-off first call has no text, no error and no round-trip, only
        // an (empty) `TurnMessages` record: the task goes on in a follow-up,
        // so the user message stays.
        let cut_off =
            !self.turn_ended_badly && self.turn_messages_arrived && response.trim().is_empty();
        let outcome = match self.kept_failed_turn_note.take() {
            Some(note) => conversation.finalize_failed_turn(response, artifacts, trace, note),
            None if cut_off => conversation.finalize_failed_turn(
                response,
                artifacts,
                trace,
                crate::models::stream_error_kind::CUT_OFF_TURN_NOTE,
            ),
            None => conversation.finalize_turn(response, artifacts, trace),
        };
        self.turn_ended_badly = false;
        self.turn_messages_arrived = false;
        conversation.set_streaming_message(None);
        conversation.set_streaming_trace(None);
        conversation.clear_streaming_delegation_traces();

        conversation.add_tool_calls(tool_calls);
        // The conversation's bound price is newer than the book's snapshot
        // of the same model, so it replaces that entry rather than losing to it.
        let mut book = self.price_book.clone();
        if let Some(pricing) = conversation.pricing() {
            book.set(conversation.model_ref().clone(), *pricing);
        }
        for mut usage in std::mem::take(&mut self.side_usages) {
            usage.price(&book);
            conversation.add_delegated_usage(usage);
        }
        if let Some(mut usage) = self.last_turn_usage.take() {
            // The turn ran on the bound model: a line that does not say so
            // itself (a hosted or scripted stream) is that model's.
            if usage.model.is_none() {
                usage.model = Some(conversation.model_ref().clone());
            }
            usage.price(&book);
            conversation.add_token_usage(usage);
        }

        // If the follow-up budget ran out with verification still pending,
        // record it so the plan can say verification was skipped instead of
        // silently freezing on the last todo.
        let snapshot = match &turn_controller {
            Some(controller) => controller.snapshot(),
            None => conversation.agent().task_controller().snapshot(),
        };
        if snapshot.verification_skipped {
            conversation.set_agent_task_snapshot(Some(snapshot));
        }

        Some(outcome)
    }
}
