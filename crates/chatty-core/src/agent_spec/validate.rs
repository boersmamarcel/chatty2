use std::collections::HashSet;
use std::time::Duration;

use crate::factories::agent_factory::tool_profile;
use crate::services::turn_budget::parse_duration;
use crate::settings::models::execution_settings::{TOOL_GROUPS, canonical_tool_group};
use crate::settings::models::models_store::{ModelConfig, resolve_model_query};
use anyhow::Result;

use super::*;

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
        if self.budget.max_spawns == Some(0) {
            errors.push(SpecError::BadMaxSpawns);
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
