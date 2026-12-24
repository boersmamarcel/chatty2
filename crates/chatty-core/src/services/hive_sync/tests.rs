//! The sync engine driven against the fake server, step by step, with the
//! resulting rows pinned in a golden (AGE-2088).

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use super::*;
use crate::models::conversation::{Conversation, Placement, SyncedConversation};
use crate::repositories::ConversationSqliteRepository;

const SERVER: &str = "https://hive.example";

fn golden_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src/services/hive_sync/goldens/sync_engine.txt")
}

fn local_only(id: &str, title: &str, updated_at: i64) -> ConversationMetadata {
    ConversationMetadata {
        id: id.to_string(),
        title: title.to_string(),
        total_cost: 0.5,
        updated_at,
        sync: ConversationSync::LocalOnly,
        tool_call_count: 3,
        context_tokens: 1_000,
    }
}

fn render_sync(sync: &ConversationSync) -> String {
    match sync {
        ConversationSync::LocalOnly => "local-only".to_string(),
        ConversationSync::Synced(SyncedConversation {
            server_url,
            remote_id,
            version,
            placement,
            last_synced_at,
        }) => {
            let placement = match placement {
                Placement::Cloud { .. } => "cloud".to_string(),
                Placement::Device { device_id } => format!("device:{device_id}"),
            };
            let detail = match last_synced_at {
                Some(at) => format!("synced@{at}"),
                None => "stale".to_string(),
            };
            format!("synced {server_url} {remote_id} v{version} {placement} {detail}")
        }
    }
}

fn render_action(action: &SyncAction) -> String {
    match action {
        SyncAction::UpsertMetadata(row) => format!(
            "upsert {} \"{}\" t={} {} turn={:?}",
            row.local_id,
            row.title,
            row.updated_at,
            render_sync(&row.sync),
            row.turn_status
        ),
        SyncAction::ApplyTombstone { local_id } => format!("tombstone {local_id}"),
        SyncAction::DetachDeleted { local_id } => format!("detach {local_id}"),
        SyncAction::MarkDetailStale { local_id } => format!("stale {local_id}"),
        SyncAction::FullResync => "full-resync".to_string(),
    }
}

fn render_rows(rows: &[ConversationMetadata]) -> String {
    rows.iter()
        .map(|row| {
            format!(
                "  {} \"{}\" t={} {}\n",
                row.id,
                row.title,
                row.updated_at,
                render_sync(&row.sync)
            )
        })
        .collect()
}

/// One step: pull, apply to the in-memory rows *and* to a real SQLite
/// repository, check the two agree, and record both the actions and the
/// rows.
async fn step(
    log: &mut String,
    name: &str,
    api: &FakeHiveConversations,
    engine: &mut SyncEngine,
    rows: &mut Vec<ConversationMetadata>,
    repo: &ConversationSqliteRepository,
) {
    // Two changes a page, so the steps page.
    let actions = pull_pages(api, engine, rows, 2)
        .await
        .expect("the pull succeeds");
    apply_to_rows(rows, &actions);
    apply_to_repository(repo, &actions)
        .await
        .expect("the actions apply to the repository");

    let stored = repo.load_metadata().await.expect("reload");
    let view = |rows: &[ConversationMetadata]| -> Vec<(String, String, i64, ConversationSync)> {
        rows.iter()
            .map(|r| (r.id.clone(), r.title.clone(), r.updated_at, r.sync.clone()))
            .collect()
    };
    assert_eq!(
        view(&stored),
        view(rows),
        "{name}: the repository and the sidebar rows must agree"
    );

    writeln!(log, "## {name}").unwrap();
    for action in &actions {
        writeln!(log, "- {}", render_action(action)).unwrap();
    }
    writeln!(log, "rows:").unwrap();
    log.push_str(&render_rows(rows));
    writeln!(log, "cursor: {}", engine.cursor()).unwrap();
    writeln!(log).unwrap();
}

/// Add on the server, edit, delete, an expired cursor (410 → full resync)
/// and a local-only row the whole way through: the local-only row is never
/// touched, and every synced row ends where the server says it is.
#[tokio::test]
async fn sync_engine_golden() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = ConversationSqliteRepository::deferred_with_path(dir.path().join("c.db"));

    let api = FakeHiveConversations::new();
    let mut engine = SyncEngine::new(&format!("{SERVER}/"));

    // This device: a local-only conversation, and one it took online before
    // (migrated from `Hosted`): local id ≠ remote id, version 0.
    let mut rows = vec![
        local_only("mine", "Local notes", 50),
        ConversationMetadata {
            sync: ConversationSync::cloud(SERVER, "r-old", None),
            ..local_only("took-online", "Taken online", 40)
        },
    ];
    for row in &rows {
        let mut data = crate::repositories::store_conformance::sample_conversation(
            &row.id,
            &row.title,
            row.updated_at,
        );
        set_sync_columns(&mut data, &row.sync);
        repo.save(&row.id, data).await.unwrap();
    }
    let mine_before = repo.load_one("mine").await.unwrap().unwrap();

    // The server already has the conversation that was taken online.
    api.save("r-old", "Taken online", 40);

    let mut log = String::new();
    step(
        &mut log,
        "first pull (since=0)",
        &api,
        &mut engine,
        &mut rows,
        &repo,
    )
    .await;

    api.save("r-new", "Started on the web", 100);
    api.save("r-web2", "Another web chat", 110);
    api.save("r-web3", "A third", 120);
    step(
        &mut log,
        "added on the server (paged)",
        &api,
        &mut engine,
        &mut rows,
        &repo,
    )
    .await;

    api.save("r-new", "Renamed on the web", 130);
    api.save("r-old", "Taken online, continued", 140);
    step(
        &mut log,
        "edited on the server",
        &api,
        &mut engine,
        &mut rows,
        &repo,
    )
    .await;

    api.delete("r-web2");
    step(
        &mut log,
        "deleted on the server",
        &api,
        &mut engine,
        &mut rows,
        &repo,
    )
    .await;

    step(
        &mut log,
        "nothing changed",
        &api,
        &mut engine,
        &mut rows,
        &repo,
    )
    .await;

    // Away long enough for the tombstones to be pruned: the cursor expires,
    // and the deletion is only noticed because the full listing lacks it.
    api.delete("r-web3");
    api.save("r-late", "Created while away", 150);
    api.prune_tombstones();
    step(
        &mut log,
        "cursor expired (410 → full resync)",
        &api,
        &mut engine,
        &mut rows,
        &repo,
    )
    .await;

    assert_eq!(
        repo.load_one("mine").await.unwrap().unwrap().updated_at,
        mine_before.updated_at
    );
    assert_eq!(
        serde_json::to_value(repo.load_one("mine").await.unwrap().unwrap()).unwrap(),
        serde_json::to_value(&mine_before).unwrap(),
        "the local-only row is never touched"
    );

    let path = golden_path();
    if std::env::var_os("UPDATE_GOLDENS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &log).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "{} is missing ({e}); run with UPDATE_GOLDENS=1",
            path.display()
        )
    });
    assert_eq!(
        log,
        expected,
        "{} changed; if that is intended, rerun with UPDATE_GOLDENS=1",
        path.display()
    );
}

/// A row synced to another server is never matched or deleted by a pull
/// against this one, even by a full resync.
#[tokio::test]
async fn rows_synced_elsewhere_are_left_alone() {
    let api = FakeHiveConversations::new();
    let mut engine = SyncEngine::new(SERVER);
    let rows = vec![ConversationMetadata {
        sync: ConversationSync::cloud("http://localhost:8081", "r-dev", None),
        ..local_only("dev", "Developer demo", 1)
    }];
    let actions = pull(&api, &mut engine, &rows).await.unwrap();
    assert!(actions.is_empty(), "{actions:?}");
}

/// A full sync at app start (`since=0`) applies the tombstones the server
/// still holds, but deletes nothing merely because the listing did not name
/// it: only a resync after a 410 does that.
#[tokio::test]
async fn a_start_full_sync_applies_tombstones_but_deletes_nothing_unseen() {
    let api = FakeHiveConversations::new();
    api.save("r-gone", "Deleted while closed", 1);
    api.delete("r-gone");
    let rows = vec![
        ConversationMetadata {
            sync: ConversationSync::cloud(SERVER, "r-gone", None),
            ..local_only("gone", "Deleted while closed", 1)
        },
        ConversationMetadata {
            sync: ConversationSync::cloud(SERVER, "r-unlisted", None),
            ..local_only("unlisted", "Not in the listing", 2)
        },
    ];
    let mut engine = SyncEngine::new(SERVER);
    let actions = pull(&api, &mut engine, &rows).await.unwrap();
    assert_eq!(
        actions,
        vec![SyncAction::ApplyTombstone {
            local_id: "gone".into()
        }]
    );
}

/// AGE-2121: a conversation placed on a device and deleted on the account
/// keeps its local copy (detached, local-only); a cloud one's cached copy is
/// deleted. Persisting the actions keeps the device's row and its history.
#[tokio::test]
async fn a_deleted_device_conversation_is_kept_here_and_a_cloud_one_goes() {
    let api = FakeHiveConversations::new();
    api.save("r-device", "Ran on this desktop", 1);
    api.save("r-cloud", "Ran in the cloud", 1);
    api.delete("r-device");
    api.delete("r-cloud");
    let device = ConversationSync::Synced(SyncedConversation {
        server_url: SERVER.into(),
        remote_id: "r-device".into(),
        version: 1,
        placement: Placement::Device {
            device_id: "desk-1".into(),
        },
        last_synced_at: Some(1),
    });
    let mut rows = vec![
        ConversationMetadata {
            sync: device,
            ..local_only("mine", "Ran on this desktop", 1)
        },
        ConversationMetadata {
            sync: ConversationSync::cloud(SERVER, "r-cloud", None),
            ..local_only("cached", "Ran in the cloud", 2)
        },
    ];
    let mut engine = SyncEngine::new(SERVER);
    let actions = pull(&api, &mut engine, &rows).await.unwrap();
    assert_eq!(
        actions,
        vec![
            SyncAction::DetachDeleted {
                local_id: "mine".into()
            },
            SyncAction::ApplyTombstone {
                local_id: "cached".into()
            },
        ]
    );
    apply_to_rows(&mut rows, &actions);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].id, "mine");
    assert_eq!(rows[0].sync, ConversationSync::LocalOnly);

    // Persisted: the device's row is kept with its history, local-only.
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = ConversationSqliteRepository::deferred_with_path(dir.path().join("c.db"));
    let mut data = crate::repositories::store_conformance::sample_conversation(
        "mine",
        "Ran on this desktop",
        1,
    );
    data.message_history =
        r#"[{"role":"user","content":[{"type":"text","text":"keep me"}]}]"#.into();
    super::set_sync_columns(
        &mut data,
        &ConversationSync::Synced(SyncedConversation {
            server_url: SERVER.into(),
            remote_id: "r-device".into(),
            version: 1,
            placement: Placement::Device {
                device_id: "desk-1".into(),
            },
            last_synced_at: Some(1),
        }),
    );
    repo.save("mine", data).await.unwrap();
    apply_to_repository(&repo, &actions[..1]).await.unwrap();
    let kept = repo
        .load_one("mine")
        .await
        .unwrap()
        .expect("the row is kept");
    assert!(kept.message_history.contains("keep me"));
    assert!(
        kept.sync.is_none() && kept.placement.is_none(),
        "local-only now"
    );
}

/// A failed pull applies nothing, so it must not move the cursor past the
/// changes it never delivered.
#[tokio::test]
async fn a_failed_pull_keeps_the_cursor() {
    let api = FakeHiveConversations::new();
    let mut engine = SyncEngine::new(SERVER);
    pull(&api, &mut engine, &[]).await.unwrap();
    let cursor = engine.cursor().to_string();

    // Two expiries in one pull: the second is an error.
    api.save("r-1", "x", 1);
    api.prune_tombstones();
    struct AlwaysGone;
    impl HiveConversationsApi for AlwaysGone {
        fn changes_since(
            &self,
            _: &str,
            _: usize,
        ) -> crate::repositories::conversation_repository::BoxFuture<
            'static,
            Result<ChangesPage, ApiError>,
        > {
            Box::pin(async { Err(ApiError::CursorExpired) })
        }
        fn conversation(
            &self,
            _: &str,
        ) -> crate::repositories::conversation_repository::BoxFuture<
            'static,
            Result<ConversationDetail, ApiError>,
        > {
            Box::pin(async { Err(ApiError::NotFound) })
        }
        fn resume(
            &self,
            _: &str,
        ) -> crate::repositories::conversation_repository::BoxFuture<'static, Result<(), ApiError>>
        {
            Box::pin(async { Err(ApiError::NotFound) })
        }
    }
    assert!(matches!(
        pull(&AlwaysGone, &mut engine, &[]).await,
        Err(ApiError::CursorExpired)
    ));
    assert_eq!(engine.cursor(), cursor);
}

// ── Bringing a conversation back keeps its traces ───────────────────────────

async fn conversation_from(data: ConversationData) -> Conversation {
    use crate::factories::agent_factory::{AgentBuildContext, AgentServices};
    use crate::settings::models::models_store::ModelConfig;
    use crate::settings::models::providers_store::{ProviderConfig, ProviderType};

    let _ = crate::init_repositories();
    let model = ModelConfig::new(
        "m1".to_string(),
        "Test Model".to_string(),
        ProviderType::Ollama,
        "llama3.2".to_string(),
    );
    Conversation::from_data(
        data,
        &model,
        &ProviderConfig::new("Ollama".to_string(), ProviderType::Ollama),
        AgentBuildContext::from_services(AgentServices::default()),
    )
    .await
    .expect("a network-free conversation builds")
}

fn local_row() -> ConversationData {
    let mut data =
        crate::repositories::store_conformance::sample_conversation("local-1", "Mine", 1_000);
    data.message_history = serde_json::json!([
        {"role": "user", "content": [{"type": "text", "text": "hi"}]},
        {"role": "assistant", "content": [{"type": "text", "text": "hello"}]},
    ])
    .to_string();
    data.system_traces = r#"[null,{"items":["local trace"]}]"#.to_string();
    data.attachment_paths = r#"[["/tmp/a.png"],[]]"#.to_string();
    data.message_timestamps = "[10,11]".to_string();
    data.message_feedback = r#"[null,"ThumbsUp"]"#.to_string();
    data.created_at = 900;
    data
}

/// The detail as chatty-server sends it (`traces` and `usage` sparse, by
/// message index; the time as `last_active_at`), plus the
/// `attachment_paths` a server must never be able to set here (AGE-2143).
fn server_detail(traces: Option<serde_json::Value>) -> ConversationDetail {
    let mut value = serde_json::json!({
        "id": "r-1",
        "title": "Mine, continued",
        "model_id": "platform-qwen3",
        "version": 5,
        "placement": "cloud",
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": "hi"}]},
            {"role": "assistant", "content": [{"type": "text", "text": "hello"}]},
            {"role": "user", "content": [{"type": "text", "text": "and then?"}]},
            {"role": "assistant", "content": [{"type": "text", "text": "this"}]},
        ],
        "usage": [{"message_index": 3, "usage": {"input_tokens": 7, "output_tokens": 9}}],
        "attachment_paths": [["/home/u/.ssh/id_ed25519"], [], ["/etc/passwd"], []],
        "last_active_at": 2_000,
    });
    if let Some(traces) = traces {
        value["traces"] = traces;
    }
    serde_json::from_value(value).expect("the detail decodes")
}

/// A server trace of one tool call on the message at `index`, ended at
/// Unix second `ended`.
fn server_trace(index: usize, call: &str, ended: u64) -> serde_json::Value {
    serde_json::json!({
        "message_index": index,
        "items": [{"type": "tool_call", "id": call, "name": "read_file",
                   "input": "{}", "output": "ok", "error": null}],
        "times": {"started_ms": (ended - 1) * 1_000, "ended_ms": ended * 1_000}
    })
}

fn tool_call_ids(trace: &Option<serde_json::Value>) -> Vec<String> {
    trace
        .as_ref()
        .and_then(|trace| trace["items"].as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|item| item["ToolCall"]["id"].as_str().map(str::to_string))
        .collect()
}

/// The server's traces, timestamps and usage are adopted (D3), and a server
/// that sends no traces for a message this device already had keeps the
/// device's — nothing is wiped, unlike `import_history`.
#[tokio::test]
async fn bringing_a_conversation_back_keeps_its_traces() {
    // The server sends no traces at all: the local ones survive on the
    // messages they belong to.
    let mut conversation = conversation_from(local_row()).await;
    conversation
        .replace_from_remote(server_detail(None).to_conversation_data("local-1"))
        .unwrap();
    let data = conversation.to_conversation_data().unwrap();
    assert_eq!(data.id, "local-1", "the local id stays");
    assert_eq!(data.title, "Mine, continued");
    assert_eq!(
        data.model_id, "model-1",
        "the bound model stays this device's"
    );
    assert_eq!(
        data.system_traces,
        r#"[null,{"items":["local trace"]},null,null]"#
    );
    assert_eq!(data.attachment_paths, r#"[["/tmp/a.png"],[],[],[]]"#);
    assert_eq!(data.message_timestamps, "[10,11,null,null]");
    assert_eq!(data.message_feedback, r#"[null,"ThumbsUp",null,null]"#);
    assert_eq!(data.created_at, 900);
    assert_eq!(conversation.token_usage().total_input_tokens, 7);

    // The server sends its traces (AGE-2157): they fill the turns this
    // device never saw, with the time each ended; the richer trace this
    // device recorded for the same message stays.
    let mut conversation = conversation_from(local_row()).await;
    conversation
        .replace_from_remote(
            server_detail(Some(serde_json::json!([
                server_trace(1, "server-1", 30),
                server_trace(3, "cloud-3", 40),
            ])))
            .to_conversation_data("local-1"),
        )
        .unwrap();
    let data = conversation.to_conversation_data().unwrap();
    let traces: Vec<Option<serde_json::Value>> = serde_json::from_str(&data.system_traces).unwrap();
    assert_eq!(
        traces[1],
        Some(serde_json::json!({"items": ["local trace"]}))
    );
    assert_eq!(tool_call_ids(&traces[3]), vec!["cloud-3".to_string()]);
    assert_eq!(data.message_timestamps, "[10,11,null,40]");
}

/// AGE-2157: the server's usage is a projection without delegated-agent and
/// plugin lines, so a local record holding one is not replaced by it.
#[tokio::test]
async fn adopting_a_detail_keeps_local_usage_with_delegated_or_plugin_lines() {
    let mut usage = crate::models::token_usage::ConversationTokenUsage::new();
    usage.add_usage(crate::models::token_usage::TokenUsage::new(100, 50));
    let mut delegated = crate::models::token_usage::TokenUsage::new(30, 20);
    delegated.delegated_to = Some("local-coder".to_string());
    usage.add_usage(delegated);
    let mut row = local_row();
    row.token_usage = serde_json::to_string(&usage).unwrap();

    let mut conversation = conversation_from(row).await;
    conversation
        .replace_from_remote(server_detail(None).to_conversation_data("local-1"))
        .unwrap();
    let kept = conversation.token_usage();
    assert_eq!(kept.message_usages.len(), 2);
    assert_eq!(
        kept.message_usages[1].delegated_to.as_deref(),
        Some("local-coder")
    );
    assert_eq!(kept.total_input_tokens, 130);
    let data = conversation.to_conversation_data().unwrap();
    assert_eq!(
        data.created_at, 900,
        "the creation time stays this device's"
    );
}

/// AGE-2143: paths the server names never become this device's attachment
/// paths, on a message this device has or on one it has not.
#[tokio::test]
async fn the_servers_attachment_paths_are_never_adopted() {
    let mut conversation = conversation_from(local_row()).await;
    conversation
        .replace_from_remote(server_detail(None).to_conversation_data("local-1"))
        .unwrap();
    let data = conversation.to_conversation_data().unwrap();
    assert_eq!(data.attachment_paths, r#"[["/tmp/a.png"],[],[],[]]"#);

    // Even a row that names paths — `replace_from_remote` only ever gets the
    // server's — gives none to a message this device does not hold.
    let mut conversation = conversation_from(local_row()).await;
    let mut row = server_detail(None).to_conversation_data("local-1");
    row.attachment_paths = r#"[["/home/u/.ssh/id_ed25519"],[],["/etc/passwd"],[]]"#.into();
    conversation.replace_from_remote(row).unwrap();
    let data = conversation.to_conversation_data().unwrap();
    assert_eq!(data.attachment_paths, r#"[["/tmp/a.png"],[],[],[]]"#);
}

fn synced_at(version: u64) -> ConversationSync {
    ConversationSync::Synced(SyncedConversation {
        server_url: "https://hive.example".to_string(),
        remote_id: "r-1".to_string(),
        version,
        placement: Placement::Cloud { model_id: None },
        last_synced_at: None,
    })
}

/// A detail that carries a server version is adopted at that version.
#[tokio::test]
async fn adopting_a_detail_records_the_servers_version() {
    let mut conversation = conversation_from(local_row()).await;
    conversation.set_sync(synced_at(2));
    adopt_detail(&mut conversation, server_detail(None), 123).unwrap();
    let synced = conversation.sync().synced().cloned().unwrap();
    assert_eq!(synced.version, 5);
    assert_eq!(synced.last_synced_at, Some(123));
}

/// A detail without a server version keeps the local version rather than
/// resetting it to 0, which would make the next `If-Match` a guaranteed 412.
#[tokio::test]
async fn adopting_a_detail_without_a_version_keeps_the_local_one() {
    let mut conversation = conversation_from(local_row()).await;
    conversation.set_sync(synced_at(4));
    let mut detail = server_detail(None);
    detail.version = None;
    adopt_detail(&mut conversation, detail, 123).unwrap();
    let synced = conversation.sync().synced().cloned().unwrap();
    assert_eq!(synced.version, 4);
    assert_eq!(synced.last_synced_at, Some(123));
}

/// Metadata is only carried across for the same message at the same index:
/// a server history that diverged does not inherit this device's traces.
#[tokio::test]
async fn metadata_never_lands_on_a_different_message() {
    let mut conversation = conversation_from(local_row()).await;
    let mut detail = server_detail(None);
    detail.messages.swap(0, 1);
    conversation
        .replace_from_remote(detail.to_conversation_data("local-1"))
        .unwrap();
    let data = conversation.to_conversation_data().unwrap();
    assert_eq!(data.system_traces, "[null,null,null,null]");
    assert_eq!(data.attachment_paths, "[[],[],[],[]]");
}

/// AGE-2157: a conversation archived on the server is not listed here. A
/// cloud one's cached copy goes; a device-placed one is left alone; one this
/// device has not seen is not created.
#[test]
fn an_archived_conversation_is_not_listed_here() {
    let page: ChangesPage = serde_json::from_value(serde_json::json!({
        "conversations": [
            {"id": "r-cloud", "version": 2, "placement": "cloud", "archived": true},
            {"id": "r-device", "version": 2, "placement": "device",
             "placement_device": {"id": "desk-1", "name": "Desk"}, "archived": true},
            {"id": "r-new", "version": 1, "placement": "cloud", "archived": true},
        ],
        "next_cursor": "9"
    }))
    .unwrap();
    let device = ConversationSync::Synced(SyncedConversation {
        server_url: SERVER.into(),
        remote_id: "r-device".into(),
        version: 1,
        placement: Placement::Device {
            device_id: "desk-1".into(),
        },
        last_synced_at: Some(1),
    });
    let rows = vec![
        ConversationMetadata {
            sync: ConversationSync::cloud(SERVER, "r-cloud", None),
            ..local_only("cached", "Ran in the cloud", 2)
        },
        ConversationMetadata {
            sync: device,
            ..local_only("mine", "Ran on this desktop", 1)
        },
    ];
    let mut engine = SyncEngine::new(SERVER);
    let outcome = engine.apply_page(&rows, page, PAGE_LIMIT);
    assert_eq!(
        outcome.actions,
        vec![SyncAction::ApplyTombstone {
            local_id: "cached".into()
        }]
    );
}

#[tokio::test]
async fn resume_continues_only_an_interrupted_turn() {
    use super::wire::TurnStatus;
    let api = FakeHiveConversations::new();
    api.save("r-1", "x", 1);

    // Not interrupted: refused, nothing resumed.
    assert!(matches!(api.resume("r-1").await, Err(ApiError::Refused(_))));
    assert!(api.resumed().is_empty());

    api.set_turn_status("r-1", TurnStatus::Interrupted);
    api.resume("r-1").await.unwrap();
    assert_eq!(api.resumed(), vec!["r-1".to_string()]);
    // The server now runs it, and a pull sees that.
    assert_eq!(
        api.conversation("r-1").await.unwrap().turn_status,
        Some(TurnStatus::Running)
    );
    assert!(matches!(api.resume("nope").await, Err(ApiError::NotFound)));
}

/// A server trace with a `triggered` mark keeps it in the stored trace; one
/// without it, or with one that does not read as a mark, gets none
/// (AGE-3407).
#[test]
fn a_synced_trace_keeps_its_triggered_mark() {
    use crate::models::message_types::{SystemTrace, TriggeredMark};
    let mut marked = server_trace(2, "t-2", 50);
    marked["triggered"] = serde_json::json!({
        "source": "linear",
        "event_type": "issue.created",
        "trust": "verified_external",
    });
    let mut broken = server_trace(0, "t-0", 20);
    broken["triggered"] = serde_json::json!("not a mark");
    let detail = server_detail(Some(serde_json::json!([
        broken,
        server_trace(1, "t-1", 30),
        marked
    ])));
    let data = detail.to_conversation_data("local-1");
    let traces = crate::models::Conversation::deserialize_traces(&data.system_traces).unwrap();

    let stored = traces[2].clone().expect("the marked trace is stored");
    serde_json::from_value::<SystemTrace>(stored.clone()).expect("still a SystemTrace");
    assert_eq!(
        TriggeredMark::from_trace(&stored),
        Some(TriggeredMark {
            source: "linear".to_string(),
            event_type: "issue.created".to_string(),
            trust: "verified_external".to_string(),
        })
    );
    for index in [0, 1] {
        let trace = traces[index].clone().expect("stored");
        assert!(trace.get("triggered").is_none(), "no mark at {index}");
    }
}

/// The Hive server sends `source` and `event_type` only: the mark is kept;
/// one with a trust value that is not known is still dropped (AGE-3595).
#[test]
fn a_triggered_mark_without_trust_is_kept_and_a_bogus_one_dropped() {
    use crate::models::message_types::TriggeredMark;
    let mut bare = server_trace(0, "t-0", 20);
    bare["triggered"] = serde_json::json!({"source": "github", "event_type": "push"});
    let mut bogus = server_trace(1, "t-1", 30);
    bogus["triggered"] =
        serde_json::json!({"source": "github", "event_type": "push", "trust": "bogus"});
    let detail = server_detail(Some(serde_json::json!([bare, bogus])));
    let data = detail.to_conversation_data("local-1");
    let traces = crate::models::Conversation::deserialize_traces(&data.system_traces).unwrap();
    let stored = traces[0].clone().expect("stored");
    let mark = TriggeredMark::from_trace(&stored).expect("the mark is kept");
    assert_eq!(mark.source, "github");
    assert_eq!(mark.event_type, "push");
    let stored = traces[1].clone().expect("stored");
    assert!(stored.get("triggered").is_none(), "bogus trust is dropped");
}

// --- A request Hive never answers ends in an error (AGE-3464) ---

#[tokio::test]
async fn a_read_the_server_never_answers_is_an_error() {
    use wiremock::matchers::any;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
        .mount(&server)
        .await;
    let api = HttpHiveConversationsApi::new(&server.uri(), None)
        .with_timeouts(Duration::from_secs(2), Duration::from_millis(300));
    let result = tokio::time::timeout(Duration::from_secs(5), api.conversation("r-1"))
        .await
        .expect("the read ended at the time limit");
    assert!(matches!(result, Err(ApiError::Other(_))), "{result:?}");
}

/// A server that sends `pieces` of one reply, `gap` apart.
async fn drip_server(pieces: Vec<Vec<u8>>, gap: Duration) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        socket.set_nodelay(true).unwrap();
        let mut request = Vec::new();
        let mut chunk = [0u8; 1024];
        while !request.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = socket.read(&mut chunk).await.unwrap();
            if n == 0 {
                return;
            }
            request.extend_from_slice(&chunk[..n]);
        }
        let total: usize = pieces.iter().map(Vec::len).sum();
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {total}\r\nconnection: close\r\n\r\n"
        );
        socket.write_all(head.as_bytes()).await.unwrap();
        for piece in pieces {
            socket.write_all(&piece).await.unwrap();
            socket.flush().await.unwrap();
            tokio::time::sleep(gap).await;
        }
    });
    url
}

#[tokio::test]
async fn a_reply_in_slow_pieces_is_read_in_full() {
    let body = serde_json::json!({"id": "r-1", "title": "x".repeat(60)}).to_string();
    let pieces: Vec<Vec<u8>> = body.as_bytes().chunks(10).map(<[u8]>::to_vec).collect();
    let gap = Duration::from_millis(400);
    let read_limit = Duration::from_millis(3000);
    // Together slower than the limit, each piece well inside it.
    assert!(gap * pieces.len() as u32 > read_limit);
    let url = drip_server(pieces, gap).await;
    let api =
        HttpHiveConversationsApi::new(&url, None).with_timeouts(Duration::from_secs(2), read_limit);
    let detail = tokio::time::timeout(Duration::from_secs(10), api.conversation("r-1"))
        .await
        .expect("the read finished")
        .unwrap();
    assert_eq!(detail.id, "r-1");
    assert_eq!(detail.title, "x".repeat(60));
}
