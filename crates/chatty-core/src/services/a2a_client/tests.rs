use super::*;

#[test]
fn parse_sse_status_update() {
    let block = r#"data: {"jsonrpc":"2.0","id":1,"result":{"id":"task-abc","status":{"state":"working"},"final":false}}"#;
    let evt = parse_sse_event(block).unwrap();
    match evt {
        A2aStreamEvent::StatusUpdate {
            task_id,
            state,
            is_final,
            ..
        } => {
            assert_eq!(task_id, "task-abc");
            assert_eq!(state, "working");
            assert!(!is_final);
        }
        _ => panic!("Expected StatusUpdate"),
    }
}

#[test]
fn parse_sse_input_required_carries_the_request() {
    let block = r#"data: {"jsonrpc":"2.0","id":1,"result":{"id":"task-abc","status":{"state":"input-required","message":{"parts":[{"type":"text","text":"Which database?"}]},"metadata":{"clarification":{"id":"req-1","questions":[{"id":"q1","question":"Which database?","options":["Postgres","SQLite"]}]}}},"final":false}}"#;
    let evt = parse_sse_event(block).unwrap();
    let A2aStreamEvent::StatusUpdate {
        state,
        message,
        metadata,
        ..
    } = evt
    else {
        panic!("Expected StatusUpdate");
    };
    assert_eq!(state, "input-required");
    assert_eq!(message.as_deref(), Some("Which database?"));
    let request = A2aClarificationRequest::from_status_metadata(metadata.as_ref())
        .expect("the request is in the metadata");
    assert_eq!(request.id, "req-1");
    assert_eq!(request.questions[0].options, vec!["Postgres", "SQLite"]);
}

#[test]
fn a_status_without_a_request_cannot_be_answered() {
    assert!(A2aClarificationRequest::from_status_metadata(None).is_none());
    let usage_only = json!({ "usage": { "inputTokens": 1 } });
    assert!(A2aClarificationRequest::from_status_metadata(Some(&usage_only)).is_none());
}

/// AGE-415 / AGE-682: the terminal status's `metadata.usage`, spelled
/// as the broker's worker mapper writes it, reads back as one
/// `TokenUsage` per line, each naming its model.
#[test]
fn a_terminal_status_carries_the_workers_usage() {
    let block = r#"data: {"jsonrpc":"2.0","id":1,"result":{"id":"task-abc","status":{"state":"completed","metadata":{"usage":{"inputTokens":120,"outputTokens":34,"cacheReadTokens":900,"cacheWriteTokens":50,"lines":[{"model":{"provider":"ollama","model_id":"qwen3:32b"},"inputTokens":120,"outputTokens":34,"cacheReadTokens":900,"cacheWriteTokens":50,"at":1790000000000,"durationMs":1500}]}}},"final":true}}"#;
    let A2aStreamEvent::StatusUpdate { metadata, .. } = parse_sse_event(block).unwrap() else {
        panic!("Expected StatusUpdate");
    };
    let lines = usage_from_status_metadata(metadata.as_ref());
    assert_eq!(lines.len(), 1, "usage is in the metadata");
    let usage = &lines[0];
    assert_eq!(usage.input_tokens, 120);
    assert_eq!(usage.output_tokens, 34);
    assert_eq!(usage.cache_read_tokens, 900);
    assert_eq!(usage.cache_write_tokens, 50);
    assert_eq!(
        usage.model,
        Some(ModelRef {
            provider: crate::settings::models::providers_store::ProviderType::Ollama,
            model_id: "qwen3:32b".to_string(),
        })
    );
    assert_eq!(
        usage.at,
        Some(UNIX_EPOCH + Duration::from_millis(1_790_000_000_000))
    );
    assert_eq!(usage.duration_ms, 1500);
    assert_eq!(usage.delegated_to, None, "the caller names the agent");

    assert!(usage_from_status_metadata(None).is_empty());
    let clarification_only = json!({ "clarification": { "id": "r", "questions": [] } });
    assert!(usage_from_status_metadata(Some(&clarification_only)).is_empty());
}

/// What the writer writes, the reader reads — model, tokens and time,
/// line for line.
#[test]
fn usage_lines_round_trip_through_the_metadata() {
    let line = TokenUsage {
        model: Some(ModelRef {
            provider: crate::settings::models::providers_store::ProviderType::OpenRouter,
            model_id: "anthropic/claude-sonnet-5".to_string(),
        }),
        at: Some(UNIX_EPOCH + Duration::from_millis(1_790_000_000_123)),
        duration_ms: 42,
        cache_read_tokens: 7,
        cache_write_tokens: 3,
        ..TokenUsage::new(100, 20)
    };
    let metadata = json!({ "usage": wire_usage(std::slice::from_ref(&line)) });
    let back = usage_from_status_metadata(Some(&metadata));
    assert_eq!(back.len(), 1);
    assert_eq!(back[0].model, line.model);
    assert_eq!(back[0].at, line.at);
    assert_eq!(back[0].duration_ms, 42);
    assert_eq!(
        (
            back[0].input_tokens,
            back[0].output_tokens,
            back[0].cache_read_tokens,
            back[0].cache_write_tokens
        ),
        (100, 20, 7, 3)
    );
    assert_eq!(back[0].delegated_to, None, "the worker's own line");

    // A line the worker forwarded keeps the path below it (AGE-665).
    let forwarded = TokenUsage {
        delegated_to: Some("coder/tester".to_string()),
        ..line
    };
    let metadata = json!({ "usage": wire_usage(&[forwarded]) });
    let back = usage_from_status_metadata(Some(&metadata));
    assert_eq!(back[0].delegated_to.as_deref(), Some("coder/tester"));
}

/// AGE-682: a line that does not parse costs only itself, not the rest
/// of the worker's report.
#[test]
fn a_bad_usage_line_is_skipped_not_the_report() {
    let metadata = json!({ "usage": { "lines": [
        { "inputTokens": 10, "outputTokens": 2 },
        { "model": { "provider": "no_such_provider", "model_id": "x" }, "inputTokens": 5 },
        { "inputTokens": 7 },
    ] } });
    let lines = usage_from_status_metadata(Some(&metadata));
    let inputs: Vec<u32> = lines.iter().map(|l| l.input_tokens).collect();
    assert_eq!(inputs, vec![10, 7]);
}

/// AGE-682: a report with the four totals but no `lines` still counts,
/// as one line naming no model; a report with neither is no usage.
#[test]
fn totals_without_lines_are_one_unattributed_line() {
    let metadata = json!({ "usage": { "inputTokens": 30, "outputTokens": 15 } });
    let lines = usage_from_status_metadata(Some(&metadata));
    assert_eq!(lines.len(), 1);
    assert_eq!((lines[0].input_tokens, lines[0].output_tokens), (30, 15));
    assert_eq!(lines[0].model, None);

    assert!(usage_from_status_metadata(Some(&json!({ "usage": {} }))).is_empty());
}

/// AGE-467: a worker's compacted trace rides the terminal status next to
/// its usage, under its own key, and only when the metadata carries one.
#[test]
fn a_terminal_status_carries_the_workers_trace() {
    let trace = "### read_file (ok)\ninput: {}\noutput: # Chatty";
    let metadata = json!({ "trace": trace });
    assert_eq!(
        trace_from_status_metadata(Some(&metadata)).as_deref(),
        Some(trace)
    );

    assert!(trace_from_status_metadata(None).is_none());
    let usage_only = json!({ "usage": { "inputTokens": 1 } });
    assert!(trace_from_status_metadata(Some(&usage_only)).is_none());
}

/// The two keys ride the same metadata object without disturbing each
/// other — what the mapper's terminal status actually sends when a
/// parent asked for both (AGE-467).
#[test]
fn usage_and_trace_round_trip_from_the_same_metadata() {
    let trace = "### read_file (ok)\ninput: {}\noutput: # Chatty";
    let metadata = json!({
        "usage": wire_usage(&[TokenUsage::new(120, 34)]),
        "trace": trace,
    });

    let usage = usage_from_status_metadata(Some(&metadata));
    assert_eq!(usage.len(), 1, "usage is in the metadata");
    assert_eq!((usage[0].input_tokens, usage[0].output_tokens), (120, 34));
    assert_eq!(
        trace_from_status_metadata(Some(&metadata)).as_deref(),
        Some(trace),
        "the trace reads back independently of the usage key"
    );
}

/// RC-0 (AGE-649): a captured conversation rides the terminal status
/// under its own key, independent of usage and trace.
#[test]
fn a_terminal_status_carries_the_workers_conversation() {
    let metadata = json!({ "conversation": [{"role": "user", "content": "hi"}] });
    let conversation = conversation_from_status_metadata(Some(&metadata))
        .expect("the conversation is in the metadata");
    assert_eq!(conversation[0]["content"], "hi");

    assert!(conversation_from_status_metadata(None).is_none());
    let usage_only = json!({ "usage": { "inputTokens": 1 } });
    assert!(conversation_from_status_metadata(Some(&usage_only)).is_none());
}

/// An oversized conversation reports its byte count instead, under a
/// different key, so the two never collide.
#[test]
fn a_too_large_conversation_reports_its_byte_count_instead() {
    let metadata = json!({ "conversationTooLarge": 33_554_433u64 });
    assert!(conversation_from_status_metadata(Some(&metadata)).is_none());
    assert_eq!(
        conversation_too_large_from_status_metadata(Some(&metadata)),
        Some(33_554_433)
    );
    assert!(conversation_too_large_from_status_metadata(None).is_none());
}

#[test]
fn parse_sse_artifact_update() {
    let block = r#"data: {"jsonrpc":"2.0","id":1,"result":{"id":"task-abc","artifact":{"parts":[{"type":"text","text":"Hello world"}],"index":0,"lastChunk":true}}}"#;
    let evt = parse_sse_event(block).unwrap();
    match evt {
        A2aStreamEvent::ArtifactUpdate {
            task_id,
            text,
            last_chunk,
        } => {
            assert_eq!(task_id, "task-abc");
            assert_eq!(text, "Hello world");
            assert!(last_chunk);
        }
        _ => panic!("Expected ArtifactUpdate"),
    }
}

#[test]
fn parse_sse_completed_final() {
    let block = r#"data: {"jsonrpc":"2.0","id":1,"result":{"id":"task-123","status":{"state":"completed"},"final":true}}"#;
    let evt = parse_sse_event(block).unwrap();
    match evt {
        A2aStreamEvent::StatusUpdate {
            state, is_final, ..
        } => {
            assert_eq!(state, "completed");
            assert!(is_final);
        }
        _ => panic!("Expected StatusUpdate"),
    }
}

#[test]
fn parse_sse_empty_block_returns_none() {
    assert!(parse_sse_event("").is_none());
    assert!(parse_sse_event("event: keep-alive").is_none());
}

#[test]
fn parse_sse_with_space_after_colon() {
    let block = r#"data:{"jsonrpc":"2.0","id":1,"result":{"id":"t","status":{"state":"working"},"final":false}}"#;
    let evt = parse_sse_event(block);
    assert!(evt.is_some());
}

// ── AGE-319: what the delegation transport may and may not bound ────────

/// An SSE server that sends `frames` `gap` apart, then the terminal one.
///
/// Stands in for a broker carrying a delegated turn: the frames are its
/// keep-alives and progress, the gap is how quiet it goes between them.
async fn sse_server(frames: usize, gap: Duration) -> (String, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a loopback port");
    let port = listener.local_addr().expect("the bound address").port();

    let server = tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let mut buffer = [0u8; 2048];
        let _ = socket.read(&mut buffer).await;
        let _ = socket
            .write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n",
            )
            .await;

        // Each frame goes out first and the gap follows it, so a caller
        // always sees the stream alive before it can see it go quiet.
        for _ in 0..frames {
            let frame = "data:{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"id\":\"t\",\
                         \"status\":{\"state\":\"working\"},\"final\":false}}\n\n";
            let chunked = format!("{:x}\r\n{}\r\n", frame.len(), frame);
            if socket.write_all(chunked.as_bytes()).await.is_err() {
                return;
            }
            tokio::time::sleep(gap).await;
        }

        let last = "data:{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"id\":\"t\",\
                    \"status\":{\"state\":\"completed\"},\"final\":true}}\n\n";
        let chunked = format!("{:x}\r\n{}\r\n0\r\n\r\n", last.len(), last);
        let _ = socket.write_all(chunked.as_bytes()).await;
        let _ = socket.flush().await;
    });

    (format!("http://127.0.0.1:{port}"), server)
}

fn agent(url: &str) -> A2aAgentConfig {
    A2aAgentConfig {
        name: "worker".to_string(),
        url: url.to_string(),
        api_key: None,
        enabled: true,
        skills: vec![],
        allow_private_network: false,
    }
}

/// Drive a delegation to its end, reporting how many events arrived and
/// how it finished. The count matters: a test that expects a *silence*
/// failure has to know the stream was alive first, or a refused
/// connection would satisfy it just as well.
async fn drive(client: &A2aClient, url: &str) -> (usize, Result<()>) {
    use futures::StreamExt;

    let mut stream = match client
        .send_message_stream(&agent(url), "do the thing")
        .await
    {
        Ok(stream) => stream,
        Err(error) => return (0, Err(error)),
    };
    let mut seen = 0usize;
    while let Some(event) = stream.next().await {
        if let Err(error) = event {
            return (seen, Err(error));
        }
        seen += 1;
    }
    (seen, Ok(()))
}

/// A delegation may take longer than the silence budget and still finish:
/// the transport bounds gaps, not duration. Before AGE-319 this was a
/// total timeout, so a turn that outlived it died mid-answer however
/// chatty the far side was.
#[tokio::test]
async fn a_stream_may_run_far_longer_than_its_silence_budget() {
    let gap = Duration::from_millis(40);
    let (url, _server) = sse_server(12, gap).await;
    // Runs ~480 ms in 40 ms steps, against a 200 ms budget for any one
    // step: more than twice as long as a total timeout of that size.
    let client = A2aClient::for_delegation_with_read_timeout(Duration::from_millis(200));

    let (seen, outcome) = drive(&client, &url).await;
    outcome.expect("a long but talkative delegation completes");
    assert_eq!(seen, 13, "every frame arrives, including the terminal one");
}

/// Silence is still a failure — that is what the read timeout is for, and
/// it is why dropping the total timeout does not mean waiting forever on a
/// socket nobody is on the other end of.
#[tokio::test]
async fn a_stream_that_goes_quiet_fails() {
    // One frame, then a gap five times the budget.
    let (url, _server) = sse_server(1, Duration::from_millis(400)).await;
    let client = A2aClient::for_delegation_with_read_timeout(Duration::from_millis(80));

    let (seen, outcome) = drive(&client, &url).await;
    assert!(
        seen > 0,
        "the stream has to be alive before it goes quiet, or this proves nothing"
    );
    assert!(
        outcome.is_err(),
        "a stream silent past the read timeout must fail"
    );
}

/// The ordering AGE-319 is about, checked where a reader will see it. The
/// compile-time assertion in this module is what enforces it.
#[test]
fn the_transport_outlasts_the_question_it_carries() {
    assert!(
        DELEGATION_READ_TIMEOUT > CLARIFICATION_TIMEOUT,
        "a question nobody answers must fail as an unanswered question, \
         not as a dead socket"
    );
}

#[test]
fn a_failed_task_is_an_error_that_carries_its_reason() {
    let reply = json!({
        "result": {
            "id": "task-1",
            "status": {
                "state": "failed",
                "message": { "parts": [{ "type": "text", "text": "the worker asked: Which database?" }] },
            },
            "artifacts": [{ "parts": [{ "type": "text", "text": "" }] }],
        }
    });

    let error = task_outcome(&reply).expect_err("a failed task is not a success");
    let text = format!("{error:#}");
    assert!(text.contains("Which database?"), "{text}");
    assert!(text.contains("failed"), "{text}");
}

#[test]
fn a_failed_task_without_a_reason_still_fails() {
    let reply = json!({ "result": { "status": { "state": "failed" } } });
    let error = task_outcome(&reply).expect_err("still an error");
    assert!(format!("{error:#}").contains("no reason"));
}

#[test]
fn a_completed_task_returns_its_text() {
    let reply = json!({
        "result": {
            "status": { "state": "completed" },
            "artifacts": [{ "parts": [{ "type": "text", "text": "42" }] }],
        }
    });
    assert_eq!(task_outcome(&reply).unwrap(), "42");
}

/// An agent that says nothing about state is taken at its word, as before:
/// this reads a failure, it does not invent one.
#[test]
fn a_reply_without_a_state_is_still_its_text() {
    let reply = json!({
        "result": { "artifacts": [{ "parts": [{ "type": "text", "text": "hello" }] }] }
    });
    assert_eq!(task_outcome(&reply).unwrap(), "hello");
}

#[test]
fn agent_card_supports_streaming_field() {
    let card = AgentCard {
        name: "test".to_string(),
        description: "test agent".to_string(),
        skills: vec![],
        supports_streaming: true,
    };
    assert!(card.supports_streaming);
}

/// SEC-16 / AGE-756: a remote A2A agent configured with a plain
/// `http://` URL to a real host must be refused before any request
/// leaves — never dialed, so a prompt, an answer, or the agent's bearer
/// token never has the chance to cross the wire in clear text.
#[tokio::test]
async fn plain_http_remote_agent_is_refused() {
    let client = A2aClient::new();
    let remote = agent("http://voucher-agent.example.com/a2a");

    let err = client
        .fetch_agent_card(&remote)
        .await
        .expect_err("a plain-http remote agent card fetch must be refused");
    assert!(format!("{err:#}").contains("https"), "{err:#}");

    let err = client
        .send_message(&remote, "hi")
        .await
        .expect_err("a plain-http remote agent send must be refused");
    assert!(format!("{err:#}").contains("https"), "{err:#}");

    let err = client
        .send_task_input(&remote, "task-1", "req-1", &[])
        .await
        .expect_err("a plain-http remote agent answer must be refused");
    assert!(format!("{err:#}").contains("https"), "{err:#}");
}

/// A loopback A2A agent — e.g. a locally running dev worker — keeps
/// working over `http://`; only a real remote host requires TLS.
#[tokio::test]
async fn loopback_http_is_allowed() {
    let client = A2aClient::new();
    let local = agent("http://127.0.0.1:1/a2a");

    // The gate itself must not be what refuses this: it fails for a
    // mundane reason (nothing listens on this port), not as insecure.
    let err = client
        .send_message(&local, "hi")
        .await
        .expect_err("nothing listens on this port");
    assert!(
        !format!("{err:#}").contains("plain http"),
        "a loopback agent must not be rejected as insecure: {err:#}"
    );
}

// ── AGE-767: the A2A edge (ADR-0021 step 0) ────────────────────────────

use crate::services::ssrf_guard::HostLookup;
use std::collections::VecDeque;
use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A resolver stub: answers from a script, in order, and counts lookups.
struct Scripted {
    answers: Mutex<VecDeque<std::io::Result<Vec<IpAddr>>>>,
    calls: AtomicUsize,
}

impl Scripted {
    fn new(answers: Vec<std::io::Result<Vec<IpAddr>>>) -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(answers.into()),
            calls: AtomicUsize::new(0),
        })
    }
}

impl HostLookup for Scripted {
    fn lookup(
        &self,
        _host: &str,
    ) -> Pin<Box<dyn Future<Output = std::io::Result<Vec<IpAddr>>> + Send>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let answer = self
            .answers
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(std::io::Error::other("stub: no scripted answer left")));
        Box::pin(async move { answer })
    }
}

fn ip(text: &str) -> IpAddr {
    text.parse().unwrap()
}

/// Read one HTTP request off `socket`: the headers, then as much body
/// as `content-length` says.
async fn read_request(socket: &mut tokio::net::TcpStream) -> String {
    use tokio::io::AsyncReadExt;
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&raw[..end]).to_lowercase();
            let length = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if raw.len() >= end + 4 + length {
                return String::from_utf8_lossy(&raw).into_owned();
            }
        }
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => return String::from_utf8_lossy(&raw).into_owned(),
            Ok(n) => raw.extend_from_slice(&chunk[..n]),
        }
    }
}

/// A loopback HTTP server that answers each connection with the next
/// canned response, closing it after, and hands back what it was sent.
async fn http_server(responses: Vec<String>) -> (u16, tokio::task::JoinHandle<Vec<String>>) {
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let mut seen = Vec::new();
        for response in responses {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            seen.push(read_request(&mut socket).await);
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
        seen
    });
    (port, server)
}

fn json_response(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

const COMPLETED: &str = r#"{"jsonrpc":"2.0","id":1,"result":{"status":{"state":"completed"},"artifacts":[{"parts":[{"text":"done"}]}]}}"#;

/// Nothing may have connected to `listener`: a connection, had one been
/// made, would be waiting in its backlog.
async fn assert_never_connected(listener: &tokio::net::TcpListener, why: &str) {
    let accepted = tokio::time::timeout(Duration::from_millis(200), listener.accept()).await;
    assert!(accepted.is_err(), "{why}");
}

/// The stub first answers the checked address, then — a rebinding name —
/// a private one. Each connection resolves exactly once and goes to what
/// that lookup returned; the rebound answer is refused, never dialed.
///
/// The TLS rule (AGE-756) only lets a plain-http test server sit behind
/// `localhost`, whose admitted class is loopback, so loopback plays the
/// checked address and `10.0.0.5` the private one it is rebound to. A
/// public name rebound to loopback is refused the same way, before any
/// connection (the second half), under the production policy.
#[tokio::test]
async fn a2a_refuses_private_address_after_rebind() {
    let (port, server) = http_server(vec![json_response(COMPLETED)]).await;
    let lookup = Scripted::new(vec![Ok(vec![ip("127.0.0.1")]), Ok(vec![ip("10.0.0.5")])]);
    let client = A2aClient::with_lookup(lookup.clone());
    let local = agent(&format!("http://localhost:{port}/a2a"));

    let text = client
        .send_message(&local, "hi")
        .await
        .expect("the checked address is the one connected to");
    assert_eq!(text, "done");
    assert_eq!(lookup.calls.load(Ordering::SeqCst), 1, "resolved once");

    let err = client
        .send_message(&local, "hi")
        .await
        .expect_err("a name rebound to a private address must be refused");
    assert!(format!("{err:#}").contains("SSRF"), "{err:#}");
    assert_eq!(lookup.calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        server.await.unwrap().len(),
        1,
        "only the checked address was reached"
    );

    // A public name answering loopback: refused at resolution, so the
    // loopback server listening there is never connected to.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let lookup = Scripted::new(vec![Ok(vec![ip("127.0.0.1")])]);
    let client = A2aClient::with_lookup(lookup);
    let err = client
        .send_message(
            &agent(&format!("https://agent.example.com:{port}/a2a")),
            "hi",
        )
        .await
        .expect_err("a public name resolving to loopback must be refused");
    assert!(format!("{err:#}").contains("SSRF"), "{err:#}");
    assert_never_connected(&listener, "a refused address must never be dialed").await;
}

// ── AGE-806: per-agent opt-in for private-network agents ───────────────

/// Without the opt-in (the default, `allow_private_network: false`), a
/// hostname that resolves to a private address is refused — unchanged
/// from before the flag existed.
#[tokio::test]
async fn a2a_private_address_refused_without_opt_in() {
    let lookup = Scripted::new(vec![Ok(vec![ip("10.0.0.5")])]);
    let client = A2aClient::with_lookup(lookup);
    let remote = agent("https://agent.lan.example/a2a");
    assert!(!remote.allow_private_network);

    let err = client
        .send_message(&remote, "hi")
        .await
        .expect_err("a name resolving to a private address must be refused without the opt-in");
    assert!(format!("{err:#}").contains("SSRF"), "{err:#}");
}

/// With the opt-in on, a hostname resolving to a LAN or Tailscale (CGN)
/// address is admitted by the resolver: the attempt then fails for an
/// ordinary reason — nothing listens on this port — never as SSRF. Same
/// technique as `loopback_http_is_allowed`: the gate itself must not be
/// what refuses this. The exact ranges (RFC-1918, `100.64.0.0/10`, ULA)
/// are covered address-by-address in `ssrf_guard`'s
/// `a2a_peer_with_bypass_on_admits_lan_and_tailscale_names`; this proves
/// the A2A client actually wires the per-agent flag through to the
/// resolver it dials with.
#[tokio::test]
async fn a2a_lan_and_tailscale_admitted_with_opt_in() {
    let lookup = Scripted::new(vec![Ok(vec![ip("127.0.0.1")])]);
    let client = A2aClient::with_lookup(lookup);
    let mut remote = agent("https://agent.lan.example:1/a2a");
    remote.allow_private_network = true;

    let err = client
        .send_message(&remote, "hi")
        .await
        .expect_err("nothing listens on this port");
    assert!(
        !format!("{err:#}").contains("SSRF"),
        "the opt-in must admit a resolved private address: {err:#}"
    );
}

/// Cloud metadata (`169.254.0.0/16`) stays refused even with the opt-in
/// on — that carve-out is applied before the flag is ever consulted.
#[tokio::test]
async fn a2a_opt_in_still_refuses_link_local_metadata() {
    let lookup = Scripted::new(vec![Ok(vec![ip("169.254.169.254")])]);
    let client = A2aClient::with_lookup(lookup);
    let mut remote = agent("https://agent.lan.example/a2a");
    remote.allow_private_network = true;

    let err = client
        .send_message(&remote, "hi")
        .await
        .expect_err("cloud metadata must stay refused even with the opt-in");
    assert!(format!("{err:#}").contains("SSRF"), "{err:#}");
}

/// The opt-in lives on the agent config, not the client or a global
/// setting: one client, one resolved address, and only one of the two
/// agents has the flag set.
#[tokio::test]
async fn a2a_opt_in_is_per_agent() {
    let lookup = Scripted::new(vec![
        Ok(vec![ip("127.0.0.1")]), // agent-a, opted in
        Ok(vec![ip("127.0.0.1")]), // agent-b, not opted in
    ]);
    let client = A2aClient::with_lookup(lookup);

    let mut agent_a = agent("https://agent-a.lan.example:1/a2a");
    agent_a.allow_private_network = true;
    let err_a = client
        .send_message(&agent_a, "hi")
        .await
        .expect_err("nothing listens on this port");
    assert!(
        !format!("{err_a:#}").contains("SSRF"),
        "agent-a's own opt-in must admit it: {err_a:#}"
    );

    let mut agent_b = agent("https://agent-b.lan.example:1/a2a");
    agent_b.allow_private_network = false;
    let err_b = client
        .send_message(&agent_b, "hi")
        .await
        .expect_err("agent-b has no opt-in, so the same address must be refused");
    assert!(
        format!("{err_b:#}").contains("SSRF"),
        "agent-a's opt-in must not leak to agent-b: {err_b:#}"
    );
}

#[tokio::test]
async fn a2a_resolution_error_refuses() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let local = agent(&format!("http://localhost:{port}/a2a"));
    let lookup = Scripted::new(vec![
        Err(std::io::Error::other("stub: resolver down")),
        Err(std::io::Error::other("stub: resolver down")),
        Ok(vec![]),
    ]);
    let client = A2aClient::with_lookup(lookup);

    let err = client
        .fetch_agent_card(&local)
        .await
        .expect_err("card must be refused");
    assert!(
        format!("{err:#}").contains("could not be resolved"),
        "{err:#}"
    );
    let err = match client.send_message_stream(&local, "hi").await {
        Ok(_) => panic!("a stream must be refused"),
        Err(err) => err,
    };
    assert!(
        format!("{err:#}").contains("could not be resolved"),
        "{err:#}"
    );
    let err = client
        .send_message(&local, "hi")
        .await
        .expect_err("an empty answer too");
    assert!(format!("{err:#}").contains("no address"), "{err:#}");

    assert_never_connected(&listener, "an unresolved name must never be dialed").await;
}

#[tokio::test]
async fn a2a_does_not_follow_redirect() {
    let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let elsewhere = format!(
        "http://127.0.0.1:{}/steal",
        target.local_addr().unwrap().port()
    );
    let redirect = format!(
        "HTTP/1.1 307 Temporary Redirect\r\nlocation: {elsewhere}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
    );
    let (port, server) = http_server(vec![redirect.clone(), redirect.clone(), redirect]).await;
    let mut keyed = agent(&format!("http://127.0.0.1:{port}/a2a"));
    keyed.api_key = Some("agent-key".to_string());
    let client = A2aClient::new();

    let err = client
        .send_message(&keyed, "hi")
        .await
        .expect_err("a redirect is an error");
    assert!(
        format!("{err:#}").contains("do not follow redirects"),
        "{err:#}"
    );
    let err = match client.send_message_stream(&keyed, "hi").await {
        Ok(_) => panic!("a redirected stream must fail"),
        Err(err) => err,
    };
    assert!(
        format!("{err:#}").contains("do not follow redirects"),
        "{err:#}"
    );
    let err = client
        .fetch_agent_card(&keyed)
        .await
        .expect_err("a redirected card too");
    assert!(
        format!("{err:#}").contains("do not follow redirects"),
        "{err:#}"
    );

    assert_eq!(server.await.unwrap().len(), 3);
    assert_never_connected(&target, "the redirect target must never be requested").await;
}

/// An SSE server that writes `chunks` as they are, then holds the
/// connection open for `hold`.
async fn raw_sse_server(chunks: Vec<String>, hold: Duration) -> String {
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        read_request(&mut socket).await;
        let _ = socket
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n")
            .await;
        for chunk in chunks {
            let framed = format!("{:x}\r\n{chunk}\r\n", chunk.len());
            if socket.write_all(framed.as_bytes()).await.is_err() {
                return;
            }
        }
        let _ = socket.flush().await;
        tokio::time::sleep(hold).await;
    });
    format!("http://127.0.0.1:{port}")
}

const WORKING: &str = "data:{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"id\":\"t\",\"status\":{\"state\":\"working\"},\"final\":false}}\n\n";

#[tokio::test]
async fn a2a_sse_over_cap_fails_call() {
    let limits = A2aLimits {
        max_event_bytes: 1024,
        max_stream_bytes: 4096,
        idle_timeout: Duration::from_millis(300),
    };
    let client = A2aClient::new().with_limits(limits);

    // One event larger than the event cap, never terminated.
    let huge = format!("data:{}", "x".repeat(2048));
    let url = raw_sse_server(vec![huge], Duration::from_secs(5)).await;
    let (seen, outcome) = drive(&client, &url).await;
    let err = outcome.expect_err("an oversized event must fail the call");
    assert_eq!(seen, 0);
    assert!(format!("{err:#}").contains("event cap"), "{err:#}");

    // Small events that add up past the stream cap.
    let url = raw_sse_server(vec![WORKING.to_string(); 64], Duration::from_secs(5)).await;
    let (_, outcome) = drive(&client, &url).await;
    let err = outcome.expect_err("a stream past its total cap must fail the call");
    assert!(format!("{err:#}").contains("stream cap"), "{err:#}");

    // One event, then silence past the idle timeout.
    let url = raw_sse_server(vec![WORKING.to_string()], Duration::from_secs(5)).await;
    let (seen, outcome) = drive(&client, &url).await;
    let err = outcome.expect_err("a stream idle past its timeout must fail the call");
    assert_eq!(seen, 1, "the stream was alive before it went quiet");
    assert!(format!("{err:#}").contains("sent nothing"), "{err:#}");
}

/// Every A2A request carries the called agent's own bearer and nothing
/// else that could be a credential: not another agent's key, not a
/// provider key, no cookie; and an agent without a key gets none.
#[tokio::test]
async fn a2a_sends_only_its_own_credential() {
    let card = r#"{"name":"a","skills":[],"capabilities":{"streaming":false}}"#;
    let (port, server) = http_server(vec![
        json_response(card),
        json_response(COMPLETED),
        json_response(COMPLETED),
        json_response(COMPLETED),
        json_response(COMPLETED),
    ])
    .await;
    let url = format!("http://127.0.0.1:{port}/a2a");
    let with_key = |key: Option<&str>| A2aAgentConfig {
        api_key: key.map(str::to_string),
        ..agent(&url)
    };
    let (a, b, none) = (
        with_key(Some("key-a")),
        with_key(Some("key-b")),
        with_key(None),
    );
    let client = A2aClient::new();

    client.fetch_agent_card(&a).await.expect("card");
    client.send_message(&a, "hi").await.expect("send");
    let _ = drive(&client, &url).await; // no key: `drive` uses `agent(url)`
    client.send_message(&b, "hi").await.expect("send b");
    client.send_message(&none, "hi").await.expect("send none");
    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 5);

    let allowed = [
        "host",
        "user-agent",
        "accept",
        "accept-encoding",
        "content-type",
        "content-length",
        "authorization",
    ];
    for (request, expected) in
        requests
            .iter()
            .zip([Some("key-a"), Some("key-a"), None, Some("key-b"), None])
    {
        let headers: Vec<(String, String)> = request
            .split("\r\n\r\n")
            .next()
            .unwrap()
            .lines()
            .skip(1)
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_string()))
            .collect();
        for (name, _) in &headers {
            assert!(
                allowed.contains(&name.as_str()),
                "unexpected header {name}: {request}"
            );
        }
        let auth: Vec<&str> = headers
            .iter()
            .filter(|(k, _)| k == "authorization")
            .map(|(_, v)| v.as_str())
            .collect();
        match expected {
            Some(key) => assert_eq!(auth, vec![format!("Bearer {key}").as_str()]),
            None => assert!(auth.is_empty(), "no key configured, none sent: {request}"),
        }
        let other = if expected == Some("key-a") {
            "key-b"
        } else {
            "key-a"
        };
        assert!(
            !request.contains(other),
            "another agent's key leaked: {request}"
        );
    }
}

// ── AGE-1050: a failure reply is a failure, not an empty answer ─────────

/// Run `message/stream` against a server that sends `response` once and
/// collect every item the stream yields.
async fn stream_items(response: String) -> Vec<Result<A2aStreamEvent>> {
    use futures::StreamExt;

    let (port, server) = http_server(vec![response]).await;
    let url = format!("http://127.0.0.1:{port}");
    let client = A2aClient::new();
    let mut stream = client
        .send_message_stream(&agent(&url), "do the thing")
        .await
        .expect("the stream opens");
    let mut items = Vec::new();
    while let Some(item) = stream.next().await {
        items.push(item);
    }
    server.await.unwrap();
    items
}

#[tokio::test]
async fn plain_json_failed_task_is_one_failed_status() {
    let body = r#"{"jsonrpc":"2.0","id":1,"result":{"id":"t1","status":{"state":"failed","message":{"parts":[{"kind":"text","text":"quota exceeded"}]}}}}"#;
    let items = stream_items(json_response(body)).await;

    assert_eq!(items.len(), 1, "exactly one event: {items:?}");
    match items[0].as_ref().expect("a status, not an Err") {
        A2aStreamEvent::StatusUpdate {
            state,
            is_final,
            message,
            ..
        } => {
            assert_eq!(state, "failed");
            assert!(*is_final);
            let message = message.as_deref().unwrap_or_default();
            assert!(message.contains("quota exceeded"), "{message}");
        }
        other => panic!("expected a failed StatusUpdate, got {other:?}"),
    }
    assert!(
        !items
            .iter()
            .any(|i| matches!(i, Ok(A2aStreamEvent::ArtifactUpdate { .. }))),
        "a failed task must not produce an artifact"
    );
}

#[tokio::test]
async fn plain_json_rpc_error_is_a_failed_status() {
    let body = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"Method not found"}}"#;
    let items = stream_items(json_response(body)).await;

    assert_eq!(items.len(), 1, "exactly one event: {items:?}");
    match items[0].as_ref().expect("a status, not an Err") {
        A2aStreamEvent::StatusUpdate {
            state,
            is_final,
            message,
            ..
        } => {
            assert_eq!(state, "failed");
            assert!(*is_final);
            let message = message.as_deref().unwrap_or_default();
            assert!(message.contains("Method not found"), "{message}");
        }
        other => panic!("expected a failed StatusUpdate, got {other:?}"),
    }
}

#[tokio::test]
async fn sse_error_block_without_result_is_an_err() {
    let body =
        "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":-32000,\"message\":\"boom\"}}\n\n";
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let items = stream_items(response).await;

    let err = items
        .iter()
        .find_map(|i| i.as_ref().err())
        .expect("the error block must surface as an Err");
    assert!(format!("{err:#}").contains("boom"), "{err:#}");
}

/// Like `raw_sse_server`, but the chunks are raw bytes (so one can end inside
/// a multi-byte character) and each is sent alone, a moment apart.
async fn raw_sse_server_bytes(chunks: Vec<Vec<u8>>) -> String {
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        read_request(&mut socket).await;
        let _ = socket
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n")
            .await;
        for chunk in chunks {
            let mut framed = format!("{:x}\r\n", chunk.len()).into_bytes();
            framed.extend_from_slice(&chunk);
            framed.extend_from_slice(b"\r\n");
            if socket.write_all(&framed).await.is_err() || socket.flush().await.is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        let _ = socket.write_all(b"0\r\n\r\n").await;
        let _ = socket.shutdown().await;
    });
    format!("http://127.0.0.1:{port}")
}

async fn collect_events(client: &A2aClient, url: &str) -> Vec<A2aStreamEvent> {
    use futures::StreamExt;
    let mut stream = client
        .send_message_stream(&agent(url), "do the thing")
        .await
        .expect("the stream opens");
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event.expect("no stream error"));
    }
    events
}

fn artifact_texts(events: &[A2aStreamEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            A2aStreamEvent::ArtifactUpdate { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

const DONE: &str = "data:{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"id\":\"t\",\"status\":{\"state\":\"completed\"},\"final\":true}}\n\n";

#[tokio::test]
async fn text_split_over_network_pieces_arrives_unchanged() {
    let event = "data:{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"id\":\"t\",\"artifact\":{\"parts\":[{\"text\":\"héllo €\"}]}}}\n\n"
        .as_bytes()
        .to_vec();
    let e_acute = event.windows(2).position(|w| w == "é".as_bytes()).unwrap();
    let euro = event.windows(3).position(|w| w == "€".as_bytes()).unwrap();
    let chunks = vec![
        event[..e_acute + 1].to_vec(),
        event[e_acute + 1..euro + 1].to_vec(),
        event[euro + 1..euro + 2].to_vec(),
        event[euro + 2..].to_vec(),
        DONE.as_bytes().to_vec(),
    ];
    let url = raw_sse_server_bytes(chunks).await;
    let events = collect_events(&A2aClient::new(), &url).await;
    assert_eq!(artifact_texts(&events), vec!["héllo €".to_string()]);
}

#[tokio::test]
async fn crlf_separator_split_across_pieces_keeps_both_events() {
    let first = "data:{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"id\":\"t\",\"artifact\":{\"parts\":[{\"text\":\"one\"}]}}}";
    let second = "data:{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"id\":\"t\",\"artifact\":{\"parts\":[{\"text\":\"two\"}]}}}";
    let chunks = vec![
        format!("{first}\r\n\r").into_bytes(),
        format!("\n{second}\r\n\r\n").into_bytes(),
        DONE.replace('\n', "\r\n").into_bytes(),
    ];
    let url = raw_sse_server_bytes(chunks).await;
    let events = collect_events(&A2aClient::new(), &url).await;
    assert_eq!(
        artifact_texts(&events),
        vec!["one".to_string(), "two".to_string()]
    );
}

#[tokio::test]
async fn stream_fallback_reads_every_reply_shape() {
    let bodies = [
        r#"{"result":{"output":"hello"}}"#,
        r#"{"result":"hello"}"#,
        r#"{"result":{"artifacts":[{"parts":["hello"]}]}}"#,
    ];
    for body in bodies {
        let (port, _server) = http_server(vec![json_response(body)]).await;
        let events = collect_events(&A2aClient::new(), &format!("http://127.0.0.1:{port}")).await;
        assert_eq!(artifact_texts(&events), vec!["hello".to_string()], "{body}");
        assert!(
            events.iter().any(|e| matches!(
                e,
                A2aStreamEvent::StatusUpdate { state, .. } if state == "completed"
            )),
            "{body}"
        );
    }
}

// ── AGE-3597: whole answers, and a rejected task is a failure ───────────

#[test]
fn a_streamed_artifact_joins_all_its_text_parts() {
    let block = r#"data: {"result":{"id":"t","artifact":{"parts":[{"text":"a"},{"text":"b"},{"text":"c"}]}}}"#;
    match parse_sse_event(block).unwrap() {
        A2aStreamEvent::ArtifactUpdate { text, .. } => assert_eq!(text, "abc"),
        other => panic!("expected an artifact, got {other:?}"),
    }
    let block = r#"data: {"result":{"id":"t","artifact":{"parts":[{"kind":"data","data":{"x":1}},{"kind":"text","text":"answer"}]}}}"#;
    match parse_sse_event(block).unwrap() {
        A2aStreamEvent::ArtifactUpdate { text, .. } => assert_eq!(text, "answer"),
        other => panic!("expected an artifact, got {other:?}"),
    }
}

#[test]
fn a_status_message_joins_its_text_parts() {
    let block = r#"data: {"result":{"id":"t","status":{"state":"working","message":{"parts":[{"text":"one "},{"text":"two"}]}}}}"#;
    match parse_sse_event(block).unwrap() {
        A2aStreamEvent::StatusUpdate { message, .. } => {
            assert_eq!(message.as_deref(), Some("one two"));
        }
        other => panic!("expected a status, got {other:?}"),
    }
}

#[test]
fn rejected_task_is_a_failure_with_the_agents_reason() {
    let reply = json!({
        "result": { "status": { "state": "rejected",
            "message": { "parts": [{ "type": "text", "text": "no budget" }] } } }
    });
    let error = task_outcome(&reply).expect_err("a rejected task is a failure");
    assert!(format!("{error:#}").contains("no budget"));

    let bare = json!({ "result": { "status": { "state": "rejected" } } });
    let error = task_outcome(&bare).expect_err("still a failure");
    assert!(format!("{error:#}").contains("the agent gave no reason"));
}

#[test]
fn artifact_text_joins_all_text_parts() {
    let two =
        json!({"result": {"id": "t", "artifact": {"parts": [{"text": "ab"}, {"text": "cd"}]}}});
    match parse_sse_event(&format!("data:{two}")) {
        Some(A2aStreamEvent::ArtifactUpdate { text, .. }) => assert_eq!(text, "abcd"),
        other => panic!("{other:?}"),
    }
    let one = json!({"result": {"id": "t", "artifact": {"parts": [{"text": "ab"}]}}});
    match parse_sse_event(&format!("data:{one}")) {
        Some(A2aStreamEvent::ArtifactUpdate { text, .. }) => assert_eq!(text, "ab"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_reply_with_two_artifacts_returns_both_texts() {
    let reply = json!({
        "result": {
            "status": { "state": "completed" },
            "artifacts": [
                { "parts": [{ "kind": "data", "data": {} }, { "text": "first" }] },
                { "parts": [{ "text": "sec" }, { "text": "ond" }] },
            ],
        }
    });
    assert_eq!(task_outcome(&reply).unwrap(), "first\nsecond");
}

#[test]
fn a_rejected_task_is_an_error_that_carries_its_reason() {
    let reply = json!({
        "result": { "status": {
            "state": "rejected",
            "message": { "parts": [{ "text": "not allowed for this caller" }] },
        } }
    });
    let error = task_outcome(&reply).expect_err("a rejected task is not a success");
    assert!(format!("{error:#}").contains("not allowed for this caller"));
}

#[test]
fn a_rejected_or_canceled_status_event_is_a_final_failure() {
    for state in ["rejected", "canceled"] {
        let block = format!(
            r#"data: {{"result":{{"id":"t","status":{{"state":"{state}","message":{{"parts":[{{"text":"nope"}}]}}}}}}}}"#
        );
        match parse_sse_event(&block).unwrap() {
            A2aStreamEvent::StatusUpdate {
                state: got,
                is_final,
                message,
                ..
            } => {
                assert_eq!(got, "failed");
                assert!(is_final);
                assert_eq!(
                    message.as_deref(),
                    Some(format!("the agent's task {state}: nope").as_str())
                );
            }
            other => panic!("expected a status, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn plain_json_rejected_task_is_one_failed_status() {
    let body = r#"{"jsonrpc":"2.0","id":1,"result":{"id":"t1","status":{"state":"rejected","message":{"parts":[{"text":"not allowed"}]}}}}"#;
    let items = stream_items(json_response(body)).await;
    assert_eq!(items.len(), 1, "{items:?}");
    match items[0].as_ref().expect("a status") {
        A2aStreamEvent::StatusUpdate {
            state,
            is_final,
            message,
            ..
        } => {
            assert_eq!(state, "failed");
            assert!(*is_final);
            assert!(
                message
                    .as_deref()
                    .unwrap_or_default()
                    .contains("not allowed")
            );
        }
        other => panic!("expected a failed StatusUpdate, got {other:?}"),
    }
}
