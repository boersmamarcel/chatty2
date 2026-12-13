use super::*;

impl SwarmTrace {
    /// Fold in one event of the root's turn.
    pub fn apply(&mut self, event: &SessionEvent) {
        let root_id = self.tree.root();
        let root = self.tree.get_mut(root_id);
        match event {
            SessionEvent::TurnStarted => {
                root.turns += 1;
                root.status = NodeStatus::Running;
            }
            SessionEvent::Text(text) => root.text_bytes += text.len() as u64,
            SessionEvent::ToolCallStarted { id, name } => root.start_tool(id, name),
            SessionEvent::ToolCallInput { id, arguments: raw } => {
                if let Some(call) = root.tool_call_mut(id) {
                    call.arguments = arguments(raw);
                }
            }
            SessionEvent::ToolCallResult { id, result } => root.end_tool(
                id,
                ToolOutcome::Done {
                    result: result.clone(),
                },
            ),
            SessionEvent::ToolCallError { id, error } => root.end_tool(
                id,
                ToolOutcome::Failed {
                    error: error.clone(),
                },
            ),
            SessionEvent::TokenUsage(usage) | SessionEvent::PluginUsage(usage) => {
                let lines = UsageLine::from_token_usage(usage);
                root.usage = merge_lines(root.usage.iter().chain(&lines));
                root.model = main_model(&root.usage);
            }
            SessionEvent::Delegation(progress) => return self.apply_delegation(progress),
            SessionEvent::SwarmEvent(batch) => return self.apply_swarm(batch),
            SessionEvent::Error(_) => root.status = NodeStatus::Failed,
            SessionEvent::Cancelled => {
                root.status = NodeStatus::Canceled;
                root.cancel_open_tools();
            }
            SessionEvent::TurnEnded => {
                if root.status.is_running() {
                    root.status = NodeStatus::Completed;
                }
            }
            _ => return,
        }
        self.bump();
    }

    /// The tree changed: move the revision, and note when any node it
    /// gained was first seen.
    pub(super) fn bump(&mut self) {
        let now = SystemTime::now();
        self.seen.resize(self.tree.len(), now);
        self.revision += 1;
    }

    /// Fold in the root's own callee's progress. The broker does not
    /// forward the root's callee (TB-1): it reports through its
    /// delegation, whose steps carry its descendants' steps as well.
    fn apply_delegation(&mut self, progress: &InvokeAgentProgress) {
        match progress {
            InvokeAgentProgress::Started {
                agent_name, prompt, ..
            } => {
                let call = self.delegating_call(agent_name, prompt);
                let id = self.callee(agent_name);
                if let Some(call) = call {
                    self.started_by.insert(id, call);
                }
                self.open.push((self.call, id));
            }
            InvokeAgentProgress::Conversation(conversation) => {
                let Some(id) = self.open_node() else {
                    return;
                };
                self.conversations
                    .insert(id, Arc::new(conversation.clone()));
            }
            InvokeAgentProgress::Text(text) => {
                let Some(id) = self.open_node() else {
                    return;
                };
                self.tree.get_mut(id).text_bytes += text.len() as u64;
            }
            InvokeAgentProgress::Step(step) => {
                let Some(id) = self.open_node() else {
                    return;
                };
                self.callees.entry(id).or_default().push(step.clone());
                self.settle_steps(id);
            }
            InvokeAgentProgress::Finished {
                success,
                usage,
                result,
            } => {
                let lines: Vec<UsageLine> =
                    usage.iter().flat_map(UsageLine::from_token_usage).collect();
                self.delegated = merge_lines(self.delegated.iter().chain(&lines));
                if let Some(id) = self.close_open() {
                    self.reported.insert(id, lines);
                    self.settle_usage(id);
                    let node = self.tree.get_mut(id);
                    if node.status.is_running() {
                        node.status = if *success {
                            NodeStatus::Completed
                        } else if result.as_deref() == Some(STOPPED_BY_USER) {
                            NodeStatus::Canceled
                        } else {
                            NodeStatus::Failed
                        };
                        if node.status == NodeStatus::Canceled {
                            node.cancel_open_tools();
                        }
                    }
                }
            }
            InvokeAgentProgress::Call(call) => {
                self.call = Some(*call);
                return;
            }
            // Liveness only (AGE-932): the tree does not change.
            InvokeAgentProgress::Heartbeat => return,
            InvokeAgentProgress::Swarm(batch) => return self.apply_swarm(batch),
            // Rename the just-opened node to the concrete name the broker
            // admitted it under, as soon as that is known (AGE-762): two
            // parallel calls to the same spec share nothing but this
            // node's id until this arrives, so a stop by the shared spec
            // name would otherwise hit both.
            InvokeAgentProgress::Admitted(node) => {
                if let Some(id) = self.open_node() {
                    self.tree.get_mut(id).name = node.clone();
                }
            }
            InvokeAgentProgress::Waiting { id, agent, on } => {
                self.waits.insert(id.clone(), (agent.clone(), *on));
            }
            InvokeAgentProgress::Resumed { id } => {
                if self.waits.remove(id).is_none() {
                    return;
                }
            }
        }
        self.bump();
    }

    /// The open delegation the progress arriving now belongs to: its call's,
    /// else the latest.
    fn open_node(&self) -> Option<NodeId> {
        let call = self.call;
        self.open
            .iter()
            .rev()
            .find(|(open, _)| call.is_some() && *open == call)
            .or(self.open.last())
            .map(|&(_, id)| id)
    }

    /// Take the open delegation that just finished off the list.
    fn close_open(&mut self) -> Option<NodeId> {
        let call = self.call;
        let at = self
            .open
            .iter()
            .rposition(|(open, _)| call.is_some() && *open == call)
            .or(self.open.len().checked_sub(1))?;
        Some(self.open.remove(at).1)
    }

    /// The root's tool call a delegation to `agent` with `prompt` runs
    /// under: the running `invoke_agent` that asked for exactly it, else a
    /// running `best_of` (its attempts and judge), else the latest running
    /// call. A call already claimed by another delegation is skipped.
    fn delegating_call(&self, agent: &str, prompt: &str) -> Option<String> {
        let root = self.tree.get(self.tree.root());
        let claimed: Vec<&String> = self.started_by.values().collect();
        let running = || {
            root.tool_calls
                .iter()
                .filter(|call| matches!(call.outcome, ToolOutcome::Running))
        };
        let asked_for = |call: &&ToolCall| {
            let arg = |key: &str| {
                call.arguments
                    .as_ref()
                    .and_then(|a| a.get(key))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            };
            call.name == "invoke_agent"
                && arg("agent").as_deref() == Some(agent)
                && arg("prompt").as_deref() == Some(prompt)
                && !claimed.contains(&&call.id)
        };
        running()
            .find(asked_for)
            .or_else(|| running().find(|call| call.name == "best_of"))
            .or_else(|| running().next_back())
            .map(|call| call.id.clone())
    }
}
