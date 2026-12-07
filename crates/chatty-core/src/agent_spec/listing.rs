use std::path::Path;

use anyhow::Context;

use super::*;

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
