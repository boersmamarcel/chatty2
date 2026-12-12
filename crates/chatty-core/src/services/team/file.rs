use super::*;

/// The relative directory a team of that id lives in under a workspace.
pub const WORKSPACE_TEAMS_DIR: &str = ".chatty/teams";

/// `team.json` as written: a thin file of agent spec names (AGE-614).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TeamFile {
    /// What the team is called where people pick it ("Crosscheck"); the
    /// directory name is its id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Not yet shown where teams are listed (AGE-696): it runs only when
    /// asked for by its exact id, and says so when it starts.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub experimental: bool,
    /// The spec the leader runs as.
    pub leader: String,
    /// The roster, by spec name; it replaces `module_settings.virtual_agents`
    /// for the run.
    #[serde(default)]
    pub agents: Vec<String>,
    /// The team's verification command (`module_settings.team.verification`,
    /// AGE-406) for the run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<String>,
    /// Whether each of the team's workers gets a `git worktree` of its own
    /// (ADR-0012) rather than the conversation's workspace (AGE-822). Off
    /// by default: an analysis team reads and writes where the user's files
    /// are. A coding team, whose workers edit the same files in parallel and
    /// hand back branches to merge, turns it on.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub isolate: bool,
    /// The skill the leader is told to read and follow on its first turn.
    /// Served by `read_skill` from the `SKILL.md` beside this file when
    /// there is one, else from the usual skill directories.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill: Option<String>,
    /// The leader's turn budget for the run, ahead of the leader spec's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_agent_turns: Option<u32>,
    /// Role → the JSON Schema its handoff must match, as a path relative to
    /// the team directory (TD-2, AGE-693). Absent is today's behaviour: a
    /// worker's answer is free text.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub handoffs: BTreeMap<String, String>,
    /// The roster role whose verdict passes the team's work, and the
    /// verdicts that do (AGE-1137). TD-1's scorecard tags a run
    /// `verification_passed_wrong` when it passed work the runner's check
    /// failed. Absent: see [`Team::verifiers`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifier: Option<TeamVerifier>,
    /// The workspace file the team writes its report to, relative to the
    /// workspace (AGE-910). When the run ends the host finishes it
    /// ([`team_report`](crate::services::team_report)): a citation check,
    /// the run's cost, and the leader's last answer as a partial report
    /// when the team wrote none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<String>,
}

/// `team.json`'s `verifier`: `{ "role": "<roster role>", "verdicts": [...] }`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TeamVerifier {
    /// A roster role, by spec name.
    pub role: String,
    /// What the first line of its answer opens with when it passes the
    /// work; [`DEFAULT_VERDICTS`] when absent.
    #[serde(default = "default_verdicts")]
    pub verdicts: Vec<String>,
}

/// A verifier's passing verdicts when its team names none: a reviewer's
/// `APPROVE`, and the `PASS` of a verification run.
pub const DEFAULT_VERDICTS: &[&str] = &["APPROVE", "PASS"];

pub(super) fn default_verdicts() -> Vec<String> {
    DEFAULT_VERDICTS.iter().map(|v| v.to_string()).collect()
}

impl TeamFile {
    /// Parse `team.json`. The pre-spec shape — a `leader` object, agent
    /// objects in `agents` — is refused with where its fields went, not read
    /// (no backward compatibility, PL-D2).
    pub fn parse(text: &str) -> Result<Self> {
        let value: serde_json::Value = serde_json::from_str(text)?;
        if value
            .get("leader")
            .is_some_and(serde_json::Value::is_object)
        {
            bail!(
                "`leader` is an object (the old team.json shape): name the leader's agent \
                 spec instead, written in .chatty/agents/<name>.toml"
            );
        }
        if value
            .get("agents")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|agents| agents.iter().any(serde_json::Value::is_object))
        {
            bail!(
                "`agents` lists an agent object (the old team.json shape): list agent spec \
                 names instead, each written in .chatty/agents/<name>.toml"
            );
        }
        Ok(serde_json::from_value(value)?)
    }
}

/// Where a team was found.
#[derive(Clone, Debug, PartialEq)]
pub enum TeamSource {
    /// A `team.json` on disk, in this directory.
    Dir(PathBuf),
    /// One of [`PRESETS`].
    Preset,
}

/// A skill served from a team directory rather than a skills directory:
/// `read_skill <name>` returns `content` ahead of any file lookup.
#[derive(Clone, Debug, PartialEq)]
pub struct TeamSkill {
    pub name: String,
    pub content: String,
}

/// A loaded team: the file, where it came from, the skill beside it, and
/// the specs its names resolve to.
#[derive(Clone, Debug, PartialEq)]
pub struct Team {
    pub id: String,
    pub source: TeamSource,
    pub file: TeamFile,
    /// The `SKILL.md` beside `team.json`, when there is one.
    pub skill_content: Option<String>,
    /// `file.leader`, resolved.
    pub leader: AgentSpec,
    /// `file.agents`, resolved, in order.
    pub agents: Vec<AgentSpec>,
    /// `file.handoffs`, read and compiled: role → its contract.
    pub handoffs: BTreeMap<String, HandoffContract>,
}
