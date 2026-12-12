use super::*;

impl Team {
    /// The module settings this run's broker starts from: `on_disk` with
    /// the roster and the verification command replaced by the team's.
    ///
    /// A copy, never the host's own `ModuleSettingsModel`: chatty-tui's
    /// `/modules` saves that struct back to disk on any change, and a team
    /// is declared for the run, not persisted (the AGE-382 rule).
    pub fn run_module_settings(&self, on_disk: &ModuleSettingsModel) -> ModuleSettingsModel {
        let mut settings = on_disk.clone();
        settings.virtual_agents = self.file.agents.clone();
        settings.team.verification = self.file.verification.clone();
        settings.team.isolate = self.file.isolate;
        settings
    }

    /// The names the run's broker publishes: the roster's, or the one
    /// default worker when the file declares none, as
    /// [`resolve_virtual_agents`](super::virtual_agents::resolve_virtual_agents)
    /// resolves an empty roster. A team never widens to every exposed spec.
    pub fn agent_names(&self) -> Vec<String> {
        if self.file.agents.is_empty() {
            vec![crate::tools::LOCAL_AGENT_NAME.to_string()]
        } else {
            self.file.agents.clone()
        }
    }

    /// The roster's specs for one run. With `model` (`--model`), every
    /// member runs that model, a pinned one included, so one flag moves a
    /// whole team onto one model (AGE-808); without it, each spec keeps its
    /// own `model`, or the roster's default.
    pub fn run_roster(&self, model: Option<&str>) -> Vec<AgentSpec> {
        let mut roster = self.agents.clone();
        if let Some(model) = model {
            for spec in &mut roster {
                spec.agent.model = Some(model.to_string());
            }
        }
        roster
    }

    /// The leader's turn budget for the run, when the file names one.
    /// Execution settings are the run's own copy on every host that reads a
    /// team, so this mutates in place.
    pub fn apply_turn_budget(&self, execution_settings: &mut ExecutionSettingsModel) {
        if let Some(turns) = self.file.max_agent_turns {
            execution_settings.max_agent_turns = turns;
        }
    }

    /// What the leader's `invoke_agent` records this run's handoffs in:
    /// the invalid count per role and the read rules' `handoff_misread`
    /// tag (TD-1's scorecard). `None` for a team without `handoffs`.
    pub fn handoff_ledger(&self) -> Option<handoff::HandoffLedger> {
        (!self.handoffs.is_empty()).then(|| handoff::HandoffLedger::new(self.handoffs.values()))
    }

    /// Who passes the team's work: the file's `verifier`, else every roster
    /// role whose tool profile is `reviewer`, with [`DEFAULT_VERDICTS`]. A
    /// team with neither has no verifier.
    pub fn verifiers(&self) -> Vec<TeamVerifier> {
        if let Some(verifier) = &self.file.verifier {
            return vec![verifier.clone()];
        }
        self.agents
            .iter()
            .filter(|spec| spec.tools.profile.as_deref() == Some("reviewer"))
            .map(|spec| TeamVerifier {
                role: spec.agent.name.clone(),
                verdicts: default_verdicts(),
            })
            .collect()
    }

    /// The skill `read_skill` should serve from this team, when the file
    /// names one and its `SKILL.md` is beside it.
    pub fn skill(&self) -> Option<TeamSkill> {
        Some(TeamSkill {
            name: self.file.skill.clone()?,
            content: self.skill_content.clone()?,
        })
    }

    /// What the leader's first turn starts with: the instruction to read the
    /// team's skill and follow it, and — since a `coordinator` leader has
    /// no shell and can only delegate the check — the verification command
    /// it has to hand a worker. `None` when the file names no skill.
    pub fn first_turn_instruction(&self) -> Option<String> {
        let skill = self.file.skill.as_deref()?;
        let mut text = format!("read_skill {skill} and follow it.");
        if let Some(command) = self.file.verification.as_deref() {
            text.push_str(&format!(" The team's verification command is: `{command}`"));
        }
        Some(text)
    }

    /// One line per agent whose tool profile wants the shell or `git_commit`
    /// while that group is off for it, and one for a verification command
    /// the agents cannot run themselves (AGE-921). A profile only ever
    /// narrows what the settings allow, so a disabled group means the tools
    /// are simply not offered; this is how the operator hears of it before
    /// the first turn. Warning only: nothing about the run changes.
    ///
    /// `settings` are this run's final execution settings (`--enable` and
    /// the rest applied): the leader's `--enable/--disable/--only` are
    /// forwarded to every worker, so they run with the same settings
    /// (AGE-924).
    pub fn tool_gap_warnings(&self, settings: &ExecutionSettingsModel) -> Vec<String> {
        let id = &self.id;
        let mut lines = Vec::new();
        for spec in std::iter::once(&self.leader).chain(self.agents.iter()) {
            let Some(profile) = spec.tools.profile.as_deref().and_then(tool_profile) else {
                continue;
            };
            let off = |group: &str| {
                spec.tools
                    .disable
                    .iter()
                    .any(|disabled| canonical_tool_group(disabled) == group)
            };
            let mut wants = Vec::new();
            let mut gaps = Vec::new();
            if profile.allows("shell_execute") && !off("shell") && !settings.enabled {
                wants.push("shell");
                gaps.push("shell is disabled (execution_settings.enabled=false)");
            }
            if profile.allows("git_commit") && !off("git") && !settings.git_enabled {
                wants.push("git");
                gaps.push("git is disabled (execution_settings.git_enabled=false)");
            }
            if !wants.is_empty() {
                lines.push(format!(
                    "team {id}: {}'s profile '{}' wants {}, but {}; enable with --enable {}",
                    spec.agent.name,
                    profile.name(),
                    wants.join(" and "),
                    gaps.join(" and "),
                    wants.join(","),
                ));
            }
        }
        if !settings.enabled
            && let Some(command) = self.file.verification.as_deref()
        {
            lines.push(format!(
                "team {id}: verification command `{command}` is set, but agents cannot run it \
                 themselves: shell is disabled (execution_settings.enabled=false)"
            ));
        }
        lines
    }

    /// The one line a run of an `experimental` team prints when it starts
    /// (AGE-696); `None` for any other team.
    pub fn experimental_notice(&self) -> Option<String> {
        self.file.experimental.then(|| {
            format!(
                "{} is experimental: see {EXPERIMENTAL_NOTES}",
                self.file.name.as_deref().unwrap_or(&self.id)
            )
        })
    }
}
