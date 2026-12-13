use super::*;
use crate::agent_spec::WORKSPACE_AGENTS_DIR;

fn write_team(dir: &Path, id: &str, json: &str, skill: Option<&str>) -> PathBuf {
    let team_dir = dir.join(id);
    std::fs::create_dir_all(&team_dir).unwrap();
    std::fs::write(team_dir.join("team.json"), json).unwrap();
    if let Some(skill) = skill {
        std::fs::write(team_dir.join("SKILL.md"), skill).unwrap();
    }
    team_dir
}

const CROSSCHECK_ROSTER: [&str; 5] = [
    "crosscheck-solver-direct",
    "crosscheck-solver-plan",
    "crosscheck-solver-verify",
    "crosscheck-judge",
    "crosscheck-writer",
];

fn write_spec(root: &Path, name: &str, body: &str) {
    let dir = root.join(WORKSPACE_AGENTS_DIR);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(format!("{name}.toml")),
        format!("[agent]\nname = \"{name}\"\n{body}"),
    )
    .unwrap();
}

/// AGE-752: every preset team loads; its leader delegates to exactly its
/// roster, may be called by name (`/agent <leader>`), says it is
/// experimental (PL-S8), and its workers are workers, not sub-leaders.
#[test]
fn every_preset_team_loads_and_its_leader_delegates_to_its_roster() {
    for preset in PRESETS {
        let id = preset.id;
        let team = load_team(id, None, None).expect("the preset loads");
        assert_eq!(team.source, TeamSource::Preset);
        assert_eq!(
            team.leader.swarm.delegates_to, team.file.agents,
            "{id}: the leader calls its roster and nobody else"
        );
        assert!(team.leader.swarm.exposed, "{id}: /agent reaches the leader");
        assert!(
            team.leader
                .agent
                .description
                .as_deref()
                .is_some_and(|d| d.starts_with("Experimental team lead")),
            "{id}: {:?}",
            team.leader.agent.description
        );
        for spec in &team.agents {
            assert!(spec.swarm.exposed, "{id}: {} is callable", spec.agent.name);
            assert!(
                spec.swarm.delegates_to.is_empty(),
                "{id}: {} is a worker, not a sub-leader",
                spec.agent.name
            );
        }
    }
    let crosscheck = load_team("crosscheck", None, None).unwrap();
    assert_eq!(crosscheck.file.leader, "crosscheck-lead");
    assert_eq!(crosscheck.file.agents, CROSSCHECK_ROSTER);
    assert!(crosscheck.skill().is_none(), "the playbook is the preamble");
    let data = load_team("crosscheck-data", None, None).unwrap();
    assert_eq!(data.file.leader, "crosscheck-data-lead");
    assert_eq!(
        data.file.agents,
        [
            "crosscheck-data-direct",
            "crosscheck-data-plan",
            "crosscheck-data-verify",
            "crosscheck-judge",
            "crosscheck-writer"
        ]
    );
    assert!(data.skill().is_none(), "the playbook is the preamble");
}

/// Selecting a team (`--team <id>`) puts exactly its specs on the run's
/// roster, and its leader, the root, reaches every one of them. The
/// leader is on the default roster too; its internal members are not.
#[test]
fn selecting_a_team_adds_its_presets() {
    let default_roster = crate::agent_spec::roster_names_from(&[], None, None);
    for preset in PRESETS {
        let id = preset.id;
        let team = load_team(id, None, None).expect("the preset loads");
        for name in team.file.agents.iter().chain([&team.file.leader]) {
            let internal = name != &team.file.leader
                && load_team(id, None, None)
                    .unwrap()
                    .agents
                    .iter()
                    .any(|spec| &spec.agent.name == name && spec.swarm.callers.is_some());
            assert_eq!(
                default_roster.contains(name),
                !internal,
                "{id}: {name} is on the default roster unless team-internal"
            );
        }
        assert_eq!(team.agent_names(), team.file.agents, "{id}");
        let settings = team.run_module_settings(&ModuleSettingsModel::default());
        let mut roster = crate::agent_spec::load_roster_from(&settings.virtual_agents, None, None)
            .expect("the team's roster loads");
        // `load_team` dates its members' preambles (AGE-808).
        let today = chrono::Local::now().date_naive();
        roster.iter_mut().for_each(|spec| {
            fill_today(spec, today);
            fill_film_engine(spec, None);
        });
        assert_eq!(roster, team.agents, "{id}: the run serves the team");
    }
}

const ANALYST_SWARM: [&str; 3] = [
    "analyst-swarm-data-coder",
    "analyst-swarm-benford-analyst",
    "analyst-swarm-reviewer",
];

/// EV-1 (AGE-668): the analyst swarm is a coordinator with no plugins
/// that delegates to its three members; the data coder runs the coder
/// profile, the benford analyst the reviewer profile without a shell
/// and with the benford plugin, the reviewer the reviewer profile; no
/// member delegates.
#[test]
fn the_analyst_swarm_preset_is_a_coordinator_and_three_members() {
    let team = load_team("analyst-swarm", None, None).expect("the preset loads");
    assert_eq!(team.source, TeamSource::Preset);
    assert!(team.file.experimental, "an eval preset is listed nowhere");
    assert_eq!(team.file.leader, "analyst-swarm-coordinator");
    assert_eq!(team.file.agents, ANALYST_SWARM);
    assert_eq!(team.leader.tools.profile.as_deref(), Some("coordinator"));
    assert!(team.leader.plugins.is_empty());
    assert_eq!(team.leader.swarm.delegates_to, ANALYST_SWARM);
    let preamble = team.leader.agent.preamble.as_deref().unwrap_or_default();
    assert!(
        preamble.contains("get the numbers clean, audit them, have the audit reviewed"),
        "the playbook is the coordinator's preamble: {preamble}"
    );

    let member = |name: &str| {
        team.agents
            .iter()
            .find(|spec| spec.agent.name == name)
            .unwrap_or_else(|| panic!("{name} is on the roster"))
    };
    let shape = |name: &str| {
        let spec = member(name);
        (
            spec.tools.profile.clone(),
            spec.tools.disable.clone(),
            spec.plugins
                .iter()
                .map(|plugin| plugin.module.clone())
                .collect::<Vec<_>>(),
        )
    };
    let profile = |name: &str| Some(name.to_string());
    assert_eq!(
        shape("analyst-swarm-data-coder"),
        (profile("coder"), vec![], vec![])
    );
    assert_eq!(
        shape("analyst-swarm-benford-analyst"),
        (
            profile("reviewer"),
            vec!["shell".to_string()],
            vec!["benford".to_string()]
        )
    );
    assert_eq!(
        shape("analyst-swarm-reviewer"),
        (profile("reviewer"), vec![], vec![])
    );
    for name in ANALYST_SWARM {
        let spec = member(name);
        assert!(
            spec.swarm.delegates_to.is_empty(),
            "{name} delegates to no one"
        );
        assert_eq!(
            spec.swarm.callers,
            Some(vec!["analyst-swarm-coordinator".to_string()]),
            "{name} is the coordinator's alone"
        );
    }
}

/// EV-1 (AGE-668): the analyst swarm is frozen at its merge, so an eval
/// run today compares with one run months ago. A prompt change needs a
/// new preset name; this pins every file of the preset and its fixture.
#[test]
fn the_analyst_swarm_preset_is_frozen() {
    use sha2::{Digest, Sha256};
    let spec = |name: &str| {
        crate::agent_spec::PRESETS
            .iter()
            .find(|(preset, _)| *preset == name)
            .map(|(_, text)| *text)
            .unwrap_or_else(|| panic!("{name} is a preset"))
    };
    let team = PRESETS
        .iter()
        .find(|preset| preset.id == "analyst-swarm")
        .expect("analyst-swarm is a preset");
    let files = [
        ("team.json", team.team_json),
        (
            "analyst-swarm-coordinator.toml",
            spec("analyst-swarm-coordinator"),
        ),
        (
            "analyst-swarm-data-coder.toml",
            spec("analyst-swarm-data-coder"),
        ),
        (
            "analyst-swarm-benford-analyst.toml",
            spec("analyst-swarm-benford-analyst"),
        ),
        (
            "analyst-swarm-reviewer.toml",
            spec("analyst-swarm-reviewer"),
        ),
        (
            "fixture/ledger.csv",
            include_str!("../../../teams/analyst-swarm/fixture/ledger.csv"),
        ),
        (
            "fixture/expected.json",
            include_str!("../../../teams/analyst-swarm/fixture/expected.json"),
        ),
    ];
    let digests: Vec<(&str, String)> = files
        .iter()
        // A checkout that writes CRLF is the same file.
        .map(|(file, text)| {
            let text = text.replace('\r', "");
            (*file, hex::encode(Sha256::digest(text.as_bytes())))
        })
        .collect();
    let frozen: Vec<(&str, String)> = ANALYST_SWARM_FROZEN
        .iter()
        .map(|(file, digest)| (*file, digest.to_string()))
        .collect();
    assert_eq!(
        digests, frozen,
        "analyst-swarm is frozen (AGE-668): put a changed prompt or fixture under a new \
         preset name instead"
    );
}

const DEEP_RESEARCH_MEMBERS: [&str; 3] = [
    "deep-research-web-researcher",
    "deep-research-writer",
    "deep-research-checker",
];

/// AGE-910: the deep-research preset is experimental (listed nowhere);
/// its lead delegates to its three members, runs at
/// most 4 rounds of researchers, and writes its report to the
/// workspace; the researcher and the checker reach the web and write
/// nothing; the writer writes but neither fetches nor runs anything.
#[test]
fn the_deep_research_preset_is_a_lead_and_three_members() {
    let team = load_team("deep-research", None, None).expect("the preset loads");
    assert_eq!(team.source, TeamSource::Preset);
    assert!(
        team.file.experimental,
        "listed nowhere until a benchmark says so"
    );
    assert!(!listed_presets().any(|preset| preset.id == "deep-research"));
    assert_eq!(team.file.leader, "deep-research-lead");
    assert_eq!(team.file.agents, DEEP_RESEARCH_MEMBERS);
    assert_eq!(team.file.report.as_deref(), Some("research-report.md"));
    assert_eq!(
        team.file.verifier.as_ref().map(|v| v.role.as_str()),
        Some("deep-research-checker")
    );
    assert_eq!(team.leader.swarm.delegates_to, DEEP_RESEARCH_MEMBERS);
    assert_eq!(
        team.leader.swarm.rounds,
        Some(crate::agent_spec::RoundsSection {
            agent: "deep-research-web-researcher".to_string(),
            max: 4,
            notes: Some("research-notes".to_string()),
        })
    );
    let preamble = team.leader.agent.preamble.as_deref().unwrap_or_default();
    assert!(!preamble.contains(TODAY_TOKEN), "today is filled in");
    for must in [
        "research-plan.md",
        "round_limit",
        "boundaries",
        "INCOMPLETE",
        "Never call the checker a fourth time",
        "up to two more times",
        "REMOVE each flagged claim",
        "## Source check",
        "REPORT_MISSING",
    ] {
        assert!(preamble.contains(must), "{must}: {preamble}");
    }
    assert_eq!(
        team.handoffs.keys().collect::<Vec<_>>(),
        ["deep-research-checker", "deep-research-web-researcher"]
    );

    let member = |name: &str| {
        team.agents
            .iter()
            .find(|spec| spec.agent.name == name)
            .unwrap_or_else(|| panic!("{name} is on the roster"))
    };
    let allows = |name: &str, tool: &str| {
        let spec = member(name);
        let profile = tool_profile(spec.tools.profile.as_deref().unwrap()).unwrap();
        profile.allows(tool)
            && !spec
                .tools
                .disable
                .iter()
                .any(|group| tool_group_of(tool) == Some(group.as_str()))
    };
    for name in ["deep-research-web-researcher", "deep-research-checker"] {
        assert!(
            allows(name, "search_web") && allows(name, "fetch"),
            "{name}"
        );
        assert!(
            !allows(name, "write_file") && !allows(name, "shell_execute"),
            "{name}"
        );
    }
    assert!(allows("deep-research-writer", "write_file"));
    for tool in ["fetch", "shell_execute", "execute_code", "git_commit"] {
        assert!(
            !allows("deep-research-writer", tool),
            "the writer has no {tool}"
        );
    }
    assert_eq!(member("deep-research-checker").agent.think, Some(false));
    for name in DEEP_RESEARCH_MEMBERS {
        let spec = member(name);
        assert!(
            spec.swarm.delegates_to.is_empty(),
            "{name} delegates to no one"
        );
        assert_eq!(
            spec.swarm.callers,
            Some(vec!["deep-research-lead".to_string()]),
            "{name} is the lead's alone"
        );
    }
}

const VIDEO_MEMBERS: [&str; 4] = [
    "video-recorder",
    "motion-designer",
    "video-editor",
    "video-checker",
];

/// The video preset is experimental (listed nowhere); its lead writes
/// the shot list and delegates to its four members, edits nothing with a
/// shell, and has the checker as its verifier. The recorder, designer
/// and editor run a shell (Playwright, Remotion, ffmpeg) but commit
/// nothing; the checker writes nothing and looks at frames itself.
#[test]
fn the_video_preset_is_a_lead_and_four_members() {
    let team = load_team("video", None, None).expect("the preset loads");
    assert_eq!(team.source, TeamSource::Preset);
    assert!(
        team.file.experimental,
        "listed nowhere until it has shipped a video"
    );
    assert!(!listed_presets().any(|preset| preset.id == "video"));
    assert_eq!(team.file.leader, "video-lead");
    assert_eq!(team.file.agents, VIDEO_MEMBERS);
    assert_eq!(team.file.report.as_deref(), Some("video-report.md"));
    assert_eq!(
        team.file.verifier.as_ref().map(|v| v.role.as_str()),
        Some("video-checker")
    );
    assert_eq!(team.leader.swarm.delegates_to, VIDEO_MEMBERS);
    let preamble = team.leader.agent.preamble.as_deref().unwrap_or_default();
    assert!(!preamble.contains(TODAY_TOKEN), "today is filled in");
    for must in [
        "video/shotlist.json",
        "numbers.json",
        "evidence",
        "coming",
        "once, always",
        "Never more than two checks",
        "benefit-first",
        "'avoid on screen' list",
        "In Hive you run on the host",
        "`hive-video-project`, never from `npm install`",
        "video/out/frames/",
        "Finish first",
    ] {
        assert!(preamble.contains(must), "{must}: {preamble}");
    }
    assert_eq!(
        team.handoffs.keys().collect::<Vec<_>>(),
        ["video-checker", "video-recorder"]
    );

    let member = |name: &str| {
        team.agents
            .iter()
            .find(|spec| spec.agent.name == name)
            .unwrap_or_else(|| panic!("{name} is on the roster"))
    };
    let allows = |name: &str, tool: &str| {
        let spec = member(name);
        let profile = tool_profile(spec.tools.profile.as_deref().unwrap()).unwrap();
        profile.allows(tool)
            && !spec
                .tools
                .disable
                .iter()
                .any(|group| tool_group_of(tool) == Some(group.as_str()))
    };
    let lead_allows = |tool: &str| {
        let profile = tool_profile(team.leader.tools.profile.as_deref().unwrap()).unwrap();
        profile.allows(tool)
            && !team
                .leader
                .tools
                .disable
                .iter()
                .any(|group| tool_group_of(tool) == Some(group.as_str()))
    };
    assert!(lead_allows("write_file"), "the lead writes the shot list");
    for tool in ["shell_execute", "execute_code", "git_commit"] {
        assert!(!lead_allows(tool), "the lead has no {tool}");
    }
    for name in ["video-recorder", "motion-designer", "video-editor"] {
        assert!(
            allows(name, "shell_execute") && allows(name, "write_file"),
            "{name} runs its tools and writes its output"
        );
        assert!(!allows(name, "git_commit"), "{name} commits nothing");
    }
    assert!(
        allows("video-checker", "shell_execute"),
        "ffmpeg for frames"
    );
    assert!(allows("video-checker", "view_image"), "it looks at frames");
    assert!(!allows("video-checker", "write_file"), "it writes nothing");
    assert_eq!(member("video-checker").agent.think, Some(false));
    // Lessons from the first real runs: a camera slow enough to read the
    // clue, an audible and mastered mix, frames the checker can open.
    for (name, musts) in [
        (
            "motion-designer",
            &[
                "at least 1.2 s",
                "at least 1.5 s",
                "one camera move per 3 s",
                "2-3x",
                "one size for every line",
                "never grow or shrink",
                // The film engine (2026-11-30): checked first, one continuous
                // stretch of the song, the result framed off a pixel grid.
                "FILM doctor",
                "install lines word for word",
                "one continuous stretch",
                "FILM grid",
                "chatty-film",
                // Readable close-ups (2026-11-30): measured text, cropped tiles.
                "text_px",
                "never a whole window",
            ][..],
        ),
        (
            "video-editor",
            &[
                "-16 LUFS",
                "true peak -1.5 dB",
                "44 px",
                "38 characters",
                "video/out/frames/",
                "video/out/build.sh",
                "never into a parent repo root",
                // Music by measurement (2026-11-29): picked, fitted and
                // joined by numbers, and the moments to listen to named.
                "not by its name",
                "140-160 BPM",
                "atempo",
                "25 ms crossfade",
                "never on a mid-phrase fade",
                "onset lag",
                "two-pass loudnorm",
                "video/out/sound.md",
            ][..],
        ),
        (
            "video-checker",
            &[
                "video/out/frames/",
                "frames not seen",
                "measured_only",
                "a silent one, when the task gave music",
                "video/out/sound.md",
                "the music jumping or repeating",
                "BLOCKING when the result a scene is about cannot be read",
                "chatty-film",
            ][..],
        ),
        (
            "video-lead",
            &[
                "Listen",
                "every music file",
                "An upbeat product film",
                "opens on the product's name",
                "install steps word for word",
            ][..],
        ),
    ] {
        let spec = if name == team.leader.agent.name {
            &team.leader
        } else {
            member(name)
        };
        let preamble = spec.agent.preamble.as_deref().unwrap_or_default();
        for must in musts {
            assert!(preamble.contains(must), "{name}, {must}: {preamble}");
        }
    }
    for name in VIDEO_MEMBERS {
        let spec = member(name);
        assert!(
            spec.swarm.delegates_to.is_empty(),
            "{name} delegates to no one"
        );
        assert_eq!(
            spec.swarm.callers,
            Some(vec!["video-lead".to_string()]),
            "{name} is the lead's alone"
        );
    }
}

/// The video team's film engine: its token becomes a Python command for a
/// script installed under the data directory with the Inter font, written
/// again only when Chatty's copy changed; a spec without the token
/// installs nothing.
#[test]
fn the_film_engine_is_installed_for_the_video_team() {
    let data = tempfile::tempdir().unwrap();
    let team = load_team("video", None, Some(data.path())).expect("the preset loads");
    let dir = data.path().join("chatty").join("tools").join("film");
    let script = dir.join("chatty-film");
    assert_eq!(std::fs::read_to_string(&script).unwrap(), FILM_ENGINE);
    for name in [
        "fonts/Inter-Black.otf",
        "fonts/Inter-Bold.otf",
        "fonts/OFL.txt",
    ] {
        assert!(dir.join(name).is_file(), "{name} is installed");
    }
    let designer = team
        .agents
        .iter()
        .find(|spec| spec.agent.name == "motion-designer")
        .unwrap();
    let preamble = designer.agent.preamble.as_deref().unwrap();
    assert!(
        !preamble.contains(FILM_ENGINE_TOKEN),
        "the token is filled in"
    );
    assert!(
        preamble.contains(&film_engine_command(&script)),
        "{preamble}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&script).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0o111, "the script is executable");
    }
    let other = tempfile::tempdir().unwrap();
    load_team("deck", None, Some(other.path())).expect("the deck preset loads");
    assert!(
        !other.path().join("chatty").join("tools").exists(),
        "a team without the token installs nothing"
    );
}

/// The video checker's verdict schema: a licence note alone is a PASS,
/// a problem needs its time, shot and kind (wording and sound included),
/// checks seen only as numbers go in `measured_only`, and an unknown kind
/// fails.
#[test]
fn video_check_schema_takes_licence_notes_and_typed_problems() {
    use crate::services::handoff::{HandoffOutcome, check};
    let team = load_team("video", None, None).expect("the preset loads");
    let contract = &team.handoffs["video-checker"];
    let answer = |json: &str| format!("PASS\n\n```json\n{json}\n```");
    let pass = answer(
        r#"{"verdict":"PASS","length_seconds":212.4,"frames_checked":110,"problems":[],
           "licence_notes":["stock/office.mp4: unknown, to buy"]}"#,
    );
    assert!(matches!(check(contract, &pass), HandoffOutcome::Valid(_)));
    let wording = answer(
        r#"{"verdict":"FAIL","length_seconds":51.1,"frames_checked":62,
           "problems":[{"at":"0:14","shot":"s05","kind":"wording","detail":"token on screen"},
                       {"at":"0:00","shot":"all","kind":"sound","detail":"music -30 dB"}],
           "measured_only":["loudness: -14.1 LUFS from ebur128"],
           "licence_notes":[]}"#,
    );
    assert!(matches!(
        check(contract, &wording),
        HandoffOutcome::Valid(_)
    ));
    let bad_kind = answer(
        r#"{"verdict":"FAIL","length_seconds":212.4,"frames_checked":110,
           "problems":[{"at":"1:02","shot":"s04","kind":"vibes","detail":"x"}],
           "licence_notes":[]}"#,
    );
    assert!(!matches!(
        check(contract, &bad_kind),
        HandoffOutcome::Valid(_)
    ));
    let no_time = answer(
        r#"{"verdict":"FAIL","length_seconds":212.4,"frames_checked":110,
           "problems":[{"at":"later","shot":"s04","kind":"number","detail":"x"}],
           "licence_notes":[]}"#,
    );
    assert!(!matches!(
        check(contract, &no_time),
        HandoffOutcome::Valid(_)
    ));
}

/// The deep-research checker's verdict schema takes INCOMPLETE with the
/// URLs it did not check (the per-call cap of 12), and still refuses a
/// 13th checked citation and an unknown verdict.
#[test]
fn deep_research_check_schema_takes_incomplete_with_unchecked_urls() {
    use crate::services::handoff::{HandoffOutcome, check};
    let team = load_team("deep-research", None, None).expect("the preset loads");
    let contract = &team.handoffs["deep-research-checker"];
    let answer = |verdict: &str, json: &str| format!("{verdict}\n\n```json\n{json}\n```");
    let found = |n: usize| {
        (0..n)
            .map(|i| format!(r#"{{"url":"https://example.org/{i}","status":"found"}}"#))
            .collect::<Vec<_>>()
            .join(",")
    };
    let incomplete = answer(
        "INCOMPLETE",
        &format!(
            r#"{{"verdict":"INCOMPLETE","citations":[{}],"unchecked":["https://example.org/13","https://example.org/14"],"sampled_claims":[]}}"#,
            found(12)
        ),
    );
    assert!(matches!(
        check(contract, &incomplete),
        HandoffOutcome::Valid(_)
    ));
    let pass_without_unchecked = answer(
        "PASS",
        &format!(
            r#"{{"verdict":"PASS","citations":[{}],"sampled_claims":[]}}"#,
            found(3)
        ),
    );
    assert!(matches!(
        check(contract, &pass_without_unchecked),
        HandoffOutcome::Valid(_)
    ));
    // At most 20 pages per call (was 12): a 21st citation breaks the cap.
    let twenty_one = answer(
        "PASS",
        &format!(
            r#"{{"verdict":"PASS","citations":[{}],"sampled_claims":[]}}"#,
            found(21)
        ),
    );
    assert!(!matches!(
        check(contract, &twenty_one),
        HandoffOutcome::Valid(_)
    ));
    // A report the checker could not read is its own verdict, not a FAIL.
    let missing = answer(
        "REPORT_MISSING",
        r#"{"verdict":"REPORT_MISSING","citations":[],"sampled_claims":[]}"#,
    );
    assert!(matches!(
        check(contract, &missing),
        HandoffOutcome::Valid(_)
    ));
    let unknown = answer(
        "MAYBE",
        r#"{"verdict":"MAYBE","citations":[],"sampled_claims":[]}"#,
    );
    assert!(!matches!(
        check(contract, &unknown),
        HandoffOutcome::Valid(_)
    ));
}

/// AGE-2220: the deck team loads with its folder, its writer and its
/// checker; the checker's verdict takes typed problems and refuses an
/// unknown kind or a slide number of zero.
#[test]
fn the_deck_team_writes_into_its_folder_and_checks_by_slide() {
    use crate::services::handoff::{HandoffOutcome, check};
    let team = load_team("deck", None, None).expect("the preset loads");
    assert_eq!(team.file.leader, "deck-lead");
    assert_eq!(team.leader.swarm.team_folder.as_deref(), Some("deck"));
    assert_eq!(team.file.agents, ["deck-writer", "deck-checker"]);
    assert_eq!(
        team.file.verifier.as_ref().map(|v| v.role.as_str()),
        Some("deck-checker")
    );
    assert!(!listed_presets().any(|preset| preset.id == "deck"));
    let contract = &team.handoffs["deck-checker"];
    let answer = |json: &str| format!("FAIL\n\n```json\n{json}\n```");
    let fail = answer(
        r#"{"verdict":"FAIL","slides_checked":5,
           "problems":[{"slide":3,"kind":"number","detail":"q3_revenue shows 1.2M, numbers.json says 1.3M"}]}"#,
    );
    assert!(matches!(check(contract, &fail), HandoffOutcome::Valid(_)));
    // The checker looks at the rendered slides (2026-11-29): a design
    // problem is one of its kinds.
    let design = answer(
        r#"{"verdict":"FAIL","slides_checked":3,
           "problems":[{"slide":2,"kind":"design","detail":"the title runs past the right edge"}]}"#,
    );
    assert!(matches!(check(contract, &design), HandoffOutcome::Valid(_)));
    for (name, musts) in [
        (
            "deck-writer",
            &[
                "widescreen: true",
                "theme",
                "rect",
                "pdf_to_image",
                "view_image",
            ][..],
        ),
        (
            "deck-checker",
            &["pdf_to_image", "view_image", "design:"][..],
        ),
    ] {
        let spec = team
            .agents
            .iter()
            .find(|m| m.agent.name == name)
            .expect("a member");
        let preamble = spec.agent.preamble.as_deref().unwrap_or_default();
        for must in musts {
            assert!(preamble.contains(must), "{name}, {must}: {preamble}");
        }
    }
    for bad in [
        r#"{"verdict":"FAIL","slides_checked":5,"problems":[{"slide":3,"kind":"vibes","detail":"x"}]}"#,
        r#"{"verdict":"FAIL","slides_checked":5,"problems":[{"slide":0,"kind":"title","detail":"x"}]}"#,
    ] {
        assert!(
            !matches!(check(contract, &answer(bad)), HandoffOutcome::Valid(_)),
            "{bad}"
        );
    }
}

/// AGE-2232: the runway team loads with its folder, its modeler and its
/// checker; the lead computes nothing, the modeler and the checker run
/// code, the checker writes no file, and its verdict takes typed
/// problems and refuses an unknown kind.
#[test]
fn the_runway_team_writes_into_its_folder_and_checks_in_code() {
    use crate::services::handoff::{HandoffOutcome, check};
    let team = load_team("runway", None, None).expect("the preset loads");
    assert!(team.file.experimental);
    assert!(!listed_presets().any(|preset| preset.id == "runway"));
    assert_eq!(team.file.leader, "runway-lead");
    assert_eq!(team.leader.swarm.team_folder.as_deref(), Some("runway"));
    assert_eq!(team.file.agents, ["runway-modeler", "runway-checker"]);
    assert_eq!(team.leader.swarm.delegates_to, team.file.agents);
    assert_eq!(team.file.report.as_deref(), Some("runway/report.md"));
    assert_eq!(
        team.file.verifier.as_ref().map(|v| v.role.as_str()),
        Some("runway-checker")
    );
    let preamble = team.leader.agent.preamble.as_deref().unwrap_or_default();
    assert!(!preamble.contains(TODAY_TOKEN), "today is filled in");
    for must in [
        "runway/inputs.json",
        "`assumptions`",
        "never in the same turn",
        "Never more than two checks",
        "## Short answer",
        "a planning model, not financial advice",
    ] {
        assert!(preamble.contains(must), "{must}: {preamble}");
    }

    let member = |name: &str| {
        team.agents
            .iter()
            .find(|spec| spec.agent.name == name)
            .unwrap_or_else(|| panic!("{name} is on the roster"))
    };
    let allows = |spec: &AgentSpec, tool: &str| {
        let profile = tool_profile(spec.tools.profile.as_deref().unwrap()).unwrap();
        profile.allows(tool)
            && !spec
                .tools
                .disable
                .iter()
                .any(|group| tool_group_of(tool) == Some(group.as_str()))
    };
    assert!(allows(&team.leader, "write_file"), "the lead writes inputs");
    for tool in ["shell_execute", "execute_code", "git_commit"] {
        assert!(!allows(&team.leader, tool), "the lead has no {tool}");
    }
    for name in ["runway-modeler", "runway-checker"] {
        let spec = member(name);
        assert!(allows(spec, "execute_code"), "{name} computes in code");
        assert!(!allows(spec, "git_commit"), "{name} commits nothing");
        assert!(spec.swarm.delegates_to.is_empty(), "{name} is a leaf");
        assert_eq!(
            spec.swarm.callers,
            Some(vec!["runway-lead".to_string()]),
            "{name} is the lead's alone"
        );
    }
    assert!(allows(member("runway-modeler"), "write_file"));
    assert!(!allows(member("runway-checker"), "write_file"));
    assert_eq!(member("runway-checker").agent.think, Some(false));

    let contract = &team.handoffs["runway-checker"];
    let answer = |json: &str| format!("FAIL\n\n```json\n{json}\n```");
    let fail = answer(
        r#"{"verdict":"FAIL","scenarios_checked":3,
           "problems":[{"scenario":"base","kind":"cash_out","detail":"mine 2027-09, numbers.json 2027-10"}]}"#,
    );
    assert!(matches!(check(contract, &fail), HandoffOutcome::Valid(_)));
    for bad in [
        r#"{"verdict":"FAIL","scenarios_checked":3,"problems":[{"scenario":"base","kind":"vibes","detail":"x"}]}"#,
        r#"{"verdict":"MAYBE","scenarios_checked":3,"problems":[]}"#,
    ] {
        assert!(
            !matches!(check(contract, &answer(bad)), HandoffOutcome::Valid(_)),
            "{bad}"
        );
    }
}

/// The group a `tools.disable` entry names for `tool`, for the preset
/// test above.
fn tool_group_of(tool: &str) -> Option<&'static str> {
    match tool {
        "fetch" | "search_web" => Some("fetch"),
        "shell_execute" => Some("shell"),
        "execute_code" => Some("code-exec"),
        "git_commit" => Some("git"),
        "write_file" => Some("fs-write"),
        _ => None,
    }
}

/// AGE-910: a researcher's note is bounded. The schema's caps keep the
/// worst-case note under [`NOTE_SIZE_CAP`] characters, so the lead's
/// context grows by at most that per researcher; a note over a cap, or
/// a claim without its URL, quote or date, fails the handoff.
#[test]
fn researcher_note_matches_schema_and_size_cap() {
    use crate::services::handoff::{HandoffOutcome, check};
    const NOTE_SIZE_CAP: u64 = 12 * 1024;
    let team = load_team("deep-research", None, None).expect("the preset loads");
    let contract = &team.handoffs["deep-research-web-researcher"];
    let schema = contract.schema.to_value().expect("the schema is JSON");

    // The largest note the schema admits, in characters, JSON quoting
    // and punctuation included (generously: 64 per object, 8 per
    // string).
    let max_len = |field: &serde_json::Value| field["maxLength"].as_u64();
    let claim = &schema["properties"]["claims"]["items"]["properties"];
    let claim_chars: u64 = ["claim", "url", "quote"]
        .iter()
        .map(|f| max_len(&claim[f]).unwrap_or_else(|| panic!("{f} is capped")) + 8)
        .sum::<u64>()
        + "YYYY-MM-DD".len() as u64
        + 8
        + 64;
    let claims = schema["properties"]["claims"]["maxItems"]
        .as_u64()
        .expect("claims are capped");
    let questions = &schema["properties"]["open_questions"];
    let question_chars = (max_len(&questions["items"]).expect("capped") + 8)
        * questions["maxItems"].as_u64().expect("capped");
    let sub_question = max_len(&schema["properties"]["sub_question"]).expect("capped") + 8;
    let worst = claims * claim_chars + question_chars + sub_question + 64;
    assert!(
        worst <= NOTE_SIZE_CAP,
        "a note can reach {worst} characters"
    );
    assert_eq!(schema["additionalProperties"], false, "no extra fields");

    let claim = |url: &str, quote: &str| {
        serde_json::json!({
            "claim": "The tower is 330 m tall.",
            "url": url,
            "quote": quote,
            "accessed": "2026-11-12",
        })
    };
    let note = |claims: Vec<serde_json::Value>| {
        serde_json::json!({
            "sub_question": "SQ1: How tall is the Eiffel Tower?",
            "claims": claims,
            "open_questions": ["Height before the 2022 antenna?"],
        })
    };
    let answer = |note: &serde_json::Value| format!("Note:\n```json\n{note}\n```");
    let good = note(vec![claim("https://www.toureiffel.paris/en", "330 metres")]);
    assert!(
        matches!(check(contract, &answer(&good)), HandoffOutcome::Valid(_)),
        "{:?}",
        check(contract, &answer(&good))
    );
    let worst_valid = note(
        (0..8)
            .map(|_| {
                claim(
                    &format!("https://a.example/{}", "p".repeat(470)),
                    &"q".repeat(300),
                )
            })
            .collect(),
    );
    assert!(matches!(
        check(contract, &answer(&worst_valid)),
        HandoffOutcome::Valid(_)
    ));
    assert!(worst_valid.to_string().len() as u64 <= NOTE_SIZE_CAP);

    // AGE-1295: every field at its cap at once, the 450-character claim
    // included (400 rejected a real 435-character claim), still fits.
    let claim_schema = &schema["properties"]["claims"]["items"]["properties"];
    let at_cap = |field: &str| max_len(&claim_schema[field]).expect("capped") as usize;
    assert_eq!(at_cap("claim"), 450);
    let full = serde_json::json!({
        "sub_question": "s".repeat(300),
        "claims": (0..8).map(|_| serde_json::json!({
            "claim": "c".repeat(at_cap("claim")),
            "url": format!("https://a.example/{}", "p".repeat(at_cap("url") - 18)),
            "quote": "q".repeat(at_cap("quote")),
            "accessed": "2026-11-12",
        })).collect::<Vec<_>>(),
        "open_questions": (0..5).map(|_| "o".repeat(200)).collect::<Vec<_>>(),
    });
    assert!(
        matches!(check(contract, &answer(&full)), HandoffOutcome::Valid(_)),
        "{:?}",
        check(contract, &answer(&full))
    );
    let full_len = full.to_string().len() as u64;
    assert!(full_len <= NOTE_SIZE_CAP, "a full note is {full_len} bytes");
    let mut long_claim = full.clone();
    long_claim["claims"][0]["claim"] = "c".repeat(at_cap("claim") + 1).into();
    assert!(matches!(
        check(contract, &answer(&long_claim)),
        HandoffOutcome::Invalid { .. }
    ));

    let invalid = [
        note((0..9).map(|_| claim("https://a.example", "q")).collect()),
        note(vec![claim("https://a.example", &"q".repeat(301))]),
        note(vec![claim("ftp://a.example", "q")]),
        note(vec![
            serde_json::json!({ "claim": "c", "url": "https://a.example" }),
        ]),
        serde_json::json!({ "sub_question": "SQ1", "claims": [], "open_questions": [],
                            "pages": ["<html>whole page</html>"] }),
    ];
    for bad in invalid {
        assert!(
            matches!(
                check(contract, &answer(&bad)),
                HandoffOutcome::Invalid { .. }
            ),
            "{bad}"
        );
    }
}

/// `report` must stay inside the workspace.
#[test]
fn a_report_outside_the_workspace_fails_the_load() {
    let workspace = tempfile::tempdir().unwrap();
    for report in ["/etc/passwd", "../out.md", "", "a/../../b.md"] {
        let dir = workspace.path().join(WORKSPACE_TEAMS_DIR).join("t");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("team.json"),
            serde_json::json!({ "leader": "writer", "report": report }).to_string(),
        )
        .unwrap();
        let error = load_team("t", Some(workspace.path()), None)
            .expect_err("a report outside the workspace");
        assert!(format!("{error:#}").contains("`report`"), "{error:#}");
    }
}

/// SHA-256 of each analyst-swarm file as it merged (AGE-668).
const ANALYST_SWARM_FROZEN: [(&str, &str); 7] = [
    (
        "team.json",
        "a32bcd2c4b19d3fccc09528ef47e286da8ef9d091a8b147e501e12b7259e52c7",
    ),
    (
        "analyst-swarm-coordinator.toml",
        "99ca68e647ab9ea6b09ccc2f2046f018d83aa7351c345bdd14852529572db95a",
    ),
    (
        "analyst-swarm-data-coder.toml",
        "158632879d7d8beb8ec7b91443f19c5dd57f2609fb88a2525fe75be1e8abf288",
    ),
    (
        "analyst-swarm-benford-analyst.toml",
        "7b0b25b1dca343b56bd6196090ecef12e50b6eb8c050d86d6d5bd30d9d959ccc",
    ),
    (
        "analyst-swarm-reviewer.toml",
        "3b940ddf21201e63f36eec8894ff505724d1cdb8f94b374c63cfb43ee8222653",
    ),
    (
        "fixture/ledger.csv",
        "2d74e408610f5e460ad9ffbdbe6b0e57da8934c0f296674441cba75c7f1d9530",
    ),
    (
        "fixture/expected.json",
        "a9eeb9552a871f2bb52c7defc1699703f2a7a0f22aa6fbbff494f8961e024dbf",
    ),
];

/// AGE-853: the crosscheck leader is offered `best_of` over its three
/// solvers and its judge, and the judge does not think.
#[test]
fn the_crosscheck_preset_names_its_solvers_and_a_judge_that_does_not_think() {
    let team = load_team("crosscheck", None, None).expect("the preset loads");
    assert_eq!(team.file.leader, "crosscheck-lead");
    let best_of = team.leader.swarm.best_of.as_ref().expect("swarm.best_of");
    assert_eq!(
        best_of.solvers,
        [
            "crosscheck-solver-direct",
            "crosscheck-solver-plan",
            "crosscheck-solver-verify"
        ]
    );
    assert_eq!(best_of.judge, "crosscheck-judge");
    let judge = team
        .agents
        .iter()
        .find(|a| a.agent.name == "crosscheck-judge")
        .expect("the judge is on the roster");
    assert_eq!(judge.agent.think, Some(false));
    assert!(team.handoffs.contains_key("crosscheck-judge"));
}

/// A handoff schema is what turns a reply cut off mid-sentence into an
/// invalid handoff (and its one re-prompt) instead of a lost answer: the
/// crosscheck judge's names a candidate by number, with its reason.
#[test]
fn the_crosscheck_judge_handoff_rejects_a_truncated_reply() {
    for id in ["crosscheck", "crosscheck-data"] {
        let team = load_team(id, None, None).unwrap();
        assert!(team.handoff_ledger().is_some(), "{id}");
        let judge = &team.handoffs["crosscheck-judge"];
        for reply in [
            "The",
            "```json\n{\"choice\": 2}\n```",
            "```json\n{\"choice\": 2, \"reason\": \"\"}\n```",
            "```json\n{\"choice\": 0, \"reason\": \"y\"}\n```",
            "```json\n{\"choice\": 10, \"reason\": \"y\"}\n```",
            "```json\n{\"choice\": 2, \"reason\": \"y\", \"answer\": \"x\"}\n```",
        ] {
            assert!(
                matches!(
                    handoff::check(judge, reply),
                    handoff::HandoffOutcome::Invalid { .. }
                ),
                "{id}: the judge must reject {reply:?}"
            );
        }
        assert_eq!(
            handoff::check(
                judge,
                "Done.\n```json\n{\"choice\": 2, \"reason\": \"Only 2 checked the units.\"}\n```"
            ),
            handoff::HandoffOutcome::Valid(serde_json::json!({
                "choice": 2, "reason": "Only 2 checked the units."
            }))
        );
    }
}

const STRONGEST_CLAUDE: &str = "anthropic/claude-opus-5";
const CHEAPER_CLAUDE: &str = "anthropic/claude-sonnet-5";

/// The models the OpenRouter sync makes of the two pinned ids.
fn synced_claude_models() -> Vec<ModelConfig> {
    [
        (STRONGEST_CLAUDE, "Claude Opus 5"),
        (CHEAPER_CLAUDE, "Claude Sonnet 5"),
    ]
    .into_iter()
    .map(|(id, name)| {
        ModelConfig::new(
            id.replace('/', "-"),
            name.to_string(),
            ProviderType::OpenRouter,
            id.to_string(),
        )
    })
    .collect()
}

fn openrouter(key: Option<&str>) -> ProviderConfig {
    let provider = ProviderConfig::new("OpenRouter".to_string(), ProviderType::OpenRouter);
    match key {
        Some(key) => provider.with_api_key(key.to_string()),
        None => provider,
    }
}

fn team_specs(team: &Team) -> Vec<&AgentSpec> {
    std::iter::once(&team.leader).chain(&team.agents).collect()
}

/// A workspace team `pinned` whose specs pin hosted models: the
/// strongest Claude for the lead and the worker, a cheaper one for the
/// checker. The worker's preamble carries the date token.
fn write_pinned_team(workspace: &Path) {
    write_spec(
        workspace,
        "pin-lead",
        &format!(
            "model = \"{STRONGEST_CLAUDE}\"\n[swarm]\ndelegates_to = [\"pin-worker\", \"pin-checker\"]\n"
        ),
    );
    write_spec(
        workspace,
        "pin-worker",
        &format!("model = \"{STRONGEST_CLAUDE}\"\npreamble = \"decision-date: {TODAY_TOKEN}\"\n"),
    );
    write_spec(
        workspace,
        "pin-checker",
        &format!("model = \"{CHEAPER_CLAUDE}\"\n"),
    );
    write_team(
        &workspace.join(WORKSPACE_TEAMS_DIR),
        "pinned",
        r#"{"leader":"pin-lead","agents":["pin-worker","pin-checker"]}"#,
        None,
    );
}

/// Pinned models resolve among the models the OpenRouter sync makes,
/// which is what `spec.validate` checks, and `load_team` dates a
/// member's preamble.
#[test]
fn a_teams_pinned_models_resolve_and_its_preambles_are_dated() {
    let workspace = tempfile::tempdir().unwrap();
    write_pinned_team(workspace.path());
    let team = load_team("pinned", Some(workspace.path()), None).unwrap();
    let models = synced_claude_models();
    for member in team_specs(&team) {
        let name = &member.agent.name;
        let expected = if name == "pin-checker" {
            CHEAPER_CLAUDE
        } else {
            STRONGEST_CLAUDE
        };
        assert_eq!(member.agent.model.as_deref(), Some(expected), "{name}");
        member
            .validate(Some(&models))
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let resolved = resolve_model_query(&models, member.agent.model.as_deref()).unwrap();
        assert_eq!(resolved.model_identifier, expected);
    }
    let today = chrono::Local::now().date_naive().format("%Y-%m-%d");
    let worker = team
        .agents
        .iter()
        .find(|a| a.agent.name == "pin-worker")
        .unwrap();
    assert_eq!(
        worker.agent.preamble.as_deref(),
        Some(format!("decision-date: {today}").as_str())
    );
}

/// AGE-808: without the provider a pinned model needs, the team fails
/// before anything runs, naming the provider and the agents; with it, or
/// with every spec shadowed by one without a pin, it passes.
#[test]
fn a_pinned_model_without_its_provider_names_the_provider() {
    let workspace = tempfile::tempdir().unwrap();
    write_pinned_team(workspace.path());
    let team = load_team("pinned", Some(workspace.path()), None).unwrap();
    let text = |models: &[ModelConfig], providers: &[ProviderConfig]| {
        format!(
            "{:#}",
            check_model_providers(team_specs(&team), models, providers).unwrap_err()
        )
    };

    // No OpenRouter at all, so the sync never added the models.
    let error = text(&[], &[]);
    assert!(error.contains("OpenRouter is not configured"), "{error}");
    assert!(
        error.contains("pin-lead (model = \"anthropic/claude-opus-5\")"),
        "{error}"
    );
    assert!(
        error.contains("pin-checker (model = \"anthropic/claude-sonnet-5\")"),
        "{error}"
    );
    assert!(error.contains("Settings → Providers"), "{error}");
    assert!(
        error.contains("`--model <model>` runs every agent"),
        "{error}"
    );
    assert!(
        error.contains("<workspace>/.chatty/agents/<agent>.toml"),
        "{error}"
    );

    // The models are there, but the provider has no key.
    let error = text(&synced_claude_models(), &[openrouter(None)]);
    assert!(error.contains("OpenRouter is not configured"), "{error}");
    let error = text(&synced_claude_models(), &[openrouter(Some("  "))]);
    assert!(error.contains("OpenRouter is not configured"), "{error}");

    check_model_providers(
        team_specs(&team),
        &synced_claude_models(),
        &[openrouter(Some("sk-or-test"))],
    )
    .expect("with a key the team runs");

    // OpenRouter is there but the pin is not among the models (an Azure
    // user's roster, say): the error names the agent, the pin, the
    // models there are, and the override.
    let mut azure = ModelConfig::new(
        "gpt-56".to_string(),
        "GPT-5.6 (Azure)".to_string(),
        ProviderType::AzureOpenAI,
        "gpt-5.6-deployment".to_string(),
    );
    azure.supports_temperature = false;
    let error = text(
        std::slice::from_ref(&azure),
        &[openrouter(Some("sk-or-test"))],
    );
    assert!(
        error.contains("No model you have matches these pins"),
        "{error}"
    );
    assert!(
        error.contains("pin-worker (model = \"anthropic/claude-opus-5\")"),
        "{error}"
    );
    assert!(error.contains("Your models: GPT-5.6 (Azure)."), "{error}");
    assert!(!error.contains("is not configured"), "{error}");

    // A pin in no provider's id form is reported the same way.
    let mut local = AgentSpec::named("local");
    local.agent.model = Some("qwen3:4b".to_string());
    let error = format!(
        "{:#}",
        check_model_providers([&local], &[], &[]).unwrap_err()
    );
    assert!(error.contains("local (model = \"qwen3:4b\")"), "{error}");
    assert!(error.contains("Your models: none."), "{error}");
    assert!(!is_openrouter_id("hf.co/bartowski/qwen"));
    assert!(is_openrouter_id("deepseek/deepseek-r1:free"));

    // Every spec rewritten without a pin: the roster's default runs it.
    let dir = workspace.path().join(WORKSPACE_AGENTS_DIR);
    for member in team_specs(&team) {
        let mut shadow = member.clone();
        shadow.agent.model = None;
        std::fs::write(
            dir.join(format!("{}.toml", shadow.agent.name)),
            shadow.to_toml().unwrap(),
        )
        .unwrap();
    }
    let shadowed = load_team("pinned", Some(workspace.path()), None).unwrap();
    check_model_providers(team_specs(&shadowed), &[], &[])
        .expect("a shadowed team needs no hosted provider");
}

/// AGE-808: a preamble's `{{today}}` becomes the date; a spec without
/// the token is left as it was.
#[test]
fn a_members_preamble_gets_todays_date() {
    let date = chrono::NaiveDate::from_ymd_opt(2026, 10, 2).unwrap();
    let mut spec = AgentSpec::from_toml(
        "[agent]\nname = \"p\"\npreamble = \"decision-date: {{today}}; again {{today}}\"\n",
    )
    .unwrap();
    fill_today(&mut spec, date);
    assert_eq!(
        spec.agent.preamble.as_deref(),
        Some("decision-date: 2026-10-02; again 2026-10-02")
    );
    let mut plain = AgentSpec::from_toml("[agent]\nname = \"q\"\n").unwrap();
    fill_today(&mut plain, date);
    assert_eq!(plain.agent.preamble, None);
}

/// AGE-808: `--model` on a team run is the one-flag way onto a single
/// model: every member runs it, the pins included; without it the pins
/// stand.
#[test]
fn model_for_the_run_replaces_every_members_pin() {
    let workspace = tempfile::tempdir().unwrap();
    write_pinned_team(workspace.path());
    let team = load_team("pinned", Some(workspace.path()), None).unwrap();
    let pinned = team.run_roster(None);
    assert_eq!(pinned, team.agents);
    assert!(pinned.iter().all(|spec| spec.agent.model.is_some()));
    let one = team.run_roster(Some("gpt-5.6-deployment"));
    assert_eq!(one.len(), team.agents.len());
    for spec in &one {
        assert_eq!(
            spec.agent.model.as_deref(),
            Some("gpt-5.6-deployment"),
            "{}",
            spec.agent.name
        );
    }
    let data = load_team("crosscheck-data", None, None).unwrap();
    assert!(
        data.run_roster(None)
            .iter()
            .all(|s| s.agent.model.is_none())
    );
    assert!(
        data.run_roster(Some("m"))
            .iter()
            .all(|s| s.agent.model.as_deref() == Some("m"))
    );
}

/// A preset whose `handoffs` names a schema it does not compile in fails
/// to load, as a missing file in a team directory does.
#[test]
fn every_preset_compiles_in_the_schemas_it_names() {
    for preset in PRESETS {
        let file = TeamFile::parse(preset.team_json).unwrap();
        for relative in file.handoffs.values() {
            assert!(
                preset.schemas.iter().any(|(path, _)| path == relative),
                "preset {} names {relative} but does not compile it in",
                preset.id
            );
        }
        load_team(preset.id, None, None).unwrap();
    }
}

/// A team file in the workspace beats the preset of the same id, the
/// data directory sits between the two, and the specs it names are
/// looked up the same way — a workspace spec shadows the preset one.
#[test]
fn a_workspace_team_overrides_the_preset_and_the_data_dir() {
    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let ws_teams = workspace.path().join(WORKSPACE_TEAMS_DIR);
    let data_teams = data.path().join("chatty").join("teams");

    std::fs::create_dir_all(data.path().join("chatty").join("agents")).unwrap();
    std::fs::write(
        data.path()
            .join("chatty")
            .join("agents")
            .join("data-coder.toml"),
        "[agent]\nname = \"data-coder\"\n",
    )
    .unwrap();
    write_team(
        &data_teams,
        "crosscheck",
        r#"{"leader":"crosscheck-lead","agents":["data-coder"],"skill":"crosscheck"}"#,
        Some("# data skill"),
    );
    let team = load_team("crosscheck", Some(workspace.path()), Some(data.path())).unwrap();
    assert_eq!(team.source, TeamSource::Dir(data_teams.join("crosscheck")));
    assert_eq!(team.agents[0].agent.name, "data-coder");
    assert_eq!(team.skill().unwrap().content, "# data skill");

    write_spec(
        workspace.path(),
        "ws-coder",
        "[tools]\nprofile = \"coder\"\n",
    );
    write_spec(
        workspace.path(),
        "crosscheck-lead",
        "model = \"big\"\npreamble = \"lead\"\n[tools]\nprofile = \"coordinator\"\n",
    );
    let ws_dir = write_team(
        &ws_teams,
        "crosscheck",
        r#"{
          "leader": "crosscheck-lead",
          "agents": ["ws-coder"],
          "verification": "cargo test",
          "skill": "crosscheck",
          "max_agent_turns": 7
        }"#,
        None,
    );
    let team = load_team("crosscheck", Some(workspace.path()), Some(data.path())).unwrap();
    assert_eq!(team.source, TeamSource::Dir(ws_dir));
    assert_eq!(team.leader.agent.model.as_deref(), Some("big"));
    assert_eq!(team.agents[0].agent.name, "ws-coder");
    assert_eq!(team.file.verification.as_deref(), Some("cargo test"));
    assert_eq!(team.file.max_agent_turns, Some(7));
    assert!(
        team.skill().is_none(),
        "no SKILL.md beside it: read_skill falls back to the skill dirs"
    );
    assert_eq!(
        team.first_turn_instruction().as_deref(),
        Some(
            "read_skill crosscheck and follow it. \
             The team's verification command is: `cargo test`"
        )
    );
}

/// The team is declared on the run's settings and nowhere else: the
/// run's module settings are a copy with the roster and verification
/// replaced (the on-disk struct is untouched), and the turn budget
/// replaces execution settings' only when the file names one.
#[test]
fn the_run_settings_carry_the_roster_verification_and_turn_budget() {
    let mut on_disk = ModuleSettingsModel {
        default_endpoint_budget: 7,
        virtual_agents: vec!["stale".to_string()],
        ..Default::default()
    };
    on_disk.team.verification = Some("old".to_string());
    let mut execution_settings = ExecutionSettingsModel::default();
    let before = execution_settings.max_agent_turns;

    let mut team = load_team("crosscheck", None, None).unwrap();
    team.file.max_agent_turns = None;
    let run = team.run_module_settings(&on_disk);
    assert_eq!(run.virtual_agents, CROSSCHECK_ROSTER);
    assert_eq!(team.agent_names(), CROSSCHECK_ROSTER);
    assert!(run.team.verification.is_none());
    assert_eq!(
        run.default_endpoint_budget, 7,
        "everything else is the on-disk value"
    );
    assert_eq!(on_disk.virtual_agents, ["stale"]);
    assert_eq!(on_disk.team.verification.as_deref(), Some("old"));
    team.apply_turn_budget(&mut execution_settings);
    assert_eq!(execution_settings.max_agent_turns, before);

    team.file.max_agent_turns = Some(50);
    team.file.verification = Some("make test".to_string());
    team.apply_turn_budget(&mut execution_settings);
    assert_eq!(execution_settings.max_agent_turns, 50);
    assert_eq!(
        team.run_module_settings(&on_disk)
            .team
            .verification
            .as_deref(),
        Some("make test")
    );

    team.file.agents.clear();
    assert_eq!(team.agent_names(), [crate::tools::LOCAL_AGENT_NAME]);
}

#[test]
fn a_malformed_team_file_is_an_error_not_a_fall_through() {
    let workspace = tempfile::tempdir().unwrap();
    write_team(
        &workspace.path().join(WORKSPACE_TEAMS_DIR),
        "crosscheck",
        "{ not json",
        None,
    );
    let err = load_team("crosscheck", Some(workspace.path()), None).unwrap_err();
    assert!(err.to_string().contains("not a team file"), "{err:#}");
}

/// No backward compatibility (PL-D2): the pre-spec shape fails to load,
/// naming the field and where agents are declared now.
#[test]
fn an_old_shape_team_file_is_refused() {
    let workspace = tempfile::tempdir().unwrap();
    for (json, field) in [
        (
            r#"{"leader":{"profile":"coordinator"},"agents":["local-coder"]}"#,
            "`leader`",
        ),
        (
            r#"{"leader":"crosscheck-lead","agents":[{"name":"local-coder","tools":"coder"}]}"#,
            "`agents`",
        ),
    ] {
        write_team(
            &workspace.path().join(WORKSPACE_TEAMS_DIR),
            "old",
            json,
            None,
        );
        let err = format!(
            "{:#}",
            load_team("old", Some(workspace.path()), None).unwrap_err()
        );
        assert!(err.contains(field), "{err}");
        assert!(err.contains(".chatty/agents/"), "{err}");
    }
}

/// TD-2: a team whose `handoffs` names a schema that is missing, not
/// JSON, not a JSON Schema, for a role off the roster, or reading a
/// role without a schema fails to load, saying which; a good one loads
/// with each role's schema compiled in.
#[test]
fn team_with_bad_schema_fails_to_load() {
    let workspace = tempfile::tempdir().unwrap();
    let teams = workspace.path().join(WORKSPACE_TEAMS_DIR);
    let team_json = |handoffs: &str| {
        format!(
            r#"{{"leader":"crosscheck-lead","agents":["researcher","reviewer"],"handoffs":{handoffs}}}"#
        )
    };
    let schemas = teams.join("t").join("schemas");
    std::fs::create_dir_all(&schemas).unwrap();
    std::fs::write(schemas.join("not-json.json"), "{ nope").unwrap();
    std::fs::write(schemas.join("bad.json"), r#"{"type": 5}"#).unwrap();
    std::fs::write(
        schemas.join("change.json"),
        r#"{"type":"object","required":["files_changed"]}"#,
    )
    .unwrap();
    std::fs::write(
        schemas.join("review.json"),
        r#"{"type":"object","x-must-be-read":{"researcher":["files_changed"]}}"#,
    )
    .unwrap();

    for (handoffs, says) in [
        (r#"{"researcher":"schemas/missing.json"}"#, "failed to read"),
        (r#"{"researcher":"schemas/not-json.json"}"#, "is not JSON"),
        (
            r#"{"researcher":"schemas/bad.json"}"#,
            "not a valid JSON Schema",
        ),
        (r#"{"nobody":"schemas/change.json"}"#, "not in `agents`"),
        (
            r#"{"reviewer":"schemas/review.json"}"#,
            "has no handoff schema",
        ),
    ] {
        write_team(&teams, "t", &team_json(handoffs), None);
        let err = format!(
            "{:#}",
            load_team("t", Some(workspace.path()), None).unwrap_err()
        );
        assert!(err.contains("handoff schema"), "{err}");
        assert!(err.contains(says), "{handoffs}: {err}");
    }

    write_team(
        &teams,
        "t",
        &team_json(r#"{"researcher":"schemas/change.json","reviewer":"schemas/review.json"}"#),
        None,
    );
    let team = load_team("t", Some(workspace.path()), None).unwrap();
    assert_eq!(team.handoffs["researcher"].role, "researcher");
    assert_eq!(
        team.handoffs["researcher"].schema.to_value().unwrap()["required"][0],
        "files_changed"
    );
    assert!(team.handoff_ledger().is_some());
    write_team(
        &teams,
        "plain",
        r#"{"leader":"crosscheck-lead","agents":["researcher","reviewer"]}"#,
        None,
    );
    let plain = load_team("plain", Some(workspace.path()), None).unwrap();
    assert!(plain.handoffs.is_empty() && plain.handoff_ledger().is_none());
}

/// AGE-1137: `verifier` names the role whose verdict passes the work
/// and the verdicts that do. It must be a roster role with at least one
/// verdict. Absent, the verifiers are the roster's `reviewer`-profile
/// roles with `APPROVE` and `PASS`, so the frozen analyst swarm's
/// reviewer is one (as is its analyst, on the same profile) and
/// Crosscheck, whose judge picks rather than passes, has none.
#[test]
fn a_team_names_its_verifier_or_defaults_to_its_reviewers() {
    let workspace = tempfile::tempdir().unwrap();
    let teams = workspace.path().join(WORKSPACE_TEAMS_DIR);
    let team_json = |verifier: &str| {
        format!(
            r#"{{"leader":"crosscheck-lead","agents":["coder","code-reviewer"],"verifier":{verifier}}}"#
        )
    };
    let verifier = |role: &str, verdicts: &[&str]| TeamVerifier {
        role: role.to_string(),
        verdicts: verdicts.iter().map(|v| v.to_string()).collect(),
    };

    for (bad, says) in [
        (r#"{"role":"nobody"}"#, "not in `agents`"),
        (r#"{"role":"coder","verdicts":[]}"#, "no verdict"),
        (r#"{"role":"coder","verdicts":[" "]}"#, "no verdict"),
    ] {
        write_team(&teams, "t", &team_json(bad), None);
        let err = format!(
            "{:#}",
            load_team("t", Some(workspace.path()), None).unwrap_err()
        );
        assert!(err.contains("verifier"), "{err}");
        assert!(err.contains(says), "{bad}: {err}");
    }

    write_team(&teams, "t", &team_json(r#"{"role":"coder"}"#), None);
    let named = load_team("t", Some(workspace.path()), None).unwrap();
    assert_eq!(named.verifiers(), [verifier("coder", &["APPROVE", "PASS"])]);
    write_team(
        &teams,
        "t",
        &team_json(r#"{"role":"code-reviewer","verdicts":["LGTM"]}"#),
        None,
    );
    let custom = load_team("t", Some(workspace.path()), None).unwrap();
    assert_eq!(custom.verifiers(), [verifier("code-reviewer", &["LGTM"])]);

    let analysts = load_team("analyst-swarm", None, None).unwrap();
    assert_eq!(analysts.file.verifier, None, "the frozen file names none");
    // Its Benford analyst runs on the reviewer profile too; its answer
    // opens with a risk level, never a passing verdict.
    assert_eq!(
        analysts.verifiers(),
        [
            verifier("analyst-swarm-benford-analyst", &["APPROVE", "PASS"]),
            verifier("analyst-swarm-reviewer", &["APPROVE", "PASS"]),
        ]
    );
    let crosscheck = load_team("crosscheck", None, None).unwrap();
    assert!(crosscheck.verifiers().is_empty());
}

#[test]
fn a_team_naming_a_missing_spec_says_which() {
    let workspace = tempfile::tempdir().unwrap();
    write_team(
        &workspace.path().join(WORKSPACE_TEAMS_DIR),
        "t",
        r#"{"leader":"crosscheck-lead","agents":["nobody"]}"#,
        None,
    );
    let err = format!(
        "{:#}",
        load_team("t", Some(workspace.path()), None).unwrap_err()
    );
    assert!(err.contains("'nobody'"), "{err}");
}

/// The error names where it looked and the listed presets; an
/// experimental preset is not among them (AGE-696).
#[test]
fn an_unknown_team_lists_where_it_looked_and_the_presets() {
    let workspace = tempfile::tempdir().unwrap();
    let err = load_team("nope", Some(workspace.path()), None).unwrap_err();
    let text = err.to_string();
    assert!(text.contains(".chatty/teams/nope"), "{text}");
    for preset in listed_presets() {
        assert!(text.contains(preset.id), "{text}");
    }
    assert!(!text.contains("crosscheck"), "{text}");
    assert!(load_team("../x", None, None).is_err());
    assert!(load_team("", None, None).is_err());
}

/// AGE-696: `experimental` lists a preset nowhere, and is written only
/// when set.
#[test]
fn an_experimental_team_is_not_listed() {
    let listed = |json: &'static str| {
        let preset = TeamPreset {
            id: "t",
            team_json: json,
            skill: None,
            schemas: &[],
        };
        preset_list([preset].iter())
    };
    assert_eq!(
        listed(r#"{"name":"T","leader":"l"}"#),
        "the presets are t (T)"
    );
    for preset in PRESETS {
        let file = TeamFile::parse(preset.team_json).unwrap();
        assert_eq!(
            listed_presets().any(|p| p.id == preset.id),
            !file.experimental,
            "{}",
            preset.id
        );
    }
    let plain = TeamFile::parse(r#"{"leader":"l"}"#).unwrap();
    assert!(!plain.experimental);
    assert!(
        !serde_json::to_string(&plain)
            .unwrap()
            .contains("experimental")
    );
    let team = load_team("crosscheck", None, None).unwrap();
    assert!(team.file.experimental);
    assert_eq!(
        team.experimental_notice().as_deref(),
        Some(
            "Crosscheck is experimental: see https://boersmamarcel.github.io/chatty2/user/crosscheck.html"
        )
    );
}

/// AGE-921: a coder-profile agent with shell and git off is named, one
/// line per agent, with the flag that fixes it; a coordinator leader
/// (no shell) is not; a verification command with shell off is named;
/// with both groups on there is nothing to say.
#[test]
fn tool_gap_warnings_name_each_agent_whose_profile_wants_a_disabled_group() {
    fn spec(name: &str, profile: &str) -> AgentSpec {
        let mut spec = AgentSpec::default();
        spec.agent.name = name.to_string();
        spec.tools.profile = Some(profile.to_string());
        spec
    }
    let team = Team {
        id: "devteam".to_string(),
        source: TeamSource::Preset,
        file: TeamFile {
            verification: Some("cargo test".to_string()),
            ..TeamFile::default()
        },
        skill_content: None,
        leader: spec("lead", "coordinator"),
        agents: vec![spec("developer", "coder"), spec("tester", "reviewer")],
        handoffs: BTreeMap::new(),
    };
    let off = ExecutionSettingsModel {
        enabled: false,
        git_enabled: false,
        ..ExecutionSettingsModel::default()
    };
    let on = ExecutionSettingsModel {
        enabled: true,
        git_enabled: true,
        ..ExecutionSettingsModel::default()
    };
    assert_eq!(
        team.tool_gap_warnings(&off),
        vec![
            "team devteam: developer's profile 'coder' wants shell and git, but shell is \
             disabled (execution_settings.enabled=false) and git is disabled \
             (execution_settings.git_enabled=false); enable with --enable shell,git"
                .to_string(),
            "team devteam: tester's profile 'reviewer' wants shell, but shell is disabled \
             (execution_settings.enabled=false); enable with --enable shell"
                .to_string(),
            "team devteam: verification command `cargo test` is set, but agents cannot run \
             it themselves: shell is disabled (execution_settings.enabled=false)"
                .to_string(),
        ]
    );
    // The final settings (`--enable` applied) are what the whole team runs with.
    assert!(team.tool_gap_warnings(&on).is_empty());

    // A leader that wants the shell is told which flag fixes it.
    let mut coder_lead = team.clone();
    coder_lead.leader = spec("lead", "coder");
    coder_lead.agents.clear();
    coder_lead.file.verification = None;
    assert_eq!(
        coder_lead.tool_gap_warnings(&off),
        vec![
            "team devteam: lead's profile 'coder' wants shell and git, but shell is \
             disabled (execution_settings.enabled=false) and git is disabled \
             (execution_settings.git_enabled=false); enable with --enable shell,git"
                .to_string()
        ]
    );

    // A spec that turns the group off itself is not warned about it.
    let mut narrowed = team.clone();
    narrowed.agents[0].tools.disable = vec!["shell".to_string(), "git".to_string()];
    narrowed.agents.truncate(1);
    narrowed.file.verification = None;
    assert!(narrowed.tool_gap_warnings(&off).is_empty());
}

/// AGE-2359: a spec run on its own, as the desktop's `/agent <member>`
/// does, gets the film engine's command and today's date, not the tokens.
#[test]
fn a_spec_run_without_a_team_has_its_tokens_filled() {
    let data = tempfile::tempdir().unwrap();
    let loaded = load_agent_spec_from("motion-designer", None, None).expect("a preset spec");
    let raw = loaded.spec.agent.preamble.clone().unwrap();
    assert!(raw.contains(TODAY_TOKEN) || raw.contains(FILM_ENGINE_TOKEN));
    let filled = with_tokens_filled(&loaded.spec, Some(data.path()));
    let preamble = filled.agent.preamble.as_deref().unwrap();
    assert!(!preamble.contains(TODAY_TOKEN), "the date is filled in");
    assert!(
        !preamble.contains(FILM_ENGINE_TOKEN),
        "the engine is filled in"
    );
    let script = data
        .path()
        .join("chatty")
        .join("tools")
        .join("film")
        .join("chatty-film");
    assert!(script.is_file(), "the engine was installed for the run");
}

#[test]
fn a_spec_without_tokens_is_left_alone_and_installs_nothing() {
    let data = tempfile::tempdir().unwrap();
    let spec = AgentSpec::named("plain");
    assert_eq!(with_tokens_filled(&spec, Some(data.path())), spec);
    assert!(!data.path().join("chatty").exists());
}
