//! Background shell commands (AGE-2363), end to end: a session on the fake
//! model with the real shell tool, a mailbox the way an owner holds one, and
//! the owner's part — reading the shell session's background events and
//! handing a finished task's note to the mailbox as an `Arrival::Notice`.

use std::rc::Rc;
use std::time::{Duration, Instant};

use super::steer_turn::{
    Shared, assert_calls_paired, content_text, messages, run_turn_with, send, shape,
};
use super::*;
use crate::agent_spec::AgentSpec;
use crate::services::StreamSurface;
use crate::services::shell_service::{BACKGROUND_NOTE_PREFIX, BackgroundEvent};
use crate::settings::models::execution_settings::ApprovalMode;
use crate::settings::models::models_store::ModelConfig;
use crate::settings::models::providers_store::{ProviderConfig, ProviderType};
use crate::testing::fake_model::{FakeDaemon, Reply, Script};

const MODEL: &str = "age-2363-model";
const RUNNING: bool = true;
const IDLE: bool = false;

/// A session on the fake model with the shell tools, commands approved.
async fn session_on(daemon: &FakeDaemon) -> (AgentSession, tempfile::TempDir) {
    let _ = crate::init_repositories();
    let workspace = tempfile::tempdir().expect("a workspace");
    let settings = ExecutionSettingsModel {
        enabled: true,
        approval_mode: ApprovalMode::AutoApproveAll,
        workspace_dir: Some(workspace.path().to_string_lossy().into_owned()),
        fetch_enabled: false,
        mid_turn_messages: true,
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
        &AgentSpec::named("background-tester"),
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
            "age-2363".to_string(),
            "Background task".to_string(),
            &model,
            &provider,
            built.context,
        )
        .await
        .expect("the conversation builds");
    (session, workspace)
}

/// The owner turns background tasks on, as an interactive frontend does.
fn enable_background(
    session: &AgentSession,
) -> tokio::sync::mpsc::UnboundedReceiver<BackgroundEvent> {
    session
        .conversation()
        .and_then(|c| c.shell_session())
        .expect("execution is on, so the conversation has a shell")
        .enable_background()
}

/// The next finished task's note.
async fn next_note(events: &mut tokio::sync::mpsc::UnboundedReceiver<BackgroundEvent>) -> String {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(20), events.recv())
            .await
            .expect("a background task ends in time")
            .expect("the channel stays open");
        if let BackgroundEvent::Finished { note, .. } = event {
            return note;
        }
    }
}

/// The owner hands a note to the mailbox.
fn arrive_note(mailbox: &Shared, note: &str, turn_active: bool) -> Decision<String> {
    mailbox.borrow_mut().arrive(
        Arrival::Notice {
            message: note.to_string(),
            text: note.to_string(),
        },
        turn_active,
    )
}

fn background(command: &str) -> Reply {
    Reply::tool_call(
        "shell_execute",
        serde_json::json!({"command": command, "background": true}),
    )
}

/// The result text of every tool message in `request`.
fn tool_results(request: &crate::testing::fake_model::RecordedRequest) -> Vec<String> {
    messages(request)
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(content_text)
        .collect()
}

/// How often `needle` appears in `request`'s messages.
fn count_in(request: &crate::testing::fake_model::RecordedRequest, needle: &str) -> usize {
    shape(request)
        .iter()
        .filter(|(_, text)| text.contains(needle))
        .count()
}

/// AC1: a background command returns a task id at once and the agent
/// carries on; the turn ends long before the command does.
#[tokio::test]
async fn a_background_command_returns_a_task_id_at_once() {
    let daemon = FakeDaemon::scripted(Script::new().route(
        MODEL,
        [
            background("sleep 30"),
            Reply::text("The tests run in the background; I'll report when they finish."),
        ],
    ));
    let (mut session, _workspace) = session_on(&daemon).await;
    let _events = enable_background(&session);
    let mailbox: Shared = Rc::default();

    let started = Instant::now();
    let (events, _) = run_turn_with(
        &mut session,
        &mailbox,
        TurnInput::text("Run the slow job."),
        |_, _| {},
    )
    .await;
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "the turn waited for the command: {:?}",
        started.elapsed()
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, SessionEvent::Text(t) if t.contains("background"))),
        "{events:#?}"
    );
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    let results = tool_results(&requests[1]);
    assert_eq!(results.len(), 1);
    assert!(
        results[0].contains("\"background_task\":\"bg-1\""),
        "{results:?}"
    );
    assert!(!results[0].contains("exit_code"), "{results:?}");

    let shell = session.conversation().unwrap().shell_session().unwrap();
    let tasks = shell.background_tasks();
    assert_eq!(tasks.len(), 1);
    assert_eq!(
        tasks[0].status,
        crate::services::shell_service::TaskStatus::Running
    );
    shell.shutdown().await;
}

/// Without an owner that takes the notes in (headless), the flag is
/// ignored and the result says so.
#[tokio::test]
async fn without_an_owner_the_command_runs_in_the_foreground() {
    let daemon = FakeDaemon::scripted(Script::new().route(
        MODEL,
        [background("echo foreground-ok"), Reply::text("Done.")],
    ));
    let (mut session, _workspace) = session_on(&daemon).await;
    let mailbox: Shared = Rc::default();
    let _ = run_turn_with(&mut session, &mailbox, TurnInput::text("Go."), |_, _| {}).await;
    let results = tool_results(&daemon.requests()[1]);
    assert!(results[0].contains("foreground-ok"), "{results:?}");
    assert!(
        results[0].contains("not available in this run"),
        "{results:?}"
    );
    assert!(results[0].contains("\"exit_code\":0"), "{results:?}");
}

/// AC2: a message sent while a background task runs lands at the next
/// step — right after the call that started it — not after the task.
#[tokio::test]
async fn a_message_sent_while_a_task_runs_lands_at_the_next_step() {
    let daemon = FakeDaemon::scripted(Script::new().route(
        MODEL,
        [
            background("sleep 30"),
            Reply::text("Sure, port 8080 it is."),
        ],
    ));
    let (mut session, _workspace) = session_on(&daemon).await;
    let _events = enable_background(&session);
    let mailbox: Shared = Rc::default();

    let started = Instant::now();
    let (events, next) = run_turn_with(
        &mut session,
        &mailbox,
        TurnInput::text("Start the dev server."),
        |event, mb| {
            if matches!(event, SessionEvent::ToolCallStarted { .. }) {
                send(mb, "Use port 8080.");
            }
        },
    )
    .await;
    assert!(started.elapsed() < Duration::from_secs(15));
    assert!(next.is_none());
    assert!(
        events
            .iter()
            .any(|e| matches!(e, SessionEvent::SteerDelivered(t) if t == "Use port 8080.")),
        "{events:#?}"
    );
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    let sent = shape(&requests[1]);
    assert_eq!(
        sent.last().unwrap(),
        &("user".into(), "Use port 8080.".into())
    );
    assert_calls_paired(&messages(&requests[1]));
    session
        .conversation()
        .unwrap()
        .shell_session()
        .unwrap()
        .shutdown()
        .await;
}

/// AC3: when the task ends while the turn runs, the next model request
/// carries its completion note — after the round's tool results, as a user
/// message — exactly once, and so does the history after it.
#[tokio::test]
async fn the_completion_note_reaches_the_next_request_exactly_once() {
    let daemon = FakeDaemon::scripted(Script::new().route(
        MODEL,
        [
            background("sleep 0.3; echo build-finished-ok"),
            // The task ends while this call is in flight.
            Reply::Delay(3_000),
            Reply::tool_call("calculate", serde_json::json!({"expression": "1 + 1"})),
            Reply::text("The build passed."),
            Reply::text("You're welcome."),
        ],
    ));
    let (mut session, _workspace) = session_on(&daemon).await;
    let mut events = enable_background(&session);
    let mailbox: Shared = Rc::default();

    let owner = {
        let mailbox = mailbox.clone();
        async move {
            let note = next_note(&mut events).await;
            assert!(matches!(
                arrive_note(&mailbox, &note, RUNNING),
                Decision::Queued { .. }
            ));
            note
        }
    };
    let ((turn_events, next), note) = futures::join!(
        run_turn_with(
            &mut session,
            &mailbox,
            TurnInput::text("Build it."),
            |_, _| {}
        ),
        owner
    );
    assert!(next.is_none(), "the note landed in the turn");
    assert!(note.starts_with(BACKGROUND_NOTE_PREFIX), "{note}");
    assert!(note.contains("bg-1 exited with code 0"), "{note}");
    assert!(note.contains("build-finished-ok"), "{note}");
    assert!(
        turn_events
            .iter()
            .any(|e| matches!(e, SessionEvent::SteerDelivered(t) if *t == note)),
        "{turn_events:#?}"
    );

    let requests = daemon.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(count_in(&requests[1], "build-finished-ok"), 0);
    assert_eq!(count_in(&requests[2], BACKGROUND_NOTE_PREFIX), 1);
    let sent = shape(&requests[2]);
    assert_eq!(sent.last().unwrap().0, "user");
    assert!(sent.last().unwrap().1.contains("build-finished-ok"));
    assert_eq!(sent[sent.len() - 2].0, "tool", "{sent:?}");
    assert_calls_paired(&messages(&requests[2]));

    // The next turn is built from a history that holds it once.
    let _ = run_turn_with(
        &mut session,
        &mailbox,
        TurnInput::text("Thanks."),
        |_, _| {},
    )
    .await;
    let requests = daemon.requests();
    assert_eq!(count_in(&requests[3], BACKGROUND_NOTE_PREFIX), 1);
    assert_calls_paired(&messages(&requests[3]));
}

/// AC4: a task that ends after the turn ended starts a continuation turn
/// whose request ends on its note.
#[tokio::test]
async fn a_task_that_ends_after_the_turn_starts_a_continuation_turn() {
    let daemon = FakeDaemon::scripted(Script::new().route(
        MODEL,
        [
            background("sleep 1; echo late-result"),
            Reply::text("Started; I'll tell you when it is done."),
            Reply::text("It finished: late-result."),
        ],
    ));
    let (mut session, _workspace) = session_on(&daemon).await;
    let mut events = enable_background(&session);
    let mailbox: Shared = Rc::default();

    let (_, next) = run_turn_with(
        &mut session,
        &mailbox,
        TurnInput::text("Run it."),
        |_, _| {},
    )
    .await;
    assert!(next.is_none());

    let note = next_note(&mut events).await;
    let continuation = match arrive_note(&mailbox, &note, IDLE) {
        Decision::Dispatch(queued) => {
            assert!(queued.notice);
            queued
        }
        other => panic!("expected a continuation turn, got {other:?}"),
    };
    let (turn_events, _) = run_turn_with(
        &mut session,
        &mailbox,
        TurnInput::text(continuation.message),
        |_, _| {},
    )
    .await;
    assert!(
        turn_events
            .iter()
            .any(|e| matches!(e, SessionEvent::Text(t) if t.contains("late-result"))),
        "{turn_events:#?}"
    );
    let requests = daemon.requests();
    assert_eq!(requests.len(), 3);
    let sent = shape(&requests[2]);
    let (role, text) = sent.last().unwrap();
    assert_eq!(role, "user");
    assert!(
        text.starts_with(BACKGROUND_NOTE_PREFIX) && text.contains("late-result"),
        "{text}"
    );
    assert_eq!(count_in(&requests[2], BACKGROUND_NOTE_PREFIX), 1);
}
