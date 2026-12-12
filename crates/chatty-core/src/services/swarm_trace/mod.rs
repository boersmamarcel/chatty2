//! One turn's swarm as a tree of agents (TB-2, AGE-664).
//!
//! The root session hears its own turn as [`SessionEvent`]s and every run
//! under its delegations as the broker's tagged batches
//! ([`SessionEvent::SwarmEvent`], TB-1): `(root_task_id, node, chain)` from
//! the broker's task table, never from the worker. [`SwarmTrace`] folds both
//! into a [`Tree`] of [`AgentNode`]s rooted at the human turn — who ran,
//! under whom, on which model, which tools each called and what each spent —
//! and the broker's edge log ([`EdgeRow`]) settles what the events cannot:
//! the node the root's callee ran as, which of two same-spec siblings a run
//! hangs under, and the calls that were refused before anything ran.
//!
//! The root's own callee is not forwarded (TB-1): it reports through its
//! delegation ([`SessionEvent::Delegation`]). Its node comes from `Started`,
//! its usage from `Finished`, and its tool calls from the step lines, which
//! carry its descendants' steps as well; the lines its descendants' batches
//! account for are theirs (`settle_steps`). Delegations are told apart by
//! order alone, so progress goes to the latest one not finished.
//!
//! # Live
//!
//! A frontend builds the tree while the turn streams: [`SwarmTrace::new`],
//! then [`apply`](SwarmTrace::apply) for every event the session emits, in
//! order. Each call leaves a consistent tree; [`revision`](SwarmTrace::revision)
//! moves whenever it changed, so a view redraws only then. After the turn,
//! [`apply_edge`](SwarmTrace::apply_edge) folds in the edge log's rows;
//! [`SwarmTrace::from_edges`] is the same for a finished turn in one call.
//!
//! # Spend
//!
//! A run reports its usage once, on its terminal status, and a sub-leader
//! has already folded its workers' usage into it (AGE-415): what a node
//! reports is its whole subtree's. A node's own spend is what it reported
//! less what its children reported, per model, so a sub-leader is never
//! billed its workers' tokens twice. The root's own spend is its turn's
//! usage and its plugins' lines. The tree's [`total`](SwarmTrace::total) is
//! every node's own spend summed; it equals [`billed`](SwarmTrace::billed),
//! the root's own lines plus the lines its delegations reported, which is
//! what the conversation records. Lines carry facts — model, time — and are
//! priced on read with [`price`](crate::models::token_usage::price)
//! (AGE-682).
//!
//! This lives in chatty-core, not `crates/chatty-trace`, whose trajectory
//! types are human-reserved (`RESERVED.md`, AGE-5).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chatty_fabric::{CapturedConversation, EdgeKind, EdgeRow, ROOT_NAME, SwarmEvent, SwarmItem};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::models::token_usage::{ModelRef, TokenUsage};
use crate::services::a2a_client::{USAGE_METADATA_KEY, usage_from_status_metadata};
use crate::session::SessionEvent;
use crate::tools::invoke_agent_tool::{InvokeAgentProgress, STOPPED_BY_USER, WaitingOn};
use crate::tools::plugin_tool::PLUGIN_TOOL_SEPARATOR;

/// One agent in the swarm: the root's turn, or a run under it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentNode {
    /// The name the broker admitted the run's connection under
    /// (`<spec>-<n>`); [`ROOT_NAME`] for the root. A refused call, which
    /// never ran, is named by the spec it asked for.
    pub name: String,
    /// The spec it ran as.
    pub spec: String,
    /// The root call it descends from; `None` for the root, which may make
    /// several.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_task_id: Option<String>,
    /// The model it spent most on, as its usage lines name it; `None`
    /// until it reports usage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelRef>,
    pub turns: u32,
    /// How long its answer is. The text stays with its caller; only its
    /// length reaches the root (TB-1).
    pub text_bytes: u64,
    pub tool_calls: Vec<ToolCall>,
    /// Its own spend, one line per model (and plugin): what it reported
    /// less what its children did. See the module docs.
    pub usage: Vec<UsageLine>,
    pub status: NodeStatus,
}

impl AgentNode {
    pub fn new(name: &str, spec: &str, root_task_id: Option<&str>) -> Self {
        Self {
            name: name.to_string(),
            spec: spec.to_string(),
            root_task_id: root_task_id.map(str::to_string),
            model: None,
            turns: 0,
            text_bytes: 0,
            tool_calls: Vec::new(),
            usage: Vec::new(),
            status: NodeStatus::Running,
        }
    }

    /// Its own spend as usage lines, for
    /// [`price`](crate::models::token_usage::price).
    pub fn token_usage(&self) -> Vec<TokenUsage> {
        self.usage.iter().map(UsageLine::to_token_usage).collect()
    }

    fn tool_call_mut(&mut self, id: &str) -> Option<&mut ToolCall> {
        self.tool_calls.iter_mut().rev().find(|call| call.id == id)
    }

    fn start_tool(&mut self, id: &str, name: &str) {
        self.tool_calls.push(ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            plugin: plugin_of(name),
            arguments: None,
            outcome: ToolOutcome::Running,
        });
    }

    fn end_tool(&mut self, id: &str, outcome: ToolOutcome) {
        if let Some(call) = self.tool_call_mut(id) {
            call.outcome = outcome;
        }
    }

    /// A node the user stopped never gets a result or error for whatever
    /// tool call it was in the middle of — the run was reaped, not let to
    /// finish (AGE-762) — so its transcript would otherwise show that call
    /// as running forever. Mark every such call cancelled too.
    fn cancel_open_tools(&mut self) {
        for call in &mut self.tool_calls {
            if call.outcome == ToolOutcome::Running {
                call.outcome = ToolOutcome::Cancelled;
            }
        }
    }
}

/// One tool call an agent made.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// The WASM plugin the tool belongs to, for a plugin's tool
    /// (`<plugin>__<tool>`); `None` for any other.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
    /// Its arguments, when they reached the root: the root's own calls'
    /// do, a nested run's never cross a hop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Value>,
    pub outcome: ToolOutcome,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ToolOutcome {
    Running,
    Done {
        result: String,
    },
    Failed {
        error: String,
    },
    /// The user stopped the agent while this call was still running
    /// (TB-7, AGE-762): it never got a result or an error, and never will.
    Cancelled,
}

/// Where a node's run is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum NodeStatus {
    Running,
    Completed,
    Failed,
    Canceled,
    /// The call never ran: the broker refused it (cycle, depth, spec), or
    /// the agent rejected the task.
    Refused {
        reason: String,
    },
}

impl NodeStatus {
    /// The status for an A2A task's final state.
    fn ended(state: &str) -> Self {
        match state {
            "completed" => Self::Completed,
            // `cancelled` is the edge-log row of a run the user stopped
            // (TB-7).
            "canceled" | "cancelled" => Self::Canceled,
            "rejected" => Self::Refused {
                reason: state.to_string(),
            },
            _ => Self::Failed,
        }
    }

    pub fn is_running(&self) -> bool {
        matches!(self, Self::Running)
    }
}

/// The plugin an advertised tool name belongs to (`<plugin>__<tool>`).
pub fn plugin_of(name: &str) -> Option<String> {
    let (plugin, tool) = name.split_once(PLUGIN_TOOL_SEPARATOR)?;
    (!plugin.is_empty() && !tool.is_empty()).then(|| plugin.to_string())
}

/// A tool call's arguments as JSON; text that is not JSON stays text.
fn arguments(raw: &str) -> Option<Value> {
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Null) => None,
        Ok(value) => Some(value),
        Err(_) => Some(Value::String(raw.to_string())),
    }
}

/// One turn's swarm, built from its events and the broker's edge log.
/// See the module docs.
#[derive(Debug, Clone)]
pub struct SwarmTrace {
    tree: Tree<AgentNode>,
    /// Each run's chain, spec names root first, as the broker stamped it.
    chains: BTreeMap<NodeId, Vec<String>>,
    /// What each run reported spending: its whole subtree's.
    reported: BTreeMap<NodeId, Vec<UsageLine>>,
    /// Runs still named by their spec: stand-ins for runs whose children
    /// reported first, until their own first batch names them, and the
    /// root's callees, until the edge log does.
    unnamed: Vec<NodeId>,
    /// Each of the root's callees and the step lines its delegation
    /// reported, its own and its descendants' mixed (see
    /// [`settle_steps`](Self::settle_steps)).
    callees: BTreeMap<NodeId, Vec<String>>,
    /// The root's delegations that have started and not finished, latest
    /// last, each with the `invoke_agent` call that made it (`None` from a
    /// source that tags none).
    open: Vec<(Option<u64>, NodeId)>,
    /// The call the delegation progress arriving now belongs to, as the last
    /// [`InvokeAgentProgress::Call`] named it. Calls run side by side share
    /// one stream, so a step or an answer is the open delegation of this
    /// call, not the latest one.
    call: Option<u64>,
    /// The lines the root's delegations reported, as its conversation
    /// records them.
    delegated: Vec<UsageLine>,
    /// When this trace first saw each node, by its index: what the
    /// running-agents overview counts elapsed time from (TB-6).
    seen: Vec<SystemTime>,
    /// What waits on the human, by the broker's request id: the agent the
    /// broker stamped on it and what it waits for (TB-6). Kept by name, not
    /// node: an approval can arrive before the asker's first batch has.
    waits: BTreeMap<String, (String, WaitingOn)>,
    /// Each run's captured conversation, as its terminal status carried it
    /// (RC-0): what the full-run export nests (AGE-859).
    conversations: BTreeMap<NodeId, Arc<CapturedConversation>>,
    /// The id of the root's tool call each of its callees ran under: its
    /// `invoke_agent`, or the `best_of` that fanned it out (AGE-859).
    started_by: BTreeMap<NodeId, String>,
    revision: u64,
}

/// The key a turn's persisted trace keeps its [`AgentRecord`]s under
/// (AGE-859).
pub const AGENTS_TRACE_KEY: &str = "agents";

/// One agent of a finished turn, as the conversation keeps it for the
/// full-run export (AGE-859): its node, where it hangs, the root tool call
/// that started it (the root's callees only) and its captured conversation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentRecord {
    #[serde(flatten)]
    pub node: AgentNode,
    /// The index of its parent among the turn's records; `None` for the
    /// root, which is always the first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<CapturedConversation>,
}

impl Default for SwarmTrace {
    fn default() -> Self {
        Self::new()
    }
}

impl SwarmTrace {
    /// A turn that has not started: the root, and nothing under it.
    pub fn new() -> Self {
        let root = Tree::new(AgentNode::new(ROOT_NAME, ROOT_NAME, None));
        Self {
            chains: BTreeMap::from([(root.root(), vec![ROOT_NAME.to_string()])]),
            tree: root,
            reported: BTreeMap::new(),
            unnamed: Vec::new(),
            callees: BTreeMap::new(),
            open: Vec::new(),
            call: None,
            delegated: Vec::new(),
            seen: vec![SystemTime::now()],
            waits: BTreeMap::new(),
            conversations: BTreeMap::new(),
            started_by: BTreeMap::new(),
            revision: 0,
        }
    }

    /// A finished turn: its root session's `events`, in order, then the
    /// broker's `edges`.
    pub fn from_edges(edges: &[EdgeRow], events: &[SessionEvent]) -> Self {
        let mut trace = Self::new();
        for event in events {
            trace.apply(event);
        }
        for row in edges {
            trace.apply_edge(row);
        }
        trace
    }

    pub fn tree(&self) -> &Tree<AgentNode> {
        &self.tree
    }

    /// Moves every time the tree changes.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The node named `name`.
    pub fn node_named(&self, name: &str) -> Option<NodeId> {
        self.tree
            .preorder()
            .into_iter()
            .find(|id| self.tree.get(*id).name == name)
    }

    /// When this trace first saw `id`'s run (TB-6).
    pub fn first_seen(&self, id: NodeId) -> Option<SystemTime> {
        self.seen.get(id.0).copied()
    }

    /// What `id`'s run is waiting on the human for, if anything: the
    /// oldest of its requests still open (TB-6).
    pub fn waiting_on(&self, id: NodeId) -> Option<WaitingOn> {
        let name = &self.tree.get(id).name;
        self.waits
            .values()
            .find(|(agent, _)| agent == name)
            .map(|(_, on)| *on)
    }

    /// What `id` and everything under it have reported spending so far,
    /// one line per model and plugin: a running node has not reported its
    /// own yet, but its finished children have.
    pub fn subtree_spend(&self, id: NodeId) -> Vec<UsageLine> {
        let mut stack = vec![id];
        let mut nodes = Vec::new();
        while let Some(next) = stack.pop() {
            nodes.push(next);
            stack.extend(self.tree.children(next).iter().copied());
        }
        merge_lines(
            nodes
                .into_iter()
                .flat_map(|n| self.tree.get(n).usage.iter()),
        )
    }

    /// The root calls the turn made, in the order their runs first
    /// reported.
    pub fn root_task_ids(&self) -> Vec<&str> {
        let mut ids: Vec<&str> = Vec::new();
        for child in self.tree.children(self.tree.root()) {
            if let Some(id) = self.tree.get(*child).root_task_id.as_deref()
                && !ids.contains(&id)
            {
                ids.push(id);
            }
        }
        ids
    }

    /// Every node's own spend, one line per model and plugin.
    pub fn total(&self) -> Vec<UsageLine> {
        merge_lines(
            self.tree
                .preorder()
                .into_iter()
                .flat_map(|id| self.tree.get(id).usage.iter()),
        )
    }

    /// What the root's conversation is billed for the turn: its own lines
    /// and every line its delegations reported, one per model and plugin.
    pub fn billed(&self) -> Vec<UsageLine> {
        let root = self.tree.get(self.tree.root());
        merge_lines(root.usage.iter().chain(&self.delegated))
    }

    /// The run's captured conversation, if its terminal status carried one.
    pub fn conversation(&self, id: NodeId) -> Option<&CapturedConversation> {
        self.conversations.get(&id).map(|c| &**c)
    }

    /// The same conversation, shared: a view keeps it without copying the
    /// messages each time the tree is rebuilt.
    pub fn conversation_shared(&self, id: NodeId) -> Option<Arc<CapturedConversation>> {
        self.conversations.get(&id).cloned()
    }

    /// Every agent of the turn, root first and parents before children,
    /// for the export (AGE-859).
    pub fn records(&self) -> Vec<AgentRecord> {
        let order = self.tree.preorder();
        let index: BTreeMap<NodeId, usize> =
            order.iter().enumerate().map(|(i, id)| (*id, i)).collect();
        order
            .iter()
            .map(|id| {
                let node = self.tree.get(*id).clone();
                let parent = self.tree.parent(*id).map(|p| index[&p]);
                AgentRecord {
                    node,
                    parent,
                    started_by: self.started_by.get(id).cloned(),
                    conversation: self.conversations.get(id).map(|c| (**c).clone()),
                }
            })
            .collect()
    }
}

mod live;
mod swarm;
#[cfg(test)]
mod tests;
mod tree;
mod usage;

pub use tree::{NodeId, Tree};
pub use usage::{UsageLine, merge_lines};

#[cfg(test)]
use swarm::is_node_of;
use usage::{main_model, subtract};
