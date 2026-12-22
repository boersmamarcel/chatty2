use super::*;
use crate::settings::models::providers_store::ProviderType;
use std::path::Path;
use std::time::Duration;

use crate::factories::agent_factory::tool_profile;
use crate::settings::models::models_store::ModelConfig;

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
max_spawns = 8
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
    let back: AgentSpec = serde_json::from_value(serde_json::to_value(&video).unwrap()).unwrap();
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

/// ADR-0123: a caller's model wins over a spec's default, a pinned spec keeps its own and
/// says so, and no request keeps the spec's.
#[test]
fn a_callers_model_choice_and_a_pinned_spec() {
    let free = AgentSection {
        name: "coder".into(),
        model: Some("claude-sonnet-5-5".into()),
        ..AgentSection::default()
    };
    assert_eq!(
        free.choose_model(Some("opus")).model.as_deref(),
        Some("opus")
    );
    assert_eq!(
        free.choose_model(None).model.as_deref(),
        Some("claude-sonnet-5-5")
    );
    assert_eq!(
        free.choose_model(Some("  ")).model.as_deref(),
        Some("claude-sonnet-5-5")
    );
    assert!(free.choose_model(Some("opus")).note.is_none());

    let pinned = AgentSection {
        name: "reviewer".into(),
        model: Some("claude-opus-5-5".into()),
        model_fixed: true,
        ..AgentSection::default()
    };
    let choice = pinned.choose_model(Some("haiku"));
    assert_eq!(choice.model.as_deref(), Some("claude-opus-5-5"));
    assert!(
        choice
            .note
            .unwrap()
            .contains("the requested `haiku` was not used")
    );

    let toml = "[agent]\nname = \"reviewer\"\nmodel = \"claude-opus-5-5\"\nmodel_fixed = true\n";
    let spec: AgentSpec = toml::from_str(toml).unwrap();
    assert!(spec.agent.model_fixed);
    let toml = "[agent]\nname = \"coder\"\n";
    let spec: AgentSpec = toml::from_str(toml).unwrap();
    assert!(!spec.agent.model_fixed);
}

#[test]
fn a_requested_model_is_applied_to_the_spec_through_choose_model() {
    let mut spec = AgentSpec::named("coder");
    spec.agent.model = Some("claude-sonnet-5-5".into());

    let mut asked = spec.clone();
    asked.apply_requested_model(Some("haiku"));
    assert_eq!(asked.agent.model.as_deref(), Some("haiku"));

    let mut none = spec.clone();
    none.apply_requested_model(None);
    assert_eq!(none.agent.model.as_deref(), Some("claude-sonnet-5-5"));

    let mut pinned = spec;
    pinned.agent.model_fixed = true;
    let choice = pinned.apply_requested_model(Some("haiku"));
    assert_eq!(pinned.agent.model.as_deref(), Some("claude-sonnet-5-5"));
    assert!(choice.note.is_some());
}

#[test]
fn max_spawns_loads_round_trips_and_zero_is_refused() {
    let spec = AgentSpec::from_toml(FULL).unwrap();
    assert_eq!(spec.budget.max_spawns, Some(8));
    assert_eq!(
        AgentSpec::from_toml(&spec.to_toml().unwrap()).unwrap(),
        spec
    );
    assert_eq!(
        AgentSpec::from_json(&spec.to_json().unwrap()).unwrap(),
        spec
    );

    // Without the field nothing is written.
    let bare = AgentSpec::named("local-agent");
    assert!(!bare.to_toml().unwrap().contains("max_spawns"));

    let mut zero = spec.clone();
    zero.budget.max_spawns = Some(0);
    let errors = zero.validate(None).expect_err("zero is refused").0;
    assert!(errors.contains(&SpecError::BadMaxSpawns));
    assert!(
        SpecErrors(errors)
            .to_string()
            .contains("max_spawns must be at least 1; leave it out for the host's limit")
    );

    let err = AgentSpec::from_toml("[agent]\nname = \"x\"\n[budget]\nmax_spawn = 3\n")
        .unwrap_err()
        .to_string();
    assert!(err.contains("max_spawn"), "{err}");
}

/// AGE-2018: `agent.kind` reads `team` and `agent`, survives TOML -> JSON, is
/// absent from the text of a spec without it, and refuses other words.
#[test]
fn agent_kind_reads_round_trips_and_stays_out_of_old_specs() {
    for (word, kind) in [("team", AgentKind::Team), ("agent", AgentKind::Agent)] {
        let spec: AgentSpec =
            toml::from_str(&format!("[agent]\nname = \"l\"\nkind = \"{word}\"\n")).unwrap();
        assert_eq!(spec.agent.kind, Some(kind));
        let json = serde_json::to_string(&spec).unwrap();
        assert!(json.contains(&format!("\"kind\":\"{word}\"")));
        let back: AgentSpec = serde_json::from_str(&json).unwrap();
        assert_eq!(back, spec);
    }
}

#[test]
fn a_spec_without_kind_has_none_and_no_kind_text() {
    let spec: AgentSpec = toml::from_str("[agent]\nname = \"l\"\n").unwrap();
    assert_eq!(spec.agent.kind, None);
    assert!(!serde_json::to_string(&spec).unwrap().contains("kind"));
    assert!(!toml::to_string(&spec).unwrap().contains("kind"));
}

#[test]
fn an_unknown_agent_kind_is_refused() {
    assert!(toml::from_str::<AgentSpec>("[agent]\nname = \"l\"\nkind = \"swarm\"\n").is_err());
}
