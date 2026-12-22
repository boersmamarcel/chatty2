use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// One agent, as declared.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSpec {
    pub agent: AgentSection,
    #[serde(default, skip_serializing_if = "ToolsSection::is_empty")]
    pub tools: ToolsSection,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<PluginSpec>,
    #[serde(default, skip_serializing_if = "SwarmSection::is_empty")]
    pub swarm: SwarmSection,
    #[serde(default, skip_serializing_if = "BudgetSection::is_empty")]
    pub budget: BudgetSection,
}

/// What an agent spec says it is: a team (a lead that delegates) or a single
/// agent. Written `"team"` or `"agent"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentKind {
    Team,
    Agent,
}

/// `[agent]`: who it is and what it runs.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSection {
    /// The A2A address, unique within a roster: `/a2a/{name}`.
    pub name: String,
    /// Whether this spec is a team or a single agent. Absent means the
    /// reader decides, as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<AgentKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Resolved like `--model` (id, name, or a substring of the model
    /// identifier). `None` runs the roster's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The model above is this agent's on purpose (ADR-0123): a caller's
    /// `invoke_agent` `model` is not used for it, and the caller is told.
    /// Off by default: a caller may choose the model of its worker.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub model_fixed: bool,
    /// The role's standing instructions, after the base system prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preamble: Option<String>,
    /// A task to try it with, shown on its marketplace listing (MK-T2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub example_prompt: Option<String>,
    /// What changed in this published version, shown on its marketplace
    /// listing (the dashboard's Publish team form, AGE-842).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changelog: Option<String>,
    /// The thinking switch for this agent's model (`extra_params.think`),
    /// over the run's `--think` (AGE-853): a judge that must not think
    /// says `false` here, whatever the run was started with. `None` leaves
    /// the model's own setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub think: Option<bool>,
    /// The output-token cap every model call of this agent carries
    /// (`max_tokens` on the wire), over the model's own `max_tokens`
    /// (AGE-936). Reasoning tokens count against it on servers that think
    /// (vLLM's reasoning parser, OpenAI's reasoning models). `None` leaves
    /// the model's setting; with neither set, no cap is sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
}

/// The model a delegated worker runs on (ADR-0123), before the host maps a
/// tier to a model and applies its limits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelChoice {
    /// What the worker runs on: the caller's request, or the spec's own
    /// model; `None` is the host's default.
    pub model: Option<String>,
    /// Said to the caller when its request was not used.
    pub note: Option<String>,
}

impl AgentSection {
    /// The model this agent runs on when a caller asks for `requested`
    /// (ADR-0123): a pinned spec keeps its own and says so, otherwise the
    /// request wins over the spec's model. The one place a host and a local
    /// runner decide it, so both decide the same way.
    pub fn choose_model(&self, requested: Option<&str>) -> ModelChoice {
        match requested.map(str::trim).filter(|r| !r.is_empty()) {
            Some(requested) if self.model_fixed => ModelChoice {
                model: self.model.clone(),
                note: Some(format!(
                    "'{}' runs on its own model{}; the requested `{requested}` was not used",
                    self.name,
                    self.model
                        .as_deref()
                        .map(|m| format!(" (`{m}`)"))
                        .unwrap_or_default()
                )),
            },
            Some(requested) => ModelChoice {
                model: Some(requested.to_string()),
                note: None,
            },
            None => ModelChoice {
                model: self.model.clone(),
                note: None,
            },
        }
    }
}

impl AgentSpec {
    /// Run this spec on the model a caller asked for (ADR-0123), through
    /// [`AgentSection::choose_model`]: a pinned spec keeps its own, no request
    /// keeps the spec's. What a delegated worker does with the model its task
    /// carries, so the desktop runner and a host decide it the same way.
    pub fn apply_requested_model(&mut self, requested: Option<&str>) -> ModelChoice {
        let choice = self.agent.choose_model(requested);
        self.agent.model = choice.model.clone();
        choice
    }
}

/// `[tools]`: what it may call.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolsSection {
    /// A named tool profile (`coordinator`, `coder`, `reviewer`, `typesetter`,
    /// `web-researcher`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Tool groups switched off on top of the profile; narrows only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disable: Vec<String>,
    /// Skills the role is told to `read_skill` before it starts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<String>,
}

impl ToolsSection {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// `[[plugins]]`: a WASM module this agent runs with. The factory loads one
/// instance per agent and registers its tools as `<module>__<tool>`
/// (`tools::plugin_tool`, PL-U2).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginSpec {
    /// Hive name or local module directory name.
    pub module: String,
    /// A semver requirement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Capabilities this agent grants the plugin: a subset of what its
    /// `metadata` requests (PL-U4). `logging` is always granted; nothing
    /// else is unless listed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grants: Vec<Grant>,
    /// What the plugin's `config::get` reads.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub config: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "PluginLimits::is_empty")]
    pub limits: PluginLimits,
}

/// A capability a spec grants a plugin (PL-D3, PL-U4). Written as its WIT
/// name — `llm`, `config`, `logging`, `file`, `billing` — or `file:<root>`.
///
/// * `llm` runs completions on the calling agent's model. It costs money, so
///   its usage counts against the turn's budget, but it asks no approval.
/// * `config` reads the plugin's `[config]` (the module's, with the spec's
///   `config` on top).
/// * `logging` is always granted; listing it changes nothing.
/// * `file` reads below the module's own `[files] root`; `file:<root>` reads
///   below `<root>` (an absolute path) instead. Read-only either way.
/// * `billing` reserves and settles Hive credits.
///
/// No v1 capability is side-effecting ([`Grant::side_effecting`]); `http` is
/// not a capability in v1 (PL-D3).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum Grant {
    Llm,
    Config,
    Logging,
    /// `root` is `None` for `file`: the module's `[files] root`.
    File {
        root: Option<PathBuf>,
    },
    Billing,
}

/// The grants a spec may write, for error messages.
const GRANT_NAMES: &str = "llm, config, logging, file, file:<root>, billing";

impl Grant {
    /// The WIT capability this grant links.
    pub fn capability(&self) -> chatty_wasm_runtime::Capability {
        use chatty_wasm_runtime::Capability;
        match self {
            Self::Llm => Capability::Llm,
            Self::Config => Capability::Config,
            Self::Logging => Capability::Logging,
            Self::File { .. } => Capability::File,
            Self::Billing => Capability::Billing,
        }
    }

    /// Whether using it changes something outside the plugin, so each call
    /// needs the user's approval under the agent's approval mode (PL-U4 §4).
    /// None of v1's does: `file` is read-only, and `llm` and `billing` cost
    /// money but are counted against the budget instead. A future `http` or
    /// `file-write` would be.
    pub fn side_effecting(&self) -> bool {
        match self {
            Self::Llm | Self::Config | Self::Logging | Self::File { .. } | Self::Billing => false,
        }
    }
}

impl std::str::FromStr for Grant {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if let Some(root) = text.strip_prefix("file:") {
            let root = PathBuf::from(root);
            if !root.is_absolute() {
                return Err(format!(
                    "grant `{text}`: the root of `file:<root>` must be an absolute path"
                ));
            }
            return Ok(Self::File { root: Some(root) });
        }
        match text {
            "llm" => Ok(Self::Llm),
            "config" => Ok(Self::Config),
            "logging" => Ok(Self::Logging),
            "file" => Ok(Self::File { root: None }),
            "billing" => Ok(Self::Billing),
            other => Err(format!(
                "`{other}` is not a capability a plugin can be granted (valid: {GRANT_NAMES})"
            )),
        }
    }
}

impl std::fmt::Display for Grant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::File { root: Some(root) } => write!(f, "file:{}", root.display()),
            other => f.write_str(other.capability().name()),
        }
    }
}

impl TryFrom<String> for Grant {
    type Error = String;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        text.parse()
    }
}

impl From<Grant> for String {
    fn from(grant: Grant) -> Self {
        grant.to_string()
    }
}

impl PluginSpec {
    /// Its grants by name, comma-separated: `llm, config`; `nothing` for
    /// none.
    pub fn grant_list(&self) -> String {
        if self.grants.is_empty() {
            return "nothing".to_string();
        }
        self.grants
            .iter()
            .map(Grant::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// What it requests against what it is granted, as the settings pages
    /// show it (PL-U4): `requests llm, config · grants llm`. `requested`
    /// is its `metadata`'s, by WIT name, `None` when the plugin has not
    /// loaded. A grant it does not request is called out: the agent will
    /// not build with it.
    pub fn capabilities_summary(&self, requested: Option<&[String]>) -> String {
        let grants = format!("grants {}", self.grant_list());
        let Some(requested) = requested else {
            return format!("{grants} · requests unknown (the plugin has not loaded)");
        };
        let requests = if requested.is_empty() {
            "nothing".to_string()
        } else {
            requested.join(", ")
        };
        let unrequested: Vec<String> = self
            .grants
            .iter()
            .filter(|grant| {
                **grant != Grant::Logging
                    && !requested.iter().any(|r| r == grant.capability().name())
            })
            .map(Grant::to_string)
            .collect();
        let mut summary = format!("requests {requests} · {grants}");
        if !unrequested.is_empty() {
            summary.push_str(&format!(
                " · not requested: {} (the agent will not build)",
                unrequested.join(", ")
            ));
        }
        summary
    }
}

/// A plugin's resource ceilings, named as `module.toml` names them.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_memory_mb: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_execution_ms: Option<u64>,
}

impl PluginLimits {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// `[swarm]`: who it may call and who may call it (PL-D4), as
/// [`services::delegation_policy`](crate::services::delegation_policy)
/// reads it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwarmSection {
    /// Agents (names or `*` globs) this agent may delegate to. Empty: it is
    /// offered neither `invoke_agent` nor `list_agents`, whatever its tool
    /// profile.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delegates_to: Vec<String>,
    /// Whether others may call it. Defaults to `true`.
    #[serde(default = "exposed_default", skip_serializing_if = "is_exposed")]
    pub exposed: bool,
    /// When set, only these callers (names or `*` globs) may call it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callers: Option<Vec<String>>,
    /// Offers this agent the `best_of` tool (AGE-853): one task to every
    /// solver at once, then the verifier or the judge picks one attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_of: Option<BestOfSection>,
    /// Caps how many rounds of one fan-out this agent may run (AGE-910): a
    /// round is a model turn that delegates to `rounds.agent`, however many
    /// calls it makes side by side. Past the cap the calls are refused with
    /// [`ROUND_LIMIT_REACHED`](crate::services::round_limit::ROUND_LIMIT_REACHED)
    /// and the agent writes up what it has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rounds: Option<RoundsSection>,
    /// The team's folder (ADR-0111, ADR-0112): one plain workspace folder
    /// (`video`) the team's members read and write their files in. A host
    /// that runs each member in its own machine carries the folder from one
    /// member to the next at the same paths, and in a run of nested teams
    /// shares every team's folder with every member of the run. Set on a
    /// team's lead. `None`: the team passes no files this way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_folder: Option<String>,
}

impl Default for SwarmSection {
    fn default() -> Self {
        Self {
            delegates_to: Vec::new(),
            exposed: exposed_default(),
            callers: None,
            best_of: None,
            rounds: None,
            team_folder: None,
        }
    }
}

/// `[swarm.rounds]`: which callee's fan-out is counted, and the cap
/// (AGE-910).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoundsSection {
    /// The agent whose calls make a round, named literally in
    /// `delegates_to`.
    pub agent: String,
    /// The most rounds the agent may run; at least 1.
    pub max: u32,
    /// A workspace directory, relative, where the host keeps every typed
    /// handoff `agent` returns, one file per note (AGE-1295): the caller's
    /// `invoke_agent` result then carries a short reference instead of the
    /// note, and the caller's other delegations are offered the files.
    /// `None`, the default, keeps the notes in the caller's history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

/// `[swarm.best_of]`: who attempts, and who picks (AGE-853).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BestOfSection {
    /// The agents that each attempt the whole task, independently. At
    /// least two, each named literally in `delegates_to`.
    pub solvers: Vec<String>,
    /// The agent that picks one attempt when no verifier decides, named
    /// literally in `delegates_to`. It selects; it never writes an answer.
    pub judge: String,
}

fn exposed_default() -> bool {
    true
}

fn is_exposed(exposed: &bool) -> bool {
    *exposed
}

impl SwarmSection {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// `[budget]`: ceilings on one task. A caller's remaining budget may lower
/// them at run time, never raise them.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetSection {
    /// Model turns; `0` is uncapped, with the deadline applying.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_agent_turns: Option<u32>,
    /// Wall-clock budget: seconds, or `90s`, `30m`, `2h`, `1h30m`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_duration: Option<String>,
    /// Dollars one task may spend, checked by the spend gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cap_usd: Option<f64>,
    /// How many agents one task of this spec may start in total, children
    /// of children included. It can only lower the host's own limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_spawns: Option<u32>,
}

impl BudgetSection {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}
