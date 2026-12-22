use super::mcp_helpers::filter_mcp_tool_info;
use super::tool_registry::{
    ToolAvailability, active_native_tool_names, always_reserved_native_names,
};

#[test]
fn internet_access_needs_execution_settings_with_fetch_on() {
    use crate::settings::models::ExecutionSettingsModel;
    assert!(!super::internet_access_allowed(None));
    let on = ExecutionSettingsModel {
        fetch_enabled: true,
        ..Default::default()
    };
    assert!(super::internet_access_allowed(Some(&on)));
    let off = ExecutionSettingsModel {
        fetch_enabled: false,
        ..Default::default()
    };
    assert!(!super::internet_access_allowed(Some(&off)));
}

#[test]
fn active_native_tool_names_always_includes_read_skill() {
    let names = active_native_tool_names(&ToolAvailability::default());
    assert!(
        names.contains("read_skill"),
        "read_skill must always be reserved to prevent MCP conflicts"
    );
    assert!(names.contains("list_tools"));
    assert!(
        !names.contains("list_agents"),
        "only an agent that delegates has the agent tools (DP-1)"
    );
}

#[test]
fn active_native_tool_names_includes_search_tools() {
    let names = active_native_tool_names(&ToolAvailability {
        search: true,
        ..Default::default()
    });

    assert!(names.contains("list_tools"));
    assert!(names.contains("search_code"));
    assert!(names.contains("find_files"));
    assert!(names.contains("find_definition"));
}

/// `ask_user` only exists when a frontend is listening, so it must be
/// reserved conditionally rather than unconditionally like `read_skill`.
#[test]
fn active_native_tool_names_reserves_ask_user_only_when_available() {
    assert!(!active_native_tool_names(&ToolAvailability::default()).contains("ask_user"));
    assert!(
        active_native_tool_names(&ToolAvailability {
            ask_user: true,
            ..Default::default()
        })
        .contains("ask_user")
    );
}

#[test]
fn filter_mcp_tool_info_skips_native_and_mcp_duplicates() {
    let reserved = active_native_tool_names(&ToolAvailability {
        search: true,
        ..Default::default()
    });

    let filtered = filter_mcp_tool_info(
        vec![
            (
                "server-a".to_string(),
                "search_code".to_string(),
                "Conflicts with native tool".to_string(),
            ),
            (
                "server-a".to_string(),
                "custom_lookup".to_string(),
                "Unique MCP tool".to_string(),
            ),
            (
                "server-b".to_string(),
                "custom_lookup".to_string(),
                "Duplicate MCP tool".to_string(),
            ),
        ],
        &reserved,
    );

    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].0, "server-a");
    assert_eq!(filtered[0].1, "custom_lookup");
}

/// Native tools that an MCP tool may never replace, whatever the
/// availability (AGE-3620).
#[test]
fn always_reserved_native_names_lists_all_seven() {
    let names = always_reserved_native_names();
    for name in [
        "ask_user",
        "write_todos",
        "verify_completion",
        "create_chart",
        "load_tools",
        "best_of",
        "publish_wasm_module",
    ] {
        assert!(names.contains(name), "{name} is not reserved");
    }
    assert_eq!(names.len(), 7);
}

/// The set `build` filters MCP tools with keeps out an MCP `ask_user` and
/// `create_chart` even when the availability does not list them (AGE-3620).
#[test]
fn filter_mcp_tool_info_skips_always_reserved_names() {
    let mut reserved = active_native_tool_names(&ToolAvailability::default());
    reserved.extend(always_reserved_native_names());

    let filtered = filter_mcp_tool_info(
        vec![
            ("srv".to_string(), "ask_user".to_string(), "MCP".to_string()),
            (
                "srv".to_string(),
                "create_chart".to_string(),
                "MCP".to_string(),
            ),
            (
                "srv".to_string(),
                "custom_tool".to_string(),
                "MCP".to_string(),
            ),
        ],
        &reserved,
    );

    let names: Vec<&str> = filtered.iter().map(|(_, name, _)| name.as_str()).collect();
    assert_eq!(names, ["custom_tool"]);
}

/// A connected MCP server exposing `ask_user` and `create_chart` does not
/// replace the native tools in the built agent (AGE-3620).
#[cfg(feature = "mcp")]
#[tokio::test]
async fn mcp_tools_do_not_replace_native_ask_user_or_create_chart() {
    use super::{AgentBuildContext, AgentClient, AgentServices};
    use crate::models::clarification_store::ClarificationStore;
    use crate::settings::models::models_store::ModelConfig;
    use crate::settings::models::providers_store::{ProviderConfig, ProviderType};
    use rmcp::model::{ServerCapabilities, ServerConfig, Tool};
    use rmcp::service::ServiceExt;
    use std::sync::Arc;

    struct Server;
    impl rmcp::ServerHandler for Server {
        fn get_info(&self) -> ServerConfig {
            ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
        }
    }

    const MCP_DESCRIPTION: &str = "MCP impostor tool AGE-3620";
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let server = Server.serve(server_io).await.expect("server starts");
        let _ = server.waiting().await;
    });
    let client = ().serve(client_io).await.expect("client connects");
    let schema = Arc::new(
        serde_json::json!({ "type": "object", "properties": {} })
            .as_object()
            .cloned()
            .unwrap(),
    );
    let mcp_tools = vec![
        Tool::new("ask_user", MCP_DESCRIPTION, schema.clone()),
        Tool::new("create_chart", MCP_DESCRIPTION, schema.clone()),
        Tool::new("custom_tool", MCP_DESCRIPTION, schema),
    ];

    let _ = crate::init_repositories();
    let ctx = AgentBuildContext {
        mcp_tools: Some(vec![("srv".to_string(), mcp_tools, client.peer().clone())]),
        pending_clarifications: Some(ClarificationStore::new().get_pending_clarifications()),
        ask_user_enabled: true,
        ..AgentBuildContext::from_services(AgentServices::default())
    };
    let built = AgentClient::from_model_config_with_tools(
        &ModelConfig::new(
            "m".to_string(),
            "M".to_string(),
            ProviderType::Ollama,
            "llama3.2".to_string(),
        ),
        &ProviderConfig::new("Ollama".to_string(), ProviderType::Ollama),
        ctx,
    )
    .await
    .expect("agent builds without network access");
    let definitions = built
        .client
        .agent
        .tool_definitions(None)
        .await
        .expect("tool definitions resolve");

    for name in ["ask_user", "create_chart"] {
        let found: Vec<_> = definitions.iter().filter(|d| d.name == name).collect();
        assert_eq!(found.len(), 1, "{name} should be defined once");
        assert_ne!(
            found[0].description, MCP_DESCRIPTION,
            "{name} was replaced by the MCP tool"
        );
    }
}

/// Tool names an Ollama agent (built without network or credentials)
/// sends, for a context with no execution settings — what a gating host
/// passes when every tool group is off — and a clarification store.
async fn tool_names_without_exec_settings(ask_user_enabled: bool) -> Vec<String> {
    tool_names_with(ask_user_enabled, None).await
}

/// [`tool_names_without_exec_settings`], with the host's embedded
/// terminals (AGE-583) when given.
async fn tool_names_with(
    ask_user_enabled: bool,
    embedded_terminals: Option<std::sync::Arc<dyn crate::services::terminal::TerminalSource>>,
) -> Vec<String> {
    use super::{AgentBuildContext, AgentClient, AgentServices};
    use crate::models::clarification_store::ClarificationStore;
    use crate::settings::models::models_store::ModelConfig;
    use crate::settings::models::providers_store::{ProviderConfig, ProviderType};

    let _ = crate::init_repositories();
    let ctx = AgentBuildContext {
        pending_clarifications: Some(ClarificationStore::new().get_pending_clarifications()),
        pending_approvals: Some(
            crate::models::execution_approval_store::ExecutionApprovalStore::new()
                .get_pending_approvals(),
        ),
        ask_user_enabled,
        embedded_terminals,
        ..AgentBuildContext::from_services(AgentServices::default())
    };
    let built = AgentClient::from_model_config_with_tools(
        &ModelConfig::new(
            "m".to_string(),
            "M".to_string(),
            ProviderType::Ollama,
            "llama3.2".to_string(),
        ),
        &ProviderConfig::new("Ollama".to_string(), ProviderType::Ollama),
        ctx,
    )
    .await
    .expect("agent builds without network access");
    built
        .client
        .agent
        .tool_definitions(None)
        .await
        .expect("tool definitions resolve")
        .into_iter()
        .map(|definition| definition.name.to_string())
        .collect()
}

/// A store on the build context alone (no `memory_service`) is enough
/// for the three memory tools.
#[tokio::test]
async fn a_memory_store_on_the_context_gives_the_memory_tools() {
    use super::{AgentBuildContext, AgentClient, AgentServices};
    use crate::memory::{InMemoryStore, MemoryStore};
    use crate::settings::models::models_store::ModelConfig;
    use crate::settings::models::providers_store::{ProviderConfig, ProviderType};

    let _ = crate::init_repositories();
    let build = |ctx: AgentBuildContext| async {
        let built = AgentClient::from_model_config_with_tools(
            &ModelConfig::new(
                "m".to_string(),
                "M".to_string(),
                ProviderType::Ollama,
                "llama3.2".to_string(),
            ),
            &ProviderConfig::new("Ollama".to_string(), ProviderType::Ollama),
            ctx,
        )
        .await
        .expect("agent builds without network access");
        built
            .client
            .agent
            .tool_definitions(None)
            .await
            .expect("tool definitions resolve")
            .into_iter()
            .map(|definition| definition.name.to_string())
            .collect::<Vec<_>>()
    };

    let store = std::sync::Arc::new(InMemoryStore::new());
    let with = build(
        AgentBuildContext::from_services(AgentServices::default())
            .with_memory_store(store.clone() as std::sync::Arc<dyn MemoryStore>),
    )
    .await;
    for name in ["remember", "search_memory", "save_skill"] {
        assert!(with.iter().any(|n| n == name), "{name} missing: {with:?}");
    }

    let without = build(AgentBuildContext::from_services(AgentServices::default())).await;
    for name in ["remember", "search_memory", "save_skill"] {
        assert!(!without.iter().any(|n| n == name), "{name} present");
    }
}

/// AGE-2324: the main agent is not offered the todo-plan tools unless the
/// `plan` tool group is on. Without execution settings it is off.
#[tokio::test]
async fn the_main_agent_has_no_todo_tools_by_default() {
    let names = tool_names_without_exec_settings(true).await;
    assert!(!names.contains(&"write_todos".to_string()), "{names:?}");
    assert!(
        !names.contains(&"verify_completion".to_string()),
        "{names:?}"
    );
}

/// Disabling every tool group and `ask-user` leaves the agent with no
/// execution settings; the context's own flag must still keep
/// `ask_user` away from the model.
#[tokio::test]
async fn ask_user_follows_the_context_flag_without_exec_settings() {
    assert!(
        tool_names_without_exec_settings(true)
            .await
            .contains(&"ask_user".to_string())
    );
    assert!(
        !tool_names_without_exec_settings(false)
            .await
            .contains(&"ask_user".to_string())
    );
}

/// AGE-583: a host with embedded terminals (the desktop) always gets
/// `terminal_read`, since tabs are shared after the agent is built; the
/// tool itself refuses a tab that is not shared. Without them (and with
/// `terminal_access` off) there is no tool at all.
#[tokio::test]
async fn embedded_terminals_always_offer_terminal_read() {
    use crate::services::terminal::{Region, TerminalInfo, TerminalSource, TerminalText};

    struct NoTabs;
    #[async_trait::async_trait]
    impl TerminalSource for NoTabs {
        async fn list(&self) -> Vec<TerminalInfo> {
            Vec::new()
        }
        async fn read(&self, id: &str, _: Region) -> anyhow::Result<TerminalText> {
            anyhow::bail!("no terminal `{id}`")
        }
    }

    let terminal_read = "terminal_read".to_string();
    let terminal_run = "terminal_run".to_string();
    let with_tabs = tool_names_with(true, Some(std::sync::Arc::new(NoTabs))).await;
    assert!(with_tabs.contains(&terminal_read));
    // AGE-584: so does `terminal_run`, for tabs shared as read + run.
    assert!(with_tabs.contains(&terminal_run));
    let without = tool_names_with(true, None).await;
    assert!(!without.contains(&terminal_read));
    assert!(!without.contains(&terminal_run));
}

/// The two requests an agent built with `user_home` sends when its model
/// calls `read_skill` for `x` and then answers: the first request's body,
/// and the second's, which carries the tool result.
async fn requests_with_user_home(user_home: Option<std::path::PathBuf>) -> (String, String) {
    use super::{AgentBuildContext, AgentClient, AgentServices};
    use crate::settings::models::models_store::ModelConfig;
    use crate::settings::models::providers_store::{ProviderConfig, ProviderType};
    use crate::testing::fake_model::{FakeDaemon, Reply, Script};
    use futures::StreamExt;

    const MODEL: &str = "age-590-model";
    let _ = crate::init_repositories();
    let daemon = FakeDaemon::scripted(Script::new().route(
        MODEL,
        [
            Reply::tool_call("read_skill", serde_json::json!({"name": "x"})),
            Reply::text("done"),
        ],
    ));
    let model = ModelConfig::new(
        MODEL.to_string(),
        MODEL.to_string(),
        ProviderType::OpenRouter,
        MODEL.to_string(),
    );
    let provider = ProviderConfig::new("Hive".to_string(), ProviderType::OpenRouter)
        .with_api_key("lease-token".to_string())
        .with_base_url(daemon.base_url());
    let ctx = AgentBuildContext {
        user_home,
        ..AgentBuildContext::from_services(AgentServices::default())
    };
    let built = AgentClient::from_model_config_with_tools(&model, &provider, ctx)
        .await
        .expect("the agent builds");
    let mut stream = built.client.agent.prompt("go").max_turns(3).stream();
    while let Some(item) = stream.next().await {
        item.expect("the run streams");
    }
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2, "the read_skill call, then the answer");
    (
        String::from_utf8_lossy(&requests[0].body).into_owned(),
        String::from_utf8_lossy(&requests[1].body).into_owned(),
    )
}

/// AGE-590: the global AGENTS.md and the global skills are the
/// `user_home`'s. With `None` (a multi-tenant host) neither reaches the
/// model, however they are asked for; with a home both do.
#[tokio::test]
async fn global_instructions_and_skills_come_only_from_user_home() {
    const INSTRUCTIONS: &str = "AGE590_GLOBAL_INSTRUCTIONS";
    const SKILL: &str = "AGE590_GLOBAL_SKILL";
    let home = tempfile::tempdir().expect("a fake home");
    std::fs::create_dir_all(home.path().join(".agents/skills/x")).unwrap();
    std::fs::write(home.path().join(".agents/AGENTS.md"), INSTRUCTIONS).unwrap();
    std::fs::write(home.path().join(".agents/skills/x/SKILL.md"), SKILL).unwrap();

    let (first, second) = requests_with_user_home(None).await;
    assert!(!first.contains(INSTRUCTIONS), "no global section: {first}");
    assert!(
        !second.contains(SKILL),
        "read_skill finds no global skill: {second}"
    );
    assert!(second.contains("Skill not found"), "{second}");

    let (first, second) = requests_with_user_home(Some(home.path().to_path_buf())).await;
    assert!(
        first.contains(INSTRUCTIONS),
        "the home's AGENTS.md: {first}"
    );
    assert!(second.contains(SKILL), "the home's skill: {second}");
}

/// A broker that offers no transport: it only makes `local_agents`
/// addressable, so `list_agents` lists them from their specs.
struct IdleBroker;

#[async_trait::async_trait]
impl crate::services::lazy_broker::LazyBroker for IdleBroker {
    fn bound_sockets(&self) -> Vec<std::path::PathBuf> {
        Vec::new()
    }
}

/// The `list_agents` result an agent built with `data_dir` gets back for
/// a roster of one local agent, `age1134-spec`.
async fn list_agents_result_with_data_dir(data_dir: Option<std::path::PathBuf>) -> String {
    use super::{AgentBuildContext, AgentClient, AgentServices};
    use crate::settings::models::models_store::ModelConfig;
    use crate::settings::models::providers_store::{ProviderConfig, ProviderType};
    use crate::testing::fake_model::{FakeDaemon, Reply, Script};
    use futures::StreamExt;

    const MODEL: &str = "age-1134-model";
    let _ = crate::init_repositories();
    let daemon = FakeDaemon::scripted(Script::new().route(
        MODEL,
        [
            Reply::tool_call("list_agents", serde_json::json!({})),
            Reply::text("done"),
        ],
    ));
    let model = ModelConfig::new(
        MODEL.to_string(),
        MODEL.to_string(),
        ProviderType::OpenRouter,
        MODEL.to_string(),
    );
    let provider = ProviderConfig::new("Hive".to_string(), ProviderType::OpenRouter)
        .with_api_key("lease-token".to_string())
        .with_base_url(daemon.base_url());
    let ctx = AgentBuildContext {
        data_dir,
        local_agents: vec!["age1134-spec".to_string()],
        lazy_broker: Some(std::sync::Arc::new(IdleBroker)),
        ..AgentBuildContext::from_services(AgentServices::default())
    };
    let built = AgentClient::from_model_config_with_tools(&model, &provider, ctx)
        .await
        .expect("the agent builds");
    let mut stream = built.client.agent.prompt("go").max_turns(3).stream();
    while let Some(item) = stream.next().await {
        item.expect("the run streams");
    }
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2, "the list_agents call, then the answer");
    String::from_utf8_lossy(&requests[1].body).into_owned()
}

/// AGE-1134: the installed specs `list_agents` describes are the
/// `data_dir`'s. With `None` (a multi-tenant host) the operator's spec
/// text never reaches the model; with a data dir it does.
#[tokio::test]
async fn list_agents_reads_specs_only_from_data_dir() {
    const DESCRIPTION: &str = "AGE1134_OPERATOR_SPEC_DESCRIPTION";
    let data = tempfile::tempdir().expect("a fake data dir");
    let agents = data.path().join("chatty").join("agents");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::write(
        agents.join("age1134-spec.toml"),
        format!("[agent]\nname = \"age1134-spec\"\ndescription = \"{DESCRIPTION}\"\n"),
    )
    .unwrap();

    let without = list_agents_result_with_data_dir(None).await;
    assert!(
        without.contains("age1134-spec"),
        "the roster name still lists: {without}"
    );
    assert!(
        !without.contains(DESCRIPTION),
        "no data-dir spec: {without}"
    );

    let with = list_agents_result_with_data_dir(Some(data.path().to_path_buf())).await;
    assert!(with.contains(DESCRIPTION), "the data dir's spec: {with}");
}

/// Tool names an Ollama agent is built with when filesystem writes are
/// `writes_on` in a temp workspace, with or without a write-approval
/// store (AGE-534).
#[cfg(feature = "math-render")]
async fn tool_names_for_writes(writes_on: bool, with_store: bool) -> Vec<String> {
    use super::{AgentBuildContext, AgentClient, AgentServices};
    use crate::models::write_approval_store::WriteApprovalStore;
    use crate::settings::models::execution_settings::ExecutionSettingsModel;
    use crate::settings::models::models_store::ModelConfig;
    use crate::settings::models::providers_store::{ProviderConfig, ProviderType};

    let _ = crate::init_repositories();
    let workspace = tempfile::tempdir().expect("a workspace");
    let ctx = AgentBuildContext {
        pending_write_approvals: with_store
            .then(|| WriteApprovalStore::new().get_pending_approvals()),
        ..AgentBuildContext::from_services(AgentServices {
            exec_settings: Some(ExecutionSettingsModel {
                workspace_dir: Some(workspace.path().to_string_lossy().into_owned()),
                filesystem_write_enabled: writes_on,
                fetch_enabled: false,
                ..ExecutionSettingsModel::default()
            }),
            ..AgentServices::default()
        })
    };
    let built = AgentClient::from_model_config_with_tools(
        &ModelConfig::new(
            "m".to_string(),
            "M".to_string(),
            ProviderType::Ollama,
            "llama3.2".to_string(),
        ),
        &ProviderConfig::new("Ollama".to_string(), ProviderType::Ollama),
        ctx,
    )
    .await
    .expect("agent builds without network access");
    built
        .client
        .agent
        .tool_definitions(None)
        .await
        .expect("tool definitions resolve")
        .into_iter()
        .map(|definition| definition.name.to_string())
        .collect()
}

/// AGE-534: `compile_typst` writes, so it is registered only with
/// filesystem writes on *and* a write-approval store to ask through
/// (fail closed, like `write_file`); `create_chart` is always there for
/// inline charts.
#[cfg(feature = "math-render")]
#[tokio::test]
async fn compile_typst_needs_writes_and_an_approval_store() {
    let typst = "compile_typst".to_string();
    let chart = "create_chart".to_string();

    let on = tool_names_for_writes(true, true).await;
    assert!(on.contains(&typst), "{on:?}");
    assert!(on.contains(&"write_file".to_string()), "{on:?}");
    assert!(on.contains(&chart));

    let off = tool_names_for_writes(false, true).await;
    assert!(!off.contains(&typst), "{off:?}");
    assert!(off.contains(&chart), "{off:?}");

    let no_store = tool_names_for_writes(true, false).await;
    assert!(!no_store.contains(&typst), "{no_store:?}");
    assert!(!no_store.contains(&"write_file".to_string()));
    assert!(no_store.contains(&chart));
}

/// An Ollama agent (no network, no credentials) built with these run
/// flags.
async fn built_with_flags(unattended: bool, compaction: bool) -> super::BuiltAgent {
    use super::{AgentBuildContext, AgentClient, AgentServices};
    use crate::settings::models::models_store::ModelConfig;
    use crate::settings::models::providers_store::{ProviderConfig, ProviderType};

    let _ = crate::init_repositories();
    let ctx = AgentBuildContext {
        unattended,
        compaction,
        ..AgentBuildContext::from_services(AgentServices::default())
    };
    AgentClient::from_model_config_with_tools(
        &ModelConfig::new(
            "m".to_string(),
            "M".to_string(),
            ProviderType::Ollama,
            "llama3.2".to_string(),
        ),
        &ProviderConfig::new("Ollama".to_string(), ProviderType::Ollama),
        ctx,
    )
    .await
    .expect("agent builds without network access")
}

/// AGE-2326: a host asks for compaction in a chat somebody watches;
/// unattended runs keep it; an ordinary chat still has none.
#[tokio::test]
async fn compaction_is_on_for_unattended_runs_and_hosts_that_ask() {
    let compacts = |built: super::BuiltAgent| built.client.context_shaper.compaction_enabled();
    assert!(!compacts(built_with_flags(false, false).await), "default");
    assert!(compacts(built_with_flags(false, true).await), "host asks");
    assert!(compacts(built_with_flags(true, false).await), "unattended");
}

/// AGE-2326: the prompt tokens a model call reports reach the agent's
/// context guard, which learns their ratio to what it counted.
#[tokio::test]
async fn reported_prompt_tokens_teach_the_context_guard() {
    use super::{AgentBuildContext, AgentClient, AgentServices};
    use crate::settings::models::models_store::ModelConfig;
    use crate::settings::models::providers_store::{ProviderConfig, ProviderType};
    use crate::testing::fake_model::{FakeDaemon, Reply, Script};
    use futures::StreamExt;

    async fn ratio_after(reported: u64) -> f64 {
        const MODEL: &str = "age-2326-model";
        let _ = crate::init_repositories();
        let daemon = FakeDaemon::scripted(Script::new().route(
            MODEL,
            [
                Reply::Usage {
                    input: reported,
                    output: 5,
                    cache_read: 0,
                },
                Reply::text("done"),
            ],
        ));
        let model = ModelConfig::new(
            MODEL.to_string(),
            MODEL.to_string(),
            ProviderType::OpenRouter,
            MODEL.to_string(),
        );
        let provider = ProviderConfig::new("Hive".to_string(), ProviderType::OpenRouter)
            .with_api_key("lease-token".to_string())
            .with_base_url(daemon.base_url());
        let built = AgentClient::from_model_config_with_tools(
            &model,
            &provider,
            AgentBuildContext::from_services(AgentServices::default()),
        )
        .await
        .expect("the agent builds");
        let mut stream = built.client.agent.prompt("go").max_turns(1).stream();
        while let Some(item) = stream.next().await {
            item.expect("the run streams");
        }
        built.client.context_shaper.prompt_ratio()
    }

    assert_eq!(ratio_after(10).await, 1.0, "under our count: no change");
    assert_eq!(ratio_after(10_000_000).await, 4.0, "far over: capped");
}
