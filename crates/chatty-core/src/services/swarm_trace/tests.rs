use super::*;
use crate::models::message_types::ToolSource;
use chatty_fabric::CallChain;
use serde_json::json;

fn batch(node: &str, chain: &CallChain, inner: Vec<SwarmItem>) -> SessionEvent {
    SessionEvent::SwarmEvent(SwarmEvent {
        root_task_id: chain.root_task_id.clone(),
        node: node.to_string(),
        chain: chain.clone(),
        inner,
    })
}

fn delegation(progress: InvokeAgentProgress) -> SessionEvent {
    SessionEvent::Delegation(progress)
}

fn started(spec: &str) -> SessionEvent {
    delegation(InvokeAgentProgress::Started {
        agent_name: spec.into(),
        prompt: "go".into(),
        source: ToolSource::Local,
    })
}

fn step(line: &str) -> SessionEvent {
    delegation(InvokeAgentProgress::Step(line.into()))
}

fn line(model: &str, input: u32, output: u32) -> TokenUsage {
    TokenUsage {
        model: Some(ModelRef {
            provider: crate::settings::models::providers_store::ProviderType::Ollama,
            model_id: model.into(),
        }),
        ..TokenUsage::new(input, output)
    }
}

fn wire(lines: &[(&str, u32, u32)]) -> Value {
    let lines: Vec<Value> = lines
        .iter()
        .map(|(model, input, output)| {
            json!({ "model": { "provider": "ollama", "model_id": model },
                    "inputTokens": input, "outputTokens": output })
        })
        .collect();
    json!({ "lines": lines })
}

fn own_tokens(trace: &SwarmTrace, name: &str) -> u64 {
    let id = trace.node_named(name).expect(name);
    trace
        .tree()
        .get(id)
        .usage
        .iter()
        .map(UsageLine::tokens)
        .sum()
}

fn calls(trace: &SwarmTrace, name: &str) -> Vec<(String, ToolOutcome)> {
    let id = trace.node_named(name).expect(name);
    trace
        .tree()
        .get(id)
        .tool_calls
        .iter()
        .map(|c| (c.name.clone(), c.outcome.clone()))
        .collect()
}

fn done() -> ToolOutcome {
    ToolOutcome::Done {
        result: String::new(),
    }
}

/// Every run reports its whole subtree's usage (AGE-415); the tree
/// bills each its own, whichever report arrives first, and a
/// grandchild that reports before its parent's first batch hangs under
/// the parent once that arrives. The nodes sum to the root's bill.
#[test]
fn a_sub_leader_is_not_billed_its_workers_tokens() {
    let top = CallChain::root("t-1").extend("top").unwrap();
    let mid = top.extend("mid").unwrap();
    let leaf = mid.extend("leaf").unwrap();
    let mut trace = SwarmTrace::new();
    trace.apply(&SessionEvent::TurnStarted);
    trace.apply(&started("top"));
    trace.apply(&batch(
        "leaf-0",
        &leaf,
        vec![
            SwarmItem::TurnStarted,
            SwarmItem::Usage {
                usage: wire(&[("leaf-model", 10, 5)]),
            },
        ],
    ));
    trace.apply(&batch(
        "mid-0",
        &mid,
        vec![
            SwarmItem::TurnStarted,
            SwarmItem::Usage {
                usage: wire(&[("mid-model", 100, 20), ("leaf-model", 10, 5)]),
            },
        ],
    ));
    trace.apply(&delegation(InvokeAgentProgress::Finished {
        success: true,
        result: None,
        usage: vec![
            line("top-model", 1000, 200),
            line("mid-model", 100, 20),
            line("leaf-model", 10, 5),
        ],
    }));
    trace.apply(&SessionEvent::TokenUsage(line("root-model", 7, 3)));

    let tree = trace.tree();
    let top_id = trace.node_named("top").unwrap();
    let mid_id = trace.node_named("mid-0").unwrap();
    let leaf_id = trace.node_named("leaf-0").unwrap();
    assert_eq!(tree.children(tree.root()), [top_id]);
    assert_eq!(tree.children(top_id), [mid_id]);
    assert_eq!(tree.children(mid_id), [leaf_id]);
    assert_eq!(tree.len(), 4, "the stand-in became mid-0");
    assert_eq!(tree.get(top_id).root_task_id.as_deref(), Some("t-1"));
    assert_eq!(own_tokens(&trace, "top"), 1200);
    assert_eq!(own_tokens(&trace, "mid-0"), 120);
    assert_eq!(own_tokens(&trace, "leaf-0"), 15);
    assert_eq!(
        tree.get(mid_id).model.as_ref().unwrap().model_id,
        "mid-model"
    );
    let tokens = |lines: Vec<UsageLine>| lines.iter().map(UsageLine::tokens).sum::<u64>();
    assert_eq!(tokens(trace.total()), 1200 + 120 + 15 + 10);
    assert_eq!(tokens(trace.total()), tokens(trace.billed()));
}

/// A root callee's node is named by its spec until the broker says
/// which node it admitted the call as (AGE-762); from then on it is
/// that concrete name, which is what lets two parallel calls to the
/// same spec — indistinguishable until each is admitted — be told
/// apart, and so stopped one at a time.
#[test]
fn a_callee_is_renamed_once_the_broker_admits_it() {
    let mut trace = SwarmTrace::new();
    trace.apply(&started("kit-stuck"));
    let id = trace.node_named("kit-stuck").expect("named by spec so far");

    trace.apply(&delegation(InvokeAgentProgress::Admitted(
        "kit-stuck-0".to_string(),
    )));

    assert!(
        trace.node_named("kit-stuck").is_none(),
        "no longer known by the bare spec"
    );
    assert_eq!(
        trace.node_named("kit-stuck-0"),
        Some(id),
        "the same node, renamed"
    );
    assert_eq!(trace.tree().get(id).name, "kit-stuck-0");
}

/// Two parallel calls to the same spec open two different nodes
/// (AGE-762): each is admitted under its own name, so `node_named`
/// resolves each independently once both have arrived, rather than
/// the second's `Admitted` clobbering the first's rename.
#[test]
fn two_parallel_callees_of_the_same_spec_are_admitted_distinctly() {
    let mut trace = SwarmTrace::new();
    trace.apply(&started("kit-stuck"));
    let first = trace.node_named("kit-stuck").expect("the first, by spec");
    trace.apply(&delegation(InvokeAgentProgress::Admitted(
        "kit-stuck-0".to_string(),
    )));

    trace.apply(&started("kit-stuck"));
    let second = trace
        .node_named("kit-stuck")
        .expect("the second, by spec, while the first is already renamed");
    assert_ne!(first, second);
    trace.apply(&delegation(InvokeAgentProgress::Admitted(
        "kit-stuck-1".to_string(),
    )));

    assert_eq!(trace.node_named("kit-stuck-0"), Some(first));
    assert_eq!(trace.node_named("kit-stuck-1"), Some(second));
}

/// Calls the model asked for in one response run side by side and share
/// one stream of progress: each event is the call the last `Call` marker
/// named, so a finish ends its own node, not the latest one.
#[test]
fn parallel_calls_each_keep_their_own_node() {
    let mut trace = SwarmTrace::new();
    let call = |n| delegation(InvokeAgentProgress::Call(n));
    let admitted = |node: &str| delegation(InvokeAgentProgress::Admitted(node.to_string()));

    trace.apply(&call(1));
    trace.apply(&started("builder"));
    trace.apply(&admitted("builder-0"));
    trace.apply(&call(2));
    trace.apply(&started("builder"));
    trace.apply(&admitted("builder-1"));
    trace.apply(&call(1));
    trace.apply(&step("⟳ read_file"));
    trace.apply(&call(2));
    trace.apply(&delegation(InvokeAgentProgress::Finished {
        success: true,
        result: None,
        usage: Vec::new(),
    }));
    trace.apply(&call(1));
    trace.apply(&step("⟳ write_file"));

    let status = |trace: &SwarmTrace, name: &str| {
        let id = trace.node_named(name).expect(name);
        trace.tree().get(id).status.clone()
    };
    assert_eq!(status(&trace, "builder-1"), NodeStatus::Completed);
    assert!(
        status(&trace, "builder-0").is_running(),
        "the first is still going"
    );
    assert_eq!(
        calls(&trace, "builder-0").len(),
        2,
        "both steps are the first's"
    );
    assert!(calls(&trace, "builder-1").is_empty());

    trace.apply(&delegation(InvokeAgentProgress::Finished {
        success: true,
        result: None,
        usage: Vec::new(),
    }));
    assert_eq!(status(&trace, "builder-0"), NodeStatus::Completed);
}

/// A stopped root callee's open tool call is marked cancelled, not
/// left running forever (AGE-762): the run was reaped mid-call, so no
/// result or error for it will ever arrive.
#[test]
fn a_stopped_callees_open_tool_call_is_marked_cancelled() {
    let mut trace = SwarmTrace::new();
    trace.apply(&started("kit-stuck"));
    trace.apply(&step("shell_execute"));
    assert_eq!(
        calls(&trace, "kit-stuck"),
        [("shell_execute".into(), ToolOutcome::Running)]
    );

    trace.apply(&delegation(InvokeAgentProgress::Finished {
        success: false,
        result: Some(STOPPED_BY_USER.to_string()),
        usage: Vec::new(),
    }));

    assert_eq!(
        calls(&trace, "kit-stuck"),
        [("shell_execute".into(), ToolOutcome::Cancelled)]
    );
}

/// The same, for a nested node the broker reports ended by a stop
/// (AGE-762): its own open tool call is marked cancelled too, from the
/// batch that carries its `Ended { state: "canceled" }`.
#[test]
fn a_stopped_nested_nodes_open_tool_call_is_marked_cancelled() {
    let chain = CallChain::root("t-1").extend("kit-leaf").unwrap();
    let mut trace = SwarmTrace::new();
    trace.apply(&batch(
        "kit-leaf-0",
        &chain,
        vec![SwarmItem::ToolCallStarted {
            id: "c1".into(),
            name: "shell_execute".into(),
        }],
    ));
    assert_eq!(
        calls(&trace, "kit-leaf-0"),
        [("shell_execute".into(), ToolOutcome::Running)]
    );

    trace.apply(&batch(
        "kit-leaf-0",
        &chain,
        vec![SwarmItem::Ended {
            state: "canceled".into(),
        }],
    ));

    assert_eq!(
        calls(&trace, "kit-leaf-0"),
        [("shell_execute".into(), ToolOutcome::Cancelled)]
    );
}

/// The root's callee reports through its delegation, whose steps mix
/// in its descendants': once their batches arrive, their lines are
/// theirs and the rest are the callee's, in order.
#[test]
fn a_callees_steps_are_its_own_less_its_descendants() {
    let coder = CallChain::root("t-1")
        .extend("reviewer")
        .unwrap()
        .extend("coder")
        .unwrap();
    let mut trace = SwarmTrace::new();
    trace.apply(&started("reviewer"));
    for line in [
        "read_file",
        "\u{2713} read_file",
        "invoke_agent",
        "read_file",
    ] {
        trace.apply(&step(line));
    }
    // Live: the coder's step is the reviewer's until its batch comes.
    assert_eq!(calls(&trace, "reviewer").len(), 3);
    trace.apply(&batch(
        "coder-0",
        &coder,
        vec![
            SwarmItem::ToolCallStarted {
                id: "c1".into(),
                name: "read_file".into(),
            },
            SwarmItem::ToolCallError {
                id: "c1".into(),
                error: "no such file".into(),
            },
        ],
    ));
    for line in ["\u{2717} read_file", "\u{2713} invoke_agent"] {
        trace.apply(&step(line));
    }
    assert_eq!(
        calls(&trace, "reviewer"),
        [
            ("read_file".into(), done()),
            ("invoke_agent".into(), done())
        ]
    );
    assert_eq!(calls(&trace, "coder-0").len(), 1);
}

/// Two runs of one spec under one parent: the edge log says which of
/// them a grandchild's call came from, names the root's callee, and
/// adds the calls that were refused.
#[test]
fn the_edge_log_settles_which_sibling_called() {
    let top = CallChain::root("t-1").extend("top").unwrap();
    let mid = top.extend("mid").unwrap();
    let leaf = mid.extend("leaf").unwrap();
    let mut trace = SwarmTrace::new();
    trace.apply(&started("top"));
    for node in ["mid-0", "mid-1"] {
        trace.apply(&batch(node, &mid, vec![SwarmItem::TurnStarted]));
    }
    trace.apply(&batch("leaf-0", &leaf, vec![SwarmItem::TurnStarted]));
    let row = |kind, from: &str, to: &str, outcome: &str| EdgeRow {
        ts: 0,
        kind,
        from: from.into(),
        to: to.into(),
        scope: None,
        run: None,
        chain: vec![],
        bytes: 0,
        outcome: outcome.into(),
        usd: None,
        root_task_id: None,
        names_sibling: None,
        sibling_names: None,
    };
    let revision = trace.revision();
    for r in [
        row(EdgeKind::Task, "mid-0", "leaf-0", "completed"),
        row(EdgeKind::Refusal, "mid-1", "top", "cycle"),
        row(EdgeKind::Task, "top-0", "mid-0", "completed"),
        row(EdgeKind::Task, "root", "top-0", "completed"),
        // Another turn's rows name nobody here.
        row(EdgeKind::Task, "root", "other-0", "completed"),
        row(EdgeKind::Task, "other-0", "x-0", "completed"),
    ] {
        trace.apply_edge(&r);
    }
    assert!(trace.revision() > revision);

    let tree = trace.tree();
    let top0 = trace.node_named("top-0").expect("the callee is named");
    let mid0 = trace.node_named("mid-0").unwrap();
    let mid1 = trace.node_named("mid-1").unwrap();
    let leaf0 = trace.node_named("leaf-0").unwrap();
    assert_eq!(tree.children(tree.root()), [top0]);
    assert_eq!(tree.parent(leaf0), Some(mid0));
    assert_eq!(tree.get(leaf0).status, NodeStatus::Completed);
    assert_eq!(tree.get(top0).status, NodeStatus::Completed);
    let refused = tree.children(mid1);
    assert_eq!(refused.len(), 1);
    assert_eq!(
        tree.get(refused[0]).status,
        NodeStatus::Refused {
            reason: "cycle".into()
        }
    );
    assert_eq!(tree.len(), 6);
}

#[test]
fn plugin_tools_name_their_plugin() {
    assert_eq!(plugin_of("benford__analyze").as_deref(), Some("benford"));
    assert_eq!(plugin_of("read_file"), None);
    assert_eq!(plugin_of("__x"), None);
}

#[test]
fn node_names_are_spec_dash_number() {
    assert!(is_node_of("kit-coder-0", "kit-coder"));
    assert!(is_node_of("kit-coder-12", "kit-coder"));
    assert!(!is_node_of("kit-coder-x", "kit-coder"));
    assert!(!is_node_of("kit-coder-", "kit-coder"));
    assert!(!is_node_of("kit-coderz-0", "kit-coder"));
}
