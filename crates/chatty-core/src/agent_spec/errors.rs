use crate::factories::agent_factory::{PROFILE_UNION_SEPARATOR, tool_profile, tool_profile_names};
use crate::settings::models::execution_settings::VALID_TOOL_GROUPS;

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
    /// `budget.max_spawns` is zero: the agent could start nobody.
    BadMaxSpawns,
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
            Self::BadMaxSpawns => write!(
                f,
                "budget.max_spawns must be at least 1; leave it out for the host's limit"
            ),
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
pub(super) fn is_reserved_name(name: &str) -> bool {
    name == chatty_fabric::ROOT_NAME
}

pub(super) fn is_valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    name.len() <= 64
        && (first.is_ascii_lowercase() || first.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}
