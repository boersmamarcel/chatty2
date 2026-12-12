use super::*;

impl BrokerCalls {
    /// Run a granted `agent.invoke` on the target its grant names — never
    /// a second lookup of the name it addressed (ADR-0023 § 1).
    pub(super) fn invoke(
        &self,
        caller: Peer,
        params: InvokeAgentParams,
        mut edge: EdgeGuard,
        stamp: CallStamp,
        target: InvokeTarget,
        handle: CallHandle,
    ) -> CallStream {
        let registry = self.registry.clone();
        // A worker the call starts gets the context the gate derived or
        // clamped from the caller's own (BI-5).
        let (effect, spawn) = match target {
            InvokeTarget::Submit { node } => (Effect::Submit(node), None),
            InvokeTarget::Spawn { runner, context } => match self.runners.get(&runner) {
                Some(runner) => (Effect::Spawn(runner.clone()), Some(context)),
                None => {
                    unreachable!("the gate granted a spawn of '{runner}', which no runner serves")
                }
            },
        };
        // When the broker stops a callee that outran its deadline (DP-3).
        let left = stamp.chain.deadline.map(|deadline| {
            deadline
                .duration_since(std::time::SystemTime::now())
                .unwrap_or_default()
        });
        let cut = left.map(|left| tokio::time::Instant::now() + left + deadline_grace(left));
        // How long a stop or a deadline gives the runs under the callee to
        // go, from the moment it fires (ADR-0092).
        let grace = deadline_grace(left.unwrap_or_default());
        let pricer = self.pricer.clone();
        let stops = self.stops.clone();
        let routes = self.routes.clone();
        let questions = self.questions.clone();
        // A root call listens for the runs nested under it; a run a node's
        // call starts reports to its root call, if that is listening
        // (TB-1). Both are keyed by the chain the broker stamped.
        let chain = stamp.chain.clone();
        let route_chain = chain.clone();
        let mut listening = match &caller {
            Peer::Root => Some(Listening::open(
                &self.swarm,
                &self.approvals,
                &self.questions,
                &chain.root_task_id,
            )),
            Peer::Node(_) => None,
        };
        let reports_to = match &caller {
            Peer::Node(_) => locked(&self.swarm)
                .get(&chain.root_task_id)
                .cloned()
                .map(|to| (to, chain)),
            Peer::Root => None,
        };
        let mut task = DelegatedTask::new(params.prompt)
            .with_call(Some(stamp))
            .with_spawn_context(spawn)
            .with_swarm_events(reports_to.is_some())
            // Every run hands back its conversation, so the root can export
            // the whole tree (AGE-859): a nested run's goes to the root as a
            // swarm item, the root's callee's rides its result.
            .with_capture_conversation(true)
            // A hosted broker's tasks carry its binding, and no other
            // (ADR-0021 § 3).
            .with_identity(self.hosted.as_ref().map(Hosted::identity))
            // Which of the caller's files the worker gets (AGE-1735): the
            // runner applies it when it starts the worker.
            .with_files(params.files)
            // The model the caller chose (ADR-0123): the runner applies it.
            .with_model(params.model);
        let agent = params.agent;
        // A call naming a handle (RC-3) queues on it; the gate decided it
        // may (RC-4).
        let handle_name = params.handle;
        let CallHandle {
            scope,
            ticket,
            root: _root_scope,
        } = handle;
        let handles = self.handles.clone();
        let handle_pending = self.handle_pending.clone();
        let edge_log = self.edges.clone();
        let submits = matches!(effect, Effect::Submit(_));
        let queued_heartbeat = self.queued_heartbeat;
        let tasks = self.tasks.clone();
        let clock = self.clock.clone();
        let caller_name = caller.name().to_string();
        // The caller's messages ride on this call's result (delivery point
        // a), taken when the result is made.
        let inbox = self
            .inbox(&caller)
            .map(|inbox| (inbox, self.pending.clone()));
        let messages = move || match &inbox {
            Some((inbox, pending)) => locked(pending)
                .get_mut(inbox)
                .map(deliver)
                .unwrap_or_default(),
            None => Vec::new(),
        };

        async_stream::stream! {
            // Calls to one handle run one at a time, in arrival order: the
            // slot is held until this call's stream is dropped, after its
            // worker is reaped (RC-3).
            // A call that has to wait says so once, then heartbeats, so its
            // caller's stall watchdog does not end the turn under it; one
            // that gets the slot at once sends nothing.
            // The root call's entry in the scopes table lives as long as
            // this stream.
            let _root_scope = _root_scope;
            let held = match (ticket.as_ref(), handle_name.as_deref()) {
                (Some(ticket), Some(name)) => {
                    let acquire = ticket.queue().lock_owned();
                    tokio::pin!(acquire);
                    let mut beat = tokio::time::interval(queued_heartbeat);
                    beat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    let mut beats = 0u64;
                    loop {
                        tokio::select! {
                            biased;
                            held = &mut acquire => break Some(held),
                            _ = beat.tick() => {
                                // The first tick is immediate: only a call
                                // the slot did not let in at once gets here.
                                beats += 1;
                                yield Ok(CallEvent::Progress(if beats == 1 {
                                    WireProgress::Step(format!(
                                        "waiting for handle '{name}': another call to it is running"
                                    ))
                                } else {
                                    WireProgress::heartbeat()
                                }));
                            }
                        }
                    }
                }
                _ => None,
            };
            // What the handle holds, now that this call is first in line:
            // a handle that ended while the call waited spawns nothing.
            let saved = match ticket.as_ref().map(HandleTicket::saved) {
                Some(Ok(saved)) => saved,
                Some(Err(error)) => {
                    warn!(agent = %agent, %error, "A queued handle call found its handle ended");
                    edge.root_task_id = None;
                    edge.refused(&error.to_string());
                    yield Err(CallError::Handle(error));
                    return;
                }
                None => None,
            };
            let mut undelivered = Undelivered {
                edges: edge_log.clone(),
                to: handle_name.clone().unwrap_or_default(),
                messages: Vec::new(),
            };
            if let Some(name) = handle_name.as_deref() {
                let refused = if submits {
                    Some(format!(
                        "handle '{name}': only an agent the broker starts can be resumed, not \
                         the running participant '{agent}'"
                    ))
                } else {
                    match saved.as_ref() {
                        Some(saved) if saved.agent != agent => Some(format!(
                            "handle '{name}' holds a conversation with '{}', not '{agent}'",
                            saved.agent
                        )),
                        // A resumed worker keeps the files its first task
                        // got: a later call's `files` would be silently
                        // ignored, so it is refused (AGE-1735).
                        Some(_) if task.files.is_some() => Some(format!(
                            "handle '{name}': `files` can only narrow a new sub-agent's \
                             inputs; a continuing handle keeps its first files"
                        )),
                        Some(saved) => match Opaque::from_value(&saved.conversation.data) {
                            Ok(conversation) => {
                                task = task
                                    .with_resume(Some(conversation))
                                    .with_attach(saved.tree.clone());
                                // The owner's messages to this handle open
                                // the task, as a node's own open its next
                                // run (TM-4, delivery point b).
                                let waiting = start_handle_run(
                                    &handle_pending,
                                    &HandleKey::new(scope.clone(), name),
                                );
                                if !waiting.is_empty() {
                                    let wrapped: Vec<String> =
                                        waiting.iter().map(Message::wrapped).collect();
                                    task.text = format!("{}\n\n{}", wrapped.join("\n"), task.text);
                                    undelivered.messages = waiting;
                                }
                                None
                            }
                            Err(e) => Some(format!("handle '{name}' cannot be resumed: {e}")),
                        },
                        None => None,
                    }
                };
                if let Some(reason) = refused {
                    warn!(agent = %agent, %reason, "Refusing a handle call");
                    // No worker was started: the row must not count as one
                    // (TM-3).
                    edge.root_task_id = None;
                    edge.refused(&reason);
                    yield Ok(CallEvent::Result(outcome(TaskState::Failed, String::new(), Some(reason), None, messages())));
                    return;
                }
            }
            // A connected participant is already running with the files it
            // has: the task frame has no room for `files`, so narrowing them
            // would be silently ignored, and is refused (AGE-1735).
            if submits && task.files.is_some() {
                let reason = format!(
                    "participant '{agent}' is already running: `files` can only narrow a new \
                     sub-agent's inputs; a connected participant keeps the files it has"
                );
                warn!(agent = %agent, %reason, "Refusing a call narrowing a running participant's files");
                // No worker was started: the row must not count as one
                // (TM-3).
                edge.root_task_id = None;
                edge.refused(&reason);
                yield Ok(CallEvent::Result(outcome(TaskState::Failed, String::new(), Some(reason), None, messages())));
                return;
            }
            let running = match effect {
                Effect::Submit(node) => a2a_participant::submit(&registry, &node, task).await
                    .ok_or_else(|| format!("participant '{agent}' is no longer connected")),
                // A worker that never started is a setup problem — its
                // worktree, its process, its hello — that only the user can
                // fix, so it is typed for every caller up the tree to stop
                // on and the user to be shown (AGE-822).
                Effect::Spawn(runner) => {
                    info!(caller = %caller.name(), agent = %agent, "Starting a worker for a call");
                    a2a_participant::spawn(runner.as_ref(), task)
                        .await
                        .map_err(|reason| chatty_fabric::worker_start_failed(&agent, &reason))
                }
            };
            let mut running = match running {
                Ok(running) => running,
                Err(reason) => {
                    warn!(agent = %agent, %reason, "Could not start a worker for a call");
                    // `to` is still the spec here, not a node: a row naming
                    // no worker must not make the run look multi-worker
                    // (TM-3).
                    edge.root_task_id = None;
                    edge.end(TaskState::Failed);
                    yield Ok(CallEvent::Result(outcome(TaskState::Failed, String::new(), Some(reason), None, messages())));
                    return;
                }
            };
            // The worker has the messages in its task now.
            undelivered.disarm();
            edge.to = running.participant().to_string();
            // The worker of a handle's task calls as that handle; a plain
            // call's spawned worker owns what handles it starts until the
            // call ends (RC-4).
            if let Some(ticket) = ticket.as_ref() {
                ticket.served_by(running.participant());
            }
            let _owned = (!submits && ticket.is_none()).then(|| OwnerGuard {
                handles: handles.clone(),
                handle_pending: handle_pending.clone(),
                edges: edge_log.clone(),
                scope: scope.clone(),
                node: running.participant().to_string(),
            });
            // `tasks/get` answers for it from now on (RC-4).
            locked(&tasks).start(
                running.task_id(),
                TaskRecord::new(scope.clone(), &caller_name, &agent, handle_name.clone()),
            );
            // A call dropped before its task ended leaves it cancelled.
            let _task_record = TaskEnd {
                tasks: tasks.clone(),
                id: running.task_id().to_string(),
                clock: clock.clone(),
            };
            // Where the callee's questions go while this call runs it
            // (EN-2b): before anything is yielded, so a question the worker
            // asks at once finds it.
            let call = NEXT_STOPPABLE.fetch_add(1, Ordering::Relaxed);
            locked(&routes).insert(
                running.participant().to_string(),
                Route { call, caller: caller.clone(), chain: route_chain },
            );
            let _route = RouteGuard {
                routes: routes.clone(),
                questions: questions.clone(),
                registry: registry.clone(),
                node: running.participant().to_string(),
                call,
            };
            // As soon as admitted, before anything else: a caller that
            // only knew this callee by its spec can now name this one
            // call precisely (AGE-762), which two parallel calls to the
            // same spec need to be stoppable one at a time.
            // Stoppable before anything is yielded, so a cancel above it
            // that comes now finds it (ADR-0092).
            let (mut stopped, _stoppable) =
                stoppable(&stops, &caller, &agent, running.participant(), running.task_id());
            yield Ok(CallEvent::Progress(WireProgress::Admitted(running.participant().to_string())));
            let mut stopped_by_user = false;
            let mut caller_cancelled = false;
            let mut cut_off = false;
            let mut reaped = None;
            let reporting = reports_to.map(|(to, chain)| Reporting {
                to,
                chain,
                node: running.participant().to_string(),
                ended: AtomicBool::new(false),
            });
            let report = |item: SwarmItem| {
                if let Some(reporting) = reporting.as_ref() {
                    reporting.send(item);
                }
            };
            // The first flush is one interval in, so a node's batches are
            // an interval apart from the call's start on.
            let mut batcher = SwarmBatcher::new();
            let mut flush = tokio::time::interval_at(
                tokio::time::Instant::now() + FORWARD_INTERVAL,
                FORWARD_INTERVAL,
            );
            flush.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

            let mut response = String::new();
            let mut end = None;
            loop {
                // Biased, so the callee's updates go out in the order it
                // sent them, ahead of a question or an approval it raised
                // after them (EN-2b); a stop or a deadline goes first.
                let update = tokio::select! {
                    biased;
                    _ = sleep_until_cut(cut) => {
                        warn!(agent = %agent, "A called task ran past its deadline; stopping it");
                        cut_off = true;
                        end = Some((
                            TaskState::Failed,
                            Some("deadline: the call ran past its deadline and was stopped".to_string()),
                            None,
                        ));
                        break;
                    }
                    Ok(stop) = &mut stopped => {
                        stopped_by_user = true;
                        reaped = stop.reaped;
                        caller_cancelled = stop.caller_cancelled;
                        break;
                    }
                    update = running.updates.recv() => match update {
                        Some(update) => update,
                        None => break,
                    },
                    Some(to_root) = next_nested(&mut listening) => {
                        match to_root {
                            ToRoot::Nested(nested) => {
                                batcher.push(&nested.node, &nested.chain, nested.item);
                            }
                            ToRoot::Approve { id, request } => {
                                yield Ok(CallEvent::Approve { id, request });
                            }
                            ToRoot::Ask { id, request } => {
                                yield Ok(CallEvent::Ask { id, request });
                            }
                            ToRoot::Withdrawn { id } => {
                                yield Ok(CallEvent::InputWithdrawn { id });
                            }
                        }
                        continue;
                    }
                    _ = flush.tick(), if !batcher.is_empty() => {
                        for batch in batcher.flush() {
                            yield Ok(CallEvent::Swarm(batch));
                        }
                        continue;
                    }
                };
                match update {
                    TaskUpdate::Artifact { text, .. } => {
                        if !text.is_empty() {
                            report(SwarmItem::Text { bytes: text.len() as u64 });
                            response.push_str(&text);
                            yield Ok(CallEvent::Progress(WireProgress::Text(text)));
                        }
                    }
                    TaskUpdate::Event(item) => {
                        if item.is_workers_to_report() {
                            report(item);
                        }
                    }
                    TaskUpdate::Status { state, message, metadata } => {
                        if state.is_terminal() {
                            if let Some(usage) = metadata.as_ref().and_then(|m| m.usage.as_ref())
                                && let Ok(usage) = serde_json::to_value(usage)
                            {
                                report(SwarmItem::Usage { usage });
                            }
                            if let Some(conversation) = metadata
                                .as_ref()
                                .and_then(CapturedConversation::from_metadata)
                            {
                                report(SwarmItem::Conversation { conversation });
                            }
                            // Finished before the result, as the A2A path
                            // does before its terminal event: that commits
                            // the worker's tree, and the evidence read off
                            // an uncommitted one is stale (AGE-406).
                            let evidence = running
                                .finish(state == TaskState::Completed, metadata.as_ref())
                                .await;
                            if let Some(evidence) = evidence.as_ref() {
                                response.push_str(&evidence.text);
                                yield Ok(CallEvent::Progress(WireProgress::Text(evidence.text.clone())));
                            }
                            end = Some((
                                state,
                                message,
                                a2a_participant::with_evidence(metadata, evidence.as_ref()),
                            ));
                            break;
                        }
                        if state == TaskState::Working {
                            // A working status with no line is the worker's
                            // heartbeat (AGE-932): its model is busy, which
                            // the caller's stall watchdog must hear.
                            yield Ok(CallEvent::Progress(match message {
                                Some(step) => WireProgress::Step(step),
                                None => WireProgress::heartbeat(),
                            }));
                        }
                    }
                }
            }

            if stopped_by_user || cut_off {
                // The subtree goes first, deepest runs first, before this
                // call reports its end (ADR-0092).
                stop_subtree(
                    &stops,
                    &registry,
                    running.participant(),
                    running.task_id(),
                    tokio::time::Instant::now() + grace,
                )
                .await;
            }
            if stopped_by_user {
                // Then the callee itself, now, not when the caller lets go
                // of the stream: the worker is reaped, its connection
                // closes, and every call it made is dropped with it. A
                // spawned worker is waited for, so a stop above this one
                // knows this level is gone.
                locked(&tasks).end(running.task_id(), TaskState::Canceled, (clock)());
                let node = running.participant().to_string();
                drop(running);
                if !submits {
                    registry
                        .wait_gone(&node, tokio::time::Instant::now() + grace)
                        .await;
                }
                if let Some(reaped) = reaped.take() {
                    let _ = reaped.send(());
                }
                report(SwarmItem::Ended { state: TaskState::Canceled.to_string() });
                edge.write(EdgeKind::Task, "cancelled".to_string());
                yield Ok(CallEvent::Result(CallResult::Invoked(InvokeAgentOutcome {
                    success: false,
                    response,
                    error: Some(CANCELLED_BY_USER.to_string()),
                    metadata: None,
                    // Taken here, they would be lost with a result no run
                    // of the caller reads, with no row (AGE-2227).
                    messages: if caller_cancelled { Vec::new() } else { messages() },
                    cancelled_by_user: true,
                    handle: None,
                    behind_by: None,
                })));
                return;
            }
            let (state, message, metadata) = end.unwrap_or_else(|| {
                debug!(agent = %agent, "A called task ended with no final status");
                (
                    TaskState::Failed,
                    Some("the participant ended the task without a final status".to_string()),
                    None,
                )
            });
            edge.usd = pricer
                .as_ref()
                .zip(metadata.as_ref().and_then(|m| m.usage.as_ref()))
                .and_then(|(pricer, usage)| pricer.usd(usage));
            report(SwarmItem::Ended { state: state.to_string() });
            // Every nested run ended before the callee did, so what they
            // reported is all here: it goes out, on the next flush, before
            // the result.
            // A withdrawal still queued goes out before the result; an
            // approval still pending is denied, and a question left
            // unanswered, as the call ends.
            if let Some(listening) = listening.as_mut() {
                while let Ok(to_root) = listening.nested.try_recv() {
                    match to_root {
                        ToRoot::Nested(nested) => {
                            batcher.push(&nested.node, &nested.chain, nested.item);
                        }
                        ToRoot::Withdrawn { id } => {
                            yield Ok(CallEvent::InputWithdrawn { id });
                        }
                        ToRoot::Approve { .. } | ToRoot::Ask { .. } => {}
                    }
                }
            }
            if !batcher.is_empty() {
                flush.tick().await;
                for batch in batcher.flush() {
                    yield Ok(CallEvent::Swarm(batch));
                }
            }
            // The handle keeps what this task said, after what its earlier
            // tasks said, and the tree it worked in (RC-3).
            let mut saved_as = None;
            let mut behind_by = None;
            if let (Some(ticket), Some(name)) = (ticket.as_ref(), handle_name.as_ref()) {
                let tree = running.tree();
                match metadata.as_ref().and_then(CapturedConversation::from_metadata) {
                    Some(CapturedConversation::Messages { messages: turns }) => {
                        let conversation = match saved.as_ref() {
                            Some(previous) => previous.conversation.extended(&turns),
                            None => SavedConversation::new(turns),
                        };
                        let kept = ticket.save(Handle {
                            name: name.clone(),
                            agent: agent.clone(),
                            conversation,
                            tree: tree
                                .as_ref()
                                .map(|info| info.tree.clone())
                                .or_else(|| saved.and_then(|previous| previous.tree)),
                            last_task_base: tree.as_ref().and_then(|info| info.task_base.clone()),
                        });
                        // A handle that ended while its task ran keeps
                        // nothing, and the result names none (RC-4).
                        if kept {
                            saved_as = Some(name.clone());
                            behind_by = tree.and_then(|info| info.behind_by);
                        }
                    }
                    // Nothing to resume from: the handle goes rather than
                    // resume a conversation that misses this task.
                    _ => {
                        warn!(agent = %agent, handle = %name, "The task captured no conversation; the handle is dropped");
                        ticket.clear();
                        drop_handle_mail(&handle_pending, &edge_log, ticket.key());
                    }
                }
            }
            locked(&tasks).end(running.task_id(), state, (clock)());
            let node = running.participant().to_string();
            // The worker is reaped before the handle's next call may start,
            // and the handle is idle from then: a tuple drops its fields in
            // order.
            let _reap_then_release = (running, _owned, held, ticket);
            if cut_off {
                // A callee stopped by its deadline is gone before its
                // caller hears so, like one the user stopped (ADR-0092).
                drop(_reap_then_release);
                if !submits {
                    registry
                        .wait_gone(&node, tokio::time::Instant::now() + grace)
                        .await;
                }
            }
            edge.end(state);
            let mut result = outcome(state, response, message, metadata, messages());
            if let CallResult::Invoked(invoked) = &mut result {
                invoked.handle = saved_as;
                invoked.behind_by = behind_by;
            }
            yield Ok(CallEvent::Result(result));
            // `running` is dropped here, which reaps a spawned worker, then
            // the handles it owned end, if it ran a plain call, and the
            // handle's queue is let go.
        }
        .boxed()
    }
}
