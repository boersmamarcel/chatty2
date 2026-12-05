//! The serialized tool block must be byte-identical across processes (AGE-276).
//!
//! ADR-0010 leases a fresh microVM — and therefore a fresh process — per turn.
//! Any hash-seeded ordering that reaches the provider request makes the prompt
//! prefix differ between turns, which pins the provider cache hit rate at zero
//! for every hosted conversation. The tool block is the largest hash-ordering
//! risk in the prompt, so it is checked directly, across two real processes.
//!
//! The block compared here is the one the request carries: `agent.tool_definitions()`
//! resolves through the same `ToolServerHandle` that
//! `provider_builder.rs`'s agent uses to fill `CompletionRequest::tools`.
//!
//! MCP tools are deliberately excluded — their ordering is AGE-206. A spec's
//! plugin tools are included (PL-U2), with the plugins listed out of name
//! order, so the block proves they are registered sorted by plugin.

use std::process::Command;

use super::{AgentBuildContext, AgentClient, AgentServices};
use crate::models::clarification_store::ClarificationStore;
use crate::models::execution_approval_store::ExecutionApprovalStore;
use crate::models::write_approval_store::WriteApprovalStore;
use crate::settings::models::ExecutionSettingsModel;
use crate::settings::models::models_store::ModelConfig;
use crate::settings::models::providers_store::{ProviderConfig, ProviderType};

/// Set on the child so it dumps the block instead of silently passing. Run the
/// dump by hand with:
///
/// ```text
/// CHATTY_DUMP_TOOL_BLOCK=1 cargo test -p chatty-core \
///     dump_tool_block_for_parent -- --ignored --nocapture
/// ```
const DUMP_ENV: &str = "CHATTY_DUMP_TOOL_BLOCK";

/// Fully qualified name of the child entry point, as libtest filters it.
const DUMP_TEST: &str =
    "factories::agent_factory::tool_block_determinism::dump_tool_block_for_parent";

const BEGIN: &str = "CHATTY_TOOL_BLOCK_BEGIN";
const END: &str = "CHATTY_TOOL_BLOCK_END";

/// A workspace path that is a pure function of the environment, so both child
/// processes build the same workspace-dependent tools. Empty on purpose: the
/// tools are built from the directory, never from its contents.
fn fixture_workspace() -> String {
    let dir = std::env::temp_dir().join("chatty-age276-tool-block-fixture");
    std::fs::create_dir_all(&dir).expect("fixture workspace is creatable");
    dir.canonicalize()
        .unwrap_or(dir)
        .to_string_lossy()
        .into_owned()
}

/// The one fixed `ExecutionSettingsModel` both processes build against.
///
/// Everything that needs no external process is on, so the block covers the
/// filesystem, document, chart and search tool schemas rather than only the
/// always-on handful. Git, code execution and the browser stay off: they spawn
/// subprocesses or download a Chrome build, and neither adds a schema shape the
/// others do not already cover.
fn fixture_execution_settings() -> ExecutionSettingsModel {
    ExecutionSettingsModel {
        workspace_dir: Some(fixture_workspace()),
        ..ExecutionSettingsModel::default()
    }
}

fn fixture_model_config() -> ModelConfig {
    ModelConfig::new(
        "age-276".to_string(),
        "Determinism Fixture".to_string(),
        ProviderType::Ollama,
        "llama3.2".to_string(),
    )
}

/// Ollama, because its client is built without network access or credentials.
/// The tool block is provider-independent: only MCP tool schemas are sanitized
/// per provider, and this fixture has no MCP servers.
fn fixture_provider_config() -> ProviderConfig {
    ProviderConfig::new("Ollama".to_string(), ProviderType::Ollama)
}

fn fixture_build_context() -> AgentBuildContext {
    let plugin = |module: &str| crate::agent_spec::PluginSpec {
        module: module.to_string(),
        ..Default::default()
    };
    let module_root = chatty_wasm_runtime::test_support::fixture_path("echo")
        .parent()
        .and_then(std::path::Path::parent)
        .expect("fixtures live in target/wasm-fixtures/<name>/")
        .to_path_buf();
    AgentBuildContext {
        pending_approvals: Some(ExecutionApprovalStore::new().get_pending_approvals()),
        pending_clarifications: Some(ClarificationStore::new().get_pending_clarifications()),
        pending_write_approvals: Some(WriteApprovalStore::new().get_pending_approvals()),
        plugins: vec![plugin("slow-host"), plugin("echo")],
        ..AgentBuildContext::from_services(AgentServices {
            exec_settings: Some(fixture_execution_settings()),
            plugin_host: crate::tools::plugin_tool::PluginHost {
                module_roots: vec![module_root],
                ..Default::default()
            },
            ..AgentServices::default()
        })
    }
}

/// Build the fixture agent and serialize exactly the definitions the provider
/// request would carry.
async fn serialized_tool_block() -> String {
    // Agent construction resolves the MCP repository for the always-on
    // `list_mcp` tool; this only resolves paths and is a no-op after the first
    // call.
    let _ = crate::init_repositories();

    let built = AgentClient::from_model_config_with_tools(
        &fixture_model_config(),
        &fixture_provider_config(),
        fixture_build_context(),
    )
    .await
    .expect("fixture agent builds without network access");

    let definitions = built
        .client
        .agent
        .tool_definitions(None)
        .await
        .expect("tool definitions resolve");

    serde_json::to_string(&definitions).expect("tool definitions serialize")
}

/// Run this test binary again, in a new process, and return the block it dumps.
fn tool_block_from_child_process() -> Vec<u8> {
    let exe = std::env::current_exe().expect("test binary path is known");
    let output = Command::new(&exe)
        .args(["--exact", DUMP_TEST, "--ignored", "--nocapture"])
        .env(DUMP_ENV, "1")
        .output()
        .unwrap_or_else(|e| panic!("spawning {} failed: {e}", exe.display()));

    assert!(
        output.status.success(),
        "child process failed ({}):\n{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    extract_block(&output.stdout)
}

/// Take the single line the child printed between the markers.
fn extract_block(stdout: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(stdout);
    let mut lines = text.lines().skip_while(|line| line.trim() != BEGIN);
    lines.next().expect("child printed the begin marker");
    let block = lines
        .next()
        .expect("child printed a block after the marker");
    assert_ne!(block.trim(), END, "child printed an empty block");
    block.as_bytes().to_vec()
}

/// Byte offset of the first difference, or `None` when the two are equal.
fn first_difference(a: &[u8], b: &[u8]) -> Option<usize> {
    if let Some(offset) = a.iter().zip(b.iter()).position(|(x, y)| x != y) {
        return Some(offset);
    }
    // Equal up to the shorter one: the difference is where it ran out.
    (a.len() != b.len()).then_some(a.len().min(b.len()))
}

/// 80 bytes of `bytes` from `offset`, as lossy text.
fn context_at(bytes: &[u8], offset: usize) -> String {
    let end = (offset + 80).min(bytes.len());
    String::from_utf8_lossy(&bytes[offset.min(bytes.len())..end]).into_owned()
}

/// The check ADR-0010 §2b binds the hosted implementation to.
#[test]
fn tool_block_is_byte_identical_across_processes() {
    let first = tool_block_from_child_process();
    let second = tool_block_from_child_process();

    if let Some(offset) = first_difference(&first, &second) {
        panic!(
            "tool block differs between processes at byte {offset} \
             (lengths {} and {})\n  first:  {}\n  second: {}",
            first.len(),
            second.len(),
            context_at(&first, offset),
            context_at(&second, offset),
        );
    }

    assert!(
        !first.is_empty(),
        "the fixture agent produced an empty tool block"
    );
    let block = String::from_utf8_lossy(&first);
    let echo = block
        .find("\"echo__echo\"")
        .expect("the echo plugin's tools");
    let ask = block
        .find("\"slow-host__ask\"")
        .expect("the slow-host plugin's tool");
    assert!(echo < ask, "plugins are registered in name order");
}

/// Child entry point. Ignored so a normal run does not build a second agent
/// for nothing; the parent above invokes it explicitly.
#[tokio::test]
#[ignore = "child process entry point for tool_block_is_byte_identical_across_processes"]
async fn dump_tool_block_for_parent() {
    if std::env::var(DUMP_ENV).is_err() {
        return;
    }
    let block = serialized_tool_block().await;
    println!("{BEGIN}");
    println!("{block}");
    println!("{END}");
}

/// Mutation check: proves the test above can actually fail (AGE-276 step 2).
///
/// The one-off version of this check inserted an extra tool into the block
/// through a `HashMap` iteration and ran the parent test twice; the two blocks
/// differed, so the assertion is live rather than vacuously true. That
/// injection helper has been removed — it had no non-test caller — and what is
/// kept here is the property it depended on: `HashMap` iteration order over the
/// fixture's own tool names is seeded per process, so a hash-ordered block
/// *would* be caught by the cross-process comparison above.
///
/// Ignored because it spawns 20 processes. Run it by hand with
/// `cargo test -p chatty-core hash_order -- --ignored --nocapture`.
#[test]
#[ignore = "mutation check: spawns 20 processes to observe per-process hash seeding"]
fn hash_order_over_tool_names_differs_across_processes() {
    let exe = std::env::current_exe().expect("test binary path is known");
    let baseline = hash_order_from_child(&exe);

    let differed = (0..20).any(|_| hash_order_from_child(&exe) != baseline);

    assert!(
        differed,
        "20 processes all produced the same HashMap order ({baseline}), \
         so the cross-process comparison could not detect hash-seeded ordering"
    );
}

fn hash_order_from_child(exe: &std::path::Path) -> String {
    let output = Command::new(exe)
        .args(["--exact", HASH_ORDER_TEST, "--ignored", "--nocapture"])
        .env(DUMP_ENV, "1")
        .output()
        .expect("spawning the hash-order child succeeds");
    String::from_utf8_lossy(&extract_block(&output.stdout)).into_owned()
}

const HASH_ORDER_TEST: &str =
    "factories::agent_factory::tool_block_determinism::dump_hash_order_for_parent";

/// Child entry point for the mutation check.
#[test]
#[ignore = "child process entry point for hash_order_over_tool_names_differs_across_processes"]
fn dump_hash_order_for_parent() {
    if std::env::var(DUMP_ENV).is_err() {
        return;
    }
    let names: std::collections::HashMap<&str, ()> = [
        "list_tools",
        "write_todos",
        "verify_completion",
        "list_agents",
        "invoke_agent",
        "read_file",
        "write_file",
        "fetch",
        "search_web",
    ]
    .into_iter()
    .map(|name| (name, ()))
    .collect();

    println!("{BEGIN}");
    println!("{}", names.keys().copied().collect::<Vec<_>>().join(","));
    println!("{END}");
}

// ── The roster stays out of the prompt (RO-3) ───────────────────────────────

/// A broker that is configured and never started: `list_agents` and
/// `invoke_agent` are built as they are beside a real one.
struct NeverStarted;

#[async_trait::async_trait]
impl crate::services::lazy_broker::LazyBroker for NeverStarted {
    fn bound_sockets(&self) -> Vec<std::path::PathBuf> {
        Vec::new()
    }
}

/// The first request an agent with `size` local specs and `size` remote
/// agents sends: its tool definitions and its preamble, byte for byte, as
/// the provider receives them.
async fn first_request_with_roster(size: usize) -> Vec<u8> {
    let _ = crate::init_repositories();
    let daemon = crate::testing::fake_model::FakeDaemon::ollama(vec![
        serde_json::json!({
            "model": "llama3.2",
            "created_at": "2026-01-01T00:00:00Z",
            "message": { "role": "assistant", "content": "ok" },
            "done": true,
            "done_reason": "stop",
            "prompt_eval_count": 10,
            "eval_count": 1
        })
        .to_string()
            + "\n",
    ]);
    let context = AgentBuildContext {
        lazy_broker: Some(std::sync::Arc::new(NeverStarted)),
        local_agents: (0..size).map(|i| format!("roster-spec-{i:02}x")).collect(),
        remote_agents: (0..size)
            .map(|i| crate::settings::models::a2a_store::A2aAgentConfig {
                name: format!("roster-remote-{i:02}x"),
                url: format!("https://example.com/a2a/{i}"),
                api_key: None,
                enabled: true,
                skills: vec![format!("skill-{i}")],
                allow_private_network: false,
            })
            .collect(),
        ..AgentBuildContext::from_services(AgentServices {
            exec_settings: Some(fixture_execution_settings()),
            ..AgentServices::default()
        })
    };
    let built = AgentClient::from_model_config_with_tools(
        &fixture_model_config(),
        &fixture_provider_config().with_base_url(daemon.base_url()),
        context,
    )
    .await
    .expect("the fixture agent builds");
    // Only the request matters, not what the canned reply parses to.
    let _ = built.client.agent.prompt("hello").await;
    daemon
        .bodies()
        .into_iter()
        .next()
        .expect("the agent sent one request")
}

/// Invariant 5 (ADR-0011 C10): the serialized tool definitions plus the
/// preamble hash identically with 1 and with 20 roster entries. The roster
/// only ever reaches the model in `list_agents`' result.
#[tokio::test]
async fn tool_block_is_byte_stable() {
    use sha2::{Digest, Sha256};

    let one = first_request_with_roster(1).await;
    let twenty = first_request_with_roster(20).await;

    let text = String::from_utf8_lossy(&one);
    assert!(
        text.contains("\"list_agents\"") && text.contains("\"invoke_agent\""),
        "the request carries the agent tools: {text}"
    );
    assert!(
        !text.contains("roster-spec-00x") && !text.contains("roster-remote-00x"),
        "no roster entry is in the prompt: {text}"
    );
    if let Some(offset) = first_difference(&one, &twenty) {
        panic!(
            "the request differs with 20 roster entries at byte {offset}\n  1:  {}\n  20: {}",
            context_at(&one, offset),
            context_at(&twenty, offset),
        );
    }
    assert_eq!(Sha256::digest(&one), Sha256::digest(&twenty));
}

// ── The prompt surface lock (AGE-2563) ──────────────────────────────────────

/// Cargo features that add or remove a tool. The lock is keyed by which of
/// these the test binary was built with.
const SURFACE_FEATURES: &[(&str, bool)] = &[
    ("archive", cfg!(feature = "archive")),
    ("browser", cfg!(feature = "browser")),
    ("docx", cfg!(feature = "docx")),
    ("duckdb", cfg!(feature = "duckdb")),
    ("excel", cfg!(feature = "excel")),
    ("math-render", cfg!(feature = "math-render")),
    ("mcp", cfg!(feature = "mcp")),
    ("memory", cfg!(feature = "memory")),
    ("mermaid", cfg!(feature = "mermaid")),
    ("pdf", cfg!(feature = "pdf")),
    ("pptx", cfg!(feature = "pptx")),
];

/// Set to print `PROMPT_SURFACE <key> <sha256>` (what `scripts/prompt-surface.sh`
/// collects) instead of comparing with the lock.
const SURFACE_PRINT_ENV: &str = "CHATTY_PROMPT_SURFACE_PRINT";

/// Set, with [`SURFACE_PRINT_ENV`], to print the block itself as well.
const SURFACE_DUMP_ENV: &str = "CHATTY_PROMPT_SURFACE_DUMP";

/// Stands in for the fixture workspace path, which differs per machine.
const WORKSPACE_PLACEHOLDER: &str = "<workspace>";

/// `<os>:<feature>+<feature>…` for the features this binary was built with.
fn prompt_surface_key() -> String {
    let features: Vec<&str> = SURFACE_FEATURES
        .iter()
        .filter(|(_, on)| *on)
        .map(|(name, _)| *name)
        .collect();
    format!("{}:{}", std::env::consts::OS, features.join("+"))
}

/// The widest tool set a build can offer without a network or a model: the
/// shell, the browser (built, never launched) and everything
/// [`fixture_execution_settings`] already turns on. Git stays off: its tools
/// exist only inside a repository, and the fixture workspace is not one.
fn surface_execution_settings() -> ExecutionSettingsModel {
    ExecutionSettingsModel {
        enabled: true,
        browser_enabled: true,
        ..fixture_execution_settings()
    }
}

/// The tool definitions the provider request carries for the widest tool set,
/// with the machine's workspace path replaced.
async fn prompt_surface_block() -> String {
    let _ = crate::init_repositories();
    let context = AgentBuildContext {
        pending_approvals: Some(ExecutionApprovalStore::new().get_pending_approvals()),
        pending_clarifications: Some(ClarificationStore::new().get_pending_clarifications()),
        pending_write_approvals: Some(WriteApprovalStore::new().get_pending_approvals()),
        pending_artifacts: Some(Default::default()),
        ..AgentBuildContext::from_services(AgentServices {
            exec_settings: Some(surface_execution_settings()),
            ..AgentServices::default()
        })
    };
    let built = AgentClient::from_model_config_with_tools(
        &fixture_model_config(),
        &fixture_provider_config(),
        context,
    )
    .await
    .expect("the surface agent builds without network access");
    let definitions = built
        .client
        .agent
        .tool_definitions(None)
        .await
        .expect("tool definitions resolve");
    let block = serde_json::to_value(&definitions).expect("tool definitions serialize");
    canonical_json(&block).replace(&fixture_workspace(), WORKSPACE_PLACEHOLDER)
}

/// `value` as JSON with every object's keys sorted. The order of an object's
/// keys in `serde_json::Value` depends on serde_json's `preserve_order`
/// feature, which any crate in the build can switch on: `cargo test -p
/// chatty-core` and `cargo test --all-features` print the same tool with its
/// keys in a different order. Sorting them makes the lock mean the same in
/// every build. Arrays keep their order: the order of the tools is part of
/// what is locked.
fn canonical_json(value: &serde_json::Value) -> String {
    use serde_json::Value;

    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let fields: Vec<String> = keys
                .into_iter()
                .map(|key| {
                    format!(
                        "{}:{}",
                        Value::from(key.as_str()),
                        canonical_json(&map[key])
                    )
                })
                .collect();
            format!("{{{}}}", fields.join(","))
        }
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(canonical_json).collect();
            format!("[{}]", items.join(","))
        }
        scalar => scalar.to_string(),
    }
}

/// One `<tool name> <first 12 hex digits of its definition's sha256>` line per
/// tool, in block order: enough to see which tool differs between two builds
/// without printing 60 kB of schemas.
fn per_tool_fingerprints(block: &str) -> String {
    use sha2::{Digest, Sha256};

    let tools: Vec<serde_json::Value> = serde_json::from_str(block).expect("the block is JSON");
    tools
        .iter()
        .map(|tool| {
            let sha = hex::encode(Sha256::digest(canonical_json(tool).as_bytes()));
            format!("  {} {}", tool["name"].as_str().unwrap_or("?"), &sha[..12])
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `prompt-surface.lock` at the workspace root: `<key> <sha256>` per line,
/// `#` comments and blank lines ignored.
fn locked_surface(key: &str) -> Option<String> {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../prompt-surface.lock");
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .filter_map(|line| line.split_once(' '))
        .find(|(locked_key, _)| *locked_key == key)
        .map(|(_, sha)| sha.trim().to_string())
}

/// The tool names, descriptions, parameter schemas and their order are what
/// the model sees of the tools. A change that only moves code between crates
/// must leave them byte-identical, and `prompt-surface.lock` is how that is
/// checked: this test fails when the block this build produces differs from
/// the locked one. The block is hashed with its object keys sorted
/// ([`canonical_json`]), so the same tools give the same hash in every build.
///
/// A deliberate change (a new tool, a reworded description) updates the lock
/// in the same pull request: `scripts/prompt-surface.sh --update`. A feature
/// set or operating system with no line in the lock is not compared.
#[tokio::test]
async fn prompt_surface_matches_lock() {
    use sha2::{Digest, Sha256};

    let key = prompt_surface_key();
    let block = prompt_surface_block().await;
    let sha = hex::encode(Sha256::digest(block.as_bytes()));

    if std::env::var(SURFACE_PRINT_ENV).is_ok() {
        println!("PROMPT_SURFACE {key} {sha}");
        println!("{}", per_tool_fingerprints(&block));
        if std::env::var(SURFACE_DUMP_ENV).is_ok() {
            println!("{BEGIN}");
            println!("{block}");
            println!("{END}");
        }
        return;
    }

    assert!(
        !block.contains(&fixture_workspace()),
        "the workspace path is replaced before hashing"
    );
    match locked_surface(&key) {
        Some(locked) => assert_eq!(
            sha,
            locked,
            "the tool block for `{key}` no longer matches prompt-surface.lock.\n\
             If a tool was added, removed, renamed, reordered or reworded on \
             purpose, run `scripts/prompt-surface.sh --update` and commit the \
             lock. A pull request that only moves code must not change it.\n\
             This build's tools (compare with the same list from the commit \
             that wrote the lock, `scripts/prompt-surface.sh --tools`):\n{}",
            per_tool_fingerprints(&block)
        ),
        None => eprintln!("prompt-surface.lock has no line for `{key}`: not compared"),
    }
}
