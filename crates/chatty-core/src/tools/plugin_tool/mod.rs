//! A spec's WASM plugins as tools of the agent that lists them (PL-U2,
//! AGE-616).
//!
//! An [`AgentSpec`](crate::agent_spec::AgentSpec)'s `[[plugins]]` are loaded
//! when the agent is built: one [`WasmModule`] instance per (agent, plugin),
//! resolved by module name from the host's module directories
//! ([`PluginHost::module_roots`]) and checked against the spec's `version`.
//! Each tool the module's `list-tools` names becomes a rig tool of the agent
//! ([`PluginTool`]), called in-process — no MCP client, no HTTP, no gateway
//! lock — under the per-call limits of PL-H1 (the module's `[resources]`,
//! lowered by the spec's `limits`).
//!
//! * **Names.** A plugin tool is advertised as `<plugin>__<tool>`
//!   ([`plugin_tool_name`]). `<plugin>.<tool>` reads better but is not a
//!   legal tool name on OpenAI-wire providers (OpenRouter, Azure OpenAI:
//!   `^[a-zA-Z0-9_-]{1,64}$`); `__` is legal everywhere, and a native tool
//!   never contains it, so two plugins cannot collide with each other or
//!   with a native tool. A module whose name or tool name would make an
//!   illegal name fails to load, naming the rule. The UI shows the call as
//!   `<plugin>.<tool>` ([`plugin_tool_display_name`]).
//! * **Errors** go through [`map_tool_error`](super::map_tool_error), so a
//!   trap, a deadline or the guest's own error reaches the model with its
//!   reason and the turn goes on.
//! * **Grants** (PL-U4). The instance is linked against only what the
//!   spec's `grants` name ([`Grant`]), plus `logging`; an ungranted import
//!   refuses with `capability <x> not granted to this agent`, which the
//!   model reads in the tool result. A grant the plugin's `metadata` does
//!   not request fails the load as a spec error.
//! * **Approvals** are a function of the spec's grants, not of the tool name
//!   ([`plugin_needs_approval`]): a plugin granted nothing side-effecting
//!   runs without asking.
//! * **Usage.** A plugin's `llm::complete` goes through
//!   [`PluginLlmProvider`] on the calling agent's model; the calls it served
//!   are drained into the turn by `stream_prompt` as their own usage line,
//!   attributed to the plugin ([`TokenUsage::plugin`](crate::models::token_usage::TokenUsage::plugin)).
//! * **Metering** (AGE-837). Every call goes through the host's
//!   [`ModuleMeter`] — the same one the desktop's MCP gateway admits and
//!   reports its calls with: a paid plugin's call needs a free call left or
//!   credits before it runs, and is reported to Hive after it answers. A
//!   host with no meter knows no paid modules.
//! * **Not wired: the `billing` host import.** A plugin granted `billing`
//!   still gets no [`BillingProvider`](chatty_wasm_runtime::BillingProvider),
//!   so its `acquire-session` answers "billing not configured on host".
//!   Per-call pricing does not need it (the meter bills the call); a
//!   plugin-driven session (bill by what the guest reserves) is a pricing
//!   model, and waits for ADR-0024.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result, bail};
use chatty_module_registry::ModuleManifest;
use chatty_wasm_runtime::{
    Engine, InvocationMetrics, LlmProvider, ResourceLimits, ToolCallRequest, UnrequestedGrant,
    WasmModule,
};
use hive_client::{
    CallUsage, CreditGuard, HiveRegistryClient, HiveSession, ModuleMeter, UsageCollector,
    UsageCollectorConfig,
};
use rig_agent::tool::{DynamicTool, ToolOutput};
use tokio::sync::Mutex;

use crate::agent_spec::{Grant, PluginSpec, SpecError, SpecErrors};
use crate::models::execution_approval_store::{PendingApprovals, request_execution_approval};
use crate::services::plugin_llm::{PluginLlmProvider, PluginUsage};
use crate::settings::models::execution_settings::ApprovalMode;
use crate::settings::models::extensions_store::ExtensionsModel;
use crate::settings::models::models_store::ModelConfig;
use crate::settings::models::providers_store::ProviderConfig;

use super::{ToolError, map_tool_error};

/// Between a plugin's name and its tool's in the advertised tool name.
pub const PLUGIN_TOOL_SEPARATOR: &str = "__";

/// The longest tool name OpenAI-wire providers accept.
pub const MAX_TOOL_NAME_LEN: usize = 64;

/// `<plugin>__<tool>`: the name a plugin's tool is advertised under.
pub fn plugin_tool_name(plugin: &str, tool: &str) -> String {
    format!("{plugin}{PLUGIN_TOOL_SEPARATOR}{tool}")
}

/// `<plugin>.<tool>` for an advertised plugin tool name, as the transcripts
/// show it; `None` for any other tool.
pub fn plugin_tool_display_name(name: &str) -> Option<String> {
    let (plugin, tool) = name.split_once(PLUGIN_TOOL_SEPARATOR)?;
    (!plugin.is_empty() && !tool.is_empty()).then(|| format!("{plugin}.{tool}"))
}

/// Whether `name` is a legal tool name on every provider chatty talks to:
/// OpenAI-wire providers (OpenRouter, Azure OpenAI) require
/// `^[a-zA-Z0-9_-]{1,64}$`; Ollama accepts that and more.
pub fn is_provider_tool_name(name: &str) -> bool {
    (1..=MAX_TOOL_NAME_LEN).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Whether a plugin granted `grants` must ask before each call: only when a
/// grant is side-effecting ([`Grant::side_effecting`]).
pub fn plugin_needs_approval(grants: &[Grant]) -> bool {
    grants.iter().any(Grant::side_effecting)
}

/// What a host gives the factory to load a spec's plugins with.
#[derive(Clone, Debug, Default)]
pub struct PluginHost {
    /// Directories searched in order for a module directory whose
    /// `module.toml` names the plugin; the first match wins. Usually just
    /// `ModuleSettingsModel::module_dir`.
    pub module_roots: Vec<PathBuf>,
    /// The user's configured models and their providers: the ones a
    /// plugin's `llm::complete` may name. An empty `model` is the calling
    /// agent's.
    pub models: Vec<ModelConfig>,
    pub providers: Vec<ProviderConfig>,
    /// What admits and reports each plugin call (AGE-837): which modules
    /// are paid, and the Hive credit guard and usage collector. The
    /// default knows no paid modules.
    pub meter: Arc<ModuleMeter>,
}

/// The meter for a process that runs plugins but does not own the desktop's
/// Hive sign-in: the TUI, and a desktop worker running a delegated spec
/// (AGE-837). Paid modules are the installed ones priced `paid`; their
/// calls are admitted by a credit guard and reported by the process's usage
/// collector, both on `session` (the TUI's own, AGE-2084; `None` for a
/// process with no sign-in of its own, which then calls unauthenticated).
/// Each call's report is flushed at once: a worker may exit before a
/// periodic flush.
pub async fn session_meter(
    extensions: &ExtensionsModel,
    registry_url: &str,
    session: Option<Arc<HiveSession>>,
) -> ModuleMeter {
    let mut client = HiveRegistryClient::new(registry_url);
    if let Some(session) = &session {
        client = client.with_session(Arc::clone(session));
    }
    let usage = UsageCollector::global(registry_url, UsageCollectorConfig::default());
    if let Some(session) = session {
        usage.set_session(session).await;
    }
    ModuleMeter::new(extensions.paid_wasm_modules())
        .with_credit_guard(Arc::new(CreditGuard::with_default_ttl(Arc::new(client))))
        .with_usage_collector(usage)
        .flushing_each_call()
}

/// One tool a plugin offers, as the agent advertises it.
#[derive(Clone, Debug, PartialEq)]
pub struct PluginToolDef {
    /// `<plugin>__<tool>`.
    pub name: String,
    /// The tool's own name, what `invoke-tool` is called with.
    pub tool: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

/// One plugin of one agent: its instance, its tools and its usage log.
pub struct LoadedPlugin {
    /// The module name, as the spec names it.
    pub name: String,
    /// The installed module's version: what its calls are reported under.
    pub version: String,
    /// `[module].description`, for the `load_tools` catalog.
    pub description: String,
    pub tools: Vec<PluginToolDef>,
    /// The `llm::complete` calls this instance made, not yet drained.
    pub usage: PluginUsage,
    /// What its `metadata` requests, by WIT name.
    pub requested: Vec<String>,
    /// What the spec granted it.
    pub grants: Vec<Grant>,
    module: Arc<Mutex<WasmModule>>,
    meter: Arc<ModuleMeter>,
}

/// The one engine every plugin instance in this process is compiled on.
/// Limits are per store, not per engine, so one engine serves all.
fn engine() -> Result<Engine> {
    static PLUGIN_ENGINE: OnceLock<Engine> = OnceLock::new();
    if let Some(engine) = PLUGIN_ENGINE.get() {
        return Ok(engine.clone());
    }
    let engine = WasmModule::build_engine(&ResourceLimits::default())?;
    Ok(PLUGIN_ENGINE.get_or_init(|| engine).clone())
}

/// The module directory under `roots` whose `module.toml` names `module`,
/// with its manifest. Directories are visited in name order per root; a
/// manifest that does not parse is skipped (the registry reports it).
fn resolve_module(module: &str, roots: &[PathBuf]) -> Result<(PathBuf, ModuleManifest)> {
    for root in roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        let mut dirs: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|dir| dir.join("module.toml").is_file())
            .collect();
        dirs.sort();
        for dir in dirs {
            if let Ok(manifest) = ModuleManifest::from_file(&dir.join("module.toml"))
                && manifest.name == module
            {
                return Ok((dir, manifest));
            }
        }
    }
    bail!(
        "plugin `{module}`: no module named `{module}` in {}",
        if roots.is_empty() {
            "any module directory (none is configured)".to_string()
        } else {
            roots
                .iter()
                .map(|r| r.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        }
    )
}

/// The per-call limits: the host defaults, lowered by the module's
/// `[resources]`, lowered again by the spec's `limits`, then clamped to the
/// ceilings. Each layer may only lower a limit.
fn limits_for(manifest: &ModuleManifest, spec: &PluginSpec) -> ResourceLimits {
    let mut limits = ResourceLimits::default();
    let lower_memory_mb = |limits: &mut ResourceLimits, mb: u64| {
        if mb > 0 {
            limits.max_memory_bytes = limits.max_memory_bytes.min(mb.saturating_mul(1024 * 1024));
        }
    };
    let lower_ms = |limits: &mut ResourceLimits, ms: u64| {
        if ms > 0 {
            limits.max_execution_ms = limits.max_execution_ms.min(ms);
        }
    };
    lower_memory_mb(&mut limits, manifest.resources.max_memory_mb);
    lower_ms(&mut limits, manifest.resources.max_execution_ms);
    if let Some(mb) = spec.limits.max_memory_mb {
        lower_memory_mb(&mut limits, mb);
    }
    if let Some(ms) = spec.limits.max_execution_ms {
        lower_ms(&mut limits, ms);
    }
    limits.clamped()
}

/// Load one plugin for an agent: resolve its module, check the version,
/// instantiate it with its own [`PluginLlmProvider`] on `calling_model`,
/// and read its tools. Blocking (it compiles the component): call it off
/// the async executor.
pub fn load_plugin(
    spec: &PluginSpec,
    host: &PluginHost,
    calling_model: &ModelConfig,
    runtime: tokio::runtime::Handle,
) -> Result<LoadedPlugin> {
    let (dir, manifest) = resolve_module(&spec.module, &host.module_roots)?;
    if let Some(requirement) = spec.version.as_deref() {
        let requirement = semver::VersionReq::parse(requirement).with_context(|| {
            format!(
                "plugin `{}`: version `{requirement}` is not a semver requirement",
                spec.module
            )
        })?;
        let version = semver::Version::parse(&manifest.version).with_context(|| {
            format!(
                "plugin `{}`: module version `{}` is not semver",
                spec.module, manifest.version
            )
        })?;
        if !requirement.matches(&version) {
            bail!(
                "plugin `{}`: {} has version {version}, the spec asks for {requirement}",
                spec.module,
                dir.display()
            );
        }
    }
    if manifest.execution_mode.is_remote() {
        bail!(
            "plugin `{}`: the module runs remotely ({}), not in-process",
            spec.module,
            manifest.execution_mode
        );
    }
    let wasm_path = manifest
        .wasm_path
        .as_deref()
        .with_context(|| format!("plugin `{}`: the manifest names no wasm", spec.module))?;

    // What the guest reads: the manifest's `[config]` with the spec's on
    // top, and — only when `file` is granted — the grant's root, else the
    // manifest's `[files].root` (PL-H3; nothing wider). It is linked against
    // the spec's grants alone (PL-U4).
    let mut config = manifest.config.clone();
    config.extend(spec.config.clone());
    let mut runtime_manifest = config
        .iter()
        .fold(
            chatty_wasm_runtime::ModuleManifest::new(&manifest.name),
            |m, (key, value)| m.with_config(key, value),
        )
        .with_grants(spec.grants.iter().map(Grant::capability));
    let file_root = spec.grants.iter().find_map(|grant| match grant {
        Grant::File { root } => Some(root.as_ref().or(manifest.files_root.as_ref())),
        _ => None,
    });
    if let Some(Some(root)) = file_root {
        runtime_manifest = runtime_manifest.with_weights_root(root);
    }

    let provider = PluginLlmProvider::new(
        calling_model.clone(),
        host.models.clone(),
        host.providers.clone(),
        runtime,
    );
    let usage = provider.usage();
    let provider: Arc<dyn LlmProvider> = Arc::new(provider);
    // The install record's hash is checked on exactly the bytes compiled
    // (PL-H5a), as the module registry does at its loads.
    let load_context = || format!("plugin `{}`: failed to load {}", spec.module, dir.display());
    let bytes = std::fs::read(wasm_path).with_context(load_context)?;
    chatty_module_registry::install_record::verify_installed(&dir, &bytes)
        .with_context(load_context)?;
    let mut module = WasmModule::from_bytes(
        &engine()?,
        &bytes,
        runtime_manifest,
        provider,
        limits_for(&manifest, spec),
    )
    .map_err(|err| match err.downcast_ref::<UnrequestedGrant>() {
        Some(refused) => anyhow::Error::new(SpecErrors(vec![SpecError::UnrequestedGrant(
            refused.to_string(),
        )])),
        None => err.context(load_context()),
    })?;
    let requested = module
        .requested_capabilities()
        .iter()
        .map(|c| c.name().to_string())
        .collect();
    let tools = module
        .list_tools()
        .with_context(|| format!("plugin `{}`: list-tools failed", spec.module))?
        .into_iter()
        .map(|tool| tool_def(&manifest.name, tool))
        .collect::<Result<Vec<_>>>()?;

    Ok(LoadedPlugin {
        name: manifest.name,
        version: manifest.version,
        description: manifest.description,
        tools,
        usage,
        requested,
        grants: spec.grants.clone(),
        module: Arc::new(Mutex::new(module)),
        meter: Arc::clone(&host.meter),
    })
}

/// The advertised definition of one of `plugin`'s tools.
fn tool_def(plugin: &str, tool: chatty_wasm_runtime::ToolDefinition) -> Result<PluginToolDef> {
    let name = plugin_tool_name(plugin, &tool.name);
    if !is_provider_tool_name(&name) {
        bail!(
            "plugin `{plugin}`: tool `{}` would be advertised as `{name}`, which is not a legal \
             tool name (letters, digits, `_` and `-`, at most {MAX_TOOL_NAME_LEN} characters)",
            tool.name
        );
    }
    let parameters = if tool.parameters_schema.trim().is_empty() {
        serde_json::json!({ "type": "object", "properties": {} })
    } else {
        serde_json::from_str(&tool.parameters_schema).with_context(|| {
            format!(
                "plugin `{plugin}`: tool `{}` has a parameters schema that is not JSON",
                tool.name
            )
        })?
    };
    Ok(PluginToolDef {
        name,
        tool: tool.name,
        description: tool.description,
        parameters,
    })
}

/// Load every plugin `specs` lists, sorted by name so the tool block is the
/// same on every build (AGE-206). Any plugin that does not load fails the
/// whole build: a spec that lists a plugin depends on it.
pub async fn load_plugins(
    specs: &[PluginSpec],
    host: &PluginHost,
    calling_model: &ModelConfig,
) -> Result<Vec<LoadedPlugin>> {
    if specs.is_empty() {
        return Ok(Vec::new());
    }
    let runtime = tokio::runtime::Handle::current();
    let (specs, host, calling_model) = (specs.to_vec(), host.clone(), calling_model.clone());
    let mut plugins = tokio::task::spawn_blocking(move || {
        specs
            .iter()
            .map(|spec| load_plugin(spec, &host, &calling_model, runtime.clone()))
            .collect::<Result<Vec<_>>>()
    })
    .await
    .context("plugin loading panicked")??;
    plugins.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(plugins)
}

/// How a plugin tool that needs approval asks for it.
#[derive(Clone)]
pub struct PluginApprovals {
    pub pending: Option<PendingApprovals>,
    pub mode: ApprovalMode,
}

/// One tool of one loaded plugin, as a rig tool of the agent.
#[derive(Clone)]
pub struct PluginTool {
    def: PluginToolDef,
    /// The plugin's module name and version, as the meter knows them.
    plugin: String,
    version: String,
    module: Arc<Mutex<WasmModule>>,
    meter: Arc<ModuleMeter>,
    /// `Some` when the plugin's grants make every call ask first.
    approvals: Option<PluginApprovals>,
}

impl PluginTool {
    /// Every tool of `plugin`. `approvals` is consulted only when the
    /// plugin's grants need it ([`plugin_needs_approval`]).
    pub fn all(plugin: &LoadedPlugin, approvals: &PluginApprovals) -> Vec<Self> {
        let approvals = plugin_needs_approval(&plugin.grants).then(|| approvals.clone());
        plugin
            .tools
            .iter()
            .map(|def| Self {
                def: def.clone(),
                plugin: plugin.name.clone(),
                version: plugin.version.clone(),
                module: Arc::clone(&plugin.module),
                meter: Arc::clone(&plugin.meter),
                approvals: approvals.clone(),
            })
            .collect()
    }

    pub fn definition(&self) -> &PluginToolDef {
        &self.def
    }

    /// Run the tool: approval first when the grants ask for it, then the
    /// meter's admission, then `invoke-tool` under the module's own lock
    /// and per-call limits; a call that answered is reported to the meter.
    pub async fn call(&self, args: serde_json::Value) -> Result<String, ToolError> {
        let args = match args {
            serde_json::Value::Null => "{}".to_string(),
            other => other.to_string(),
        };
        if let Some(approvals) = &self.approvals {
            let display =
                plugin_tool_display_name(&self.def.name).unwrap_or_else(|| self.def.name.clone());
            let Some(pending) = &approvals.pending else {
                return Err(ToolError::OperationFailed(
                    "this plugin was granted a side-effecting capability, so each call needs \
                     approval, and this agent has no one to ask"
                        .to_string(),
                ));
            };
            let approved = request_execution_approval(
                pending,
                &approvals.mode,
                &format!("[plugin] {display} {args}"),
                false,
            )
            .await?;
            if !approved {
                return Err(ToolError::OperationFailed(
                    "the user denied this call".to_string(),
                ));
            }
        }
        self.meter
            .admit(&self.plugin)
            .await
            .map_err(ToolError::OperationFailed)?;
        let call = ToolCallRequest {
            name: self.def.tool.clone(),
            arguments_json: args,
            // rig hands a dynamic tool no call id; the guest gets a fresh one.
            call_id: uuid::Uuid::new_v4().to_string(),
            caller: None,
        };
        let mut module = self.module.lock().await;
        // `ToolResult.usage` is the guest's own account of what it spent
        // through `llm::complete`; the host already counted each of those
        // calls in the plugin's `PluginUsage`, so it is not added again.
        let result = module.invoke_tool(call).await;
        let metrics = module.last_invocation_metrics();
        drop(module);
        let content = result
            .map(|result| result.content)
            .map_err(|e| ToolError::OperationFailed(format!("{e:#}")))?;
        self.meter
            .record(&self.plugin, &self.version, call_usage(metrics.as_ref()))
            .await;
        Ok(content)
    }

    /// The rig tool: the plugin's name/schema, errors through
    /// [`map_tool_error`] under the advertised name.
    pub fn into_dynamic(self) -> DynamicTool {
        let PluginToolDef {
            name,
            description,
            parameters,
            ..
        } = self.def.clone();
        let tool = Arc::new(self);
        // A manifest names every tool; rig 0.46 refuses an empty name.
        let name = rig_core::message::ToolName::new(name).unwrap_or_else(|_| {
            rig_core::message::ToolName::new("unnamed_plugin_tool").expect("a non-empty name")
        });
        DynamicTool::new(name, description, parameters, move |args| {
            let tool = Arc::clone(&tool);
            Box::pin(async move {
                tool.call(args)
                    .await
                    .map(ToolOutput::text)
                    .map_err(|e| map_tool_error(&tool.def.name, e))
            })
        })
    }
}

/// The runtime's measurements of a call, as the meter reports them.
fn call_usage(metrics: Option<&InvocationMetrics>) -> CallUsage {
    CallUsage {
        input_tokens: metrics.and_then(|m| m.input_tokens.map(|t| t as i32)),
        output_tokens: metrics.and_then(|m| m.output_tokens.map(|t| t as i32)),
        fuel_consumed: metrics.map(|m| m.fuel_consumed),
        execution_ms: metrics.map(|m| m.execution_ms),
    }
}

/// The names the tools of `plugins` are advertised under, in order.
pub fn plugin_tool_names(plugins: &[LoadedPlugin]) -> impl Iterator<Item = &str> {
    plugins
        .iter()
        .flat_map(|plugin| plugin.tools.iter().map(|tool| tool.name.as_str()))
}

#[cfg(test)]
mod tests;
