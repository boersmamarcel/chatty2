//! What the model sees of the tools, as one hash (AGE-2563, AGE-2567).
//!
//! An agent is built with every tool this build can offer without a network
//! or a model, and the tool definitions it would send to a provider (names,
//! descriptions, parameter schemas, order) are hashed. Two builds with the
//! same hash offer the model the same tools.
//!
//! Two readers: the test `prompt_surface_matches_lock` compares the hash with
//! `prompt-surface.lock`, so a change that only moves code between crates can
//! be shown to change nothing the model sees; and `chatty --self-check`
//! prints it, so a release binary on any operating system can be checked for
//! a tool that went missing.

use std::path::Path;

use anyhow::Context as _;
use sha2::{Digest, Sha256};

use crate::factories::agent_factory::{AgentBuildContext, AgentClient, AgentServices};
use crate::models::clarification_store::ClarificationStore;
use crate::models::execution_approval_store::ExecutionApprovalStore;
use crate::models::write_approval_store::WriteApprovalStore;
use crate::settings::models::ExecutionSettingsModel;
use crate::settings::models::models_store::ModelConfig;
use crate::settings::models::providers_store::{ProviderConfig, ProviderType};

/// Cargo features that add or remove a tool. A surface is keyed by which of
/// these the binary was built with.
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

/// Stands in for the workspace path, which differs per machine.
const WORKSPACE_PLACEHOLDER: &str = "<workspace>";

/// The tool definitions of one build, and their hash.
#[derive(Debug, Clone)]
pub struct ToolSurface {
    /// `<os>:<feature>+<feature>…` for the features this binary was built with.
    pub key: String,
    /// sha256 of [`Self::block`], hex.
    pub sha256: String,
    /// The definitions as canonical JSON, the workspace path replaced.
    pub block: String,
    /// Tool names, in the order the model gets them.
    pub tools: Vec<String>,
}

impl ToolSurface {
    /// One `<tool name> <first 12 hex digits of its definition's sha256>` line
    /// per tool, in block order: enough to see which tool differs between two
    /// builds without printing 60 kB of schemas.
    pub fn fingerprints(&self) -> String {
        let tools: Vec<serde_json::Value> = serde_json::from_str(&self.block).unwrap_or_default();
        tools
            .iter()
            .map(|tool| {
                let sha = hex::encode(Sha256::digest(canonical_json(tool).as_bytes()));
                format!("  {} {}", tool["name"].as_str().unwrap_or("?"), &sha[..12])
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// `<os>:<feature>+<feature>…` for the features this binary was built with.
pub fn key() -> String {
    let features: Vec<&str> = SURFACE_FEATURES
        .iter()
        .filter(|(_, on)| *on)
        .map(|(name, _)| *name)
        .collect();
    format!("{}:{}", std::env::consts::OS, features.join("+"))
}

/// The widest tool set a build can offer without a network or a model: the
/// defaults plus the shell and the browser (built, never launched). Git stays
/// off: its tools exist only inside a repository.
fn surface_execution_settings(workspace: &Path) -> ExecutionSettingsModel {
    ExecutionSettingsModel {
        enabled: true,
        browser_enabled: true,
        workspace_dir: Some(workspace.to_string_lossy().into_owned()),
        ..ExecutionSettingsModel::default()
    }
}

/// Build the widest agent against `workspace` (a directory that exists; its
/// contents do not matter) and return what it would offer a model.
///
/// Needs the repositories initialized (`crate::init_repositories`): building
/// an agent resolves the MCP repository for the always-on `list_mcp` tool.
/// Ollama is the provider because its client is built without a network or a
/// credential, and the tool definitions do not depend on the provider.
pub async fn build(workspace: &Path) -> anyhow::Result<ToolSurface> {
    let context = AgentBuildContext {
        pending_approvals: Some(ExecutionApprovalStore::new().get_pending_approvals()),
        pending_clarifications: Some(ClarificationStore::new().get_pending_clarifications()),
        pending_write_approvals: Some(WriteApprovalStore::new().get_pending_approvals()),
        pending_artifacts: Some(Default::default()),
        ..AgentBuildContext::from_services(AgentServices {
            exec_settings: Some(surface_execution_settings(workspace)),
            ..AgentServices::default()
        })
    };
    let model = ModelConfig::new(
        "tool-surface".to_string(),
        "Tool surface".to_string(),
        ProviderType::Ollama,
        "llama3.2".to_string(),
    );
    let provider = ProviderConfig::new("Ollama".to_string(), ProviderType::Ollama);
    let built = AgentClient::from_model_config_with_tools(&model, &provider, context)
        .await
        .context("building the agent")?;
    let definitions = built
        .client
        .agent
        .tool_definitions(None)
        .await
        .context("resolving the tool definitions")?;
    let value = serde_json::to_value(&definitions).context("serializing the tool definitions")?;
    let block =
        canonical_json(&value).replace(workspace.to_string_lossy().as_ref(), WORKSPACE_PLACEHOLDER);
    let tools = value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| tool["name"].as_str().map(str::to_string))
        .collect();
    Ok(ToolSurface {
        key: key(),
        sha256: hex::encode(Sha256::digest(block.as_bytes())),
        block,
        tools,
    })
}

/// `value` as JSON with every object's keys sorted. The order of an object's
/// keys in `serde_json::Value` depends on serde_json's `preserve_order`
/// feature, which any crate in the build can switch on: `cargo test -p
/// chatty-core` and `cargo test --all-features` print the same tool with its
/// keys in a different order. Sorting them makes the hash mean the same in
/// every build. Arrays keep their order: the order of the tools is part of
/// what is hashed.
pub fn canonical_json(value: &serde_json::Value) -> String {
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

#[cfg(test)]
mod tests {
    use super::canonical_json;

    #[test]
    fn canonical_json_sorts_keys_and_keeps_array_order() {
        let a = serde_json::json!({"b": [{"z": 1, "a": 2}, 3], "a": "x\"y"});
        assert_eq!(canonical_json(&a), r#"{"a":"x\"y","b":[{"a":2,"z":1},3]}"#);
    }
}
