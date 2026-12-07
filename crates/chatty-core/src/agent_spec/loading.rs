use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::*;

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

pub(super) fn spec_dirs(workspace: Option<&Path>, data_dir: Option<&Path>) -> Vec<(PathBuf, bool)> {
    let mut dirs = Vec::new();
    if let Some(root) = workspace {
        dirs.push((root.join(WORKSPACE_AGENTS_DIR), true));
    }
    if let Some(root) = data_dir {
        dirs.push((root.join("chatty").join("agents"), false));
    }
    dirs
}

pub(super) fn source_for(path: PathBuf, in_workspace: bool) -> SpecSource {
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

pub(super) fn parse_named(name: &str, text: &str) -> Result<AgentSpec> {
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
pub(super) fn default_roster(listings: &[SpecListing]) -> Vec<&SpecListing> {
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
