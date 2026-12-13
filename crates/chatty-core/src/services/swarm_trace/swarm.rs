use super::*;

impl SwarmTrace {
    /// The node for a delegation of the root's to `spec`: a stand-in its
    /// descendants already left, or a new one.
    pub(super) fn callee(&mut self, spec: &str) -> NodeId {
        let chain = vec![ROOT_NAME.to_string(), spec.to_string()];
        let root = self.tree.root();
        let stand_in = self.tree.children(root).iter().copied().find(|id| {
            self.unnamed.contains(id)
                && !self.callees.contains_key(id)
                && self.chains.get(id) == Some(&chain)
        });
        let id = stand_in.unwrap_or_else(|| {
            let id = self.tree.push(root, AgentNode::new(spec, spec, None));
            self.chains.insert(id, chain);
            self.unnamed.push(id);
            id
        });
        let node = self.tree.get_mut(id);
        // A delegated task is one turn of its worker.
        node.turns = node.turns.max(1);
        self.callees.insert(id, Vec::new());
        id
    }

    /// Fold in one of the broker's batches.
    pub fn apply_swarm(&mut self, batch: &SwarmEvent) {
        let id = self.node_for(batch);
        for item in &batch.inner {
            let node = self.tree.get_mut(id);
            match item {
                SwarmItem::TurnStarted => node.turns += 1,
                SwarmItem::Text { bytes } => node.text_bytes += bytes,
                SwarmItem::ToolCallStarted { id, name } => node.start_tool(id, name),
                SwarmItem::ToolCallResult { id, result } => node.end_tool(
                    id,
                    ToolOutcome::Done {
                        result: result.clone(),
                    },
                ),
                SwarmItem::ToolCallError { id, error } => node.end_tool(
                    id,
                    ToolOutcome::Failed {
                        error: error.clone(),
                    },
                ),
                SwarmItem::Usage { usage } => {
                    let metadata = serde_json::json!({ USAGE_METADATA_KEY: usage });
                    let lines = usage_from_status_metadata(Some(&metadata))
                        .iter()
                        .flat_map(UsageLine::from_token_usage)
                        .collect();
                    self.reported.insert(id, lines);
                    self.settle_usage(id);
                    if let Some(parent) = self.tree.parent(id) {
                        self.settle_usage(parent);
                    }
                }
                SwarmItem::Conversation { conversation } => {
                    self.conversations
                        .insert(id, Arc::new(conversation.clone()));
                }
                SwarmItem::Ended { state } => {
                    node.status = NodeStatus::ended(state);
                    if node.status == NodeStatus::Canceled {
                        node.cancel_open_tools();
                    }
                }
            }
        }
        if let Some(callee) = self.callee_above(id) {
            self.settle_steps(callee);
        }
        self.bump();
    }

    /// Fold in one row of the broker's edge log. A row about a run this
    /// trace does not hold — another turn's — changes nothing.
    pub fn apply_edge(&mut self, row: &EdgeRow) {
        let root = self.tree.root();
        match row.kind {
            EdgeKind::Task if row.from == ROOT_NAME => {
                // The root's callee is named by its spec until now.
                let Some(id) = self.tree.children(root).iter().copied().find(|id| {
                    let node = self.tree.get(*id);
                    node.name == row.to
                        || (self.unnamed.contains(id) && is_node_of(&row.to, &node.spec))
                }) else {
                    return;
                };
                self.name(id, &row.to);
                let node = self.tree.get_mut(id);
                if node.status.is_running() {
                    node.status = NodeStatus::ended(&row.outcome);
                    if node.status == NodeStatus::Canceled {
                        node.cancel_open_tools();
                    }
                }
            }
            EdgeKind::Task => {
                let Some(to) = self.node_named(&row.to) else {
                    return;
                };
                let from = match self.node_named(&row.from) {
                    Some(from) => from,
                    // The caller is the root's callee, still named by its
                    // spec: its callee's row names it.
                    None => match self.tree.parent(to).filter(|parent| {
                        self.unnamed.contains(parent)
                            && is_node_of(&row.from, &self.tree.get(*parent).spec)
                    }) {
                        Some(parent) => {
                            self.name(parent, &row.from);
                            parent
                        }
                        None => return,
                    },
                };
                let old = self.tree.parent(to);
                if from != to && old != Some(from) && !self.is_below(from, to) {
                    self.tree.move_under(to, from);
                    for id in old.into_iter().chain([from]) {
                        self.settle_usage(id);
                    }
                }
                let node = self.tree.get_mut(to);
                if node.status.is_running() {
                    node.status = NodeStatus::ended(&row.outcome);
                    if node.status == NodeStatus::Canceled {
                        node.cancel_open_tools();
                    }
                }
            }
            // The root's own refusals already reached its turn as tool
            // errors, and a row cannot say which turn it was.
            EdgeKind::Refusal if row.from != ROOT_NAME => {
                let Some(from) = self.node_named(&row.from) else {
                    return;
                };
                let root_task_id = self.tree.get(from).root_task_id.clone();
                let mut node = AgentNode::new(&row.to, &row.to, root_task_id.as_deref());
                node.status = NodeStatus::Refused {
                    reason: row.outcome.clone(),
                };
                let id = self.tree.push(from, node);
                let mut chain = self.chains.get(&from).cloned().unwrap_or_default();
                chain.push(row.to.clone());
                self.chains.insert(id, chain);
            }
            EdgeKind::Refusal | EdgeKind::Message => return,
        }
        self.bump();
    }

    /// Give a node named by its spec the name the broker admitted it
    /// under.
    fn name(&mut self, id: NodeId, name: &str) {
        self.unnamed.retain(|n| *n != id);
        self.tree.get_mut(id).name = name.to_string();
    }

    /// Whether `id` is in `ancestor`'s subtree.
    fn is_below(&self, id: NodeId, ancestor: NodeId) -> bool {
        std::iter::successors(Some(id), |n| self.tree.parent(*n)).any(|n| n == ancestor)
    }

    /// The root's callee `id` runs under, if it is one of its runs.
    fn callee_above(&self, id: NodeId) -> Option<NodeId> {
        std::iter::successors(Some(id), |n| self.tree.parent(*n))
            .find(|n| self.callees.contains_key(n))
    }

    /// The node `batch` is about, made when this is its first.
    fn node_for(&mut self, batch: &SwarmEvent) -> NodeId {
        if let Some(id) = self.node_named(&batch.node) {
            return id;
        }
        let chain = &batch.chain.chain;
        let root_task_id = batch.root_task_id.as_str();
        // A child that reported first left a stand-in for this run.
        if let Some(id) = self.unnamed.iter().copied().find(|id| {
            !self.callees.contains_key(id)
                && self.chains.get(id) == Some(chain)
                && self.tree.get(*id).root_task_id.as_deref() == Some(root_task_id)
        }) {
            self.name(id, &batch.node);
            return id;
        }
        let parent = self.parent_for(root_task_id, chain);
        let spec = chain.last().map_or(batch.node.as_str(), String::as_str);
        let id = self.tree.push(
            parent,
            AgentNode::new(&batch.node, spec, Some(root_task_id)),
        );
        self.chains.insert(id, chain.clone());
        id
    }

    /// The node a run at `chain` hangs under: the run one link up the same
    /// chain under the same root call — the latest still running, when
    /// there are several — or a stand-in for it. The root's callee learns
    /// its root call from the first of its descendants to report.
    fn parent_for(&mut self, root_task_id: &str, chain: &[String]) -> NodeId {
        if chain.len() <= 1 {
            return self.tree.root();
        }
        let up = &chain[..chain.len() - 1];
        if up.len() == 1 {
            return self.tree.root();
        }
        let candidates: Vec<NodeId> = self
            .tree
            .preorder()
            .into_iter()
            .filter(|id| {
                let node = self.tree.get(*id);
                self.chains.get(id).map(Vec::as_slice) == Some(up)
                    && match node.root_task_id.as_deref() {
                        Some(theirs) => theirs == root_task_id,
                        None => self.callees.contains_key(id),
                    }
            })
            .collect();
        let running = candidates
            .iter()
            .rev()
            .find(|id| self.tree.get(**id).status.is_running());
        if let Some(id) = running.or(candidates.last()).copied() {
            let node = self.tree.get_mut(id);
            if node.root_task_id.is_none() {
                node.root_task_id = Some(root_task_id.to_string());
            }
            return id;
        }
        let grandparent = self.parent_for(root_task_id, up);
        let spec = up.last().map_or("", String::as_str);
        let id = self
            .tree
            .push(grandparent, AgentNode::new(spec, spec, Some(root_task_id)));
        self.chains.insert(id, up.to_vec());
        self.unnamed.push(id);
        id
    }

    /// Recompute the root's callee's own tool calls from its delegation's
    /// step lines. Those carry its descendants' steps too, rendered the
    /// same way (`name` on a start, `✓ name` / `✗ name` on a finish), and
    /// the broker forwards the descendants' calls whole: while the callee
    /// has an `invoke_agent` call open, a line the descendants account for
    /// is theirs; every other line is the callee's. A descendant's step
    /// reaches the root before its batch does, so it is the callee's until
    /// then. The callee's own calls carry no id, arguments or result across
    /// the hop: each is named by its step line's place.
    pub(super) fn settle_steps(&mut self, id: NodeId) {
        let Some(steps) = self.callees.get(&id) else {
            return;
        };
        let mut theirs: BTreeMap<(char, &str), usize> = BTreeMap::new();
        for below in self
            .tree
            .preorder()
            .into_iter()
            .filter(|n| *n != id && self.is_below(*n, id))
        {
            for call in &self.tree.get(below).tool_calls {
                *theirs.entry(('>', call.name.as_str())).or_default() += 1;
                let finish = match call.outcome {
                    // Neither ever got a step line with a finish marker
                    // from the callee's own model: a cancelled call has
                    // no more of one than a still-running one does
                    // (AGE-762).
                    ToolOutcome::Running | ToolOutcome::Cancelled => continue,
                    ToolOutcome::Done { .. } => '\u{2713}',
                    ToolOutcome::Failed { .. } => '\u{2717}',
                };
                *theirs.entry((finish, call.name.as_str())).or_default() += 1;
            }
        }
        let mut own: Vec<ToolCall> = Vec::new();
        let delegating = |own: &[ToolCall]| {
            own.iter()
                .any(|c| c.name == INVOKE_AGENT && c.outcome == ToolOutcome::Running)
        };
        for (index, step) in steps.iter().enumerate() {
            if step.starts_with("error: ") {
                continue;
            }
            let (kind, name) = match step.split_once(' ') {
                Some(("\u{2713}", name)) => ('\u{2713}', name),
                Some(("\u{2717}", name)) => ('\u{2717}', name),
                _ => ('>', step.as_str()),
            };
            if delegating(&own)
                && let Some(count) = theirs.get_mut(&(kind, name))
                && *count > 0
            {
                *count -= 1;
                continue;
            }
            match kind {
                '>' => own.push(ToolCall {
                    id: format!("step-{index}"),
                    name: name.to_string(),
                    plugin: plugin_of(name),
                    arguments: None,
                    outcome: ToolOutcome::Running,
                }),
                finish => {
                    if let Some(call) = own
                        .iter_mut()
                        .find(|c| c.name == name && c.outcome == ToolOutcome::Running)
                    {
                        call.outcome = if finish == '\u{2713}' {
                            ToolOutcome::Done {
                                result: String::new(),
                            }
                        } else {
                            ToolOutcome::Failed {
                                error: String::new(),
                            }
                        };
                    }
                }
            }
        }
        self.tree.get_mut(id).tool_calls = own;
    }

    /// Recompute `id`'s own spend from what it and its children reported.
    /// The root's own spend is its turn's, so it has nothing to settle.
    pub(super) fn settle_usage(&mut self, id: NodeId) {
        if id == self.tree.root() {
            return;
        }
        let Some(reported) = self.reported.get(&id) else {
            return;
        };
        let children: Vec<UsageLine> = self
            .tree
            .children(id)
            .iter()
            .filter_map(|child| self.reported.get(child))
            .flatten()
            .cloned()
            .collect();
        let own = subtract(reported, &children);
        let node = self.tree.get_mut(id);
        node.model = main_model(&own).or_else(|| main_model(reported));
        node.usage = own;
    }
}

/// The tool a callee delegates with; its descendants' steps only reach
/// the root while one of its calls to it is open.
const INVOKE_AGENT: &str = "invoke_agent";

/// Whether `node` is a name the broker admits `spec` under: `<spec>-<n>`.
pub(super) fn is_node_of(node: &str, spec: &str) -> bool {
    node.strip_prefix(spec)
        .and_then(|rest| rest.strip_prefix('-'))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}
