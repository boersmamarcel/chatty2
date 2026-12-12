use std::cell::RefCell;
use std::rc::Rc;

use chatty_wasm_runtime::test_support::fixture_path;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::*;
use crate::agent_spec::{AgentSpec, PluginLimits};
use crate::factories::agent_factory::{AgentBuildContext, AgentServices};
use crate::models::token_usage::ModelRef;
use crate::services::StreamSurface;
use crate::session::{AgentSession, AgentSessionConfig, SessionEvent, TurnInput};
use crate::settings::models::execution_settings::ExecutionSettingsModel;
use crate::settings::models::providers_store::ProviderType;
use crate::testing::fake_model::{FakeDaemon, RecordedRequest, Reply, Script, sse_stream};

/// `target/wasm-fixtures`: one directory per staged module, each with
/// its own `module.toml` — a module directory as a host has one.
fn fixtures_root() -> PathBuf {
    fixture_path("echo")
        .parent()
        .and_then(|dir| dir.parent())
        .expect("fixtures live in target/wasm-fixtures/<name>/")
        .to_path_buf()
}

fn host() -> PluginHost {
    PluginHost {
        module_roots: vec![fixtures_root()],
        ..PluginHost::default()
    }
}

fn plugin(module: &str) -> PluginSpec {
    PluginSpec {
        module: module.to_string(),
        ..PluginSpec::default()
    }
}

fn model(provider: ProviderType, id: &str) -> ModelConfig {
    ModelConfig::new(id.to_string(), id.to_string(), provider, id.to_string())
}

async fn load_one(spec: PluginSpec) -> Result<LoadedPlugin> {
    load_plugins(&[spec], &host(), &model(ProviderType::Ollama, "m"))
        .await
        .map(|mut plugins| plugins.remove(0))
}

fn tool_of(plugin: &LoadedPlugin, name: &str) -> PluginTool {
    PluginTool::all(
        plugin,
        &PluginApprovals {
            pending: None,
            mode: ApprovalMode::AlwaysAsk,
        },
    )
    .into_iter()
    .find(|tool| tool.definition().name == name)
    .unwrap_or_else(|| panic!("{name} is registered"))
}

/// PL-H5a: a plugin whose `.wasm` no longer matches its install
/// record is refused with the hash error, as at a registry load.
#[tokio::test(flavor = "multi_thread")]
async fn plugin_with_a_tampered_install_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("echo");
    std::fs::create_dir_all(&dir).unwrap();
    let staged = fixture_path("echo").parent().unwrap().to_path_buf();
    for file in ["echo.wasm", "module.toml"] {
        std::fs::copy(staged.join(file), dir.join(file)).unwrap();
    }
    chatty_module_registry::InstallRecord::new(
        b"other bytes",
        chatty_module_registry::TrustLevel::Signed,
        None,
    )
    .write(&dir)
    .unwrap();
    let host = PluginHost {
        module_roots: vec![root.path().to_path_buf()],
        ..PluginHost::default()
    };
    let err = load_plugins(&[plugin("echo")], &host, &model(ProviderType::Ollama, "m"))
        .await
        .err()
        .expect("a tampered plugin must not load");
    assert!(format!("{err:#}").contains("hash mismatch"), "{err:#}");
}

// -- names, approvals, limits --------------------------------------------

/// `<plugin>__<tool>` passes the strictest provider rule (OpenAI-wire:
/// `^[a-zA-Z0-9_-]{1,64}$`); `<plugin>.<tool>` does not, which is why it
/// is only the display name.
#[test]
fn plugin_tool_names_are_legal_on_every_provider() {
    let name = plugin_tool_name("echo", "reverse");
    assert_eq!(name, "echo__reverse");
    assert!(is_provider_tool_name(&name));
    assert!(!is_provider_tool_name("echo.reverse"));
    assert!(!is_provider_tool_name(""));
    assert!(!is_provider_tool_name(&"a".repeat(MAX_TOOL_NAME_LEN + 1)));
    assert!(is_provider_tool_name(&"a".repeat(MAX_TOOL_NAME_LEN)));
    assert_eq!(
        plugin_tool_display_name(&name).as_deref(),
        Some("echo.reverse")
    );
    assert_eq!(plugin_tool_display_name("read_file"), None);

    let too_long = chatty_wasm_runtime::ToolDefinition {
        name: "t".repeat(60),
        description: String::new(),
        parameters_schema: String::new(),
    };
    let err = tool_def("echo", too_long).unwrap_err().to_string();
    assert!(err.contains("not a legal tool name"), "{err}");
}

/// PL-U2 §4: a call asks first only when a grant is side-effecting —
/// decided by the grants, never by what the tool is called. No v1
/// capability is side-effecting (PL-U4 §4).
#[test]
fn approval_follows_the_grants_not_the_tool_name() {
    let grants = |list: &[&str]| {
        list.iter()
            .map(|g| g.parse::<Grant>().unwrap())
            .collect::<Vec<_>>()
    };
    assert!(!plugin_needs_approval(&grants(&[])));
    assert!(!plugin_needs_approval(&grants(&[
        "llm", "config", "logging", "file", "billing"
    ])));
}

/// The module's `[resources]` and the spec's `limits` can only lower
/// the host's limits, and nothing passes the ceilings.
#[test]
fn limits_are_only_ever_lowered() {
    let manifest = ModuleManifest::from_str(
        "[module]\nname = \"m\"\nversion = \"1.0.0\"\nwasm = \"m.wasm\"\n\n\
             [resources]\nmax_memory_mb = 32\nmax_execution_ms = 5000\n",
        std::path::Path::new("/modules/m/module.toml"),
    )
    .unwrap();
    let mut spec = plugin("m");
    assert_eq!(limits_for(&manifest, &spec).max_execution_ms, 5000);
    spec.limits = PluginLimits {
        max_memory_mb: Some(1024),
        max_execution_ms: Some(200),
    };
    let limits = limits_for(&manifest, &spec);
    assert_eq!(limits.max_execution_ms, 200);
    assert_eq!(
        limits.max_memory_bytes,
        32 * 1024 * 1024,
        "a spec cannot raise it"
    );
}

// -- loading and calling --------------------------------------------------

/// The echo plugin loads from a module directory by its module name and
/// its `reverse` tool runs in-process.
#[tokio::test(flavor = "multi_thread")]
async fn echo_plugin_reverse_runs_in_process() {
    let echo = load_one(plugin("echo")).await.expect("echo loads");
    let names: Vec<_> = echo.tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["echo__echo", "echo__reverse", "echo__count_words"]);
    let reverse = tool_of(&echo, "echo__reverse");
    assert_eq!(reverse.definition().tool, "reverse");
    let out = reverse
        .call(serde_json::json!({ "input": "hello" }))
        .await
        .expect("reverse runs");
    assert_eq!(out, "olleh");
}

/// A plugin the host does not have, or has at another version, fails
/// the load with a reason naming it.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_that_does_not_resolve_fails_the_load() {
    let err = load_one(plugin("no-such-module"))
        .await
        .err()
        .expect("an unknown module fails")
        .to_string();
    assert!(err.contains("no module named `no-such-module`"), "{err}");

    let mut wrong_version = plugin("echo");
    wrong_version.version = Some("^0.3".to_string());
    let err = format!(
        "{:#}",
        load_one(wrong_version)
            .await
            .err()
            .expect("0.2.0 is not ^0.3")
    );
    assert!(err.contains("the spec asks for ^0.3"), "{err}");

    let mut right_version = plugin("echo");
    right_version.version = Some("^0.2".to_string());
    load_one(right_version).await.expect("0.2.0 is ^0.2");
}

/// A `spin` plugin's tool runs past its (spec-lowered) deadline: the
/// call fails with the deadline as its reason, named after the tool, in
/// the `Error:` form the stream recognises as a failure. The deadline is
/// kept well under the time `spin` takes to burn the default fuel budget
/// (a few hundred ms), or fuel would end the call first.
#[tokio::test(flavor = "multi_thread")]
async fn spin_plugin_deadline_is_a_tool_error_with_its_reason() {
    let mut spec = plugin("spin");
    spec.limits.max_execution_ms = Some(50);
    let spin = load_one(spec).await.expect("spin loads");
    let tool = tool_of(&spin, "spin__spin");
    let err = tool
        .call(serde_json::json!({}))
        .await
        .expect_err("spin never returns");
    let message = map_tool_error("spin__spin", err).to_string();
    assert!(message.starts_with("Error: spin__spin:"), "{message}");
    assert!(message.contains("deadline exceeded"), "{message}");

    // The instance was dropped on the interrupt and comes back.
    let err = tool.call(serde_json::json!({})).await.unwrap_err();
    assert!(err.to_string().contains("deadline exceeded"), "{err}");
}

/// A plugin granted a side-effecting capability asks before every call;
/// with no one to ask, the call is refused without running. (No v1
/// grant is side-effecting, so the tool is built as one would be.)
#[tokio::test(flavor = "multi_thread")]
async fn a_side_effecting_grant_needs_an_approver() {
    let echo = load_one(plugin("echo")).await.expect("echo loads");
    let mut tool = tool_of(&echo, "echo__reverse");
    tool.approvals = Some(PluginApprovals {
        pending: None,
        mode: ApprovalMode::AlwaysAsk,
    });
    let err = tool
        .call(serde_json::json!({ "input": "x" }))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("needs approval"), "{err}");
}

// -- grants (PL-U4) --------------------------------------------------------

/// PL-U4's first verify line: an echo plugin granted nothing (it
/// requests nothing) still loads and runs.
#[tokio::test(flavor = "multi_thread")]
async fn an_echo_plugin_granted_nothing_still_runs() {
    let echo = load_one(plugin("echo")).await.expect("echo loads");
    assert!(echo.requested.is_empty() && echo.grants.is_empty());
    let out = tool_of(&echo, "echo__echo")
        .call(serde_json::json!({ "input": "hi" }))
        .await
        .expect("echo runs with nothing granted");
    assert_eq!(out, "hi");
}

/// PL-U4's third verify line: a spec granting `file` to a plugin that
/// does not request it fails as an invalid spec, naming the plugin, the
/// grant and what it does request.
#[tokio::test(flavor = "multi_thread")]
async fn a_spec_granting_file_to_a_plugin_that_did_not_request_it_fails_validation() {
    let mut spec = plugin("echo");
    spec.grants = vec![Grant::File { root: None }];
    let err = load_one(spec).await.err().expect("echo requests no `file`");
    let message = format!("{err:#}");
    assert!(err.downcast_ref::<SpecErrors>().is_some(), "{message}");
    assert!(message.starts_with("invalid agent spec:"), "{message}");
    assert!(
        message.contains(
            "plugin `echo` is granted `file`, which it does not request (it requests nothing)"
        ),
        "{message}"
    );

    // Granting what it requests loads.
    let mut spec = plugin("config-reader");
    spec.grants = vec![Grant::Config];
    let reader = load_one(spec).await.expect("config is requested");
    assert_eq!(reader.requested, ["config"]);
}

/// `file` reads below the module's `[files] root` only when granted;
/// `file:<root>` reads below that root instead.
#[tokio::test(flavor = "multi_thread")]
async fn file_reads_follow_the_file_grant() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("granted.bin"), b"four").unwrap();
    let read = |grants: Vec<Grant>, path: &'static str| async move {
        let mut spec = plugin("file-reader");
        spec.grants = grants;
        let reader = load_one(spec).await.expect("file-reader loads");
        tool_of(&reader, "file-reader__read")
            .call(serde_json::json!({ "input": path }))
            .await
    };
    let err = read(vec![], "granted.bin").await.unwrap_err();
    assert!(
        err.to_string()
            .contains("capability file not granted to this agent"),
        "{err}"
    );
    let granted = Grant::File {
        root: Some(root.path().to_path_buf()),
    };
    assert_eq!(read(vec![granted], "granted.bin").await.unwrap(), "4");
}

// -- inside a turn --------------------------------------------------------

/// One spec turn through a real [`AgentSession`] against `provider`:
/// the events it emitted and the session after `finish_turn`.
async fn run_turn(
    spec: AgentSpec,
    model_config: ModelConfig,
    provider: ProviderConfig,
) -> (Vec<SessionEvent>, AgentSession) {
    run_metered_turn(spec, model_config, provider, Arc::default()).await
}

/// [`run_turn`] with the plugins called through `meter`.
async fn run_metered_turn(
    spec: AgentSpec,
    model_config: ModelConfig,
    provider: ProviderConfig,
    meter: Arc<ModuleMeter>,
) -> (Vec<SessionEvent>, AgentSession) {
    let _ = crate::init_repositories();
    let workspace = tempfile::tempdir().expect("a workspace");
    let settings = ExecutionSettingsModel {
        workspace_dir: Some(workspace.path().to_string_lossy().into_owned()),
        fetch_enabled: false,
        ..ExecutionSettingsModel::default()
    };
    let built = AgentBuildContext::from_spec(
        &spec,
        AgentServices {
            exec_settings: Some(settings.clone()),
            plugin_host: PluginHost {
                models: vec![model_config.clone()],
                providers: vec![provider.clone()],
                meter,
                ..host()
            },
            ..AgentServices::default()
        },
    )
    .expect("the spec builds");
    let mut session = AgentSession::new(AgentSessionConfig {
        execution_settings: settings,
        surface: StreamSurface::Headless,
        loop_guard: false,
    });
    session
        .create_conversation(
            "plugins".to_string(),
            "Plugins".to_string(),
            &model_config,
            &provider,
            built.context,
        )
        .await
        .expect("the agent builds with its plugins");

    let events: Rc<RefCell<Vec<SessionEvent>>> = Rc::default();
    let sink = events.clone();
    session
        .begin_turn(TurnInput::text("go"), move |event| {
            sink.borrow_mut().push(event)
        })
        .expect("the turn starts")
        .await;
    let events = Rc::try_unwrap(events).unwrap().into_inner();
    for event in &events {
        session.apply(event);
    }
    session.finish_turn(None, vec![]);
    (events, session)
}

fn spec_with(plugins: Vec<PluginSpec>, profile: Option<&str>) -> AgentSpec {
    let mut spec = AgentSpec::named("plugin-user");
    spec.tools.profile = profile.map(str::to_string);
    spec.plugins = plugins;
    spec
}

fn ollama(daemon: &FakeDaemon) -> ProviderConfig {
    ProviderConfig::new("Fake".to_string(), ProviderType::Ollama).with_base_url(daemon.base_url())
}

fn tool_names(request: &RecordedRequest) -> Vec<String> {
    request.json()["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|t| t["function"]["name"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn no_error(events: &[SessionEvent]) {
    if let Some(SessionEvent::Error(error)) =
        events.iter().find(|e| matches!(e, SessionEvent::Error(_)))
    {
        panic!("the turn failed: {error:?}");
    }
}

/// PL-U2's first verify line, in-process: a spec listing the echo
/// plugin gets `echo__reverse` as a tool of its own, the model
/// calls it, and the reversed string is the tool result it reads next.
/// A `reviewer` profile does not take the plugin away: the spec is the
/// plugin's allow-list.
#[tokio::test(flavor = "multi_thread")]
async fn a_spec_plugin_tool_is_called_inside_the_turn() {
    let key = "plugin-echo-model";
    let daemon = FakeDaemon::scripted(Script::new().route(
        key,
        [
            Reply::tool_call("echo__reverse", serde_json::json!({ "input": "hello" })),
            Reply::text("It is olleh."),
        ],
    ));
    let (events, session) = run_turn(
        spec_with(vec![plugin("echo")], Some("reviewer")),
        model(ProviderType::Ollama, key),
        ollama(&daemon),
    )
    .await;
    no_error(&events);

    let requests = daemon.requests();
    let tools = tool_names(&requests[0]);
    assert!(tools.contains(&"echo__reverse".to_string()), "{tools:?}");
    assert!(
        events.iter().any(|e| matches!(
            e,
            SessionEvent::ToolCallResult { result, .. } if result.contains("olleh")
        )),
        "the tool result is the reversed string"
    );
    assert!(
        String::from_utf8_lossy(&requests[1].body).contains("olleh"),
        "the model reads the result on its next request"
    );
    let trace = session.conversation().unwrap().token_usage();
    assert_eq!(trace.message_usages.len(), 1, "no plugin spent anything");

    // Without the plugin in the spec, the same profile has no such tool.
    let daemon = FakeDaemon::scripted(Script::new().route(key, [Reply::text("ok")]));
    run_turn(
        spec_with(vec![], Some("reviewer")),
        model(ProviderType::Ollama, key),
        ollama(&daemon),
    )
    .await;
    let tools = tool_names(&daemon.requests()[0]);
    assert!(!tools.iter().any(|t| t.contains("__")), "{tools:?}");
}

/// PL-U2's deadline line: a `spin` plugin's tool runs out its deadline,
/// the model is told why, and the turn goes on to an answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_deadline_reaches_the_model_and_the_turn_continues() {
    let key = "plugin-spin-model";
    let daemon = FakeDaemon::scripted(Script::new().route(
        key,
        [
            Reply::tool_call("spin__spin", serde_json::json!({})),
            Reply::text("The spin tool timed out; moving on."),
        ],
    ));
    let mut spin = plugin("spin");
    spin.limits.max_execution_ms = Some(50);
    let (events, _session) = run_turn(
        spec_with(vec![spin], Some("coordinator")),
        model(ProviderType::Ollama, key),
        ollama(&daemon),
    )
    .await;
    no_error(&events);

    let failure = events
        .iter()
        .find_map(|e| match e {
            SessionEvent::ToolCallError { error, .. } => Some(error.clone()),
            SessionEvent::ToolCallResult { result, .. } if result.starts_with("Error:") => {
                Some(result.clone())
            }
            _ => None,
        })
        .expect("the spin call failed");
    assert!(failure.contains("spin__spin"), "{failure}");
    assert!(failure.contains("deadline exceeded"), "{failure}");
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2, "the turn went on after the error");
    assert!(
        String::from_utf8_lossy(&requests[1].body).contains("deadline exceeded"),
        "the model reads why the call failed"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, SessionEvent::Text(text) if text.contains("moving on")))
    );
}

/// PL-U4's second verify line, inside a turn: a `config-reader` plugin
/// the spec did not grant `config` still loads, its `config::get` is
/// refused, and the refusal is what the model reads as the tool result;
/// the turn goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_config_reader_not_granted_config_gets_the_refusal_in_its_tool_result() {
    let key = "plugin-config-model";
    let daemon = FakeDaemon::scripted(Script::new().route(
        key,
        [
            Reply::tool_call(
                "config-reader__get",
                serde_json::json!({ "input": "greeting" }),
            ),
            Reply::text("The plugin may not read its config."),
        ],
    ));
    let (events, _session) = run_turn(
        spec_with(vec![plugin("config-reader")], Some("coordinator")),
        model(ProviderType::Ollama, key),
        ollama(&daemon),
    )
    .await;
    no_error(&events);

    let refusal = "capability config not granted to this agent";
    let result = events
        .iter()
        .find_map(|e| match e {
            SessionEvent::ToolCallError { error, .. } => Some(error.clone()),
            SessionEvent::ToolCallResult { result, .. } => Some(result.clone()),
            _ => None,
        })
        .expect("the config-reader call reported back");
    assert!(result.contains("config-reader__get"), "{result}");
    assert!(result.contains(refusal), "{result}");
    assert!(
        !result.contains("hello from module.toml"),
        "the value must not leak: {result}"
    );
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2, "the turn went on after the refusal");
    assert!(
        String::from_utf8_lossy(&requests[1].body).contains(refusal),
        "the model reads the refusal"
    );
}

/// PL-U2's usage line: a plugin's `llm::complete` call is part of the
/// turn's totals as a line of its own, attributed to the plugin and
/// naming the model that served it and when — never a price of its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugins_llm_usage_is_its_own_line_in_the_turns_totals() {
    let key = "plugin-ask-model";
    let daemon = FakeDaemon::scripted(Script::new().route(
        key,
        [
            Reply::tool_call("slow-host__ask", serde_json::json!({ "input": "2+2?" })),
            // The plugin's own request, on the calling agent's model.
            Reply::Usage {
                input: 70,
                output: 30,
                cache_read: 0,
            },
            Reply::text("4"),
            Reply::text("The plugin says 4."),
        ],
    ));
    let mut slow_host = plugin("slow-host");
    slow_host.grants = vec![Grant::Llm];
    let (events, session) = run_turn(
        spec_with(vec![slow_host], Some("coordinator")),
        model(ProviderType::Ollama, key),
        ollama(&daemon),
    )
    .await;
    no_error(&events);
    assert!(events.iter().any(|e| matches!(
        e,
        SessionEvent::ToolCallResult { result, .. } if result.contains('4')
    )));

    let plugin_lines: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            SessionEvent::PluginUsage(line) => Some(line),
            _ => None,
        })
        .collect();
    assert_eq!(plugin_lines.len(), 1, "one line for the one plugin");
    let usage = session.conversation().unwrap().token_usage();
    let line = usage
        .message_usages
        .iter()
        .find(|line| line.plugin.as_deref() == Some("slow-host"))
        .expect("the plugin's line is on the conversation");
    assert_eq!((line.input_tokens, line.output_tokens), (70, 30));
    assert_eq!(
        line.model,
        Some(ModelRef {
            provider: ProviderType::Ollama,
            model_id: key.to_string(),
        })
    );
    assert!(line.at.is_some(), "the line says when it was spent");
    let own = usage.last_usage().expect("the turn's own line");
    assert_eq!(own.plugin, None, "the last line is the agent's own");
    // Two agent requests at the kit's default (10 in, 5 out) plus the
    // plugin's one.
    assert_eq!(usage.total_input_tokens, 10 + 10 + 70);
    assert_eq!(usage.total_output_tokens, 5 + 5 + 30);
}

/// The `__` form against each provider's tool-name rule, on fake
/// servers that refuse a request the way the real ones do: an
/// OpenAI-wire server (OpenRouter, Azure OpenAI) answers a tool name
/// outside `^[a-zA-Z0-9_-]{1,64}$` with a 400, and Ollama is held to the
/// same rule here (it accepts more). A dot would fail all three.
#[tokio::test(flavor = "multi_thread")]
async fn plugin_tool_names_pass_each_providers_tool_name_rule() {
    struct ToolNameRule {
        ollama: bool,
    }
    impl Respond for ToolNameRule {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            let rule = regex::Regex::new("^[a-zA-Z0-9_-]{1,64}$").unwrap();
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            let names: Vec<&str> = body["tools"]
                .as_array()
                .into_iter()
                .flatten()
                // Chat completions nest the name under `function`; the
                // Responses API (Azure, AGE-858) keeps it at the top.
                .filter_map(|t| t["function"]["name"].as_str().or(t["name"].as_str()))
                .collect();
            if let Some(bad) = names.iter().find(|n| !rule.is_match(n)) {
                return ResponseTemplate::new(400).set_body_json(serde_json::json!({
                    "error": {
                        "message": format!("Invalid 'tools[].function.name': '{bad}'"),
                        "type": "invalid_request_error",
                    }
                }));
            }
            if !names.iter().any(|n| n.contains("__")) {
                return ResponseTemplate::new(500).set_body_string("no plugin tool sent");
            }
            if request.url.path().ends_with("/responses") {
                let completed = serde_json::json!({
                    "type": "response.completed", "sequence_number": 1,
                    "response": { "id": "resp", "object": "response", "created_at": 0,
                        "status": "completed", "model": "m", "tools": [],
                        "output": [{ "type": "message", "id": "msg", "role": "assistant",
                            "status": "completed", "content": [{ "type": "output_text",
                                "text": "ok", "annotations": [] }] }],
                        "usage": { "input_tokens": 1, "output_tokens": 1,
                            "total_tokens": 2 } },
                });
                let delta = serde_json::json!({
                    "type": "response.output_text.delta", "item_id": "msg",
                    "output_index": 0, "content_index": 0, "sequence_number": 0,
                    "delta": "ok",
                });
                return ResponseTemplate::new(200).set_body_raw(
                    format!(
                        "event: response.output_text.delta\ndata: {delta}\n\n\
                             event: response.completed\ndata: {completed}\n\n"
                    ),
                    "text/event-stream",
                );
            }
            if self.ollama {
                let record = serde_json::json!({
                    "model": "m", "created_at": "2026-01-01T00:00:00Z",
                    "message": { "role": "assistant", "content": "ok" },
                    "done": true, "done_reason": "stop",
                    "prompt_eval_count": 1, "eval_count": 1,
                });
                ResponseTemplate::new(200)
                    .set_body_raw(format!("{record}\n"), "application/x-ndjson")
            } else {
                ResponseTemplate::new(200).set_body_raw(
                    sse_stream(&[
                        serde_json::json!({ "id": "x", "model": "m", "choices": [{
                                "index": 0, "delta": { "role": "assistant", "content": "ok" },
                                "finish_reason": null }] }),
                        serde_json::json!({ "id": "x", "model": "m", "choices": [{
                                "index": 0, "delta": {}, "finish_reason": "stop" }],
                                "usage": { "prompt_tokens": 1, "completion_tokens": 1,
                                    "total_tokens": 2 } }),
                    ]),
                    "text/event-stream",
                )
            }
        }
    }

    for provider_type in [
        ProviderType::OpenRouter,
        ProviderType::AzureOpenAI,
        ProviderType::Ollama,
    ] {
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::method("POST"))
            .respond_with(ToolNameRule {
                ollama: provider_type == ProviderType::Ollama,
            })
            .mount(&server)
            .await;
        let provider = ProviderConfig::new("Fake".to_string(), provider_type.clone())
            .with_api_key("sk-fake".to_string())
            .with_base_url(server.uri());
        let (events, _) = run_turn(
            spec_with(vec![plugin("echo")], Some("coordinator")),
            model(provider_type.clone(), "m"),
            provider,
        )
        .await;
        no_error(&events);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, SessionEvent::Text(text) if text == "ok")),
            "{provider_type:?} accepted the plugin tool names"
        );
        // The same server refuses the dotted form.
        let dotted = reqwest::Client::new()
            .post(server.uri())
            .json(&serde_json::json!({ "tools": [
                    { "type": "function", "function": { "name": "echo.reverse" } }
                ] }))
            .send()
            .await
            .expect("the fake answers");
        assert_eq!(dotted.status(), 400, "{provider_type:?} refuses a dot");
    }
}

// -- metering (AGE-837) ---------------------------------------------------

/// A Hive registry that prices `echo` with `free_tier` free calls, has
/// `used` of them on record for this user, holds `balance` tokens, and
/// accepts usage reports.
async fn hive(free_tier: i32, used: i64, balance: i64) -> MockServer {
    use wiremock::matchers::{method, path};
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/modules/echo/pricing"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "module_name": "echo",
            "price_per_call": "2",
            "free_tier_calls": free_tier,
            "updated_at": "2026-10-03T00:00:00Z",
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/usage/me/modules"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "items": [{ "module_name": "echo", "total_invocations": used }],
            "total": 1,
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/credits/balance"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "balance_tokens": balance,
            "lifetime_purchased_tokens": balance,
            "lifetime_consumed_tokens": 0,
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/usage/report"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "accepted": 1, "duplicates": 0 })),
        )
        .mount(&server)
        .await;
    server
}

/// The meter a worker builds, with `echo` paid, against `server`, as a
/// signed-in user; its offline queue in `queue_dir`.
async fn paid_echo_meter(server: &MockServer, queue_dir: &std::path::Path) -> Arc<ModuleMeter> {
    let pair = hive_client::TokenPair {
        token: "access".to_string(),
        refresh_token: "refresh".to_string(),
        expires_at: chrono::Utc::now() + chrono::TimeDelta::hours(1),
    };
    let session = Arc::new(HiveSession::new(server.uri(), Some(pair)));
    let client = Arc::new(HiveRegistryClient::new(server.uri()).with_session(Arc::clone(&session)));
    let usage = Arc::new(UsageCollector::new(
        server.uri(),
        UsageCollectorConfig {
            queue_dir: queue_dir.to_path_buf(),
            ..UsageCollectorConfig::default()
        },
    ));
    usage.set_session(session).await;
    Arc::new(
        ModuleMeter::new(["echo".to_string()].into())
            .with_credit_guard(Arc::new(CreditGuard::with_default_ttl(client)))
            .with_usage_collector(usage)
            .flushing_each_call(),
    )
}

/// The usage events `server` received, in order.
async fn reported(server: &MockServer) -> Vec<serde_json::Value> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.url.path() == "/api/usage/report")
        .flat_map(|r| {
            let body: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
            body["events"].as_array().cloned().unwrap_or_default()
        })
        .collect()
}

async fn load_metered(meter: Arc<ModuleMeter>) -> LoadedPlugin {
    load_plugins(
        &[plugin("echo")],
        &PluginHost { meter, ..host() },
        &model(ProviderType::Ollama, "m"),
    )
    .await
    .expect("echo loads")
    .remove(0)
}

/// The marketplace tour's leak (AGE-837): a paid plugin a spec lists,
/// called by the model inside a turn with no free calls and 0 credits,
/// is refused before the guest runs — with the gateway's own message —
/// and nothing is reported. A meter with no credit guard (signed out)
/// refuses it too, instead of running it unbilled.
#[tokio::test(flavor = "multi_thread")]
async fn paid_plugin_in_spec_is_refused_without_credit() {
    let server = hive(0, 0, 0).await;
    let queue = tempfile::tempdir().unwrap();
    let key = "paid-plugin-model";
    let daemon = FakeDaemon::scripted(Script::new().route(
        key,
        [
            Reply::tool_call("echo__reverse", serde_json::json!({ "input": "hello" })),
            Reply::text("Refused."),
        ],
    ));
    let (events, _session) = run_metered_turn(
        spec_with(vec![plugin("echo")], None),
        model(ProviderType::Ollama, key),
        ollama(&daemon),
        paid_echo_meter(&server, queue.path()).await,
    )
    .await;
    no_error(&events);
    let result = events
        .iter()
        .find_map(|e| match e {
            SessionEvent::ToolCallError { error, .. } => Some(error.clone()),
            _ => None,
        })
        .expect("the plugin call fails, and the model reads why");
    assert!(
        result.contains("Insufficient credits (0 tokens) for module 'echo'"),
        "{result}"
    );
    assert!(!result.contains("olleh"), "the guest never ran: {result}");
    assert!(
        reported(&server).await.is_empty(),
        "a refused call is not reported"
    );

    let unbilled = Arc::new(ModuleMeter::new(["echo".to_string()].into()));
    let err = tool_of(&load_metered(unbilled).await, "echo__reverse")
        .call(serde_json::json!({ "input": "hello" }))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("paid module 'echo'"), "{err}");
}

/// A paid plugin's call that ran is reported to Hive under the module's
/// installed version, before the call returns (a worker may exit next).
#[tokio::test(flavor = "multi_thread")]
async fn paid_plugin_in_spec_reports_usage() {
    let server = hive(0, 0, 100).await;
    let queue = tempfile::tempdir().unwrap();
    let echo = load_metered(paid_echo_meter(&server, queue.path()).await).await;
    let out = tool_of(&echo, "echo__reverse")
        .call(serde_json::json!({ "input": "hello" }))
        .await
        .expect("a paid call with credits runs");
    assert_eq!(out, "olleh");

    let events = reported(&server).await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["module_name"], "echo");
    assert_eq!(events[0]["module_version"], echo.version.as_str());
    assert_eq!(events[0]["event_type"], "invocation");
}

/// The publisher's free tier comes from the registry, counted against
/// the calls Hive already has on record: with 3 free calls and 1 used,
/// two more run at 0 credits — each reported — and the next is refused.
#[tokio::test(flavor = "multi_thread")]
async fn free_tier_calls_are_allowed_then_metered() {
    let server = hive(3, 1, 0).await;
    let queue = tempfile::tempdir().unwrap();
    let echo = load_metered(paid_echo_meter(&server, queue.path()).await).await;
    let reverse = tool_of(&echo, "echo__reverse");
    for n in 1..=2 {
        let out = reverse
            .call(serde_json::json!({ "input": "hello" }))
            .await
            .unwrap_or_else(|e| panic!("free call {n} runs: {e}"));
        assert_eq!(out, "olleh");
        assert_eq!(
            reported(&server).await.len(),
            n,
            "free call {n} is reported"
        );
    }
    let err = reverse
        .call(serde_json::json!({ "input": "hello" }))
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("Insufficient credits (0 tokens) for module 'echo'"),
        "{err}"
    );
    assert_eq!(reported(&server).await.len(), 2, "the refused call is not");
}
