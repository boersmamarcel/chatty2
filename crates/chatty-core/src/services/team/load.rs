use super::*;

/// The verification command declared by whichever team — a preset compiled
/// into the binary, or a `<workspace>/.chatty/teams/<id>/team.json` — has
/// `name` as its leader or on its roster (AGE-763): `/agent <name>` runs
/// with that team's own tests, exactly as `--team <id>` does, rather than
/// module settings' own `team.verification`. A workspace team beats a
/// preset of the same id, as [`load_team`] shadows it; reads only the team
/// file, never the specs it names, so a spec that does not load never
/// blocks this lookup. `None` when no team claims `name`, or the team that
/// does declares no verification command.
pub fn verification_for_member(name: &str, workspace: Option<&Path>) -> Option<String> {
    team_file_for_member(name, workspace).and_then(|file| file.verification)
}

/// Whether the team that claims `name` — found as
/// [`verification_for_member`] finds it — isolates its workers in
/// worktrees (AGE-822). `None` when no team claims `name`.
pub fn isolate_for_member(name: &str, workspace: Option<&Path>) -> Option<bool> {
    team_file_for_member(name, workspace).map(|file| file.isolate)
}

/// The `team.json` of the team that has `name` as its leader or on its
/// roster: a workspace team first, then a preset.
fn team_file_for_member(name: &str, workspace: Option<&Path>) -> Option<TeamFile> {
    if let Some(root) = workspace {
        let dir = root.join(WORKSPACE_TEAMS_DIR);
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(path.join("team.json")) else {
                    continue;
                };
                let Ok(file) = TeamFile::parse(&text) else {
                    continue;
                };
                if file.leader == name || file.agents.iter().any(|agent| agent == name) {
                    return Some(file);
                }
            }
        }
    }
    PRESETS
        .iter()
        .map(|preset| TeamFile::parse(preset.team_json).expect("a preset team.json parses"))
        .find(|file| file.leader == name || file.agents.iter().any(|agent| agent == name))
}

/// Load the team `id` from the workspace, the data directory, or the
/// presets, in that order, and the specs it names from the same places.
///
/// `workspace` is the run's workspace root and `data_dir` the platform data
/// directory (`dirs::data_dir()`), each `None` when unknown.
pub fn load_team(id: &str, workspace: Option<&Path>, data_dir: Option<&Path>) -> Result<Team> {
    if id.is_empty() || id == "." || id == ".." || id.contains(['/', '\\']) {
        bail!("'{id}' is not a team id (a directory name under teams/)");
    }
    let candidates = [
        workspace.map(|root| root.join(WORKSPACE_TEAMS_DIR).join(id)),
        data_dir.map(|root| root.join("chatty").join("teams").join(id)),
    ];
    let mut found = None;
    for dir in candidates.iter().flatten() {
        let json = dir.join("team.json");
        if !json.is_file() {
            continue;
        }
        let text = std::fs::read_to_string(&json)
            .with_context(|| format!("failed to read {}", json.display()))?;
        let file = TeamFile::parse(&text)
            .with_context(|| format!("{} is not a team file", json.display()))?;
        let skill_content = std::fs::read_to_string(dir.join("SKILL.md"))
            .ok()
            .filter(|s| !s.trim().is_empty());
        found = Some((TeamSource::Dir(dir.clone()), file, skill_content));
        break;
    }
    if found.is_none()
        && let Some(preset) = PRESETS.iter().find(|preset| preset.id == id)
    {
        let file = TeamFile::parse(preset.team_json).expect("a preset team.json parses");
        found = Some((TeamSource::Preset, file, preset.skill.map(str::to_string)));
    }
    let Some((source, file, skill_content)) = found else {
        bail!(
            "no team '{id}': looked in {}, and {}",
            candidates
                .iter()
                .flatten()
                .map(|d| d.display().to_string())
                .collect::<Vec<_>>()
                .join(", "),
            preset_list(listed_presets())
        );
    };
    let spec = |name: &str| {
        load_agent_spec_from(name, workspace, data_dir)
            .map(|loaded| loaded.spec)
            .with_context(|| format!("team '{id}' names agent spec '{name}'"))
    };
    let today = chrono::Local::now().date_naive();
    let mut leader = spec(&file.leader)?;
    fill_today(&mut leader, today);
    fill_film_engine(&mut leader, data_dir);
    let agents = file
        .agents
        .iter()
        .map(|name| {
            let mut member = spec(name)?;
            fill_today(&mut member, today);
            fill_film_engine(&mut member, data_dir);
            Ok(member)
        })
        .collect::<Result<Vec<_>>>()?;
    let handoffs = load_handoffs(id, &file, &source)
        .with_context(|| format!("team '{id}' names a handoff schema that does not load"))?;
    if let Some(verifier) = &file.verifier {
        if !file.agents.contains(&verifier.role) {
            bail!(
                "team '{id}': `verifier` names '{}', which is not in `agents`",
                verifier.role
            );
        }
        if verifier.verdicts.is_empty() || verifier.verdicts.iter().any(|v| v.trim().is_empty()) {
            bail!("team '{id}': `verifier` has no verdict, or an empty one");
        }
    }
    if let Some(report) = &file.report {
        let path = Path::new(report);
        if report.trim().is_empty()
            || path.is_absolute()
            || path
                .components()
                .any(|part| !matches!(part, std::path::Component::Normal(_)))
        {
            bail!(
                "team '{id}': `report` must be a path inside the workspace, such as \
                 research-report.md, not '{report}'"
            );
        }
    }
    Ok(Team {
        id: id.to_string(),
        source,
        file,
        skill_content,
        leader,
        agents,
        handoffs,
    })
}
