use super::*;
use crate::models::message_types::TriggeredMark;

impl AgentSession {
    /// The tool-turn cap of a turn that brings no budget of its own: the
    /// settings' `max_agent_turns`, lowered to the cap of the spec the agent
    /// was built from where that is tighter (AGE-992). A host that runs a
    /// spec's agent on settings it did not narrow by the spec — hive's
    /// hosted worker, on its user's uncapped settings — still stops at the
    /// spec's cap. `0` is no cap, on either side.
    fn max_agent_turns(&self) -> usize {
        let configured = self.config.execution_settings.max_agent_turns as usize;
        let spec = self
            .spec_budget
            .as_ref()
            .and_then(RunBudget::turns)
            .map_or(0, |turns| turns as usize);
        match (configured, spec) {
            (0, spec) => spec,
            (configured, 0) => configured,
            (configured, spec) => configured.min(spec),
        }
    }

    /// Everything `begin_turn` does before the stream is opened, kept apart
    /// so a test can run the same preparation against a scripted stream.
    pub(super) fn prepare_turn(
        &mut self,
        input: TurnInput,
        cancel_flag: Arc<AtomicBool>,
    ) -> Result<PreparedTurn> {
        if self.is_turn_active() {
            bail!("a turn is already running");
        }
        let max_agent_turns = self.max_agent_turns();
        let Some(conversation) = self.conversation.as_mut() else {
            bail!("no conversation");
        };

        let TurnInput {
            contents,
            llm_only_contents,
            attachments,
            kind,
            turn_budget,
            delegation,
            steer,
        } = input;
        let steer = steer
            .filter(|_| delegation.is_none() && self.config.execution_settings.mid_turn_messages)
            .map(|inbox| crate::services::steer::Steer {
                inbox,
                all_at_once: self.config.execution_settings.steer_all_at_once,
            });

        // Snapshot BEFORE committing the new message: `stream_prompt` appends
        // `contents` after the history it is given, with no de-duplication
        // (AGE-221). A regenerate sends the tail user message again, so it
        // comes off the snapshot and becomes the contents.
        let mut history = conversation.messages();
        let contents = if kind == TurnKind::Regenerate {
            match history.pop() {
                Some(Message::User { content }) => content,
                _ => bail!("regenerate needs a user message at the tail of history"),
            }
        } else {
            contents
        };
        // The retry is bounded by the message being sent, not the snapshot:
        // the nudge turn carries the follow-up text itself, and the handler
        // must not nudge a second time on it.
        let sent = extract_user_text(&contents);
        let already_asked_to_retry = [
            MALFORMED_TOOL_CALL_FOLLOW_UP,
            CUT_OFF_FOLLOW_UP,
            UNKNOWN_TOOL_CALL_FOLLOW_UP_PREFIX,
        ]
        .iter()
        .any(|follow_up| sent.trim_start().starts_with(follow_up));

        // A human turn is the root's next run: the tree messages waiting
        // for it open the turn, wrapped as untrusted data, and stay with it
        // in history (TM-2, delivery point b).
        let user_text = extract_user_text(&contents);
        let contents = if kind == TurnKind::Human {
            open_with_messages(contents, conversation.agent().take_run_messages())
        } else {
            contents
        };

        let mut llm_contents = contents.clone();
        llm_contents.extend(llm_only_contents);
        if kind != TurnKind::Regenerate {
            // A triggered turn's entry is marked in its trace, so a history
            // can show it as started by an automation (AGE-3407); every
            // other kind saves no trace, as before.
            let trace = match &kind {
                TurnKind::Triggered {
                    source,
                    event_type,
                    trust,
                } => TriggeredMark {
                    source: source.clone(),
                    event_type: event_type.clone(),
                    trust: trust.as_str().to_string(),
                }
                .into_trace(),
                _ => None,
            };
            conversation.add_user_message_with_trace(
                Message::User { content: contents },
                attachments,
                trace,
            );
        }

        let agent = conversation.agent();
        let memory = TurnMemory::for_turn(
            &self.config.execution_settings,
            conversation,
            &kind,
            delegation.is_some(),
            user_text,
            &history,
        );
        let task_controller = agent.task_controller();
        // A human turn starts from a clean todo protocol state: the controller
        // lives on the conversation's agent, so leftover state would otherwise
        // nudge forever and block a second write_todos (AGE-150). The
        // recovery budget is per task the same way.
        if kind != TurnKind::ProtocolFollowUp {
            task_controller.reset();
            // The round count is per user question too (AGE-1188): the
            // desktop builds the agent once per conversation.
            if self.rounds_per_user_turn {
                agent.round_limit().reset();
            }
            self.recovery_attempts.clear();
        }

        // Fresh channels per turn, installed on the stores the tools hold
        // (AGE-246 / D7). Write approvals share the execution channels and
        // UI — *both* channels: sharing only the request one meant an
        // answered write prompt never reached the stream (AGE-346).
        let (approval_tx, approval_rx) = tokio::sync::mpsc::unbounded_channel();
        let (resolution_tx, resolution_rx) = tokio::sync::mpsc::unbounded_channel();
        let (clarification_tx, clarification_rx) = tokio::sync::mpsc::unbounded_channel();
        self.write_approvals
            .set_notifiers(approval_tx.clone(), resolution_tx.clone());
        self.execution_approvals
            .set_notifiers(approval_tx, resolution_tx);
        self.clarifications.set_notifier(clarification_tx);

        self.cancel_flag = Some(cancel_flag.clone());
        self.turn_task_controller = Some(task_controller.clone());
        self.pending_tool_names.clear();
        self.kept_failed_turn_note = None;
        self.turn_ended_badly = false;
        self.turn_messages_arrived = false;

        Ok(PreparedTurn {
            agent,
            task_controller,
            history,
            contents: llm_contents,
            memory,
            approval_rx,
            resolution_rx,
            clarification_rx,
            cancel_flag,
            progress_slot: conversation.invoke_agent_progress_slot(),
            delegation,
            steer,
            turn_budget: turn_budget.unwrap_or_else(|| TurnBudget::new(max_agent_turns)),
            policy: TurnPolicy {
                surface: self.config.surface,
                max_agent_turns,
                loop_guard: self.config.loop_guard,
                already_asked_to_retry,
                think_disabled: conversation.think_disabled(),
                report_liveness: self.report_liveness,
            },
        })
    }
}

/// `trace` with the turn's agents under [`AGENTS_TRACE_KEY`] when it
/// delegated (AGE-859): what the full-run export nests under the turn's
/// delegation steps. A turn that delegated nothing keeps its trace as is.
pub(super) fn with_agents(
    trace: Option<serde_json::Value>,
    swarm: SwarmTrace,
) -> Option<serde_json::Value> {
    let mut records = swarm.records();
    if records.len() <= 1 {
        return trace;
    }
    // The root's own tool calls are its conversation's already.
    records[0].node.tool_calls.clear();
    let mut trace = trace.unwrap_or_else(|| serde_json::json!({ "items": [] }));
    if let (Some(object), Ok(records)) = (trace.as_object_mut(), serde_json::to_value(records)) {
        object.insert(AGENTS_TRACE_KEY.to_string(), records);
    }
    Some(trace)
}

/// `contents` with the delivered tree `messages` ahead of it, as one text
/// part; `contents` unchanged when there are none.
pub(super) fn open_with_messages(
    contents: Vec<UserContent>,
    messages: Vec<String>,
) -> Vec<UserContent> {
    if messages.is_empty() {
        return contents;
    }
    std::iter::once(UserContent::text(messages.join("\n")))
        .chain(contents)
        .collect()
}

/// What a root human turn does with memory (both on by default with memory):
/// recall ahead of the model call (AGE-2535), extract the facts worth keeping
/// after a completed turn (AGE-2547).
struct TurnMemory {
    store: Arc<dyn crate::memory::MemoryStore>,
    conversation_id: String,
    user_text: String,
    recall: bool,
    extract: bool,
    /// The messages before this turn that extraction has not read yet.
    earlier: Vec<Message>,
    /// The conversation's extraction mark, and where it moves after a
    /// successful extraction: past this turn's user message.
    mark: Arc<std::sync::atomic::AtomicUsize>,
    next_mark: usize,
}

impl TurnMemory {
    fn for_turn(
        settings: &ExecutionSettingsModel,
        conversation: &crate::models::conversation::Conversation,
        kind: &TurnKind,
        delegated: bool,
        user_text: String,
        history: &[Message],
    ) -> Option<Self> {
        // A triggered turn carries outside event data (AGE-3619): move the
        // extraction mark past its user message, so the next human turn's
        // extraction never reads that data as something the owner said.
        if settings.memory_enabled && matches!(kind, TurnKind::Triggered { .. }) && !delegated {
            conversation
                .memory_extract_mark()
                .store(history.len() + 1, std::sync::atomic::Ordering::SeqCst);
            return None;
        }
        if !settings.memory_enabled || *kind != TurnKind::Human || delegated {
            return None;
        }
        let (recall, extract) = (settings.memory_auto_recall, settings.memory_auto_extract);
        if !recall && !extract {
            return None;
        }
        let mark = conversation.memory_extract_mark();
        let from = mark
            .load(std::sync::atomic::Ordering::SeqCst)
            .min(history.len());
        Some(Self {
            store: conversation.agent().memory_store()?.clone(),
            conversation_id: conversation.id().to_string(),
            user_text,
            recall,
            extract,
            earlier: if extract {
                history[from..].to_vec()
            } else {
                Vec::new()
            },
            mark,
            next_mark: history.len() + 1,
        })
    }
}

/// Automatic memory extraction after a completed turn (AGE-2547): one
/// tool-free model call over the messages not yet read, the facts it lists
/// stored like `remember` calls. The mark moves only when the reply parsed,
/// so a failed extraction is tried again with the next turn. Never fails the
/// turn.
async fn extract_memories(agent: &AgentClient, memory: &TurnMemory, answer: &str) {
    use crate::memory::extract;
    let window = extract::window(&memory.earlier, &memory.user_text, answer);
    let reply = match agent.prompt(&extract::prompt(&window)).await {
        Ok(reply) => reply,
        Err(e) => {
            tracing::warn!(error = %e, "memory extraction failed; trying again next turn");
            return;
        }
    };
    let Some(facts) = extract::parse_facts(&reply) else {
        tracing::info!("memory extraction: the reply was not a JSON array; nothing stored");
        return;
    };
    let stored = extract::store_facts(memory.store.as_ref(), &memory.conversation_id, &facts).await;
    tracing::debug!(listed = facts.len(), stored, "memory extraction done");
    memory
        .mark
        .store(memory.next_mark, std::sync::atomic::Ordering::SeqCst);
}

/// What `run` saw of a turn's events: whether it completed, and the text
/// the assistant said after its last tool call (the final answer).
#[derive(Default)]
struct TurnWatch {
    failed: bool,
    final_text: String,
}

impl TurnWatch {
    fn see(&mut self, event: &SessionEvent) {
        match event {
            SessionEvent::Text(text) => self.final_text.push_str(text),
            SessionEvent::ToolCallStarted { .. } => self.final_text.clear(),
            SessionEvent::Cancelled | SessionEvent::Error(_) => self.failed = true,
            _ => {}
        }
    }
}

/// A turn after [`AgentSession::prepare_turn`]: everything the async part
/// needs, owned, so the future borrows nothing from the session.
pub(super) struct PreparedTurn {
    agent: Arc<AgentClient>,
    task_controller: AgentTaskController,
    history: Vec<Message>,
    contents: Vec<UserContent>,
    memory: Option<TurnMemory>,
    pub(super) approval_rx: tokio::sync::mpsc::UnboundedReceiver<
        crate::models::execution_approval_store::ApprovalNotification,
    >,
    pub(super) resolution_rx: tokio::sync::mpsc::UnboundedReceiver<
        crate::models::execution_approval_store::ApprovalResolution,
    >,
    clarification_rx: tokio::sync::mpsc::UnboundedReceiver<
        crate::models::clarification_store::ClarificationNotification,
    >,
    cancel_flag: Arc<AtomicBool>,
    progress_slot: InvokeAgentProgressSlot,
    policy: TurnPolicy,
    turn_budget: TurnBudget,
    delegation: Option<Delegation>,
    steer: Option<crate::services::steer::Steer>,
}

impl PreparedTurn {
    /// Open the stream and drive it.
    pub(super) async fn run<F: FnMut(SessionEvent)>(self, mut emit: F) {
        let extract_agent = self.agent.clone();
        let mut contents = self.contents;
        if let Some(memory) = self.memory.as_ref().filter(|m| m.recall)
            && let Some(block) =
                crate::memory::recall::recall_for(memory.store.as_ref(), &memory.user_text).await
        {
            contents.insert(0, UserContent::text(block));
        }
        let watch = Arc::new(parking_lot::Mutex::new(TurnWatch::default()));
        let seen = watch.clone();
        let mut emit = move |event: SessionEvent| {
            seen.lock().see(&event);
            emit(event);
        };
        // The history goes out as recorded: the agent's own context guard
        // (`ContextShaper`, a rig hook) shapes it per model call, inside the
        // tool loop where it actually grows (AGE-504). A delegation asks
        // no model: its stream is the one `invoke_agent` call (AGE-744).
        let stream = match self.delegation {
            Some(delegation) => Ok(delegation::delegation_stream(
                self.agent.delegator().cloned(),
                delegation,
                delegation::HumanPrompts {
                    approvals: self.approval_rx,
                    resolutions: self.resolution_rx,
                    clarifications: self.clarification_rx,
                },
            )),
            None => {
                stream_prompt_steered(
                    &self.agent,
                    self.history,
                    contents,
                    Some(self.approval_rx),
                    Some(self.resolution_rx),
                    Some(self.clarification_rx),
                    self.turn_budget,
                    self.steer,
                )
                .await
            }
        };
        let stream = match stream {
            Ok(stream) => stream,
            Err(e) => {
                // The turn still starts and ends, so the owner finalizes it
                // like any other and the user message is rolled back under
                // the empty-turn rule: no stream opened, so there is nothing
                // to keep (`Other` is not a kept kind, AGE-1438).
                emit(SessionEvent::TurnStarted);
                emit(SessionEvent::Error(StreamError::new(
                    StreamErrorKind::Other,
                    format!("Failed to start stream: {e:#}"),
                )));
                emit(SessionEvent::TurnEnded);
                return;
            }
        };

        drive(
            stream,
            Vec::new(),
            self.task_controller,
            self.cancel_flag,
            self.progress_slot,
            self.policy,
            emit,
        )
        .await;

        if let Some(memory) = self.memory.filter(|m| m.extract) {
            let (failed, answer) = {
                let watch = watch.lock();
                (watch.failed, watch.final_text.clone())
            };
            if !failed {
                extract_memories(&extract_agent, &memory, &answer).await;
            }
        }
    }
}

/// Drive an open stream to its end through the session handler.
///
/// `queued_progress` is delivered ahead of the stream (tests only; in
/// production the tool sends progress while the provider is mid-response).
pub(super) async fn drive<F: FnMut(SessionEvent)>(
    mut stream: crate::services::llm_service::ResponseStream,
    queued_progress: Vec<crate::tools::invoke_agent_tool::InvokeAgentProgress>,
    task_controller: AgentTaskController,
    cancel_flag: Arc<AtomicBool>,
    progress_slot: InvokeAgentProgressSlot,
    policy: TurnPolicy,
    emit: F,
) {
    let mut progress_rx = install_progress_channel(&progress_slot);
    if !queued_progress.is_empty() {
        let sender = progress_slot.lock().clone();
        if let Some(sender) = sender {
            for progress in queued_progress {
                let _ = sender.send(progress);
            }
        }
    }

    let mut handler = SessionStreamHandler::new(emit, task_controller, cancel_flag.clone(), policy);
    if let Err(e) = run_stream_loop(&mut stream, &mut progress_rx, &cancel_flag, &mut handler).await
    {
        // The handler never fails a chunk, so the loop only errors on paths
        // that already emitted `Error` and `TurnEnded`.
        tracing::warn!(error = ?e, "stream loop returned an error after the turn ended");
    }

    // Clear the progress slot sender so stale references don't accumulate.
    *progress_slot.lock() = None;
}

// ---------------------------------------------------------------------------
// Scripted turns (tests and the frontends' adapter characterizations)
// ---------------------------------------------------------------------------

#[cfg(any(test, feature = "test-support"))]
impl AgentSession {
    /// [`begin_turn`](Self::begin_turn) against a scripted stream instead of
    /// the provider: the same preparation, the same handler, the same
    /// events, with the network taken out.
    pub fn begin_scripted_turn<F: FnMut(SessionEvent)>(
        &mut self,
        input: TurnInput,
        scenario: crate::services::Scenario,
        emit: F,
    ) -> Result<impl Future<Output = ()> + use<F>> {
        let turn = self.prepare_turn(input, Arc::new(AtomicBool::new(false)))?;
        let stream = crate::services::scripted_stream(scenario.items, turn.cancel_flag.clone());
        Ok(drive(
            stream,
            scenario.progress,
            turn.task_controller,
            turn.cancel_flag,
            turn.progress_slot,
            turn.policy,
            emit,
        ))
    }
}

/// Run a scenario through the session handler alone — no conversation, no
/// agent — and return the events it produced. This is what the frontends'
/// adapter characterizations replay through `From<SessionEvent>`.
#[cfg(any(test, feature = "test-support"))]
pub async fn replay_scenario(
    scenario: crate::services::Scenario,
    policy: TurnPolicy,
) -> Vec<SessionEvent> {
    use std::cell::RefCell;
    use std::rc::Rc;

    let cancel_flag = Arc::new(AtomicBool::new(false));
    let stream = crate::services::scripted_stream(scenario.items, cancel_flag.clone());
    let progress_slot: InvokeAgentProgressSlot = Arc::new(parking_lot::Mutex::new(None));

    let events: Rc<RefCell<Vec<SessionEvent>>> = Rc::default();
    let sink = events.clone();
    drive(
        stream,
        scenario.progress,
        AgentTaskController::new(),
        cancel_flag,
        progress_slot,
        policy,
        move |event| sink.borrow_mut().push(event),
    )
    .await;

    Rc::try_unwrap(events)
        .expect("the handler was dropped with the drive future")
        .into_inner()
}
