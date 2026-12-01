//! Steering a running turn (AGE-2329), end to end: a session on the fake
//! model, a mailbox the way an owner holds one, and messages that arrive
//! while the turn works.
//!
//! The model is scripted; a message "arrives" from the owner's event
//! handler at a chosen point of the turn (when a tool call starts, when the
//! last model call is answering), which is where a user's keypress lands
//! in a frontend, or from a timer while a slow model call is in flight.

use std::cell::RefCell;
use std::rc::Rc;

use super::*;
use crate::agent_spec::AgentSpec;
use crate::services::StreamSurface;
use crate::services::steer::STEER_SKIP_NOTE;
use crate::settings::models::models_store::ModelConfig;
use crate::settings::models::providers_store::{ProviderConfig, ProviderType};
use crate::testing::fake_model::{FakeDaemon, RecordedRequest, Reply, Script};

const MODEL: &str = "age-2329-model";
const RUNNING: bool = true;

/// A session on the fake model with the `calculate` tool, delivering
/// messages mid-turn unless `mid_turn_messages` is off.
async fn session_on(
    daemon: &FakeDaemon,
    mid_turn_messages: bool,
) -> (AgentSession, tempfile::TempDir) {
    let _ = crate::init_repositories();
    let workspace = tempfile::tempdir().expect("a workspace");
    let settings = ExecutionSettingsModel {
        workspace_dir: Some(workspace.path().to_string_lossy().into_owned()),
        fetch_enabled: false,
        mid_turn_messages,
        ..ExecutionSettingsModel::default()
    };
    let model = ModelConfig::new(
        MODEL.to_string(),
        MODEL.to_string(),
        ProviderType::OpenRouter,
        MODEL.to_string(),
    );
    let provider = ProviderConfig::new("Fake".to_string(), ProviderType::OpenRouter)
        .with_api_key("test-key".to_string())
        .with_base_url(daemon.base_url());
    let built = AgentBuildContext::from_spec(
        &AgentSpec::named("data-analyst"),
        crate::factories::agent_factory::AgentServices {
            exec_settings: Some(settings.clone()),
            ..Default::default()
        },
    )
    .expect("the spec builds");
    let mut session = AgentSession::new(AgentSessionConfig {
        execution_settings: settings,
        surface: StreamSurface::Desktop,
        loop_guard: false,
    });
    session
        .create_conversation(
            "age-2329".to_string(),
            "Steered task".to_string(),
            &model,
            &provider,
            built.context,
        )
        .await
        .expect("the conversation builds");
    (session, workspace)
}

pub(super) type Shared = Rc<RefCell<Mailbox<String>>>;

/// The user sends `text` to the running turn, as the frontends do on Enter.
pub(super) fn send(mailbox: &Shared, text: &str) -> QueuedId {
    match mailbox.borrow_mut().arrive(
        Arrival::Steer {
            message: text.to_string(),
            text: text.to_string(),
        },
        RUNNING,
    ) {
        Decision::Queued { id, .. } => id,
        other => panic!("expected the message to wait, got {other:?}"),
    }
}

/// Run one turn of `text` with the mailbox's inbox. `on_event` sees each
/// event first (it is where the "user" acts). The owner's part follows:
/// apply, take what landed, finish, and ask the mailbox what runs next.
async fn run_turn(
    session: &mut AgentSession,
    mailbox: &Shared,
    text: &str,
    on_event: impl FnMut(&SessionEvent, &Shared) + 'static,
) -> (Vec<SessionEvent>, Option<Queued<String>>) {
    run_turn_with(session, mailbox, TurnInput::text(text), on_event).await
}

pub(super) async fn run_turn_with(
    session: &mut AgentSession,
    mailbox: &Shared,
    mut input: TurnInput,
    mut on_event: impl FnMut(&SessionEvent, &Shared) + 'static,
) -> (Vec<SessionEvent>, Option<Queued<String>>) {
    let events: Rc<RefCell<Vec<SessionEvent>>> = Rc::default();
    let sink = events.clone();
    let owner = mailbox.clone();
    input.steer = Some(mailbox.borrow().steer_inbox());
    session
        .begin_turn(input, move |event| {
            on_event(&event, &owner);
            if matches!(event, SessionEvent::SteerDelivered(_)) {
                assert_eq!(owner.borrow_mut().take_landed().len(), 1);
            }
            sink.borrow_mut().push(event);
        })
        .expect("the turn starts")
        .await;
    let events = Rc::try_unwrap(events).unwrap().into_inner();
    for event in &events {
        session.apply(event);
    }
    session.finish_turn(None, vec![]).expect("a turn to finish");
    let next = mailbox.borrow_mut().turn_ended(TurnEnd::Completed);
    (events, next)
}

/// A request's `messages`, without the system prompt.
pub(super) fn messages(request: &RecordedRequest) -> Vec<serde_json::Value> {
    request.json()["messages"]
        .as_array()
        .expect("the request carries messages")
        .iter()
        .filter(|m| m["role"] != "system")
        .cloned()
        .collect()
}

pub(super) fn content_text(message: &serde_json::Value) -> String {
    match &message["content"] {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

/// `(role, text)` of each message, the tool messages' text being their
/// result.
pub(super) fn shape(request: &RecordedRequest) -> Vec<(String, String)> {
    messages(request)
        .iter()
        .map(|m| {
            (
                m["role"].as_str().unwrap_or("").to_string(),
                content_text(m),
            )
        })
        .collect()
}

/// Every tool call is answered by the tool messages straight after it, and
/// every tool message answers such a call.
pub(super) fn assert_calls_paired(messages: &[serde_json::Value]) {
    let dump = || serde_json::to_string_pretty(messages).unwrap();
    let mut open: Vec<String> = Vec::new();
    for message in messages {
        if message["role"] == "tool" {
            let id = message["tool_call_id"].as_str().unwrap().to_string();
            let at = open.iter().position(|p| *p == id);
            assert!(at.is_some(), "a result answers no open call: {}", dump());
            open.remove(at.unwrap());
            continue;
        }
        assert!(open.is_empty(), "calls left unanswered: {}", dump());
        open = message["tool_calls"]
            .as_array()
            .map(|calls| {
                calls
                    .iter()
                    .map(|c| c["id"].as_str().unwrap().to_string())
                    .collect()
            })
            .unwrap_or_default();
    }
    assert!(open.is_empty(), "calls left unanswered: {}", dump());
}

fn user_text(message: &Message) -> String {
    match message {
        Message::User { content } => extract_user_text(content),
        _ => String::new(),
    }
}

pub(super) fn position(events: &[SessionEvent], want: impl Fn(&SessionEvent) -> bool) -> usize {
    events
        .iter()
        .position(want)
        .unwrap_or_else(|| panic!("no such event in {events:#?}"))
}

/// A message sent while a tool call runs lands before the next model call:
/// the next request ends on it, the transcript's events put it after the
/// tool's result and before the answer that takes it in, and the history
/// keeps it in that order. It runs once: nothing is left for after the turn.
#[tokio::test]
async fn a_message_sent_during_a_tool_call_lands_before_the_next_model_call() {
    let daemon = FakeDaemon::scripted(Script::new().route(
        MODEL,
        [
            Reply::tool_call("calculate", serde_json::json!({"expression": "6 * 7"})),
            Reply::text("42, and I will report it in hex as you asked: 0x2a."),
        ],
    ));
    let (mut session, _workspace) = session_on(&daemon, true).await;
    let mailbox: Shared = Rc::default();

    let (events, next) = run_turn(&mut session, &mailbox, "What is 6 * 7?", |event, mb| {
        if matches!(event, SessionEvent::ToolCallStarted { .. }) {
            send(mb, "Give it in hex too.");
        }
    })
    .await;

    assert!(next.is_none(), "it already ran in the turn");
    assert!(mailbox.borrow().is_empty());

    let result = position(&events, |e| {
        matches!(e, SessionEvent::ToolCallResult { .. })
    });
    let steer = position(
        &events,
        |e| matches!(e, SessionEvent::SteerDelivered(t) if t == "Give it in hex too."),
    );
    let answer = position(
        &events,
        |e| matches!(e, SessionEvent::Text(t) if t.contains("0x2a")),
    );
    assert!(result < steer && steer < answer, "{events:#?}");

    let requests = daemon.requests();
    assert_eq!(requests.len(), 2, "one call per step, no extra turn");
    let sent = shape(&requests[1]);
    assert_eq!(
        sent.iter()
            .map(|(role, _)| role.as_str())
            .collect::<Vec<_>>(),
        ["user", "assistant", "tool", "user"],
        "{sent:?}"
    );
    assert_eq!(sent[3].1, "Give it in hex too.");
    assert!(sent[2].1.contains("42"), "{sent:?}");
    assert_calls_paired(&messages(&requests[1]));

    // The history the next turn is built from keeps it in order.
    let history = session.conversation().unwrap().messages();
    let texts: Vec<String> = history
        .iter()
        .filter(|m| matches!(m, Message::User { .. }))
        .map(user_text)
        .collect();
    assert!(
        texts.iter().any(|t| t == "Give it in hex too."),
        "{history:#?}"
    );
    let at = history
        .iter()
        .position(|m| matches!(m, Message::User { .. }) && user_text(m) == "Give it in hex too.")
        .unwrap();
    assert!(
        crate::services::is_tool_result_message(&history[at - 1]),
        "{history:#?}"
    );
    assert!(
        matches!(history.last(), Some(Message::Assistant(_))),
        "{history:#?}"
    );
}

/// A slow model call: the message arrives while the call that asks for the
/// tool is still streaming, and lands after that tool returns, before the
/// next call.
#[tokio::test]
async fn a_message_sent_during_a_slow_call_lands_after_its_tool() {
    let daemon = FakeDaemon::scripted(Script::new().route(
        MODEL,
        [
            Reply::Delay(400),
            Reply::tool_call("calculate", serde_json::json!({"expression": "1 + 1"})),
            Reply::text("Done, in French: deux."),
        ],
    ));
    let (mut session, _workspace) = session_on(&daemon, true).await;
    let mailbox: Shared = Rc::default();

    let user = {
        let mailbox = mailbox.clone();
        async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            send(&mailbox, "Answer in French.");
        }
    };
    let ((events, next), ()) = futures::join!(
        run_turn(&mut session, &mailbox, "What is 1 + 1?", |_, _| {}),
        user
    );

    assert!(next.is_none());
    assert!(
        events
            .iter()
            .any(|e| matches!(e, SessionEvent::SteerDelivered(t) if t == "Answer in French.")),
        "{events:#?}"
    );
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    let sent = shape(&requests[1]);
    assert_eq!(sent.last().unwrap().1, "Answer in French.", "{sent:?}");
    assert_eq!(sent[sent.len() - 2].0, "tool", "{sent:?}");
}

/// Calls of the batch that had not started when the message arrived are
/// skipped with a note, the one that started finishes, and every call still
/// has its result.
#[tokio::test]
async fn unstarted_calls_of_the_batch_are_skipped_and_marked() {
    let daemon = FakeDaemon::scripted(Script::new().route(
        MODEL,
        [
            Reply::ToolCalls(vec![
                (
                    "calculate".into(),
                    serde_json::json!({"expression": "1 + 1"}),
                ),
                (
                    "calculate".into(),
                    serde_json::json!({"expression": "2 + 2"}),
                ),
                (
                    "calculate".into(),
                    serde_json::json!({"expression": "3 + 3"}),
                ),
            ]),
            Reply::text("Stopped as you asked."),
        ],
    ));
    let (mut session, _workspace) = session_on(&daemon, true).await;
    let mailbox: Shared = Rc::default();

    let mut sent_once = false;
    let (events, next) = run_turn(&mut session, &mailbox, "Add these up.", move |event, mb| {
        if matches!(event, SessionEvent::ToolCallStarted { .. }) && !sent_once {
            sent_once = true;
            send(mb, "Stop after the first one.");
        }
    })
    .await;
    assert!(next.is_none());

    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    let second = messages(&requests[1]);
    assert_calls_paired(&second);
    let results: Vec<String> = second
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(content_text)
        .collect();
    assert_eq!(results.len(), 3, "{results:?}");
    assert!(
        results[0].contains('2'),
        "the started call ran: {results:?}"
    );
    assert!(
        results[1].contains(STEER_SKIP_NOTE) && results[2].contains(STEER_SKIP_NOTE),
        "the others were skipped: {results:?}"
    );
    assert_eq!(
        content_text(second.last().unwrap()),
        "Stop after the first one."
    );

    // The transcript marks them too.
    let skipped = events
        .iter()
        .filter(|e| {
            matches!(e, SessionEvent::ToolCallError { error, .. }
                | SessionEvent::ToolCallResult { result: error, .. } if error.contains(STEER_SKIP_NOTE))
        })
        .count();
    assert_eq!(skipped, 2, "{events:#?}");
}

/// A message that arrives while the last model call answers has no step to
/// land at: it is not dropped, it runs as the next turn, once.
#[tokio::test]
async fn a_message_sent_during_the_last_model_call_starts_the_next_turn() {
    let daemon = FakeDaemon::scripted(Script::new().route(
        MODEL,
        [Reply::text("All done."), Reply::text("Sure, here is more.")],
    ));
    let (mut session, _workspace) = session_on(&daemon, true).await;
    let mailbox: Shared = Rc::default();

    let (events, next) = run_turn(&mut session, &mailbox, "Finish up.", |event, mb| {
        if matches!(event, SessionEvent::Text(_)) && mb.borrow().is_empty() {
            send(mb, "One more thing.");
        }
    })
    .await;
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, SessionEvent::SteerDelivered(_))),
        "{events:#?}"
    );
    let next = next.expect("the message runs as the next turn");
    assert_eq!(next.message, "One more thing.");

    let (_, after) = run_turn(&mut session, &mailbox, &next.message, |_, _| {}).await;
    assert!(after.is_none());

    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    let sent = shape(&requests[1]);
    assert_eq!(
        sent.last().unwrap(),
        &("user".into(), "One more thing.".into())
    );
    let times = sent.iter().filter(|(_, t)| t == "One more thing.").count();
    assert_eq!(times, 1, "exactly once: {sent:?}");
}

/// A pending message withdrawn before the step it would land at does not
/// reach the model; the turn goes on as if it had never been sent.
#[tokio::test]
async fn a_withdrawn_message_never_lands() {
    let daemon = FakeDaemon::scripted(Script::new().route(
        MODEL,
        [
            Reply::tool_call("calculate", serde_json::json!({"expression": "1 + 1"})),
            Reply::text("2"),
        ],
    ));
    let (mut session, _workspace) = session_on(&daemon, true).await;
    let mailbox: Shared = Rc::default();

    let (events, next) = run_turn(&mut session, &mailbox, "What is 1 + 1?", |event, mb| {
        if matches!(event, SessionEvent::ToolCallStarted { .. }) {
            let id = send(mb, "Never mind.");
            assert_eq!(
                mb.borrow_mut().arrive(Arrival::Withdraw(id), RUNNING),
                Decision::Withdrawn(id)
            );
        }
    })
    .await;
    assert!(next.is_none());
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, SessionEvent::SteerDelivered(_)))
    );
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        !shape(&requests[1]).iter().any(|(_, t)| t == "Never mind."),
        "{:?}",
        shape(&requests[1])
    );
}

/// With mid-turn delivery off (the "after this turn only" setting), a
/// message waits for the turn to end and then runs, as before.
#[tokio::test]
async fn with_mid_turn_delivery_off_a_message_waits_for_the_turn() {
    let daemon = FakeDaemon::scripted(Script::new().route(
        MODEL,
        [
            Reply::tool_call("calculate", serde_json::json!({"expression": "1 + 1"})),
            Reply::text("2"),
            Reply::text("Hex: 0x2."),
        ],
    ));
    let (mut session, _workspace) = session_on(&daemon, false).await;
    let mailbox: Shared = Rc::default();

    let (events, next) = run_turn(&mut session, &mailbox, "What is 1 + 1?", |event, mb| {
        if matches!(event, SessionEvent::ToolCallStarted { .. }) {
            send(mb, "In hex.");
        }
    })
    .await;
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, SessionEvent::SteerDelivered(_)))
    );
    assert_eq!(next.expect("it runs after the turn").message, "In hex.");
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2, "nothing reached the running turn");
    assert!(!shape(&requests[1]).iter().any(|(_, t)| t == "In hex."));
}

/// The persisted history's shape: `user` for a user's text, `result` for a
/// tool-result message, `call` for a tool-call message, `text` for a reply.
fn persisted_shape(session: &AgentSession) -> Vec<&'static str> {
    session
        .conversation()
        .unwrap()
        .messages()
        .iter()
        .map(|m| match m {
            Message::User { .. } if crate::services::is_tool_result_message(m) => "result",
            Message::User { .. } => "user",
            Message::Assistant(_) if crate::services::is_tool_call_message(m) => "call",
            Message::Assistant(_) => "text",
            Message::System { .. } => "system",
        })
        .collect()
}

/// Sends `first` when the turn's first tool call starts and `second` when
/// its second does.
fn steer_at_each_call(
    first: &'static str,
    second: &'static str,
) -> impl FnMut(&SessionEvent, &Shared) {
    let mut calls = 0;
    move |event, mb| {
        if matches!(event, SessionEvent::ToolCallStarted { .. }) {
            calls += 1;
            match calls {
                1 => {
                    send(mb, first);
                }
                2 => {
                    send(mb, second);
                }
                _ => {}
            }
        }
    }
}

/// Two tool rounds with a message during each: both land, each after its
/// round, and the history keeps every round a tool round-trip of its own —
/// the first message is not merged into the tool-result message rig hands
/// back for the restarted run.
#[tokio::test]
async fn two_messages_in_one_turn_keep_every_round_trip_whole() {
    let daemon = FakeDaemon::scripted(Script::new().route(
        MODEL,
        [
            Reply::tool_call("calculate", serde_json::json!({"expression": "1 + 1"})),
            Reply::tool_call("calculate", serde_json::json!({"expression": "2 + 2"})),
            Reply::text("Both done, in hex: 0x2 and 0x4."),
        ],
    ));
    let (mut session, _workspace) = session_on(&daemon, true).await;
    let mailbox: Shared = Rc::default();

    let (events, next) = run_turn(
        &mut session,
        &mailbox,
        "Add up both.",
        steer_at_each_call("Also do 2 + 2.", "Answer in hex."),
    )
    .await;
    assert!(next.is_none());
    let delivered: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            SessionEvent::SteerDelivered(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(delivered, ["Also do 2 + 2.", "Answer in hex."]);

    let requests = daemon.requests();
    assert_eq!(requests.len(), 3);
    for request in &requests {
        assert_calls_paired(&messages(request));
    }
    assert_eq!(
        content_text(messages(&requests[2]).last().unwrap()),
        "Answer in hex."
    );

    assert_eq!(
        persisted_shape(&session),
        [
            "user", "call", "result", "user", "call", "result", "user", "text"
        ]
    );
    let history = session.conversation().unwrap().messages();
    let texts: Vec<String> = history
        .iter()
        .filter(|m| !crate::services::is_tool_result_message(m))
        .map(user_text)
        .filter(|t| !t.is_empty())
        .collect();
    assert_eq!(texts, ["Add up both.", "Also do 2 + 2.", "Answer in hex."]);

    // And the next turn's request is built from it in that shape.
    let _ = run_turn(&mut session, &mailbox, "Thanks.", |_, _| {}).await;
}

/// A steered run that ends on its spent budget (the wrap-up call asked for
/// a tool) persists the same shape: the message after its round's results.
#[tokio::test]
async fn a_steered_run_ended_by_its_budget_keeps_the_round_trips_whole() {
    let daemon = FakeDaemon::scripted(Script::new().route(
        MODEL,
        [
            Reply::tool_call("calculate", serde_json::json!({"expression": "1 + 1"})),
            Reply::tool_call("calculate", serde_json::json!({"expression": "2 + 2"})),
            Reply::tool_call("calculate", serde_json::json!({"expression": "3 + 3"})),
            Reply::text("unused"),
        ],
    ));
    let (mut session, _workspace) = session_on(&daemon, true).await;
    let mailbox: Shared = Rc::default();

    let mut input = TurnInput::text("Add them.");
    input.turn_budget = Some(TurnBudget::new(2));
    let mut sent = false;
    let (events, _) = run_turn_with(&mut session, &mailbox, input, move |event, mb| {
        if matches!(event, SessionEvent::ToolCallStarted { .. }) && !sent {
            sent = true;
            send(mb, "Also do 2 + 2.");
        }
    })
    .await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, SessionEvent::SteerDelivered(_))),
        "{events:#?}"
    );
    let shape = persisted_shape(&session);
    assert_eq!(
        shape[..6],
        ["user", "call", "result", "user", "call", "result"],
        "{shape:?}"
    );
    assert_eq!(shape.last(), Some(&"text"), "{shape:?}");
}
