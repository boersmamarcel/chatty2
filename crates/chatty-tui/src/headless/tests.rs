//! Tests for headless-mode helpers (kept separate so the production code
//! file is easier to navigate).

// `super::*` already covers the helper modules: `headless/mod.rs` glob-imports
// `answer_file`, `recovery` and `tool_format`, and a child module sees its
// parent's bindings. Naming them again here was redundant.
use super::*;

use chatty_core::models::message_types::{ExecutionEngine, ToolSource};
use std::collections::BTreeSet;

use crate::engine::{ToolCallInfo, ToolCallState};

#[test]
fn formats_tool_call_with_pretty_json_and_error_output() {
    let tc = ToolCallInfo {
        id: "call-1".to_string(),
        name: "shell_execute".to_string(),
        input: r#"{"command":"pwd"}"#.to_string(),
        output: Some("No such file or directory".to_string()),
        state: ToolCallState::Error,
        source: ToolSource::Local,
        execution_engine: Some(ExecutionEngine::Shell),
    };

    assert_eq!(
        format_tool_call_lines(&tc),
        vec![
            "  [tool: shell_execute] [shell (local)] ✗ failed".to_string(),
            "    input".to_string(),
            "      {".to_string(),
            r#"        "command": "pwd""#.to_string(),
            "      }".to_string(),
            "    error".to_string(),
            "      No such file or directory".to_string(),
        ]
    );
}

/// AGE-401: a delegation is logged like any other tool, input at the start
/// and output at the end, so a chain can be audited from the leader's log.
#[test]
fn logs_a_delegation_with_its_input_and_output() {
    use chatty_core::tools::invoke_agent_tool::InvokeAgentProgress;

    let mut agent = DelegatedAgents::default();
    let started = format_delegation_lines(
        &InvokeAgentProgress::Started {
            agent_name: "local-coder".to_string(),
            prompt: "Fix the overdraft bug.".to_string(),
            source: ToolSource::Local,
        },
        &mut agent,
    );
    assert_eq!(
        started,
        vec![
            String::new(),
            "  [agent: local-coder] [local] ⟳ running".to_string(),
            "    input".to_string(),
            "      Fix the overdraft bug.".to_string(),
        ]
    );
    assert!(
        format_delegation_lines(&InvokeAgentProgress::Text("✓ read_file".into()), &mut agent)
            .is_empty(),
        "the worker's own progress is its stderr's, not repeated here"
    );
    let finished = format_delegation_lines(
        &InvokeAgentProgress::Finished {
            success: false,
            result: Some("⚠️ Agent 'local-coder' reported failure".to_string()),
            usage: Vec::new(),
        },
        &mut agent,
    );
    assert_eq!(
        finished,
        vec![
            String::new(),
            "  [agent: local-coder] ✗ failed".to_string(),
            "    error".to_string(),
            "      ⚠️ Agent 'local-coder' reported failure".to_string(),
        ]
    );
    assert!(agent.is_empty(), "the finish line consumes the name");
}

/// AGE-136: the headless trace shows the approval and the plan as their own
/// blocks, not only tool headers.
#[test]
fn formats_the_approval_block_and_its_verdict() {
    let approval = crate::engine::ApprovalInfo {
        id: "a1".to_string(),
        command: "rm -rf build".to_string(),
        is_sandboxed: false,
        decision: None,
        asker: None,
    };
    assert_eq!(
        format_approval_requested(&approval),
        "  ? Approve [host] rm -rf build"
    );
    assert_eq!(format_approval_resolved(true), "  ✓ allowed");
    assert_eq!(format_approval_resolved(false), "  ✗ denied");
}

/// AGE-751: the headless trace names a relayed approval's asker outside the
/// command, not folded into it.
#[test]
fn formats_a_relayed_approvals_asker_outside_the_command() {
    let approval = crate::engine::ApprovalInfo {
        id: "a1".to_string(),
        command: "[shell] echo hi".to_string(),
        is_sandboxed: false,
        decision: None,
        asker: Some(chatty_tool_api::execution_approval_store::ApprovalAsker {
            agent: "kit-coder-0".to_string(),
            chain: vec!["root".into(), "kit-lead".into(), "kit-coder".into()],
        }),
    };
    assert_eq!(
        format_approval_requested(&approval),
        "  ? Approve [host] [shell] echo hi (asked by kit-coder-0 via root \u{203a} kit-lead \u{203a} kit-coder)"
    );
}

#[test]
fn formats_the_plan_card_after_a_todo_result() {
    let snapshot: chatty_core::services::AgentTaskSnapshot = serde_json::from_str(
        r#"{"goal":"ship","todos":[{"id":"t1","title":"Read it","description":"","status":"done"},{"id":"t2","title":"Write it","description":"","status":"in_progress"}],"write_todos_called":true,"verified":false,"evidence":[]}"#,
    )
    .unwrap();
    let lines = format_plan_lines(&snapshot);
    assert!(lines[0].starts_with("  ▣ Plan"), "{lines:?}");
    assert!(lines[0].ends_with("1/2"), "{lines:?}");
    assert!(lines[1].contains("Read it"), "{lines:?}");
    assert!(lines[2].contains("Write it"), "{lines:?}");
    assert_eq!(lines.len(), 3);
}

#[test]
fn keeps_plain_text_payload_lines() {
    assert_eq!(
        tool_payload_lines("stdout line 1\nstderr line 2\n"),
        vec!["stdout line 1".to_string(), "stderr line 2".to_string(),]
    );
}

#[test]
fn detects_answer_file_requirement() {
    assert!(prompt_requires_answer_file(&[
        "write ONLY the final answer to `/app/answer.txt`",
        ""
    ]));
    assert!(prompt_requires_answer_file(&[
        "Create ANSWER.TXT once you are done",
        ""
    ]));
    assert!(!prompt_requires_answer_file(&[
        "Explain the result in the terminal",
        ""
    ]));
}

#[test]
fn detects_answer_file_requirement_from_preamble_only() {
    // AGE evidence: the instruction to write /app/answer.txt sometimes
    // arrives via --preamble rather than --message; detection must look at
    // both instead of only the message.
    assert!(prompt_requires_answer_file(&[
        "What is the total revenue?",
        "You are FinanceAgent. Write your final answer to /app/answer.txt."
    ]));
    assert!(!prompt_requires_answer_file(&[
        "What is the total revenue?",
        "You are FinanceAgent. Be concise."
    ]));
}

#[test]
fn tool_budget_stop_only_applies_to_answer_file_tasks() {
    assert!(!prompt_requires_answer_file(&["Explain the result", ""]));
}

/// The exploration budget follows the run's turn cap: GAIA runs at 50
/// turns were cut at 16 tool results while still exploring (one needed ~27
/// calls to reach its API answer).
#[test]
fn answer_file_tool_budget_scales_with_the_turn_cap() {
    assert_eq!(answer_file_tool_budget(50), 40, "80 % of a 50-turn cap");
    assert_eq!(answer_file_tool_budget(30), 24);
    assert_eq!(answer_file_tool_budget(51), 41, "rounds up");
    assert_eq!(
        answer_file_tool_budget(10),
        MIN_ANSWER_FILE_TOOL_RESULTS_BEFORE_FINALIZATION,
        "a small cap ends through TurnBudget first; the budget keeps its floor"
    );
    assert_eq!(
        answer_file_tool_budget(0),
        UNCAPPED_ANSWER_FILE_TOOL_RESULTS_BEFORE_FINALIZATION
    );
    const {
        assert!(UNCAPPED_ANSWER_FILE_TOOL_RESULTS_BEFORE_FINALIZATION > 16);
        // Stops after TurnBudget's 75 % wrap-up note, not before it.
        assert!(ANSWER_FILE_TOOL_BUDGET_PERCENT > 75);
    }
}

fn failed_tool(name: &str, output: &str) -> ToolCallInfo {
    ToolCallInfo {
        id: "t1".to_string(),
        name: name.to_string(),
        input: "{}".to_string(),
        output: Some(output.to_string()),
        state: ToolCallState::Error,
        source: ToolSource::Local,
        execution_engine: None,
    }
}

/// A single `read_file` outside the workspace used to count toward the
/// 3-failure budget and trip finalization; the harness's own policy saying
/// no is not the model being stuck.
#[test]
fn sandbox_and_path_policy_refusals_are_not_counted_as_failures() {
    let refused = failed_tool(
        "read_file",
        "Error: read_file: Access denied: path '/etc/passwd' is outside the workspace root",
    );
    assert!(tool_result_looks_failed(&refused));
    assert!(tool_result_is_policy_refusal(&refused));

    let crashed = failed_tool("shell_execute", "Traceback (most recent call last): ...");
    assert!(tool_result_looks_failed(&crashed));
    assert!(!tool_result_is_policy_refusal(&crashed));
    const { assert!(MAX_FAILED_TOOL_RESULTS_BEFORE_FINALIZATION > 3) };
}

/// "not allowed" is ordinary program and page text; matching it hid real
/// failures from the failure budget. Only the harness's own refusal of a
/// non-command tool is exempt.
#[test]
fn program_output_that_says_not_allowed_is_still_a_failure() {
    for (name, output) in [
        (
            "execute_code",
            "Traceback (most recent call last):\nValueError: negative dimensions are not allowed",
        ),
        (
            "shell_execute",
            "{\"exit_code\": 22, \"stdout\": \"405 Method Not Allowed\"}",
        ),
        (
            "shell_execute",
            "{\"exit_code\": 1, \"stderr\": \"Access denied: path '/x' is outside the workspace root\"}",
        ),
        ("fetch", "Error: fetch: HTTP 405 Method Not Allowed"),
    ] {
        let tc = failed_tool(name, output);
        assert!(tool_result_looks_failed(&tc), "{name}: {output}");
        assert!(!tool_result_is_policy_refusal(&tc), "{name}: {output}");
    }
    for refusal in [
        "Error: write_file: Output path '/etc/x' is outside the workspace directory",
        "Error: list_directory: Access denied: glob pattern '/**' is outside the workspace root",
        "Error: query_data: Path not allowed: /etc/data.csv",
    ] {
        assert!(
            tool_result_is_policy_refusal(&failed_tool("read_file", refusal)),
            "{refusal}"
        );
    }
}

/// `python3 count.py; echo -n 5 > /app/answer.txt` wrote 5 while the script
/// printed 7: a command-written answer earns one more model turn, then the
/// next tool result stops the run. Dedicated writes stop at once.
#[test]
fn a_command_written_answer_gets_one_more_turn_and_dedicated_writes_stop_at_once() {
    let is_command = |name: &str| COMMAND_TOOLS.contains(&name);
    assert_eq!(
        answer_file_stop(false, is_command("shell_execute")),
        AnswerFileStop::AfterNextTurn
    );
    assert_eq!(
        answer_file_stop(false, is_command("execute_code")),
        AnswerFileStop::AfterNextTurn
    );
    assert_eq!(
        answer_file_stop(true, is_command("shell_execute")),
        AnswerFileStop::Now,
        "the grace turn is given once; its rewrite then ends the run"
    );
    for dedicated in ["final_answer", "write_file", "apply_diff"] {
        assert_eq!(
            answer_file_stop(false, is_command(dedicated)),
            AnswerFileStop::Now,
            "{dedicated}"
        );
    }
}

#[test]
fn the_finalization_prompt_asks_for_an_answer_from_gathered_evidence() {
    let prompt = build_answer_file_finalization_prompt("Task:\nHow many?", None);
    assert!(prompt.contains("evidence you have gathered"));
    assert!(prompt.contains("one quick check"));
    assert!(!prompt.contains("Do not keep researching"));
    assert!(prompt.contains("How many?"));
}

#[test]
fn normalizes_acronym_letter_answer_from_prompt() {
    let prompt = r#"What does "R" stand for in the three core policies?"#;
    assert_eq!(
        normalize_answer_for_prompt("original research", prompt),
        "research"
    );
    assert_eq!(
        normalize_answer_for_prompt("No original research", prompt),
        "research"
    );
}

#[test]
fn does_not_normalize_research_without_letter_prompt() {
    assert_eq!(
        normalize_answer_for_prompt("original research", "Which policy was violated?"),
        "original research"
    );
}

#[test]
fn strips_stray_sentence_period_from_short_answer_file_answers() {
    let prompt = "Write ONLY the final answer to `/app/answer.txt`. The answer should be a single, short string.";
    assert_eq!(
        normalize_answer_for_prompt("Extremely.", prompt),
        "Extremely"
    );
    assert_eq!(normalize_answer_for_prompt("U.S.", prompt), "U.S.");
    assert_eq!(normalize_answer_for_prompt("3.14", prompt), "3.14");
}

#[test]
fn extracts_labeled_answer_candidate() {
    assert_eq!(
        candidate_from_line(
            "Best: NexPay = 0.63",
            "Write answer in scheme:fee format to /app/answer.txt",
            true
        )
        .as_deref(),
        Some("NexPay:0.63")
    );
    assert_eq!(
        candidate_from_line("Final answer: Not Applicable", "write answer.txt", true).as_deref(),
        Some("Not Applicable")
    );
}

#[test]
fn rejects_verbose_or_error_candidates() {
    assert!(candidate_from_line("Error: something failed", "answer.txt", false).is_none());
    assert!(
        candidate_from_line(
            "Best: this is a long explanatory sentence with far too many words to be a scalar",
            "answer.txt",
            true
        )
        .is_none()
    );
    assert!(
            candidate_from_line(
                "Best: Practices for Choosing an ACI",
                "Answer must be just the selected card scheme and the associated cost rounded to 2 decimals in this format: {card_scheme}:{fee}",
                true
            )
            .is_none()
        );
    assert!(
        candidate_from_line(
            "Merchant characteritics include",
            "Answer must be just the fee rounded to 2 decimals.",
            false
        )
        .is_none()
    );
    assert_eq!(
        candidate_from_line(
            "0.0",
            "Answer must be just the fee rounded to 2 decimals.",
            false
        )
        .as_deref(),
        Some("0.0")
    );
}

#[test]
fn answer_fallback_only_uses_candidate_source_tools() {
    assert!(is_candidate_source_tool("execute_code"));
    assert!(is_candidate_source_tool("query_data"));
    assert!(!is_candidate_source_tool("doc_retriever"));
    assert!(!is_candidate_source_tool("read_file"));
}

#[test]
fn inferred_answer_fallback_is_opt_in() {
    // The default must be conservative because unverified candidates can be
    // worse than a missing answer file. Strictly formatted answer-file tasks
    // are safe enough to salvage because candidates must match the format.
    assert!(!prompt_has_strict_answer_format("write answer.txt"));
    assert!(prompt_has_strict_answer_format(
        "Answer must be just the selected card scheme and the associated cost rounded to 2 decimals in this format: {card_scheme}:{fee}"
    ));
    assert!(candidate_matches_prompt_format(
        "NexPay:0.63",
        "format: {card_scheme}:{fee}"
    ));
    assert!(!candidate_matches_prompt_format(
        "Practices for Choosing an ACI",
        "format: {card_scheme}:{fee}"
    ));
}

#[test]
fn extracts_known_paths_for_finalization() {
    let mut paths = BTreeSet::new();
    collect_paths_from_text(
        r#"{"path":"/app/data/payments.csv","note":"see data/merchant_data.json and ./manual.md"}"#,
        &mut paths,
    );
    assert!(paths.contains("/app/data/payments.csv"));
    assert!(paths.contains("data/merchant_data.json"));
}

/// AGE-497: the recovery prompt echoes rig's own `UnknownToolCall` message
/// (which already lists the available/allowed tools) rather than the
/// generic stream-error prompt.
#[test]
fn unknown_tool_call_recovery_prompt_echoes_the_rig_error_and_asks_for_a_real_tool() {
    let rig_message = "UnknownToolCall: model attempted to call unknown or disallowed tool \
                        `web_search`. Available tools: [\"search_web\"]. Allowed tools for \
                        this turn: [\"search_web\"]";
    let prompt = unknown_tool_call_recovery_prompt(rig_message);
    assert!(prompt.contains("web_search"));
    assert!(prompt.contains("search_web"));
    assert!(prompt.contains("exact name"));
}

/// The headless runner on its own (AGE-196): a turn runs with no engine
/// behind it, and the deferred-send gate `run_headless` relies on holds.
///
/// Driving `run_headless`'s own event loop end-to-end here would need a
/// mocked LLM stream; these pin the runner's contract directly, with a
/// real (network-free) `Conversation` on the session.
mod runner {
    use super::*;
    use crate::engine::{ChatEngineConfig, MessageRole};
    use crate::headless::runner::FINAL_PASS_TOOL_TURNS;
    use chatty_core::factories::agent_factory::{AgentBuildContext, AgentServices};
    use chatty_core::services::turn_budget::TurnBudget;
    use chatty_core::settings::models::execution_settings::ExecutionSettingsModel;
    use chatty_core::settings::models::models_store::{ModelConfig, ModelsModel};
    use chatty_core::settings::models::module_settings::ModuleSettingsModel;
    use chatty_core::settings::models::providers_store::{ProviderConfig, ProviderType};
    use std::sync::{Arc, Mutex};

    /// A runner around a real (network-free) `Conversation`. Ollama client
    /// construction is purely local, so this is safe in unit tests. The
    /// agent is built against the session's own store handles, as
    /// `init_conversation` does.
    async fn test_runner() -> (HeadlessRunner, mpsc::UnboundedReceiver<AppEvent>) {
        test_runner_with_team(None).await
    }

    async fn test_runner_with_team(
        team: Option<chatty_core::services::team::Team>,
    ) -> (HeadlessRunner, mpsc::UnboundedReceiver<AppEvent>) {
        let _ = chatty_core::init_repositories();
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let model_config = ModelConfig::new(
            "m1".to_string(),
            "Test Model".to_string(),
            ProviderType::Ollama,
            "llama3.2".to_string(),
        );
        let provider_config = ProviderConfig::new("Ollama".to_string(), ProviderType::Ollama);
        let mut runner = HeadlessRunner::new(
            ChatEngineConfig {
                model_config: model_config.clone(),
                provider_config: provider_config.clone(),
                execution_settings: ExecutionSettingsModel::default(),
                module_settings: ModuleSettingsModel::default(),
                broker: None,
                models: ModelsModel::default(),
                providers: Vec::new(),
                mcp_service: None,
                memory_service: None,
                search_settings: None,
                embedding_service: None,
                user_secrets: Vec::new(),
                remote_agents: Vec::new(),
                spec: chatty_core::agent_spec::AgentSpec::named("chatty"),
                team,
                runs_as_spec: false,
                is_sub_agent: true,
                services_loaded: true,
                surface: chatty_core::services::StreamSurface::Headless,
            },
            event_tx,
        );

        runner
            .session
            .create_conversation(
                "c1".to_string(),
                "New Chat".to_string(),
                &model_config,
                &provider_config,
                AgentBuildContext::from_services(AgentServices::default()),
            )
            .await
            .expect("conversation should build without network access");
        runner.is_ready = true;
        (runner, event_rx)
    }

    /// AGE-917: a lone headless agent and a team leader have no human to
    /// approve; a worker's approvals go up its broker, and a run a parent
    /// follows has its parent. The stderr line is printed once.
    /// AGE-1188: a headless run's own passes arrive as human turns, so the
    /// runner must keep the session from resetting `[swarm.rounds]` on them.
    #[tokio::test]
    async fn the_runner_does_not_reset_rounds_per_user_turn() {
        let (runner, _event_rx) = test_runner().await;
        assert!(!runner.session.rounds_per_user_turn());
    }

    #[tokio::test]
    async fn only_a_run_nobody_follows_is_unattended() {
        let (mut runner, _event_rx) = test_runner().await;
        assert!(runner.is_unattended());
        assert!(runner.note_unanswerable_approval());
        assert!(!runner.note_unanswerable_approval(), "once per run");

        runner.set_event_observer(Arc::new(|_| {}));
        assert!(!runner.is_unattended());
    }

    #[tokio::test]
    async fn a_turn_marks_its_approval_store_unattended_only_when_nobody_follows() {
        for (observed, unattended) in [(false, true), (true, false)] {
            let (mut runner, _event_rx) = test_runner().await;
            runner.scripted_turns = vec![answer_turn("done")].into();
            if observed {
                runner.set_event_observer(Arc::new(|_| {}));
            }
            runner.send_message("hi".into());
            assert_eq!(
                runner.session.execution_approvals().is_unattended(),
                unattended,
                "observed: {observed}"
            );
        }
    }

    /// AGE-196 acceptance: a headless turn runs on the session directly —
    /// no `ChatEngine`, no terminal state — and every event of it reaches
    /// the parent that delegated it, which since ADR-0011's C4 means the
    /// event observer a broker participant installs.
    #[tokio::test]
    async fn a_headless_turn_runs_on_the_session_and_reports_to_the_parent() {
        let (mut runner, mut event_rx) = test_runner().await;
        let observed: Arc<Mutex<Vec<chatty_core::session::SessionEvent>>> = Arc::default();
        let sink = observed.clone();
        runner.set_event_observer(Arc::new(move |event| {
            sink.lock().unwrap().push(event.clone())
        }));

        let input = runner
            .prepare_send("what is this?".to_string(), TurnKind::Human, true)
            .expect("runner is ready and idle");
        let scenario = chatty_core::services::scenarios()
            .into_iter()
            .find(|s| s.name == "tool_call_then_result")
            .expect("scenario exists");
        let turn = runner
            .session
            .begin_scripted_turn(input, scenario, runner.event_sink())
            .expect("turn starts");
        assert!(runner.is_streaming);
        turn.await;
        while let Ok(event) = event_rx.try_recv() {
            runner.handle_event(event);
        }

        assert!(!runner.is_streaming);
        let last = runner.transcript.messages.last().expect("assistant row");
        assert!(matches!(last.role, MessageRole::Assistant));
        assert_eq!(last.text(), "It is the readme.");
        assert!(runner.transcript.tool_call("call-1").is_some());
        assert_eq!(runner.session.conversation().unwrap().messages().len(), 2);

        let events = observed.lock().unwrap();
        assert!(matches!(
            events.first(),
            Some(chatty_core::session::SessionEvent::TurnStarted)
        ));
        assert!(matches!(
            events.last(),
            Some(chatty_core::session::SessionEvent::TurnEnded)
        ));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, chatty_core::session::SessionEvent::ToolCallResult { id, .. } if id == "call-1"))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, chatty_core::session::SessionEvent::Text(_))),
            "the observer sees the answer too — the broker maps it to artifact              chunks, which is what lets a parent stream a delegated answer"
        );
    }

    /// AGE-407: a `--team` leader's first *human* turn opens with
    /// "read_skill <skill> and follow it"; the next one does not, and a
    /// protocol follow-up never does — one arriving before the human turn
    /// neither carries the instruction nor consumes it.
    #[tokio::test]
    async fn a_team_leaders_first_human_turn_opens_with_the_skill_instruction() {
        let team = crate::team_fixture::load();
        let (mut runner, _event_rx) = test_runner_with_team(Some(team)).await;
        let text = |input: &chatty_core::session::TurnInput| -> String {
            input
                .contents
                .iter()
                .filter_map(|c| match c {
                    rig_core::message::UserContent::Text(t) => Some(t.text.clone()),
                    _ => None,
                })
                .collect()
        };

        let follow_up = runner
            .prepare_send(
                "Agent protocol follow-up: call verify_completion.".to_string(),
                TurnKind::ProtocolFollowUp,
                false,
            )
            .expect("runner is ready and idle");
        assert_eq!(
            follow_up.kind,
            chatty_core::session::TurnKind::ProtocolFollowUp
        );
        assert_eq!(
            text(&follow_up),
            "Agent protocol follow-up: call verify_completion.",
            "a follow-up never carries the instruction"
        );

        runner.is_streaming = false;
        let first = runner
            .prepare_send("Fix the overdraft bug.".to_string(), TurnKind::Human, true)
            .expect("runner is idle again");
        assert_eq!(first.kind, chatty_core::session::TurnKind::Human);
        assert_eq!(
            text(&first),
            "read_skill coder-reviewer and follow it.\n\nFix the overdraft bug."
        );
        let user_row = runner
            .transcript
            .messages
            .iter()
            .rev()
            .find(|m| matches!(m.role, MessageRole::User))
            .expect("the user row");
        assert_eq!(
            user_row.text(),
            text(&first),
            "the transcript shows what the model was asked"
        );

        runner.is_streaming = false;
        let second = runner
            .prepare_send("And the tests?".to_string(), TurnKind::Human, true)
            .expect("runner is idle again");
        assert_eq!(text(&second), "And the tests?");
    }

    /// AGE-441: a `--team` leader shares the workspace with its workers, so
    /// the task's answer file appearing on disk is a worker's result — the
    /// leader's turn goes on to whatever its protocol says comes next (a
    /// second delegation, a REVISE loop) instead of stopping on the spot as a
    /// lone agent would.
    #[tokio::test]
    async fn a_team_leader_keeps_going_when_a_worker_writes_the_answer_file() {
        let workspace = tempfile::tempdir().expect("a workspace");
        let team = crate::team_fixture::load();
        let (mut leader, _event_rx) = test_runner_with_team(Some(team)).await;
        leader.execution_settings.workspace_dir =
            Some(workspace.path().to_string_lossy().into_owned());
        assert!(
            leader.is_team_leader(),
            "the role comes from the team config"
        );
        assert!(!answer_file_exists(&leader));
        assert!(!stops_on_answer_file(&leader, true, true));

        // The first worker's `final_answer` lands in the shared workspace
        // while the leader is still waiting on its `invoke_agent` result.
        std::fs::write(workspace.path().join("answer.txt"), "42").unwrap();
        assert!(answer_file_exists(&leader));
        assert!(
            !stops_on_answer_file(&leader, true, true),
            "a worker's answer file must not end the leader's turn"
        );
    }

    /// AGE-441 regression: a lone `--headless` agent (and a worker, which
    /// runs without `--team`) still stops the moment the task's answer file
    /// exists after one of its own tool calls — and only on tasks that use
    /// the answer-file convention at all.
    #[tokio::test]
    async fn a_lone_agent_still_stops_once_its_answer_file_exists() {
        let workspace = tempfile::tempdir().expect("a workspace");
        let (mut lone, _event_rx) = test_runner().await;
        lone.execution_settings.workspace_dir =
            Some(workspace.path().to_string_lossy().into_owned());
        assert!(!lone.is_team_leader());
        assert!(!stops_on_answer_file(&lone, true, false), "no file yet");

        std::fs::write(workspace.path().join("answer.txt"), "42").unwrap();
        assert!(stops_on_answer_file(&lone, true, false));
        assert!(
            !stops_on_answer_file(&lone, false, true),
            "a task that never asked for an answer file is not stopped by one"
        );
    }

    /// A transport that is never called: what makes a runner a worker.
    struct NoCalls;

    #[async_trait::async_trait]
    impl chatty_fabric::Transport for NoCalls {
        async fn call(
            &self,
            req: chatty_fabric::CallRequest,
        ) -> Result<chatty_fabric::CallStream, chatty_fabric::CallError> {
            Err(chatty_fabric::CallError::UnknownAgent(format!("{req:?}")))
        }
    }

    /// AGE-853: `best_of` runs several workers on one task in one workspace.
    /// A sibling's answer file must not end a worker's run; the worker stops
    /// once a tool call of its own names the answer file.
    #[tokio::test]
    async fn a_worker_stops_on_its_own_answer_file_only() {
        let workspace = tempfile::tempdir().expect("a workspace");
        let (mut worker, _event_rx) = test_runner().await;
        worker.execution_settings.workspace_dir =
            Some(workspace.path().to_string_lossy().into_owned());
        worker.set_fabric_transport(std::sync::Arc::new(NoCalls), "root".to_string());
        assert!(worker.is_worker());

        std::fs::write(workspace.path().join("answer.txt"), "41").unwrap();
        assert!(
            !stops_on_answer_file(&worker, true, false),
            "a sibling wrote it: keep going"
        );
        assert!(
            stops_on_answer_file(&worker, true, true),
            "its own write of the answer file ends the run"
        );
    }

    /// AGE-452: a `--team` leader has no `event_observer` of its own —
    /// nothing upstream to relay a clarification to, whether the question is
    /// the leader's own `ask_user` call or one AGE-306 relayed up from a
    /// delegated worker's. `cancel_all()` would hard-fail whichever turn
    /// asked it (the "Clarification cancelled" error), so the leader must
    /// answer it with a default instead. This spawns a real
    /// `request_clarification` call against the leader's own store — the
    /// same call a worker's relayed question or the leader's own `ask_user`
    /// tool makes — and drives the resulting event through `handle_event`
    /// exactly as `run_headless` would.
    #[tokio::test]
    async fn a_team_leaders_clarification_is_answered_not_cancelled() {
        let team = crate::team_fixture::load();
        let (mut leader, _event_rx) = test_runner_with_team(Some(team)).await;
        assert!(leader.is_team_leader());

        let pending = leader.session.approval_handles().pending_clarifications;
        let question = chatty_core::models::clarification_store::ClarifyingQuestion {
            id: "q1".to_string(),
            question: "Which database?".to_string(),
            options: vec![],
        };
        let waiter = tokio::spawn({
            let pending = pending.clone();
            let question = question.clone();
            async move {
                chatty_core::models::clarification_store::request_clarification(
                    &pending,
                    vec![question],
                )
                .await
            }
        });

        // Learned the way a unit test outside chatty-core has to: poll the
        // store rather than install a notifier (only `AgentSession`'s own
        // turn machinery can do that — see `ClarificationStore::pending_ids`).
        let id = loop {
            if let Some(id) = leader
                .session
                .clarifications()
                .pending_ids()
                .into_iter()
                .next()
            {
                break id;
            }
            tokio::task::yield_now().await;
        };

        leader.handle_event(AppEvent::ClarificationRequested {
            id,
            questions: vec![question],
        });

        let answers = waiter
            .await
            .unwrap()
            .expect("a --team leader must answer a clarification, not cancel it");
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].id, "q1");
        assert!(
            answers[0].custom,
            "a canned default is not one of the question's pre-made options"
        );
    }

    /// AGE-452 regression: a lone `--headless` agent (no `--team`, no
    /// parent) keeps the pre-existing behavior — nobody can answer it, so
    /// the tool is unblocked with an error rather than a canned default.
    #[tokio::test]
    async fn a_lone_agents_clarification_is_still_cancelled() {
        let (mut lone, _event_rx) = test_runner().await;
        assert!(!lone.is_team_leader());

        let pending = lone.session.approval_handles().pending_clarifications;
        let question = chatty_core::models::clarification_store::ClarifyingQuestion {
            id: "q1".to_string(),
            question: "Which database?".to_string(),
            options: vec![],
        };
        let waiter = tokio::spawn({
            let pending = pending.clone();
            async move {
                chatty_core::models::clarification_store::request_clarification(
                    &pending,
                    vec![question],
                )
                .await
            }
        });

        let id = loop {
            if let Some(id) = lone
                .session
                .clarifications()
                .pending_ids()
                .into_iter()
                .next()
            {
                break id;
            }
            tokio::task::yield_now().await;
        };

        lone.handle_event(AppEvent::ClarificationRequested {
            id,
            questions: vec![
                chatty_core::models::clarification_store::ClarifyingQuestion {
                    id: "q1".to_string(),
                    question: "Which database?".to_string(),
                    options: vec![],
                },
            ],
        });

        let err = waiter.await.unwrap().unwrap_err();
        assert!(err.to_string().contains("cancelled"), "got: {err}");
    }

    /// T3/AGE-242: `stop_stream()` only sets the cancel flag, so a
    /// `send_message()` right after it is refused; the deferred-send pattern
    /// in `run_headless` holds the prompt until the cancellation completes.
    #[tokio::test]
    async fn send_message_right_after_stop_stream_is_refused_but_succeeds_once_cancelled() {
        let (mut runner, _event_rx) = test_runner().await;

        runner.send_message("first turn".to_string());
        assert!(runner.is_streaming);
        let messages_after_first_send = runner.transcript.messages.len();

        runner.stop_stream();
        runner.send_message("queued pivot prompt".to_string());
        assert_eq!(
            runner.transcript.messages.len(),
            messages_after_first_send,
            "send_message must no-op while is_streaming is still true"
        );

        runner.handle_event(AppEvent::StreamCancelled);
        runner.handle_event(AppEvent::StreamCompleted);
        assert!(!runner.is_streaming);

        runner.send_message("queued pivot prompt".to_string());
        assert!(
            runner.transcript.messages.len() > messages_after_first_send,
            "send_message must succeed once the cancellation has completed"
        );
    }

    /// AGE-1316: the sender says what a turn is, not how its text starts.
    #[tokio::test]
    async fn a_persons_text_that_starts_like_a_follow_up_is_a_human_turn() {
        let (mut runner, mut event_rx) = test_runner().await;
        runner.scripted_turns = vec![answer_turn("on it")].into();
        let kinds = runner.scripted_kinds.clone();
        runner.send_message("DEADLINE: Friday, fix the login".to_string());
        finish_turn(&mut runner, &mut event_rx).await;
        assert_eq!(*kinds.lock().unwrap(), [TurnKind::Human]);
    }

    /// AGE-1316: the loop pivot, the deadline and the announced-step nudge
    /// are shown in the transcript but are follow-ups; the progress check's
    /// nudge keeps the kind `Human`.
    #[tokio::test]
    async fn chattys_own_messages_are_follow_ups_and_the_progress_nudge_is_human() {
        let (mut runner, mut event_rx) = test_runner().await;
        runner.scripted_turns = vec![
            answer_turn("a"),
            answer_turn("b"),
            answer_turn("c"),
            answer_turn("d"),
        ]
        .into();
        let kinds = runner.scripted_kinds.clone();
        let sent = |runner: &mut HeadlessRunner, send: &dyn Fn(&mut HeadlessRunner)| {
            let before = runner.transcript.messages.len();
            send(runner);
            assert!(
                runner.transcript.messages.len() > before,
                "shown in the transcript"
            );
        };
        sent(&mut runner, &|r| {
            r.send_message_as(
                "LOOP DETECTED: change approach".to_string(),
                TurnKind::ProtocolFollowUp,
            )
        });
        finish_turn(&mut runner, &mut event_rx).await;
        sent(&mut runner, &|r| {
            r.send_shown_follow_up("DEADLINE: wrap up".to_string())
        });
        finish_turn(&mut runner, &mut event_rx).await;
        sent(&mut runner, &|r| {
            r.send_shown_follow_up(ANNOUNCED_STEP_NUDGE.to_string())
        });
        finish_turn(&mut runner, &mut event_rx).await;
        sent(&mut runner, &|r| {
            r.send_message_as(
                "PROGRESS CHECK: change approach".to_string(),
                TurnKind::Human,
            )
        });
        finish_turn(&mut runner, &mut event_rx).await;
        assert_eq!(
            *kinds.lock().unwrap(),
            [
                TurnKind::ProtocolFollowUp,
                TurnKind::ProtocolFollowUp,
                TurnKind::ProtocolFollowUp,
                TurnKind::Human
            ]
        );
    }

    /// Let the running turn end: feed its events to the runner until
    /// `StreamCompleted` clears `is_streaming`, then wait for its task, so
    /// the session no longer holds the turn when the next one is sent.
    async fn finish_turn(
        runner: &mut HeadlessRunner,
        event_rx: &mut mpsc::UnboundedReceiver<AppEvent>,
    ) {
        while runner.is_streaming {
            let event = event_rx.recv().await.expect("turn events");
            runner.handle_event(event);
        }
        runner.settle_turn(std::time::Duration::from_secs(10)).await;
    }

    /// `n` model calls that each made one tool call, as the runner sees them.
    fn spend_tool_turns(runner: &mut HeadlessRunner, n: usize) {
        for i in 0..n {
            runner.handle_event(AppEvent::ToolCallStarted {
                id: format!("call_{i}"),
                name: "shell_execute".into(),
            });
            runner.handle_event(AppEvent::ToolCallResult {
                id: format!("call_{i}"),
                result: "ok".into(),
            });
        }
    }

    /// The 76-minute run: `--max-agent-turns 50`, yet 101 shell calls,
    /// because every follow-up pass got a fresh 50. Across the first pass,
    /// stall resumes, pivots and finalizations that each spend all they are
    /// given, the run stays within `max_agent_turns + FINAL_PASS_TOOL_TURNS`.
    #[tokio::test]
    async fn follow_up_passes_share_the_runs_turn_budget() {
        let (mut runner, _event_rx) = test_runner().await;
        runner.execution_settings.max_agent_turns = 50;

        let first = runner.pass_turn_budget(false);
        assert_eq!(first, TurnBudget::run_share(50, 50, 0));
        let mut total = 0;
        let mut past_ceiling = 0;
        for final_pass in [false, false, false, true, false, true, true] {
            let budget = runner.pass_turn_budget(final_pass);
            if final_pass {
                assert!(budget.tool_turns() <= FINAL_PASS_TOOL_TURNS);
            }
            // The first of these is the first pass: it gets the whole run.
            if total == 0 {
                assert_eq!(budget, first);
            }
            if runner.tool_turns_spent >= 50 + FINAL_PASS_TOOL_TURNS {
                // Past the ceiling only a finalization gets a tool turn:
                // the one it needs for `final_answer`.
                assert_eq!(budget.tool_turns(), usize::from(final_pass));
                if final_pass {
                    past_ceiling += 1;
                }
            }
            spend_tool_turns(&mut runner, budget.tool_turns());
            total += budget.tool_turns();
        }
        assert_eq!(runner.tool_turns_spent, total);
        assert_eq!(past_ceiling, 3);
        assert_eq!(total, 50 + FINAL_PASS_TOOL_TURNS + past_ceiling);
        assert_eq!(
            runner.pass_turn_budget(false),
            TurnBudget::run_share(0, 50, total),
            "a spent run still gets its tool-free last word, and no tools"
        );
    }

    /// A follow-up after a partly spent pass gets what is left; one after a
    /// nearly spent pass still gets the floor, so it can write the answer.
    #[tokio::test]
    async fn a_follow_up_gets_the_rest_of_the_run_or_the_floor() {
        let (mut runner, _event_rx) = test_runner().await;
        runner.execution_settings.max_agent_turns = 50;
        spend_tool_turns(&mut runner, 30);
        assert_eq!(
            runner.pass_turn_budget(false),
            TurnBudget::run_share(20, 50, 30)
        );
        spend_tool_turns(&mut runner, 19);
        assert_eq!(
            runner.pass_turn_budget(false),
            TurnBudget::run_share(FINAL_PASS_TOOL_TURNS, 50, 49)
        );
    }

    /// A finalization pass on a run past its ceiling still gets the one
    /// tool turn `final_answer` needs: with none it could only answer in
    /// text, and no answer file would be written.
    #[tokio::test]
    async fn a_finalization_past_the_ceiling_can_still_call_final_answer() {
        let (mut runner, _event_rx) = test_runner().await;
        runner.execution_settings.max_agent_turns = 10;
        spend_tool_turns(&mut runner, 10 + FINAL_PASS_TOOL_TURNS);
        let spent = 10 + FINAL_PASS_TOOL_TURNS;
        assert_eq!(
            runner.pass_turn_budget(false),
            TurnBudget::run_share(0, 10, spent)
        );
        assert_eq!(
            runner.pass_turn_budget(true),
            TurnBudget::run_share(1, 10, spent)
        );
    }

    /// A parallel batch is one model call, so one tool turn.
    #[tokio::test]
    async fn a_parallel_tool_batch_counts_as_one_turn() {
        let (mut runner, _event_rx) = test_runner().await;
        for id in ["a", "b"] {
            runner.handle_event(AppEvent::ToolCallStarted {
                id: id.into(),
                name: "shell_execute".into(),
            });
        }
        for id in ["a", "b"] {
            runner.handle_event(AppEvent::ToolCallResult {
                id: id.into(),
                result: "ok".into(),
            });
        }
        assert_eq!(runner.tool_turns_spent, 1);
    }

    /// A finalization pass exists to write the answer: it gets the floor,
    /// not a fresh `max_agent_turns` (AGE-503 used to raise it to 12 and
    /// leave every later pass there too).
    #[tokio::test]
    async fn a_finalization_pass_gets_only_the_floor() {
        let (mut runner, mut event_rx) = test_runner().await;
        runner.execution_settings.max_agent_turns = 30;
        runner.scripted_turns = vec![answer_turn("7")].into();

        send_answer_file_finalization_prompt(
            &mut runner,
            "Write ONLY the final answer to /app/answer.txt",
            false,
        );
        while runner.is_streaming {
            let event = event_rx.recv().await.expect("turn events");
            runner.handle_event(event);
        }

        assert_eq!(
            runner.scripted_budgets,
            vec![Some(TurnBudget::run_share(FINAL_PASS_TOOL_TURNS, 30, 0))]
        );
        assert_eq!(runner.execution_settings.max_agent_turns, 30, "untouched");
        assert!(!runner.next_pass_is_final, "only the one pass");
    }

    /// The finalization turn runs on the history the model built, not on a
    /// wiped conversation plus a digest: a history-less pass on GAIA
    /// invented an ID after 16 calls of real exploration were thrown away.
    #[tokio::test]
    async fn finalization_keeps_the_conversation_history() {
        let (mut runner, mut event_rx) = test_runner().await;
        runner.scripted_turns = vec![answer_turn("EXPLORED-EVIDENCE-7"), answer_turn("7")].into();
        runner.send_message("How many? Write ONLY the answer to /app/answer.txt".to_string());
        while runner.is_streaming {
            let event = event_rx.recv().await.expect("turn events");
            runner.handle_event(event);
        }

        send_answer_file_finalization_prompt(
            &mut runner,
            "How many? Write ONLY the answer to /app/answer.txt",
            false,
        );
        while runner.is_streaming {
            let event = event_rx.recv().await.expect("turn events");
            runner.handle_event(event);
        }

        let history = format!("{:?}", runner.session.conversation().unwrap().messages());
        assert!(history.contains("EXPLORED-EVIDENCE-7"), "{history}");
        assert!(history.contains("Time to finish"), "{history}");
    }

    /// A finalization after a cut turn carries the transcript's digest of
    /// the tool results. The cut here is a stall, which now keeps the
    /// round-trips it completed in the history (AGE-1438), so the evidence
    /// is both in the history and in the digest; the digest stays for a cut
    /// whose round-trips did not reach the history.
    #[tokio::test]
    async fn finalization_after_a_cut_turn_carries_the_tool_evidence() {
        let (mut runner, mut event_rx) = test_runner().await;
        runner.scripted_turns = vec![
            Scenario {
                name: "cut_after_a_tool",
                progress: Vec::new(),
                items: vec![
                    ScriptedItem::Chunk(StreamChunk::Text("Querying the API.".into())),
                    ScriptedItem::Chunk(StreamChunk::ToolCallStarted {
                        id: "call_1".into(),
                        name: "fetch".into(),
                    }),
                    ScriptedItem::Chunk(StreamChunk::ToolCallInput {
                        id: "call_1".into(),
                        arguments: "{}".into(),
                    }),
                    ScriptedItem::Chunk(StreamChunk::ToolCallResult {
                        id: "call_1".into(),
                        result: "record id UNIQUE-API-ID-42".into(),
                    }),
                    ScriptedItem::Chunk(StreamChunk::Error(StreamError::new(
                        StreamErrorKind::Stalled,
                        stalled_stream_message(chatty_core::services::STALL_TIMEOUT),
                    ))),
                ],
            },
            answer_turn("42"),
        ]
        .into();
        let task = "Which id? Write ONLY the answer to /app/answer.txt";
        runner.send_message(task.to_string());
        while runner.is_streaming {
            let event = event_rx.recv().await.expect("turn events");
            runner.handle_event(event);
        }
        // A stalled turn keeps its round-trips (AGE-1438); the digest a cut
        // turn's finalization carries still goes out.
        let history = format!("{:?}", runner.session.conversation().unwrap().messages());
        assert!(history.contains("UNIQUE-API-ID-42"), "{history}");

        send_answer_file_finalization_prompt(&mut runner, task, true);
        while runner.is_streaming {
            let event = event_rx.recv().await.expect("turn events");
            runner.handle_event(event);
        }

        let sent = runner.scripted_inputs.lock().unwrap().clone();
        let finalization = sent.last().expect("finalization prompt sent");
        assert!(finalization.contains("Time to finish"), "{finalization}");
        assert!(finalization.contains("UNIQUE-API-ID-42"), "{finalization}");
        assert!(
            !build_answer_file_finalization_prompt(task, None).contains("digest"),
            "a turn that ended on its own keeps its round-trips; no digest"
        );
    }

    // -------------------------------------------------------------------
    // Stall auto-resume: `run_headless` end to end on scripted turns.
    // -------------------------------------------------------------------

    use chatty_core::services::{
        HEADLESS_STALL_RESUME_ATTEMPTS, HEADLESS_TRANSPORT_RETRY_ATTEMPTS, Scenario, ScriptedItem,
        StreamChunk, stalled_stream_message,
    };

    fn stalled_turn() -> Scenario {
        Scenario {
            name: "stalled",
            progress: Vec::new(),
            items: vec![
                ScriptedItem::Chunk(StreamChunk::Text("Working on it".into())),
                // What the watchdog hands the handler when it fires.
                ScriptedItem::Chunk(StreamChunk::Error(StreamError::new(
                    StreamErrorKind::Stalled,
                    stalled_stream_message(chatty_core::services::STALL_TIMEOUT),
                ))),
            ],
        }
    }

    fn answer_turn(text: &str) -> Scenario {
        Scenario {
            name: "answer",
            progress: Vec::new(),
            items: vec![
                ScriptedItem::Chunk(StreamChunk::Text(text.to_string())),
                ScriptedItem::Chunk(StreamChunk::Done),
            ],
        }
    }

    /// A runner that plays `turns` in order, in a scratch workspace (so no
    /// stray answer.txt ends the run), counting the turns that start.
    async fn scripted_runner(
        turns: Vec<Scenario>,
    ) -> (
        HeadlessRunner,
        mpsc::UnboundedReceiver<AppEvent>,
        Arc<Mutex<usize>>,
        tempfile::TempDir,
    ) {
        let (mut runner, event_rx) = test_runner().await;
        let workspace = tempfile::tempdir().unwrap();
        runner.execution_settings.workspace_dir =
            Some(workspace.path().to_string_lossy().into_owned());
        runner.scripted_turns = turns.into();
        let started: Arc<Mutex<usize>> = Arc::default();
        let counter = started.clone();
        runner.set_event_observer(Arc::new(move |event| {
            if matches!(event, chatty_core::session::SessionEvent::TurnStarted) {
                *counter.lock().unwrap() += 1;
            }
        }));
        (runner, event_rx, started, workspace)
    }

    /// A local server that goes quiet for longer than the stall timeout and
    /// then recovers: headless sends the continuation itself and the run
    /// succeeds, instead of exiting non-zero with the work lost.
    #[tokio::test]
    async fn a_stalled_turn_is_resumed_and_the_run_succeeds() {
        let (runner, event_rx, started, _workspace) =
            scripted_runner(vec![stalled_turn(), answer_turn("Resumed and done.")]).await;

        run_headless(runner, event_rx, "summarize the repo".to_string())
            .await
            .expect("the resumed run exits 0");

        assert_eq!(*started.lock().unwrap(), 2, "one stalled turn, one resume");
    }

    /// The resume prompt goes on the same history as a protocol follow-up,
    /// not a human turn, so it cannot refill its own budget.
    #[tokio::test]
    async fn the_resume_prompt_continues_the_same_conversation() {
        let (mut runner, mut event_rx) = test_runner().await;
        runner.scripted_turns = vec![answer_turn("ok")].into();
        let attempts_before = runner.session.recovery_attempts(StreamErrorKind::Stalled);
        let error = StreamError::new(StreamErrorKind::Stalled, "stalled");
        assert!(matches!(
            runner.session.recovery_action(&error),
            RecoveryAction::Retry { .. }
        ));

        runner.send_recovery_prompt(STALL_RESUME_PROMPT.to_string());
        while runner.is_streaming {
            let event = event_rx.recv().await.expect("turn events");
            runner.handle_event(event);
        }

        let conversation = runner.session.conversation().unwrap();
        assert!(
            conversation
                .messages()
                .iter()
                .any(|m| format!("{m:?}").contains("interrupted by a stall")),
            "the continuation is part of the history the model sees"
        );
        assert_eq!(
            runner.session.recovery_attempts(StreamErrorKind::Stalled),
            attempts_before + 1,
            "a protocol follow-up keeps the stall budget it spent"
        );
    }

    /// A server that never recovers: the run resumes a bounded number of
    /// times, then fails as before.
    #[tokio::test]
    async fn stall_resumes_are_bounded() {
        let mut turns: Vec<Scenario> = (0..=HEADLESS_STALL_RESUME_ATTEMPTS + 2)
            .map(|_| stalled_turn())
            .collect();
        turns.push(answer_turn("never reached"));
        let (runner, event_rx, started, _workspace) = scripted_runner(turns).await;

        let error = run_headless(runner, event_rx, "summarize the repo".to_string())
            .await
            .expect_err("a server that never recovers still fails the run");

        assert!(error.to_string().contains("stopped responding"), "{error}");
        assert_eq!(
            *started.lock().unwrap(),
            1 + HEADLESS_STALL_RESUME_ATTEMPTS,
            "the first turn plus the bounded resumes"
        );
    }

    /// `--export-atif` on a run that fails: the real end-of-run hook in
    /// `run_headless` still writes the export, so a failed run can be
    /// debugged from it (AGE-860, AGE-859).
    #[tokio::test]
    async fn headless_failed_run_writes_export_via_run_end_hook() {
        let turns: Vec<Scenario> = (0..=HEADLESS_STALL_RESUME_ATTEMPTS + 2)
            .map(|_| stalled_turn())
            .collect();
        let (mut runner, event_rx, _started, workspace) = scripted_runner(turns).await;
        let path = workspace.path().join("failed.atif.json");
        runner.set_export(Some(path.clone()));

        run_headless(runner, event_rx, "summarize the repo".to_string())
            .await
            .expect_err("the run fails");

        let text = std::fs::read_to_string(&path).expect("the hook wrote the export");
        let export: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert!(
            export["schema_version"]
                .as_str()
                .unwrap()
                .starts_with("ATIF"),
            "{export:#}"
        );
        assert_eq!(export["extra"]["swarm"][0]["path"], "root", "{export:#}");
    }

    /// What the resume prompt tells the model: a stalled turn keeps its
    /// text and the tool round-trips it completed (AGE-1438), rebuilt from
    /// the stream since rig hands back no record of a stalled turn.
    #[tokio::test]
    async fn a_stalled_turn_keeps_its_text_and_its_tool_results() {
        let (mut runner, mut event_rx) = test_runner().await;
        runner.scripted_turns = vec![Scenario {
            name: "stall_after_a_tool",
            progress: Vec::new(),
            items: vec![
                ScriptedItem::Chunk(StreamChunk::Text("Listing files.".into())),
                ScriptedItem::Chunk(StreamChunk::ToolCallStarted {
                    id: "call_1".into(),
                    name: "list_directory".into(),
                }),
                ScriptedItem::Chunk(StreamChunk::ToolCallInput {
                    id: "call_1".into(),
                    arguments: "{}".into(),
                }),
                ScriptedItem::Chunk(StreamChunk::ToolCallResult {
                    id: "call_1".into(),
                    result: "UNIQUE-TOOL-OUTPUT".into(),
                }),
                ScriptedItem::Chunk(StreamChunk::Error(StreamError::new(
                    StreamErrorKind::Stalled,
                    stalled_stream_message(chatty_core::services::STALL_TIMEOUT),
                ))),
            ],
        }]
        .into();

        runner.send_message("the task".to_string());
        while runner.is_streaming {
            let event = event_rx.recv().await.expect("turn events");
            runner.handle_event(event);
        }

        let history = format!("{:?}", runner.session.conversation().unwrap().messages());
        assert!(history.contains("the task"), "{history}");
        assert!(history.contains("Listing files."), "{history}");
        assert!(history.contains("UNIQUE-TOOL-OUTPUT"), "{history}");
        assert!(STALL_RESUME_PROMPT.contains("are in the history above"));
    }

    /// A stall before the model said anything: the turn keeps the task's
    /// own message (AGE-1438), so the resume continues it on that history,
    /// restating the task, rather than re-sending a rolled-back message.
    #[tokio::test]
    async fn a_turn_that_stalls_before_any_output_keeps_its_message_for_the_resume() {
        let silent_stall = Scenario {
            name: "silent_stall",
            progress: Vec::new(),
            items: vec![ScriptedItem::Chunk(StreamChunk::Error(StreamError::new(
                StreamErrorKind::Stalled,
                stalled_stream_message(chatty_core::services::STALL_TIMEOUT),
            )))],
        };
        let (runner, event_rx, started, _workspace) =
            scripted_runner(vec![silent_stall, answer_turn("Done.")]).await;
        let sent = runner.scripted_inputs.clone();

        run_headless(runner, event_rx, "Count the files in /data".to_string())
            .await
            .expect("the retried run exits 0");

        assert_eq!(*started.lock().unwrap(), 2);
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert!(sent[1].starts_with(STALL_RESUME_PROMPT), "got {sent:?}");
        assert!(sent[1].contains("Count the files in /data"), "got {sent:?}");
    }

    // -------------------------------------------------------------------
    // Transport errors: the retry keeps the task.
    // -------------------------------------------------------------------

    const CODING_TASK: &str =
        "Fix the bug in sympy/printing/codegen.py so the regression test passes.";

    /// A turn that read a file, then lost its connection to the model:
    /// what chatty-core's stream sends for a failed run — the round-trips
    /// its last request carried, then the transport error.
    fn transport_error_turn() -> Scenario {
        use rig_core::completion::Message;
        use rig_core::completion::message::{
            AssistantContent, CallId, ToolCall, ToolFunction, ToolResult, ToolResultContent,
            UserContent,
        };
        let call = Message::Assistant(rig_core::message::AssistantMessage::new(vec![
            AssistantContent::ToolCall(ToolCall::new(
                CallId::from_wire("call_1"),
                ToolFunction::new(
                    chatty_core::testing::tool_name("read_file"),
                    serde_json::json!({"path": "codegen.py"}),
                ),
            )),
        ]));
        let result = Message::User {
            content: vec![UserContent::ToolResult(ToolResult {
                call: CallId::from_wire("call_1"),
                name: chatty_core::testing::tool_name("read_file"),
                content: vec![ToolResultContent::text("UNIQUE-TOOL-OUTPUT")],
                is_error: false,
            })],
        };
        Scenario {
            name: "transport_error",
            progress: Vec::new(),
            items: vec![
                ScriptedItem::Chunk(StreamChunk::Text("Reading the file.".into())),
                ScriptedItem::Chunk(StreamChunk::ToolCallStarted {
                    id: "call_1".into(),
                    name: "read_file".into(),
                }),
                ScriptedItem::Chunk(StreamChunk::ToolCallInput {
                    id: "call_1".into(),
                    arguments: r#"{"path":"codegen.py"}"#.into(),
                }),
                ScriptedItem::Chunk(StreamChunk::ToolCallResult {
                    id: "call_1".into(),
                    result: "UNIQUE-TOOL-OUTPUT".into(),
                }),
                ScriptedItem::Chunk(StreamChunk::TurnMessages(vec![
                    Message::user(CODING_TASK),
                    call,
                    result,
                ])),
                ScriptedItem::Chunk(StreamChunk::Error(StreamError::new(
                    StreamErrorKind::Transport,
                    "CompletionError: ProviderError: Http client error: error sending request for \
                     url (http://127.0.0.1:8000/v1/chat/completions)",
                ))),
            ],
        }
    }

    /// The failed turn's tool round-trips reach the history the retry runs
    /// on, not just its text.
    #[tokio::test]
    async fn a_transport_error_keeps_the_turns_tool_results_in_the_history() {
        let (mut runner, mut event_rx) = test_runner().await;
        runner.scripted_turns = vec![transport_error_turn()].into();

        runner.send_message(CODING_TASK.to_string());
        while runner.is_streaming {
            let event = event_rx.recv().await.expect("turn events");
            runner.handle_event(event);
        }

        let history = format!("{:?}", runner.session.conversation().unwrap().messages());
        assert!(history.contains(CODING_TASK), "{history}");
        assert!(history.contains("Reading the file."), "{history}");
        assert!(history.contains("UNIQUE-TOOL-OUTPUT"), "{history}");
    }

    /// The offline benchmark's failure: a transport error mid-run, then a
    /// continuation that no longer said what the task was and told the model
    /// to write /app/answer.txt. The retry restates the task, and a run with
    /// no answer file hears nothing about one.
    #[tokio::test]
    async fn a_transport_error_retry_restates_the_task() {
        let (mut runner, event_rx, started, _workspace) =
            scripted_runner(vec![transport_error_turn(), answer_turn("Fixed.")]).await;
        runner.skip_recovery_delay = true;
        let sent = runner.scripted_inputs.clone();

        run_headless(runner, event_rx, CODING_TASK.to_string())
            .await
            .expect("the retried run exits 0");

        assert_eq!(*started.lock().unwrap(), 2);
        let sent = sent.lock().unwrap();
        assert!(sent[1].contains(CODING_TASK), "got {sent:?}");
        assert!(!sent[1].contains("answer.txt"), "got {sent:?}");
        assert!(!sent[1].contains("final_answer"), "got {sent:?}");
    }

    /// The same error before the model said anything: the turn keeps its
    /// message (AGE-1438), and the retry continues it, restating the task.
    #[tokio::test]
    async fn a_transport_error_before_any_output_keeps_the_message_for_the_retry() {
        let silent = Scenario {
            name: "silent_transport_error",
            progress: Vec::new(),
            items: vec![ScriptedItem::Chunk(StreamChunk::Error(StreamError::new(
                StreamErrorKind::Transport,
                "error sending request for url",
            )))],
        };
        let (mut runner, event_rx, started, _workspace) =
            scripted_runner(vec![silent, answer_turn("Fixed.")]).await;
        runner.skip_recovery_delay = true;
        let sent = runner.scripted_inputs.clone();

        run_headless(runner, event_rx, CODING_TASK.to_string())
            .await
            .expect("the retried run exits 0");

        assert_eq!(*started.lock().unwrap(), 2);
        let sent = sent.lock().unwrap();
        assert!(
            sent[1].starts_with("A provider error interrupted"),
            "got {sent:?}"
        );
        assert!(sent[1].contains(CODING_TASK), "got {sent:?}");
    }

    /// A provider status before the model said anything is not a kept
    /// error (AGE-1438): the turn is rolled back with its message, and the
    /// retry is that same message.
    #[tokio::test]
    async fn a_provider_status_before_any_output_resends_the_same_message() {
        let silent = Scenario {
            name: "silent_provider_status",
            progress: Vec::new(),
            items: vec![ScriptedItem::Chunk(StreamChunk::Error(StreamError::new(
                StreamErrorKind::ProviderStatus(503),
                "503 Service Unavailable",
            )))],
        };
        let (mut runner, event_rx, started, _workspace) =
            scripted_runner(vec![silent, answer_turn("Fixed.")]).await;
        runner.skip_recovery_delay = true;
        let sent = runner.scripted_inputs.clone();

        run_headless(runner, event_rx, CODING_TASK.to_string())
            .await
            .expect("the retried run exits 0");

        assert_eq!(*started.lock().unwrap(), 2);
        assert_eq!(sent.lock().unwrap()[1], CODING_TASK);
    }

    /// A provider that never comes back: the retries are bounded and the
    /// run fails.
    #[tokio::test]
    async fn transport_error_retries_are_bounded() {
        let mut turns: Vec<Scenario> = (0..HEADLESS_TRANSPORT_RETRY_ATTEMPTS + 3)
            .map(|_| transport_error_turn())
            .collect();
        turns.push(answer_turn("never reached"));
        let (mut runner, event_rx, started, _workspace) = scripted_runner(turns).await;
        runner.skip_recovery_delay = true;

        let error = run_headless(runner, event_rx, CODING_TASK.to_string())
            .await
            .expect_err("a provider that never recovers fails the run");

        assert!(
            error.to_string().contains("error sending request"),
            "{error}"
        );
        assert_eq!(
            *started.lock().unwrap(),
            1 + HEADLESS_TRANSPORT_RETRY_ATTEMPTS,
            "the first turn plus the bounded retries"
        );
    }

    /// An answer-file run still hears where the answer goes, after the task.
    #[test]
    fn the_stream_error_prompt_names_the_answer_file_only_when_one_is_required() {
        let coding = stream_error_recovery_prompt(CODING_TASK, false);
        assert!(coding.contains(CODING_TASK));
        assert!(!coding.contains("answer.txt"));
        let qa = stream_error_recovery_prompt("Write the answer to /app/answer.txt", true);
        assert!(qa.contains("output_path=/app/answer.txt"));
        assert!(qa.contains("The task, unchanged:\nWrite the answer to /app/answer.txt"));
    }

    /// A stall resume restates the task too.
    #[tokio::test]
    async fn a_stall_resume_restates_the_task() {
        let (mut runner, event_rx, _started, _workspace) =
            scripted_runner(vec![stalled_turn(), answer_turn("Resumed and done.")]).await;
        runner.skip_recovery_delay = true;
        let sent = runner.scripted_inputs.clone();

        run_headless(runner, event_rx, CODING_TASK.to_string())
            .await
            .expect("the resumed run exits 0");

        let sent = sent.lock().unwrap();
        assert!(sent[1].starts_with(STALL_RESUME_PROMPT), "got {sent:?}");
        assert!(sent[1].contains(CODING_TASK), "got {sent:?}");
    }

    // -------------------------------------------------------------------
    // final_answer ends only an answer-file run.
    // -------------------------------------------------------------------

    /// A turn that calls final_answer with a diagnosis and then goes on.
    fn final_answer_then_more_turn() -> Scenario {
        Scenario {
            name: "final_answer_then_more",
            progress: Vec::new(),
            items: vec![
                ScriptedItem::Chunk(StreamChunk::ToolCallStarted {
                    id: "call_1".into(),
                    name: "final_answer".into(),
                }),
                ScriptedItem::Chunk(StreamChunk::ToolCallInput {
                    id: "call_1".into(),
                    arguments: r#"{"answer":"The bug is in codegen.py"}"#.into(),
                }),
                ScriptedItem::Chunk(StreamChunk::ToolCallResult {
                    id: "call_1".into(),
                    result: r#"{"path":"answer.txt"}"#.into(),
                }),
                ScriptedItem::Chunk(StreamChunk::Text("Now making the fix.".into())),
                ScriptedItem::Chunk(StreamChunk::Done),
            ],
        }
    }

    /// The SWE-bench failure: a coding run's final_answer (and an answer.txt
    /// in the workspace) stopped the run before the fix was made. It no
    /// longer does, so the transport error after it is retried like any
    /// other — which also no longer ends on the stale answer.txt.
    #[tokio::test]
    async fn final_answer_does_not_end_a_run_without_an_answer_file() {
        let mut turn = final_answer_then_more_turn();
        turn.items.pop();
        turn.items
            .push(ScriptedItem::Chunk(StreamChunk::Error(StreamError::new(
                StreamErrorKind::Transport,
                "error sending request for url",
            ))));
        let (mut runner, event_rx, started, workspace) =
            scripted_runner(vec![turn, answer_turn("Fixed.")]).await;
        runner.skip_recovery_delay = true;
        std::fs::write(workspace.path().join("answer.txt"), "stale\n").unwrap();

        run_headless(runner, event_rx, CODING_TASK.to_string())
            .await
            .expect("the run exits 0");

        assert_eq!(
            *started.lock().unwrap(),
            2,
            "the run went on after final_answer"
        );
    }

    // -------------------------------------------------------------------
    // A failed write of the answer file (AGE-1345).
    // -------------------------------------------------------------------

    /// Whether a worker's `write_file` of `path` that errored with `error`
    /// ends its run, with `answer` (if any) already in the shared workspace.
    async fn failed_write_ends_run(path: &str, error: &str, answer: Option<&str>) -> bool {
        failed_call_ends_run("write_file", path, error, answer).await
    }

    async fn failed_call_ends_run(
        tool: &str,
        path: &str,
        error: &str,
        answer: Option<&str>,
    ) -> bool {
        let workspace = tempfile::tempdir().expect("a workspace");
        let (mut worker, _event_rx) = test_runner().await;
        worker.execution_settings.workspace_dir =
            Some(workspace.path().to_string_lossy().into_owned());
        worker.set_fabric_transport(std::sync::Arc::new(NoCalls), "root".to_string());
        assert!(worker.is_worker());
        if let Some(answer) = answer {
            std::fs::write(workspace.path().join("answer.txt"), answer).unwrap();
        }
        worker.transcript.start_assistant();
        for event in [
            AppEvent::ToolCallStarted {
                id: "call_1".into(),
                name: tool.into(),
            },
            AppEvent::ToolCallInput {
                id: "call_1".into(),
                arguments: format!(r#"{{"path":"{path}","content":"42\n"}}"#),
            },
            AppEvent::ToolCallError {
                id: "call_1".into(),
                error: error.into(),
            },
        ] {
            worker.handle_event(event);
        }
        failed_answer_write_ends_run(&worker, true, "call_1")
    }

    /// The `best_of` race: a sibling's write landed first and this worker's
    /// own write of the answer file errored. The answer is there; the
    /// worker stops instead of spending another model round.
    #[tokio::test]
    async fn a_workers_failed_write_stops_when_the_answer_file_is_there() {
        assert!(
            failed_write_ends_run("answer.txt", "Error: write_file: File exists", Some("42")).await
        );
    }

    /// A command's error is never the race: it gets its grace turn.
    #[tokio::test]
    async fn a_failed_command_naming_the_answer_file_does_not_stop_a_worker() {
        assert!(
            !failed_call_ends_run(
                "shell_execute",
                "answer.txt",
                "Error: File exists",
                Some("42")
            )
            .await
        );
    }

    /// An error on some other file is just an error.
    #[tokio::test]
    async fn a_failed_write_of_another_file_does_not_stop_a_worker() {
        assert!(
            !failed_write_ends_run("notes.md", "Error: write_file: File exists", Some("42")).await
        );
    }

    /// No answer was written (permission denied, say): stopping would end
    /// the worker with nothing, so it goes on.
    #[tokio::test]
    async fn a_workers_failed_write_goes_on_when_no_answer_file_exists() {
        assert!(
            !failed_write_ends_run("answer.txt", "Error: write_file: Permission denied", None)
                .await
        );
    }

    /// A refused write (outside the workspace, a symlink at the target)
    /// wrote nothing, so a file a sibling left is not this worker's answer
    /// and it goes on.
    #[tokio::test]
    async fn a_workers_refused_write_does_not_stop_it_on_a_siblings_file() {
        for error in [
            "Error: access denied: path /etc/answer.txt is outside the workspace",
            "Error: write_file: not a regular file (a symlink?); refusing to write through it",
            "Error: edit_file: old string not found in answer.txt",
            "Error: write_file: No space left on device (os error 28)",
        ] {
            assert!(
                !failed_write_ends_run("answer.txt", error, Some("41")).await,
                "{error}"
            );
        }
    }

    // -------------------------------------------------------------------
    // Busy without progress: nudge once, then a tool-free last pass.
    // -------------------------------------------------------------------

    /// A turn of `n` searches, each for a different pattern (so the repeat
    /// guard stays quiet), none of which writes, tests or reads a new file.
    fn searching_turn(turn: usize, n: usize) -> Scenario {
        let mut items = Vec::new();
        for i in 0..n {
            let id = format!("call_{turn}_{i}");
            items.push(ScriptedItem::Chunk(StreamChunk::ToolCallStarted {
                id: id.clone(),
                name: "search_code".into(),
            }));
            items.push(ScriptedItem::Chunk(StreamChunk::ToolCallInput {
                id: id.clone(),
                arguments: format!(r#"{{"pattern":"needle_{turn}_{i}"}}"#),
            }));
            items.push(ScriptedItem::Chunk(StreamChunk::ToolCallResult {
                id,
                result: "no matches".into(),
            }));
        }
        items.push(ScriptedItem::Chunk(StreamChunk::Done));
        Scenario {
            name: "searching",
            progress: Vec::new(),
            items,
        }
    }

    /// The SWE-bench stall: hundreds of searches and re-reads with no edit
    /// and no test run. The first window without progress earns a nudge,
    /// the second a tool-free last pass, and the run ends after it.
    #[tokio::test]
    async fn a_run_busy_without_progress_is_nudged_then_finalized() {
        use chatty_core::services::agent_loop_guard::PROGRESS_WINDOW_TOOL_CALLS;
        let (runner, event_rx, started, _workspace) = scripted_runner(vec![
            searching_turn(1, PROGRESS_WINDOW_TOOL_CALLS + 5),
            searching_turn(2, PROGRESS_WINDOW_TOOL_CALLS + 5),
            answer_turn("Best result: no fix found; the bug is not in codegen.py."),
            answer_turn("never reached"),
        ])
        .await;
        let kinds = runner.scripted_kinds.clone();

        run_headless(runner, event_rx, CODING_TASK.to_string())
            .await
            .expect("the run exits 0");

        assert_eq!(
            *started.lock().unwrap(),
            3,
            "searching, nudged searching, then the last pass"
        );
        assert_eq!(
            kinds.lock().unwrap()[..2],
            [TurnKind::Human, TurnKind::Human],
            "the progress check's nudge stays a person's turn"
        );
    }

    /// The progress check stops a turn that is still waiting on the model:
    /// the cancel must not end the run before the last pass is sent.
    #[tokio::test]
    async fn a_stopped_open_stream_still_gets_the_last_pass() {
        use chatty_core::services::agent_loop_guard::PROGRESS_WINDOW_TOOL_CALLS;
        let mut second = searching_turn(2, PROGRESS_WINDOW_TOOL_CALLS + 5);
        second.items.pop();
        second.items.push(ScriptedItem::WaitForCancel);
        let (runner, event_rx, started, _workspace) = scripted_runner(vec![
            searching_turn(1, PROGRESS_WINDOW_TOOL_CALLS + 5),
            second,
            answer_turn("Last pass answer."),
            answer_turn("never reached"),
        ])
        .await;

        run_headless(runner, event_rx, CODING_TASK.to_string())
            .await
            .expect("the run exits 0");

        assert_eq!(*started.lock().unwrap(), 3, "the last pass is sent");
    }

    /// An answer-file run still ends on final_answer once the file exists;
    /// no other run does, and no other tool does.
    #[tokio::test]
    async fn final_answer_ends_only_an_answer_file_run() {
        let (mut runner, _event_rx) = test_runner().await;
        let workspace = tempfile::tempdir().unwrap();
        runner.execution_settings.workspace_dir =
            Some(workspace.path().to_string_lossy().into_owned());
        std::fs::write(workspace.path().join("answer.txt"), "42\n").unwrap();

        assert!(final_answer_ends_run(true, "final_answer", &runner));
        assert!(!final_answer_ends_run(false, "final_answer", &runner));
        assert!(!final_answer_ends_run(true, "write_file", &runner));
    }

    /// `--headless` tells the agent whether the task asks for an answer
    /// file before it is built; the preamble counts as the task too.
    #[tokio::test]
    async fn the_task_decides_whether_final_answer_writes_a_file() {
        let (mut runner, _event_rx) = test_runner().await;
        assert_eq!(runner.answer_file, None, "unknown until the task is seen");
        runner.note_task(CODING_TASK);
        assert_eq!(runner.answer_file, Some(false));
        runner.note_task("Write the answer to /app/answer.txt");
        assert_eq!(runner.answer_file, Some(true));
    }

    // -------------------------------------------------------------------
    // Tool loading: what the first request of a headless coding run
    // carries under `all` and `dynamic`.
    // -------------------------------------------------------------------

    /// A local OpenAI-compatible endpoint that answers every request with a
    /// 400 and hands its JSON body over, so a turn can be sent and the
    /// request it made read back without a model.
    fn capture_requests() -> (String, std::sync::mpsc::Receiver<serde_json::Value>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; length];
                if reader.read_exact(&mut body).is_ok()
                    && let Ok(json) = serde_json::from_slice(&body)
                {
                    let _ = tx.send(json);
                }
                let _ = stream.write_all(
                    b"HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\n\
                      Content-Length: 2\r\nConnection: close\r\n\r\n{}",
                );
            }
        });
        (url, rx)
    }

    const BENCHMARK_TASK: &str = "Fix the failing test in the repository at /testbed.";

    /// The first model request of a headless coding run as the benchmark
    /// adapter starts it (`--enable shell,fs-read,fs-write,git,code-exec
    /// --auto-approve`, fetch and search on by default, memory on, a git
    /// workspace), under `tool_loading`.
    async fn first_request_of_a_coding_run(
        tool_loading: chatty_core::settings::models::ToolLoading,
    ) -> serde_json::Value {
        first_request_of_a_run(tool_loading, BENCHMARK_TASK).await
    }

    async fn first_request_of_a_run(
        tool_loading: chatty_core::settings::models::ToolLoading,
        task: &str,
    ) -> serde_json::Value {
        let _ = chatty_core::init_repositories();
        let (url, requests) = capture_requests();
        let workspace = tempfile::tempdir().unwrap();
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(workspace.path())
            .status()
            .expect("git is installed");
        // The benchmark's runs have memory on. The store's index lock is
        // process-wide (and may be held by another process on the machine),
        // so one store serves the whole test process, and a store that
        // cannot open only drops the three memory tools from both sides.
        static MEMORY: tokio::sync::OnceCell<
            Option<(chatty_core::services::MemoryService, tempfile::TempDir)>,
        > = tokio::sync::OnceCell::const_new();
        let memory = MEMORY
            .get_or_init(|| async {
                let dir = tempfile::tempdir().unwrap();
                match chatty_core::services::MemoryService::open_or_create(dir.path()).await {
                    Ok(memory) => Some((memory, dir)),
                    Err(error) => {
                        eprintln!("memory store did not open ({error:#}); measuring without it");
                        None
                    }
                }
            })
            .await
            .as_ref()
            .map(|(memory, _)| memory.clone());
        let execution_settings = ExecutionSettingsModel {
            enabled: true,
            filesystem_read_enabled: true,
            filesystem_write_enabled: true,
            git_enabled: true,
            execute_code_enabled: true,
            approval_mode: chatty_tool_api::execution_types::ApprovalMode::AutoApproveAll,
            workspace_dir: Some(workspace.path().to_string_lossy().into_owned()),
            max_agent_turns: 0,
            tool_loading,
            ..ExecutionSettingsModel::default()
        };
        let model_config = ModelConfig::new(
            "qwen".to_string(),
            "Qwen".to_string(),
            ProviderType::OpenRouter,
            "qwen".to_string(),
        );
        let mut provider_config =
            ProviderConfig::new("OpenAI-compat".to_string(), ProviderType::OpenRouter);
        provider_config.base_url = Some(url);
        provider_config.api_key = Some("no-key-required".to_string());
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let mut runner = HeadlessRunner::new(
            ChatEngineConfig {
                model_config,
                provider_config,
                execution_settings,
                module_settings: ModuleSettingsModel::default(),
                broker: None,
                models: ModelsModel::default(),
                providers: Vec::new(),
                mcp_service: None,
                memory_service: memory,
                search_settings: None,
                embedding_service: None,
                user_secrets: Vec::new(),
                remote_agents: Vec::new(),
                spec: chatty_core::agent_spec::AgentSpec::named("chatty"),
                team: None,
                runs_as_spec: false,
                is_sub_agent: true,
                services_loaded: true,
                surface: chatty_core::services::StreamSurface::Headless,
            },
            event_tx,
        );
        runner.note_task(task);
        runner.init_conversation().await.expect("the agent builds");

        runner.send_message(task.to_string());
        while runner.is_streaming {
            let event = event_rx.recv().await.expect("turn events");
            runner.handle_event(event);
        }
        requests
            .try_iter()
            .find(|body| body.get("tools").is_some())
            .expect("the turn sent a request with tools")
    }

    fn tool_names(request: &serde_json::Value) -> Vec<String> {
        request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap().to_string())
            .collect()
    }

    fn system_prompt(request: &serde_json::Value) -> String {
        let content = &request["messages"][0]["content"];
        match content.as_str() {
            Some(text) => text.to_string(),
            None => content.to_string(),
        }
    }

    /// Under `dynamic` the first request carries the core and `load_tools`
    /// only, and the system prompt lists the groups to load; under `all`
    /// it carries every tool, as before, and no `load_tools`. Run with
    /// `--nocapture` for the sizes.
    #[tokio::test]
    async fn dynamic_tool_loading_sends_only_the_core_up_front() {
        use chatty_core::settings::models::ToolLoading;
        let all = first_request_of_a_coding_run(ToolLoading::All).await;
        let dynamic = first_request_of_a_coding_run(ToolLoading::Dynamic).await;

        for (mode, request) in [("all", &all), ("dynamic", &dynamic)] {
            let prompt = system_prompt(request).len();
            let tools = serde_json::to_string(&request["tools"]).unwrap().len();
            eprintln!(
                "{mode:>7}: {n:>2} tools, schemas {tools:>6} B, system prompt {prompt:>6} B, \
                 together {sum:>6} B (~{tokens} tokens at 4 B/token)",
                n = tool_names(request).len(),
                sum = tools + prompt,
                tokens = (tools + prompt) / 4,
            );
        }

        let all_tools = tool_names(&all);
        assert!(all_tools.contains(&"search_web".to_string()));
        assert!(all_tools.contains(&"git_commit".to_string()));
        assert!(!all_tools.contains(&"load_tools".to_string()));
        assert!(!system_prompt(&all).contains("## Tool Groups"));

        let mut dynamic_tools = tool_names(&dynamic);
        dynamic_tools.sort();
        // The todo tools are in the core, but the main agent is offered them
        // only when the `plan` tool group is on (AGE-2324).
        let mut core: Vec<String> = chatty_core::factories::agent_factory::CORE_TOOLS
            .iter()
            .filter(|name| !matches!(**name, "write_todos" | "verify_completion"))
            .map(|name| name.to_string())
            .collect();
        core.sort();
        assert_eq!(dynamic_tools, core, "the core, nothing else");
        let prompt = system_prompt(&dynamic);
        assert!(prompt.contains("## Tool Groups"), "{prompt}");
        assert!(
            prompt.contains("- **web** — load when the answer needs information from the internet")
        );
        assert!(!dynamic_tools.contains(&"final_answer".to_string()));
    }

    /// A run whose task asks for an answer file starts with final_answer
    /// loaded; a coding run does not (the dynamic test above).
    #[tokio::test]
    async fn an_answer_file_run_starts_with_final_answer_loaded() {
        let request = first_request_of_a_run(
            chatty_core::settings::models::ToolLoading::Dynamic,
            "How many rows are there? Write the answer to /app/answer.txt",
        )
        .await;
        assert!(tool_names(&request).contains(&"final_answer".to_string()));
        assert!(!system_prompt(&request).contains("- **answer**"));
    }

    /// A stall resume runs on what the stalled pass left of the run's budget.
    #[tokio::test]
    async fn a_stall_resume_gets_only_the_rest_of_the_runs_budget() {
        let tool = |i: usize| {
            [
                ScriptedItem::Chunk(StreamChunk::ToolCallStarted {
                    id: format!("call_{i}"),
                    name: "shell_execute".into(),
                }),
                ScriptedItem::Chunk(StreamChunk::ToolCallResult {
                    id: format!("call_{i}"),
                    result: "ok".into(),
                }),
            ]
        };
        let mut items: Vec<ScriptedItem> = (0..3).flat_map(tool).collect();
        items.push(ScriptedItem::Chunk(StreamChunk::Error(StreamError::new(
            StreamErrorKind::Stalled,
            stalled_stream_message(chatty_core::services::STALL_TIMEOUT),
        ))));
        let stalled = Scenario {
            name: "stall_after_three_tools",
            progress: Vec::new(),
            items,
        };
        let (mut runner, mut event_rx, _started, _workspace) =
            scripted_runner(vec![stalled, answer_turn("Done.")]).await;
        runner.execution_settings.max_agent_turns = 10;

        runner.send_message("summarize the repo".to_string());
        while runner.is_streaming {
            let event = event_rx.recv().await.expect("turn events");
            runner.handle_event(event);
        }
        runner.send_recovery_prompt(STALL_RESUME_PROMPT.to_string());
        while runner.is_streaming {
            let event = event_rx.recv().await.expect("turn events");
            runner.handle_event(event);
        }

        assert_eq!(
            runner.scripted_budgets,
            vec![
                Some(TurnBudget::run_share(10, 10, 0)),
                Some(TurnBudget::run_share(7, 10, 3)),
            ]
        );
    }

    /// Other errors keep their behaviour: one that is not retried ends the
    /// run on the spot, with no resume.
    #[tokio::test]
    async fn a_non_stall_error_is_not_resumed() {
        let other = Scenario {
            name: "other_error",
            progress: Vec::new(),
            items: vec![ScriptedItem::Chunk(StreamChunk::Error(StreamError::new(
                StreamErrorKind::Other,
                "max turns reached",
            )))],
        };
        let (runner, event_rx, started, _workspace) =
            scripted_runner(vec![other, answer_turn("never reached")]).await;

        let error = run_headless(runner, event_rx, "summarize the repo".to_string())
            .await
            .expect_err("an unrecovered error fails the run");

        assert!(error.to_string().contains("max turns reached"), "{error}");
        assert_eq!(*started.lock().unwrap(), 1);
    }

    // -------------------------------------------------------------------
    // The run's time budget (`--max-duration`)
    // -------------------------------------------------------------------

    /// Before the deadline every pass carries the run's clock, uncapped
    /// passes included; past it, the last passes run on their own budgets.
    #[tokio::test]
    async fn passes_carry_the_clock_until_it_runs_out() {
        use chatty_core::services::turn_budget::Deadline;
        let (mut runner, _event_rx) = test_runner().await;
        assert_eq!(runner.execution_settings.max_agent_turns, 0, "no cap");
        let running = Deadline::starting_now(std::time::Duration::from_secs(3600));
        runner.deadline = Some(running);
        assert_eq!(
            runner.pass_turn_budget(false),
            TurnBudget::new(0).with_deadline(Some(running))
        );
        spend_tool_turns(&mut runner, 3);
        assert_eq!(
            runner.pass_turn_budget(true),
            TurnBudget::run_share(FINAL_PASS_TOOL_TURNS, 0, 3).with_deadline(Some(running)),
            "an uncapped run's finalization still gets only the floor"
        );

        let spent = Deadline::new(
            std::time::Instant::now() - std::time::Duration::from_secs(2),
            std::time::Duration::from_secs(1),
        );
        runner.deadline = Some(spent);
        assert_eq!(runner.pass_turn_budget(false), TurnBudget::new(0));
    }

    /// DP-3: a delegated worker runs under the tighter of its own budget
    /// and what its caller left it, and hands on what it has not spent.
    #[tokio::test]
    async fn a_delegated_run_takes_the_tighter_budget() {
        let secs = std::time::Duration::from_secs;
        let (mut runner, _event_rx) = test_runner().await;
        runner.set_max_duration(Some(secs(1800)));
        runner.narrow_budget(&chatty_fabric::Remaining {
            turns: Some(2),
            seconds: Some(30),
            usd: None,
        });
        assert_eq!(runner.execution_settings.max_agent_turns, 2);
        assert_eq!(runner.max_duration, Some(secs(30)));
        runner.narrow_budget(&chatty_fabric::Remaining {
            turns: Some(5),
            seconds: Some(600),
            usd: None,
        });
        assert_eq!(runner.execution_settings.max_agent_turns, 2, "never raised");
        assert_eq!(runner.max_duration, Some(secs(30)), "never raised");

        runner.start_clock();
        spend_tool_turns(&mut runner, 1);
        let left = runner.run_budget.remaining();
        assert_eq!(left.turns, Some(1));
        assert!(left.seconds.is_some_and(|s| (29..=30).contains(&s)));
    }

    #[test]
    fn the_grace_after_the_deadline_is_a_tenth_within_bounds() {
        let secs = std::time::Duration::from_secs;
        assert_eq!(deadline_grace(secs(1)), secs(5));
        assert_eq!(deadline_grace(secs(600)), secs(60));
        assert_eq!(deadline_grace(secs(7200)), secs(120));
    }

    /// A budget that has run out by the time the first pass ends.
    const SPENT: Option<std::time::Duration> = Some(std::time::Duration::from_nanos(1));

    /// Out of time after a pass that ended by itself: the run ends, with no
    /// nudge after it (this 5 KB of text would otherwise get the brevity
    /// prompt), and succeeds.
    #[tokio::test]
    async fn a_pass_that_ends_past_the_deadline_ends_the_run() {
        let (mut runner, event_rx, started, _workspace) =
            scripted_runner(vec![answer_turn(&"x".repeat(5_000)), answer_turn("never")]).await;
        runner.set_max_duration(SPENT);

        run_headless(runner, event_rx, "summarize the repo".to_string())
            .await
            .expect("running out of time is not a failure");
        assert_eq!(*started.lock().unwrap(), 1);
    }

    /// A turn cut by a stall once time is up gets the tool-free last pass,
    /// not a stall resume, and the run succeeds with its answer.
    #[tokio::test]
    async fn a_cut_turn_past_the_deadline_gets_one_tool_free_last_pass() {
        let (mut runner, event_rx, started, _workspace) = scripted_runner(vec![
            stalled_turn(),
            answer_turn("final"),
            answer_turn("never"),
        ])
        .await;
        let inputs = runner.scripted_inputs.clone();
        runner.set_max_duration(SPENT);

        run_headless(runner, event_rx, "summarize the repo".to_string())
            .await
            .expect("the last pass ends the run cleanly");
        assert_eq!(*started.lock().unwrap(), 2);
        assert_eq!(inputs.lock().unwrap()[1], TIME_UP_PROMPT);
    }

    /// An answer-file run out of time without its file gets one compact
    /// finalization pass (which may call final_answer), then ends.
    #[tokio::test]
    async fn an_answer_file_run_out_of_time_gets_one_finalization_pass() {
        let (mut runner, event_rx, started, _workspace) = scripted_runner(vec![
            answer_turn("thinking"),
            answer_turn("7"),
            answer_turn("never"),
            answer_turn("never"),
        ])
        .await;
        let inputs = runner.scripted_inputs.clone();
        runner.set_max_duration(SPENT);

        let _ = run_headless(
            runner,
            event_rx,
            "Write ONLY the final answer to /app/answer.txt".to_string(),
        )
        .await;
        assert_eq!(*started.lock().unwrap(), 2);
        assert!(
            inputs.lock().unwrap()[1].starts_with("Time to finish"),
            "{:?}",
            inputs.lock().unwrap()
        );
    }

    // -------------------------------------------------------------------
    // --usage-file
    // -------------------------------------------------------------------

    use crate::headless::usage_file::UsageRecorder;
    use chatty_core::models::token_usage::ApiCallUsage;

    fn usage_chunk(input: u32, read: u32, output: u32, reasoning: u32) -> ScriptedItem {
        ScriptedItem::Chunk(StreamChunk::ApiCallUsage(ApiCallUsage {
            turn: 1,
            input_tokens: input,
            cache_read_tokens: read,
            cache_write_tokens: 0,
            output_tokens: output,
            reasoning_tokens: reasoning,
            ..Default::default()
        }))
    }

    fn stall_chunk() -> ScriptedItem {
        ScriptedItem::Chunk(StreamChunk::Error(StreamError::new(
            StreamErrorKind::Stalled,
            stalled_stream_message(chatty_core::services::STALL_TIMEOUT),
        )))
    }

    fn read_usage(path: &std::path::Path) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(path).expect("the usage file exists"))
            .expect("the usage file is one JSON object")
    }

    /// Usage is summed per model call over every pass of the run: a pass
    /// that stalls never gets its turn's `TokenUsage`, but the calls it
    /// completed before the stall are counted all the same, as are the
    /// passes headless sent itself to resume it.
    #[tokio::test]
    async fn the_usage_file_sums_every_model_call_across_the_runs_passes() {
        let tool_pass = Scenario {
            name: "tools_then_stall",
            progress: Vec::new(),
            items: vec![
                ScriptedItem::Chunk(StreamChunk::ToolCallStarted {
                    id: "call-1".into(),
                    name: "read_file".into(),
                }),
                ScriptedItem::Chunk(StreamChunk::ToolCallStarted {
                    id: "call-2".into(),
                    name: "read_file".into(),
                }),
                usage_chunk(100, 0, 10, 4),
                ScriptedItem::Chunk(StreamChunk::ToolCallResult {
                    id: "call-1".into(),
                    result: "fn main() {}".into(),
                }),
                ScriptedItem::Chunk(StreamChunk::ToolCallError {
                    id: "call-2".into(),
                    error: "Error: read_file: no such file".into(),
                }),
                ScriptedItem::Chunk(StreamChunk::Text("Looking further".into())),
                usage_chunk(50, 150, 5, 0),
                stall_chunk(),
            ],
        };
        let stalled_again = Scenario {
            name: "stall_again",
            progress: Vec::new(),
            items: vec![
                ScriptedItem::Chunk(StreamChunk::Text("Still here".into())),
                usage_chunk(30, 0, 3, 0),
                stall_chunk(),
            ],
        };
        let answer = Scenario {
            name: "answer",
            progress: Vec::new(),
            items: vec![
                ScriptedItem::Chunk(StreamChunk::Text("Done.".into())),
                usage_chunk(20, 200, 7, 0),
                ScriptedItem::Chunk(StreamChunk::Done),
            ],
        };
        let (mut runner, event_rx, started, workspace) =
            scripted_runner(vec![tool_pass, stalled_again, answer]).await;
        let path = workspace.path().join("usage.json");
        runner.set_usage_recorder(UsageRecorder::new(Some(path.clone()), String::new()));

        run_headless(runner, event_rx, "summarize the repo".to_string())
            .await
            .expect("the resumed run exits 0");

        assert_eq!(*started.lock().unwrap(), 3);
        let usage = read_usage(&path);
        assert_eq!(usage["schema"], 1);
        // Whole prompts: 100 + (50 + 150) + 30 + (20 + 200).
        assert_eq!(usage["input_tokens"], 550);
        assert_eq!(usage["output_tokens"], 25);
        assert_eq!(usage["cache_read_tokens"], 350);
        assert_eq!(usage["cache_write_tokens"], serde_json::Value::Null);
        assert_eq!(usage["reasoning_tokens"], 4);
        assert_eq!(usage["model_calls"], 4);
        assert_eq!(usage["tool_calls"], 2);
        assert_eq!(usage["tool_calls_failed"], 1);
        assert_eq!(usage["turns"], 3);
        assert_eq!(usage["follow_up_passes"], 2);
        assert_eq!(usage["exit"], "completed");
        assert_eq!(usage["model"], "llama3.2");
        assert!(usage["duration_ms"].is_u64());
        eprintln!(
            "usage file: {}",
            std::fs::read_to_string(&path).unwrap().trim()
        );
    }

    /// A run its time budget ends still leaves its usage, marked as such.
    #[tokio::test]
    async fn the_usage_file_is_written_when_the_deadline_ends_the_run() {
        let answer = Scenario {
            name: "answer",
            progress: Vec::new(),
            items: vec![
                ScriptedItem::Chunk(StreamChunk::Text("Partial answer.".into())),
                usage_chunk(40, 0, 6, 0),
                ScriptedItem::Chunk(StreamChunk::Done),
            ],
        };
        let (mut runner, event_rx, _started, workspace) =
            scripted_runner(vec![answer, answer_turn("never")]).await;
        let path = workspace.path().join("usage.json");
        runner.set_usage_recorder(UsageRecorder::new(Some(path.clone()), String::new()));
        runner.set_max_duration(SPENT);

        run_headless(runner, event_rx, "summarize the repo".to_string())
            .await
            .expect("running out of time is not a failure");

        let usage = read_usage(&path);
        assert_eq!(usage["exit"], "deadline");
        assert_eq!(usage["model_calls"], 1);
        assert_eq!(usage["input_tokens"], 40);
        assert_eq!(usage["turns"], 1);
        assert_eq!(usage["follow_up_passes"], 0);
    }

    /// A run that fails says so in its usage file, with what it spent.
    #[tokio::test]
    async fn the_usage_file_says_error_when_the_run_fails() {
        let turns: Vec<Scenario> = (0..=HEADLESS_STALL_RESUME_ATTEMPTS)
            .map(|_| Scenario {
                name: "stalled",
                progress: Vec::new(),
                items: vec![
                    ScriptedItem::Chunk(StreamChunk::Text("Working".into())),
                    usage_chunk(10, 0, 1, 0),
                    stall_chunk(),
                ],
            })
            .collect();
        let (mut runner, event_rx, _started, workspace) = scripted_runner(turns).await;
        let path = workspace.path().join("usage.json");
        runner.set_usage_recorder(UsageRecorder::new(Some(path.clone()), String::new()));

        run_headless(runner, event_rx, "summarize the repo".to_string())
            .await
            .expect_err("a server that never recovers fails the run");

        let usage = read_usage(&path);
        assert_eq!(usage["exit"], "error");
        assert_eq!(usage["model_calls"], 1 + HEADLESS_STALL_RESUME_ATTEMPTS);
    }

    /// An OpenAI-compatible server only reports usage on a stream when the
    /// request asks for it; without it every call counted zero tokens.
    #[tokio::test]
    async fn an_openai_compatible_stream_asks_for_its_usage() {
        let request =
            first_request_of_a_coding_run(chatty_core::settings::models::ToolLoading::All).await;
        assert_eq!(request["stream"], true);
        assert_eq!(
            request["stream_options"]["include_usage"], true,
            "{}",
            request["stream_options"]
        );
    }
    // A turn that announces its next step and ends without taking it.
    // -------------------------------------------------------------------

    /// A turn that reads a file and then ends on `closing` with no tool call.
    fn read_then_say_turn(closing: &str) -> Scenario {
        Scenario {
            name: "read_then_say",
            progress: Vec::new(),
            items: vec![
                ScriptedItem::Chunk(StreamChunk::Text("Let me read the module.".into())),
                ScriptedItem::Chunk(StreamChunk::ToolCallStarted {
                    id: "call_read".into(),
                    name: "read_file".into(),
                }),
                ScriptedItem::Chunk(StreamChunk::ToolCallInput {
                    id: "call_read".into(),
                    arguments: r#"{"path":"src/lib.rs"}"#.into(),
                }),
                ScriptedItem::Chunk(StreamChunk::ToolCallResult {
                    id: "call_read".into(),
                    result: "fn f() {}".into(),
                }),
                ScriptedItem::Chunk(StreamChunk::Text(closing.to_string())),
                ScriptedItem::Chunk(StreamChunk::Done),
            ],
        }
    }

    #[tokio::test]
    async fn an_announced_but_untaken_step_gets_a_continue_nudge() {
        let (runner, event_rx, started, _workspace) = scripted_runner(vec![
            read_then_say_turn("I found the root cause. Let me confirm and apply the fix."),
            answer_turn("Fixed the bug and the tests pass."),
            answer_turn("never reached"),
        ])
        .await;
        let inputs = runner.scripted_inputs.clone();
        let kinds = runner.scripted_kinds.clone();

        run_headless(runner, event_rx, CODING_TASK.to_string())
            .await
            .expect("the run exits 0");

        assert_eq!(*started.lock().unwrap(), 2, "the turn, then one nudge");
        assert_eq!(inputs.lock().unwrap()[1], ANNOUNCED_STEP_NUDGE);
        assert_eq!(
            *kinds.lock().unwrap(),
            [TurnKind::Human, TurnKind::ProtocolFollowUp],
            "the nudge is chatty's own follow-up"
        );
    }

    /// AGE-1316: the late-game deadline `run_headless` sends is chatty's own
    /// follow-up, though its text is shown like a person's message.
    #[tokio::test]
    async fn the_late_game_deadline_is_a_follow_up() {
        let (mut runner, event_rx, _started, workspace) = scripted_runner(vec![
            answer_turn("Still looking into it."),
            answer_turn("The answer is 42."),
            answer_turn("never reached"),
            answer_turn("never reached"),
        ])
        .await;
        runner.execution_settings.max_agent_turns = 3;
        // The turn the deadline starts writes the answer, so the run ends
        // there instead of asking for one past the scripted turns.
        let answer = workspace.path().join("answer.txt");
        let turns: Arc<Mutex<usize>> = Arc::default();
        runner.set_event_observer(Arc::new(move |event| {
            if matches!(event, chatty_core::session::SessionEvent::TurnStarted) {
                let mut turns = turns.lock().unwrap();
                *turns += 1;
                if *turns == 2 {
                    std::fs::write(&answer, "42").unwrap();
                }
            }
        }));
        let inputs = runner.scripted_inputs.clone();
        let kinds = runner.scripted_kinds.clone();

        let _ = run_headless(
            runner,
            event_rx,
            "How many? Write ONLY the answer to /app/answer.txt".to_string(),
        )
        .await;

        let inputs = inputs.lock().unwrap().clone();
        let kinds = kinds.lock().unwrap().clone();
        let at = inputs
            .iter()
            .position(|text| text.starts_with("DEADLINE:"))
            .unwrap_or_else(|| panic!("the deadline was sent: {inputs:?}"));
        assert_eq!(kinds[0], TurnKind::Human, "the task is a person's turn");
        assert_eq!(
            kinds[at],
            TurnKind::ProtocolFollowUp,
            "the deadline is chatty's own follow-up"
        );
    }

    /// A turn that calls the same tool with the same arguments twice.
    fn repeating_turn() -> Scenario {
        let mut items = Vec::new();
        for i in 0..2 {
            let id = format!("call_repeat_{i}");
            items.push(ScriptedItem::Chunk(StreamChunk::ToolCallStarted {
                id: id.clone(),
                name: "read_file".into(),
            }));
            items.push(ScriptedItem::Chunk(StreamChunk::ToolCallInput {
                id: id.clone(),
                arguments: r#"{"path":"src/lib.rs"}"#.into(),
            }));
            items.push(ScriptedItem::Chunk(StreamChunk::ToolCallResult {
                id,
                result: "fn f() {}".into(),
            }));
        }
        items.push(ScriptedItem::Chunk(StreamChunk::Done));
        Scenario {
            name: "repeating",
            progress: Vec::new(),
            items,
        }
    }

    /// AGE-1316: the loop pivot `run_headless` sends is a follow-up.
    #[tokio::test]
    async fn the_loop_pivot_is_a_follow_up() {
        let (runner, event_rx, _started, _workspace) = scripted_runner(vec![
            repeating_turn(),
            answer_turn("Fixed the bug and the tests pass."),
            answer_turn("never reached"),
        ])
        .await;
        let inputs = runner.scripted_inputs.clone();
        let kinds = runner.scripted_kinds.clone();

        let _ = run_headless(runner, event_rx, CODING_TASK.to_string()).await;

        let inputs = inputs.lock().unwrap().clone();
        let kinds = kinds.lock().unwrap().clone();
        let at = inputs
            .iter()
            .position(|text| text.starts_with("LOOP DETECTED"))
            .unwrap_or_else(|| panic!("the pivot was sent: {inputs:?}"));
        assert_eq!(kinds[0], TurnKind::Human);
        assert_eq!(
            kinds[at],
            TurnKind::ProtocolFollowUp,
            "the pivot is chatty's own follow-up"
        );
    }

    #[tokio::test]
    async fn announced_step_nudges_are_bounded() {
        let mut turns: Vec<Scenario> = (0..MAX_ANNOUNCED_STEP_NUDGES + 2)
            .map(|_| answer_turn("Let me check when do_query() is called:"))
            .collect();
        turns.push(answer_turn("never reached"));
        let (runner, event_rx, started, _workspace) = scripted_runner(turns).await;

        run_headless(runner, event_rx, CODING_TASK.to_string())
            .await
            .expect("the run exits 0");

        assert_eq!(
            *started.lock().unwrap(),
            1 + MAX_ANNOUNCED_STEP_NUDGES,
            "the first turn plus the bounded nudges"
        );
    }

    #[tokio::test]
    async fn a_closing_line_or_an_announcement_before_a_tool_call_is_not_nudged() {
        for closing in [
            "Fixed the bug; the tests pass. Let me know if you want more.",
            "Fixed the bug; the tests pass.",
        ] {
            let (runner, event_rx, started, _workspace) =
                scripted_runner(vec![read_then_say_turn(closing), answer_turn("never")]).await;

            run_headless(runner, event_rx, CODING_TASK.to_string())
                .await
                .expect("the run exits 0");

            assert_eq!(*started.lock().unwrap(), 1, "{closing}");
        }
    }

    /// A turn that writes a plan and then ends on `closing` with no further
    /// tool call, so the session queues its todo-protocol follow-up after
    /// the turn ends.
    fn plan_then_say_turn(closing: &str) -> Scenario {
        Scenario {
            name: "plan_then_say",
            progress: Vec::new(),
            items: vec![
                ScriptedItem::Chunk(StreamChunk::ToolCallStarted {
                    id: "call_plan".into(),
                    name: "write_todos".into(),
                }),
                ScriptedItem::Chunk(StreamChunk::ToolCallInput {
                    id: "call_plan".into(),
                    arguments: r#"{"goal":"fix","todos":[]}"#.into(),
                }),
                ScriptedItem::Chunk(StreamChunk::ToolCallResult {
                    id: "call_plan".into(),
                    result: "ok".into(),
                }),
                ScriptedItem::Chunk(StreamChunk::Text(closing.to_string())),
                ScriptedItem::Chunk(StreamChunk::Done),
            ],
        }
    }

    /// The session emits its todo-protocol follow-up after `TurnEnded`.
    /// Headless never delivered it: the loop broke at `StreamCompleted`
    /// before the event was read. A nudge sent at that `StreamCompleted`
    /// keeps the loop reading, so the follow-up used to land in the mailbox
    /// and start a third turn once the nudge pass ended — a turn nobody
    /// waits for. Headless sequences its own passes; the session's
    /// follow-up is dropped, as it always was.
    #[tokio::test]
    async fn the_sessions_todo_follow_up_never_runs_behind_a_headless_pass() {
        let (mut runner, event_rx, started, _workspace) = scripted_runner(vec![
            plan_then_say_turn("The plan is written. Let me apply the fix."),
            answer_turn("Fixed."),
            answer_turn("never reached"),
        ])
        .await;
        let inputs = runner.scripted_inputs.clone();
        // A scripted tool call never runs the tool: stand in for
        // `write_todos` when its call starts, after the turn's reset.
        let controller = runner
            .session
            .conversation()
            .expect("the conversation exists")
            .agent()
            .task_controller();
        let counter = started.clone();
        runner.set_event_observer(Arc::new(move |event| match event {
            chatty_core::session::SessionEvent::TurnStarted => {
                *counter.lock().unwrap() += 1;
            }
            chatty_core::session::SessionEvent::ToolCallStarted { name, .. }
                if name == "write_todos" =>
            {
                controller
                    .write_todos(
                        Some("fix".to_string()),
                        vec![chatty_core::services::TodoEntry::pending(
                            "t1",
                            "Fix it",
                            "Apply the fix",
                        )],
                    )
                    .expect("the plan is accepted");
            }
            _ => {}
        }));

        run_headless(runner, event_rx, CODING_TASK.to_string())
            .await
            .expect("the run exits 0");

        let inputs = inputs.lock().unwrap();
        assert_eq!(
            inputs.len(),
            2,
            "the turn and its nudge, and nothing queued behind them: {inputs:?}"
        );
        assert_eq!(inputs[1], ANNOUNCED_STEP_NUDGE);
        assert_eq!(*started.lock().unwrap(), 2);
    }

    /// A turn past the verbosity limit that still ends by announcing a
    /// step belongs to the overflow path: its own prompts, then
    /// finalization once they run out, never a nudge on top.
    #[tokio::test]
    async fn an_overflowing_turn_gets_the_overflow_prompts_and_no_nudge() {
        let overflowing = format!(
            "{} Let me apply the fix.",
            "The parser drops the argument. ".repeat(200)
        );
        let mut turns: Vec<Scenario> = (0..=MAX_TEXT_OVERFLOW_RECOVERY_ATTEMPTS)
            .map(|_| answer_turn(&overflowing))
            .collect();
        turns.push(answer_turn("never reached"));
        let (runner, event_rx, started, _workspace) = scripted_runner(turns).await;
        let inputs = runner.scripted_inputs.clone();

        run_headless(runner, event_rx, CODING_TASK.to_string())
            .await
            .expect("the run exits 0");

        assert_eq!(
            *started.lock().unwrap(),
            1 + MAX_TEXT_OVERFLOW_RECOVERY_ATTEMPTS,
            "the turn and its overflow prompts, no nudge after them"
        );
        assert!(
            inputs
                .lock()
                .unwrap()
                .iter()
                .all(|input| input != ANNOUNCED_STEP_NUDGE),
            "{:?}",
            inputs.lock().unwrap()
        );
    }
}

/// AGE-1295: the long-text nudge names `final_answer` only for a run that
/// offers it (an answer-file task). A team worker has no such tool; told to
/// call it, a researcher said so and sent its note again.
#[test]
fn the_text_overflow_nudge_names_final_answer_only_where_it_exists() {
    assert!(text_overflow_recovery_prompt(true).contains("final_answer"));
    let worker = text_overflow_recovery_prompt(false);
    assert!(!worker.contains("final_answer"), "{worker}");
    assert!(worker.contains("no tool call is needed"), "{worker}");
}

/// AGE-1439: a typed budget stop ends the run from `invoke_agent`,
/// `search_web` and `fetch` errors only.
#[test]
fn a_budget_stop_from_search_web_or_fetch_ends_the_run() {
    let headline = Some("Budget spent");
    for tool in ["invoke_agent", "search_web", "fetch"] {
        assert!(tool_error_is_budget_stop(tool, headline), "{tool}");
    }
    assert!(!tool_error_is_budget_stop("read_file", headline));
    assert!(!tool_error_is_budget_stop("search_web", None));
}

/// AGE-2230: a member of a resumed local team starts in the `--workspace`
/// directory, as in a fresh run, even when the process itself starts
/// elsewhere. The member is a stand-in executable (`CHATTY_WORKER_EXE`) that
/// writes down its working directory and arguments, then exits.
#[test]
fn a_resumed_teams_member_starts_in_the_workspace() {
    use chatty_core::settings::models::execution_settings::ExecutionSettingsModel;
    use chatty_core::settings::models::models_store::ModelConfig;
    use chatty_core::settings::models::providers_store::{ProviderConfig, ProviderType};
    use chatty_core::testing::fake_model::{FakeDaemon, Reply, Script};
    use std::os::unix::fs::PermissionsExt;

    const MODEL: &str = "resume-cwd-model";
    fn write(path: &std::path::Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let root = tempfile::tempdir().unwrap();
    let base = root.path().canonicalize().unwrap();
    let ws = base.join("elsewhere-fs").join("workspace");
    let start = base.join("start-here");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&start).unwrap();
    let home = base.join("home");
    let config = home.join("config").join("chatty");

    let daemon = FakeDaemon::scripted(Script::new().route(
        MODEL,
        [
            Reply::tool_call(
                "invoke_agent",
                serde_json::json!({"agent": "developer", "prompt": "build"}),
            ),
            Reply::text("done"),
        ],
    ));
    let provider = ProviderConfig::new("Fake".to_string(), ProviderType::Ollama)
        .with_base_url(daemon.base_url());
    let model = ModelConfig::new(
        MODEL.to_string(),
        MODEL.to_string(),
        ProviderType::Ollama,
        MODEL.to_string(),
    );
    let execution = ExecutionSettingsModel {
        workspace_dir: Some(
            base.join("not-the-workspace")
                .to_string_lossy()
                .into_owned(),
        ),
        fetch_enabled: false,
        memory_enabled: false,
        approval_mode: chatty_tool_api::execution_types::ApprovalMode::AutoApproveAll,
        ..ExecutionSettingsModel::default()
    };
    write(
        &config.join("providers.json"),
        &serde_json::json!([provider]).to_string(),
    );
    write(
        &config.join("models.json"),
        &serde_json::json!([model]).to_string(),
    );
    write(
        &config.join("execution_settings.json"),
        &serde_json::to_string(&execution).unwrap(),
    );
    let agents = ws.join(".chatty/agents");
    write(
        &agents.join("lead.toml"),
        &format!(
            "[agent]\nname = \"lead\"\nmodel = \"{MODEL}\"\n[tools]\nprofile = \"coordinator\"\n[swarm]\ndelegates_to = [\"developer\"]\n"
        ),
    );
    write(
        &agents.join("developer.toml"),
        &format!("[agent]\nname = \"developer\"\nmodel = \"{MODEL}\"\n"),
    );
    write(
        &ws.join(".chatty/teams/devteam/team.json"),
        r#"{"leader":"lead","agents":["developer"]}"#,
    );
    // An earlier session's record makes this a resumed team.
    write(
        &ws.join(".chatty/team-state/devteam.json"),
        r#"{"schema":1,"outcome":"deadline","final_answer":"x","open_todos":[]}"#,
    );
    let seen = base.join("member-cwd.txt");
    let member = base.join("member.sh");
    write(
        &member,
        &format!(
            "#!/bin/sh\npwd -P > '{0}'\necho \"$@\" >> '{0}'\nexit 1\n",
            seen.display()
        ),
    );
    std::fs::set_permissions(&member, std::fs::Permissions::from_mode(0o755)).unwrap();

    let output = std::process::Command::new(chatty_tui_binary())
        .args([
            "--headless",
            "-m",
            "Work.",
            "--team",
            "devteam",
            "--workspace",
        ])
        .arg(&ws)
        .current_dir(&start)
        .env("CHATTY_WORKER_EXE", &member)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_RUNTIME_DIR", home.join("run"))
        .env("CHATTY_SECRET_STORE", "file")
        .output()
        .expect("chatty-tui runs");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Resuming team devteam"),
        "the run is a resumed one:\n{stderr}"
    );
    let text = std::fs::read_to_string(&seen)
        .unwrap_or_else(|e| panic!("the member never started ({e}):\n{stderr}"));
    let mut lines = text.lines();
    assert_eq!(
        std::path::Path::new(lines.next().unwrap()),
        ws.as_path(),
        "the member's working directory is --workspace"
    );
    assert!(
        lines
            .next()
            .unwrap_or("")
            .contains(&format!("--workspace {}", ws.display())),
        "the member is given --workspace: {text}"
    );
}

/// The `chatty-tui` binary the tests' workers run: the one next to the
/// test binary's profile directory.
fn chatty_tui_binary() -> std::path::PathBuf {
    chatty_core::tools::worker_executable()
}
