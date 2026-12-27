use super::*;
use crate::models::message_types::TraceItem;

/// A snapshot with every field distinguishable, so a projection wired to
/// the wrong column shows up rather than passing on shape alone.
fn populated_snapshot() -> ConversationSnapshot {
    let entries = vec![
        MessageEntry {
            message: Message::user("first"),
            system_trace: Some(serde_json::json!({ "trace": 1 })),
            attachment_paths: vec![PathBuf::from("/tmp/a.png")],
            timestamp: Some(1_700_000_000),
            feedback: Some(MessageFeedback::ThumbsUp),
        },
        MessageEntry {
            message: Message::assistant("second"),
            system_trace: None,
            attachment_paths: Vec::new(),
            timestamp: Some(1_700_000_100),
            feedback: None,
        },
    ];
    let mut token_usage = ConversationTokenUsage::new();
    token_usage.add_usage(TokenUsage::new(11, 22));

    ConversationSnapshot {
        id: "conv-1".to_string(),
        title: "A title".to_string(),
        model_id: "model-1".to_string(),
        entries,
        token_usage,
        tool_call_count: 7,
        context_tokens: 4_321,
        regeneration_records: vec![RegenerationRecord {
            message_index: 1,
            original_text: "before".to_string(),
            original_timestamp: 1_700_000_050,
            regeneration_timestamp: 1_700_000_060,
        }],
        created_at: UNIX_EPOCH + Duration::from_secs(1_699_999_000),
        working_dir: Some(PathBuf::from("/tmp/workspace")),
        agent_task_snapshot: None,
        sync: ConversationSync::cloud("http://localhost:8081", "remote-1", None),
    }
}

/// The one construction site has to put each projection in its own
/// column. Two adjacent `Vec<Option<…>>` fields (traces and feedback)
/// serialize to the same shape, so a transposition is invisible to the
/// type system and is exactly what a hand-written copy gets wrong
/// (AGE-293).
#[test]
fn to_data_puts_every_projection_in_its_own_column() {
    let snapshot = populated_snapshot();
    let data = snapshot.to_data().expect("the row serializes");

    assert_eq!(data.id, "conv-1");
    assert_eq!(data.title, "A title");
    assert_eq!(data.model_id, "model-1");
    assert_eq!(data.created_at, 1_699_999_000);
    assert_eq!(data.working_dir.as_deref(), Some("/tmp/workspace"));
    assert!(data.agent_task_snapshot.is_none());

    assert_eq!(
        data.message_history,
        serialize_history_of(&snapshot.entries).unwrap()
    );
    assert_eq!(data.system_traces, r#"[{"trace":1},null]"#);
    assert_eq!(data.attachment_paths, r#"[["/tmp/a.png"],[]]"#);
    assert_eq!(data.message_timestamps, "[1700000000,1700000100]");
    assert_eq!(data.message_feedback, r#"["ThumbsUp",null]"#);
    assert!(data.regeneration_records.contains("before"));
    assert!(data.token_usage.contains("\"total_input_tokens\":11"));
    assert_eq!(data.tool_call_count, 7);
    assert_eq!(data.context_tokens, 4_321);

    // Stamped at build time, not copied from `created_at`.
    assert!(data.updated_at >= data.created_at);
}

/// A synced conversation's address and placement have to survive the
/// row, or "bring this back" would have no server to ask after a restart.
#[test]
fn the_sync_state_round_trips_through_the_row() {
    let mut synced = ConversationSync::cloud("http://localhost:8081/", "remote-1", None);
    if let ConversationSync::Synced(s) = &mut synced {
        s.version = 7;
        s.last_synced_at = Some(1_700_000_000_000);
    }
    let data = ConversationSnapshot {
        sync: synced.clone(),
        ..populated_snapshot()
    }
    .to_data()
    .unwrap();
    assert_eq!(data.remote_version, Some(7));
    assert_eq!(ConversationSync::of_data(&data), synced);
    assert_eq!(
        synced.cloud_on(),
        Some(("http://localhost:8081", "remote-1")),
        "the trailing slash is trimmed once, at construction"
    );

    let on_device = ConversationSync::Synced(SyncedConversation {
        server_url: "https://hive.example".into(),
        remote_id: "r-2".into(),
        version: 3,
        placement: Placement::Device {
            device_id: "dev-1".into(),
        },
        last_synced_at: None,
    });
    let data = ConversationSnapshot {
        sync: on_device.clone(),
        ..populated_snapshot()
    }
    .to_data()
    .unwrap();
    assert_eq!(ConversationSync::of_data(&data), on_device);
    assert!(
        !on_device.runs_in_cloud(),
        "a device placement runs its turns on that device"
    );
}

/// Local-only is the absent case, so nothing changes on disk for the
/// conversations that never sync.
#[test]
fn a_local_only_conversation_writes_no_sync_columns() {
    let data = ConversationSnapshot {
        sync: ConversationSync::LocalOnly,
        ..populated_snapshot()
    }
    .to_data()
    .unwrap();
    assert!(data.sync.is_none());
    assert!(data.placement.is_none());
    assert!(data.remote_version.is_none());
    assert!(data.last_synced_at.is_none());
}

/// A row written before sync existed still loads, as local-only. This is
/// a property of the *deserializer*, so it is tested through serde and
/// not through a hand-built struct.
#[test]
fn a_row_from_before_sync_loads_as_local_only() {
    let row = serde_json::json!({
        "id": "old-1",
        "title": "Old",
        "model_id": "model-1",
        "message_history": "[]",
        "system_traces": "[]",
        "created_at": 1,
        "updated_at": 2,
    });
    let data: ConversationData = serde_json::from_value(row).expect("an old row still loads");
    assert!(data.sync.is_none());
    // AGE-351: the totals default to 0 on a row from before they existed.
    assert_eq!(data.tool_call_count, 0);
    assert_eq!(data.context_tokens, 0);
    assert_eq!(
        ConversationSync::of_data(&data),
        ConversationSync::LocalOnly
    );
}

/// An unreadable `sync` column loads as local-only rather than refusing
/// the conversation, which would lose its history.
#[test]
fn an_unreadable_sync_column_loads_as_local_only() {
    assert_eq!(
        ConversationSync::from_columns(Some("not json"), None, Some(3), None),
        ConversationSync::LocalOnly
    );
}

/// `Conversation`'s long-standing per-field `serialize_*` methods and the
/// new one-shot constructor must agree, since both are public and callers
/// use each. They share the projections; this pins that they still do.
#[test]
fn the_constructor_agrees_with_the_per_field_helpers() {
    let snapshot = populated_snapshot();
    let data = snapshot.to_data().unwrap();
    let entries = &snapshot.entries;

    assert_eq!(data.message_history, serialize_history_of(entries).unwrap());
    assert_eq!(data.system_traces, serialize_traces_of(entries).unwrap());
    assert_eq!(
        data.attachment_paths,
        serialize_attachment_paths_of(entries).unwrap()
    );
    assert_eq!(
        data.message_timestamps,
        serialize_message_timestamps_of(entries).unwrap()
    );
    assert_eq!(
        data.message_feedback,
        serialize_message_feedback_of(entries).unwrap()
    );
}

/// An empty conversation still produces the empty-array forms the
/// repository's serde defaults expect, not `null` or a missing field.
#[test]
fn an_empty_conversation_serializes_to_empty_arrays() {
    let data = ConversationSnapshot {
        entries: Vec::new(),
        regeneration_records: Vec::new(),
        working_dir: None,
        ..populated_snapshot()
    }
    .to_data()
    .unwrap();

    assert_eq!(data.message_history, "[]");
    assert_eq!(data.system_traces, "[]");
    assert_eq!(data.attachment_paths, "[]");
    assert_eq!(data.message_timestamps, "[]");
    assert_eq!(data.message_feedback, "[]");
    assert_eq!(data.regeneration_records, "[]");
    assert!(data.working_dir.is_none());
}

#[test]
fn test_regeneration_record_serialize_roundtrip() {
    let record = RegenerationRecord {
        message_index: 3,
        original_text: "The original response text".to_string(),
        original_timestamp: 1700000000,
        regeneration_timestamp: 1700001000,
    };

    let json = serde_json::to_string(&record).unwrap();
    let deserialized: RegenerationRecord = serde_json::from_str(&json).unwrap();

    assert_eq!(record, deserialized);
}

#[test]
fn test_regeneration_records_vec_serialize_roundtrip() {
    let records = vec![
        RegenerationRecord {
            message_index: 1,
            original_text: "First original".to_string(),
            original_timestamp: 1700000000,
            regeneration_timestamp: 1700001000,
        },
        RegenerationRecord {
            message_index: 1,
            original_text: "Second original (same message re-regenerated)".to_string(),
            original_timestamp: 1700001000,
            regeneration_timestamp: 1700002000,
        },
        RegenerationRecord {
            message_index: 5,
            original_text: "Different message regenerated".to_string(),
            original_timestamp: 1700003000,
            regeneration_timestamp: 1700004000,
        },
    ];

    let json = serde_json::to_string(&records).unwrap();
    let deserialized: Vec<RegenerationRecord> = serde_json::from_str(&json).unwrap();

    assert_eq!(records, deserialized);
}

#[test]
fn test_empty_regeneration_records_deserialize() {
    let json = "[]";
    let records: Vec<RegenerationRecord> = serde_json::from_str(json).unwrap();
    assert!(records.is_empty());
}

#[test]
fn test_multiple_regenerations_same_message() {
    let records = vec![
        RegenerationRecord {
            message_index: 3,
            original_text: "Attempt 1".to_string(),
            original_timestamp: 1700000000,
            regeneration_timestamp: 1700001000,
        },
        RegenerationRecord {
            message_index: 3,
            original_text: "Attempt 2".to_string(),
            original_timestamp: 1700001000,
            regeneration_timestamp: 1700002000,
        },
    ];

    let json = serde_json::to_string(&records).unwrap();
    let deserialized: Vec<RegenerationRecord> = serde_json::from_str(&json).unwrap();

    assert_eq!(deserialized.len(), 2);
    assert_eq!(deserialized[0].message_index, 3);
    assert_eq!(deserialized[1].message_index, 3);
    assert_eq!(deserialized[0].original_text, "Attempt 1");
    assert_eq!(deserialized[1].original_text, "Attempt 2");
}

#[test]
fn deserialize_traces_preserves_running_delegation_source() {
    let mut trace = SystemTrace::new_delegation("review this thread", ToolSource::HiveCloud);
    trace.append_delegation_progress("Working...");

    let json = serde_json::to_string(&vec![Some(serde_json::to_value(&trace).unwrap())]).unwrap();
    let traces = Conversation::deserialize_traces(&json).unwrap();
    let restored_trace = traces[0].clone().unwrap();
    let restored: SystemTrace = serde_json::from_value(restored_trace).unwrap();

    let tc = match &restored.items[0] {
        TraceItem::ToolCall(tc) => tc,
        _ => panic!("expected ToolCall"),
    };

    assert_eq!(tc.source, ToolSource::HiveCloud);
    assert!(restored.is_running_delegation());
    assert_eq!(tc.output.as_deref(), Some("Working..."));
}

#[test]
fn delegation_progress_does_not_touch_parent_body() {
    let streaming_message = Some("assistant body".to_string());
    let streaming_trace = Some(SystemTrace::new());
    let mut streaming_delegation_traces = Vec::new();

    start_delegation_progress_state(
        &mut streaming_delegation_traces,
        UNTAGGED_CALL,
        "investigate",
        ToolSource::Local,
    );
    append_delegation_progress_state(
        &mut streaming_delegation_traces,
        UNTAGGED_CALL,
        "working...",
    );
    finalize_delegation_progress_state(
        &mut streaming_delegation_traces,
        UNTAGGED_CALL,
        true,
        Some("done".to_string()),
    );

    assert_eq!(streaming_message.as_deref(), Some("assistant body"));
    assert!(
        streaming_trace
            .as_ref()
            .is_some_and(|trace| trace.items.is_empty()),
        "parent streaming_trace must not be replaced by the sub-agent progress card"
    );

    let (_, trace) = streaming_delegation_traces
        .first()
        .expect("sub-agent trace should persist");
    let tc = match &trace.items[0] {
        TraceItem::ToolCall(tc) => tc,
        _ => panic!("expected ToolCall"),
    };
    assert_eq!(tc.output.as_deref(), Some("working...\n\n---\n\ndone"));
    assert!(!trace.is_running_delegation());
}

/// Two delegations in flight at once each keep their own card: progress
/// and the finish go to the call they name, not to the latest one.
#[test]
fn parallel_delegations_keep_separate_cards() {
    let mut traces = Vec::new();
    start_delegation_progress_state(&mut traces, 1, "first", ToolSource::Local);
    start_delegation_progress_state(&mut traces, 2, "second", ToolSource::Local);
    append_delegation_progress_state(&mut traces, 1, "reading");
    finalize_delegation_progress_state(&mut traces, 2, true, Some("two done".to_string()));

    assert!(traces[0].1.is_running_delegation());
    assert!(!traces[1].1.is_running_delegation());
    let output = |trace: &SystemTrace| match &trace.items[0] {
        TraceItem::ToolCall(tc) => tc.output.clone(),
        _ => panic!("expected ToolCall"),
    };
    assert_eq!(output(&traces[0].1).as_deref(), Some("reading"));
    assert_eq!(output(&traces[1].1).as_deref(), Some("two done"));
}

fn entry(message: Message, system_trace: Option<serde_json::Value>) -> MessageEntry {
    MessageEntry {
        message,
        system_trace,
        attachment_paths: Vec::new(),
        timestamp: None,
        feedback: None,
    }
}

fn handoff_item() -> TraceItem {
    TraceItem::ToolCall(
        crate::models::message_types::ToolCallBlock::browser_control_handoff(
            true,
            "https://example.com",
        ),
    )
}

#[test]
fn append_trace_item_targets_the_last_assistant_entry() {
    let existing =
        serde_json::to_value(SystemTrace::new_delegation("x", ToolSource::Local)).unwrap();
    let mut entries = vec![
        entry(Message::user("hi"), None),
        entry(Message::assistant("first"), Some(existing)),
        entry(Message::user("again"), None),
        entry(Message::assistant("second"), None),
    ];

    assert!(append_trace_item_state(&mut entries, handoff_item()));

    // The earlier assistant message is untouched.
    let first: SystemTrace =
        serde_json::from_value(entries[1].system_trace.clone().unwrap()).unwrap();
    assert_eq!(first.items.len(), 1);
    // The last one gained a fresh trace holding only the handoff.
    let last: SystemTrace =
        serde_json::from_value(entries[3].system_trace.clone().unwrap()).unwrap();
    assert_eq!(last.items.len(), 1);
    match &last.items[0] {
        TraceItem::ToolCall(tc) => assert_eq!(tc.tool_name, "browser_take_control"),
        other => panic!("expected ToolCall, got {other:?}"),
    }
    assert!(entries[2].system_trace.is_none());
}

#[test]
fn append_trace_item_extends_an_existing_trace() {
    let existing =
        serde_json::to_value(SystemTrace::new_delegation("x", ToolSource::Local)).unwrap();
    let mut entries = vec![entry(Message::assistant("a"), Some(existing))];

    assert!(append_trace_item_state(&mut entries, handoff_item()));

    let trace: SystemTrace =
        serde_json::from_value(entries[0].system_trace.clone().unwrap()).unwrap();
    assert_eq!(trace.items.len(), 2);
}

#[test]
fn append_trace_item_leaves_an_unparseable_trace_untouched() {
    let garbage = serde_json::json!("not a trace");
    let mut entries = vec![entry(Message::assistant("a"), Some(garbage.clone()))];

    assert!(!append_trace_item_state(&mut entries, handoff_item()));
    assert_eq!(entries[0].system_trace, Some(garbage));
}

#[test]
fn append_trace_item_without_an_assistant_message_is_a_no_op() {
    let mut entries = vec![entry(Message::user("hi"), None)];
    assert!(!append_trace_item_state(&mut entries, handoff_item()));
    assert!(entries[0].system_trace.is_none());
}

// AGE-243 / D4: one shared empty-turn rule, exercised on the four
// combinations of empty/non-empty text and trace.

#[test]
fn finalize_turn_persists_non_empty_text_with_no_trace() {
    let mut entries = vec![entry(Message::user("hi"), None)];

    let outcome = finalize_turn_state(
        &mut entries,
        None,
        "hello there".to_string(),
        Vec::new(),
        None,
    );

    assert_eq!(outcome, TurnOutcome::Persisted);
    assert_eq!(entries.len(), 2);
    match &entries[1].message {
        Message::Assistant(rig_core::message::AssistantMessage { content, .. }) => {
            match &content[0] {
                AssistantContent::Text(t) => assert_eq!(t.text, "hello there"),
                other => panic!("expected Text, got {other:?}"),
            }
        }
        other => panic!("expected Assistant message, got {other:?}"),
    }
}

#[test]
fn finalize_turn_persists_empty_text_with_a_trace() {
    let mut entries = vec![entry(Message::user("hi"), None)];
    let trace = serde_json::to_value(SystemTrace::new()).unwrap();

    let outcome = finalize_turn_state(
        &mut entries,
        None,
        String::new(),
        Vec::new(),
        Some(trace.clone()),
    );

    assert_eq!(outcome, TurnOutcome::Persisted);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[1].system_trace, Some(trace));
}

#[test]
fn finalize_turn_persists_non_empty_text_with_a_trace() {
    let mut entries = vec![entry(Message::user("hi"), None)];
    let trace = serde_json::to_value(SystemTrace::new()).unwrap();

    let outcome = finalize_turn_state(
        &mut entries,
        None,
        "hello".to_string(),
        Vec::new(),
        Some(trace),
    );

    assert_eq!(outcome, TurnOutcome::Persisted);
    assert_eq!(entries.len(), 2);
}

#[test]
fn finalize_turn_drops_and_rolls_back_empty_text_with_no_trace() {
    let mut entries = vec![entry(Message::user("what happened?"), None)];

    let outcome = finalize_turn_state(&mut entries, None, String::new(), Vec::new(), None);

    assert_eq!(
        outcome,
        TurnOutcome::DroppedAndRolledBack("what happened?".to_string())
    );
    assert!(
        entries.is_empty(),
        "pending user message must be rolled back"
    );
}

#[test]
fn finalize_turn_drops_whitespace_only_text_with_no_trace() {
    let mut entries = vec![entry(Message::user("still there?"), None)];

    let outcome = finalize_turn_state(&mut entries, None, "   \n".to_string(), Vec::new(), None);

    assert_eq!(
        outcome,
        TurnOutcome::DroppedAndRolledBack("still there?".to_string())
    );
    assert!(entries.is_empty());
}

// -------------------------------------------------------------------
// Tool turns persisted with the answer (AGE-247)
// -------------------------------------------------------------------

fn tool_call(id: &str, text: Option<&str>) -> Message {
    let mut content = Vec::new();
    if let Some(text) = text {
        content.push(AssistantContent::text(text));
    }
    content.push(AssistantContent::tool_call(
        id,
        crate::testing::tool_name("read_file"),
        serde_json::json!({ "path": format!("{id}.md") }),
    ));
    Message::Assistant(rig_core::message::AssistantMessage::new(content))
}

fn tool_result(id: &str) -> Message {
    Message::tool_result(
        rig_core::message::CallId::from_wire(id),
        crate::testing::tool_name("read_file"),
        format!("contents of {id}"),
    )
}

/// rig's record of a turn with two tool calls: the prompt, two
/// call/result pairs, the final text.
fn two_tool_turn() -> Vec<Message> {
    vec![
        Message::user("read both"),
        tool_call("call-1", Some("Let me look.")),
        tool_result("call-1"),
        tool_call("call-2", None),
        tool_result("call-2"),
        Message::assistant("Let me look.\n\nBoth read."),
    ]
}

fn finalize(entries: &mut Vec<MessageEntry>, turn: Option<Vec<Message>>) {
    finalize_response_state(
        entries,
        turn,
        "Let me look.\n\nBoth read.".to_string(),
        vec![PathBuf::from("/tmp/chart.png")],
        Some(serde_json::json!({ "items": [] })),
        1_700_000_000,
    );
}

fn messages(entries: &[MessageEntry]) -> Vec<&Message> {
    entries.iter().map(|e| &e.message).collect()
}

/// Every tool result must directly follow the assistant message holding
/// its call: OpenAI-compatible endpoints reject orphans on either side.
fn assert_pairs_intact(entries: &[MessageEntry]) {
    use rig_core::completion::message::UserContent;
    for (i, entry) in entries.iter().enumerate() {
        let Message::User { content } = &entry.message else {
            continue;
        };
        for item in content {
            let UserContent::ToolResult(result) = item else {
                continue;
            };
            let previous = i
                .checked_sub(1)
                .map(|p| &entries[p].message)
                .unwrap_or_else(|| panic!("tool result at index {i} has nothing before it"));
            let Message::Assistant(rig_core::message::AssistantMessage { content, .. }) = previous
            else {
                panic!("tool result at index {i} does not follow an assistant message");
            };
            assert!(
                content.iter().any(|ac| matches!(
                    ac,
                    AssistantContent::ToolCall(tc) if tc.id == result.call
                )),
                "tool result {} at index {i} does not follow its call",
                result.call
            );
        }
    }
}

#[test]
fn a_turn_with_two_tool_calls_persists_five_messages_in_order() {
    let mut entries = vec![entry(Message::user("read both"), None)];
    finalize(&mut entries, Some(two_tool_turn()));

    // user prompt + 2 × (call, result) + final text
    assert_eq!(entries.len(), 6);
    let shape: Vec<&str> = messages(&entries)
        .iter()
        .map(|m| match m {
            Message::User { .. } if is_tool_result_message(m) => "result",
            Message::User { .. } => "user",
            Message::Assistant(_) if crate::services::is_tool_call_message(m) => "call",
            Message::Assistant(_) => "text",
            Message::System { .. } => "system",
        })
        .collect();
    assert_eq!(shape, ["user", "call", "result", "call", "result", "text"]);
    assert_pairs_intact(&entries);

    // The trace and attachments stay on the final text entry only.
    for e in &entries[1..5] {
        assert!(e.system_trace.is_none());
        assert!(e.attachment_paths.is_empty());
        assert_eq!(e.timestamp, Some(1_700_000_000));
    }
    assert!(entries[5].system_trace.is_some());
    assert_eq!(entries[5].attachment_paths.len(), 1);

    // This is the history the next turn hands to `stream_prompt`
    // (`Conversation::messages()` clones exactly these), so the second
    // request carries the first turn's tool messages.
    let history: Vec<Message> = messages(&entries).into_iter().cloned().collect();
    assert!(history.iter().any(crate::services::is_tool_call_message));
    assert!(history.iter().any(is_tool_result_message));
}

/// A message the user sent mid-turn (AGE-2329) follows its round's
/// results in rig's record, as a user message; it is persisted there,
/// also when the turn's last call made no tool call, while a feedback
/// message after an assistant turn is still left out.
#[test]
fn a_steered_message_is_persisted_after_its_round() {
    let mut entries = vec![entry(Message::user("read both"), None)];
    finalize(
        &mut entries,
        Some(vec![
            Message::user("read both"),
            tool_call("call-1", None),
            tool_result("call-1"),
            Message::user("only the first one"),
            Message::assistant("Read the first."),
        ]),
    );
    let shape: Vec<&str> = messages(&entries)
        .iter()
        .map(|m| match m {
            Message::User { .. } if is_tool_result_message(m) => "result",
            Message::User { .. } => "user",
            Message::Assistant(_) if crate::services::is_tool_call_message(m) => "call",
            Message::Assistant(_) => "text",
            Message::System { .. } => "system",
        })
        .collect();
    assert_eq!(shape, ["user", "call", "result", "user", "text"]);
    assert_pairs_intact(&entries);

    let mut entries = vec![entry(Message::user("read both"), None)];
    finalize(
        &mut entries,
        Some(vec![
            Message::user("read both"),
            tool_call("call-1", None),
            tool_result("call-1"),
            Message::assistant(""),
            Message::user("you said nothing"),
            Message::assistant("Read the first."),
        ]),
    );
    assert_eq!(entries.len(), 4, "user, call, result, text");
}

/// Both frontends finalize a streamed turn through `finalize_turn`, not
/// `finalize_response` — so the ordering tests above, which drive
/// `finalize_response_state` directly, do not by themselves prove the
/// shipping path persists anything. This pins that wiring: the record
/// parked by `StreamChunk::TurnMessages` must survive `finalize_turn_state`.
///
/// Without it, the delegation could be dropped in a later refactor and
/// every test here would still pass while tool turns silently stopped
/// being persisted — which is exactly how AGE-247 arrived broken in the
/// merge that introduced this path.
#[test]
fn finalize_turn_persists_tool_round_trips_on_the_live_path() {
    let mut entries = vec![entry(Message::user("read both"), None)];

    let outcome = finalize_turn_state(
        &mut entries,
        Some(two_tool_turn()),
        "Let me look.\n\nBoth read.".to_string(),
        Vec::new(),
        None,
    );

    assert!(matches!(outcome, TurnOutcome::Persisted));

    let shape: Vec<&str> = messages(&entries)
        .iter()
        .map(|m| match m {
            Message::User { .. } if is_tool_result_message(m) => "result",
            Message::User { .. } => "user",
            Message::Assistant(_) if crate::services::is_tool_call_message(m) => "call",
            Message::Assistant(_) => "text",
            Message::System { .. } => "system",
        })
        .collect();
    assert_eq!(shape, ["user", "call", "result", "call", "result", "text"]);
    assert_pairs_intact(&entries);
}

/// A turn that produced neither text nor a trace is rolled back, and its
/// tool messages go with it: a dropped turn must not persist half a turn
/// (tool calls with no answer behind them).
#[test]
fn a_dropped_turn_persists_none_of_its_tool_messages() {
    let mut entries = vec![entry(Message::user("read both"), None)];

    let outcome = finalize_turn_state(
        &mut entries,
        Some(two_tool_turn()),
        String::new(),
        Vec::new(),
        None,
    );

    assert!(matches!(outcome, TurnOutcome::DroppedAndRolledBack(_)));
    assert!(
        entries.is_empty(),
        "the pending user entry is rolled back and no tool message is left behind"
    );
}

#[test]
fn persisted_tool_turns_round_trip_through_the_history_json() {
    let mut entries = vec![entry(Message::user("read both"), None)];
    finalize(&mut entries, Some(two_tool_turn()));

    let history: Vec<&Message> = messages(&entries);
    let json = serde_json::to_string(&history).unwrap();
    let reloaded = Conversation::deserialize_history(&json).unwrap();

    assert_eq!(reloaded.len(), entries.len());
    assert_eq!(
        serde_json::to_value(&reloaded).unwrap(),
        serde_json::to_value(&history).unwrap(),
        "tool calls and results must reload identically"
    );
    let reloaded_entries: Vec<MessageEntry> =
        reloaded.into_iter().map(|m| entry(m, None)).collect();
    assert_pairs_intact(&reloaded_entries);
}

/// The restore path is the compat parser's caller (AGE-369): a row whose
/// assistant content was written before the `type` tag existed opens.
#[test]
fn a_legacy_untagged_row_deserializes_through_the_restore_path() {
    let legacy = include_str!("../snapshots/legacy_untagged_history.json");

    let history = Conversation::deserialize_history(legacy).expect("a legacy row restores");

    assert_eq!(history.len(), 2);
}

#[test]
fn a_trailing_tool_call_without_a_result_is_not_persisted() {
    // A run cut off at its turn limit ends on a call rig never executed.
    let mut turn = two_tool_turn();
    turn.pop();
    turn.push(tool_call("call-3", None));

    let mut entries = vec![entry(Message::user("read both"), None)];
    finalize(&mut entries, Some(turn));

    assert_eq!(entries.len(), 6);
    assert!(!crate::services::is_tool_call_message(&entries[5].message));
    assert_pairs_intact(&entries);
}

#[test]
fn finalize_without_a_turn_record_persists_only_the_text() {
    let mut entries = vec![entry(Message::user("hi"), None)];
    finalize(&mut entries, None);
    assert_eq!(entries.len(), 2);
    assert!(matches!(entries[1].message, Message::Assistant(_)));

    // A record with no tool activity adds nothing either.
    let mut entries = vec![entry(Message::user("hi"), None)];
    finalize(
        &mut entries,
        Some(vec![Message::user("hi"), Message::assistant("hello")]),
    );
    assert_eq!(entries.len(), 2);
}

#[test]
fn regeneration_removes_the_whole_previous_turn() {
    let mut entries = vec![
        entry(Message::user("first"), None),
        entry(Message::assistant("1"), None),
        entry(Message::user("read both"), None),
    ];
    finalize(&mut entries, Some(two_tool_turn()));
    assert_eq!(entries.len(), 8);

    let (text, timestamp) = remove_last_turn_state(&mut entries).expect("an answer to remove");
    assert_eq!(text, "Let me look.\n\nBoth read.");
    assert_eq!(timestamp, Some(1_700_000_000));
    // Back to the user message that started the turn, ready to re-stream.
    assert_eq!(entries.len(), 3);
    assert!(is_user_text_message(&entries[2].message));
    assert!(matches!(entries[1].message, Message::Assistant(_)));
}

#[test]
fn regeneration_of_a_plain_turn_still_removes_one_message() {
    let mut entries = vec![
        entry(Message::user("hi"), None),
        entry(Message::assistant("hello"), None),
    ];
    assert_eq!(
        remove_last_turn_state(&mut entries),
        Some(("hello".to_string(), None))
    );
    assert_eq!(entries.len(), 1);

    // Nothing to remove when the last message is not an answer.
    assert_eq!(remove_last_turn_state(&mut entries), None);
}

#[test]
fn a_cloud_model_reads_as_a_name() {
    for (identifier, name) in [
        ("claude-sonnet-5-5", "Claude Sonnet 5.5"),
        ("anthropic/claude-opus-5-5", "Claude Opus 5.5"),
        ("qwen3-27b", "Qwen3 27B"),
        ("moonshotai/kimi-k2.6", "Kimi K2.6"),
        ("Claude Sonnet 5.5", "Claude Sonnet 5.5"),
    ] {
        assert_eq!(super::readable_model_name(identifier), name, "{identifier}");
    }
}

/// A mark written by `TriggeredMark::into_trace` is an empty `SystemTrace`
/// plus the mark, and `triggered_of` reads it back; an entry with no trace
/// has none (AGE-3407).
#[test]
fn triggered_of_reads_the_mark_of_a_conversation_entry() {
    use crate::models::message_types::{TriggeredMark, triggered_of};
    let mark = TriggeredMark {
        source: "github".to_string(),
        event_type: "push".to_string(),
        trust: "platform".to_string(),
    };
    let trace = mark.clone().into_trace();
    let mut entries = vec![entry(Message::user("plain"), None)];
    let with_trace = entry(Message::user("started"), trace.clone());
    entries.push(with_trace);
    assert_eq!(triggered_of(&entries[0]), None);
    assert_eq!(triggered_of(&entries[1]), Some(mark));
    let trace = trace.unwrap();
    assert!(trace["items"].as_array().unwrap().is_empty());
    assert!(trace.get("total_duration").is_some());
    assert!(trace.get("active_tool_index").is_some());
}

fn history_entries() -> Vec<MessageEntry> {
    let mut entries: Vec<MessageEntry> = (0..6)
        .map(|i| MessageEntry {
            message: if i % 2 == 0 {
                Message::user(format!("u{i}"))
            } else {
                Message::assistant(format!("a{i}"))
            },
            system_trace: Some(serde_json::json!({ "n": i })),
            attachment_paths: vec![],
            timestamp: Some(100 + i as i64),
            feedback: None,
        })
        .collect();
    entries.push(MessageEntry {
        message: Message::user("late"),
        system_trace: None,
        attachment_paths: vec![PathBuf::from("late.png")],
        timestamp: Some(42),
        feedback: None,
    });
    entries
}

#[test]
fn replace_history_state_keeps_entries_added_after_the_copy() {
    let mut entries = history_entries();
    let mut new_history = vec![Message::user("summary")];
    new_history.extend(entries[3..6].iter().map(|e| e.message.clone()));
    replace_history_state(&mut entries, new_history, 3);

    assert_eq!(entries.len(), 5);
    assert!(same_message(&entries[0].message, &Message::user("summary")));
    assert_eq!(entries[0].timestamp, None);
    assert!(entries[0].system_trace.is_none());
    assert!(entries[0].attachment_paths.is_empty());
    for (k, i) in (3..6).enumerate() {
        assert_eq!(entries[k + 1].timestamp, Some(100 + i as i64));
        assert_eq!(
            entries[k + 1].system_trace,
            Some(serde_json::json!({ "n": i }))
        );
    }
    let last = entries.last().unwrap();
    assert_eq!(last.timestamp, Some(42));
    assert_eq!(last.attachment_paths, vec![PathBuf::from("late.png")]);
}

#[test]
fn replace_history_state_with_empty_history_clears_entries() {
    let mut entries = history_entries();
    replace_history_state(&mut entries, Vec::new(), 0);
    assert!(entries.is_empty());
}

#[test]
fn replace_history_state_clamps_a_tail_start_past_the_end() {
    let mut entries = history_entries();
    replace_history_state(&mut entries, vec![Message::user("summary")], 99);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].timestamp, None);
}

const RIG_042_HISTORY: &str = include_str!("../snapshots/rig042_history.json");

/// A row holding the rig 0.42 fixture, with one distinct marker per original
/// message in each metadata array.
fn rig_042_row() -> ConversationData {
    let mut data = populated_snapshot().to_data().expect("the row serializes");
    data.message_history = RIG_042_HISTORY.to_string();
    let n = 8;
    let traces: Vec<Option<serde_json::Value>> = (0..n)
        .map(|i| Some(serde_json::json!({ "marker": i })))
        .collect();
    let attachments: Vec<Vec<PathBuf>> = (0..n)
        .map(|i| vec![PathBuf::from(format!("/tmp/att{i}.png"))])
        .collect();
    let timestamps: Vec<Option<i64>> = (0..n).map(|i| Some(1_000 + i as i64)).collect();
    let feedback: Vec<Option<MessageFeedback>> = (0..n)
        .map(|i| (i == 6).then_some(MessageFeedback::ThumbsUp))
        .collect();
    data.system_traces = serde_json::to_string(&traces).unwrap();
    data.attachment_paths = serde_json::to_string(&attachments).unwrap();
    data.message_timestamps = serde_json::to_string(&timestamps).unwrap();
    data.message_feedback = serde_json::to_string(&feedback).unwrap();
    data
}

#[test]
fn an_upgraded_history_keeps_each_messages_own_metadata() {
    let entries = snapshot::entries_of(&rig_042_row()).expect("the row loads");
    assert_eq!(entries.len(), 7, "the reasoning-only turn is gone");

    // Surviving messages carry the marker of their original index.
    let originals = [0, 1, 2, 3, 4, 6, 7];
    for (entry, original) in entries.iter().zip(originals) {
        assert_eq!(
            entry.system_trace,
            Some(serde_json::json!({ "marker": original }))
        );
        assert_eq!(entry.timestamp, Some(1_000 + original as i64));
        assert_eq!(
            entry.attachment_paths,
            vec![PathBuf::from(format!("/tmp/att{original}.png"))]
        );
    }

    let answer = &entries[5];
    assert!(
        serde_json::to_string(&answer.message)
            .unwrap()
            .contains("The file says hello.")
    );
    assert_eq!(
        answer.system_trace,
        Some(serde_json::json!({ "marker": 6 }))
    );
    assert_eq!(answer.timestamp, Some(1_006));
    assert_eq!(answer.feedback, Some(MessageFeedback::ThumbsUp));
    assert!(entries.iter().filter(|e| e.feedback.is_some()).count() == 1);
}

#[test]
fn an_upgraded_row_with_empty_metadata_still_loads() {
    let mut data = rig_042_row();
    data.system_traces = "[]".into();
    data.attachment_paths = "[]".into();
    data.message_timestamps = "[]".into();
    data.message_feedback = "[]".into();
    let entries = snapshot::entries_of(&data).expect("the row loads");
    assert_eq!(entries.len(), 7);
    assert!(entries.iter().all(|e| e.system_trace.is_none()
        && e.attachment_paths.is_empty()
        && e.timestamp.is_none()
        && e.feedback.is_none()));
}
