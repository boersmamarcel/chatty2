use super::*;

fn drain(frames: &mut SseFrames, chunk: &str) -> Vec<(String, String)> {
    frames.push(chunk.as_bytes()).expect("under the limit")
}

/// AGE-2156: a stream that never sends a newline, a line too long, and a
/// frame of many lines too long together each stop the parser with an
/// error instead of growing its buffer; at the limit is fine.
#[test]
fn a_line_or_frame_over_the_limit_is_an_error_not_a_growing_buffer() {
    let mut endless = SseFrames::with_max_bytes(16);
    assert!(drain(&mut endless, "data: 0123456789").is_empty());
    assert_eq!(endless.push(b"abcdef"), Err(SseTooLarge(16)));

    let mut long_line = SseFrames::with_max_bytes(16);
    assert_eq!(
        long_line.push(b"data: 0123456789abcdef\n\n"),
        Err(SseTooLarge(16))
    );

    let mut long_frame = SseFrames::with_max_bytes(16);
    assert_eq!(
        long_frame.push(b"event: text\ndata: 012345\ndata: 678901\ndata: 2345\n\n"),
        Err(SseTooLarge(16))
    );

    // 16 bytes of data over two lines (7 + newline + 8), then a blank
    // line: one frame, and the count starts again for the next.
    let mut at_limit = SseFrames::with_max_bytes(16);
    let frame = "event: t\ndata:0123456\ndata:01234567\n\n";
    assert_eq!(
        drain(&mut at_limit, frame),
        vec![("t".to_string(), "0123456\n01234567".to_string())]
    );
    assert_eq!(drain(&mut at_limit, frame).len(), 1);

    assert_eq!(
        SseTooLarge(MAX_SSE_FRAME_BYTES).to_string(),
        "the server sent an event larger than 32 MiB, the most this app reads"
    );
}

#[test]
fn parses_one_frame_per_event() {
    let mut frames = SseFrames::default();
    let out = drain(
        &mut frames,
        "event: turn_started\ndata: \"TurnStarted\"\n\nevent: text\ndata: {\"Text\":\"hi\"}\n\n",
    );
    assert_eq!(
        out,
        vec![
            ("turn_started".to_string(), "\"TurnStarted\"".to_string()),
            ("text".to_string(), "{\"Text\":\"hi\"}".to_string()),
        ]
    );
}

#[test]
fn a_frame_split_across_chunks_is_reassembled() {
    let mut frames = SseFrames::default();
    assert!(drain(&mut frames, "event: te").is_empty());
    assert!(drain(&mut frames, "xt\ndata: {\"Text\":\"par").is_empty());
    let out = drain(&mut frames, "tial\"}\n\n");
    assert_eq!(
        out,
        vec![("text".to_string(), "{\"Text\":\"partial\"}".to_string())]
    );
}

#[test]
fn a_multibyte_character_split_across_chunks_decodes_intact() {
    let mut frames = SseFrames::default();
    assert!(
        frames
            .push(b"event: text\ndata: {\"Text\":\"caf\xC3")
            .unwrap()
            .is_empty()
    );
    let out = frames.push(b"\xA9\"}\n\n").unwrap();
    assert_eq!(
        out,
        vec![("text".to_string(), "{\"Text\":\"café\"}".to_string())]
    );
    let (name, data) = &out[0];
    match decode_frame(name, data) {
        Ok(HostedFrame::Session(SessionEvent::Text(t))) => assert_eq!(t, "café"),
        other => panic!("unexpected decode: {other:?}"),
    }
}

#[test]
fn a_repeated_data_field_is_joined_with_newlines() {
    let mut frames = SseFrames::default();
    let out = drain(&mut frames, "event: text\ndata: one\ndata: two\n\n");
    assert_eq!(out, vec![("text".to_string(), "one\ntwo".to_string())]);
}

#[test]
fn decodes_every_wire_event_back_into_a_session_event() {
    // The contract is that the wire is a *serialization of* SessionEvent,
    // so a round trip through serde is the whole decoder.
    for event in [
        SessionEvent::TurnStarted,
        SessionEvent::Text("hi".into()),
        SessionEvent::ToolCallStarted {
            id: "call-1".into(),
            name: "read_file".into(),
        },
        SessionEvent::ApprovalRequested {
            id: "a-1".into(),
            command: "ls".into(),
            is_sandboxed: false,
            detail: crate::models::execution_approval_store::ApprovalDetail::exec("ls"),
        },
        SessionEvent::Cancelled,
        SessionEvent::TurnEnded,
        SessionEvent::FollowUp("next".into()),
    ] {
        let data = serde_json::to_string(&event).unwrap();
        let Ok(HostedFrame::Session(decoded)) = decode_frame("whatever", &data) else {
            panic!("{event:?} did not decode as a session event");
        };
        assert_eq!(
            serde_json::to_string(&decoded).unwrap(),
            data,
            "a {event:?} did not survive the wire"
        );
    }
}

#[test]
fn a_stream_error_frame_becomes_an_error_not_a_dropped_event() {
    let frame = decode_frame(
        "stream_error",
        r#"{"message":"failed to serialize a text event","code":"x"}"#,
    )
    .unwrap();
    assert!(
        matches!(&frame, HostedFrame::StreamError(m) if m == "failed to serialize a text event"),
        "{frame:?}"
    );
}

#[test]
fn an_undecodable_frame_is_reported_rather_than_skipped() {
    let err = decode_frame("text", "{not json").unwrap_err();
    assert!(err.starts_with("could not decode a text event"), "{err}");
}

/// A turn that ended releases the session, so the next one is accepted.
///
/// Deriving "busy" from the cancel flag looks right and is not: a turn
/// that ended normally never sets it, so the session would stay busy
/// forever after its first turn and refuse every one after it.
#[tokio::test]
async fn a_finished_turn_releases_the_session_for_the_next_one() {
    // Nothing is listening on this port, so the turn fails at the POST —
    // which is the point: even the failing path has to release.
    let mut session = HostedSession::new("http://127.0.0.1:1", "c-1");
    assert!(!session.is_turn_active(), "a fresh session is idle");

    let turn = session
        .begin_turn(&TurnInput::text("hello"), |_| {})
        .expect("the first turn starts");
    assert!(
        session.is_turn_active(),
        "the turn is running once handed out"
    );
    turn.await;

    assert!(!session.is_turn_active(), "a finished turn releases");
    assert!(
        session
            .begin_turn(&TurnInput::text("again"), |_| {})
            .is_ok(),
        "the next turn must not be refused by the last one"
    );
}

/// Every turn is a well-formed `TurnStarted` … `TurnEnded` pair, including
/// one that never reached the server: an owner that never sees `TurnEnded`
/// never finalizes, and leaves the user's message dangling with no reply.
#[tokio::test]
async fn a_turn_the_server_never_answered_still_starts_and_ends() {
    let mut session = HostedSession::new("http://127.0.0.1:1", "c-1");
    let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let sink = seen.clone();
    session
        .begin_turn(&TurnInput::text("hello"), move |event| {
            sink.borrow_mut().push(event_name_of(&event))
        })
        .expect("the turn starts")
        .await;

    let seen = seen.borrow();
    assert_eq!(seen.first().copied(), Some("turn_started"), "{seen:?}");
    assert_eq!(seen.last().copied(), Some("turn_ended"), "{seen:?}");
    assert!(
        seen.contains(&"error"),
        "the failure must be said: {seen:?}"
    );
}

fn approval() -> ApprovalRequest {
    ApprovalRequest {
        kind: chatty_fabric::ApprovalKind::Exec,
        command_or_path: "cargo test".into(),
        diff_stat: None,
        asker: None,
    }
}

fn question() -> AskRequest {
    AskRequest {
        questions: vec![chatty_fabric::Question {
            id: "q1".into(),
            question: "Which database?".into(),
            options: vec!["SQLite".into()],
        }],
        asker: None,
        origin: None,
    }
}

#[test]
fn every_server_frame_kind_decodes_to_its_variant() {
    use serde_json::json;
    let cases = [
        (
            "turn_attached",
            json!({"started_at_ms": 1700000000000u64, "dropped": 3}),
            HostedFrame::Attached {
                started_at_ms: 1700000000000,
                dropped: 3,
            },
        ),
        (
            "broker_approval",
            json!({"id": "approval-1", "nonce": "n1", "request": approval()}),
            HostedFrame::BrokerInput {
                id: "approval-1".into(),
                nonce: "n1".into(),
                request: BrokerRequest::Approval(approval()),
            },
        ),
        (
            "broker_question",
            json!({"id": "question-1", "nonce": "n2", "request": question()}),
            HostedFrame::BrokerInput {
                id: "question-1".into(),
                nonce: "n2".into(),
                request: BrokerRequest::Question(question()),
            },
        ),
        (
            "broker_input_settled",
            json!({"id": "approval-1", "outcome": "withdrawn"}),
            HostedFrame::BrokerInputSettled {
                id: "approval-1".into(),
                outcome: InputOutcome::Withdrawn,
            },
        ),
        // A newer server's outcome still settles the input (AGE-2157).
        (
            "broker_input_settled",
            json!({"id": "approval-1", "outcome": "expired"}),
            HostedFrame::BrokerInputSettled {
                id: "approval-1".into(),
                outcome: InputOutcome::Unknown,
            },
        ),
        (
            "connector_needs_sign_in",
            json!({"connector": "github"}),
            HostedFrame::ConnectorNeedsSignIn {
                connector: "github".into(),
            },
        ),
    ];
    for (name, data, expected) in cases {
        let decoded = decode_frame(name, &data.to_string()).unwrap();
        assert_eq!(format!("{decoded:?}"), format!("{expected:?}"), "{name}");
    }
}

#[test]
fn error_code_reads_only_a_short_identifier() {
    assert_eq!(
        error_code(r#"{"error":"held_elsewhere","message":"Running on Work laptop"}"#).as_deref(),
        Some("held_elsewhere")
    );
    assert_eq!(error_code("<html>oops</html>"), None);
    assert_eq!(error_code(r#"{"error":"the user wrote: hello"}"#), None);
    assert_eq!(error_code(r#"{"message":"no code"}"#), None);
}

/// The nonce authorizes an answer: a frame or pending input logged with
/// `{:?}` (the default frame sink does) must not carry it.
#[test]
fn debug_output_never_shows_an_input_nonce() {
    use serde_json::json;
    let nonce = "nonce-5f1c0a77";
    let data = json!({"id": "approval-1", "nonce": nonce, "request": approval()});
    let frame = decode_frame("broker_approval", &data.to_string()).unwrap();
    let HostedFrame::BrokerInput { nonce: kept, .. } = &frame else {
        panic!("a broker input: {frame:?}");
    };
    assert_eq!(kept, nonce, "the nonce is still there to answer with");
    let shown = format!("{frame:?}");
    assert!(!shown.contains(nonce), "{shown}");
    assert!(shown.contains("approval-1"), "{shown}");

    let input = PendingInput {
        id: "approval-1".into(),
        nonce: nonce.into(),
        request: BrokerRequest::Approval(approval()),
    };
    let shown = format!("{input:?}");
    assert!(!shown.contains(nonce), "{shown}");
}

#[test]
fn an_unknown_frame_is_skipped_and_the_turn_still_ends() {
    let frame = decode_frame("from_the_future", r#"{"anything":1}"#).unwrap();
    assert!(matches!(&frame, HostedFrame::Unknown(n) if n == "from_the_future"));
}

#[tokio::test]
async fn non_session_frames_reach_the_sink_and_never_end_the_turn() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 4096];
        let _ = stream.read(&mut buf);
        let body = format!(
            "event: from_the_future\ndata: {{\"x\":1}}\n\nevent: connector_needs_sign_in\ndata: {{\"connector\":\"github\"}}\n\n{}",
            sse_session(&SessionEvent::TurnEnded)
        );
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        );
    });
    let mut session = HostedSession::new(format!("http://{addr}"), "c-1");
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = seen.clone();
    session.set_frame_sink(Arc::new(move |frame| sink.lock().unwrap().push(frame)));
    let events = run_turn(&mut session).await;
    server.join().unwrap();

    let seen = seen.lock().unwrap();
    assert!(
        matches!(seen.as_slice(), [HostedFrame::ConnectorNeedsSignIn { connector }] if connector == "github"),
        "{seen:?}"
    );
    assert!(matches!(events.first(), Some(SessionEvent::TurnStarted)));
    assert!(matches!(events.last(), Some(SessionEvent::TurnEnded)));
    assert!(
        !events.iter().any(|e| matches!(e, SessionEvent::Error(_))),
        "{events:?}"
    );
}

fn event_name_of(event: &SessionEvent) -> &'static str {
    match event {
        SessionEvent::TurnStarted => "turn_started",
        SessionEvent::TurnEnded => "turn_ended",
        SessionEvent::Error(_) => "error",
        _ => "other",
    }
}

#[test]
fn base_urls_normalize_so_routes_never_double_up_slashes() {
    let session = HostedSession::new("http://localhost:8081/", "c-1");
    assert_eq!(session.server_url(), "http://localhost:8081");
}

#[test]
fn a_follow_up_is_sent_back_as_a_protocol_turn_not_a_human_one() {
    // A `human` turn resets the server's todo protocol and recovery
    // budget; echoing a FollowUp as one would uncap the budget.
    assert_eq!(
        wire_turn_kind(&TurnKind::ProtocolFollowUp),
        "protocol_follow_up"
    );
    assert_eq!(wire_turn_kind(&TurnKind::Human), "human");
    assert_eq!(wire_turn_kind(&TurnKind::Regenerate), "regenerate");
}

/// A triggered turn crosses as `triggered`, with its source, event type and
/// trust beside it, and reads back as the same kind (ADR-0026). The other
/// kinds' bodies stay `{text, kind}`.
#[test]
fn a_triggered_turn_round_trips_the_hosted_wire() {
    let kind = TurnKind::Triggered {
        source: "github".to_string(),
        event_type: "issue_comment.created".to_string(),
        trust: crate::session::Trust::VerifiedExternal,
    };
    assert_eq!(wire_turn_kind(&kind), "triggered");

    let body = turn_body("do it", &kind);
    assert_eq!(
        body,
        serde_json::json!({
            "text": "do it",
            "kind": "triggered",
            "source": "github",
            "event_type": "issue_comment.created",
            "trust": "verified_external",
        })
    );
    let back: TurnKind = serde_json::from_value(body).expect("the body reads back as a kind");
    assert_eq!(back, kind);

    for kind in [
        TurnKind::Human,
        TurnKind::ProtocolFollowUp,
        TurnKind::Regenerate,
    ] {
        let body = turn_body("hi", &kind);
        assert_eq!(
            body,
            serde_json::json!({ "text": "hi", "kind": wire_turn_kind(&kind) })
        );
        assert_eq!(serde_json::from_value::<TurnKind>(body).unwrap(), kind);
    }
}

fn token_pair(token: &str, refresh_token: &str) -> hive_client::TokenPair {
    hive_client::TokenPair {
        token: token.to_string(),
        refresh_token: refresh_token.to_string(),
        expires_at: chrono::Utc::now() + chrono::TimeDelta::hours(1),
    }
}

/// Run one turn against `session` and collect what it emitted.
async fn run_turn(session: &mut HostedSession) -> Vec<SessionEvent> {
    let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let sink = seen.clone();
    session
        .begin_turn(&TurnInput::text("hello"), move |event| {
            sink.borrow_mut().push(event)
        })
        .expect("the turn starts")
        .await;
    seen.take()
}

/// AGE-835: a chatty-server answers every `/api` route with 401 unless
/// the request carries the Hive sign-in's bearer. The turn sends it, and
/// when the server rejects a stale one, the turn refreshes once through
/// the registry and is sent again — the user never sees the 401.
#[tokio::test]
async fn a_hosted_turn_sends_the_hive_bearer_and_retries_once_after_a_refresh() {
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let turns = "/api/conversations/c-1/turns";
    Mock::given(method("POST"))
        .and(path(turns))
        .and(header("authorization", "Bearer stale"))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&server)
        .await;
    let text = serde_json::to_string(&SessionEvent::Text("hosted hello".into())).unwrap();
    Mock::given(method("POST"))
        .and(path(turns))
        .and(header("authorization", "Bearer fresh"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(format!(
                    "event: text\ndata: {text}\n\n{}",
                    sse_session(&SessionEvent::TurnEnded)
                )),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/auth/refresh"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "token": "fresh",
            "refresh_token": "r-2",
            "expires_at": (chrono::Utc::now() + chrono::TimeDelta::hours(1)).to_rfc3339(),
        })))
        .expect(1)
        .mount(&server)
        .await;

    let hive = Arc::new(HiveSession::new(
        server.uri(),
        Some(token_pair("stale", "r-1")),
    ));
    let mut session = HostedSession::new(server.uri(), "c-1").with_auth(Some(hive));
    let events = run_turn(&mut session).await;

    assert!(
        events
            .iter()
            .any(|e| matches!(e, SessionEvent::Text(t) if t == "hosted hello")),
        "the authenticated turn's text must arrive: {events:?}"
    );
    assert!(
        !events.iter().any(|e| matches!(e, SessionEvent::Error(_))),
        "no error after the refresh: {events:?}"
    );
}

/// HX-15: a turn that is only an image is no longer refused. The image is
/// uploaded to the conversation first, then the turn is sent.
#[tokio::test]
async fn a_hosted_turn_with_an_uploaded_image_is_accepted() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/files"))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
            "id": "f-1", "name": "pic.png", "media_type": "image/png",
            "head": {"id": "v-1", "size": 3}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let text = serde_json::to_string(&SessionEvent::Text("I see it".into())).unwrap();
    Mock::given(method("POST"))
        .and(path("/api/conversations/c-1/turns"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(format!(
                    "event: text\ndata: {text}\n\n{}",
                    sse_session(&SessionEvent::TurnEnded)
                )),
        )
        .expect(1)
        .mount(&server)
        .await;
    let work = tempfile::tempdir().unwrap();
    let png = work.path().join("pic.png");
    std::fs::write(&png, [1u8, 2, 3]).unwrap();

    let mut session = HostedSession::new(server.uri(), "c-1");
    session.set_files_dir(Some(work.path().join("cache")));
    let mut input = TurnInput::text("");
    input.attachments = vec![png.clone()];
    let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let sink = seen.clone();
    session
        .begin_turn(&input, move |event| sink.borrow_mut().push(event))
        .expect("an uploaded image is a turn")
        .await;
    let events = seen.take();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, SessionEvent::Text(t) if t == "I see it")),
        "{events:?}"
    );
    assert!(!events.iter().any(|e| matches!(e, SessionEvent::Error(_))));

    // Neither text nor attachment is still refused, and attachments with
    // nowhere to keep the upload map are refused rather than dropped.
    assert!(session.begin_turn(&TurnInput::text(""), |_| {}).is_err());
    let mut bare = HostedSession::new(server.uri(), "c-1");
    assert!(bare.begin_turn(&input, |_| {}).is_err());
}

/// Signed out, the server's 401 is reported as "sign in to Hive" with
/// the `Auth` kind, not as an unreachable or broken server.
#[tokio::test]
async fn a_401_from_the_server_tells_the_user_to_sign_in_to_hive() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/conversations/c-1/turns"))
        .respond_with(ResponseTemplate::new(401).set_body_string(r#"{"error":"unauthorized"}"#))
        .mount(&server)
        .await;

    let mut session = HostedSession::new(server.uri(), "c-1");
    let events = run_turn(&mut session).await;
    let error = events
        .iter()
        .find_map(|e| match e {
            SessionEvent::Error(error) => Some(error),
            _ => None,
        })
        .expect("a refused turn reports an error");
    assert_eq!(error.kind, StreamErrorKind::Auth);
    assert_eq!(error.message, SIGN_IN_TO_HIVE);
}

/// The bearer and the history never go over plain http to a host off
/// this machine's network.
#[tokio::test]
async fn a_plain_http_server_off_the_local_network_is_never_sent_the_bearer() {
    let hive = Arc::new(HiveSession::new(
        "http://127.0.0.1:1",
        Some(token_pair("secret", "r-1")),
    ));
    let mut session = HostedSession::new("http://93.184.216.34", "c-1").with_auth(Some(hive));
    let events = run_turn(&mut session).await;
    let error = events
        .iter()
        .find_map(|e| match e {
            SessionEvent::Error(error) => Some(error),
            _ => None,
        })
        .expect("the turn is refused");
    assert!(error.message.contains("plain http://"), "{}", error.message);
}

// ── attach (HX-10) and inputs (HX-11) ───────────────────────────────────

use wiremock::matchers::{body_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const EVENTS: &str = "/api/conversations/c-1/turn/events";

fn sse_session(event: &SessionEvent) -> String {
    format!(
        "event: session\ndata: {}\n\n",
        serde_json::to_string(event).unwrap()
    )
}

fn sse_attached(dropped: u64) -> String {
    format!("event: turn_attached\ndata: {{\"started_at_ms\":1,\"dropped\":{dropped}}}\n\n")
}

fn sse(parts: &[String]) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(parts.concat(), "text/event-stream")
}

fn fast() -> AttachTiming {
    AttachTiming {
        idle: std::time::Duration::from_millis(500),
        backoff: std::time::Duration::from_millis(1),
        retries: 3,
    }
}

async fn attach_once(
    server: &MockServer,
    accept_gap: bool,
) -> (AttachOutcome, Vec<SessionEvent>, HostedSession) {
    let mut session = HostedSession::new(server.uri(), "c-1");
    let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let sink = seen.clone();
    let outcome = session
        .attach_with_timing(
            Arc::new(AtomicBool::new(false)),
            accept_gap,
            fast(),
            move |e| sink.borrow_mut().push(e),
        )
        .expect("attach starts")
        .await;
    let events = seen.take();
    (outcome, events, session)
}

fn names(events: &[SessionEvent]) -> Vec<String> {
    events
        .iter()
        .map(|event| match event {
            SessionEvent::Text(t) => format!("text:{t}"),
            SessionEvent::ToolCallStarted { id, .. } => format!("tool:{id}"),
            SessionEvent::ToolCallResult { id, .. } => format!("result:{id}"),
            SessionEvent::TurnStarted => "start".into(),
            SessionEvent::TurnEnded => "end".into(),
            SessionEvent::Error(_) => "error".into(),
            other => format!("{other:?}"),
        })
        .collect()
}

fn tool(id: &str) -> SessionEvent {
    SessionEvent::ToolCallStarted {
        id: id.into(),
        name: "read_file".into(),
    }
}

#[tokio::test]
async fn a_turn_for_a_conversation_another_device_holds_shows_the_servers_message() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/conversations/c-1/turns"))
        .respond_with(ResponseTemplate::new(409).set_body_json(serde_json::json!({
            "error": "held_elsewhere",
            "message": "This conversation is running on Work laptop. Continue it here first."
        })))
        .mount(&server)
        .await;
    let mut session = HostedSession::new(server.uri(), "c-1");
    let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let sink = seen.clone();
    session
        .begin_turn(&TurnInput::text("hello"), move |e| {
            sink.borrow_mut().push(e)
        })
        .expect("the turn starts")
        .await;
    let errors: Vec<String> = seen
        .borrow()
        .iter()
        .filter_map(|event| match event {
            SessionEvent::Error(error) => Some(error.to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(
        errors,
        ["This conversation is running on Work laptop. Continue it here first."]
    );
}

#[tokio::test]
async fn attach_replays_the_turn_as_one_started_ended_pair() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(EVENTS))
        .respond_with(sse(&[
            sse_attached(0),
            sse_session(&SessionEvent::TurnStarted),
            sse_session(&SessionEvent::Text("Hello".into())),
            sse_session(&tool("t1")),
            sse_session(&SessionEvent::TurnEnded),
        ]))
        .mount(&server)
        .await;
    let (outcome, events, session) = attach_once(&server, false).await;
    assert_eq!(outcome, AttachOutcome::Ended);
    assert_eq!(names(&events), ["start", "text:Hello", "tool:t1", "end"]);
    assert!(!session.is_turn_active(), "the attach released the session");
}

/// A connection that drops mid-turn is re-opened, and what the server
/// replays that was already shown is skipped: text by characters (the
/// server compacts deltas, so the split differs), everything else by count.
#[tokio::test]
async fn a_dropped_connection_reattaches_without_repeating_what_was_shown() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(EVENTS))
        .respond_with(sse(&[
            sse_attached(0),
            sse_session(&SessionEvent::TurnStarted),
            sse_session(&SessionEvent::Text("Hel".into())),
        ]))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(EVENTS))
        .respond_with(sse(&[
            sse_attached(0),
            sse_session(&SessionEvent::TurnStarted),
            sse_session(&SessionEvent::Text("Hello".into())),
            sse_session(&tool("t1")),
            sse_session(&SessionEvent::Text(", world".into())),
            sse_session(&SessionEvent::TurnEnded),
        ]))
        .mount(&server)
        .await;
    let (outcome, events, _) = attach_once(&server, false).await;
    assert_eq!(outcome, AttachOutcome::Ended);
    assert_eq!(
        names(&events),
        [
            "start",
            "text:Hel",
            "text:lo",
            "tool:t1",
            "text:, world",
            "end"
        ]
    );
}

#[tokio::test]
async fn a_second_attach_replaying_everything_shows_each_event_once() {
    let server = MockServer::start().await;
    let first = [
        sse_attached(0),
        sse_session(&tool("t1")),
        sse_session(&SessionEvent::Text("a".into())),
    ];
    Mock::given(method("GET"))
        .and(path(EVENTS))
        .respond_with(sse(&first))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(EVENTS))
        .respond_with(sse(&[
            sse_attached(0),
            sse_session(&tool("t1")),
            sse_session(&SessionEvent::Text("a".into())),
            sse_session(&SessionEvent::ToolCallResult {
                id: "t1".into(),
                result: "ok".into(),
            }),
            sse_session(&SessionEvent::TurnEnded),
        ]))
        .mount(&server)
        .await;
    let (_, events, _) = attach_once(&server, false).await;
    assert_eq!(
        names(&events),
        ["start", "tool:t1", "text:a", "result:t1", "end"]
    );
}

/// `dropped > 0`: the replay is missing the turn's start, so it is not
/// trusted — the owner is told to fetch the detail, and only a pair
/// (nothing from the replay) reaches it.
#[tokio::test]
async fn a_replay_with_dropped_frames_asks_for_the_detail_instead() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(EVENTS))
        .respond_with(sse(&[
            sse_attached(7),
            sse_session(&SessionEvent::Text("late".into())),
            sse_session(&SessionEvent::TurnEnded),
        ]))
        .mount(&server)
        .await;
    let (outcome, events, _) = attach_once(&server, false).await;
    assert_eq!(outcome, AttachOutcome::NeedsDetail);
    assert_eq!(names(&events), ["start", "end"]);

    // After the detail, the gap is accepted and the live frames follow.
    let (outcome, events, _) = attach_once(&server, true).await;
    assert_eq!(outcome, AttachOutcome::Ended);
    assert_eq!(names(&events), ["start", "text:late", "end"]);
}

#[tokio::test]
async fn attach_with_no_turn_running_or_too_many_viewers_still_ends_cleanly() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(EVENTS))
        .respond_with(ResponseTemplate::new(204))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(EVENTS))
        .respond_with(ResponseTemplate::new(429))
        .mount(&server)
        .await;
    let (outcome, events, _) = attach_once(&server, false).await;
    assert_eq!(outcome, AttachOutcome::NotRunning);
    assert_eq!(names(&events), ["start", "end"]);

    let (outcome, events, _) = attach_once(&server, false).await;
    assert_eq!(outcome, AttachOutcome::Busy);
    assert_eq!(names(&events), ["start", "error", "end"]);
}

#[tokio::test]
async fn a_connection_that_never_comes_back_ends_the_turn_with_an_error() {
    // Nothing listens here, so every reconnect fails.
    let mut session = HostedSession::new("http://127.0.0.1:1", "c-1");
    let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let sink = seen.clone();
    let outcome = session
        .attach_with_timing(Arc::new(AtomicBool::new(false)), false, fast(), move |e| {
            sink.borrow_mut().push(e)
        })
        .unwrap()
        .await;
    assert_eq!(outcome, AttachOutcome::Lost);
    assert_eq!(names(&seen.borrow()), ["start", "error", "end"]);
}

#[tokio::test]
async fn attach_is_refused_while_a_turn_is_running() {
    let mut session = HostedSession::new("http://127.0.0.1:1", "c-1");
    let _turn = session.begin_turn(&TurnInput::text("hi"), |_| {}).unwrap();
    assert!(
        session
            .attach(Arc::new(AtomicBool::new(false)), false, |_| {})
            .is_err()
    );
}

#[tokio::test]
async fn pending_inputs_decode_by_their_tag_and_an_answer_carries_its_nonce() {
    let server = MockServer::start().await;
    // Generated per run: the point is that the answer echoes the nonce it
    // was given, whatever it is.
    let n1 = uuid::Uuid::new_v4().to_string();
    let n2 = uuid::Uuid::new_v4().to_string();
    Mock::given(method("GET"))
        .and(path("/api/conversations/c-1/inputs"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {"id": "approval-1", "nonce": n1, "request": {"approval": approval()}},
            {"id": "question-2", "nonce": n2, "request": {"question": question()}},
        ])))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/conversations/c-1/inputs/approval-1"))
        .and(body_json(
            serde_json::json!({"nonce": n1, "approved": true}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/conversations/c-1/inputs/question-2"))
        .and(body_json(serde_json::json!({
            "nonce": n2,
            "answers": [{"id": "q1", "answer": "SQLite", "custom": false}]
        })))
        .respond_with(ResponseTemplate::new(409))
        .expect(1)
        .mount(&server)
        .await;

    let session = HostedSession::new(server.uri(), "c-1");
    let inputs = session.fetch_inputs().await.unwrap();
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[0].request, BrokerRequest::Approval(approval()));
    assert_eq!(inputs[1].nonce, n2);
    assert_eq!(inputs[1].request, BrokerRequest::Question(question()));

    assert_eq!(
        session
            .answer_input("approval-1", &n1, InputAnswer::Approval(true))
            .await,
        AnswerOutcome::Accepted
    );
    // 409: settled elsewhere — an outcome, not a failure.
    let answers = vec![ClarificationAnswer {
        id: "q1".into(),
        answer: "SQLite".into(),
        custom: false,
    }];
    assert_eq!(
        session
            .answer_input("question-2", &n2, InputAnswer::Answers(answers))
            .await,
        AnswerOutcome::Stale
    );
}

#[test]
fn the_connector_card_opens_hives_connector_settings_over_http_or_https_only() {
    assert_eq!(
        connector_settings_url("https://hive.example/").as_deref(),
        Some("https://hive.example/settings/connectors")
    );
    assert_eq!(
        connector_settings_url("http://localhost:8080").as_deref(),
        Some("http://localhost:8080/settings/connectors")
    );
    assert_eq!(connector_settings_url("file:///etc/passwd"), None);
    assert_eq!(connector_settings_url("javascript:alert(1)"), None);
    assert_eq!(connector_settings_url(""), None);
}

// ── a turn's stream is not cut off, and a short one is not a finished one ──

/// A local server that answers the turn's headers at once, then writes each
/// `(wait before, bytes)` step and closes. With `hold`, it keeps the
/// connection open after the last step instead of closing it.
fn script_server(
    steps: Vec<(std::time::Duration, String)>,
    hold: Option<std::time::Duration>,
) -> (String, std::thread::JoinHandle<()>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 8192];
        let _ = stream.read(&mut buf);
        let _ = stream.write_all(
            b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
        );
        for (wait, bytes) in steps {
            std::thread::sleep(wait);
            let _ = stream.write_all(bytes.as_bytes());
            let _ = stream.flush();
        }
        if let Some(hold) = hold {
            std::thread::sleep(hold);
        }
    });
    (url, handle)
}

fn ms(n: u64) -> std::time::Duration {
    std::time::Duration::from_millis(n)
}

fn text_frame(text: &str) -> String {
    sse_session(&SessionEvent::Text(text.into()))
}

fn error_count(events: &[SessionEvent]) -> usize {
    events
        .iter()
        .filter(|e| matches!(e, SessionEvent::Error(_)))
        .count()
}

#[tokio::test]
async fn a_turn_that_streams_longer_than_the_wait_for_an_answer_is_not_cut_off() {
    let steps = vec![
        (ms(0), text_frame("a")),
        (ms(300), text_frame("b")),
        (ms(300), text_frame("c")),
        (ms(300), sse_session(&SessionEvent::TurnEnded)),
    ];
    let (url, server) = script_server(steps, None);
    let mut session = HostedSession::new(url, "c-1");
    session.accept_wait = ms(200);
    let events = run_turn(&mut session).await;
    server.join().unwrap();

    assert_eq!(
        names(&events),
        ["start", "text:a", "text:b", "text:c", "end"],
        "{events:?}"
    );
}

#[tokio::test]
async fn a_server_that_never_answers_gives_one_transport_error_then_the_end() {
    use std::io::Read;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 8192];
        let _ = stream.read(&mut buf);
        std::thread::sleep(ms(1500));
    });
    let mut session = HostedSession::new(url, "c-1");
    session.accept_wait = ms(200);
    let events = run_turn(&mut session).await;
    drop(server);

    assert_eq!(names(&events), ["start", "error", "end"], "{events:?}");
    let Some(SessionEvent::Error(error)) = events.get(1) else {
        panic!("{events:?}");
    };
    assert_eq!(error.kind, StreamErrorKind::Transport);
    assert!(
        error.message.contains("did not answer in time"),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_stream_that_closes_before_the_turn_ended_says_the_connection_was_lost() {
    let (url, server) = script_server(vec![(ms(0), text_frame("half"))], None);
    let mut session = HostedSession::new(url, "c-1");
    let events = run_turn(&mut session).await;
    server.join().unwrap();

    assert_eq!(
        names(&events),
        ["start", "text:half", "error", "end"],
        "{events:?}"
    );
    let Some(SessionEvent::Error(error)) = events.get(2) else {
        panic!("{events:?}");
    };
    assert_eq!(error.kind, StreamErrorKind::Transport);
    assert_eq!(error.message, LOST_CONNECTION);
}

#[tokio::test]
async fn a_stream_that_sends_the_end_and_closes_shows_no_error() {
    let steps = vec![
        (ms(0), text_frame("whole")),
        (ms(0), sse_session(&SessionEvent::TurnEnded)),
    ];
    let (url, server) = script_server(steps, None);
    let mut session = HostedSession::new(url, "c-1");
    let events = run_turn(&mut session).await;
    server.join().unwrap();

    assert_eq!(names(&events), ["start", "text:whole", "end"], "{events:?}");
    assert_eq!(error_count(&events), 0);
}

#[tokio::test]
async fn a_turn_the_owner_cancelled_shows_no_lost_connection_error() {
    let steps = vec![(ms(0), text_frame("a")), (ms(200), text_frame("b"))];
    let (url, server) = script_server(steps, None);
    let mut session = HostedSession::new(url, "c-1");
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let sink = seen.clone();
    session
        .begin_turn_with_flag(&TurnInput::text("hello"), cancel, move |event| {
            if matches!(event, SessionEvent::Text(_)) {
                flag.store(true, Ordering::Relaxed);
            }
            sink.borrow_mut().push(event)
        })
        .expect("the turn starts")
        .await;
    server.join().unwrap();

    let events = seen.take();
    assert_eq!(error_count(&events), 0, "{events:?}");
    assert!(matches!(events.last(), Some(SessionEvent::TurnEnded)));
}

// ── the busy flag follows the future (AGE-3577) ─────────────────────────

type Later = std::rc::Rc<std::cell::RefCell<Vec<std::pin::Pin<Box<dyn Future<Output = ()>>>>>>;

#[tokio::test]
async fn a_dropped_unpolled_turn_releases_the_session() {
    let mut session = HostedSession::new("http://127.0.0.1:1", "c-1");
    let turn = session
        .begin_turn(&TurnInput::text("hello"), |_| {})
        .expect("the turn starts");
    assert!(session.is_turn_active());
    drop(turn);
    assert!(!session.is_turn_active());
    assert!(
        session
            .begin_turn(&TurnInput::text("again"), |_| {})
            .is_ok()
    );
}

#[tokio::test]
async fn a_dropped_half_run_turn_releases_and_a_live_one_refuses() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/conversations/c-1/turns"))
        .respond_with(ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(30)))
        .mount(&server)
        .await;
    let mut session = HostedSession::new(server.uri(), "c-1");
    let turn = session
        .begin_turn(&TurnInput::text("hello"), |_| {})
        .expect("the turn starts");
    let mut turn = Box::pin(turn);
    let polled = tokio::time::timeout(std::time::Duration::from_millis(100), &mut turn).await;
    assert!(polled.is_err(), "the server holds the turn open");
    assert!(
        session.is_turn_active(),
        "a live turn keeps the session busy"
    );
    let refused = session
        .begin_turn(&TurnInput::text("second"), |_| {})
        .err()
        .expect("refused while running");
    assert!(
        refused.to_string().contains("a turn is already running"),
        "{refused}"
    );
    drop(turn);
    assert!(!session.is_turn_active());
    assert!(
        session
            .begin_turn(&TurnInput::text("again"), |_| {})
            .is_ok()
    );
}

#[tokio::test]
async fn a_dropped_attach_releases_the_session() {
    let mut session = HostedSession::new("http://127.0.0.1:1", "c-1");
    let attach = session
        .attach(Arc::new(AtomicBool::new(false)), false, |_| {})
        .expect("attach starts");
    assert!(session.is_turn_active());
    drop(attach);
    assert!(!session.is_turn_active());
    assert!(
        session
            .attach(Arc::new(AtomicBool::new(false)), false, |_| {})
            .is_ok()
    );
}

/// The owner starts the next turn from inside `TurnEnded`; the finished
/// future's drop must not clear the flag the new turn set.
#[tokio::test]
async fn a_turn_started_from_turn_ended_keeps_the_session_busy() {
    let session = std::rc::Rc::new(std::cell::RefCell::new(HostedSession::new(
        "http://127.0.0.1:1",
        "c-1",
    )));
    let later: Later = Default::default();
    let (s, l) = (session.clone(), later.clone());
    let first = session
        .borrow_mut()
        .begin_turn(&TurnInput::text("one"), move |event| {
            if matches!(event, SessionEvent::TurnEnded) {
                let next = s
                    .borrow_mut()
                    .begin_turn(&TurnInput::text("two"), |_| {})
                    .expect("the next turn starts from TurnEnded");
                l.borrow_mut().push(Box::pin(next));
            }
        })
        .expect("the first turn starts");
    first.await;
    assert_eq!(later.borrow().len(), 1);
    assert!(
        session.borrow().is_turn_active(),
        "the second turn is alive"
    );
    later.borrow_mut().clear();
    assert!(!session.borrow().is_turn_active());
}

#[tokio::test]
async fn an_attach_started_from_turn_ended_keeps_the_session_busy() {
    let session = std::rc::Rc::new(std::cell::RefCell::new(HostedSession::new(
        "http://127.0.0.1:1",
        "c-1",
    )));
    let later: Later = Default::default();
    let (s, l) = (session.clone(), later.clone());
    let first = session
        .borrow_mut()
        .attach_with_timing(
            Arc::new(AtomicBool::new(false)),
            false,
            fast(),
            move |event| {
                if matches!(event, SessionEvent::TurnEnded) {
                    let next = s
                        .borrow_mut()
                        .begin_turn(&TurnInput::text("two"), |_| {})
                        .expect("the next turn starts from TurnEnded");
                    l.borrow_mut().push(Box::pin(next));
                }
            },
        )
        .expect("attach starts");
    first.await;
    assert_eq!(later.borrow().len(), 1);
    assert!(session.borrow().is_turn_active());
    later.borrow_mut().clear();
    assert!(!session.borrow().is_turn_active());
}

// ── an echoed follow-up, and a stop on a silent stream ──────────────────

async fn run_follow_up(session: &mut HostedSession) -> Vec<SessionEvent> {
    let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let sink = seen.clone();
    let input = TurnInput {
        kind: TurnKind::ProtocolFollowUp,
        ..TurnInput::text("Agent protocol follow-up: continue.")
    };
    session
        .begin_turn(&input, move |event| sink.borrow_mut().push(event))
        .expect("the turn starts")
        .await;
    seen.take()
}

#[tokio::test]
async fn an_echoed_follow_up_answered_with_an_empty_stream_shows_no_error() {
    let (url, server) = script_server(vec![], None);
    let mut session = HostedSession::new(url, "c-1");
    let events = run_follow_up(&mut session).await;
    server.join().unwrap();

    assert_eq!(names(&events), ["start", "end"], "{events:?}");
    assert_eq!(error_count(&events), 0);
}

#[tokio::test]
async fn a_follow_up_that_delivered_a_frame_and_closed_still_says_the_connection_was_lost() {
    let (url, server) = script_server(vec![(ms(0), text_frame("half"))], None);
    let mut session = HostedSession::new(url, "c-1");
    let events = run_follow_up(&mut session).await;
    server.join().unwrap();

    let Some(SessionEvent::Error(error)) = events.get(2) else {
        panic!("{events:?}");
    };
    assert_eq!(error.message, LOST_CONNECTION);
}

#[tokio::test]
async fn a_turn_the_owner_cancelled_on_a_silent_stream_ends_at_once() {
    let (url, _server) = script_server(vec![(ms(0), text_frame("a"))], Some(ms(8000)));
    let mut session = HostedSession::new(url, "c-1");
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let sink = seen.clone();
    let turn = session
        .begin_turn_with_flag(&TurnInput::text("hello"), cancel, move |event| {
            sink.borrow_mut().push(event)
        })
        .expect("the turn starts");
    // The stop comes while the stream is silent: nothing arrives to wake
    // the loop but its own poll.
    let stop = async {
        tokio::time::sleep(ms(300)).await;
        flag.store(true, Ordering::Relaxed);
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(turn, stop)
    })
    .await
    .expect("the turn ends without the connection closing");

    let events = seen.take();
    assert_eq!(error_count(&events), 0, "{events:?}");
    assert!(matches!(events.last(), Some(SessionEvent::TurnEnded)));
}
