//! `AgentSpec`: the one declarative definition of an agent (PL-D2, AGE-614).
//!
//! An agent used to be defined three ways — a `VirtualAgentConfig` in module
//! settings, a `team.json` leader/roster entry, and whatever a host built from
//! its own settings. A spec is that definition once, read the same way by
//! every host:
//!
//! ```toml
//! [agent]
//! name = "local-reviewer"
//! description = "Reviews a worker's branch"
//! model = "qwen3:4b"            # resolved like --model
//! preamble = "Verify, do not trust."
//! example_prompt = "Review the branch fix/login"  # shown in the marketplace
//! changelog = "Checks the merge base first"       # this version's changes
//!
//! [tools]
//! profile = "reviewer"          # a tool_profile name
//! disable = ["fs-write"]        # tool groups, narrows only
//! skills = ["coder-reviewer"]   # read_skill names
//!
//! [[plugins]]                   # its tools become the agent's (PL-U2)
//! module = "benford"
//! version = "^0.2"
//! grants = ["llm"]              # a subset of what it requests (PL-U4)
//!
//! [swarm]
//! delegates_to = ["local-coder"]
//! exposed = true
//!
//! [budget]
//! max_agent_turns = 0           # 0 = uncapped, the deadline applies
//! max_duration = "30m"
//! cap_usd = 2.0                 # per task, feeds the spend gate
//! ```
//!
//! TOML on disk, the same shape as JSON on the wire. Unknown fields are an
//! error naming the field — `extra_args` in particular is gone, not ignored.
//!
//! Specs live in `<workspace>/.chatty/agents/<name>.toml`, then
//! `<data_dir>/chatty/agents/<name>.toml`, then the presets compiled into
//! this crate (`crates/chatty-core/agents/`). The first match wins; a
//! malformed file there is an error, not a fall-through.
//! [`AgentBuildContext::from_spec`](crate::factories::AgentBuildContext::from_spec)
//! turns one into what an agent is built with.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::factories::agent_factory::{PROFILE_UNION_SEPARATOR, tool_profile, tool_profile_names};
use crate::services::turn_budget::parse_duration;
use crate::settings::models::execution_settings::{
    TOOL_GROUPS, VALID_TOOL_GROUPS, canonical_tool_group,
};
use crate::settings::models::models_store::{ModelConfig, resolve_model_query};

/// The relative directory specs live in under a workspace.
pub const WORKSPACE_AGENTS_DIR: &str = ".chatty/agents";

/// The specs compiled into the binary: `(name, spec.toml)`. Every exposed
/// one is on the default roster; the members internal to a team (those that
/// name their `callers`) are served for their lead but never offered to the
/// root.
pub const PRESETS: &[(&str, &str)] = &[
    (
        "analyst-swarm-coordinator",
        include_str!("../agents/analyst-swarm-coordinator.toml"),
    ),
    (
        "analyst-swarm-data-coder",
        include_str!("../agents/analyst-swarm-data-coder.toml"),
    ),
    (
        "analyst-swarm-benford-analyst",
        include_str!("../agents/analyst-swarm-benford-analyst.toml"),
    ),
    (
        "analyst-swarm-reviewer",
        include_str!("../agents/analyst-swarm-reviewer.toml"),
    ),
    (
        "crosscheck-data-direct",
        include_str!("../agents/crosscheck-data-direct.toml"),
    ),
    (
        "crosscheck-data-lead",
        include_str!("../agents/crosscheck-data-lead.toml"),
    ),
    (
        "crosscheck-data-plan",
        include_str!("../agents/crosscheck-data-plan.toml"),
    ),
    (
        "crosscheck-data-verify",
        include_str!("../agents/crosscheck-data-verify.toml"),
    ),
    (
        "crosscheck-judge",
        include_str!("../agents/crosscheck-judge.toml"),
    ),
    (
        "crosscheck-lead",
        include_str!("../agents/crosscheck-lead.toml"),
    ),
    (
        "crosscheck-solver-direct",
        include_str!("../agents/crosscheck-solver-direct.toml"),
    ),
    (
        "crosscheck-solver-plan",
        include_str!("../agents/crosscheck-solver-plan.toml"),
    ),
    (
        "crosscheck-solver-verify",
        include_str!("../agents/crosscheck-solver-verify.toml"),
    ),
    (
        "crosscheck-writer",
        include_str!("../agents/crosscheck-writer.toml"),
    ),
    (
        "deep-research-lead",
        include_str!("../agents/deep-research-lead.toml"),
    ),
    (
        "deep-research-web-researcher",
        include_str!("../agents/deep-research-web-researcher.toml"),
    ),
    (
        "deep-research-writer",
        include_str!("../agents/deep-research-writer.toml"),
    ),
    (
        "deep-research-checker",
        include_str!("../agents/deep-research-checker.toml"),
    ),
    ("video-lead", include_str!("../agents/video-lead.toml")),
    (
        "video-recorder",
        include_str!("../agents/video-recorder.toml"),
    ),
    (
        "motion-designer",
        include_str!("../agents/motion-designer.toml"),
    ),
    ("video-editor", include_str!("../agents/video-editor.toml")),
    (
        "video-checker",
        include_str!("../agents/video-checker.toml"),
    ),
    ("deck-lead", include_str!("../agents/deck-lead.toml")),
    ("deck-writer", include_str!("../agents/deck-writer.toml")),
    ("deck-checker", include_str!("../agents/deck-checker.toml")),
    ("runway-lead", include_str!("../agents/runway-lead.toml")),
    (
        "runway-modeler",
        include_str!("../agents/runway-modeler.toml"),
    ),
    (
        "runway-checker",
        include_str!("../agents/runway-checker.toml"),
    ),
    (
        "code-reviewer",
        include_str!("../agents/code-reviewer.toml"),
    ),
    ("coder", include_str!("../agents/coder.toml")),
    ("coding-lead", include_str!("../agents/coding-lead.toml")),
    ("curator-lead", include_str!("../agents/curator-lead.toml")),
    ("data-analyst", include_str!("../agents/data-analyst.toml")),
    (
        "example-checker",
        include_str!("../agents/example-checker.toml"),
    ),
    ("researcher", include_str!("../agents/researcher.toml")),
    ("reviewer", include_str!("../agents/reviewer.toml")),
    ("scout", include_str!("../agents/scout.toml")),
    ("spec-writer", include_str!("../agents/spec-writer.toml")),
    ("tester", include_str!("../agents/tester.toml")),
    ("typesetter", include_str!("../agents/typesetter.toml")),
    ("writer", include_str!("../agents/writer.toml")),
];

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

/// `[agent]`: who it is and what it runs.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSection {
    /// The A2A address, unique within a roster: `/a2a/{name}`.
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Resolved like `--model` (id, name, or a substring of the model
    /// identifier). `None` runs the roster's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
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
}

impl BudgetSection {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// One thing wrong with a spec.
#[derive(Clone, Debug, PartialEq)]
pub enum SpecError {
    BadName(String),
    /// The name is [`chatty_fabric::ROOT_NAME`], which only the broker's
    /// root goes by (ADR-0023 § 2): no spec may take it.
    ReservedName(String),
    UnknownProfile(String),
    UnknownToolGroup(String),
    BadModel(String),
    DuplicatePlugin(String),
    BadPlugin(String),
    /// A grant the plugin does not request. Found when the plugin loads:
    /// what it requests is in its `metadata`.
    UnrequestedGrant(String),
    BadDuration(String),
    BadCap(f64),
    /// `agent.max_tokens` is zero: no call could answer.
    BadMaxTokens,
    /// `swarm.best_of` is malformed: too few solvers, or a name not in
    /// `delegates_to`.
    BadBestOf(String),
    /// `swarm.rounds` is malformed: a cap of zero, or an agent not in
    /// `delegates_to`.
    BadRounds(String),
    /// `swarm.team_folder` is not one plain folder name.
    BadTeamFolder(String),
}

impl std::fmt::Display for SpecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadName(name) => write!(
                f,
                "agent.name '{name}' is not a name: use lowercase letters, digits, '-' and '_', \
                 starting with a letter or digit, at most 64 characters"
            ),
            Self::ReservedName(name) => write!(
                f,
                "agent.name '{name}' is reserved: only the broker's root goes by it"
            ),
            Self::UnknownProfile(profile) => {
                let valid = tool_profile_names().join(", ");
                match bad_union_part(profile) {
                    Some(why) => write!(
                        f,
                        "tools.profile '{profile}' is not a tool profile: in a \
                         '{PROFILE_UNION_SEPARATOR}' union each part must be a tool profile, \
                         named once, and {why} (valid: {valid})"
                    ),
                    None => write!(
                        f,
                        "tools.profile '{profile}' is not a tool profile (valid: {valid}, or \
                         several joined by '{PROFILE_UNION_SEPARATOR}' for their union, such as \
                         'coder{PROFILE_UNION_SEPARATOR}reviewer')"
                    ),
                }
            }
            Self::UnknownToolGroup(group) => write!(
                f,
                "tools.disable names '{group}', which is not a tool group (valid: {VALID_TOOL_GROUPS})"
            ),
            Self::BadModel(model) => write!(f, "agent.model '{model}' names no configured model"),
            Self::DuplicatePlugin(module) => {
                write!(f, "plugins lists module '{module}' more than once")
            }
            Self::BadPlugin(why) => write!(f, "plugins: {why}"),
            Self::UnrequestedGrant(why) => write!(f, "plugins: {why}"),
            Self::BadDuration(why) => write!(f, "budget.max_duration: {why}"),
            Self::BadCap(cap) => write!(f, "budget.cap_usd {cap} is not a positive amount"),
            Self::BadMaxTokens => write!(f, "agent.max_tokens must be at least 1"),
            Self::BadBestOf(why) => write!(f, "swarm.best_of: {why}"),
            Self::BadRounds(why) => write!(f, "swarm.rounds: {why}"),
            Self::BadTeamFolder(folder) => write!(
                f,
                "swarm.team_folder '{folder}' is not one folder name: use letters, digits, \
                 '.', '-' and '_', not starting with '.', at most 100 characters"
            ),
        }
    }
}

/// What is wrong with a `+` union of profiles (AGE-1137): its first part
/// that is empty, not a profile, or named twice. `None` for a name that is
/// not a union.
fn bad_union_part(profile: &str) -> Option<String> {
    if !profile.contains(PROFILE_UNION_SEPARATOR) {
        return None;
    }
    let mut seen = Vec::new();
    for part in profile.split(PROFILE_UNION_SEPARATOR) {
        if part.is_empty() {
            return Some("it has an empty part".to_string());
        }
        if tool_profile(part).is_none() {
            return Some(format!("'{part}' is not one"));
        }
        if seen.contains(&part) {
            return Some(format!("'{part}' is named twice"));
        }
        seen.push(part);
    }
    None
}

/// Every problem with a spec, reported together.
#[derive(Clone, Debug, PartialEq)]
pub struct SpecErrors(pub Vec<SpecError>);

impl std::fmt::Display for SpecErrors {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let lines: Vec<String> = self.0.iter().map(|e| format!("  - {e}")).collect();
        write!(f, "invalid agent spec:\n{}", lines.join("\n"))
    }
}

impl std::error::Error for SpecErrors {}

/// Whether `name` is the root's, which no spec may take (ADR-0023 § 2).
fn is_reserved_name(name: &str) -> bool {
    name == chatty_fabric::ROOT_NAME
}

fn is_valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    name.len() <= 64
        && (first.is_ascii_lowercase() || first.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

impl AgentSpec {
    /// A spec with only a name: the full tool set, the default model.
    pub fn named(name: &str) -> Self {
        Self {
            agent: AgentSection {
                name: name.to_string(),
                ..AgentSection::default()
            },
            ..Self::default()
        }
    }

    pub fn from_toml(text: &str) -> Result<Self> {
        Ok(toml::from_str(text)?)
    }

    pub fn to_toml(&self) -> Result<String> {
        Ok(toml::to_string(self)?)
    }

    pub fn from_json(text: &str) -> Result<Self> {
        Ok(serde_json::from_str(text)?)
    }

    pub fn to_json(&self) -> Result<String> {
        Ok(serde_json::to_string(self)?)
    }

    /// `budget.max_duration`, parsed. `None` when unset or invalid (an
    /// invalid one fails [`validate`](Self::validate)).
    pub fn max_duration(&self) -> Option<Duration> {
        parse_duration(self.budget.max_duration.as_deref()?).ok()
    }

    /// Check the spec, reporting every problem at once. With `models`, the
    /// model reference must also resolve among them.
    pub fn validate(&self, models: Option<&[ModelConfig]>) -> Result<(), SpecErrors> {
        let mut errors = Vec::new();
        if !is_valid_name(&self.agent.name) {
            errors.push(SpecError::BadName(self.agent.name.clone()));
        } else if is_reserved_name(&self.agent.name) {
            errors.push(SpecError::ReservedName(self.agent.name.clone()));
        }
        if let Some(model) = self.agent.model.as_deref() {
            let resolves = match models {
                Some(models) => resolve_model_query(models, Some(model)).is_some(),
                None => true,
            };
            if model.trim().is_empty() || !resolves {
                errors.push(SpecError::BadModel(model.to_string()));
            }
        }
        if let Some(profile) = self.tools.profile.as_deref()
            && tool_profile(profile).is_none()
        {
            errors.push(SpecError::UnknownProfile(profile.to_string()));
        }
        for group in &self.tools.disable {
            if !TOOL_GROUPS.contains(&canonical_tool_group(group).as_str()) {
                errors.push(SpecError::UnknownToolGroup(group.clone()));
            }
        }
        let mut modules = HashSet::new();
        for plugin in &self.plugins {
            if plugin.module.trim().is_empty() {
                errors.push(SpecError::BadPlugin("a plugin names no module".to_string()));
            } else if !modules.insert(plugin.module.as_str()) {
                errors.push(SpecError::DuplicatePlugin(plugin.module.clone()));
            }
            let file_grants = plugin
                .grants
                .iter()
                .filter(|grant| matches!(grant, Grant::File { .. }))
                .count();
            if file_grants > 1 {
                errors.push(SpecError::BadPlugin(format!(
                    "`{}` is granted `file` more than once; grant one root",
                    plugin.module
                )));
            }
        }
        if let Some(duration) = self.budget.max_duration.as_deref()
            && let Err(why) = parse_duration(duration)
        {
            errors.push(SpecError::BadDuration(why));
        }
        if let Some(cap) = self.budget.cap_usd
            && !(cap.is_finite() && cap > 0.0)
        {
            errors.push(SpecError::BadCap(cap));
        }
        if self.agent.max_tokens == Some(0) {
            errors.push(SpecError::BadMaxTokens);
        }
        if let Some(best_of) = &self.swarm.best_of {
            if best_of.solvers.len() < 2 {
                errors.push(SpecError::BadBestOf(
                    "name at least two solvers".to_string(),
                ));
            }
            for name in best_of
                .solvers
                .iter()
                .chain(std::iter::once(&best_of.judge))
            {
                if !self.swarm.delegates_to.contains(name) {
                    errors.push(SpecError::BadBestOf(format!(
                        "'{name}' is not named in swarm.delegates_to"
                    )));
                }
            }
        }
        if let Some(rounds) = &self.swarm.rounds {
            if rounds.max == 0 {
                errors.push(SpecError::BadRounds("max must be at least 1".to_string()));
            }
            if !self.swarm.delegates_to.contains(&rounds.agent) {
                errors.push(SpecError::BadRounds(format!(
                    "'{}' is not named in swarm.delegates_to",
                    rounds.agent
                )));
            }
            if let Some(dir) = rounds.notes.as_deref() {
                let path = std::path::Path::new(dir);
                let inside = path
                    .components()
                    .all(|part| matches!(part, std::path::Component::Normal(_)));
                if dir.trim().is_empty() || !inside {
                    errors.push(SpecError::BadRounds(format!(
                        "notes '{dir}' must be a relative directory inside the workspace"
                    )));
                }
            }
        }
        if let Some(folder) = self.swarm.team_folder.as_deref()
            && !is_team_folder(folder)
        {
            errors.push(SpecError::BadTeamFolder(folder.to_string()));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(SpecErrors(errors))
        }
    }
}

/// Whether `folder` is one plain folder name, as a host's file routes take
/// one: `[A-Za-z0-9._-]`, not starting with `.`, at most 100 characters.
pub fn is_team_folder(folder: &str) -> bool {
    !folder.is_empty()
        && folder.len() <= 100
        && !folder.starts_with('.')
        && folder
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

/// Where a spec was found.
#[derive(Clone, Debug, PartialEq)]
pub enum SpecSource {
    /// `<workspace>/.chatty/agents/`, this file.
    Workspace(PathBuf),
    /// `<data_dir>/chatty/agents/`, this file.
    DataDir(PathBuf),
    /// One of [`PRESETS`].
    Preset,
}

/// A spec and where it came from.
#[derive(Clone, Debug, PartialEq)]
pub struct LoadedSpec {
    pub spec: AgentSpec,
    pub source: SpecSource,
}

/// One entry of [`list_agent_specs`]. A name found in more than one place is
/// listed once per place; every entry but the first is `shadowed`.
#[derive(Clone, Debug, PartialEq)]
pub struct ListedSpec {
    pub name: String,
    pub source: SpecSource,
    pub shadowed: bool,
}

fn spec_dirs(workspace: Option<&Path>, data_dir: Option<&Path>) -> Vec<(PathBuf, bool)> {
    let mut dirs = Vec::new();
    if let Some(root) = workspace {
        dirs.push((root.join(WORKSPACE_AGENTS_DIR), true));
    }
    if let Some(root) = data_dir {
        dirs.push((root.join("chatty").join("agents"), false));
    }
    dirs
}

fn source_for(path: PathBuf, in_workspace: bool) -> SpecSource {
    if in_workspace {
        SpecSource::Workspace(path)
    } else {
        SpecSource::DataDir(path)
    }
}

/// Load the spec `name` from the workspace, the platform data directory, or
/// the presets, in that order.
pub fn load_agent_spec(name: &str, workspace: Option<&Path>) -> Result<LoadedSpec> {
    load_agent_spec_from(name, workspace, dirs::data_dir().as_deref())
}

/// [`load_agent_spec`] with the data directory given rather than the
/// platform's.
pub fn load_agent_spec_from(
    name: &str,
    workspace: Option<&Path>,
    data_dir: Option<&Path>,
) -> Result<LoadedSpec> {
    if !is_valid_name(name) {
        bail!("{}", SpecError::BadName(name.to_string()));
    }
    if is_reserved_name(name) {
        bail!("{}", SpecError::ReservedName(name.to_string()));
    }
    let dirs = spec_dirs(workspace, data_dir);
    for (dir, in_workspace) in &dirs {
        let path = dir.join(format!("{name}.toml"));
        if !path.is_file() {
            continue;
        }
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let spec = parse_named(name, &text)
            .with_context(|| format!("{} is not a valid agent spec", path.display()))?;
        return Ok(LoadedSpec {
            spec,
            source: source_for(path, *in_workspace),
        });
    }
    if let Some((_, text)) = PRESETS.iter().find(|(preset, _)| *preset == name) {
        let spec = parse_named(name, text).expect("a preset spec is valid");
        return Ok(LoadedSpec {
            spec,
            source: SpecSource::Preset,
        });
    }
    bail!(
        "no agent spec '{name}': looked in {}, and the presets are {}",
        dirs.iter()
            .map(|(dir, _)| dir.join(format!("{name}.toml")).display().to_string())
            .collect::<Vec<_>>()
            .join(", "),
        PRESETS
            .iter()
            .map(|(preset, _)| *preset)
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn parse_named(name: &str, text: &str) -> Result<AgentSpec> {
    let spec = AgentSpec::from_toml(text)?;
    spec.validate(None)?;
    if spec.agent.name != name {
        bail!(
            "agent.name '{}' does not match the file's name '{name}'",
            spec.agent.name
        );
    }
    Ok(spec)
}

/// Every spec a workspace can reach, in lookup order: the workspace's, the
/// data directory's, then the presets. A name found twice is listed twice,
/// the later entry marked `shadowed`.
pub fn list_agent_specs(workspace: Option<&Path>) -> Vec<ListedSpec> {
    list_agent_specs_from(workspace, dirs::data_dir().as_deref())
}

/// [`list_agent_specs`] with the data directory given rather than the
/// platform's.
pub fn list_agent_specs_from(workspace: Option<&Path>, data_dir: Option<&Path>) -> Vec<ListedSpec> {
    let mut seen = HashSet::new();
    let mut listed = Vec::new();
    for (dir, in_workspace) in spec_dirs(workspace, data_dir) {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "toml") && path.is_file())
            .collect();
        files.sort();
        for path in files {
            let Some(name) = path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::to_string)
            else {
                continue;
            };
            listed.push(ListedSpec {
                shadowed: !seen.insert(name.clone()),
                name,
                source: source_for(path, in_workspace),
            });
        }
    }
    for (name, _) in PRESETS {
        listed.push(ListedSpec {
            shadowed: !seen.insert(name.to_string()),
            name: name.to_string(),
            source: SpecSource::Preset,
        });
    }
    listed
}

/// The specs behind a roster of names. An empty roster is the default one
/// ([`exposed_specs`]): `local-agent`, your own exposed specs, and the
/// presets they delegate to — one kind of agent, whatever file or preset
/// defined it (PL-U5, AGE-760).
pub fn load_roster(names: &[String], workspace: Option<&Path>) -> Result<Vec<AgentSpec>> {
    load_roster_from(names, workspace, dirs::data_dir().as_deref())
}

/// [`load_roster`] with the data directory given rather than the
/// platform's.
pub fn load_roster_from(
    names: &[String],
    workspace: Option<&Path>,
    data_dir: Option<&Path>,
) -> Result<Vec<AgentSpec>> {
    if names.is_empty() {
        return Ok(exposed_specs_from(workspace, data_dir));
    }
    let default_name = crate::tools::LOCAL_AGENT_NAME;
    names
        .iter()
        .map(|name| {
            // `local-agent` declared beside a preset keeps the default
            // worker: the bare spec, unless a spec directory defines one
            // (AGE-760).
            let defined = || {
                spec_dirs(workspace, data_dir)
                    .iter()
                    .any(|(dir, _)| dir.join(format!("{name}.toml")).is_file())
            };
            if name == default_name && !defined() {
                return Ok(AgentSpec::named(default_name));
            }
            load_agent_spec_from(name, workspace, data_dir).map(|loaded| loaded.spec)
        })
        .collect()
}

/// The names the root agent is offered as its `local_agents`, from the
/// roster [`load_roster`] loads: `declared` when it names any agents, else
/// the default roster — less every spec that names its `callers`, which is
/// a team's internal worker only its lead may call (AGE-760).
pub fn roster_names(declared: &[String], workspace: Option<&Path>) -> Vec<String> {
    roster_names_from(declared, workspace, dirs::data_dir().as_deref())
}

/// [`roster_names`] with the data directory given rather than the
/// platform's.
pub fn roster_names_from(
    declared: &[String],
    workspace: Option<&Path>,
    data_dir: Option<&Path>,
) -> Vec<String> {
    root_agent_names_of(declared, &inspect_agent_specs_from(workspace, data_dir))
}

/// The names the broker serves, over listings already read: `declared`
/// when it names any agents, else `local-agent` and the default roster's
/// served listings ([`default_roster`]).
pub fn roster_names_of(declared: &[String], listings: &[SpecListing]) -> Vec<String> {
    if !declared.is_empty() {
        return declared.to_vec();
    }
    let default_name = crate::tools::LOCAL_AGENT_NAME;
    let mut names = vec![default_name.to_string()];
    names.extend(
        default_roster(listings)
            .into_iter()
            .filter(|listing| listing.name != default_name)
            .map(|listing| listing.name.clone()),
    );
    names
}

/// [`roster_names`] over listings already read: [`roster_names_of`] less
/// the specs that name their `callers`. A plain root is no named caller,
/// so a team-internal worker (`crosscheck-writer`, `callers = ["crosscheck-lead", ...]`)
/// is never offered to it; its lead still reaches it through the broker
/// (AGE-760).
pub fn root_agent_names_of(declared: &[String], listings: &[SpecListing]) -> Vec<String> {
    roster_names_of(declared, listings)
        .into_iter()
        .filter(|name| {
            !listings.iter().any(|listing| {
                &listing.name == name
                    && !listing.shadowed
                    && listing
                        .spec
                        .as_ref()
                        .is_ok_and(|spec| spec.swarm.callers.is_some())
            })
        })
        .collect()
}

/// The served listings the default roster holds, in lookup order: every
/// first definition that is exposed, from a spec directory or built in. A
/// team's internal members are among them, so its lead reaches them through
/// the broker; [`root_agent_names_of`] keeps them from the root.
fn default_roster(listings: &[SpecListing]) -> Vec<&SpecListing> {
    listings
        .iter()
        .filter(|listing| listing.is_served())
        .collect()
}

/// The workspace a conversation's own roster and the broker's roster must
/// both resolve from (AGE-719, PL-U5b): the conversation's own working
/// directory when it has one, else the process's shared default. The
/// broker (refreshed from the shared default, or the active conversation's
/// working directory when it has one) and a conversation's own agent build
/// call this with the same two inputs, so neither can privately pick a
/// different workspace for the same conversation.
pub fn roster_workspace<'a>(
    default_workspace: Option<&'a Path>,
    conversation_working_dir: Option<&'a Path>,
) -> Option<&'a Path> {
    conversation_working_dir.or(default_workspace)
}

/// Whether a conversation may safely publish the names [`roster_workspace`]
/// found for it as its `local_agents`.
///
/// `broker_is_live` is whether a broker/gateway is actually running right
/// now; `broker_workspace` is the workspace it was last built to serve
/// (meaningless when no broker is live). No broker yet means nothing to
/// disagree with — the roster names are the best guess available until one
/// starts. Once a broker *is* running, though, its workspace is ground
/// truth: a conversation whose own resolved workspace does not match it
/// must not list names the live broker cannot reach (the "Do" section of
/// AGE-719 — fail loudly rather than list an agent that can't be reached).
pub fn roster_workspace_matches(
    conversation_workspace: Option<&Path>,
    broker_workspace: Option<&Path>,
    broker_is_live: bool,
) -> bool {
    !broker_is_live || conversation_workspace == broker_workspace
}

/// The default roster's specs, in lookup order and once per name:
/// `local-agent` first (a bare spec unless a spec directory defines one),
/// then each first definition whose `swarm.exposed` is set — your own
/// specs, and a preset only when one of them delegates to it
/// ([`default_roster`], AGE-760). A file that does not load is left out
/// with a warning rather than taking the whole roster down; the Agents
/// settings page and `/agents` show it with its error.
pub fn exposed_specs(workspace: Option<&Path>) -> Vec<AgentSpec> {
    exposed_specs_from(workspace, dirs::data_dir().as_deref())
}

/// [`exposed_specs`] with the data directory given rather than the
/// platform's.
pub fn exposed_specs_from(workspace: Option<&Path>, data_dir: Option<&Path>) -> Vec<AgentSpec> {
    let default_name = crate::tools::LOCAL_AGENT_NAME;
    let listings = inspect_agent_specs_from(workspace, data_dir);
    for listing in &listings {
        if let (Err(error), false) = (&listing.spec, listing.shadowed) {
            tracing::warn!(
                agent = %listing.name,
                %error,
                "Leaving an agent spec that does not load out of the roster"
            );
        }
    }
    let mut specs: Vec<AgentSpec> = default_roster(&listings)
        .into_iter()
        .filter_map(|listing| listing.spec.clone().ok())
        .collect();
    match specs
        .iter()
        .position(|spec| spec.agent.name == default_name)
    {
        Some(at) => {
            let spec = specs.remove(at);
            specs.insert(0, spec);
        }
        None => specs.insert(0, AgentSpec::named(default_name)),
    }
    specs
}

/// One spec file or preset as the Agents settings page and `/agents` show
/// it: where it was found, whether a nearer one shadows it, and what it
/// declares — or why it does not load.
#[derive(Clone, Debug, PartialEq)]
pub struct SpecListing {
    pub name: String,
    pub source: SpecSource,
    pub shadowed: bool,
    pub spec: Result<AgentSpec, String>,
}

impl SpecListing {
    /// Whether the broker serves it: the name's first definition, loaded,
    /// and exposed.
    pub fn is_served(&self) -> bool {
        !self.shadowed && self.spec.as_ref().is_ok_and(|spec| spec.swarm.exposed)
    }

    /// A preset team's internal member (its `swarm.callers` is set): where
    /// specs are listed for people, its team's lead stands for it.
    pub fn is_team_member_preset(&self) -> bool {
        self.source == SpecSource::Preset
            && self
                .spec
                .as_ref()
                .is_ok_and(|spec| spec.swarm.callers.is_some())
    }
}

impl SpecSource {
    /// Where it was found, for a person: the file, or `preset`.
    pub fn label(&self) -> String {
        match self {
            Self::Workspace(path) | Self::DataDir(path) => path.display().to_string(),
            Self::Preset => "preset".to_string(),
        }
    }
}

/// Every spec a workspace can reach, each loaded from its own file (a
/// shadowed one too), in [`list_agent_specs`] order.
pub fn inspect_agent_specs(workspace: Option<&Path>) -> Vec<SpecListing> {
    inspect_agent_specs_from(workspace, dirs::data_dir().as_deref())
}

/// [`inspect_agent_specs`] with the data directory given rather than the
/// platform's.
pub fn inspect_agent_specs_from(
    workspace: Option<&Path>,
    data_dir: Option<&Path>,
) -> Vec<SpecListing> {
    list_agent_specs_from(workspace, data_dir)
        .into_iter()
        .map(|listed| {
            let spec = match &listed.source {
                SpecSource::Workspace(path) | SpecSource::DataDir(path) => {
                    std::fs::read_to_string(path)
                        .with_context(|| format!("failed to read {}", path.display()))
                        .and_then(|text| parse_named(&listed.name, &text))
                }
                SpecSource::Preset => PRESETS
                    .iter()
                    .find(|(preset, _)| *preset == listed.name)
                    .map(|(_, text)| parse_named(&listed.name, text))
                    .expect("a listed preset exists"),
            }
            .map_err(|error| format!("{error:#}"));
            SpecListing {
                name: listed.name,
                source: listed.source,
                shadowed: listed.shadowed,
                spec,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::models::providers_store::ProviderType;

    const FULL: &str = r#"
[agent]
name = "auditor"
description = "Audits number sets for Benford's-law anomalies"
model = "qwen3:4b"
preamble = "You audit financial datasets."

[tools]
profile = "reviewer"
disable = ["shell"]
skills = ["benford-audit"]

[[plugins]]
module = "benford"
version = "^0.2"
grants = ["llm"]
config = { threshold = "0.05" }
limits = { max_memory_mb = 64, max_execution_ms = 10000 }

[swarm]
delegates_to = ["data-analyst", "*-reviewer"]
exposed = true
callers = ["data-lead"]

[budget]
max_agent_turns = 0
max_duration = "30m"
cap_usd = 2.0
"#;

    #[test]
    fn agent_spec_round_trips_toml_and_json() {
        let spec = AgentSpec::from_toml(FULL).expect("the full example parses");
        assert_eq!(spec.agent.name, "auditor");
        assert_eq!(spec.tools.profile.as_deref(), Some("reviewer"));
        assert_eq!(spec.plugins[0].config["threshold"], "0.05");
        assert_eq!(spec.plugins[0].limits.max_memory_mb, Some(64));
        assert_eq!(spec.swarm.callers.as_deref().unwrap(), ["data-lead"]);
        assert_eq!(spec.max_duration(), Some(Duration::from_secs(1800)));
        assert_eq!(spec.budget.cap_usd, Some(2.0));
        spec.validate(None).expect("the full example is valid");

        let toml_again = AgentSpec::from_toml(&spec.to_toml().unwrap()).unwrap();
        assert_eq!(toml_again, spec);
        let json_again = AgentSpec::from_json(&spec.to_json().unwrap()).unwrap();
        assert_eq!(json_again, spec);

        // A bare spec writes nothing but its name.
        let bare = AgentSpec::named("local-agent");
        assert_eq!(
            bare.to_json().unwrap(),
            r#"{"agent":{"name":"local-agent"}}"#
        );
        assert_eq!(
            AgentSpec::from_toml(&bare.to_toml().unwrap()).unwrap(),
            bare
        );

        // `exposed` defaults to true; only `false` is written.
        assert!(bare.swarm.exposed);
        let mut hidden = bare.clone();
        hidden.swarm.exposed = false;
        let json = hidden.to_json().unwrap();
        assert!(json.contains(r#""exposed":false"#), "{json}");
        assert_eq!(AgentSpec::from_json(&json).unwrap(), hidden);
    }

    /// PL-U4: grants are capabilities by WIT name, or `file:<root>` with an
    /// absolute root; anything else (`http` included, not in v1) fails the
    /// parse naming the valid ones, and two file roots fail validation.
    #[test]
    fn plugin_grants_are_capabilities() {
        let root = std::env::temp_dir().join("weights");
        let file_root = format!("file:{}", root.display());
        let spec = AgentSpec::from_toml(&format!(
            "[agent]\nname = \"a\"\n[[plugins]]\nmodule = \"m\"\n\
             grants = [\"llm\", \"config\", \"logging\", \"billing\", {file_root:?}]\n"
        ))
        .expect("every v1 capability parses");
        assert_eq!(
            spec.plugins[0].grants,
            [
                Grant::Llm,
                Grant::Config,
                Grant::Logging,
                Grant::Billing,
                Grant::File { root: Some(root) },
            ]
        );
        let back = AgentSpec::from_toml(&spec.to_toml().unwrap()).unwrap();
        assert_eq!(back, spec, "grants round-trip as their names");

        for (grant, why) in [
            ("http", "`http` is not a capability a plugin can be granted"),
            ("file:weights", "must be an absolute path"),
        ] {
            let err = AgentSpec::from_toml(&format!(
                "[agent]\nname = \"a\"\n[[plugins]]\nmodule = \"m\"\ngrants = [{grant:?}]\n"
            ))
            .unwrap_err()
            .to_string();
            assert!(err.contains(why), "{grant}: {err}");
        }

        let mut spec = AgentSpec::named("a");
        spec.plugins = vec![PluginSpec {
            module: "m".to_string(),
            grants: vec![
                Grant::File { root: None },
                Grant::File {
                    root: Some(std::env::temp_dir()),
                },
            ],
            ..PluginSpec::default()
        }];
        let err = spec.validate(None).unwrap_err().to_string();
        assert!(
            err.contains("`m` is granted `file` more than once"),
            "{err}"
        );
    }

    /// PL-U4 §5: the settings pages show requested against granted, and
    /// call out a grant the plugin does not request.
    #[test]
    fn plugin_capabilities_summary_shows_requested_against_granted() {
        let mut plugin = PluginSpec {
            module: "benford".to_string(),
            grants: vec![Grant::Llm],
            ..PluginSpec::default()
        };
        let requested = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        assert_eq!(
            plugin.capabilities_summary(Some(&requested(&["llm", "config"]))),
            "requests llm, config · grants llm"
        );
        assert_eq!(
            plugin.capabilities_summary(None),
            "grants llm · requests unknown (the plugin has not loaded)"
        );
        plugin.grants = vec![Grant::Logging, Grant::File { root: None }];
        assert_eq!(
            plugin.capabilities_summary(Some(&[])),
            "requests nothing · grants logging, file · not requested: file (the agent will not \
             build)"
        );
        plugin.grants.clear();
        assert_eq!(
            plugin.capabilities_summary(Some(&requested(&["config"]))),
            "requests config · grants nothing"
        );
    }

    #[test]
    fn agent_spec_rejects_extra_args() {
        for text in [
            "[agent]\nname = \"x\"\nextra_args = [\"--enable\", \"fetch\"]\n",
            "extra_args = [\"--enable\"]\n[agent]\nname = \"x\"\n",
        ] {
            let err = AgentSpec::from_toml(text).unwrap_err().to_string();
            assert!(err.contains("extra_args"), "{err}");
        }
        let err = AgentSpec::from_json(r#"{"agent":{"name":"x","extra_args":[]}}"#)
            .unwrap_err()
            .to_string();
        assert!(err.contains("extra_args"), "{err}");

        // Through the loader, too: the file is refused, not run without it.
        let workspace = tempfile::tempdir().unwrap();
        let dir = workspace.path().join(WORKSPACE_AGENTS_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("x.toml"),
            "[agent]\nname = \"x\"\nextra_args = [\"--enable\"]\n",
        )
        .unwrap();
        let err = format!(
            "{:#}",
            load_agent_spec_from("x", Some(workspace.path()), None).unwrap_err()
        );
        assert!(err.contains("extra_args"), "{err}");
    }

    #[test]
    fn agent_spec_reports_all_errors() {
        let spec = AgentSpec {
            agent: AgentSection {
                name: "Bad Name".to_string(),
                model: Some("no-such-model".to_string()),
                max_tokens: Some(0),
                ..AgentSection::default()
            },
            tools: ToolsSection {
                profile: Some("wizard".to_string()),
                disable: vec!["shell".to_string(), "teleport".to_string()],
                skills: Vec::new(),
            },
            plugins: vec![
                PluginSpec {
                    module: "benford".to_string(),
                    ..PluginSpec::default()
                },
                PluginSpec {
                    module: "benford".to_string(),
                    ..PluginSpec::default()
                },
            ],
            swarm: SwarmSection::default(),
            budget: BudgetSection {
                max_duration: Some("soon".to_string()),
                cap_usd: Some(-1.0),
                ..BudgetSection::default()
            },
        };
        let models = [ModelConfig::new(
            "qwen3:4b".to_string(),
            "qwen3:4b".to_string(),
            ProviderType::Ollama,
            "qwen3:4b".to_string(),
        )];
        let errors = spec.validate(Some(&models)).unwrap_err().0;
        assert!(errors.contains(&SpecError::BadName("Bad Name".to_string())));
        assert!(errors.contains(&SpecError::BadModel("no-such-model".to_string())));
        assert!(errors.contains(&SpecError::UnknownProfile("wizard".to_string())));
        assert!(errors.contains(&SpecError::UnknownToolGroup("teleport".to_string())));
        assert!(errors.contains(&SpecError::DuplicatePlugin("benford".to_string())));
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, SpecError::BadDuration(_)))
        );
        assert!(errors.contains(&SpecError::BadCap(-1.0)));
        assert!(errors.contains(&SpecError::BadMaxTokens));
        assert_eq!(errors.len(), 8, "{errors:?}");

        let text = SpecErrors(errors).to_string();
        for field in [
            "agent.name",
            "agent.model",
            "tools.profile",
            "tools.disable",
            "plugins",
            "budget.max_duration",
            "budget.cap_usd",
            "agent.max_tokens",
        ] {
            assert!(text.contains(field), "{field} missing from: {text}");
        }
    }

    /// AGE-1137: an unknown profile's error teaches the `+` union form, and
    /// for a union names the part that is wrong.
    #[test]
    fn an_unknown_profile_error_names_the_bad_union_part() {
        let message = |profile: &str| SpecError::UnknownProfile(profile.to_string()).to_string();

        let plain = message("wizard");
        assert!(plain.contains("'wizard'"), "{plain}");
        assert!(plain.contains("joined by '+'"), "{plain}");

        let union = message("coder+nope");
        assert!(union.contains("'coder+nope'"), "{union}");
        assert!(union.contains("'nope' is not one"), "{union}");
        assert!(union.contains("'+'"), "{union}");
        assert!(!union.contains("'coder' is"), "{union}");

        let twice = message("coder+coder");
        assert!(twice.contains("'coder' is named twice"), "{twice}");
        let empty = message("coder+");
        assert!(empty.contains("an empty part"), "{empty}");
    }

    #[test]
    fn spec_lookup_order() {
        let workspace = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let ws_dir = workspace.path().join(WORKSPACE_AGENTS_DIR);
        let data_dir = data.path().join("chatty").join("agents");
        let write = |dir: &Path, preamble: &str| {
            std::fs::create_dir_all(dir).unwrap();
            let path = dir.join("researcher.toml");
            std::fs::write(
                &path,
                format!("[agent]\nname = \"researcher\"\npreamble = \"{preamble}\"\n"),
            )
            .unwrap();
            path
        };

        let loaded =
            load_agent_spec_from("researcher", Some(workspace.path()), Some(data.path())).unwrap();
        assert_eq!(loaded.source, SpecSource::Preset);

        let data_path = write(&data_dir, "data");
        let loaded =
            load_agent_spec_from("researcher", Some(workspace.path()), Some(data.path())).unwrap();
        assert_eq!(loaded.source, SpecSource::DataDir(data_path.clone()));
        assert_eq!(loaded.spec.agent.preamble.as_deref(), Some("data"));

        let ws_path = write(&ws_dir, "workspace");
        let loaded =
            load_agent_spec_from("researcher", Some(workspace.path()), Some(data.path())).unwrap();
        assert_eq!(loaded.source, SpecSource::Workspace(ws_path.clone()));
        assert_eq!(loaded.spec.agent.preamble.as_deref(), Some("workspace"));

        let listed: Vec<_> = list_agent_specs_from(Some(workspace.path()), Some(data.path()))
            .into_iter()
            .filter(|entry| entry.name == "researcher")
            .collect();
        assert_eq!(
            listed,
            vec![
                ListedSpec {
                    name: "researcher".to_string(),
                    source: SpecSource::Workspace(ws_path),
                    shadowed: false,
                },
                ListedSpec {
                    name: "researcher".to_string(),
                    source: SpecSource::DataDir(data_path),
                    shadowed: true,
                },
                ListedSpec {
                    name: "researcher".to_string(),
                    source: SpecSource::Preset,
                    shadowed: true,
                },
            ]
        );
        let reviewer = list_agent_specs_from(Some(workspace.path()), Some(data.path()))
            .into_iter()
            .find(|entry| entry.name == "reviewer")
            .unwrap();
        assert!(
            !reviewer.shadowed,
            "a preset nobody overrides is not shadowed"
        );

        let err = load_agent_spec_from("nope", Some(workspace.path()), None)
            .unwrap_err()
            .to_string();
        assert!(err.contains(".chatty/agents/nope.toml"), "{err}");
        assert!(load_agent_spec_from("../x", None, None).is_err());
    }

    #[test]
    fn a_file_whose_name_disagrees_with_its_spec_is_refused() {
        let workspace = tempfile::tempdir().unwrap();
        let dir = workspace.path().join(WORKSPACE_AGENTS_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.toml"), "[agent]\nname = \"b\"\n").unwrap();
        let err = format!(
            "{:#}",
            load_agent_spec_from("a", Some(workspace.path()), None).unwrap_err()
        );
        assert!(err.contains("does not match"), "{err}");
    }

    #[test]
    fn every_preset_is_valid_and_named_after_itself() {
        for (name, _) in PRESETS {
            let loaded = load_agent_spec_from(name, None, None).unwrap();
            assert_eq!(loaded.spec.agent.name, *name);
        }
    }

    /// AGE-983: the typesetter writes a big document in parts — a few
    /// files of grouped sections (few enough for its turn budget), a long
    /// one appended in parts, a main file that includes them — and compiles
    /// the main file once they are all written, so no one call carries the
    /// whole document.
    #[test]
    fn the_typesetter_writes_in_parts_and_compiles_at_the_end() {
        let preamble = load_agent_spec_from("typesetter", None, None)
            .unwrap()
            .spec
            .agent
            .preamble
            .unwrap_or_default();
        for phrase in [
            "never as one long write_file call",
            "at most about 10 files, well under your turn budget",
            "\"append\": true",
            "#include",
            "compile only that main file, once every part is written",
        ] {
            assert!(preamble.contains(phrase), "{phrase:?} in {preamble}");
        }
    }

    /// AGE-752: what ships reads well in Settings → Agents and `list_agents`:
    /// every preset has a one-line description and a preamble, names no
    /// model (the roster's default runs it), and has a budget: a turn cap or
    /// a deadline.
    #[test]
    fn every_preset_is_described_and_budgeted() {
        for (name, _) in PRESETS {
            let spec = load_agent_spec_from(name, None, None).unwrap().spec;
            let description = spec.agent.description.as_deref().unwrap_or_default();
            assert!(
                !description.is_empty() && !description.contains('\n') && description.len() <= 130,
                "{name}: {description:?}"
            );
            assert!(
                spec.agent
                    .preamble
                    .as_deref()
                    .is_some_and(|p| !p.is_empty()),
                "{name} has a preamble"
            );
            assert!(spec.agent.model.is_none(), "{name}: no preset pins a model");
            assert!(
                spec.budget.max_agent_turns.is_some() || spec.budget.max_duration.is_some(),
                "{name} has a budget"
            );
        }
    }

    /// AGE-992: a hosted data analyst ran the default spec, with no turn
    /// cap, and one delegation made ~300 model calls. Its preset caps a
    /// delegation at 60 tool turns and 15 minutes, delegates to nobody, and
    /// keeps the tools it computes with (AGE-979's DuckDB tools, calculate,
    /// code execution).
    #[test]
    fn the_data_analyst_is_capped_and_keeps_its_data_tools() {
        let spec = load_agent_spec_from("data-analyst", None, None)
            .unwrap()
            .spec;
        assert_eq!(spec.budget.max_agent_turns, Some(60));
        assert_eq!(spec.max_duration(), Some(Duration::from_secs(15 * 60)));
        assert!(spec.swarm.exposed && spec.swarm.callers.is_none());
        assert!(spec.swarm.delegates_to.is_empty(), "a leaf worker");
        let profile = tool_profile(spec.tools.profile.as_deref().unwrap()).unwrap();
        for tool in [
            "query_data",
            "describe_data",
            "profile_data",
            "file_structure_detector",
            "calculate",
            "execute_code",
            "read_file",
        ] {
            assert!(profile.allows(tool), "{tool}");
        }
        let preamble = spec.agent.preamble.as_deref().unwrap();
        for tool in ["query_data", "execute_code", "calculate"] {
            assert!(preamble.contains(tool), "the preamble names {tool}");
        }
    }

    /// AGE-992: on hosted the reviewer's cap now bites; 40 turns and 15
    /// minutes fit a batch review plus building the answer table from
    /// every result file.
    #[test]
    fn the_reviewer_fits_a_batch_review_and_the_table_build() {
        let spec = load_agent_spec_from("reviewer", None, None).unwrap().spec;
        assert_eq!(spec.budget.max_agent_turns, Some(40));
        assert_eq!(spec.max_duration(), Some(Duration::from_secs(15 * 60)));
    }

    /// AGE-937: the shared reviewer re-derives every figure instead of
    /// reading along, checks that each number is possible, and rejects a
    /// figure that fails. The calculator it is pointed at must be one its
    /// own spec lets through, or the instruction is dead text.
    #[test]
    fn the_reviewer_recomputes_figures_with_a_tool_it_has() {
        let spec = load_agent_spec_from("reviewer", None, None).unwrap().spec;
        let preamble = spec.agent.preamble.as_deref().unwrap();
        for needle in [
            "Recompute every number",
            "calculate evaluates an expression exactly",
            "between 0 and 100%",
            "a count of things is a whole number",
            "parts add up to their stated total",
            "units and scales stay consistent",
            "answer REQUEST_CHANGES and name the figure",
        ] {
            assert!(preamble.contains(needle), "{needle:?} in {preamble:?}");
        }
        let profile = tool_profile(spec.tools.profile.as_deref().unwrap()).unwrap();
        // `calculate` is in every build, a hosted one without DuckDB
        // included (AGE-942); query_data only where DuckDB is.
        assert!(profile.allows("calculate"));
        assert!(profile.allows("query_data"));
        // query_data comes with the read tools (fs-read).
        assert!(
            !spec.tools.disable.iter().any(|group| group == "fs-read"),
            "{:?}",
            spec.tools.disable
        );
    }

    /// AGE-1021: the lead refuses an issue that is not swarm-ready before it
    /// spends anything, and the headings it checks for are exactly
    /// `coding::REQUIRED_SECTIONS`, so the model's check and the function agree.
    #[test]
    fn the_coding_lead_checks_swarm_readiness_first() {
        let spec = load_agent_spec_from("coding-lead", None, None)
            .unwrap()
            .spec;
        let preamble = spec.agent.preamble.as_deref().unwrap();
        let quoted: Vec<&str> = preamble
            .split('"')
            .skip(1)
            .step_by(2)
            .filter(|q| crate::coding::REQUIRED_SECTIONS.contains(q))
            .collect();
        assert_eq!(quoted, crate::coding::REQUIRED_SECTIONS);
        let first = preamble.find("swarm-ready").unwrap();
        assert!(
            first < preamble.find("1. Read the state files").unwrap(),
            "the check comes before step 1"
        );
        for phrase in [
            "NOT DONE on the first line",
            "issue not swarm-ready: <the missing headings",
            "delegate nothing",
            "coding::issue_readiness",
        ] {
            assert!(preamble.contains(phrase), "{phrase}");
        }
    }

    /// AGE-1048: the lead's state is on the branch: it reads the plan and
    /// progress files first, continues from the first step not done, has the
    /// coder write them, and has them removed before the PR.
    #[test]
    fn the_coding_lead_keeps_its_state_on_the_branch() {
        let spec = load_agent_spec_from("coding-lead", None, None)
            .unwrap()
            .spec;
        let preamble = spec.agent.preamble.as_deref().unwrap();
        for phrase in [
            ".chatty/plan.md",
            ".chatty/progress.md",
            "append-only",
            "[ ] not started, [~] in progress or [x] done",
            "You edit no file, so the coder writes and updates them",
            "At the start of every turn, and in every new lease, read both first",
            "continue from the first step that is not [x]",
            "never redo a finished step",
            "the first coder call writes .chatty/plan.md",
            "before any code",
            "Before the PR",
            "Remove the lead's state files",
            "git rm -f .chatty/plan.md",
            "The PR diff then holds only the change",
        ] {
            assert!(preamble.contains(phrase), "{phrase}");
        }
        assert!(
            preamble.find("swarm-ready").unwrap() < preamble.find(".chatty/plan.md").unwrap(),
            "the readiness check stays first"
        );
        assert!(
            preamble.find("Before the PR").unwrap() < preamble.find("7. Only when github").unwrap(),
            "the state files go before step 7"
        );
    }

    /// AGE-957: the coding team's lead plans and delegates and edits
    /// nothing: its profile has no write, commit or shell tool. It
    /// delegates to exactly coder, reviewer and tester, requires both
    /// verdicts, and bounds its fix loop; a turn cap and a deadline bound
    /// the run.
    #[test]
    fn the_coding_lead_delegates_and_edits_nothing() {
        let spec = load_agent_spec_from("coding-lead", None, None)
            .unwrap()
            .spec;
        assert_eq!(
            spec.swarm.delegates_to,
            ["coder", "code-reviewer", "tester", "github"]
        );
        assert!(spec.swarm.exposed && spec.swarm.callers.is_none());
        assert_eq!(spec.budget.max_agent_turns, Some(50));
        assert_eq!(spec.max_duration(), Some(Duration::from_secs(150 * 60)));
        // AGE-1034: the CI loop is there, and only when github is a roster
        // agent, so a run without it (local, non-GitHub) keeps working.
        let preamble = spec.agent.preamble.as_deref().unwrap();
        for phrase in [
            "Only when github is among your agents",
            "open_or_update_pr",
            "\"draft\": true",
            "Closes <issue id>",
            "ship:auto",
            "ci-fix",
            "pr_checks",
            "\"wait_secs\": 1200",
            "CHECKS: PASS",
            "failing_check_log",
            "CLASS: INFRA",
            "CLASS: CODE",
            "rerun_failed_jobs",
            "at most 2 reruns per task",
            "not required",
            "NOT DONE: CI infra only",
            "NOT DONE: environment blocked",
            "never answer NOT DONE while a required check is still pending",
            "At most 3 CI rounds",
            "Never ask github for another repository, head or base",
            "the last CHECKS line",
            "one call at a time: open_or_update_pr first",
            "Never send two github calls together",
        ] {
            assert!(preamble.contains(phrase), "{phrase}");
        }
        let profile = tool_profile(spec.tools.profile.as_deref().unwrap()).unwrap();
        for tool in [
            "invoke_agent",
            "read_file",
            "git_log",
            "git_diff",
            "git_merge",
        ] {
            assert!(profile.allows(tool), "{tool}");
        }
        for tool in [
            "write_file",
            "apply_diff",
            "delete_file",
            "git_commit",
            "shell_execute",
            "execute_code",
        ] {
            assert!(!profile.allows(tool), "the lead may not {tool}");
        }
        let preamble = spec.agent.preamble.as_deref().unwrap();
        for needle in [
            "change no file yourself",
            "acceptance criteria",
            "merge it into yours with git_merge",
            "TESTS: PASS",
            "MUTATION CAUGHT or MUTATION MISSED",
            "MUTATION MISSED counts as a fix round",
            "APPROVE",
            "numbered list of fixes",
            "At most 2 fix rounds",
            "DONE or NOT DONE",
            "Never switch to, merge into or push the base branch",
        ] {
            assert!(preamble.contains(needle), "{needle:?} in {preamble}");
        }
    }

    /// AGE-957: the coder edits, commits on the branch it was started on
    /// and pushes nothing; it delegates to nobody, and only the coding
    /// lead may call it (AGE-998: a lead run without `--team` is offered
    /// its callers-only members).
    #[test]
    fn the_coder_commits_on_its_branch_and_is_a_leaf() {
        let spec = load_agent_spec_from("coder", None, None).unwrap().spec;
        assert!(spec.swarm.delegates_to.is_empty(), "a leaf worker");
        assert!(spec.swarm.exposed);
        assert_eq!(
            spec.swarm.callers.as_deref(),
            Some(&["coding-lead".to_string()][..])
        );
        assert!(spec.budget.max_agent_turns.is_some() && spec.max_duration().is_some());
        let profile = tool_profile(spec.tools.profile.as_deref().unwrap()).unwrap();
        for tool in [
            "read_file",
            "apply_diff",
            "write_file",
            "git_add",
            "git_commit",
            "shell_execute",
        ] {
            assert!(profile.allows(tool), "{tool}");
        }
        assert_eq!(spec.tools.disable, ["code-exec"]);
        let preamble = spec.agent.preamble.as_deref().unwrap();
        for needle in [
            "smallest change",
            "git_commit",
            "Never create, switch to or merge another branch, and never push",
            "numbered list of fixes",
        ] {
            assert!(preamble.contains(needle), "{needle:?} in {preamble}");
        }
    }

    /// AGE-1523: a worker step is a cargo build in a VM, so the coding team
    /// iterates with the fast checks (`cargo check -p`, the changed tests in
    /// their own target) and runs the final ones (clippy --all-targets, the
    /// suite) once, in the tester. The curation team writes the item's Check
    /// commands as an Iterate and a Final list for that. No preset tells a
    /// worker to run a bare `cargo test <name>`, which builds and links every
    /// test binary of the workspace for one test.
    #[test]
    fn the_coding_team_iterates_with_fast_checks_and_runs_the_final_ones_once() {
        let preamble = |name: &str| {
            load_agent_spec_from(name, None, None)
                .unwrap()
                .spec
                .agent
                .preamble
                .unwrap()
        };
        let expect = |name: &str, phrases: &[&str]| {
            let text = preamble(name);
            for phrase in phrases {
                assert!(text.contains(phrase), "{name}: {phrase:?} in {text}");
            }
        };
        expect(
            "coder",
            &[
                "Iterate check commands",
                "cargo check -p <crate>",
                "cargo test -p <crate> --lib <name>",
                "cargo test -p <crate> --test <file> <name>",
                "Never a bare cargo test <name>",
                "clippy --all-targets or the whole test suite while you iterate",
                "the tester runs the final checks after you",
                "cargo fmt --all before you commit",
            ],
        );
        expect(
            "tester",
            &[
                "When the task gives check commands, run those",
                "its Final commands when it splits them into Iterate and Final",
                "`cargo test -p <crate> --lib <test name>`",
                "Never a bare `cargo test <test name>`",
            ],
        );
        expect(
            "code-reviewer",
            &[
                "cargo test -p <crate> --lib <name>",
                "Never a bare cargo test <name>",
                "do not run clippy or the whole suite again",
            ],
        );
        expect(
            "coding-lead",
            &[
                "Iterate check commands (the fast ones; never its Final ones)",
                "with the task's Check commands word for word (its Final ones",
                "run that test in its own test target",
            ],
        );
        expect(
            "spec-writer",
            &[
                "in two lists under this one heading",
                "A line Iterate:",
                "cargo check -p <crate>",
                "A line Final:",
                "run once at the end",
                "cargo clippy -p <crate> --all-targets -- -D warnings",
                "cargo fmt --all --check",
            ],
        );
        expect("scout", &["cargo check -p <crate>", "--test <file>"]);
        expect("example-checker", &["never a bare cargo test <name>"]);
        // Every `cargo test <...>` with no package left in these presets is one
        // they warn against.
        for name in [
            "coder",
            "tester",
            "code-reviewer",
            "coding-lead",
            "scout",
            "example-checker",
            "spec-writer",
        ] {
            let text = preamble(name);
            for (at, _) in text.match_indices("cargo test <") {
                let before = &text[..at];
                assert!(
                    before.ends_with("bare ") || before.ends_with("bare `"),
                    "{name} runs a bare cargo test at {at}: {text}"
                );
            }
        }
    }

    /// AGE-957: the tester runs the repository's own checks — from
    /// `.chatty/checks`, else the README, else a well-known default — with
    /// the shell, changes nothing, and answers `TESTS: PASS` or
    /// `TESTS: FAIL` with the failing output.
    #[test]
    fn the_tester_runs_the_repository_s_checks_and_changes_nothing() {
        let spec = load_agent_spec_from("tester", None, None).unwrap().spec;
        assert!(spec.swarm.delegates_to.is_empty(), "a leaf worker");
        assert!(spec.swarm.exposed);
        // Only the coding lead may call it (AGE-998).
        assert_eq!(
            spec.swarm.callers.as_deref(),
            Some(&["coding-lead".to_string()][..])
        );
        assert!(spec.budget.max_agent_turns.is_some() && spec.max_duration().is_some());
        assert!(spec.tools.disable.is_empty(), "{:?}", spec.tools.disable);
        let profile = tool_profile(spec.tools.profile.as_deref().unwrap()).unwrap();
        for tool in ["shell_execute", "read_file", "list_directory", "git_diff"] {
            assert!(profile.allows(tool), "{tool}");
        }
        for tool in [
            "write_file",
            "apply_diff",
            "delete_file",
            "move_file",
            "git_add",
            "git_commit",
            "git_merge",
            "execute_code",
        ] {
            assert!(!profile.allows(tool), "the tester may not {tool}");
        }
        let preamble = spec.agent.preamble.as_deref().unwrap();
        for needle in [
            ".chatty/checks",
            "README",
            "python -m pytest -q",
            "cargo test",
            "shell_execute",
            "grep -E '^test result|FAILED|panicked'",
            "git show --stat HEAD",
            "MUTATION CAUGHT",
            "MUTATION MISSED",
            "git checkout -- <file>",
            "Never commit",
            "TESTS: PASS",
            "TESTS: FAIL",
            "never answer TESTS: PASS without having run the checks",
        ] {
            assert!(preamble.contains(needle), "{needle:?} in {preamble}");
        }
    }

    /// AGE-957: the shared reviewer also reviews a code change: against
    /// the task's acceptance criteria, read with the git tools, its fixes
    /// numbered and located. It has no shell (AGE-1032: the coding team's
    /// `code-reviewer` is the one with it).
    #[test]
    fn the_reviewer_reviews_a_code_change_against_its_criteria() {
        let spec = load_agent_spec_from("reviewer", None, None).unwrap().spec;
        let preamble = spec.agent.preamble.as_deref().unwrap();
        for needle in [
            "acceptance criterion",
            "git_diff",
            "The first line of your answer is APPROVE or REQUEST_CHANGES, then a numbered list",
        ] {
            assert!(preamble.contains(needle), "{needle:?} in {preamble:?}");
        }
        let profile = tool_profile(spec.tools.profile.as_deref().unwrap()).unwrap();
        assert!(profile.allows("git_diff") && profile.allows("git_log"));
        assert_eq!(spec.tools.disable, ["shell"]);
    }

    /// AGE-1032: the coding team's reviewer runs the tests and `git show`
    /// through the shell, read-only by instruction: the shell group is on,
    /// and the profile has no write or commit tool.
    #[test]
    fn the_code_reviewer_can_run_the_tests_and_writes_nothing() {
        let spec = load_agent_spec_from("code-reviewer", None, None)
            .unwrap()
            .spec;
        assert!(spec.swarm.delegates_to.is_empty(), "a leaf worker");
        assert!(spec.swarm.exposed && spec.swarm.callers.is_none());
        assert!(spec.budget.max_agent_turns.is_some() && spec.max_duration().is_some());
        assert!(spec.tools.disable.is_empty(), "{:?}", spec.tools.disable);
        let profile = tool_profile(spec.tools.profile.as_deref().unwrap()).unwrap();
        for tool in ["shell_execute", "git_diff", "git_log", "read_file"] {
            assert!(profile.allows(tool), "{tool}");
        }
        for tool in [
            "write_file",
            "apply_diff",
            "delete_file",
            "git_add",
            "git_commit",
            "git_merge",
        ] {
            assert!(!profile.allows(tool), "the code-reviewer may not {tool}");
        }
        let preamble = spec.agent.preamble.as_deref().unwrap();
        for needle in [
            "acceptance criterion",
            "git_diff",
            "shell_execute",
            "git show --stat HEAD",
            "You are read-only",
            "The first line of your answer is APPROVE or REQUEST_CHANGES, then a numbered list",
        ] {
            assert!(preamble.contains(needle), "{needle:?} in {preamble:?}");
        }
    }

    /// The curation team (AGE-1053), as its lead and members are named.
    const CURATION_TEAM: [&str; 4] = ["curator-lead", "scout", "spec-writer", "example-checker"];

    /// Whether `spec` is offered `tool`: its profile allows it and no
    /// disabled group takes it away (the git group holds every `git_` tool,
    /// the shell group every `shell_` one).
    fn offers(spec: &AgentSpec, tool: &str) -> bool {
        let profile = tool_profile(spec.tools.profile.as_deref().unwrap()).unwrap();
        let disabled = |group: &str| spec.tools.disable.iter().any(|g| g == group);
        profile.allows(tool)
            && !(tool.starts_with("git_") && disabled("git"))
            && !(tool.starts_with("shell_") && disabled("shell"))
    }

    /// AGE-1053: the curation team writes no code. Its lead delegates to
    /// exactly scout, spec-writer and example-checker (no coder); no member
    /// is offered a write, commit, merge or code-execution tool; scout and
    /// example-checker have the shell (read-only by instruction), the lead
    /// and spec-writer do not. Every member is exposed and bounded.
    #[test]
    fn the_curation_team_reads_and_writes_text_only() {
        let lead = load_agent_spec_from("curator-lead", None, None)
            .unwrap()
            .spec;
        assert_eq!(
            lead.swarm.delegates_to,
            ["scout", "spec-writer", "example-checker"]
        );
        assert_eq!(lead.tools.profile.as_deref(), Some("coordinator"));
        assert_eq!(lead.budget.max_agent_turns, Some(24));
        assert_eq!(lead.max_duration(), Some(Duration::from_secs(150 * 60)));
        for name in CURATION_TEAM {
            let spec = load_agent_spec_from(name, None, None).unwrap().spec;
            assert!(spec.swarm.exposed && spec.swarm.callers.is_none(), "{name}");
            assert!(
                spec.budget.max_agent_turns.is_some() && spec.max_duration().is_some(),
                "{name}"
            );
            assert!(!spec.swarm.delegates_to.iter().any(|d| d == "coder"));
            if name != "curator-lead" {
                assert!(spec.swarm.delegates_to.is_empty(), "{name} is a leaf");
            }
            for tool in [
                "write_file",
                "apply_diff",
                "create_directory",
                "delete_file",
                "move_file",
                "git_add",
                "git_create_branch",
                "git_switch_branch",
                "git_commit",
                "git_merge",
                "execute_code",
            ] {
                assert!(!offers(&spec, tool), "{name} may not {tool}");
            }
            assert!(offers(&spec, "read_file"), "{name} reads");
            let shell = matches!(name, "scout" | "example-checker");
            assert_eq!(offers(&spec, "shell_execute"), shell, "{name}'s shell");
        }
        assert!(offers(&lead, "invoke_agent"));
    }

    /// AGE-1053: the lead's steps, its one fix round, and the `items`
    /// outcome grammar that `coding::parse_items` reads. The headings it
    /// checks for, and the ones spec-writer writes, are exactly
    /// `coding::REQUIRED_SECTIONS`.
    #[test]
    fn the_curator_lead_runs_its_steps_and_answers_in_the_items_grammar() {
        let preamble = |name: &str| {
            load_agent_spec_from(name, None, None)
                .unwrap()
                .spec
                .agent
                .preamble
                .unwrap()
        };
        for name in ["curator-lead", "spec-writer"] {
            let text = preamble(name);
            let quoted: Vec<&str> = text
                .split('"')
                .skip(1)
                .step_by(2)
                .filter(|q| crate::coding::REQUIRED_SECTIONS.contains(q))
                .collect();
            assert_eq!(quoted, crate::coding::REQUIRED_SECTIONS, "{name}");
        }
        let lead = preamble("curator-lead");
        for phrase in [
            "change no file yourself",
            "there is no coder",
            ".chatty/plan.md and .chatty/progress.md",
            "2. Delegate to scout",
            "3. Delegate to spec-writer",
            "4. Delegate to example-checker",
            "EXAMPLES: OK",
            "Allow up to 3 fix rounds",
            "fewer BLOCKING mismatches than the one before",
            "never escalate over line numbers, wording or paths alone",
            "inside the item's Change section (no new heading)",
            "one search of your own",
            "NOTHING FOUND, reply REJECT",
            "already checked out at /workspace",
            "coding::issue_readiness",
            "ITEMS: <n>",
            "PARTIAL WORK: SOUND or PARTIAL WORK: UNSOUND: <why>",
            "--- ITEM <id-suggestion> ---",
            "--- END ITEM ---",
            "REJECT: <why>",
            "ESCALATE: <why>",
            "depends-on: <id>[, <id>]",
            "conflict-keys: <path or crate>",
            "ship: auto or ship: draft",
            "unique in the answer",
            "coding::parse_items",
            "never identical to the failed one",
            "Never the failed item again as it was",
        ] {
            assert!(lead.contains(phrase), "{phrase:?} in {lead}");
        }
        // The steps run in order: scout, spec-writer, example-checker, the fix.
        let at = |phrase: &str| lead.find(phrase).unwrap();
        assert!(at("2. Delegate to scout") < at("3. Delegate to spec-writer"));
        assert!(at("3. Delegate to spec-writer") < at("4. Delegate to example-checker"));
        assert!(at("4. Delegate to example-checker") < at("Allow up to 3 fix rounds"));

        // The checker separates what stops a worker from what is only a note, and checks an
        // absence claim across every file type before it reports one.
        let checker = preamble("example-checker");
        for phrase in [
            "EXAMPLES: OK when every claim holds or only MINOR findings",
            "EXAMPLES: MISMATCH only when at least one finding is BLOCKING",
            "BLOCKING: <n>",
            "grep -rn -F",
            "UNVERIFIED, never a mismatch",
        ] {
            assert!(checker.contains(phrase), "{phrase:?} in {checker}");
        }
        // The grammar the preamble describes is the one parse_items reads.
        let answer = "ITEMS: 2\nPARTIAL WORK: SOUND\n--- ITEM a ---\nship: auto\n\nbody\n\
                      --- END ITEM ---\n--- ITEM b ---\ndepends-on: a\nconflict-keys: x.rs\n\
                      ship: draft\n\nmore\n--- END ITEM ---";
        let parsed = crate::coding::parse_items(answer).unwrap();
        assert_eq!(parsed.partial_work, Some(crate::coding::PartialWork::Sound));
        assert_eq!(parsed.items[1].depends_on, ["a"]);
        assert_eq!(parsed.items[1].ship, crate::coding::Ship::Draft);

        let scout = preamble("scout");
        for phrase in [
            "change nothing",
            "file:line",
            ".chatty/checks",
            "shell_execute",
            "whether you ran it or only read the code",
            "Never edit, install, commit or check out",
            "NOTHING FOUND",
            "already checked out at /workspace",
            "Never clone",
            "git branch -r names the base",
        ] {
            assert!(scout.contains(phrase), "{phrase:?} in {scout}");
        }
        let writer = preamble("spec-writer");
        for phrase in [
            "You write no file",
            "never invent one",
            "Only these files change.",
            "None: no new tests.",
            "never for billing, credentials or security",
            "--- ITEM <id-suggestion> ---",
            "--- END ITEM ---",
            "depends-on: <id>[, <id>]",
            "conflict-keys: <path or crate>",
            "ship: auto or ship: draft",
            "draft when the change touches billing, credentials or security",
            "numbered list of mismatches",
            "never the same text",
        ] {
            assert!(writer.contains(phrase), "{phrase:?} in {writer}");
        }
        let checker = preamble("example-checker");
        for phrase in [
            "change nothing",
            "shell_execute",
            "Dry mutation check",
            "grep -n -F '<line>' <file>",
            "Do not change it",
            "never edit, install, commit or check out",
            "EXAMPLES: OK",
            "EXAMPLES: MISMATCH only when at least one finding is BLOCKING",
            "RAN or READ",
        ] {
            assert!(checker.contains(phrase), "{phrase:?} in {checker}");
        }
    }

    fn names(specs: &[AgentSpec]) -> Vec<&str> {
        specs.iter().map(|spec| spec.agent.name.as_str()).collect()
    }

    /// With nothing declared and no spec of your own, the roster is
    /// `local-agent` and the built-in presets: the broker serves every one,
    /// the root is offered each but a team's internal members.
    #[test]
    fn default_roster_is_local_agent_and_the_presets() {
        let roster = load_roster_from(&[], None, None).unwrap();
        assert_eq!(roster[0], AgentSpec::named(crate::tools::LOCAL_AGENT_NAME));
        assert_eq!(
            roster_names_from(&[], None, None),
            [
                "local-agent",
                "analyst-swarm-coordinator",
                "crosscheck-data-lead",
                "crosscheck-lead",
                "deep-research-lead",
                "video-lead",
                "deck-lead",
                "runway-lead",
                "code-reviewer",
                "coding-lead",
                "curator-lead",
                "data-analyst",
                "example-checker",
                "researcher",
                "reviewer",
                "scout",
                "spec-writer",
                "typesetter",
                "writer",
            ]
        );
        // The broker also serves the internal members, for their leads.
        for (name, _) in PRESETS {
            assert!(names(&roster).contains(name), "{name} is served");
        }
    }

    /// Every built-in leader or standalone agent is on the default roster,
    /// and no member internal to a team (it names its `callers`) is.
    #[test]
    fn every_built_in_agent_but_a_team_internal_one_is_on_the_default_roster() {
        let roster = roster_names_from(&[], None, None);
        let listings = inspect_agent_specs_from(None, None);
        for (name, _) in PRESETS {
            let listing = listings.iter().find(|l| l.name == *name).unwrap();
            assert!(listing.is_served(), "{name} is served");
            assert_eq!(
                roster.iter().any(|n| n == name),
                !listing.is_team_member_preset(),
                "{name}"
            );
        }
        for internal in [
            "analyst-swarm-data-coder",
            "analyst-swarm-benford-analyst",
            "analyst-swarm-reviewer",
            "crosscheck-solver-direct",
            "crosscheck-solver-plan",
            "crosscheck-solver-verify",
            "crosscheck-judge",
            "crosscheck-writer",
            "crosscheck-data-direct",
            "crosscheck-data-plan",
            "crosscheck-data-verify",
            "deep-research-web-researcher",
            "deep-research-writer",
            "deep-research-checker",
            "video-recorder",
            "motion-designer",
            "video-editor",
            "video-checker",
            "deck-writer",
            "deck-checker",
            "runway-modeler",
            "runway-checker",
            "coder",
            "tester",
        ] {
            assert!(!roster.iter().any(|n| n == internal), "{internal}");
        }
        for leader in [
            "analyst-swarm-coordinator",
            "crosscheck-lead",
            "crosscheck-data-lead",
            "deep-research-lead",
            "video-lead",
            "coding-lead",
        ] {
            assert!(roster.iter().any(|n| n == leader), "{leader}");
        }
    }

    /// A spec of yours joins the roster beside the presets, and shadows the
    /// preset it renames; a team-internal worker is served for its lead but
    /// never offered to the root.
    #[test]
    fn your_spec_joins_the_presets_on_the_roster() {
        let workspace = tempfile::tempdir().unwrap();
        let dir = workspace.path().join(WORKSPACE_AGENTS_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("boss.toml"), "[agent]\nname = \"boss\"\n").unwrap();
        // A spec of yours with a preset's name is yours.
        std::fs::write(dir.join("writer.toml"), "[agent]\nname = \"writer\"\n").unwrap();

        let roster = exposed_specs_from(Some(workspace.path()), None);
        assert_eq!(
            names(&roster),
            [
                "local-agent",
                "boss",
                "writer",
                "analyst-swarm-coordinator",
                "analyst-swarm-data-coder",
                "analyst-swarm-benford-analyst",
                "analyst-swarm-reviewer",
                "crosscheck-data-direct",
                "crosscheck-data-lead",
                "crosscheck-data-plan",
                "crosscheck-data-verify",
                "crosscheck-judge",
                "crosscheck-lead",
                "crosscheck-solver-direct",
                "crosscheck-solver-plan",
                "crosscheck-solver-verify",
                "crosscheck-writer",
                "deep-research-lead",
                "deep-research-web-researcher",
                "deep-research-writer",
                "deep-research-checker",
                "video-lead",
                "video-recorder",
                "motion-designer",
                "video-editor",
                "video-checker",
                "deck-lead",
                "deck-writer",
                "deck-checker",
                "runway-lead",
                "runway-modeler",
                "runway-checker",
                "code-reviewer",
                "coder",
                "coding-lead",
                "curator-lead",
                "data-analyst",
                "example-checker",
                "researcher",
                "reviewer",
                "scout",
                "spec-writer",
                "tester",
                "typesetter",
            ]
        );
        let listings = inspect_agent_specs_from(Some(workspace.path()), None);
        assert_eq!(roster_names_of(&[], &listings), names(&roster));
        assert_eq!(
            roster_names_from(&[], Some(workspace.path()), None),
            [
                "local-agent",
                "boss",
                "writer",
                "analyst-swarm-coordinator",
                "crosscheck-data-lead",
                "crosscheck-lead",
                "deep-research-lead",
                "video-lead",
                "deck-lead",
                "runway-lead",
                "code-reviewer",
                "coding-lead",
                "curator-lead",
                "data-analyst",
                "example-checker",
                "researcher",
                "reviewer",
                "scout",
                "spec-writer",
                "typesetter",
            ]
        );
    }

    /// The `/agent` picker's list (desktop and TUI): team leads and
    /// standalone agents, never a team's internal members (AGE-856).
    #[test]
    fn agent_picker_shows_only_entry_points() {
        let listings = inspect_agent_specs_from(None, None);
        let names = root_agent_names_of(&[], &listings);
        for entry in [
            "crosscheck-lead",
            "crosscheck-data-lead",
            "coding-lead",
            "researcher",
        ] {
            assert!(names.contains(&entry.to_string()), "{entry} in {names:?}");
        }
        for member in [
            "crosscheck-judge",
            "crosscheck-writer",
            "crosscheck-solver-direct",
            "coder",
            "tester",
        ] {
            assert!(
                !names.contains(&member.to_string()),
                "{member} in {names:?}"
            );
        }
    }

    /// Settings → Agents lists a preset team's lead, not its members; a spec
    /// of yours that names its callers is still listed.
    #[test]
    fn a_preset_team_member_is_not_listed_for_people() {
        let listings = inspect_agent_specs_from(None, None);
        let member = |name: &str| {
            listings
                .iter()
                .find(|listing| listing.name == name)
                .unwrap_or_else(|| panic!("{name} is listed"))
                .is_team_member_preset()
        };
        assert!(member("crosscheck-judge"));
        assert!(member("crosscheck-solver-direct"));
        assert!(!member("crosscheck-lead"));
        assert!(!member("researcher"));
        let workspace = tempfile::tempdir().unwrap();
        let dir = workspace.path().join(WORKSPACE_AGENTS_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("mine.toml"),
            "[agent]\nname = \"mine\"\n\n[swarm]\ncallers = [\"boss\"]\n",
        )
        .unwrap();
        let listings = inspect_agent_specs_from(Some(workspace.path()), None);
        let mine = listings.iter().find(|l| l.name == "mine").unwrap();
        assert!(!mine.is_team_member_preset());
    }

    /// A team-internal spec is never offered to the root, even
    /// when module settings name it; `local-agent` declared beside a
    /// preset is the default worker.
    #[test]
    fn a_team_internal_spec_is_not_offered_to_the_root() {
        let declared: Vec<String> = ["local-agent", "crosscheck-lead", "crosscheck-writer"]
            .map(str::to_string)
            .to_vec();
        assert_eq!(
            names(&load_roster_from(&declared, None, None).unwrap()),
            ["local-agent", "crosscheck-lead", "crosscheck-writer"],
            "the broker serves it, for its lead"
        );
        assert_eq!(
            load_roster_from(&declared, None, None).unwrap()[0],
            AgentSpec::named(crate::tools::LOCAL_AGENT_NAME)
        );
        assert_eq!(
            roster_names_from(&declared, None, None),
            ["local-agent", "crosscheck-lead"]
        );
    }

    #[test]
    fn a_declared_roster_is_exactly_what_it_names() {
        let declared = vec!["reviewer".to_string()];
        let roster = load_roster_from(&declared, None, None).unwrap();
        assert_eq!(names(&roster), ["reviewer"]);
        assert_eq!(roster_names_from(&declared, None, None), declared);
        assert!(load_roster_from(&["nope".to_string()], None, None).is_err());
    }

    /// Workspace specs join the roster, shadow what they rename, and stay
    /// out when they are not exposed or do not load.
    #[test]
    fn the_exposed_roster_follows_the_spec_directories() {
        let workspace = tempfile::tempdir().unwrap();
        let dir = workspace.path().join(WORKSPACE_AGENTS_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("analyst.toml"),
            "[agent]\nname = \"analyst\"\ndescription = \"mine\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("hidden.toml"),
            "[agent]\nname = \"hidden\"\n\n[swarm]\nexposed = false\n",
        )
        .unwrap();
        std::fs::write(dir.join("broken.toml"), "[agent]\nnme = \"broken\"\n").unwrap();
        std::fs::write(
            dir.join("local-agent.toml"),
            "[agent]\nname = \"local-agent\"\npreamble = \"Be brief.\"\n",
        )
        .unwrap();
        // A workspace spec that turns a preset off hides the preset too.
        std::fs::write(
            dir.join("researcher.toml"),
            "[agent]\nname = \"researcher\"\n\n[swarm]\nexposed = false\n",
        )
        .unwrap();

        let listings = inspect_agent_specs_from(Some(workspace.path()), None);
        let listing = |name: &str| {
            listings
                .iter()
                .find(|listing| listing.name == name && !listing.shadowed)
                .unwrap()
        };
        assert!(listing("analyst").is_served());
        assert!(!listing("hidden").is_served());
        let broken = listing("broken");
        assert!(!broken.is_served());
        assert!(
            broken.spec.as_ref().unwrap_err().contains("nme"),
            "the error names the bad field: {broken:?}"
        );
        let shadowed_preset = listings
            .iter()
            .find(|listing| listing.name == "researcher" && listing.shadowed)
            .unwrap();
        assert_eq!(shadowed_preset.source, SpecSource::Preset);
        assert!(shadowed_preset.spec.is_ok());
        assert!(!shadowed_preset.is_served());

        let roster = exposed_specs_from(Some(workspace.path()), None);
        assert_eq!(
            names(&roster),
            [
                "local-agent",
                "analyst",
                "analyst-swarm-coordinator",
                "analyst-swarm-data-coder",
                "analyst-swarm-benford-analyst",
                "analyst-swarm-reviewer",
                "crosscheck-data-direct",
                "crosscheck-data-lead",
                "crosscheck-data-plan",
                "crosscheck-data-verify",
                "crosscheck-judge",
                "crosscheck-lead",
                "crosscheck-solver-direct",
                "crosscheck-solver-plan",
                "crosscheck-solver-verify",
                "crosscheck-writer",
                "deep-research-lead",
                "deep-research-web-researcher",
                "deep-research-writer",
                "deep-research-checker",
                "video-lead",
                "video-recorder",
                "motion-designer",
                "video-editor",
                "video-checker",
                "deck-lead",
                "deck-writer",
                "deck-checker",
                "runway-lead",
                "runway-modeler",
                "runway-checker",
                "code-reviewer",
                "coder",
                "coding-lead",
                "curator-lead",
                "data-analyst",
                "example-checker",
                "reviewer",
                "scout",
                "spec-writer",
                "tester",
                "typesetter",
                "writer"
            ]
        );
        assert_eq!(roster[0].agent.preamble.as_deref(), Some("Be brief."));
    }

    /// AGE-719 (PL-U5b): `roster_workspace` is the one place that picks
    /// between a conversation's own working directory and the shared
    /// default — the broker and a conversation's own agent build must call
    /// it with the same two inputs to ever agree.
    #[test]
    fn roster_workspace_prefers_the_conversation_s_own_directory() {
        let default_ws = Path::new("/default");
        let conv_ws = Path::new("/conversation-own-dir");
        assert_eq!(
            roster_workspace(Some(default_ws), Some(conv_ws)),
            Some(conv_ws)
        );
        assert_eq!(roster_workspace(Some(default_ws), None), Some(default_ws));
        assert_eq!(roster_workspace(None, None), None);
    }

    #[test]
    fn roster_workspace_matches_is_permissive_before_a_broker_exists() {
        let a = Path::new("/a");
        let b = Path::new("/b");
        // No broker running yet: nothing to disagree with.
        assert!(roster_workspace_matches(Some(a), Some(b), false));
        assert!(roster_workspace_matches(Some(a), None, false));
        // A live broker built for a different workspace: disagreement.
        assert!(!roster_workspace_matches(Some(a), Some(b), true));
        assert!(!roster_workspace_matches(Some(a), None, true));
        assert!(!roster_workspace_matches(None, Some(b), true));
        // A live broker built for the same workspace: agreement.
        assert!(roster_workspace_matches(Some(a), Some(a), true));
        assert!(roster_workspace_matches(None, None, true));
    }

    /// AGE-719 (PL-U5b), test named by the issue: a conversation whose own
    /// working directory defines a spec the shared/default workspace does
    /// not lists it — because `roster_workspace` resolves to *its* own
    /// directory, the same directory `load_roster`/`roster_names` (what the
    /// broker itself scans from, PL-U5) then reads. Before AGE-719, the
    /// conversation-build path read the shared default directly and never
    /// consulted the conversation's own working directory at all, so a
    /// per-chat spec was invisible to `roster_names` even though a
    /// conversation whose *default* happened to equal its own directory
    /// would have found it — i.e., the two paths could read different
    /// workspaces for the same conversation.
    #[test]
    fn per_chat_workspace_specs_are_served() {
        let default_workspace = tempfile::tempdir().unwrap();
        let conversation_workspace = tempfile::tempdir().unwrap();
        let conv_agents_dir = conversation_workspace.path().join(WORKSPACE_AGENTS_DIR);
        std::fs::create_dir_all(&conv_agents_dir).unwrap();
        std::fs::write(
            conv_agents_dir.join("per-chat-agent.toml"),
            "[agent]\nname = \"per-chat-agent\"\n",
        )
        .unwrap();

        // The shared default workspace has no such spec.
        let default_names = roster_names_from(&[], Some(default_workspace.path()), None);
        assert!(
            !default_names.contains(&"per-chat-agent".to_string()),
            "the default workspace must not see the conversation's own spec: {default_names:?}"
        );

        // The conversation's own working directory does — resolved through
        // the one function both the broker and the conversation build call.
        let resolved = roster_workspace(
            Some(default_workspace.path()),
            Some(conversation_workspace.path()),
        );
        assert_eq!(resolved, Some(conversation_workspace.path()));
        let conversation_names = roster_names_from(&[], resolved, None);
        assert!(
            conversation_names.contains(&"per-chat-agent".to_string()),
            "the conversation's own workspace must serve its own spec: {conversation_names:?}"
        );

        // `invoke_agent` reaches it: `load_roster` (what a real task
        // dispatch loads the spec from) resolves the same spec by name.
        let loaded = load_roster_from(&["per-chat-agent".to_string()], resolved, None).unwrap();
        assert_eq!(names(&loaded), ["per-chat-agent"]);
    }

    /// AGE-719 (PL-U5b), test named by the issue: two conversations with
    /// different workspaces each see exactly their own workspace's roster —
    /// no cross-conversation leakage — and `roster_workspace_matches` is the
    /// gate that keeps a conversation from listing a name a live broker,
    /// built for some *other* workspace, does not actually serve.
    #[test]
    fn roster_and_list_agree() {
        let workspace_a = tempfile::tempdir().unwrap();
        let workspace_b = tempfile::tempdir().unwrap();
        for (dir, agent_name) in [
            (workspace_a.path(), "alpha-agent"),
            (workspace_b.path(), "beta-agent"),
        ] {
            let agents_dir = dir.join(WORKSPACE_AGENTS_DIR);
            std::fs::create_dir_all(&agents_dir).unwrap();
            std::fs::write(
                agents_dir.join(format!("{agent_name}.toml")),
                format!("[agent]\nname = \"{agent_name}\"\n"),
            )
            .unwrap();
        }

        let names_a = roster_names_from(&[], Some(workspace_a.path()), None);
        let names_b = roster_names_from(&[], Some(workspace_b.path()), None);
        assert!(names_a.contains(&"alpha-agent".to_string()));
        assert!(!names_a.contains(&"beta-agent".to_string()));
        assert!(names_b.contains(&"beta-agent".to_string()));
        assert!(!names_b.contains(&"alpha-agent".to_string()));

        // Conversation A's own list_agents agrees with a broker actually
        // built for workspace A ...
        assert!(roster_workspace_matches(
            Some(workspace_a.path()),
            Some(workspace_a.path()),
            true,
        ));
        // ... but must refuse to agree — fail loudly, not silently list an
        // unreachable agent — against a broker built for workspace B while
        // conversation A is the one being served.
        assert!(!roster_workspace_matches(
            Some(workspace_a.path()),
            Some(workspace_b.path()),
            true,
        ));
    }

    /// ADR-0023 § 2: `root` is the broker's root's name. No spec may take
    /// it — not by its `agent.name`, not by its file name — and a spec that
    /// tries fails alone: the others beside it still load.
    #[test]
    fn root_name_cannot_be_taken() {
        let errors = AgentSpec::named("root").validate(None).unwrap_err().0;
        assert_eq!(errors, [SpecError::ReservedName("root".to_string())]);

        let workspace = tempfile::tempdir().unwrap();
        let dir = workspace.path().join(WORKSPACE_AGENTS_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("root.toml"), "[agent]\nname = \"root\"\n").unwrap();
        std::fs::write(dir.join("helper.toml"), "[agent]\nname = \"helper\"\n").unwrap();

        let error = load_agent_spec_from("root", Some(workspace.path()), None).unwrap_err();
        assert!(format!("{error:#}").contains("reserved"), "{error:#}");
        assert_eq!(
            load_agent_spec_from("helper", Some(workspace.path()), None)
                .unwrap()
                .spec
                .agent
                .name,
            "helper"
        );

        let listings = inspect_agent_specs_from(Some(workspace.path()), None);
        let of = |name: &str| listings.iter().find(|l| l.name == name).unwrap();
        assert!(
            of("root")
                .spec
                .as_ref()
                .is_err_and(|e| e.contains("reserved")),
            "{:?}",
            of("root").spec
        );
        assert!(of("helper").spec.is_ok(), "the invalid spec fails alone");
    }

    /// AGE-910: `swarm.rounds` counts a callee the spec delegates to, at
    /// least once.
    #[test]
    fn rounds_name_an_agent_it_delegates_to_and_a_positive_cap() {
        let spec = |rounds: &str| {
            toml::from_str::<AgentSpec>(&format!(
                "[agent]\nname = \"lead\"\n[swarm]\ndelegates_to = [\"r\"]\n\
                 [swarm.rounds]\n{rounds}\n"
            ))
            .unwrap()
        };
        assert!(spec("agent = \"r\"\nmax = 3").validate(None).is_ok());
        assert!(
            spec("agent = \"r\"\nmax = 3\nnotes = \"research-notes\"")
                .validate(None)
                .is_ok()
        );
        for bad in [
            "agent = \"x\"\nmax = 3",
            "agent = \"r\"\nmax = 0",
            "agent = \"r\"\nmax = 3\nnotes = \"../out\"",
            "agent = \"r\"\nmax = 3\nnotes = \"/tmp/notes\"",
            "agent = \"r\"\nmax = 3\nnotes = \"\"",
        ] {
            let errors = spec(bad).validate(None).unwrap_err().0;
            assert!(
                errors.iter().all(|e| matches!(e, SpecError::BadRounds(_))),
                "{errors:?}"
            );
        }
        assert!(
            toml::from_str::<AgentSpec>("[agent]\nname = \"l\"\n[swarm.rounds]\nagent = \"r\"\n")
                .is_err(),
            "max is required"
        );
    }

    /// ADR-0112: a team names its folder in its lead's spec, one plain
    /// folder name; it round-trips, and a spec without one has none.
    #[test]
    fn a_team_folder_is_one_plain_folder_name() {
        let spec = |folder: &str| {
            toml::from_str::<AgentSpec>(&format!(
                "[agent]\nname = \"lead\"\n[swarm]\nteam_folder = \"{folder}\"\n"
            ))
            .unwrap()
        };
        let video = spec("video");
        assert!(video.validate(None).is_ok());
        assert_eq!(video.swarm.team_folder.as_deref(), Some("video"));
        let back: AgentSpec =
            serde_json::from_value(serde_json::to_value(&video).unwrap()).unwrap();
        assert_eq!(back.swarm.team_folder.as_deref(), Some("video"));
        for bad in ["", "a/b", "../out", ".hidden", "a b", "/tmp"] {
            let errors = spec(bad).validate(None).unwrap_err().0;
            assert!(
                errors
                    .iter()
                    .all(|e| matches!(e, SpecError::BadTeamFolder(_))),
                "{bad}: {errors:?}"
            );
        }
        let none = toml::from_str::<AgentSpec>("[agent]\nname = \"l\"\n").unwrap();
        assert_eq!(none.swarm.team_folder, None);
        assert!(
            !serde_json::to_string(&none)
                .unwrap()
                .contains("team_folder")
        );
    }

    /// AGE-853: `swarm.best_of` needs two solvers, and every name it uses
    /// must be one the agent may delegate to.
    #[test]
    fn best_of_names_only_agents_it_delegates_to() {
        let spec: AgentSpec = toml::from_str(
            "[agent]\nname = \"lead\"\n\n[swarm]\ndelegates_to = [\"a\", \"b\"]\n\n\
             [swarm.best_of]\nsolvers = [\"a\", \"c\"]\njudge = \"j\"\n",
        )
        .expect("parses");
        let errors = spec
            .validate(None)
            .expect_err("c and j are not delegates")
            .0;
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors.iter().all(|e| matches!(e, SpecError::BadBestOf(_))));
    }
}
