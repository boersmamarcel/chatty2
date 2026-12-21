//! Nested delegation, cancel, spawn context and start failures on the swarm
//! kit (BI-4, BI-5; ADR-0020 invariants 4–6, 11), moved out of `swarm_kit.rs`
//! (AGE-1321).

use std::collections::HashMap;
use std::time::Duration;

use chatty_core::services::worker_start::{STOP_NOTE, WorkerStartFailure, parse_card};
use chatty_core::testing::fake_model::{Reply, Script};
use chatty_core::tools::invoke_agent_tool::{InvokeAgentArgs, InvokeAgentProgress};
use rig_agent::tool::{Tool, ToolContext};

use super::swarm_kit::*;

/// The progress lines, in order: what the leader's transcript shows.
fn progress_lines(run: &LeaderRun) -> Vec<String> {
    run.progress
        .iter()
        .filter_map(|p| match p {
            InvokeAgentProgress::Step(line) => Some(line.clone()),
            _ => None,
        })
        .collect()
}

/// BI-4: a worker with no broker of its own delegates over the connection
/// its broker made, and the grandchild's tool events reach the leader,
/// rendered by `progress_text_for_event` at the grandchild and passed up
/// unchanged by the middle worker.
#[tokio::test]
async fn nested_delegation_over_the_connection() {
    use chatty_core::session::SessionEvent;
    use chatty_core::tools::progress_text_for_event;

    let kit = nested_kit(reading_grandchild()).await;
    let run = kit
        .run_leader("ask the grandchild to read the readme")
        .await;

    let out = run
        .output
        .as_ref()
        .expect("the nested delegation succeeded");
    assert!(out.success);
    assert_eq!(out.response, "The grandchild read it.");

    // The grandchild really ran: its read reached its model, and its answer
    // reached the middle worker's.
    let grandchild = kit.ndjson.requests_for(GRANDCHILD_MODEL);
    assert_eq!(grandchild.len(), 2);
    assert!(String::from_utf8_lossy(&grandchild[1].body).contains("# Chatty"));
    let middle = kit.sse.requests_for(MIDDLE_MODEL);
    assert_eq!(middle.len(), 3);
    assert!(
        String::from_utf8_lossy(&middle[1].body).contains(GRANDCHILD),
        "list_agents over the connection listed the grandchild's role"
    );
    assert!(String::from_utf8_lossy(&middle[2].body).contains("It says Chatty."));

    // The grandchild's own lines, as progress_text_for_event renders its
    // events, sit inside the middle worker's invoke_agent at the leader.
    let mut names = HashMap::new();
    let grandchild_lines: Vec<String> = [
        SessionEvent::ToolCallStarted {
            id: "call-1".to_string(),
            name: "read_file".to_string(),
        },
        SessionEvent::ToolCallResult {
            id: "call-1".to_string(),
            result: "# Chatty".to_string(),
        },
    ]
    .iter()
    .filter_map(|event| progress_text_for_event(event, &mut names))
    .collect();
    assert_eq!(grandchild_lines, ["read_file", "\u{2713} read_file"]);

    // The leader sees exactly these six lines. Their relative delivery
    // order across the two paths that produce them (the middle worker's
    // own steps, and the grandchild's steps forwarded through it) is not
    // itself a guarantee: only the order within each causally-linked pair
    // is. Assert the set, then the causal order that matters.
    let lines = progress_lines(&run);
    let mut sorted = lines.clone();
    sorted.sort();
    let mut expected = vec![
        "list_agents".to_string(),
        "\u{2713} list_agents".to_string(),
        "invoke_agent".to_string(),
        "read_file".to_string(),
        "\u{2713} read_file".to_string(),
        "\u{2713} invoke_agent".to_string(),
    ];
    expected.sort();
    assert_eq!(
        sorted, expected,
        "the leader sees the grandchild's steps inside the middle worker's delegation: {lines:?}"
    );
    let pos = |line: &str| {
        lines
            .iter()
            .position(|l| l == line)
            .unwrap_or_else(|| panic!("{line:?} missing from {lines:?}"))
    };
    // Each call precedes its own result.
    assert!(pos("list_agents") < pos("\u{2713} list_agents"));
    assert!(pos("invoke_agent") < pos("\u{2713} invoke_agent"));
    assert!(pos("read_file") < pos("\u{2713} read_file"));
    // list_agents finishes before the delegation to the grandchild starts.
    assert!(pos("\u{2713} list_agents") < pos("invoke_agent"));
    // The grandchild's whole round trip sits inside the delegation's span.
    assert!(pos("invoke_agent") < pos("read_file"));
    assert!(pos("\u{2713} read_file") < pos("\u{2713} invoke_agent"));

    // One edge-log row per call, named by the connections: the root's call
    // to the middle worker, and the middle worker's to the grandchild.
    let log = std::fs::read_to_string(kit.broker().edge_log_path()).expect("the edge log");
    let rows: Vec<serde_json::Value> = log
        .lines()
        .map(|line| serde_json::from_str(line).expect("a JSON row"))
        .collect();
    let edges: Vec<(&str, &str, &str, &str)> = rows
        .iter()
        .map(|row| {
            (
                row["kind"].as_str().unwrap(),
                row["from"].as_str().unwrap(),
                row["to"].as_str().unwrap(),
                row["outcome"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        edges,
        [
            ("task", "kit-middle-0", "kit-grandchild-0", "completed"),
            ("task", "root", "kit-middle-0", "completed"),
        ]
    );
}

/// Invariant 4: across the nested delegation — the leader's call, the
/// middle worker's directory read and its call to the grandchild — no
/// request for a role or the directory reaches the gateway's HTTP side.
#[tokio::test]
async fn no_worker_call_uses_loopback() {
    let kit = nested_kit(reading_grandchild()).await;
    let routes = kit.broker().route_counter();

    let run = kit
        .run_leader("ask the grandchild to read the readme")
        .await;
    assert!(run.output.is_ok(), "{:?}", run.output);
    assert_eq!(kit.sse.requests_for(MIDDLE_MODEL).len(), 3);
    assert_eq!(kit.ndjson.requests_for(GRANDCHILD_MODEL).len(), 2);

    assert_eq!(
        routes.role_requests(),
        0,
        "a role was reached over loopback"
    );
    assert_eq!(
        routes.directory_requests(),
        0,
        "the directory was read over loopback"
    );

    // The counter counts: the same role and the directory, over the
    // gateway's socket with its token — both refused now (BI-7), never
    // served.
    let broker = kit.broker();
    let token = Some(broker.token().as_str());
    assert!(
        broker
            .http_get(&format!("/a2a/{GRANDCHILD}/.well-known/agent.json"), token)
            .await
            .contains("403 Forbidden")
    );
    assert!(
        broker
            .http_get("/.well-known/agent.json", token)
            .await
            .contains("403 Forbidden")
    );
    assert_eq!(routes.role_requests(), 1);
    assert_eq!(routes.directory_requests(), 1);
}

/// Invariant 11: cancelling the leader's task reaps every process in its
/// subtree — the middle worker and the grandchild it delegated to over its
/// connection — within 5 s.
#[tokio::test]
async fn cancel_reaps_the_subtree() {
    // The grandchild waits on its model for far longer than the test runs.
    let kit = nested_kit(vec![Reply::Delay(120_000), Reply::text("too late")]).await;
    let tool = kit.leader_tool();
    let leader = tokio::spawn(async move {
        tool.call(
            &mut ToolContext::new(),
            InvokeAgentArgs {
                agent: MIDDLE.to_string(),
                prompt: "ask the grandchild".to_string(),
                include_trace: false,
                handle: None,
                files: None,
                model: None,
            },
        )
        .await
    });

    // Both workers up, the grandchild mid-request.
    let deadline = std::time::Instant::now() + DEADLINE;
    let pids = loop {
        let pids = subtree(&kit);
        if pids.len() >= 2 && !kit.ndjson.requests_for(GRANDCHILD_MODEL).is_empty() {
            break pids;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the subtree never came up: {pids:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };

    leader.abort();
    let cancelled = std::time::Instant::now();
    while pids.iter().any(|&pid| alive(pid)) {
        assert!(
            cancelled.elapsed() < Duration::from_secs(5),
            "still alive 5 s after the cancel: {:?}",
            pids.iter().filter(|&&pid| alive(pid)).collect::<Vec<_>>()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(subtree(&kit).is_empty(), "nothing new was started either");
}

/// Invariant 5: a sub-leader's child branches from the sub-leader's branch,
/// and its evidence diffs against that branch. The sub-leader commits
/// `lead.txt` on its own branch (with the git tools), then delegates; the grandchild writes
/// `grandchild.txt`. The grandchild's branch forks at the sub-leader's tip,
/// its tree lies inside the sub-leader's, and the evidence the sub-leader
/// reads names the sub-leader's branch as its base and shows only the
/// grandchild's own commit.
#[tokio::test]
async fn grandchild_branches_from_its_subleader() {
    let kit = SwarmKit::start_in_repo(
        vec![
            AgentDef::new(LEAD, LEAD_MODEL, Endpoint::Sse).sub_leader(),
            AgentDef::new(GRANDCHILD, GRANDCHILD_MODEL, Endpoint::Ndjson),
        ],
        Script::new().route(
            LEAD_MODEL,
            [
                Reply::tool_call(
                    "write_file",
                    serde_json::json!({ "path": "lead.txt", "content": "lead\n" }),
                ),
                Reply::tool_call("git_add", serde_json::json!({ "paths": ["lead.txt"] })),
                Reply::tool_call("git_commit", serde_json::json!({ "message": "lead" })),
                Reply::tool_call(
                    "invoke_agent",
                    serde_json::json!({ "agent": GRANDCHILD, "prompt": "write grandchild.txt" }),
                ),
                Reply::text("The grandchild wrote it."),
            ],
        ),
        Script::new().route(
            GRANDCHILD_MODEL,
            [
                Reply::tool_call(
                    "write_file",
                    serde_json::json!({ "path": "grandchild.txt", "content": "grandchild\n" }),
                ),
                Reply::text("Wrote grandchild.txt."),
            ],
        ),
    )
    .await;

    let run = kit.run_leader("have the grandchild write a file").await;
    let out = run
        .output
        .as_ref()
        .expect("the nested delegation succeeded");
    assert_eq!(
        out.response.lines().next(),
        Some("The grandchild wrote it.")
    );

    let workspace = kit.workspace();
    let lead_branch = format!("sub-agent/{LEAD}-0");
    let grandchild_branch = format!("sub-agent/{GRANDCHILD}-0");
    let lead_tip = git(&workspace, &["rev-parse", &lead_branch]);
    assert_ne!(
        lead_tip,
        git(&workspace, &["rev-parse", "main"]),
        "the sub-leader committed on its own branch before it delegated"
    );
    assert_eq!(
        git(
            &workspace,
            &["merge-base", &grandchild_branch, &lead_branch]
        ),
        lead_tip,
        "the grandchild's branch forks at the sub-leader's tip, not at the root's HEAD"
    );
    assert_eq!(
        git(
            &workspace,
            &[
                "log",
                "--format=%s",
                &format!("{lead_branch}..{grandchild_branch}")
            ]
        )
        .lines()
        .count(),
        1,
        "the grandchild's branch carries its own commit and nothing else"
    );
    let lead_tree = workspace
        .join(".chatty/worktrees")
        .join(format!("{LEAD}-0"));
    assert!(
        lead_tree
            .join(".chatty/worktrees")
            .join(format!("{GRANDCHILD}-0"))
            .join("grandchild.txt")
            .is_file(),
        "the grandchild's tree lies inside the sub-leader's"
    );

    // The evidence the sub-leader's model read: measured against its own
    // branch, so it shows the grandchild's file and not the sub-leader's.
    let lead_requests = kit.sse.requests_for(LEAD_MODEL);
    assert_eq!(lead_requests.len(), 5);
    let body = String::from_utf8_lossy(&lead_requests[4].body).replace("\\n", "\n");
    let at = body
        .find("```evidence")
        .unwrap_or_else(|| panic!("the grandchild's evidence reached the sub-leader: {body}"));
    let evidence = &body[at..at + body[at + 3..].find("```").expect("a closed block") + 6];
    assert!(
        evidence.contains(&format!("branch: {grandchild_branch}"))
            && evidence.contains(&format!("base: {lead_branch}"))
            && evidence.contains("commits: 1"),
        "{evidence}"
    );
    assert!(
        evidence.contains("grandchild.txt") && !evidence.contains("lead.txt"),
        "the diff holds only the grandchild's own commit: {evidence}"
    );
}

/// Invariant 6: a spawn context that reaches outside the calling node's own
/// is refused, naming the field, and nothing is spawned. The caller is a
/// node on a connection the root broker made, whose own context is the
/// kit's workspace and a roster of one; it calls over the wire with a
/// context of its own making.
#[tokio::test]
async fn spawn_context_is_clamped() {
    use chatty_fabric::{CallError, CallEvent, CallRequest, InvokeAgentParams, SpawnContext};
    use chatty_protocol_gateway::participant::open_connection;
    use chatty_protocol_gateway::worker::{WorkerConnection, worker_card};
    use futures::StreamExt;

    const HELPER: &str = "kit-helper";
    let kit = SwarmKit::start(
        vec![
            AgentDef::new(LEAD, LEAD_MODEL, Endpoint::Sse).sub_leader(),
            AgentDef::new(HELPER, "kit/helper", Endpoint::Ndjson),
        ],
        Script::new(),
        Script::new(),
    )
    .await;
    let registry = kit.participants();
    // A node of a spec that may call the helper (PL-S2), so the broker gets
    // as far as the context it brings.
    let connection = open_connection(&registry, LEAD, None).expect("a connection");
    let name = connection.name.clone();
    connection.worker_end.set_nonblocking(true).unwrap();
    let worker = WorkerConnection::connect(
        tokio::net::UnixStream::from_std(connection.worker_end).unwrap(),
        worker_card("test"),
    )
    .await
    .expect("welcomed");
    let transport = worker.transport();
    while !registry.is_registered(&name) {
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let tree = kit.workspace().to_string_lossy().into_owned();
    registry.set_node_context(
        &name,
        SpawnContext {
            workspace_root: Some(tree.clone()),
            base_branch: None,
            roster: vec![HELPER.to_string()],
            verification: None,
            endpoint: None,
        },
    );
    // The context the broker would derive for the helper: the caller's own,
    // with the root's endpoint for it. Each case widens one field.
    let own = SpawnContext {
        workspace_root: Some(tree),
        base_branch: None,
        roster: vec![HELPER.to_string()],
        verification: None,
        endpoint: Some(kit.ndjson.base_url()),
    };
    let outside = SpawnContext {
        workspace_root: Some(kit.root().to_string_lossy().into_owned()),
        ..own.clone()
    };
    let widened = SpawnContext {
        roster: vec![HELPER.to_string(), LEAD.to_string()],
        ..own.clone()
    };
    let overridden = SpawnContext {
        endpoint: Some("http://127.0.0.1:9/v1".to_string()),
        ..own.clone()
    };

    let (_task, _updates) = registry
        .submit_task(&name, root_task("widen your context", LEAD))
        .await
        .expect("the rogue node is connected");
    let refusals = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
    let seen = refusals.clone();
    tokio::time::timeout(
        DEADLINE,
        worker.serve_one_task(move |_task, _sink, _inputs| async move {
            for context in [outside, widened, overridden] {
                let mut call = transport
                    .call(CallRequest::InvokeAgent(InvokeAgentParams {
                        agent: HELPER.to_string(),
                        prompt: "hi".to_string(),
                        handle: None,
                        include_trace: false,
                        files: None,
                        spawn_context: Some(Box::new(context)),
                        remaining: Default::default(),
                        run: None,
                        model: None,
                    }))
                    .await
                    .expect("the call goes out");
                match call.next().await {
                    Some(Err(CallError::SpawnContextRefused { field, .. })) => {
                        seen.lock().push(field)
                    }
                    Some(Ok(CallEvent::Result(result))) => panic!("accepted: {result:?}"),
                    other => panic!("expected a refusal naming the field, got {other:?}"),
                }
            }
            Ok(())
        }),
    )
    .await
    .expect("the calls finish")
    .expect("the task ran");

    assert_eq!(
        *refusals.lock(),
        ["workspace_root", "roster", "endpoint"],
        "each widened field is refused by name"
    );
    assert!(
        kit.ndjson.requests().is_empty() && registry.names() == [name],
        "nothing was spawned for a refused context"
    );
}

/// Usage folds across two hops through the root (AGE-415): the leader's
/// total is the sum of what the fake servers reported for the sub-leader's
/// and its child's model calls, and it is the total the pre-change golden
/// recorded for the same scenario (BI-0).
#[tokio::test]
async fn usage_folds_across_two_hops() {
    use chatty_core::testing::fake_model::DEFAULT_USAGE;

    let scenario = kit_scenarios()
        .into_iter()
        .find(|s| s.name == "nested_delegation_separate_endpoints")
        .expect("the scenario exists");
    let (kit, run) = run_scenario(scenario).await;
    assert!(run.output.is_ok(), "{:?}", run.output);

    let usage = run
        .progress
        .iter()
        .find_map(|p| match p {
            InvokeAgentProgress::Finished { usage, .. } => Some(usage.clone()),
            _ => None,
        })
        .expect("the delegation finished");
    let folded = (
        usage.iter().map(|u| u.input_tokens as u64).sum::<u64>(),
        usage.iter().map(|u| u.output_tokens as u64).sum::<u64>(),
    );

    // Every request the fake servers answered reported the default usage:
    // the sub-leader's two and the helper's one.
    let requests = kit.sse.requests().len() + kit.ndjson.requests().len();
    assert_eq!(kit.sse.requests_for("kit/lead").len(), 2);
    assert_eq!(kit.ndjson.requests_for("kit/helper").len(), 1);
    let reported = (
        DEFAULT_USAGE.0 * requests as u64,
        DEFAULT_USAGE.1 * requests as u64,
    );
    assert_eq!(folded, reported, "the root's total is every hop's usage");

    let golden =
        std::fs::read_to_string(pre_fabric_dir().join("nested_delegation_separate_endpoints.txt"))
            .expect("the pre-change golden");
    assert!(
        golden.contains(&format!("usage=[input={} output={} ", folded.0, folded.1)),
        "the pre-change golden recorded the same total: {golden}"
    );
}

/// Whether `pid` holds a listening socket — a TCP port or a Unix socket
/// accepting connections — among its open descriptors.
fn listens(pid: i32) -> bool {
    let inodes: std::collections::HashSet<String> = std::fs::read_dir(format!("/proc/{pid}/fd"))
        .map(|dir| {
            dir.filter_map(|fd| std::fs::read_link(fd.ok()?.path()).ok())
                .filter_map(|link| {
                    let link = link.to_string_lossy().into_owned();
                    link.strip_prefix("socket:[")?
                        .strip_suffix(']')
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default();
    let net = |table: &str| std::fs::read_to_string(format!("/proc/{pid}/net/{table}"));
    // `st` 0A is LISTEN; the inode is the tenth column.
    let tcp_listening = ["tcp", "tcp6"].into_iter().any(|table| {
        net(table).is_ok_and(|text| {
            text.lines().skip(1).any(|line| {
                let cols: Vec<&str> = line.split_whitespace().collect();
                cols.get(3) == Some(&"0A") && cols.get(9).is_some_and(|i| inodes.contains(*i))
            })
        })
    });
    // Flags 00010000 is __SO_ACCEPTCON: a listening Unix socket.
    let unix_listening = net("unix").is_ok_and(|text| {
        text.lines().skip(1).any(|line| {
            let cols: Vec<&str> = line.split_whitespace().collect();
            cols.get(3) == Some(&"00010000") && cols.get(6).is_some_and(|i| inodes.contains(*i))
        })
    });
    tcp_listening || unix_listening
}

/// ADR-0020: one broker per root. While a sub-leader's child is mid-turn,
/// the root — this test process — is the only process of the swarm that
/// listens on anything: neither the sub-leader nor its child binds a
/// gateway port or a participant socket, and the only socket file under the
/// kit's runtime directory is the root's.
#[tokio::test]
async fn one_broker_per_root() {
    let kit = SwarmKit::start(
        vec![
            AgentDef::new(LEAD, LEAD_MODEL, Endpoint::Sse).sub_leader(),
            AgentDef::new(GRANDCHILD, GRANDCHILD_MODEL, Endpoint::Ndjson),
        ],
        Script::new().route(
            LEAD_MODEL,
            [
                Reply::tool_call("list_agents", serde_json::json!({})),
                Reply::tool_call(
                    "invoke_agent",
                    serde_json::json!({ "agent": GRANDCHILD, "prompt": "take your time" }),
                ),
                Reply::text("Done."),
            ],
        ),
        // Mid-turn long enough to look at the process tree.
        Script::new().route(GRANDCHILD_MODEL, [Reply::Delay(1500), Reply::text("done")]),
    )
    .await;
    assert!(
        listens(std::process::id() as i32),
        "the root holds the one broker"
    );

    let (seen, run) = tokio::join!(
        async {
            let deadline = std::time::Instant::now() + DEADLINE;
            loop {
                let pids = subtree(&kit);
                if pids.len() >= 2 && !kit.ndjson.requests_for(GRANDCHILD_MODEL).is_empty() {
                    let listening: Vec<i32> =
                        pids.iter().copied().filter(|&pid| listens(pid)).collect();
                    break (pids, listening);
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "the nested run never came up: {pids:?}"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        },
        kit.run_leader("ask the grandchild")
    );
    let (pids, listening) = seen;
    assert!(run.output.is_ok(), "{:?}", run.output);
    assert!(pids.len() >= 2, "the sub-leader and its child were both up");
    assert!(
        listening.is_empty(),
        "a worker of the swarm runs a broker of its own: {listening:?} of {pids:?}"
    );

    let mut sockets = Vec::new();
    let mut dirs = vec![kit.root().join("run")];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e == "sock") {
                sockets.push(path);
            }
        }
    }
    // The root's broker binds two: the shared participant socket and its
    // gateway's own (EN-0d). No worker binds any.
    sockets.sort();
    let mut roots = kit.broker().bound_sockets();
    roots.sort();
    assert_eq!(sockets, roots, "only the root binds sockets");
}

/// AGE-822, Marcel's v0.5.7 run: the workspace is a fresh `git init` with
/// nothing committed. A team that does not ask for isolation — the default
/// — runs in that shared workspace, so the unborn branch never matters:
/// the worker reads the file where the user put it, and no worktree is
/// made.
#[tokio::test]
async fn an_unisolated_team_works_in_an_empty_git_repository() {
    let kit = SwarmKit::start(
        vec![AgentDef::new(WORKER, WORKER_MODEL, Endpoint::Sse)],
        Script::new().route(
            WORKER_MODEL,
            [
                Reply::tool_call("read_file", serde_json::json!({ "path": "README.md" })),
                Reply::text("It says Chatty."),
            ],
        ),
        Script::new(),
    )
    .await;
    let workspace = kit.workspace();
    git(&workspace, &["init", "-q", "-b", "main"]);

    let run = kit.run_leader("read the readme").await;

    let out = run.output.as_ref().expect("the delegation succeeded");
    assert!(out.success, "{out:?}");
    assert_eq!(out.response, "It says Chatty.");
    let requests = kit.sse.requests_for(WORKER_MODEL);
    assert!(String::from_utf8_lossy(&requests[1].body).contains("# Chatty"));
    assert!(
        !workspace.join(".chatty/worktrees").exists(),
        "no worktree for a team that does not isolate"
    );
}

/// AGE-822: a worker that cannot be started — here a grandchild whose
/// worktree cannot be made inside its sub-leader's — is terminal for the
/// agent that called it: the sub-leader's model is not asked anything
/// after the failed call, so it cannot retry or explain git. The failure
/// travels up as the typed `worker_start_failed`, and the root hands the
/// user a card saying what failed and what to do.
#[tokio::test]
async fn worker_start_failure_is_a_user_visible_error_and_terminal_for_the_caller() {
    let kit = SwarmKit::start_in_repo(
        vec![
            AgentDef::new(LEAD, LEAD_MODEL, Endpoint::Sse).sub_leader(),
            AgentDef::new(GRANDCHILD, GRANDCHILD_MODEL, Endpoint::Ndjson),
        ],
        Script::new().route(
            LEAD_MODEL,
            [
                Reply::tool_call(
                    "invoke_agent",
                    serde_json::json!({ "agent": GRANDCHILD, "prompt": "read the readme" }),
                ),
                Reply::text("Git needs a branch; please create one and retry."),
            ],
        ),
        Script::new().route(GRANDCHILD_MODEL, [Reply::text("unreachable")]),
    )
    .await;
    // `HEAD` holds a file where the sub-leader's tree must make the
    // grandchild's worktree directory; the workspace itself does not, so
    // the sub-leader's own tree is made.
    let workspace = kit.workspace();
    std::fs::create_dir_all(workspace.join(".chatty")).expect(".chatty");
    std::fs::write(workspace.join(".chatty/worktrees"), "in the way\n").expect("blocker");
    git(&workspace, &["add", "-f", ".chatty/worktrees"]);
    git(&workspace, &["commit", "-q", "-m", "blocker"]);
    git(&workspace, &["rm", "-q", "--cached", ".chatty/worktrees"]);
    std::fs::remove_file(workspace.join(".chatty/worktrees")).expect("unblocked here");

    let run = kit.run_leader("have the grandchild read the readme").await;

    let error = run.output.as_ref().expect_err("the delegation failed");
    let failure = WorkerStartFailure::find(error)
        .unwrap_or_else(|| panic!("a typed start failure reached the root: {error}"));
    assert_eq!(failure.agent, GRANDCHILD);
    assert!(
        error.contains(STOP_NOTE),
        "the root's model is told to stop: {error}"
    );
    assert_eq!(
        kit.sse.requests_for(LEAD_MODEL).len(),
        1,
        "the sub-leader's model is not asked again after the failed start"
    );
    assert!(kit.ndjson.requests_for(GRANDCHILD_MODEL).is_empty());

    let card = run
        .progress
        .iter()
        .find_map(|p| match p {
            InvokeAgentProgress::Finished {
                success: false,
                result: Some(result),
                ..
            } => parse_card(result).map(|_| result.clone()),
            _ => None,
        })
        .expect("the user is shown a card");
    assert!(card.contains(&format!("'{GRANDCHILD}'")), "{card}");
    assert!(card.contains("What to do:"), "{card}");
    assert!(!card.contains("create one and retry"), "{card}");
}
