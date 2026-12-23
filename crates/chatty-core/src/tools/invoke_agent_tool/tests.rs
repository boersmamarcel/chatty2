use super::*;

/// AGE-932: an empty answer chunk on the wire is a heartbeat, never
/// text; every other chunk is the text it carries.
#[test]
fn an_empty_wire_text_is_a_heartbeat() {
    assert!(matches!(
        InvokeAgentProgress::from(WireProgress::heartbeat()),
        InvokeAgentProgress::Heartbeat
    ));
    assert!(matches!(
        InvokeAgentProgress::from(WireProgress::Text("hi".into())),
        InvokeAgentProgress::Text(text) if text == "hi"
    ));
}
use crate::settings::models::a2a_store::A2aAgentConfig;

fn make_agent(name: &str, url: &str, enabled: bool) -> A2aAgentConfig {
    A2aAgentConfig {
        name: name.to_string(),
        url: url.to_string(),
        api_key: None,
        enabled,
        skills: vec![],
        allow_private_network: false,
    }
}

/// Collect the progress the tool reports, as the frontend's channel does.
fn watch_progress(tool: &InvokeAgentTool) -> std::sync::mpsc::Receiver<InvokeAgentProgress> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (async_tx, mut async_rx) = tokio::sync::mpsc::unbounded_channel();
    *tool.progress_slot().lock() = Some(async_tx);
    tokio::spawn(async move {
        while let Some(event) = async_rx.recv().await {
            let _ = tx.send(event);
        }
    });
    rx
}

/// Calls that run side by side share the slot's channel: a call's events
/// are headed by its `Call` marker whenever another call sent last, and
/// by none while it keeps the channel to itself.
#[tokio::test]
async fn interleaved_calls_are_told_apart_by_their_markers() {
    let tool = InvokeAgentTool::new(vec![]);
    let rx = watch_progress(&tool);

    let send = |call: u64, text: &str| {
        let tool = tool.clone();
        let text = text.to_string();
        CALL.scope(call, async move {
            tool.send_progress(InvokeAgentProgress::Text(text));
        })
    };
    send(1, "a1").await;
    send(1, "a2").await;
    send(2, "b1").await;
    send(1, "a3").await;
    tokio::task::yield_now().await;

    let seen: Vec<String> = rx
        .try_iter()
        .map(|event| match event {
            InvokeAgentProgress::Call(call) => format!("call {call}"),
            InvokeAgentProgress::Text(text) => text,
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(seen, ["call 1", "a1", "a2", "call 2", "b1", "call 1", "a3"]);
}

fn warnings(rx: &std::sync::mpsc::Receiver<InvokeAgentProgress>) -> Vec<String> {
    rx.try_iter()
        .filter_map(|event| match event {
            InvokeAgentProgress::Text(text) if text.contains("outside your fleet") => Some(text),
            _ => None,
        })
        .collect()
}

/// ADR-0011 C5: with the flag on, a prompt leaving this user's machines is
/// said out loud before it goes. The call itself then fails — there is no
/// server at that URL — which is fine: the warning has to come first.
#[tokio::test]
async fn a_third_party_agent_is_announced_before_the_prompt_goes() {
    let tool = InvokeAgentTool::new(vec![make_agent("voucher", "http://127.0.0.1:1/a2a", true)])
        .with_external_agent_warning(true);
    let progress = watch_progress(&tool);

    let _ = tool
        .call(
            &mut ToolContext::new(),
            InvokeAgentArgs {
                agent: "voucher".to_string(),
                prompt: "summarise the contract".to_string(),
                include_trace: false,
                handle: None,
                files: None,
                model: None,
            },
        )
        .await;

    // Give the forwarding task a moment to drain the channel.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let said = warnings(&progress);
    assert_eq!(said.len(), 1, "expected exactly one warning, got {said:?}");
    assert!(said[0].contains("voucher"), "{}", said[0]);
    assert!(said[0].contains("127.0.0.1:1"), "{}", said[0]);
    assert!(
        said[0].contains("remote_configured"),
        "the warning names the origin: {}",
        said[0]
    );
}

/// AGE-2179: a delegation is noted on the caller's plan once a worker is
/// asked to start, whatever comes of it; a call refused before that (no
/// such agent, a disabled one, an empty name) is not one.
#[tokio::test]
async fn a_delegation_is_noted_on_the_callers_plan() {
    use crate::services::AgentTaskController;
    use crate::services::agent_task_controller::AgentTaskError;

    let controller = AgentTaskController::new().requiring_delegation(true);
    let mut disabled = make_agent("off", "http://127.0.0.1:1/a2a", true);
    disabled.enabled = false;
    let tool = InvokeAgentTool::new(vec![
        make_agent("voucher", "http://127.0.0.1:1/a2a", true),
        disabled,
    ])
    .with_task_controller(controller.clone());
    let verify = || {
        controller
            .write_todos(
                Some("Ship".into()),
                vec![
                    crate::services::TodoEntry::pending("t1", "Plan", "Plan it")
                        .with_status(crate::services::AgentTodoStatus::Done),
                ],
            )
            .unwrap();
        controller.verify_completion(true, "done".into(), vec!["t1: ok".into()], None)
    };
    let call = |agent: &str| InvokeAgentArgs {
        agent: agent.to_string(),
        prompt: "write the report".to_string(),
        include_trace: false,
        handle: None,
        files: None,
        model: None,
    };

    for refused in [" ", "nobody", "off"] {
        let result = tool.call(&mut ToolContext::new(), call(refused)).await;
        assert!(result.is_err(), "{refused:?} is refused");
    }
    // One nudge of the two: a pass below is the delegation, not the cap.
    assert!(matches!(verify(), Err(AgentTaskError::NotDelegated)));

    // No server at the URL: the call fails after the worker was asked.
    let failed = tool.call(&mut ToolContext::new(), call("voucher")).await;
    assert!(failed.is_err(), "nothing listens there");
    assert!(verify().unwrap().snapshot.verified);
}

/// The flag is off by default, and the hook is silent until someone turns
/// it on. Which trust policy it should carry is not decided here.
#[tokio::test]
async fn nothing_is_said_when_the_flag_is_off() {
    let tool = InvokeAgentTool::new(vec![make_agent("voucher", "http://127.0.0.1:1/a2a", true)]);
    let progress = watch_progress(&tool);

    let _ = tool
        .call(
            &mut ToolContext::new(),
            InvokeAgentArgs {
                agent: "voucher".to_string(),
                prompt: "summarise the contract".to_string(),
                include_trace: false,
                handle: None,
                files: None,
                model: None,
            },
        )
        .await;

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(warnings(&progress).is_empty());
}

/// AGE-416: a leader over its cap is refused before anything starts —
/// no `Started` progress, no HTTP call (the agent's URL has no server,
/// so reaching it would have produced a different, network error) —
/// with the typed error the model reads and the transcript renders.
#[tokio::test]
async fn a_spent_cap_refuses_the_delegation_before_it_starts() {
    use crate::services::spend_gate::FixedSpendGate;

    let tool = InvokeAgentTool::new(vec![make_agent("voucher", "http://127.0.0.1:1/a2a", true)])
        .with_spend_gate(Arc::new(FixedSpendGate::refusing(12.5, 10.0)));
    let progress = watch_progress(&tool);

    let err = tool
        .call(
            &mut ToolContext::new(),
            InvokeAgentArgs {
                agent: "voucher".to_string(),
                prompt: "summarise the contract".to_string(),
                include_trace: false,
                handle: None,
                files: None,
                model: None,
            },
        )
        .await
        .expect_err("the delegation is refused");

    let InvokeAgentError::CapExceeded(ref refused) = err else {
        panic!("expected CapExceeded, got {err:?}");
    };
    assert_eq!(refused.month_to_date_usd, 12.5);
    assert_eq!(refused.cap_usd, 10.0);
    assert_eq!(
        err.to_string(),
        "cap_exceeded: month-to-date $12.50 \u{2265} cap $10.00; no delegation started"
    );

    // What the model and the transcript see: the tool's error path, with
    // the load-bearing `Error:` prefix and the structured source intact.
    let mapped = tool.map_error(err);
    assert_eq!(
        mapped.model_feedback().unwrap_or_default(),
        "Error: invoke_agent: cap_exceeded: month-to-date $12.50 \u{2265} cap $10.00; \
         no delegation started"
    );
    let source = mapped
        .downcast_ref::<InvokeAgentError>()
        .expect("the typed error survives into the tool result");
    let InvokeAgentError::CapExceeded(refused) = source else {
        panic!("expected CapExceeded, got {source:?}");
    };
    assert_eq!(
        serde_json::to_value(refused).unwrap(),
        serde_json::json!({
            "error": "cap_exceeded",
            "month_to_date": 12.5,
            "cap_usd": 10.0,
        })
    );

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let events: Vec<InvokeAgentProgress> = progress.try_iter().collect();
    assert!(
        events.is_empty(),
        "nothing started, so nothing was reported: {events:?}"
    );
}

/// A gate that permits changes nothing: the call goes on to the agent
/// exactly as it would without a gate (and fails there, since there is
/// no server — a network failure, not a refusal).
#[tokio::test]
async fn a_gate_under_the_cap_lets_the_delegation_through() {
    use crate::services::spend_gate::FixedSpendGate;

    let tool = InvokeAgentTool::new(vec![make_agent("voucher", "http://127.0.0.1:1/a2a", true)])
        .with_spend_gate(Arc::new(FixedSpendGate::permitting()));
    let progress = watch_progress(&tool);

    let err = tool
        .call(
            &mut ToolContext::new(),
            InvokeAgentArgs {
                agent: "voucher".to_string(),
                prompt: "summarise the contract".to_string(),
                include_trace: false,
                handle: None,
                files: None,
                model: None,
            },
        )
        .await
        .expect_err("there is no server at that URL");

    assert!(
        matches!(err, InvokeAgentError::InvocationFailed(_)),
        "the call reached the agent, got {err:?}"
    );
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        progress
            .try_iter()
            .any(|e| matches!(e, InvokeAgentProgress::Started { .. })),
        "the delegation was started"
    );
}

#[tokio::test]
async fn test_invoke_not_found() {
    let tool = InvokeAgentTool::new(vec![]);

    let result = tool
        .call(
            &mut ToolContext::new(),
            InvokeAgentArgs {
                agent: "nonexistent".to_string(),
                prompt: "hello".to_string(),
                include_trace: false,
                handle: None,
                files: None,
                model: None,
            },
        )
        .await;

    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(matches!(err, InvokeAgentError::NotFound(_)));
    assert!(err.to_string().contains("nonexistent"));
}

#[tokio::test]
async fn test_invoke_disabled_remote_agent() {
    let agent = make_agent("my-agent", "https://example.com/a2a", false);
    let tool = InvokeAgentTool::new(vec![agent]);

    let result = tool
        .call(
            &mut ToolContext::new(),
            InvokeAgentArgs {
                agent: "my-agent".to_string(),
                prompt: "hello".to_string(),
                include_trace: false,
                handle: None,
                files: None,
                model: None,
            },
        )
        .await;

    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), InvokeAgentError::Disabled(_)));
}

/// RC-3: the broker keeps handles, so a remote agent refuses one
/// before anything is sent; a plain call's arguments need no handle.
#[tokio::test]
async fn a_remote_agent_refuses_a_handle() {
    let tool = InvokeAgentTool::new(vec![make_agent(
        "my-agent",
        "https://example.com/a2a",
        true,
    )]);
    let error = tool
        .call(
            &mut ToolContext::new(),
            InvokeAgentArgs {
                agent: "my-agent".to_string(),
                prompt: "hello".to_string(),
                include_trace: false,
                handle: Some("fixer".to_string()),
                files: None,
                model: None,
            },
        )
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("handle 'fixer' can only keep a local agent's"),
        "{error}"
    );
    let plain: InvokeAgentArgs =
        serde_json::from_value(serde_json::json!({"agent": "a", "prompt": "p"})).unwrap();
    assert_eq!(plain.handle, None);
}

/// AGE-1653: the model may name which of its input files a sub-agent
/// reads, as an optional list of names; absent stays absent.
#[test]
fn the_tool_offers_files_as_an_optional_list_of_names() {
    let parameters = InvokeAgentTool::new(vec![]).parameters();
    assert_eq!(
        parameters["properties"]["files"]["type"],
        serde_json::json!("array")
    );
    assert_eq!(
        parameters["properties"]["files"]["items"],
        serde_json::json!({ "type": "string" })
    );
    assert!(
        !parameters["required"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("files"))
    );
    let args =
        |value: serde_json::Value| -> InvokeAgentArgs { serde_json::from_value(value).unwrap() };
    assert_eq!(
        args(serde_json::json!({"agent": "a", "prompt": "p"})).files,
        None
    );
    assert_eq!(
        args(serde_json::json!({"agent": "a", "prompt": "p", "files": []})).files,
        Some(vec![])
    );
    assert_eq!(
        args(serde_json::json!({"agent": "a", "prompt": "p", "files": ["a.csv"]})).files,
        Some(vec!["a.csv".to_string()])
    );
}

/// A fabric that keeps the `files` of every call it is made, then
/// refuses it.
#[derive(Default)]
struct KeepsFiles(Mutex<Vec<Option<Vec<String>>>>);

#[async_trait::async_trait]
impl Transport for KeepsFiles {
    async fn call(&self, req: CallRequest) -> Result<chatty_fabric::CallStream, CallError> {
        use futures::StreamExt;
        let CallRequest::InvokeAgent(params) = req else {
            panic!("an invoke");
        };
        self.0.lock().push(params.files);
        Ok(
            futures::stream::iter([Err(CallError::Delegation(Refusal::TooDeep {
                depth: 5,
                max: 4,
            }))])
            .boxed(),
        )
    }
}

/// AGE-1653: a local agent's call carries the model's `files` as they
/// are onto `agent.invoke`, absent, empty or named; the host applies
/// them.
#[tokio::test]
async fn files_reach_the_fabric_call() {
    let fabric = Arc::new(KeepsFiles::default());
    let tool = InvokeAgentTool::new(vec![])
        .with_local_agents(vec!["data-coder".to_string()])
        .with_transport(fabric.clone());
    let cases = [
        None,
        Some(Vec::new()),
        Some(vec!["a.csv".to_string(), "b.txt".to_string()]),
    ];
    for files in cases.clone() {
        tool.call(
            &mut ToolContext::new(),
            InvokeAgentArgs {
                agent: "data-coder".to_string(),
                prompt: "count the rows".to_string(),
                include_trace: false,
                handle: None,
                files,
                model: None,
            },
        )
        .await
        .expect_err("the fabric refused");
    }
    assert_eq!(*fabric.0.lock(), cases);
}

/// AGE-1653: a remote agent has no input files of the caller's to
/// narrow, so a call naming `files` (even none) is refused before
/// anything is sent.
#[tokio::test]
async fn a_remote_agent_refuses_files() {
    let tool = InvokeAgentTool::new(vec![make_agent(
        "my-agent",
        "https://example.com/a2a",
        true,
    )]);
    for files in [Vec::new(), vec!["a.csv".to_string()]] {
        let error = tool
            .call(
                &mut ToolContext::new(),
                InvokeAgentArgs {
                    agent: "my-agent".to_string(),
                    prompt: "hello".to_string(),
                    include_trace: false,
                    handle: None,
                    files: Some(files),
                    model: None,
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(&error, InvokeAgentError::InvocationFailed(text)
                if text.contains("'my-agent' is a remote agent; `files` can only narrow")),
            "{error}"
        );
    }
}

/// PL-U5: a WASM module is never an agent. A name only a module
/// carries is not found, and the error lists the roster's specs.
#[tokio::test]
async fn a_module_name_is_not_an_agent_and_the_roster_is_offered() {
    let tool = InvokeAgentTool::new(vec![])
        .with_local_agents(crate::agent_spec::roster_names_from(&[], None, None));

    let err = tool
        .call(
            &mut ToolContext::new(),
            InvokeAgentArgs {
                agent: "benford".to_string(),
                prompt: "analyze data".to_string(),
                include_trace: false,
                handle: None,
                files: None,
                model: None,
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, InvokeAgentError::NotFound(_)), "{err}");
    assert!(err.to_string().contains("local-agent"), "{err}");
}

/// A roster spec is reached through the broker, which this tool needs:
/// without one it says so rather than falling through to anything.
#[tokio::test]
async fn a_roster_spec_needs_the_broker() {
    let tool = InvokeAgentTool::new(vec![]).with_local_agents(["data-analyst"]);

    let err = tool
        .call(
            &mut ToolContext::new(),
            InvokeAgentArgs {
                agent: "data-analyst".to_string(),
                prompt: "Sum column b of data.csv".to_string(),
                include_trace: false,
                handle: None,
                files: None,
                model: None,
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, InvokeAgentError::InvocationFailed(_)),
        "{err}"
    );
    assert!(err.to_string().contains("broker connection"), "{err}");
}

/// A broker that is configured but fails to start says why, to the
/// user: not just the generic "no broker" text (AGE-759).
#[tokio::test]
async fn a_broker_that_fails_to_start_says_why() {
    struct FailingBroker;

    #[async_trait::async_trait]
    impl LazyBroker for FailingBroker {
        async fn transport(&self) -> anyhow::Result<Option<Arc<dyn Transport>>> {
            Err(anyhow::anyhow!(
                "failed to create module registry: out of wasm memory"
            ))
        }

        fn bound_sockets(&self) -> Vec<std::path::PathBuf> {
            Vec::new()
        }
    }

    let tool = InvokeAgentTool::new(vec![])
        .with_local_agents(["data-analyst"])
        .with_lazy_broker(Arc::new(FailingBroker));

    let err = tool
        .call(
            &mut ToolContext::new(),
            InvokeAgentArgs {
                agent: "data-analyst".to_string(),
                prompt: "Sum column b of data.csv".to_string(),
                include_trace: false,
                handle: None,
                files: None,
                model: None,
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, InvokeAgentError::InvocationFailed(_)),
        "{err}"
    );
    let text = err.to_string();
    assert!(text.contains("the broker failed to start"), "{text}");
    assert!(text.contains("out of wasm memory"), "{text}");
}

#[tokio::test]
async fn test_invoke_empty_agent_name() {
    let tool = InvokeAgentTool::new(vec![]);

    let result = tool
        .call(
            &mut ToolContext::new(),
            InvokeAgentArgs {
                agent: "  ".to_string(),
                prompt: "hello".to_string(),
                include_trace: false,
                handle: None,
                files: None,
                model: None,
            },
        )
        .await;

    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), InvokeAgentError::NotFound(_)));
}

#[tokio::test]
async fn test_invoke_empty_prompt() {
    let tool = InvokeAgentTool::new(vec![]);

    let result = tool
        .call(
            &mut ToolContext::new(),
            InvokeAgentArgs {
                agent: "some-agent".to_string(),
                prompt: "".to_string(),
                include_trace: false,
                handle: None,
                files: None,
                model: None,
            },
        )
        .await;

    assert!(result.is_err());
    assert!(matches!(
        result.unwrap_err(),
        InvokeAgentError::InvocationFailed(_)
    ));
}

/// PL-D4: a local spec outranks a remote that shares its name, as
/// `list_agents` reports (AGE-1131).
#[tokio::test]
async fn test_local_spec_takes_precedence_over_remote() {
    let refusal = Refusal::NotExposed {
        callee: "shared-name".to_string(),
    };
    let remote = make_agent("shared-name", "https://example.com/a2a", true);
    let tool = InvokeAgentTool::new(vec![remote])
        .with_local_agents(["shared-name"])
        .with_transport(Arc::new(Refusing(refusal.clone())));

    let err = tool
        .call(
            &mut ToolContext::new(),
            InvokeAgentArgs {
                agent: "shared-name".to_string(),
                prompt: "hello".to_string(),
                include_trace: false,
                handle: None,
                files: None,
                model: None,
            },
        )
        .await
        .unwrap_err();

    // The refusal can only come from the fabric: the local path ran.
    assert!(matches!(err, InvokeAgentError::Refused(r) if r == refusal));
}

/// A remote named like a node (`<spec>-<n>`) is still reached, and gets
/// no node hint: nodes are not callable by name, a remote is.
#[tokio::test]
async fn a_remote_named_like_a_node_is_reached() {
    let remote = make_agent("voucher-agent-0", "https://example.com/a2a", false);
    let tool = InvokeAgentTool::new(vec![remote]).with_local_agents(["voucher-agent"]);
    let err = tool
        .call(
            &mut ToolContext::new(),
            InvokeAgentArgs {
                agent: "voucher-agent-0".to_string(),
                prompt: "hi".to_string(),
                include_trace: false,
                handle: None,
                files: None,
                model: None,
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, InvokeAgentError::Disabled(_)), "{err}");
}

#[tokio::test]
async fn a_node_name_gets_a_clear_error() {
    let tool = InvokeAgentTool::new(vec![]).with_local_agents(["local-coder"]);
    let err = tool
        .call(
            &mut ToolContext::new(),
            InvokeAgentArgs {
                agent: "local-coder-0".to_string(),
                prompt: "hi".to_string(),
                include_trace: false,
                handle: None,
                files: None,
                model: None,
            },
        )
        .await
        .unwrap_err();
    let text = err.to_string();
    assert!(matches!(err, InvokeAgentError::NotFound(_)));
    assert!(text.contains("running node of 'local-coder'"), "{text}");
}

/// Serve one SSE reply made of `events` (JSON-RPC `result` objects),
/// then end the body cleanly, and return the agent's URL.
async fn scripted_stream(events: Vec<serde_json::Value>) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let mut buffer = [0u8; 4096];
        let _ = socket.read(&mut buffer).await;
        let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n";
        let _ = socket.write_all(head.as_bytes()).await;
        for result in events {
            let frame = format!(
                "data:{}\n\n",
                serde_json::json!({ "jsonrpc": "2.0", "id": 1, "result": result })
            );
            let _ = socket
                .write_all(format!("{:x}\r\n{frame}\r\n", frame.len()).as_bytes())
                .await;
        }
        let _ = socket.write_all(b"0\r\n\r\n").await;
        let _ = socket.flush().await;
    });
    format!("http://127.0.0.1:{port}")
}

async fn call_scripted(
    events: Vec<serde_json::Value>,
) -> Result<InvokeAgentOutput, InvokeAgentError> {
    let url = scripted_stream(events).await;
    let tool = InvokeAgentTool::new(vec![make_agent("worker", &url, true)]);
    tool.call(
        &mut ToolContext::new(),
        InvokeAgentArgs {
            agent: "worker".to_string(),
            prompt: "do the thing".to_string(),
            include_trace: false,
            handle: None,
            files: None,
            model: None,
        },
    )
    .await
}

fn artifact(text: &str) -> serde_json::Value {
    serde_json::json!({ "id": "t", "final": false,
        "artifact": { "parts": [{ "text": text }], "lastChunk": true } })
}

/// AGE-1051: a stream that ends after an artifact, with no completed or
/// failed status, is a failed delegation, not a success.
#[tokio::test]
async fn stream_ending_without_terminal_status_fails() {
    let err = call_scripted(vec![artifact("partial answer")])
        .await
        .expect_err("no terminal status must fail");
    match err {
        InvokeAgentError::InvocationFailed(text) => {
            assert!(
                text.contains("stream ended before the task finished"),
                "{text}"
            )
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

/// AGE-1051: the same stream with a `completed` status stays a success.
#[tokio::test]
async fn stream_with_completed_status_stays_success() {
    let completed = serde_json::json!({
        "id": "t", "final": true, "status": { "state": "completed" } });
    let out = call_scripted(vec![artifact("full answer"), completed])
        .await
        .expect("a completed stream succeeds");
    assert!(out.success);
    assert_eq!(out.response, "full answer");
}

fn completed_with(message: &str) -> serde_json::Value {
    serde_json::json!({ "id": "t", "final": true, "status": {
        "state": "completed", "message": { "parts": [{ "text": message }] } } })
}

/// A remote agent that answers in the completed status message and sends
/// no artifact still delivers its answer.
#[tokio::test]
async fn completed_status_message_is_the_answer_without_an_artifact() {
    let out = call_scripted(vec![completed_with("The answer is 42")])
        .await
        .expect("a completed stream succeeds");
    assert!(out.success);
    assert_eq!(out.response, "The answer is 42");
}

/// An artifact that already filled the response wins over the status message.
#[tokio::test]
async fn completed_status_message_does_not_replace_an_artifact() {
    let out = call_scripted(vec![artifact("full answer"), completed_with("other")])
        .await
        .expect("a completed stream succeeds");
    assert_eq!(out.response, "full answer");
}

/// The trace branch still runs when the completed status carries a message.
#[tokio::test]
async fn completed_status_with_message_still_returns_the_trace() {
    let completed = serde_json::json!({ "id": "t", "final": true, "status": {
        "state": "completed",
        "message": { "parts": [{ "text": "done" }] },
        "metadata": { "trace": "step 1; step 2" } } });
    let url = scripted_stream(vec![completed]).await;
    let tool = InvokeAgentTool::new(vec![make_agent("worker", &url, true)]);
    let out = tool
        .call(
            &mut ToolContext::new(),
            InvokeAgentArgs {
                agent: "worker".to_string(),
                prompt: "do the thing".to_string(),
                include_trace: true,
                handle: None,
                files: None,
                model: None,
            },
        )
        .await
        .expect("a completed stream succeeds");
    assert_eq!(out.response, "done");
    assert_eq!(out.trace.as_deref(), Some("step 1; step 2"));
}

/// A fabric that refuses every call with one [`Refusal`].
struct Refusing(Refusal);

#[async_trait::async_trait]
impl Transport for Refusing {
    async fn call(&self, _req: CallRequest) -> Result<chatty_fabric::CallStream, CallError> {
        use futures::StreamExt;
        Ok(futures::stream::iter([Err(CallError::Delegation(self.0.clone()))]).boxed())
    }
}

/// DP-2: a broker's refusal reaches the model as the tool's error, with
/// the exact text of each reason after the `Error: invoke_agent: `
/// prefix, and the typed refusal survives as the error's source.
#[tokio::test]
async fn refusal_text_golden() {
    let s = |v: &str| v.to_string();
    for (refusal, text) in [
        (
            Refusal::Cycle {
                chain: vec![s("coordinator"), s("reviewer")],
                callee: s("coordinator"),
            },
            "Error: invoke_agent: cycle: coordinator \u{2192} reviewer \u{2192} coordinator",
        ),
        (
            Refusal::TooDeep { depth: 5, max: 4 },
            "Error: invoke_agent: too_deep: depth 5 > max 4",
        ),
        (
            Refusal::NotListed {
                caller: s("reviewer"),
                callee: s("data-coder"),
            },
            "Error: invoke_agent: not_listed: reviewer may not call data-coder",
        ),
        (
            Refusal::NotExposed {
                callee: s("data-coder"),
            },
            "Error: invoke_agent: not_exposed: data-coder is not exposed",
        ),
        (
            Refusal::CallerNotAllowed {
                caller: s("reviewer"),
                callee: s("data-coder"),
            },
            "Error: invoke_agent: caller_not_allowed: data-coder does not accept calls \
             from reviewer",
        ),
    ] {
        let tool = InvokeAgentTool::new(vec![])
            .with_local_agents(vec![s("data-coder")])
            .with_transport(Arc::new(Refusing(refusal.clone())));
        let progress = watch_progress(&tool);
        let err = tool
            .call(
                &mut ToolContext::new(),
                InvokeAgentArgs {
                    agent: s("data-coder"),
                    prompt: s("fix it"),
                    include_trace: false,
                    handle: None,
                    files: None,
                    model: None,
                },
            )
            .await
            .expect_err("the broker refused");
        let mapped = tool.map_error(err);
        assert_eq!(mapped.model_feedback().unwrap_or_default(), text);
        let source = mapped
            .downcast_ref::<InvokeAgentError>()
            .expect("the typed error survives into the tool result");
        assert!(
            matches!(source, InvokeAgentError::Refused(r) if *r == refusal),
            "{source:?}"
        );
        tokio::task::yield_now().await;
        let events: Vec<_> = progress.try_iter().collect();
        assert!(
            matches!(
                events.last(),
                Some(InvokeAgentProgress::Finished { success: false, .. })
            ),
            "the transcript's card ends failed: {events:?}"
        );
    }
}

/// A broker that forwards one approval to the root's call, waits for
/// the root's verdict, and only then answers the call.
struct Forwarding {
    request: chatty_fabric::ApprovalRequest,
    verdicts: Arc<Mutex<Vec<(String, ApprovalVerdict)>>>,
    answered: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl Transport for Forwarding {
    async fn call(&self, _req: CallRequest) -> Result<chatty_fabric::CallStream, CallError> {
        use futures::StreamExt;
        let approve = CallEvent::Approve {
            id: "approval-7".into(),
            request: self.request.clone(),
        };
        let answered = self.answered.clone();
        Ok(async_stream::stream! {
            yield Ok(approve);
            // The call stays open until the root has answered.
            answered.notified().await;
            yield Ok(CallEvent::Result(CallResult::Invoked(InvokeAgentOutcome {
                success: true,
                response: "done".into(),
                error: None,
                metadata: None,
                messages: Vec::new(),
                cancelled_by_user: false,
                handle: None,
                behind_by: None,
            })));
        }
        .boxed())
    }

    async fn approve(&self, id: &str, verdict: ApprovalVerdict) -> Result<(), CallError> {
        self.verdicts.lock().push((id.to_string(), verdict));
        self.answered.notify_one();
        Ok(())
    }
}

/// EN-2a: the card for a forwarded approval shows what the worker sent
/// literally — bidi overrides, escape sequences and other control
/// characters escaped, line breaks visible, a cut marked — and the
/// human's verdict goes back to the broker under the broker's id.
#[tokio::test]
async fn approval_card_escapes_bidi_and_control_chars() {
    use crate::models::execution_approval_store::{
        ApprovalDecision, ExecutionApprovalStore, LITERAL_CAP,
    };
    use crate::models::write_approval_store::WriteApprovalStore;

    let long = "x".repeat(LITERAL_CAP + 10);
    let request = chatty_fabric::ApprovalRequest {
        kind: chatty_fabric::ApprovalKind::Exec,
        command_or_path: format!(
            "[shell] rm -rf ~/\u{202e}gpj.exe\nrm -rf /\u{1b}[2K\u{1b}[1A echo safe\u{200b}\t{long}"
        ),
        diff_stat: None,
        asker: Some(chatty_fabric::Asker {
            agent: "coder-0\u{2067}".into(),
            chain: vec!["root".into(), "lead\r\nroot".into(), "coder".into()],
        }),
    };
    let mut execution = ExecutionApprovalStore::new();
    let (raised_tx, mut raised) = tokio::sync::mpsc::unbounded_channel();
    let (resolved_tx, _resolved) = tokio::sync::mpsc::unbounded_channel();
    execution.set_notifiers(raised_tx, resolved_tx);
    let broker = Arc::new(Forwarding {
        request,
        verdicts: Arc::default(),
        answered: Arc::default(),
    });
    let tool = InvokeAgentTool::new(vec![])
        .with_local_agents(["coder"])
        .with_transport(broker.clone())
        .with_approvals(
            execution.get_pending_approvals(),
            WriteApprovalStore::new().get_pending_approvals(),
        );
    let run = tokio::spawn(async move {
        tool.call(
            &mut ToolContext::new(),
            InvokeAgentArgs {
                agent: "coder".into(),
                prompt: "go".into(),
                include_trace: false,
                handle: None,
                files: None,
                model: None,
            },
        )
        .await
    });

    let card = raised.recv().await.expect("the root's human is asked");
    let shown = format!(
        "[shell] rm -rf ~/\\u{{202e}}gpj.exe\\nrm -rf /\\u{{001b}}[2K\\u{{001b}}[1A echo safe\\u{{200b}}\\t{}",
        "x".repeat(LITERAL_CAP - 54)
    );
    assert_eq!(
        card.command,
        format!("{shown}… [64 more characters not shown]"),
        "the card's line is the request, literally, with the cut marked"
    );
    assert_eq!(card.detail.command_or_path, card.command);
    assert!(
        !card.is_sandboxed,
        "a forwarded approval is never sandboxed"
    );
    let asker = card.detail.asker.clone().expect("the broker's stamp");
    assert_eq!(asker.agent, "coder-0\\u{2067}");
    assert_eq!(asker.chain, ["root", "lead\\r\\nroot", "coder"]);
    assert!(
        !card.command.chars().any(|c| c.is_control()
            || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')),
        "nothing on the card is invisible or reorders it"
    );

    assert!(execution.resolve(&card.id, ApprovalDecision::Approved));
    run.await.unwrap().expect("the call completes");
    assert_eq!(
        broker.verdicts.lock().as_slice(),
        [("approval-7".to_string(), ApprovalVerdict::Approved)]
    );
}

/// ADR-0123: `model` takes a tier or an exact model id, and refuses anything else.
#[test]
fn invoke_agent_takes_a_model_tier_or_an_exact_id() {
    assert_eq!(requested_model("Opus").unwrap(), "opus");
    assert_eq!(requested_model(" sonnet ").unwrap(), "sonnet");
    assert_eq!(
        requested_model("claude-sonnet-5-5").unwrap(),
        "claude-sonnet-5-5"
    );
    assert_eq!(
        requested_model("anthropic/claude-opus-5-5").unwrap(),
        "anthropic/claude-opus-5-5"
    );
    for bad in ["", "best", "gpt", "claude sonnet", "x;rm", &"a-".repeat(80)] {
        assert!(requested_model(bad).is_err(), "{bad:?}");
    }
    let args: InvokeAgentArgs =
        serde_json::from_value(serde_json::json!({"agent": "a", "prompt": "p", "model": "opus"}))
            .unwrap();
    assert_eq!(args.model.as_deref(), Some("opus"));
    let parameters = InvokeAgentTool::new(vec![]).parameters();
    assert_eq!(parameters["properties"]["model"]["type"], "string");
}
