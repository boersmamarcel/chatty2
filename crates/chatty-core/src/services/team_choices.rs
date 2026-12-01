//! The teams a person can pick from the desktop composer's Team chip
//! (AGE-2359): the compiled presets, `experimental` ones included, then the
//! teams installed from the marketplace.
//!
//! Picking a team runs its leader, the way `/agent <leader> <prompt>` does.
//! The list is pure data so the picker and its tests share one source.

use std::path::Path;

use crate::agent_spec::load_agent_spec_from;
use crate::services::team::{PRESETS, TeamFile};
use crate::team_install::installed_teams;

/// One row of the Team chip's list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TeamChoice {
    /// The team's id for a preset (`video`), its leader's name for an
    /// installed team.
    pub id: String,
    /// What people see: "Video", "Deep research".
    pub name: String,
    /// One line on what the team does.
    pub description: String,
    /// The agent spec a message is sent to.
    pub leader: String,
    /// The other agents that work for the leader, by spec name.
    pub members: Vec<String>,
    /// Said as a pill: the team has not been benchmarked against one agent.
    pub experimental: bool,
    /// A prompt to try, shown as the box's hint once the team is picked.
    pub example_prompt: Option<String>,
}

impl TeamChoice {
    /// Every agent that works in the team, leader first.
    pub fn agent_count(&self) -> usize {
        1 + self.members.len()
    }

    /// The agents of this team a declared roster does not name yet, and that
    /// load as a spec: what has to be added for the leader and its members to
    /// be reachable. A roster that declares nothing serves every exposed spec
    /// already, so it needs nothing (`declared` empty gives none).
    pub fn missing_from_roster(
        &self,
        declared: &[String],
        workspace: Option<&Path>,
        data_dir: Option<&Path>,
    ) -> Vec<String> {
        if declared.is_empty() {
            return Vec::new();
        }
        std::iter::once(&self.leader)
            .chain(self.members.iter())
            .filter(|name| !declared.contains(name))
            .filter(|name| load_agent_spec_from(name, workspace, data_dir).is_ok())
            .cloned()
            .collect()
    }

    /// The text a message to this team is sent as: the `/agent` command the
    /// desktop already runs.
    pub fn command_for(&self, prompt: &str) -> String {
        format!("/agent {} {}", self.leader, prompt.trim())
    }
}

/// What a preset does, and a prompt to try. A preset not named here gets its
/// leader's own description and no example.
fn preset_text(id: &str) -> Option<(&'static str, &'static str)> {
    Some(match id {
        "video" => (
            "Turns a script into a checked product video",
            "Turn the script in script.md into a 60 second product video",
        ),
        "deep-research" => (
            "Researches a question across sources and writes a cited, checked report",
            "Research how teams price AI agents and write a cited report",
        ),
        "deck" => (
            "Builds a short, checked slide deck from a brief and its numbers",
            "Build a 10 slide deck from brief.md and numbers.json",
        ),
        "runway" => (
            "Works out how long the money lasts, with every number checked",
            "How many months of runway do we have, from the ledger in this folder?",
        ),
        "crosscheck" => (
            "Several independent attempts, then a judge picks the strongest",
            "Solve the task in task.md and let the judge pick the best answer",
        ),
        "crosscheck-data" => (
            "Independent data analyses, then a judge picks the strongest",
            "Answer the question in question.md from the data in this folder",
        ),
        "analyst-swarm" => (
            "Cleans a ledger's numbers and audits them with Benford's law",
            "Clean ledger.csv and audit it",
        ),
        _ => return None,
    })
}

/// "deep-research" -> "Deep research".
fn title(id: &str) -> String {
    let spaced = id.replace(['-', '_'], " ");
    let mut chars = spaced.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn leader_description(leader: &str, workspace: Option<&Path>, data_dir: Option<&Path>) -> String {
    load_agent_spec_from(leader, workspace, data_dir)
        .ok()
        .and_then(|loaded| loaded.spec.agent.description)
        .unwrap_or_default()
}

/// The presets, then the installed teams, each once. A preset's leader that
/// an installed team shares is listed only as the preset.
pub fn team_choices(workspace: Option<&Path>, data_dir: Option<&Path>) -> Vec<TeamChoice> {
    let mut choices: Vec<TeamChoice> = PRESETS
        .iter()
        .filter_map(|preset| {
            let file = TeamFile::parse(preset.team_json).ok()?;
            let text = preset_text(preset.id);
            Some(TeamChoice {
                id: preset.id.to_string(),
                name: file.name.clone().unwrap_or_else(|| title(preset.id)),
                description: match text {
                    Some((description, _)) => description.to_string(),
                    None => leader_description(&file.leader, workspace, data_dir),
                },
                leader: file.leader,
                members: file.agents,
                experimental: file.experimental,
                example_prompt: text.map(|(_, example)| example.to_string()),
            })
        })
        .collect();
    if let Some(data_dir) = data_dir {
        for record in installed_teams(data_dir) {
            if choices.iter().any(|choice| choice.leader == record.leader) {
                continue;
            }
            let members = record
                .specs
                .iter()
                .map(|spec| spec.trim_end_matches(".toml").to_string())
                .filter(|spec| *spec != record.leader)
                .collect();
            choices.push(TeamChoice {
                id: record.leader.clone(),
                name: title(record.leader.trim_end_matches("-lead")),
                description: leader_description(&record.leader, workspace, Some(data_dir)),
                leader: record.leader,
                members,
                experimental: false,
                example_prompt: None,
            });
        }
    }
    choices
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_video_team_is_listed_with_its_leader_and_members() {
        let choices = team_choices(None, None);
        let video = choices
            .iter()
            .find(|choice| choice.id == "video")
            .expect("the video preset is offered, though experimental");
        assert_eq!(video.name, "Video");
        assert_eq!(video.leader, "video-lead");
        assert!(video.experimental);
        assert!(video.members.contains(&"video-checker".to_string()));
        assert_eq!(video.agent_count(), 1 + video.members.len());
        assert!(video.example_prompt.is_some());
    }

    #[test]
    fn every_preset_is_listed_once_with_a_description() {
        let choices = team_choices(None, None);
        assert_eq!(choices.len(), PRESETS.len());
        for choice in &choices {
            assert!(
                !choice.description.is_empty(),
                "{} has no description",
                choice.id
            );
        }
    }

    #[test]
    fn a_message_to_a_team_is_the_agent_command_for_its_leader() {
        let choices = team_choices(None, None);
        let deck = choices.iter().find(|c| c.id == "deck").unwrap();
        assert_eq!(deck.command_for("  make it  "), "/agent deck-lead make it");
    }

    #[test]
    fn an_installed_team_is_listed_after_the_presets() {
        let data = tempfile::tempdir().unwrap();
        let records = data
            .path()
            .join("chatty")
            .join(crate::team_install::TEAMS_RECORD_DIR);
        std::fs::create_dir_all(&records).unwrap();
        std::fs::write(
            records.join("legal-lead.json"),
            r#"{"leader":"legal-lead","version":"1.0.0","author":"acme","registry_url":"https://x","specs":["legal-lead.toml","legal-reader.toml"],"plugins":[],"installed_plugins":[]}"#,
        )
        .unwrap();
        let choices = team_choices(None, Some(data.path()));
        let legal = choices.last().unwrap();
        assert_eq!(legal.leader, "legal-lead");
        assert_eq!(legal.name, "Legal");
        assert_eq!(legal.members, vec!["legal-reader".to_string()]);
        assert_eq!(choices.len(), PRESETS.len() + 1);
    }

    #[test]
    fn a_declared_roster_is_missing_the_teams_agents() {
        let choices = team_choices(None, None);
        let video = choices.iter().find(|c| c.id == "video").unwrap();
        // Nothing declared: the default roster serves every exposed spec.
        assert!(video.missing_from_roster(&[], None, None).is_empty());
        // A roster naming other agents lacks all five.
        let declared = vec!["coding-lead".to_string(), "video-recorder".to_string()];
        let missing = video.missing_from_roster(&declared, None, None);
        assert_eq!(missing.first().map(String::as_str), Some("video-lead"));
        assert!(!missing.contains(&"video-recorder".to_string()));
        assert_eq!(missing.len(), video.agent_count() - 1);
        // A roster that names them all lacks none.
        let all: Vec<String> = std::iter::once(video.leader.clone())
            .chain(video.members.clone())
            .collect();
        assert!(video.missing_from_roster(&all, None, None).is_empty());
    }

    #[test]
    fn title_capitalises_and_spaces() {
        assert_eq!(title("deep-research"), "Deep research");
        assert_eq!(title(""), "");
    }
}
