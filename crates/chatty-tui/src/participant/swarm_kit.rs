//! The swarm test kit (AGE-632): a real root broker, real `chatty-tui`
//! worker processes, and a scripted fake model behind all of them.
//!
//! `equivalence.rs` scripts a worker's `SessionEvent`s in-process; nothing
//! there runs a worker binary. A swarm feature spans processes — the
//! leader's broker, a worker child, a sub-leader's own broker and its
//! grandchild — so its tests run here instead:
//!
//! - [`SwarmKit::start`] writes a throwaway config (providers, models,
//!   execution and module settings) whose models point at two
//!   [`FakeDaemon`]s — one OpenAI-compatible (SSE) endpoint, one Ollama
//!   (NDJSON) endpoint, so "separate endpoints" is two providers — and starts
//!   a root [`Broker`] with the declared roster.
//! - Every worker is the real `chatty-tui` from
//!   [`worker_executable`], started through a short `sh` wrapper (a probe line, then the exec) that only
//!   points `HOME` and the XDG directories at the kit's temp dir, so a worker
//!   reads the kit's config and never the developer's.
//! - [`SwarmKit::run_leader`] is the leader's `invoke_agent` call: it returns
//!   what the tool handed the model, the progress the parent's transcript
//!   renders, and the fake models' request logs.
//!
//! Each agent's model identifier is its routing key on the fake server, so
//! a [`Script`] route per agent answers that agent's requests and nothing
//! else. Nothing leaves loopback: a worker reaching the internet fails the
//! test in a sandbox that forbids it, and a request no route matches gets a
//! 500 naming its model.
//!
//! # Pre-change goldens (invariant 10)
//!
//! `goldens/pre_fabric/` holds the parent-side trace of every
//! `equivalence.rs` scenario the kit can drive with a real worker, and of
//! nested delegation on separate endpoints, recorded on `main` before BI-3.
//! [`pre_fabric_goldens_replay`] replays them. `UPDATE_GOLDENS=1` does not
//! touch them: [`assert_pre_fabric`] only ever writes a golden that does not
//! exist yet, and only under `RECORD_PRE_FABRIC_GOLDENS=1`. A later PR may
//! delete one with a stated reason; it may not re-record one.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chatty_core::agent_spec::AgentSpec;
use chatty_core::models::token_usage::{PriceBook, TokenPricing, TokenUsage};
use chatty_core::services::virtual_agents::resolve_virtual_agents;
use chatty_core::services::{STALL_SCALE_ENV, install_progress_channel};
use chatty_core::settings::models::ModuleSettingsModel;
use chatty_core::settings::models::execution_settings::ExecutionSettingsModel;
use chatty_core::settings::models::models_store::ModelConfig;
use chatty_core::settings::models::providers_store::{ProviderConfig, ProviderType};
use chatty_core::settings::models::search_settings::SearchSettingsModel;
use chatty_core::testing::fake_model::{FakeDaemon, RecordedRequest, Reply, Script};
use chatty_core::tools::invoke_agent_tool::{
    InvokeAgentArgs, InvokeAgentOutput, InvokeAgentProgress, InvokeAgentTool,
};
use chatty_core::tools::worker_executable;
use chatty_fabric::HandoffContract;
use chatty_tool_api::execution_types::ApprovalMode;
use rig_agent::tool::{Tool, ToolContext};

use super::broker::Broker;

/// Which fake model endpoint an agent's model is served from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Endpoint {
    /// OpenAI-compatible SSE, behind an OpenRouter-type provider.
    Sse,
    /// Ollama NDJSON, behind an Ollama provider.
    Ndjson,
}

/// One roster entry: a virtual agent and the model it runs on.
#[derive(Debug, Clone)]
pub(crate) struct AgentDef {
    pub name: String,
    /// The model identifier, which is also this agent's routing key on the
    /// fake server.
    pub model: String,
    pub endpoint: Endpoint,
    /// Declare `swarm.delegates_to`: a sub-leader, which delegates in turn
    /// over its connection to the root broker (BI-5).
    pub sub_leader: bool,
    /// The spec it runs as, with `model` laid over it; a bare one when
    /// `None`.
    pub spec: Option<AgentSpec>,
    /// The spec's `[tools] profile`, e.g. `coder`, over `spec`'s.
    pub profile: Option<&'static str>,
    /// The JSON Schema the team names for this role's handoff (TD-2).
    pub handoff: Option<serde_json::Value>,
    /// The model's prices, in the kit's models file and its price book
    /// (DP-3); unpriced when `None`.
    pub pricing: Option<TokenPricing>,
}

impl AgentDef {
    pub fn new(name: &str, model: &str, endpoint: Endpoint) -> Self {
        Self {
            name: name.to_string(),
            model: model.to_string(),
            endpoint,
            sub_leader: false,
            spec: None,
            profile: None,
            handoff: None,
            pricing: None,
        }
    }

    /// An agent that runs as `spec` (a preset, say) on `model`.
    pub fn from_spec(spec: AgentSpec, model: &str, endpoint: Endpoint) -> Self {
        Self {
            spec: Some(spec.clone()),
            ..Self::new(&spec.agent.name, model, endpoint)
        }
    }

    /// Name a handoff schema for this role, as a team's `handoffs` does.
    pub fn with_handoff(mut self, schema: serde_json::Value) -> Self {
        self.handoff = Some(schema);
        self
    }

    /// Price this agent's model at `pricing` (DP-3).
    pub fn priced(mut self, pricing: TokenPricing) -> Self {
        self.pricing = Some(pricing);
        self
    }

    pub fn sub_leader(mut self) -> Self {
        self.sub_leader = true;
        self
    }

    pub fn profile(mut self, profile: &'static str) -> Self {
        self.profile = Some(profile);
        self
    }
}

/// What the leader's `invoke_agent` call came back with.
#[derive(Debug)]
pub(crate) struct LeaderRun {
    /// The tool's result; the error is rendered as the model would see it.
    pub output: Result<InvokeAgentOutput, String>,
    /// Every progress event, in order.
    pub progress: Vec<InvokeAgentProgress>,
    /// The SSE endpoint's requests, then the NDJSON endpoint's.
    pub requests: Vec<RecordedRequest>,
}

/// A running swarm: two fake endpoints, a root broker, a throwaway home.
pub(crate) struct SwarmKit {
    pub sse: FakeDaemon,
    pub ndjson: FakeDaemon,
    pub(crate) roster: Vec<String>,
    broker: Option<Broker>,
    /// The roster's priced models (DP-3).
    prices: PriceBook,
    root: tempfile::TempDir,
}

/// How long one delegation may take before the test fails instead of hangs.
pub(crate) const DEADLINE: Duration = Duration::from_secs(60);

/// What only a few kits change: where workers load plugins from, and
/// whether they have the internet tools.
#[derive(Default)]
struct KitExtras {
    module_dir: Option<PathBuf>,
    web: bool,
    /// The kit's `search_settings.json`; none is written when `None`, so
    /// workers search keyless.
    search: Option<SearchSettingsModel>,
}

impl SwarmKit {
    /// Start a root broker serving `roster`, the SSE endpoint answering from
    /// `sse` and the NDJSON one from `ndjson`. The workspace holds one file,
    /// `README.md` (`# Chatty`).
    pub async fn start(roster: Vec<AgentDef>, sse: Script, ndjson: Script) -> Self {
        Self::start_with(None, roster, sse, ndjson, false).await
    }

    /// As [`start`](Self::start), with every endpoint's concurrency budget
    /// raised to `budget` instead of the system default of one (AGE-305):
    /// what a deployment with a model server that serves more than one
    /// request at a time configures, and what lets two calls to the same
    /// spec actually run at once rather than queue for the same permit.
    pub async fn start_with_endpoint_budget(
        budget: usize,
        roster: Vec<AgentDef>,
        sse: Script,
        ndjson: Script,
    ) -> Self {
        Self::start_opts(
            None,
            roster,
            sse,
            ndjson,
            false,
            false,
            budget,
            None,
            None,
            KitExtras::default(),
        )
        .await
    }

    /// As [`start`](Self::start), with the root running as `leader` — a
    /// `--team` leader, an `--agent <spec>` root — whose own calls the
    /// broker checks against its spec (AGE-745).
    pub async fn start_led(
        leader: AgentSpec,
        roster: Vec<AgentDef>,
        sse: Script,
        ndjson: Script,
    ) -> Self {
        Self::start_with(Some(leader), roster, sse, ndjson, false).await
    }

    /// As [`start`](Self::start), with the workspace a git repository on
    /// `main` whose one commit holds `README.md`, so every worker gets a
    /// `git worktree` of its own (BI-5).
    pub async fn start_in_repo(roster: Vec<AgentDef>, sse: Script, ndjson: Script) -> Self {
        Self::start_with(None, roster, sse, ndjson, true).await
    }

    /// As [`start`](Self::start), with every worker asking before each
    /// command and write — no `--auto-approve`, `AlwaysAsk` — so an
    /// approval goes to the root (AGE-646, EN-2a).
    pub async fn start_asking(roster: Vec<AgentDef>, sse: Script, ndjson: Script) -> Self {
        Self::start_opts(
            None,
            roster,
            sse,
            ndjson,
            false,
            true,
            ModuleSettingsModel::default().default_endpoint_budget,
            None,
            None,
            KitExtras::default(),
        )
        .await
    }

    /// As [`start_in_repo`](Self::start_in_repo), with the team's
    /// verification command set to `verification` and every endpoint's
    /// budget raised to `budget`: each worker's evidence carries the
    /// command's exit code in its tree (AGE-406, AGE-853).
    pub async fn start_verified(
        verification: &str,
        budget: usize,
        roster: Vec<AgentDef>,
        sse: Script,
        ndjson: Script,
    ) -> Self {
        Self::start_opts(
            None,
            roster,
            sse,
            ndjson,
            true,
            false,
            budget,
            Some(verification.to_string()),
            None,
            KitExtras::default(),
        )
        .await
    }

    async fn start_with(
        leader: Option<AgentSpec>,
        roster: Vec<AgentDef>,
        sse: Script,
        ndjson: Script,
        repo: bool,
    ) -> Self {
        Self::start_opts(
            leader,
            roster,
            sse,
            ndjson,
            repo,
            false,
            ModuleSettingsModel::default().default_endpoint_budget,
            None,
            None,
            KitExtras::default(),
        )
        .await
    }

    /// As [`start_led`](Self::start_led), with every worker loading its
    /// spec's plugins from `module_dir` (e.g. the staged
    /// `target/wasm-fixtures`) and every endpoint's budget raised to
    /// `budget` (EV-1, AGE-668).
    pub async fn start_led_with_modules(
        leader: AgentSpec,
        module_dir: PathBuf,
        budget: usize,
        roster: Vec<AgentDef>,
        sse: Script,
        ndjson: Script,
    ) -> Self {
        Self::start_opts(
            Some(leader),
            roster,
            sse,
            ndjson,
            false,
            false,
            budget,
            None,
            None,
            KitExtras {
                module_dir: Some(module_dir),
                web: false,
                search: None,
            },
        )
        .await
    }

    /// As [`start_led_with_modules`](Self::start_led_with_modules) without
    /// plugins, with every worker's internet tools on (`fetch_enabled`):
    /// a `web-researcher` worker is offered `search_web` and `fetch`
    /// (AGE-910). A scripted call must name a loopback URL, which the
    /// fetch tool refuses before any request, so nothing leaves the
    /// machine.
    pub async fn start_led_with_web(
        leader: AgentSpec,
        budget: usize,
        roster: Vec<AgentDef>,
        sse: Script,
        ndjson: Script,
    ) -> Self {
        Self::start_opts(
            Some(leader),
            roster,
            sse,
            ndjson,
            false,
            false,
            budget,
            None,
            None,
            KitExtras {
                module_dir: None,
                web: true,
                search: None,
            },
        )
        .await
    }

    /// As [`start`](Self::start), with every worker's internet tools on and
    /// `search` as the settings file they all read (AGE-1293): what the
    /// user's own `search_settings.json` is to a real run.
    pub async fn start_with_search(
        search: SearchSettingsModel,
        roster: Vec<AgentDef>,
        sse: Script,
        ndjson: Script,
    ) -> Self {
        Self::start_opts(
            None,
            roster,
            sse,
            ndjson,
            false,
            false,
            ModuleSettingsModel::default().default_endpoint_budget,
            None,
            None,
            KitExtras {
                module_dir: None,
                web: true,
                search: Some(search),
            },
        )
        .await
    }

    /// As [`start`](Self::start), with every worker's watchdog durations —
    /// the stall timeouts and the heartbeat interval — divided by `scale`
    /// ([`STALL_SCALE_ENV`]), so a stall test runs in seconds. Scope the
    /// root's turn with `with_stall_scale` for the same scale (AGE-932).
    pub async fn start_stall_scaled(
        scale: u32,
        roster: Vec<AgentDef>,
        sse: Script,
        ndjson: Script,
    ) -> Self {
        Self::start_opts(
            None,
            roster,
            sse,
            ndjson,
            false,
            false,
            ModuleSettingsModel::default().default_endpoint_budget,
            None,
            Some(scale),
            KitExtras::default(),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_opts(
        leader: Option<AgentSpec>,
        roster: Vec<AgentDef>,
        sse: Script,
        ndjson: Script,
        repo: bool,
        asking: bool,
        endpoint_budget: usize,
        verification: Option<String>,
        stall_scale: Option<u32>,
        extras: KitExtras,
    ) -> Self {
        let KitExtras {
            module_dir,
            web,
            search,
        } = extras;
        let root = tempfile::tempdir().expect("a temp dir for the swarm");
        let base = root.path().canonicalize().expect("the temp dir resolves");
        let sse = FakeDaemon::scripted(sse);
        let ndjson = FakeDaemon::scripted(ndjson);

        let workspace = base.join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace dir");
        std::fs::write(workspace.join("README.md"), "# Chatty\n").expect("README.md");
        if repo {
            for args in [
                &["init", "-q", "-b", "main"][..],
                &["config", "user.email", "kit@example.com"],
                &["config", "user.name", "Kit"],
                &["add", "README.md"],
                &["commit", "-q", "-m", "init"],
            ] {
                git(&workspace, args);
            }
        }

        let providers = vec![
            ProviderConfig::new("Fake SSE".to_string(), ProviderType::OpenRouter)
                .with_api_key("swarm-kit-key".to_string())
                .with_base_url(sse.base_url()),
            ProviderConfig::new("Fake NDJSON".to_string(), ProviderType::Ollama)
                .with_base_url(ndjson.base_url()),
        ];
        let models: Vec<ModelConfig> = roster
            .iter()
            .map(|agent| {
                let provider = match agent.endpoint {
                    Endpoint::Sse => ProviderType::OpenRouter,
                    Endpoint::Ndjson => ProviderType::Ollama,
                };
                let mut model = ModelConfig::new(
                    agent.model.clone(),
                    agent.model.clone(),
                    provider,
                    agent.model.clone(),
                );
                if let Some(pricing) = agent.pricing {
                    model.cost_per_million_input_tokens = Some(pricing.input_per_million);
                    model.cost_per_million_output_tokens = Some(pricing.output_per_million);
                    model.cost_per_million_cache_read_tokens = pricing.cache_read_per_million;
                    model.cost_per_million_cache_write_tokens = pricing.cache_write_per_million;
                }
                model
            })
            .collect();
        let mut prices = PriceBook::default();
        for model in &models {
            if let Some(pricing) = model.token_pricing() {
                prices.insert(model.model_ref(), pricing);
            }
        }
        // Each agent is a spec in the kit's data directory, where a
        // sub-leader's own broker finds the roster module settings name.
        let specs: Vec<AgentSpec> = roster
            .iter()
            .map(|agent| {
                let mut spec = agent
                    .spec
                    .clone()
                    .unwrap_or_else(|| AgentSpec::named(&agent.name));
                spec.agent.model = Some(agent.model.clone());
                if agent.sub_leader {
                    spec.swarm.delegates_to = vec!["*".to_string()];
                }
                if let Some(profile) = agent.profile {
                    spec.tools.profile = Some(profile.to_string());
                }
                spec
            })
            .collect();
        let agents_dir = base.join("data").join("chatty").join("agents");
        std::fs::create_dir_all(&agents_dir).expect("agents dir");
        for spec in &specs {
            std::fs::write(
                agents_dir.join(format!("{}.toml", spec.agent.name)),
                spec.to_toml().expect("a spec serializes"),
            )
            .expect("spec file");
        }
        // A repository kit is an isolated team's (BI-5 under
        // `"isolate": true`, AGE-822).
        let mut module_settings = ModuleSettingsModel {
            virtual_agents: roster.iter().map(|agent| agent.name.clone()).collect(),
            default_endpoint_budget: endpoint_budget,
            ..ModuleSettingsModel::default()
        };
        module_settings.team.isolate = repo;
        module_settings.team.verification = verification;
        // Where every worker loads its spec's plugins from (PL-U2).
        if let Some(dir) = module_dir {
            module_settings.module_dir = dir.to_string_lossy().into_owned();
        }
        let execution = ExecutionSettingsModel {
            enabled: true,
            workspace_dir: Some(workspace.to_string_lossy().into_owned()),
            // Off unless a test asks for it: a scripted call can then only
            // reach loopback, which the fetch tool's SSRF guard refuses, so
            // nothing leaves the machine either way (AGE-910).
            fetch_enabled: web,
            memory_enabled: false,
            approval_mode: if asking {
                ApprovalMode::AlwaysAsk
            } else {
                ApprovalMode::AutoApproveAll
            },
            // The scripted workers commit with the git tools; their shell
            // reaches the worktree's repository too (AGE-757).
            git_enabled: repo,
            ..ExecutionSettingsModel::default()
        };

        let config = base.join("config").join("chatty");
        std::fs::create_dir_all(&config).expect("config dir");
        if let Some(search) = &search {
            let json = serde_json::to_string_pretty(search).expect("settings serialize");
            std::fs::write(config.join("search_settings.json"), json).expect("settings file");
        }
        for (file, value) in [
            ("providers.json", serde_json::to_value(&providers)),
            ("models.json", serde_json::to_value(&models)),
            ("execution_settings.json", serde_json::to_value(&execution)),
            (
                "module_settings.json",
                serde_json::to_value(&module_settings),
            ),
        ] {
            let json = serde_json::to_string_pretty(&value.expect("settings serialize"))
                .expect("settings serialize");
            std::fs::write(config.join(file), json).expect("settings file");
        }

        let executable = wrapper(&base, &worker_executable(), stall_scale);
        let common_args: Vec<String> = if asking {
            Vec::new()
        } else {
            vec!["--auto-approve".to_string()]
        };
        let mut specs = resolve_virtual_agents(
            &models,
            &providers,
            &module_settings,
            &specs,
            &common_args,
            Some(&workspace),
        );
        // What `Broker::start` does with a team's `handoffs` (TD-2).
        for (spec, agent) in specs.iter_mut().zip(&roster) {
            spec.handoff = agent.handoff.as_ref().map(|schema| HandoffContract {
                role: agent.name.clone(),
                schema: chatty_fabric::wire::Opaque::from_value(schema)
                    .expect("a kit schema fits the wire"),
            });
        }
        let broker = Broker::start_priced_at(
            leader,
            base.join("run").join("participants.sock"),
            executable,
            module_settings.default_endpoint_budget,
            specs,
            Some(workspace.to_string_lossy().into_owned()),
            Some(prices.clone()),
        )
        .await
        .expect("the root broker starts");

        Self {
            sse,
            ndjson,
            roster: roster.into_iter().map(|a| a.name).collect(),
            broker: Some(broker),
            prices,
            root,
        }
    }

    /// The price book of the roster's models, as a root prices its
    /// callees' usage with it (DP-3).
    pub fn price_book(&self) -> PriceBook {
        self.prices.clone()
    }

    /// The workspace every worker's tree is made under.
    pub fn workspace(&self) -> PathBuf {
        self.root().join("workspace")
    }

    /// The temp dir everything lives under, as the workers see it.
    pub fn root(&self) -> PathBuf {
        self.root
            .path()
            .canonicalize()
            .expect("the temp dir resolves")
    }

    /// The root broker's shared participant socket, which refuses every
    /// registration (ADR-0020).
    pub fn socket(&self) -> PathBuf {
        self.root().join("run").join("participants.sock")
    }

    /// Who is connected to the root broker.
    pub fn participants(&self) -> chatty_protocol_gateway::participant::ParticipantRegistry {
        self.broker
            .as_ref()
            .expect("the broker is running")
            .participants()
    }

    /// The leader delegates `prompt` to the first agent in the roster.
    pub async fn run_leader(&self, prompt: &str) -> LeaderRun {
        let agent = self
            .roster
            .first()
            .expect("the roster is not empty")
            .clone();
        self.run_leader_to(&agent, prompt).await
    }

    /// The leader delegates `prompt` to `agent` through the real
    /// `invoke_agent` tool, over the root broker's direct handle — the
    /// in-process root reaches its broker without a socket or an HTTP hop
    /// (ADR-0020, BI-4).
    pub async fn run_leader_to(&self, agent: &str, prompt: &str) -> LeaderRun {
        self.run_leader_with(self.leader_tool(), agent, prompt)
            .await
    }

    /// As [`run_leader_to`](Self::run_leader_to), through `tool`: the
    /// leader's `invoke_agent` with something of the test's own added.
    pub async fn run_leader_with(
        &self,
        tool: InvokeAgentTool,
        agent: &str,
        prompt: &str,
    ) -> LeaderRun {
        self.run_leader_args(
            tool,
            InvokeAgentArgs {
                agent: agent.to_string(),
                prompt: prompt.to_string(),
                include_trace: false,
                handle: None,
                files: None,
                model: None,
            },
        )
        .await
    }

    /// The leader's `invoke_agent` call with `args`, through `tool`.
    pub async fn run_leader_args(&self, tool: InvokeAgentTool, args: InvokeAgentArgs) -> LeaderRun {
        let mut progress_rx = install_progress_channel(&tool.progress_slot());

        let output = tokio::time::timeout(DEADLINE, tool.call(&mut ToolContext::new(), args))
            .await
            .expect("the delegation finishes before the deadline")
            .map_err(|e| e.to_string());

        let mut progress = Vec::new();
        while let Ok(event) = progress_rx.try_recv() {
            progress.push(event);
        }
        let mut requests = self.sse.requests();
        requests.extend(self.ndjson.requests());
        LeaderRun {
            output,
            progress,
            requests,
        }
    }
}

impl SwarmKit {
    /// The leader's `invoke_agent`, holding the root broker's direct handle.
    pub fn leader_tool(&self) -> InvokeAgentTool {
        InvokeAgentTool::new(vec![])
            .with_local_agents(self.roster.clone())
            .with_transport(self.broker().transport())
    }

    /// The root broker.
    pub fn broker(&self) -> &Broker {
        self.broker.as_ref().expect("the broker is running")
    }
}

impl Drop for SwarmKit {
    fn drop(&mut self) {
        if let Some(broker) = self.broker.take() {
            broker.shutdown();
        }
    }
}

/// `git <args>` in `dir`, which must succeed; its trimmed stdout.
pub(crate) fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?} in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Set by [`wait_until_executable`]: the wrapper exits before starting a
/// worker.
const WRAPPER_PROBE_ENV: &str = "CHATTY_KIT_WRAPPER_PROBE";

/// A `chatty-tui` that runs `real` with the kit's home and XDG dirs, so the
/// worker reads the kit's settings and keeps any secret in the kit's config
/// dir (`CHATTY_SECRET_STORE=file`). Everything else is inherited.
fn wrapper(base: &Path, real: &Path, stall_scale: Option<u32>) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    assert!(
        real.is_absolute() && real.exists(),
        "no chatty-tui next to the test binary ({}); `cargo test -p chatty-tui` builds it",
        real.display()
    );
    let dir = |name: &str| {
        let path = base.join(name);
        std::fs::create_dir_all(&path).expect("xdg dir");
        // Owner-only, as a real `XDG_RUNTIME_DIR` is: the gateway refuses
        // anything looser (ADR-0021 § 4).
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
            .expect("xdg dir is owner-only");
        path.to_string_lossy().into_owned()
    };
    let scale = stall_scale
        .map(|scale| format!(" {STALL_SCALE_ENV}={scale}"))
        .unwrap_or_default();
    let script = format!(
        "#!/bin/sh\n[ -z \"${WRAPPER_PROBE_ENV}\" ] || exit 0\nexport HOME='{}' XDG_CONFIG_HOME='{}' XDG_DATA_HOME='{}' \
         XDG_CACHE_HOME='{}' XDG_STATE_HOME='{}' XDG_RUNTIME_DIR='{}' \
         CHATTY_SECRET_STORE=file{scale}\nexec '{}' \"$@\"\n",
        dir("home"),
        dir("config"),
        dir("data"),
        dir("cache"),
        dir("state"),
        dir("run"),
        real.display()
    );
    let path = base.join("chatty-tui");
    std::fs::write(&path, script).expect("worker wrapper");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
        .expect("worker wrapper is executable");
    wait_until_executable(&path);
    path
}

/// Block until `script` can be exec'd. A test in this binary that forks
/// while the wrapper is being written leaves its child holding a copy of
/// the write descriptor until that child execs, and until then every exec
/// of the wrapper fails with `ETXTBSY` ("Text file busy"): the worker
/// never starts and its attempt reads as an error. The descriptor is
/// closed by now, so once one exec goes through no holder is left and
/// none can appear later.
fn wait_until_executable(script: &Path) {
    for _ in 0..500 {
        match std::process::Command::new(script)
            .env(WRAPPER_PROBE_ENV, "1")
            .stdout(std::process::Stdio::null())
            .status()
        {
            Err(e) if e.raw_os_error() == Some(26) => {
                std::thread::sleep(std::time::Duration::from_millis(10))
            }
            _ => return,
        }
    }
    panic!("the worker wrapper stayed busy (ETXTBSY) for 5 s");
}

// ---------------------------------------------------------------------------
// Normalising: what differs run to run and is not the behaviour under test
// ---------------------------------------------------------------------------

/// `text` with the kit's temp dir, the fake servers' ports and tool-call ids
/// replaced by placeholders.
pub(crate) fn normalize(kit: &SwarmKit, text: &str) -> String {
    let mut text = text
        .replace(&kit.root().to_string_lossy().to_string(), "<ROOT>")
        .replace(&kit.sse.base_url(), "<SSE>")
        .replace(&kit.ndjson.base_url(), "<NDJSON>");
    // Worker ids and task ids are uuids; a stable placeholder keeps the
    // shape visible in a diff.
    text = replace_uuids(&text);
    text
}

/// Replace every 8-4-4-4-12 hex uuid with `<ID>`.
fn replace_uuids(text: &str) -> String {
    let bytes = text.as_bytes();
    let shape = [8usize, 4, 4, 4, 12];
    let len = 36;
    let is_uuid = |at: usize| {
        if at + len > bytes.len() {
            return false;
        }
        let mut i = at;
        for (n, run) in shape.iter().enumerate() {
            if !bytes[i..i + run].iter().all(u8::is_ascii_hexdigit) {
                return false;
            }
            i += run;
            if n < shape.len() - 1 {
                if bytes[i] != b'-' {
                    return false;
                }
                i += 1;
            }
        }
        true
    };
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < bytes.len() {
        if is_uuid(at) {
            out.push_str("<ID>");
            at += len;
        } else {
            let ch = text[at..].chars().next().expect("a char at a boundary");
            out.push(ch);
            at += ch.len_utf8();
        }
    }
    out
}

/// The parent-side trace of a run, one line per event: what the golden
/// records. Usage is the token counts only, so a usage line gaining fields
/// (a model name, a time) does not read as a behaviour change.
pub(crate) fn parent_trace(kit: &SwarmKit, run: &LeaderRun) -> Vec<String> {
    let mut lines = Vec::new();
    for event in &run.progress {
        lines.push(match event {
            // The broker's batches of nested runs (TB-1) are not the
            // delegation's own progress, which is what the goldens record.
            InvokeAgentProgress::Swarm(_) => continue,
            // Recorded before this existed (AGE-762): a golden with it
            // would no longer replay byte for byte.
            InvokeAgentProgress::Admitted(_) => continue,
            // Newer than the goldens too (TB-6).
            InvokeAgentProgress::Waiting { .. } | InvokeAgentProgress::Resumed { .. } => continue,
            // Newer than the goldens too (AGE-859).
            InvokeAgentProgress::Conversation(_) => continue,
            // The call a run's events belong to: a counter, not behaviour.
            InvokeAgentProgress::Call(_) => continue,
            // Liveness, timing-dependent and newer than the goldens
            // (AGE-932).
            InvokeAgentProgress::Heartbeat => continue,
            InvokeAgentProgress::Started {
                agent_name, prompt, ..
            } => format!("started {agent_name}: {prompt}"),
            // A step and an answer chunk read alike in the goldens, which
            // were recorded before the two were told apart (BI-4).
            InvokeAgentProgress::Text(text) | InvokeAgentProgress::Step(text) => {
                format!("progress {text}")
            }
            InvokeAgentProgress::Finished {
                success,
                result,
                usage,
            } => {
                // The lines' token totals, so one line per model (AGE-682)
                // reads exactly as the one usage value the goldens recorded.
                // The wire carries no call count, so each decoded line's is
                // the default 1: summing it would count lines, not calls.
                let usage = if usage.is_empty() {
                    "none".to_string()
                } else {
                    let sum = |f: fn(&TokenUsage) -> u32| usage.iter().map(f).sum::<u32>();
                    format!(
                        "input={} output={} cache_read={} cache_write={} calls={}",
                        sum(|u| u.input_tokens),
                        sum(|u| u.output_tokens),
                        sum(|u| u.cache_read_tokens),
                        sum(|u| u.cache_write_tokens),
                        usage.iter().map(|u| u.api_turn_count).max().unwrap_or(0)
                    )
                };
                format!(
                    "finished success={success} usage=[{usage}] result={}",
                    result.as_deref().unwrap_or("-")
                )
            }
        });
    }
    lines.push(match &run.output {
        Ok(out) => format!("answer success={}: {}", out.success, out.response),
        Err(error) => format!("error: {error}"),
    });
    lines
        .into_iter()
        .map(|line| normalize(kit, &line).replace('\n', "\\n"))
        .collect()
}

/// The pre-change goldens' directory.
pub(crate) fn pre_fabric_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src/participant/goldens/pre_fabric")
}

/// Compare `lines` with the committed golden `name`. A missing golden is
/// written only under `RECORD_PRE_FABRIC_GOLDENS=1`; an existing one is
/// never rewritten, whatever the environment says (invariant 10).
pub(crate) fn assert_pre_fabric(name: &str, lines: &[String]) {
    let path = pre_fabric_dir().join(format!("{name}.txt"));
    let recorded = format!("{}\n", lines.join("\n"));
    let Ok(expected) = std::fs::read_to_string(&path) else {
        if std::env::var("RECORD_PRE_FABRIC_GOLDENS").is_ok() {
            std::fs::create_dir_all(pre_fabric_dir()).expect("golden dir");
            std::fs::write(&path, &recorded).expect("golden written");
            return;
        }
        panic!(
            "missing pre-fabric golden {}. These were recorded once, before BI-3, \
             and are never re-recorded.",
            path.display()
        );
    };
    assert_eq!(
        expected,
        recorded,
        "the parent-side trace of '{name}' differs from the pre-fabric golden {}",
        path.display()
    );
}

// ---------------------------------------------------------------------------
// Scenarios: equivalence.rs's, driven by a real worker
// ---------------------------------------------------------------------------

/// The one worker most scenarios need, on the SSE endpoint.
pub(crate) const WORKER: &str = "kit-worker";
pub(crate) const WORKER_MODEL: &str = "kit/worker";

/// A named scenario: the roster, the two endpoints' scripts, the prompt.
pub(crate) struct KitScenario {
    pub name: &'static str,
    pub roster: Vec<AgentDef>,
    pub sse: Script,
    pub ndjson: Script,
    pub prompt: &'static str,
}

fn one_worker(name: &'static str, replies: Vec<Reply>) -> KitScenario {
    KitScenario {
        name,
        roster: vec![AgentDef::new(WORKER, WORKER_MODEL, Endpoint::Sse)],
        sse: Script::new().route(WORKER_MODEL, replies),
        ndjson: Script::new(),
        prompt: "do the delegated task",
    }
}

/// `equivalence.rs`'s scenarios (`stream_fixtures::scenarios()` plus the
/// clarification one), as a real worker can produce them, and nested
/// delegation on separate endpoints.
///
/// Left out, because a real worker cannot be scripted into them from the
/// model's side: `approval_granted`/`approval_denied` (a worker runs
/// auto-approved, so no approval is ever raised), `cancelled_mid_stream`
/// (Stop is a human's, and a delegated worker has none) and
/// `delegation_progress`, which is `nested_delegation_separate_endpoints`
/// here with a real sub-leader instead of canned progress. Nested
/// delegation on one budget-1 endpoint is excluded by invariant 10: it is
/// expected to change at BI-6.
pub(crate) fn kit_scenarios() -> Vec<KitScenario> {
    vec![
        one_worker("text_only", vec![Reply::text("Hello, world")]),
        one_worker(
            "tool_call_then_result",
            vec![
                Reply::tool_call("read_file", serde_json::json!({ "path": "README.md" })),
                Reply::text("It is the readme."),
            ],
        ),
        one_worker(
            "tool_error",
            vec![
                Reply::tool_call("read_file", serde_json::json!({ "path": "missing.md" })),
                Reply::text("That read failed."),
            ],
        ),
        one_worker(
            "token_usage_on_done",
            vec![
                Reply::Usage {
                    input: 234,
                    output: 56,
                    cache_read: 1000,
                },
                Reply::text("Answer."),
            ],
        ),
        // `equivalence.rs`'s `provider_error_mid_stream`, as an HTTP error: a
        // headless worker retries any other status after 10 s, 20 s, …, and a
        // 401 once at once, so two 401s end the worker's turn quickly.
        //
        // Its pre-BI-3 golden `provider_error` was deleted: it held rig 0.42's
        // provider-error wording, which rig 0.46 changed (AGE-1151; rig 0.46
        // provider-error wording, Marcel 2026-11-12). `provider_error_rig_046`
        // was recorded in its place on that change and is held to the same
        // rule: never re-recorded.
        one_worker(
            "provider_error_rig_046",
            vec![Reply::Error(401), Reply::Error(401)],
        ),
        one_worker(
            "tool_results_without_plan",
            vec![
                Reply::tool_call("read_file", serde_json::json!({ "path": "README.md" })),
                Reply::tool_call("list_directory", serde_json::json!({ "path": "." })),
                Reply::text("Still investigating."),
            ],
        ),
        one_worker(
            "clarification_requested",
            vec![Reply::tool_call(
                "ask_user",
                serde_json::json!({ "questions": [{
                    "id": "q1",
                    "question": "Deploy to production?",
                    "options": ["Yes", "No"]
                }] }),
            )],
        ),
        KitScenario {
            name: "nested_delegation_separate_endpoints",
            roster: vec![
                AgentDef::new("kit-lead", "kit/lead", Endpoint::Sse).sub_leader(),
                AgentDef::new("kit-helper", "kit/helper", Endpoint::Ndjson),
            ],
            sse: Script::new().route(
                "kit/lead",
                [
                    Reply::tool_call(
                        "invoke_agent",
                        serde_json::json!({ "agent": "kit-helper", "prompt": "say hello" }),
                    ),
                    Reply::text("The helper said hello."),
                ],
            ),
            ndjson: Script::new().route("kit/helper", [Reply::text("hello")]),
            prompt: "ask the helper to say hello",
        },
    ]
}

pub(crate) async fn run_scenario(scenario: KitScenario) -> (SwarmKit, LeaderRun) {
    let kit = SwarmKit::start(scenario.roster, scenario.sse, scenario.ndjson).await;
    let run = kit.run_leader(scenario.prompt).await;
    (kit, run)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// A leader delegates to a real child process; the child makes one scripted
/// tool call and answers; the leader receives the answer.
#[tokio::test]
async fn swarm_kit_two_process_delegation() {
    let kit = SwarmKit::start(
        vec![AgentDef::new(WORKER, WORKER_MODEL, Endpoint::Sse)],
        Script::new().route(
            WORKER_MODEL,
            [
                Reply::tool_call("read_file", serde_json::json!({ "path": "README.md" })),
                Reply::text("The readme says Chatty."),
            ],
        ),
        Script::new(),
    )
    .await;

    let run = kit.run_leader("read the readme").await;

    let out = run.output.as_ref().expect("the delegation succeeded");
    assert!(out.success);
    assert_eq!(out.response, "The readme says Chatty.");
    let requests = kit.sse.requests_for(WORKER_MODEL);
    assert_eq!(
        requests.len(),
        2,
        "one call for the tool, one for the answer"
    );
    assert!(
        String::from_utf8_lossy(&requests[1].body).contains("# Chatty"),
        "the child really ran read_file and sent its result back to the model"
    );
    let lines: Vec<_> = run
        .progress
        .iter()
        .filter_map(|p| match p {
            InvokeAgentProgress::Text(text) | InvokeAgentProgress::Step(text) => {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect();
    assert!(
        lines.contains(&"read_file") && lines.contains(&"\u{2713} read_file"),
        "the parent saw the child's tool call: {lines:?}"
    );
}

/// The same script run 20 times gives identical request bodies once the
/// temp dir, ports and ids are normalised.
#[tokio::test]
async fn swarm_kit_is_deterministic() {
    let runs = futures::future::join_all((0..20).map(|_| async {
        let scenario = kit_scenarios()
            .into_iter()
            .find(|s| s.name == "tool_call_then_result")
            .expect("the scenario exists");
        let (kit, run) = run_scenario(scenario).await;
        assert!(run.output.is_ok(), "{:?}", run.output);
        run.requests
            .iter()
            .map(|r| normalize(&kit, &String::from_utf8_lossy(&r.body)))
            .collect::<Vec<_>>()
    }))
    .await;

    assert_eq!(runs[0].len(), 2);
    for (index, bodies) in runs.iter().enumerate().skip(1) {
        assert_eq!(
            &runs[0], bodies,
            "run {index} sent different request bodies"
        );
    }
}

/// Invariant 10: the parent-side traces recorded before BI-3 still hold.
#[tokio::test]
async fn pre_fabric_goldens_replay() {
    let runs = futures::future::join_all(kit_scenarios().into_iter().map(|scenario| async {
        let name = scenario.name;
        let (kit, run) = run_scenario(scenario).await;
        (name, parent_trace(&kit, &run))
    }))
    .await;

    for (name, lines) in runs {
        assert_pre_fabric(name, &lines);
    }
}

#[test]
fn uuids_are_normalised() {
    assert_eq!(
        replace_uuids("task 0f8fad5b-d9cb-469f-a165-70867728950e done ✓"),
        "task <ID> done ✓"
    );
    assert_eq!(replace_uuids("not-a-uuid"), "not-a-uuid");
}

// ---------------------------------------------------------------------------
// Hop latency: the baseline ADR-0020's latency criterion compares against
// ---------------------------------------------------------------------------

/// What the leader logs as it calls `invoke_agent`.
const CALL_EVENT: &str = "swarm kit: invoke_agent call";
/// What the broker logs as it hands the child its `task` frame
/// (`LocalRunner::run_task`, right after `submit_task`).
const TASK_FRAME_EVENT: &str = "Delegated a task to a local worker";

/// Records when each [`CALL_EVENT`] and [`TASK_FRAME_EVENT`] was logged.
#[derive(Clone, Default)]
struct HopClock(std::sync::Arc<parking_lot::Mutex<Vec<(std::time::Instant, bool)>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for HopClock {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct Message(String);
        impl tracing::field::Visit for Message {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = format!("{value:?}");
                }
            }
        }
        let at = std::time::Instant::now();
        let mut message = Message(String::new());
        event.record(&mut message);
        if message.0 == CALL_EVENT || message.0 == TASK_FRAME_EVENT {
            self.0.lock().push((at, message.0 == CALL_EVENT));
        }
    }
}

/// Delegate `n` one-reply tasks in turn and return each hop: from the
/// leader's `invoke_agent` call to the broker handing the child its `task`
/// frame, both read off tracing timestamps. On `main` before BI-3 a hop
/// spawns a worker process and waits for it to register; BI-8 measures the
/// new path with this same function.
///
/// Runs on the calling thread's tracing dispatcher, so call it from a
/// current-thread runtime: the broker's tasks then log on this thread too.
pub(crate) async fn measure_hop_latency(n: usize) -> Vec<Duration> {
    use tracing_subscriber::layer::SubscriberExt;

    let clock = HopClock::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(clock.clone()));

    let kit = SwarmKit::start(
        vec![AgentDef::new(WORKER, WORKER_MODEL, Endpoint::Sse)],
        Script::new().route(WORKER_MODEL, (0..n).map(|_| Reply::text("done"))),
        Script::new(),
    )
    .await;
    for _ in 0..n {
        tracing::info!("{CALL_EVENT}");
        let run = kit.run_leader("hop").await;
        assert!(run.output.is_ok(), "{:?}", run.output);
    }

    let events = clock.0.lock().clone();
    let hops: Vec<Duration> = events
        .chunks(2)
        .map(|pair| match pair {
            [(called, true), (framed, false)] => framed.duration_since(*called),
            other => panic!("expected a call then a task frame, got {other:?}"),
        })
        .collect();
    assert_eq!(hops.len(), n, "one task frame per call");
    hops
}

/// The pre-BI-3 baseline in `docs/research/fabric-hop-latency-baseline.md`.
/// Ignored: 200 real worker processes take a minute or two. Run with
/// `cargo test -p chatty-tui fabric_hop_latency_baseline -- --ignored --nocapture`.
#[tokio::test(flavor = "current_thread")]
#[ignore = "a measurement, not a check: 200 real worker processes"]
async fn fabric_hop_latency_baseline() {
    let mut hops = measure_hop_latency(200).await;
    hops.sort();
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let at = |q: f64| ms(hops[((hops.len() as f64 * q).ceil() as usize).saturating_sub(1)]);
    let mean = hops.iter().map(|d| ms(*d)).sum::<f64>() / hops.len() as f64;
    println!(
        "hops={} p50={:.1}ms p95={:.1}ms mean={:.1}ms min={:.1}ms max={:.1}ms",
        hops.len(),
        at(0.50),
        at(0.95),
        mean,
        ms(hops[0]),
        ms(hops[hops.len() - 1])
    );
}

// ---------------------------------------------------------------------------
// Calls over the worker's connection (BI-4, AGE-636; invariants 4 and 11)
// ---------------------------------------------------------------------------

pub(crate) const MIDDLE: &str = "kit-middle";
pub(crate) const MIDDLE_MODEL: &str = "kit/middle";
pub(crate) const GRANDCHILD: &str = "kit-grandchild";
pub(crate) const GRANDCHILD_MODEL: &str = "kit/grandchild";

/// Leader → middle worker → grandchild, on separate endpoints (BI-6 owns
/// one shared budget-1 endpoint). The middle worker is a sub-leader that
/// reads the directory, then delegates over its connection; `grandchild`
/// is its model's replies.
pub(crate) async fn nested_kit(grandchild: Vec<Reply>) -> SwarmKit {
    SwarmKit::start(
        vec![
            AgentDef::new(MIDDLE, MIDDLE_MODEL, Endpoint::Sse).sub_leader(),
            AgentDef::new(GRANDCHILD, GRANDCHILD_MODEL, Endpoint::Ndjson),
        ],
        Script::new().route(
            MIDDLE_MODEL,
            [
                Reply::tool_call("list_agents", serde_json::json!({})),
                Reply::tool_call(
                    "invoke_agent",
                    serde_json::json!({ "agent": GRANDCHILD, "prompt": "read the readme" }),
                ),
                Reply::text("The grandchild read it."),
            ],
        ),
        Script::new().route(GRANDCHILD_MODEL, grandchild),
    )
    .await
}

/// The grandchild's replies in the nested tests that complete.
pub(crate) fn reading_grandchild() -> Vec<Reply> {
    vec![
        Reply::tool_call("read_file", serde_json::json!({ "path": "README.md" })),
        Reply::text("It says Chatty."),
    ]
}

/// Every process descended from this test process whose `HOME` is `kit`'s:
/// the kit's workers and whatever they started.
pub(crate) fn subtree(kit: &SwarmKit) -> Vec<i32> {
    let home = format!("HOME={}", kit.root().join("home").display());
    let mut parents = HashMap::new();
    for entry in std::fs::read_dir("/proc").expect("/proc is readable") {
        let path = entry.expect("a /proc entry").path();
        let Some(pid) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.parse::<i32>().ok())
        else {
            continue;
        };
        let Some(ppid) = std::fs::read_to_string(path.join("status"))
            .ok()
            .and_then(|status| {
                status
                    .lines()
                    .find_map(|l| l.strip_prefix("PPid:\t").map(str::to_string))
            })
            .and_then(|p| p.trim().parse::<i32>().ok())
        else {
            continue;
        };
        parents.insert(pid, ppid);
    }
    let me = std::process::id() as i32;
    let descends = |mut pid: i32| {
        while let Some(&parent) = parents.get(&pid) {
            if parent == me {
                return true;
            }
            pid = parent;
        }
        false
    };
    parents
        .keys()
        .copied()
        .filter(|&pid| descends(pid))
        .filter(|&pid| {
            std::fs::read(format!("/proc/{pid}/environ"))
                .is_ok_and(|env| env.split(|b| *b == 0).any(|var| var == home.as_bytes()))
        })
        .collect()
}

/// Whether `pid` still exists — a zombie included, so a process that died
/// but was never reaped still counts.
pub(crate) fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// The tool results a request carries, in order: what the worker's tools
/// handed its model.
pub(crate) fn tool_results(request: &RecordedRequest) -> Vec<serde_json::Value> {
    request.json()["messages"]
        .as_array()
        .expect("a chat request has messages")
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| {
            let content = message["content"].as_str().expect("a tool result is text");
            serde_json::from_str(content).unwrap_or_else(|_| serde_json::json!(content))
        })
        .collect()
}

/// The edge log's message rows, as `(from, to, bytes, outcome)`.
pub(crate) fn message_rows(kit: &SwarmKit) -> Vec<(String, String, u64, String)> {
    std::fs::read_to_string(kit.broker().edge_log_path())
        .expect("the edge log")
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("a JSON row"))
        .filter(|row| row["kind"] == "message")
        .map(|row| {
            (
                row["from"].as_str().unwrap().to_string(),
                row["to"].as_str().unwrap().to_string(),
                row["bytes"].as_u64().unwrap(),
                row["outcome"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Spawn context: sub-leaders use the root broker (BI-5, AGE-637; ADR-0020
// invariants 5 and 6)
// ---------------------------------------------------------------------------

pub(crate) const LEAD: &str = "kit-lead";
pub(crate) const LEAD_MODEL: &str = "kit/lead";

/// A task the root hands the node of `spec` directly, stamped as the
/// root's granted call would be (ADR-0023 § 1), so it opens the node's run.
pub(crate) fn root_task(
    text: &str,
    spec: &str,
) -> chatty_protocol_gateway::participant::DelegatedTask {
    use chatty_protocol_gateway::participant::{CallStamp, DelegatedTask};
    DelegatedTask::new(text).with_call(Some(CallStamp {
        caller: None,
        from_run: None,
        chain: chatty_fabric::CallChain::root("t-fixture")
            .extend(spec)
            .expect("a chain of one"),
    }))
}

/// Poll `done` until it holds; fail naming `what` at the deadline.
pub(crate) async fn wait_until(what: &str, done: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + DEADLINE;
    while !done() {
        assert!(
            std::time::Instant::now() < deadline,
            "{what} never happened"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

pub(crate) use super::swarm_kit_root::{KitRoot, ROOT_MODEL, StartedBroker};
