//! The rules that turn the command line into a run: the agent spec, the turn and
//! time budgets, the model and the tool switches.

use anyhow::{Context, Result, bail};
use chatty_core::settings::models::ModelsModel;
use chatty_core::settings::models::models_store::{ModelConfig, resolve_model_query};
use std::path::Path;

use crate::{ALL_TOOL_GROUPS, Cli, set_tool_group};

/// Whether this process starts a broker: a root run with `--broker` or
/// `--team`. Only a root process starts one (ADR-0020, BI-5); inside a
/// worker `--broker` means "use my connection", which it does anyway.
pub(crate) fn starts_a_broker(cli: &Cli) -> bool {
    (cli.broker || cli.team.is_some()) && cli.participant_fd.is_none()
}

/// The agent spec this process runs as (AGE-614): `--agent <name>`, a
/// delegated worker's `--agent-json`, a `--team` leader's spec, or a bare
/// one — the human's own agent, which may delegate to any agent it can
/// reach (DP-1); then `--model`, `--tools` and `--preamble` over it, as an explicit
/// flag beats a team's or a spec's value. Turn and time budgets are folded
/// in by the caller, which weighs them against the team's.
///
/// An invalid result is fatal rather than silently full-tooled: a typo in a
/// declared reviewer's profile would otherwise hand it every tool there is,
/// and a worker that fails to start is a delegation the leader sees fail.
pub(crate) fn run_spec(
    cli: &Cli,
    team: Option<&chatty_core::services::team::Team>,
    workspace: Option<&Path>,
) -> Result<chatty_core::agent_spec::AgentSpec> {
    use chatty_core::agent_spec::{AgentSpec, load_agent_spec};
    let mut spec = if let Some(name) = cli.agent.as_deref() {
        load_agent_spec(name, workspace)
            .with_context(|| format!("--agent '{name}' could not be loaded"))?
            .spec
    } else if let Some(json) = cli.agent_json.as_deref() {
        AgentSpec::from_json(json).context("--agent-json is not an agent spec")?
    } else if let Some(team) = team {
        team.leader.clone()
    } else {
        let mut spec = AgentSpec::named("chatty");
        spec.swarm.delegates_to = vec!["*".to_string()];
        spec
    };
    if cli.requested_model.is_some() {
        let choice = spec.apply_requested_model(cli.requested_model.as_deref());
        if let Some(note) = choice.note {
            tracing::info!("{note}");
        }
    }
    if let Some(model) = cli.model.as_deref() {
        spec.agent.model = Some(model.to_string());
    }
    if let Some(profile) = cli.tools.as_deref() {
        spec.tools.profile = Some(profile.to_string());
    }
    if let Some(preamble) = cli.preamble.as_deref() {
        spec.agent.preamble = Some(preamble.to_string());
    }
    spec.validate(None)?;
    Ok(spec)
}

/// This run's turn and time budgets and tool switches, applied to its spec
/// and execution settings; returns the wall-clock budget a run without a
/// human runs under.
///
/// `--max-agent-turns` (AGE-440) beats a team's (leader) budget, which beats
/// the spec's own `budget.max_agent_turns`; a run without a human never
/// takes the persisted cap (see [`unattended_run_limits`]). The resolved cap
/// is written back to the spec, since `AgentBuildContext::from_spec` applies
/// the spec's budget over these settings.
pub(crate) fn apply_run_limits(
    cli: &Cli,
    team: Option<&chatty_core::services::team::Team>,
    spec: &mut chatty_core::agent_spec::AgentSpec,
    execution_settings: &mut chatty_core::settings::models::ExecutionSettingsModel,
) -> Result<Option<std::time::Duration>> {
    let declared_turns = team
        .and_then(|t| t.file.max_agent_turns)
        .or(spec.budget.max_agent_turns);
    let unattended = cli.headless || cli.pipe || cli.participant_fd.is_some();
    let (turns, max_duration) = if unattended {
        let (turns, duration) = unattended_run_limits(
            cli.max_agent_turns,
            declared_turns,
            cli.max_duration.or(spec.max_duration()),
        );
        (Some(turns), duration)
    } else {
        (cli.max_agent_turns.or(declared_turns), None)
    };
    if let Some(turns) = turns {
        execution_settings.max_agent_turns = turns;
        spec.budget.max_agent_turns = Some(turns);
    }

    apply_tool_overrides(execution_settings, &cli.enable, &cli.disable)?;
    if !cli.only.is_empty() {
        apply_tool_only(execution_settings, &cli.only)?;
    }
    #[cfg(feature = "browser")]
    if cli.browser {
        execution_settings.browser_enabled = true;
        execution_settings.browser_no_sandbox |= cli.browser_no_sandbox;
    }
    if let Some(tool_loading) = cli.tool_loading {
        execution_settings.tool_loading = tool_loading;
    }
    if cli.no_memory_auto_recall {
        execution_settings.memory_auto_recall = false;
    }
    if cli.no_memory_auto_extract {
        execution_settings.memory_auto_extract = false;
    }
    if cli.auto_approve {
        use chatty_tool_api::execution_types::ApprovalMode;
        execution_settings.approval_mode = ApprovalMode::AutoApproveAll;
    }
    Ok(max_duration)
}

pub(crate) fn resolve_model(query: Option<&str>, models: &ModelsModel) -> Result<ModelConfig> {
    let all_models = models.models();

    if all_models.is_empty() {
        bail!(
            "No models configured. Please configure a model in Chatty's settings first \
             (run the desktop app or edit the config files)."
        );
    }

    // Exact id, then case-insensitive name, then a substring of the model
    // identifier; without --model, the model marked default in the desktop
    // settings UI (the only place the marker can be set — falling straight
    // through to list order here meant the TUI silently ignored it, #583),
    // else the first. The rule lives in chatty-core because the broker
    // meters a worker on the endpoint of the model this will pick for it
    // (ADR-0011 C10).
    if let Some(config) = resolve_model_query(all_models, query) {
        return Ok(config.clone());
    }

    bail!(
        "Model '{}' not found. Available models:\n{}",
        query.unwrap_or_default(),
        all_models
            .iter()
            .map(|m| format!("  - {} ({})", m.name, m.id))
            .collect::<Vec<_>>()
            .join("\n")
    );
}

pub(crate) fn apply_tool_overrides(
    settings: &mut chatty_core::settings::models::ExecutionSettingsModel,
    enable: &[String],
    disable: &[String],
) -> Result<()> {
    for name in enable {
        set_tool_group(settings, name, true)
            .with_context(|| "invalid name in --enable".to_string())?;
    }
    for name in disable {
        set_tool_group(settings, name, false)
            .with_context(|| "invalid name in --disable".to_string())?;
    }
    Ok(())
}

/// Strict allow-list: turn every known group off, then turn on exactly the
/// ones named in `only`. Unlike --enable/--disable, which adjust the
/// persisted defaults, this ignores them entirely for the groups it manages.
pub(crate) fn apply_tool_only(
    settings: &mut chatty_core::settings::models::ExecutionSettingsModel,
    only: &[String],
) -> Result<()> {
    for group in ALL_TOOL_GROUPS {
        set_tool_group(settings, group, false)
            .expect("ALL_TOOL_GROUPS entries are always valid group names");
    }
    for name in only {
        set_tool_group(settings, name, true)
            .with_context(|| "invalid name in --only".to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tool_override_tests {
    use super::{apply_tool_only, apply_tool_overrides};
    use chatty_core::settings::models::ExecutionSettingsModel;

    #[test]
    fn enable_ask_user_turns_the_group_on() {
        let mut settings = ExecutionSettingsModel {
            ask_user_enabled: false,
            ..Default::default()
        };
        apply_tool_overrides(&mut settings, &["ask-user".to_string()], &[]).unwrap();
        assert!(settings.ask_user_enabled);
    }

    #[test]
    fn disable_ask_user_turns_the_group_off() {
        let mut settings = ExecutionSettingsModel::default();
        assert!(settings.ask_user_enabled);
        apply_tool_overrides(&mut settings, &[], &["ask-user".to_string()]).unwrap();
        assert!(!settings.ask_user_enabled);
    }

    #[test]
    fn unknown_enable_name_is_a_hard_error() {
        let mut settings = ExecutionSettingsModel::default();
        let err = format!(
            "{:#}",
            apply_tool_overrides(&mut settings, &["not-a-group".to_string()], &[]).unwrap_err()
        );
        assert!(err.contains("not-a-group"), "error was: {err}");
    }

    #[test]
    fn unknown_disable_name_is_a_hard_error() {
        let mut settings = ExecutionSettingsModel::default();
        let err = format!(
            "{:#}",
            apply_tool_overrides(&mut settings, &[], &["not-a-group".to_string()]).unwrap_err()
        );
        assert!(err.contains("not-a-group"), "error was: {err}");
    }

    #[test]
    fn docker_exec_enable_implies_code_exec() {
        let mut settings = ExecutionSettingsModel::default();
        assert!(!settings.execute_code_enabled);
        apply_tool_overrides(&mut settings, &["docker-exec".to_string()], &[]).unwrap();
        assert!(settings.execute_code_enabled);
        assert!(settings.docker_code_execution_enabled);
    }

    #[test]
    fn only_turns_off_every_group_not_named() {
        // A permissive baseline: --only must still cut it down.
        let mut settings = ExecutionSettingsModel {
            git_enabled: true,
            browser_enabled: true,
            ..Default::default()
        };
        assert!(settings.filesystem_read_enabled); // on by default

        apply_tool_only(&mut settings, &["fs-read".to_string()]).unwrap();

        assert!(settings.filesystem_read_enabled);
        assert!(!settings.filesystem_write_enabled);
        assert!(!settings.fetch_enabled);
        assert!(!settings.git_enabled);
        assert!(!settings.enabled);
        assert!(!settings.ask_user_enabled);
    }

    /// The Harbor benchmark adapter starts every run with
    /// `--enable shell,fs-read,fs-write,git,code-exec --disable ask_user`;
    /// with unknown names a hard error, the underscore spelling must still
    /// resolve or every benchmark run dies at startup.
    #[test]
    fn harbor_adapter_argv_parses_and_turns_ask_user_off() {
        use clap::Parser;
        let cli = super::Cli::try_parse_from([
            "chatty-tui",
            "--headless",
            "--enable",
            "shell,fs-read,fs-write,git,code-exec",
            "--disable",
            "ask_user",
        ])
        .unwrap();
        let mut settings = ExecutionSettingsModel::default();
        apply_tool_overrides(&mut settings, &cli.enable, &cli.disable).unwrap();
        assert!(!settings.ask_user_enabled);
        assert!(settings.enabled && settings.git_enabled && settings.execute_code_enabled);
    }

    #[test]
    fn group_names_accept_underscores_case_tool_names_and_stray_commas() {
        let mut settings = ExecutionSettingsModel {
            ask_user_enabled: true,
            ..Default::default()
        };
        apply_tool_overrides(
            &mut settings,
            &[
                " Shell_Execute".to_string(),
                "execute_code".to_string(),
                "FS_WRITE".to_string(),
                String::new(),
            ],
            &["ask_user".to_string()],
        )
        .unwrap();
        assert!(settings.enabled);
        assert!(settings.execute_code_enabled);
        assert!(settings.filesystem_write_enabled);
        assert!(!settings.ask_user_enabled);
    }

    /// `terminal` (or the tool's own name) turns `terminal_access` on, and
    /// `--only` turns it off like every other group.
    #[test]
    fn terminal_group_toggles_terminal_access() {
        let mut settings = ExecutionSettingsModel::default();
        assert!(!settings.terminal_access);
        apply_tool_overrides(&mut settings, &["terminal".to_string()], &[]).unwrap();
        assert!(settings.terminal_access);
        apply_tool_overrides(&mut settings, &[], &["terminal_read".to_string()]).unwrap();
        assert!(!settings.terminal_access);

        settings.terminal_access = true;
        apply_tool_only(&mut settings, &["shell".to_string()]).unwrap();
        assert!(!settings.terminal_access);
    }

    #[test]
    fn only_rejects_an_unknown_name() {
        let mut settings = ExecutionSettingsModel::default();
        let err = format!(
            "{:#}",
            apply_tool_only(&mut settings, &["not-a-group".to_string()]).unwrap_err()
        );
        assert!(err.contains("not-a-group"), "error was: {err}");
    }
}

/// A headless run's time budget when neither --max-duration nor a turn cap
/// is given.
pub(crate) const DEFAULT_UNATTENDED_MAX_DURATION: std::time::Duration =
    std::time::Duration::from_secs(30 * 60);

/// The turn cap and time budget of a run without a human: the turn cap is
/// `--max-agent-turns`, else the team's budget, else none (`0`) -- never the
/// persisted interactive setting. The time budget is `--max-duration`, else
/// [`DEFAULT_UNATTENDED_MAX_DURATION`] when the run has no turn cap (none
/// given, or an explicit `0`), so no unattended run is unbounded; with a
/// cap and no --max-duration the run keeps its old, cap-only shape.
pub(crate) fn unattended_run_limits(
    turns_flag: Option<u32>,
    team_turns: Option<u32>,
    duration_flag: Option<std::time::Duration>,
) -> (u32, Option<std::time::Duration>) {
    let turns = turns_flag.or(team_turns).unwrap_or(0);
    let duration = duration_flag.or((turns == 0).then_some(DEFAULT_UNATTENDED_MAX_DURATION));
    (turns, duration)
}

#[cfg(test)]
mod resolve_model_tests {
    use super::{Cli, DEFAULT_UNATTENDED_MAX_DURATION, resolve_model, unattended_run_limits};
    use chatty_core::services::turn_budget::parse_duration;
    use chatty_core::settings::models::ModelsModel;
    use chatty_core::settings::models::models_store::ModelConfig;
    use chatty_core::settings::models::providers_store::ProviderType;
    use clap::Parser;

    fn store(ids: &[&str]) -> ModelsModel {
        let mut store = ModelsModel::new();
        for id in ids {
            store.add_model(ModelConfig::new(
                id.to_string(),
                id.to_string(),
                ProviderType::OpenRouter,
                format!("vendor/{id}"),
            ));
        }
        store
    }

    fn cli(args: &[&str]) -> Cli {
        let mut argv = vec!["chatty-tui"];
        argv.extend_from_slice(args);
        Cli::parse_from(argv)
    }

    /// #583: the marker is set in the desktop settings UI, and the TUI used
    /// to fall straight through to list order and ignore it.
    #[test]
    fn no_model_flag_prefers_the_marked_default_over_list_order() {
        let mut models = store(&["first", "second"]);
        assert!(models.set_default("second"));

        let resolved = resolve_model(cli(&[]).model.as_deref(), &models).expect("a model resolves");

        assert_eq!(resolved.id, "second");
    }

    #[test]
    fn no_model_flag_and_no_marker_still_takes_the_first_model() {
        let models = store(&["first", "second"]);

        let resolved = resolve_model(cli(&[]).model.as_deref(), &models).expect("a model resolves");

        assert_eq!(resolved.id, "first");
    }

    /// An explicit --model is the user speaking about this session; it wins
    /// over the persisted marker.
    #[test]
    fn an_explicit_model_flag_beats_the_marked_default() {
        let mut models = store(&["first", "second"]);
        assert!(models.set_default("second"));

        let resolved = resolve_model(cli(&["--model", "first"]).model.as_deref(), &models)
            .expect("a model resolves");

        assert_eq!(resolved.id, "first");
    }

    #[test]
    fn no_models_configured_is_an_error() {
        assert!(resolve_model(cli(&[]).model.as_deref(), &ModelsModel::new()).is_err());
    }

    /// AGE-1136: `--derive-single <team>` stands alone, as `--install-team` does.
    #[test]
    fn derive_single_takes_a_team_and_excludes_a_run() {
        let cli = Cli::try_parse_from(["chatty-tui", "--derive-single", "data-analysis"])
            .expect("--derive-single parses");
        assert_eq!(cli.derive_single.as_deref(), Some("data-analysis"));
        // Every flag that only shapes a run would be ignored: refused.
        for other in [
            vec!["--headless"],
            vec!["-m", "hi"],
            vec!["--team", "crosscheck"],
            vec!["--model", "m"],
            vec!["--usage-file", "/tmp/u.json"],
            vec!["--max-duration", "5m"],
            vec!["--max-agent-turns", "3"],
            vec!["--tools", "coder"],
            vec!["--auto-approve"],
            vec!["--openai-compat-url", "http://x"],
            vec!["--think", "true"],
        ] {
            let mut args = vec!["chatty-tui", "--derive-single", "data-analysis"];
            args.extend(other.iter().copied());
            assert!(Cli::try_parse_from(args).is_err(), "{other:?}");
        }
        // The workspace is where the team is looked up, so it is allowed.
        assert!(
            Cli::try_parse_from(["chatty-tui", "--derive-single", "x", "--workspace", "."]).is_ok()
        );
    }

    #[test]
    fn memory_recall_and_extraction_are_on_unless_a_run_turns_them_off() {
        let mut spec = chatty_core::agent_spec::AgentSpec::named("x");
        let plain = cli(&["--headless", "-m", "hi"]);
        let mut settings = chatty_core::settings::models::ExecutionSettingsModel::default();
        super::apply_run_limits(&plain, None, &mut spec, &mut settings).unwrap();
        assert!(settings.memory_auto_recall && settings.memory_auto_extract);
        let off = cli(&[
            "--headless",
            "-m",
            "hi",
            "--no-memory-auto-recall",
            "--no-memory-auto-extract",
        ]);
        let mut settings = chatty_core::settings::models::ExecutionSettingsModel::default();
        super::apply_run_limits(&off, None, &mut spec, &mut settings).unwrap();
        assert!(!settings.memory_auto_recall && !settings.memory_auto_extract);
    }

    #[test]
    fn max_duration_accepts_seconds_and_unit_suffixes() {
        let secs = |s: &str| parse_duration(s).map(|d| d.as_secs());
        assert_eq!(secs("90"), Ok(90));
        assert_eq!(secs("45s"), Ok(45));
        assert_eq!(secs("30m"), Ok(1800));
        assert_eq!(secs("2h"), Ok(7200));
        assert_eq!(secs("1h30m"), Ok(5400));
        for bad in ["", "0", "0m", "m", "1h30", "10x", "-5", "1.5h"] {
            assert!(parse_duration(bad).is_err(), "{bad:?} should be refused");
        }
        let cli = cli(&["--headless", "-m", "hi", "--max-duration", "30m"]);
        assert_eq!(cli.max_duration, Some(std::time::Duration::from_secs(1800)));
    }

    #[test]
    fn usage_file_is_optional_and_takes_a_path() {
        assert_eq!(cli(&["--headless", "-m", "hi"]).usage_file, None);
        let cli = cli(&["--headless", "-m", "hi", "--usage-file", "/tmp/u.json"]);
        assert_eq!(
            cli.usage_file,
            Some(std::path::PathBuf::from("/tmp/u.json"))
        );
    }

    /// AGE-650: `--restore` and `--save-conversation` are headless-only.
    #[test]
    fn restore_and_save_conversation_are_headless_only() {
        for flag in ["--restore", "--save-conversation"] {
            let parsed = cli(&["--headless", "-m", "hi", flag, "/tmp/c.json"]);
            assert!(parsed.restore.is_some() || parsed.save_conversation.is_some());
            for argv in [
                vec!["chatty-tui", flag, "/tmp/c.json"],
                vec!["chatty-tui", "--pipe", flag, "/tmp/c.json"],
                vec!["chatty-tui", "--headless", "--pipe", flag, "/tmp/c.json"],
            ] {
                assert!(Cli::try_parse_from(&argv).is_err(), "{argv:?}");
            }
        }
    }

    /// A run without a human: a given cap keeps the old cap-only shape;
    /// with no cap (none given, or `0`) it gets a time budget,
    /// whatever the persisted setting says.
    #[test]
    fn unattended_runs_get_a_turn_cap_or_a_time_budget() {
        let thirty = DEFAULT_UNATTENDED_MAX_DURATION;
        let hour = std::time::Duration::from_secs(3600);
        assert_eq!(unattended_run_limits(None, None, None), (0, Some(thirty)));
        assert_eq!(unattended_run_limits(Some(50), None, None), (50, None));
        // An explicit `0` (flag or team) is no cap, never no bound at all.
        assert_eq!(
            unattended_run_limits(Some(0), None, None),
            (0, Some(thirty))
        );
        assert_eq!(
            unattended_run_limits(None, Some(0), None),
            (0, Some(thirty))
        );
        assert_eq!(
            unattended_run_limits(Some(0), Some(40), None),
            (0, Some(thirty))
        );
        assert_eq!(unattended_run_limits(None, Some(40), None), (40, None));
        assert_eq!(unattended_run_limits(Some(50), Some(40), None), (50, None));
        assert_eq!(
            unattended_run_limits(None, None, Some(hour)),
            (0, Some(hour))
        );
        assert_eq!(
            unattended_run_limits(Some(20), None, Some(hour)),
            (20, Some(hour))
        );
    }

    /// AGE-440: unset leaves `execution_settings.max_agent_turns` at
    /// whatever it already was (the persisted default, or a team's), and an
    /// explicit flag replaces it — the same shape `main` applies it in,
    /// after `--team`'s own budget.
    #[test]
    fn max_agent_turns_flag_overrides_execution_settings_when_set() {
        let mut execution_settings =
            chatty_core::settings::models::ExecutionSettingsModel::default();
        let before = execution_settings.max_agent_turns;

        if let Some(turns) = cli(&[]).max_agent_turns {
            execution_settings.max_agent_turns = turns;
        }
        assert_eq!(
            execution_settings.max_agent_turns, before,
            "no flag must not change the default"
        );

        if let Some(turns) = cli(&["--max-agent-turns", "30"]).max_agent_turns {
            execution_settings.max_agent_turns = turns;
        }
        assert_eq!(execution_settings.max_agent_turns, 30);
    }

    /// AGE-455: unset leaves a resolved model's `extra_params` untouched (the
    /// provider default applies), and an explicit `--think` writes the same
    /// `extra_params.think` field `ollama_think`/`openai_compat_think` read —
    /// the override `main` applies right after `resolve_model`.
    #[test]
    fn think_flag_overrides_model_extra_params_when_set() {
        let models = store(&["first"]);

        let mut model =
            resolve_model(cli(&[]).model.as_deref(), &models).expect("a model resolves");
        if let Some(think) = cli(&[]).think {
            model
                .extra_params
                .insert("think".to_string(), think.to_string());
        }
        assert_eq!(
            model.extra_params.get("think"),
            None,
            "no flag must not set it"
        );

        let mut model =
            resolve_model(cli(&[]).model.as_deref(), &models).expect("a model resolves");
        if let Some(think) = cli(&["--think", "false"]).think {
            model
                .extra_params
                .insert("think".to_string(), think.to_string());
        }
        assert_eq!(
            model.extra_params.get("think").map(String::as_str),
            Some("false")
        );
    }
}
