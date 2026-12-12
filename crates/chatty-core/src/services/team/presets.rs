use super::*;

/// A team compiled into the binary: its `team.json`, the `SKILL.md` beside
/// it when it has one, and the handoff schemas its `handoffs` names, by the
/// same relative path the file uses.
#[derive(Clone, Copy, Debug)]
pub struct TeamPreset {
    pub id: &'static str,
    pub team_json: &'static str,
    pub skill: Option<&'static str>,
    /// `(path relative to the team directory, schema JSON)`.
    pub schemas: &'static [(&'static str, &'static str)],
}

/// The presets compiled into the binary.
///
/// Every preset team is experimental (PL-S8): none is a documented default
/// until a benchmark shows it beats a single agent. Their specs name no
/// models on purpose, so they come from the roster's default, `--model`, or a
/// spec of your own that shadows one. A preset without a `SKILL.md` has its
/// playbook in the leader's preamble, so `/agent <leader>` runs it the same
/// as `--team <id>`.
pub const PRESETS: &[TeamPreset] = &[
    TeamPreset {
        id: "deep-research",
        team_json: include_str!("../../../teams/deep-research/team.json"),
        skill: None,
        schemas: &[
            (
                "schemas/note.json",
                include_str!("../../../teams/deep-research/schemas/note.json"),
            ),
            (
                "schemas/check.json",
                include_str!("../../../teams/deep-research/schemas/check.json"),
            ),
        ],
    },
    TeamPreset {
        id: "video",
        team_json: include_str!("../../../teams/video/team.json"),
        skill: None,
        schemas: &[
            (
                "schemas/recording.json",
                include_str!("../../../teams/video/schemas/recording.json"),
            ),
            (
                "schemas/check.json",
                include_str!("../../../teams/video/schemas/check.json"),
            ),
        ],
    },
    TeamPreset {
        id: "deck",
        team_json: include_str!("../../../teams/deck/team.json"),
        skill: None,
        schemas: &[(
            "schemas/check.json",
            include_str!("../../../teams/deck/schemas/check.json"),
        )],
    },
    TeamPreset {
        id: "runway",
        team_json: include_str!("../../../teams/runway/team.json"),
        skill: None,
        schemas: &[(
            "schemas/check.json",
            include_str!("../../../teams/runway/schemas/check.json"),
        )],
    },
    TeamPreset {
        id: "analyst-swarm",
        team_json: include_str!("../../../teams/analyst-swarm/team.json"),
        skill: None,
        schemas: &[],
    },
    TeamPreset {
        id: "crosscheck",
        team_json: include_str!("../../../teams/crosscheck/team.json"),
        skill: None,
        schemas: &[(
            "schemas/judge.json",
            include_str!("../../../teams/crosscheck/schemas/judge.json"),
        )],
    },
    TeamPreset {
        id: "crosscheck-data",
        team_json: include_str!("../../../teams/crosscheck-data/team.json"),
        skill: None,
        schemas: &[(
            "schemas/judge.json",
            include_str!("../../../teams/crosscheck-data/schemas/judge.json"),
        )],
    },
];

/// Where an experimental preset's results are summarised for users (AGE-696).
/// Two of the four experimental presets are Crosscheck variants; the
/// `analyst-swarm` eval preset (AGE-668) and `deep-research` (AGE-910) have
/// no results page of their own yet.
pub const EXPERIMENTAL_NOTES: &str = "https://boersmamarcel.github.io/chatty2/user/crosscheck.html";

/// The presets shown wherever teams are listed. An `experimental` one is
/// left out: it runs only when asked for by its exact id (AGE-696).
pub fn listed_presets() -> impl Iterator<Item = &'static TeamPreset> {
    PRESETS
        .iter()
        .filter(|preset| !TeamFile::parse(preset.team_json).is_ok_and(|file| file.experimental))
}

/// `the presets are a (A), b` for a team list in an error or help line.
pub(super) fn preset_list<'a>(presets: impl Iterator<Item = &'a TeamPreset>) -> String {
    let names: Vec<String> = presets
        .map(|preset| {
            match TeamFile::parse(preset.team_json)
                .ok()
                .and_then(|file| file.name)
            {
                Some(name) => format!("{} ({name})", preset.id),
                None => preset.id.to_string(),
            }
        })
        .collect();
    if names.is_empty() {
        "no preset is listed".to_string()
    } else {
        format!("the presets are {}", names.join(", "))
    }
}
