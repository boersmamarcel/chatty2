//! The headless runner: one conversation driven from an `AgentSession`
//! directly, with no terminal state behind it (AGE-196).
//!
//! `--headless` and `--pipe` used to build the interactive `ChatEngine` to
//! run a turn with no terminal attached. This is what they actually need:
//! the session (the turn, the approval stores, the cancel flag), the
//! transcript the answer-file heuristics read tool evidence from, and the
//! event channel `run_headless` drains. Pickers, scroll state and the chat
//! rectangle stay in the engine.
//!
//! A parent that delegated this turn follows it through an
//! [`EventObserver`] — the broker participant's socket (AGE-301). Stderr is
//! the human-readable log and nothing else.

use anyhow::{Context, Result};
use chatty_core::factories::agent_factory::{AgentBuildContext, AgentServices};
use chatty_core::models::TurnOutcome;
use chatty_core::models::clarification_store::ClarificationAnswer;
use chatty_core::models::token_usage::ConversationTokenUsage;
use chatty_core::repositories::ConversationData;
use chatty_core::services::StreamSurface;
use chatty_core::services::handoff::{HandoffContract, HandoffFinisher, HandoffLedger};
use chatty_core::services::run_budget::RunBudget;
use chatty_core::services::spend_gate::LocalSpendGate;
use chatty_core::services::team::Team;
use chatty_core::services::turn_budget::{Deadline, TurnBudget};
use chatty_core::session::{
    AgentSession, AgentSessionConfig, Arrival, Decision, Mailbox, SessionEvent, TurnEnd, TurnInput,
    TurnKind,
};
use chatty_core::settings::models::ExecutionSettingsModel;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::warn;

use super::usage_file::{RunExit, UsageRecorder};
use crate::engine::{ChatEngineConfig, Transcript};
use crate::events::AppEvent;

/// Takes the turn's events as they happen.
///
/// A child running as a broker participant (AGE-301) reports over its
/// socket, where the events are frames rather than text. Without an observer
/// the turn is silent to anyone outside this process — which is what plain
/// `--headless` is: an answer on stdout and a log on stderr.
pub type EventObserver = Arc<dyn Fn(&SessionEvent) + Send + Sync>;

/// Tool turns a follow-up pass gets once the run's `max_agent_turns` is
/// spent, and all a finalization pass ever gets: enough to write the answer
/// file, not to research again. A run spends at most `max_agent_turns` plus
/// this many tool turns across all its passes.
///
/// Six, not four: the finalization prompt allows one quick check before
/// `final_answer`, and that check is usually a script. One failed run of it
/// and its fix, a shell command that writes the answer file (which earns a
/// grace turn to read its output), then `final_answer` is already four, and
/// TurnBudget disables tools after the last. Six leaves one call of slack
/// and still bounds a `--max-agent-turns 50` run at 56.
pub(super) const FINAL_PASS_TOOL_TURNS: usize = 6;

pub struct HeadlessRunner {
    pub session: AgentSession,
    /// The settings the next turn runs under. Headless recovery narrows
    /// `max_agent_turns` between turns, so this is the runner's own copy.
    pub execution_settings: ExecutionSettingsModel,
    pub transcript: Transcript,
    pub is_streaming: bool,
    pub is_ready: bool,
    config: ChatEngineConfig,
    skill_service: chatty_core::services::SkillService,
    event_tx: mpsc::UnboundedSender<AppEvent>,
    event_observer: Option<EventObserver>,
    /// Follow-ups that arrived while a turn was already streaming; sent
    /// once the turn ends (AGE-242 / D3, the mailbox of AGE-482).
    mailbox: Mailbox<String>,
    /// "read_skill <skill> and follow it", prepended to the first human turn
    /// of a `--team` run and then gone (AGE-407).
    pending_first_turn: Option<String>,
    /// The message of the last turn when it ended with nothing to keep and
    /// was rolled back off the history (AGE-243), for a retry to re-send.
    rolled_back_message: Option<String>,
    /// Tool turns (model calls that made tool calls) every pass of this run
    /// has spent so far. `max_agent_turns` is the run's budget, not each
    /// pass's: every follow-up headless sends is a new `stream_prompt`, and
    /// with a fresh budget each one run made 101 tool calls in 76 minutes
    /// under `--max-agent-turns 50`.
    pub(super) tool_turns_spent: usize,
    /// Whether the current model call already counted as a tool turn: a
    /// parallel batch is one turn, the next call starts after its results.
    in_tool_turn: bool,
    /// The next pass is a finalization and gets [`FINAL_PASS_TOOL_TURNS`].
    pub(super) next_pass_is_final: bool,
    /// The run's wall-clock budget (`--max-duration`), started by
    /// `run_headless` when the run begins.
    pub(super) max_duration: Option<std::time::Duration>,
    /// The running clock of that budget, once started.
    pub(super) deadline: Option<Deadline>,
    /// Whether the task asks for an answer file, once `note_task` has seen
    /// it; the agent is built with it (`AgentBuildContext::answer_file`).
    pub(super) answer_file: Option<bool>,
    /// What the run has spent, and the `--usage-file` it goes to.
    pub(super) usage: UsageRecorder,
    /// Where the conversation goes when the run ends
    /// (`--save-conversation`, AGE-650).
    save_conversation: Option<PathBuf>,
    /// `--export-atif` (AGE-860).
    export: Option<PathBuf>,
    /// The last turn's task. A turn's work can outlast its stream: memory
    /// extraction (AGE-2547) runs after the answer. The run waits for it
    /// ([`Self::settle_turn`]) before the process exits.
    turn_task: Option<tokio::task::JoinHandle<()>>,
    /// A `--team` leader's session record (AGE-922): the workspace and the
    /// team id it is kept under, written when the run ends.
    session_record: Option<(PathBuf, String)>,
    /// A `--team` leader whose team names a `report`: every pass's web
    /// calls and bill, for the report's cost footer (AGE-910).
    team_tally: Option<chatty_core::services::team_report::TraceTally>,
    /// The connection a delegated worker's calls travel over (ADR-0020,
    /// BI-4), set before the agent is built.
    fabric_transport: Option<Arc<dyn chatty_fabric::Transport>>,
    /// The role and schema this worker's final answer must match (TD-2,
    /// AGE-693), from its delegated task. `None` for a worker whose team
    /// names no schema for it, and for every other run.
    handoff: Option<HandoffContract>,
    /// Where a `--team` leader's `invoke_agent` records its roles' handoffs,
    /// and what the `--usage-file` reports them from (TD-2). `None` for a
    /// team without `handoffs` and for every other run.
    handoff_ledger: Option<HandoffLedger>,
    /// The owner the broker's `welcome` named, set with `fabric_transport`.
    fabric_owner: Option<String>,
    /// The stderr line for an approval nobody can answer has been printed
    /// (AGE-917); it is printed once per run.
    unanswerable_approval_noted: bool,
    /// What the run has left to hand its callees (DP-3): its turn cap, its
    /// clock, the tool turns and dollars it has spent. Its `invoke_agent`
    /// reads it on every call; a delegated worker's is narrowed by its task.
    pub(super) run_budget: RunBudget,
    /// Tests only: the budget every turn started with, in order.
    #[cfg(test)]
    pub(super) scripted_budgets: Vec<Option<TurnBudget>>,
    /// Tests only: each turn plays the next of these instead of calling the
    /// provider, so `run_headless` can be driven end to end offline.
    #[cfg(test)]
    pub(super) scripted_turns: std::collections::VecDeque<chatty_core::services::Scenario>,
    /// Tests only: the text of every turn started, in order.
    #[cfg(test)]
    pub(super) scripted_inputs: Arc<std::sync::Mutex<Vec<String>>>,
    /// Tests only: the kind of every turn started, in order.
    #[cfg(test)]
    pub(super) scripted_kinds: Arc<std::sync::Mutex<Vec<TurnKind>>>,
    /// Tests only: retry a failed turn at once instead of after the
    /// policy's delay.
    #[cfg(test)]
    pub(super) skip_recovery_delay: bool,
}

impl HeadlessRunner {
    pub fn new(config: ChatEngineConfig, event_tx: mpsc::UnboundedSender<AppEvent>) -> Self {
        let skill_service =
            chatty_core::services::SkillService::new(config.embedding_service.clone());
        let mut session = AgentSession::new(AgentSessionConfig {
            execution_settings: config.execution_settings.clone(),
            surface: StreamSurface::Headless,
            // `run_headless` runs its own loop guard over the events, with
            // the answer-file deadline the session's does not know about.
            loop_guard: false,
        });
        // Delegated lines are priced at the model they name (AGE-682).
        session.set_price_book(config.models.price_book());
        // The agent is built per run, so its rounds are per run: recovery and
        // finalization passes arrive as human turns and must not reset them
        // (AGE-1188).
        session.set_rounds_per_user_turn(false);
        let pending_first_turn = config.team.as_ref().and_then(Team::first_turn_instruction);
        let handoff_ledger = config.team.as_ref().and_then(Team::handoff_ledger);
        let team_tally = config
            .team
            .as_ref()
            .and_then(|team| team.file.report.as_ref())
            .map(|_| Default::default());
        let max_agent_turns = config.execution_settings.max_agent_turns;
        // The spec's per-task `cap_usd` (PL-D2), priced on read at the
        // models each line names (AGE-682).
        let run_budget = RunBudget::new(
            (max_agent_turns > 0).then_some(max_agent_turns),
            LocalSpendGate::new(config.spec.budget.cap_usd, config.models.price_book()),
        );
        Self {
            run_budget,
            session,
            execution_settings: config.execution_settings.clone(),
            transcript: Transcript::new(),
            is_streaming: false,
            is_ready: false,
            config,
            skill_service,
            event_tx,
            event_observer: None,
            mailbox: Mailbox::new(),
            pending_first_turn,
            rolled_back_message: None,
            tool_turns_spent: 0,
            in_tool_turn: false,
            next_pass_is_final: false,
            max_duration: None,
            deadline: None,
            answer_file: None,
            usage: UsageRecorder::default(),
            save_conversation: None,
            export: None,
            turn_task: None,
            session_record: None,
            team_tally,
            fabric_transport: None,
            handoff: None,
            handoff_ledger,
            fabric_owner: None,
            unanswerable_approval_noted: false,
            #[cfg(test)]
            scripted_budgets: Vec::new(),
            #[cfg(test)]
            scripted_turns: Default::default(),
            #[cfg(test)]
            scripted_inputs: Default::default(),
            #[cfg(test)]
            scripted_kinds: Default::default(),
            #[cfg(test)]
            skip_recovery_delay: false,
        }
    }

    /// Give the run a wall-clock budget (`--max-duration`); the clock
    /// starts with the run, not here.
    pub fn set_max_duration(&mut self, budget: Option<std::time::Duration>) {
        self.max_duration = budget;
    }

    /// Record the run's usage into `recorder`, which writes it to the
    /// `--usage-file` as the run goes and when it ends; see
    /// [`super::usage_file`].
    pub fn set_usage_recorder(&mut self, recorder: UsageRecorder) {
        recorder.set_model(self.config.model_config.model_identifier.clone());
        recorder.set_handoff_ledger(self.handoff_ledger.clone());
        self.usage = recorder;
    }

    /// Write the usage file's last object, if the run has one. The first
    /// call wins.
    pub fn finish_usage(&self, exit: RunExit) {
        self.usage.finish(exit);
    }

    /// Tell the runner its task before the agent is built (`--headless
    /// --message`), so `final_answer` only writes an answer file when the
    /// task asks for one — the same test `run_headless` applies.
    pub fn note_task(&mut self, message: &str) {
        self.answer_file = Some(super::answer_file::prompt_requires_answer_file(&[
            message,
            self.role_preamble().unwrap_or_default(),
        ]));
    }

    /// Start the run's clock, if it has a budget.
    pub(super) fn start_clock(&mut self) -> Option<Deadline> {
        self.usage.restart_clock();
        self.deadline = self.max_duration.map(Deadline::starting_now);
        self.run_budget.start_clock(self.max_duration);
        self.deadline
    }

    /// Run under the tighter of this run's own budget and `ceiling`, what a
    /// delegated task's caller left it (DP-3): its turns cap the run's
    /// `max_agent_turns`, its seconds the run's clock, its dollars the
    /// run's spend gate. Before the run starts: the clock starts with the
    /// run.
    pub fn narrow_budget(&mut self, ceiling: &chatty_fabric::Remaining) {
        self.run_budget.narrow(ceiling);
        if let Some(turns) = self.run_budget.turns() {
            self.execution_settings.max_agent_turns = turns;
        }
        if let Some(seconds) = ceiling.seconds {
            let left = std::time::Duration::from_secs(seconds);
            self.max_duration = Some(self.max_duration.map_or(left, |own| own.min(left)));
        }
    }

    /// Send the run's last pass after its time ran out mid-turn: one
    /// tool-free call on the same history, so the model answers with what
    /// it has. Its tool turns count as spent, so the pass has none.
    pub(super) fn send_time_up_pass(&mut self, prompt: String) {
        let Some(input) = self.prepare_send(prompt, TurnKind::ProtocolFollowUp, false) else {
            return;
        };
        let total = self.execution_settings.max_agent_turns as usize;
        self.spawn_turn(TurnInput {
            turn_budget: Some(TurnBudget::run_share(0, total, self.tool_turns_spent)),
            ..input
        });
    }

    /// The handoff contract this worker's task carries (TD-2, AGE-693):
    /// its final answer is checked against it, and sent back once when it
    /// does not match.
    pub fn set_handoff(&mut self, contract: Option<HandoffContract>) {
        self.handoff = contract;
    }

    /// A fresh finisher for one run, when this worker has a contract: it
    /// checks the final answer and sends it back once (AGE-1437).
    pub(super) fn handoff_finisher(&self) -> Option<HandoffFinisher> {
        self.handoff.clone().map(HandoffFinisher::new)
    }

    /// Send the handoff back once (TD-2): the observer — the worker's frame
    /// mapper — sees it as a `FollowUp`, which is how it counts the invalid
    /// answer, and the model gets the errors as a protocol turn.
    pub(super) fn send_handoff_follow_up(&mut self, prompt: String) {
        if let Some(observer) = self.event_observer.as_ref() {
            observer(&SessionEvent::FollowUp(prompt.clone()));
        }
        let Some(input) = self.prepare_send(prompt, TurnKind::ProtocolFollowUp, false) else {
            return;
        };
        self.spawn_turn(input);
    }

    /// Send the turn's events to `observer` as they happen (AGE-301).
    pub fn set_event_observer(&mut self, observer: EventObserver) {
        self.event_observer = Some(observer);
    }

    /// Whether this process leads a `--team` run (AGE-441). A worker never
    /// gets `--team`, so it — like a lone `--headless` agent — is not one.
    pub fn is_team_leader(&self) -> bool {
        self.config.team.is_some()
    }

    /// Whether no human can answer an approval on this run (AGE-917): no
    /// parent follows its events (`event_observer`) and no broker relays its
    /// requests up (`fabric_transport`). A worker's approvals go up to the
    /// root, so only a lone `--headless`/`--pipe` agent or a `--team`
    /// leader is unattended.
    pub(super) fn is_unattended(&self) -> bool {
        self.event_observer.is_none() && self.fabric_transport.is_none()
    }

    /// Say, once per run, that approvals are denied because nobody can give
    /// them. Returns whether it printed.
    pub(super) fn note_unanswerable_approval(&mut self) -> bool {
        if self.unanswerable_approval_noted {
            return false;
        }
        self.unanswerable_approval_noted = true;
        eprintln!(
            "headless: shell commands need approval but nobody can approve; pass --auto-approve \
             or fix the sandbox"
        );
        true
    }

    /// Whether this run is a worker a broker started (`--participant-fd`):
    /// it holds the connection's transport.
    pub fn is_worker(&self) -> bool {
        self.fabric_transport.is_some()
    }

    /// This role's preamble (`--preamble`, or a team leader's/worker's own
    /// declared one), if any. An instruction like "write your answer to
    /// /app/answer.txt" can arrive here instead of in `--message`, which the
    /// answer-file heuristics need to check too (AGE evidence: FinanceAgent
    /// trials that only got the instruction via `--preamble`).
    pub(super) fn role_preamble(&self) -> Option<&str> {
        self.config.spec.agent.preamble.as_deref()
    }

    /// Reach local roles and the broker's directory over `transport` — a
    /// worker's broker-made connection (ADR-0020, BI-4) — and message
    /// `owner`, the name its `welcome` gave the worker's owner, over it
    /// (tree messages). Must come before the agent is built: a worker
    /// connects first, then builds (connect-then-build), so its tools hold
    /// the connection.
    pub fn set_fabric_transport(
        &mut self,
        transport: Arc<dyn chatty_fabric::Transport>,
        owner: String,
    ) {
        self.fabric_transport = Some(transport);
        self.fabric_owner = Some(owner);
    }

    /// Build the agent (with the session's store handles) and its conversation.
    pub async fn init_conversation(&mut self) -> Result<()> {
        let ctx = self.agent_build_context().await?;
        self.session
            .create_conversation(
                uuid::Uuid::new_v4().to_string(),
                "New Chat".to_string(),
                &self.config.model_config,
                &self.config.provider_config,
                ctx,
            )
            .await
            .context("Failed to create conversation")?;
        self.is_ready = true;
        Ok(())
    }

    /// Build the agent and restore its conversation from `path` (`--restore`,
    /// AGE-650): the JSON array of messages a captured conversation carries
    /// (RC-0), which `--save-conversation` writes. The next message is the
    /// next turn on that history.
    pub async fn restore_conversation(&mut self, path: &Path) -> Result<()> {
        let history = std::fs::read_to_string(path)
            .with_context(|| format!("--restore: cannot read {}", path.display()))?;
        chatty_core::models::Conversation::deserialize_history(&history)
            .with_context(|| format!("--restore: {} is not a message array", path.display()))?;
        self.restore_history(history).await
    }

    /// Rebuild the agent on `history`, a captured conversation's message
    /// array as JSON: `--restore`'s file, or a resumed handle's task (RC-3).
    /// The next message is the next turn on that history.
    pub async fn restore_history(&mut self, history: String) -> Result<()> {
        chatty_core::models::Conversation::deserialize_history(&history)
            .context("the conversation to restore is not a message array")?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let data = ConversationData {
            id: uuid::Uuid::new_v4().to_string(),
            title: "Restored".to_string(),
            model_id: self.config.model_config.id.clone(),
            message_history: history,
            system_traces: "[]".to_string(),
            token_usage: serde_json::to_string(&ConversationTokenUsage::new())?,
            attachment_paths: "[]".to_string(),
            message_timestamps: "[]".to_string(),
            message_feedback: "[]".to_string(),
            regeneration_records: "[]".to_string(),
            created_at: now,
            updated_at: now,
            working_dir: None,
            agent_task_snapshot: None,
            sync: None,
            placement: None,
            remote_version: None,
            last_synced_at: None,
            tool_call_count: 0,
            context_tokens: 0,
        };
        let ctx = self.agent_build_context().await?;
        self.session
            .restore_conversation(
                data,
                &self.config.model_config,
                &self.config.provider_config,
                ctx,
            )
            .await
            .context("Failed to restore conversation")?;
        self.is_ready = true;
        Ok(())
    }

    /// Write the whole conversation to `path` when the run ends
    /// (`--save-conversation`, AGE-650).
    pub fn set_save_conversation(&mut self, path: Option<PathBuf>) {
        self.save_conversation = path;
    }

    /// Open the first human turn with `brief` (AGE-922), after the team's
    /// skill instruction and before the task.
    pub fn set_resume_brief(&mut self, brief: String) {
        self.pending_first_turn = Some(match self.pending_first_turn.take() {
            Some(instruction) => format!("{instruction}\n\n{brief}"),
            None => brief,
        });
    }

    /// Keep this `--team` leader's session record under `workspace` for
    /// `team` (AGE-922): written by [`Self::write_session_record`].
    pub fn set_session_record(&mut self, workspace: PathBuf, team: String) {
        self.session_record = Some((workspace, team));
    }

    /// Write the session record, if the run keeps one: how it ended,
    /// `answer`'s tail and the leader's unfinished todos, for the next
    /// session's resume brief.
    pub(super) async fn write_session_record(
        &self,
        outcome: chatty_core::services::resume_brief::SessionOutcome,
        answer: &str,
    ) {
        use chatty_core::services::resume_brief::{SessionRecord, store_record};
        let Some((workspace, team)) = &self.session_record else {
            return;
        };
        let todos = self
            .session
            .conversation()
            .map(|conversation| conversation.agent().task_controller().snapshot().todos)
            .unwrap_or_default();
        let record = SessionRecord::ended(outcome, answer, &todos);
        if let Err(error) = store_record(workspace, team, &record).await {
            eprintln!("session record: {error:#}");
        }
    }

    /// Finish a `--team` leader's report file, when its team names one
    /// (AGE-910): chatty-core's host hook
    /// ([`finish_team_run_in_workspace`](chatty_core::services::team_report::finish_team_run_in_workspace),
    /// AGE-1433) does the citation check against the researchers' notes,
    /// the cost footer naming the search backend, and the partial report
    /// when the team wrote none. Called when the run ends, however it ends.
    ///
    /// Returns the run's answer when the team wrote its report: the
    /// report's opening, then `reply`, the lead's last reply.
    pub(super) fn finish_team_report(
        &self,
        answer: &str,
        reply: &str,
        wall: std::time::Duration,
    ) -> Option<String> {
        use chatty_core::services::team_report::{TeamRunEnd, finish_team_run_in_workspace};
        let (Some((workspace, _)), Some(tally)) = (&self.session_record, &self.team_tally) else {
            return None;
        };
        let team = self.config.team.as_ref()?;
        let relative = team.file.report.as_deref()?;
        let messages = self
            .session
            .conversation()
            .map(|conversation| conversation.messages())
            .unwrap_or_default();
        let end = TeamRunEnd {
            team,
            answer,
            reply,
            messages: &messages,
            tally,
            price_book: Some(self.session.price_book()),
            search_settings: self.config.search_settings.as_ref(),
            wall,
        };
        match finish_team_run_in_workspace(&end, workspace)? {
            Ok((path, done)) => {
                eprintln!("Report: {}", path.display());
                done.answer
            }
            Err(error) => {
                eprintln!("report {relative}: {error:#}");
                None
            }
        }
    }

    /// `--export-atif` (AGE-860).
    pub fn set_export(&mut self, atif: Option<PathBuf>) {
        self.export = atif;
    }

    /// Write the `--export-atif` file, if the run has one. Called when the
    /// run ends, also on failure or stop, so a failed run can be debugged.
    pub(super) fn write_export(&self) {
        let Some(path) = &self.export else {
            return;
        };
        let Some(conversation) = self.session.conversation() else {
            eprintln!("export: the run has no conversation to export");
            return;
        };
        let secrets = crate::export::secret_values(
            &self.config.providers,
            &self.config.provider_config,
            &self.config.user_secrets,
        );
        let result = conversation
            .to_conversation_data()
            .and_then(|data| {
                crate::export::render(&data, Some(&self.config.model_config), &secrets)
            })
            .and_then(|text| crate::export::write(path, &text));
        match result {
            Ok(wrote) => eprintln!("Exported conversation to {wrote}"),
            Err(error) => eprintln!("export: {error:#}"),
        }
    }

    /// Write the conversation's messages to the `--save-conversation` path,
    /// if the run has one: the same JSON array `--restore` reads.
    pub(super) fn save_conversation(&self) -> Result<()> {
        let (Some(path), Some(conversation)) = (
            self.save_conversation.as_deref(),
            self.session.conversation(),
        ) else {
            return Ok(());
        };
        let json = serde_json::to_string(&conversation.messages())?;
        std::fs::write(path, json)
            .with_context(|| format!("--save-conversation: cannot write {}", path.display()))
    }

    /// The agent's build context, with the session's store handles still to
    /// be filled in by the session.
    async fn agent_build_context(&self) -> Result<AgentBuildContext> {
        let mcp_tools = match self.config.mcp_service {
            Some(ref svc) => chatty_core::services::gather_mcp_tools(svc).await,
            None => None,
        };
        let built = AgentBuildContext::from_spec(
            &self.config.spec,
            AgentServices {
                // Ungated: `from_spec` narrows them by the spec, then gates.
                exec_settings: Some(self.execution_settings.clone()),
                user_secrets: self.config.user_secrets.clone(),
                memory_service: self.config.memory_service.clone(),
                skill_service: Some(self.skill_service.clone()),
                search_settings: self.config.search_settings.clone(),
                embedding_service: self.config.embedding_service.clone(),
                lazy_broker: self.config.broker.clone(),
                local_agents: match self.config.team.as_ref() {
                    Some(team) => team.agent_names(),
                    // A named spec (a worker's `--agent-json`, an
                    // `--agent` root) is offered its callers-only members
                    // too; the broker's policy decides (AGE-998).
                    None => self.config.module_settings.local_agent_names(
                        self.execution_settings
                            .workspace_dir
                            .as_deref()
                            .map(std::path::Path::new),
                        self.config.runs_as_spec,
                    ),
                },
                remote_agents: self.config.remote_agents.clone(),
                plugin_host: crate::engine::plugin_host(
                    &self.config.module_settings,
                    &self.config.models,
                    &self.config.providers,
                ),
            },
        )
        .context("the run's agent spec does not build")?;
        Ok(AgentBuildContext {
            mcp_tools,
            team_skill: self.config.team.as_ref().and_then(Team::skill),
            handoff_ledger: self.handoff_ledger.clone(),
            unattended: true,
            answer_file: self.answer_file,
            fabric_transport: self.fabric_transport.clone(),
            fabric_owner: self.fabric_owner.clone(),
            run_budget: Some(self.run_budget.clone()),
            ..built.context
        })
    }

    /// Send a message and start streaming the response. A no-op while a
    /// turn is streaming or before the conversation exists.
    pub fn send_message(&mut self, message: String) {
        self.send_message_as(message, TurnKind::Human);
    }

    /// Send a message of chatty's own (a loop pivot, the late-game deadline,
    /// the announced-step nudge): shown in the transcript like a message
    /// from a person, but a follow-up for the session (AGE-1316).
    pub(super) fn send_shown_follow_up(&mut self, message: String) {
        self.send_message_as(message, TurnKind::ProtocolFollowUp);
    }

    /// Send a message shown in the transcript, with the kind its sender
    /// gives it.
    pub(super) fn send_message_as(&mut self, message: String, kind: TurnKind) {
        let Some(input) = self.prepare_send(message, kind, true) else {
            return;
        };
        self.spawn_turn(input);
    }

    /// The message of the last turn if it ended empty and was rolled back
    /// off the history: a stream error before the model said anything
    /// takes the prompt with it, so a retry must send it again rather than
    /// ask the model to continue.
    pub fn take_rolled_back_message(&mut self) -> Option<String> {
        self.rolled_back_message
            .take()
            .filter(|message| !message.trim().is_empty())
    }

    /// Re-prompt after a stream error. Shown like a user turn but not a
    /// human one: the session's recovery budget resets only on those
    /// (AGE-273).
    pub fn send_recovery_prompt(&mut self, prompt: String) {
        let Some(input) = self.prepare_send(prompt, TurnKind::ProtocolFollowUp, true) else {
            return;
        };
        self.spawn_turn(input);
    }

    /// Inject a protocol / loop-guard follow-up without a user row.
    fn send_protocol_follow_up(&mut self, prompt: String) {
        let Some(input) = self.prepare_send(prompt, TurnKind::ProtocolFollowUp, false) else {
            return;
        };
        self.spawn_turn(input);
    }

    pub(super) fn prepare_send(
        &mut self,
        message: String,
        kind: TurnKind,
        show_in_transcript: bool,
    ) -> Option<TurnInput> {
        if !self.is_ready || self.is_streaming || self.session.conversation().is_none() {
            return None;
        }
        // A `--team` leader's first human turn opens with the skill to
        // follow (AGE-407). Taken only by a human turn, so a protocol
        // follow-up arriving first leaves it for the human turn after.
        let message = match kind {
            TurnKind::Human => match self.pending_first_turn.take() {
                Some(instruction) => format!("{instruction}\n\n{message}"),
                None => message,
            },
            _ => message,
        };
        self.transcript.reset_delegation_row();
        if show_in_transcript {
            self.transcript.push_user(message.clone());
        }
        self.transcript.start_assistant();
        self.is_streaming = true;
        self.session.set_config(AgentSessionConfig {
            execution_settings: self.execution_settings.clone(),
            ..self.session.config().clone()
        });
        let final_pass = std::mem::take(&mut self.next_pass_is_final);
        Some(TurnInput {
            kind,
            turn_budget: Some(self.pass_turn_budget(final_pass)),
            ..TurnInput::text(message)
        })
    }

    /// The budget of the next pass: what is left of the run's
    /// `max_agent_turns`, at least [`FINAL_PASS_TOOL_TURNS`] once the run has
    /// spent any (so a follow-up can still write the answer), never more
    /// than `max_agent_turns + FINAL_PASS_TOOL_TURNS` over the whole run,
    /// and at most [`FINAL_PASS_TOOL_TURNS`] (at least one, for
    /// `final_answer`, even past that ceiling) for a finalization pass. An
    /// uncapped (`0`) run's passes are uncapped too, but a finalization
    /// still gets only [`FINAL_PASS_TOOL_TURNS`]. Every pass carries the
    /// run's clock until it runs out; the passes after that are the run's
    /// last and bounded by their own budgets.
    pub(super) fn pass_turn_budget(&self, final_pass: bool) -> TurnBudget {
        let deadline = self
            .deadline
            .filter(|d| !d.is_past(std::time::Instant::now()));
        let total = self.execution_settings.max_agent_turns as usize;
        if total == 0 {
            let budget = if final_pass {
                TurnBudget::run_share(FINAL_PASS_TOOL_TURNS, 0, self.tool_turns_spent)
            } else {
                TurnBudget::new(0)
            };
            return budget.with_deadline(deadline);
        }
        let spent = self.tool_turns_spent;
        let mut turns = if spent == 0 {
            total
        } else {
            total
                .saturating_sub(spent)
                .max(FINAL_PASS_TOOL_TURNS)
                .min((total + FINAL_PASS_TOOL_TURNS).saturating_sub(spent))
        };
        if final_pass {
            // At least one: a finalization pass exists to call
            // `final_answer`, and with no tool turn it can only answer in
            // text, which writes no answer file. `MAX_FINALIZATION_ATTEMPTS`
            // bounds what this adds past the run's ceiling.
            turns = turns.clamp(1, FINAL_PASS_TOOL_TURNS);
        }
        TurnBudget::run_share(turns, total, spent).with_deadline(deadline)
    }

    /// Whether a follow-up pass would still get a tool turn: an uncapped
    /// run always does, a capped one until it has spent `max_agent_turns`
    /// plus [`FINAL_PASS_TOOL_TURNS`].
    pub(super) fn has_tool_turns_left(&self) -> bool {
        let total = self.execution_settings.max_agent_turns as usize;
        total == 0 || self.tool_turns_spent < total + FINAL_PASS_TOOL_TURNS
    }

    fn spawn_turn(&mut self, input: TurnInput) {
        self.in_tool_turn = false;
        self.session
            .execution_approvals()
            .set_unattended(self.is_unattended());
        #[cfg(test)]
        self.scripted_budgets.push(input.turn_budget);
        #[cfg(test)]
        if let Some(scenario) = self.scripted_turns.pop_front() {
            let text = input
                .contents
                .iter()
                .filter_map(|content| match content {
                    rig_core::completion::message::UserContent::Text(text) => {
                        Some(text.text.clone())
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            self.scripted_inputs.lock().unwrap().push(text);
            self.scripted_kinds.lock().unwrap().push(input.kind.clone());
            self.usage.update(|t| t.turns += 1);
            let turn = self
                .session
                .begin_scripted_turn(input, scenario, self.event_sink())
                .expect("scripted turn starts");
            self.turn_task = Some(tokio::spawn(turn));
            return;
        }
        match self.session.begin_turn(input, self.event_sink()) {
            Ok(turn) => {
                self.usage.update(|t| t.turns += 1);
                self.turn_task = Some(tokio::spawn(turn));
            }
            Err(e) => {
                warn!(error = ?e, "Failed to start the turn");
                self.is_streaming = false;
            }
        }
    }

    /// Wait, at most `limit`, for the last turn's task to finish: the work
    /// it does after its stream (memory extraction, AGE-2547) would be cut
    /// off by the process exiting.
    pub async fn settle_turn(&mut self, limit: std::time::Duration) {
        if let Some(task) = self.turn_task.take()
            && tokio::time::timeout(limit, task).await.is_err()
        {
            warn!("the last turn's work after its answer did not finish in time");
        }
    }

    /// The sink a turn emits into: the event goes to the observer, if a
    /// parent installed one, and then to `run_headless` as an `AppEvent`.
    pub(crate) fn event_sink(&self) -> impl FnMut(SessionEvent) + Send + 'static {
        let event_tx = self.event_tx.clone();
        let observer = self.event_observer.clone();
        move |event| {
            if let Some(observer) = observer.as_ref() {
                observer(&event);
            }
            let _ = event_tx.send(AppEvent::from(event));
        }
    }

    /// Stop the active turn. A blocked `ask_user` never reaches the loop's
    /// cancel check, so its pending request is dropped too.
    pub fn stop_stream(&mut self) {
        self.session.cancel();
        self.session.clarifications().cancel_all();
    }

    /// Fold a stream event into the session and the transcript.
    pub fn handle_event(&mut self, event: AppEvent) {
        match event {
            AppEvent::StreamStarted => self.is_streaming = true,
            AppEvent::TextChunk(text) => {
                self.in_tool_turn = false;
                self.session.append_streaming_text(&text);
                self.transcript.push_text(&text);
            }
            AppEvent::ToolCallStarted { id, name } => {
                if !self.in_tool_turn {
                    self.in_tool_turn = true;
                    self.tool_turns_spent += 1;
                    self.run_budget
                        .set_turns_spent(self.tool_turns_spent as u32);
                }
                self.usage.update(|t| t.tool_calls += 1);
                self.session.note_tool_started(&id, &name);
                self.transcript.tool_started(id, name);
            }
            AppEvent::ToolCallInput { id, arguments } => {
                self.session.note_tool_input(&id, &arguments);
                self.transcript.tool_input(&id, &arguments);
            }
            AppEvent::ToolCallResult { id, result } => {
                self.in_tool_turn = false;
                self.session.note_tool_result(&id, &result);
                self.transcript.tool_result(&id, result);
            }
            AppEvent::ToolCallError { id, error } => {
                self.in_tool_turn = false;
                self.usage.update(|t| t.tool_calls_failed += 1);
                self.session.note_tool_error(&id, &error);
                self.transcript.tool_error(&id, error);
            }
            AppEvent::ApprovalRequested {
                id,
                command,
                is_sandboxed,
                asker,
            } => {
                if self.is_unattended() {
                    self.note_unanswerable_approval();
                }
                self.session
                    .note_approval_requested(&id, &command, is_sandboxed, asker.clone());
                self.transcript
                    .approval_requested(id, command, is_sandboxed, asker);
            }
            AppEvent::ApprovalResolved { id, approved } => {
                self.session.note_approval_resolved(&id, approved);
                self.transcript.approval_resolved(&id, approved);
            }
            AppEvent::ClarificationRequested { id, questions } => {
                self.session.note_clarification_requested(&id, &questions);
                if self.event_observer.is_some() {
                    // A parent is following this turn: the question has gone
                    // up the chain as `input-required`, and the answer comes
                    // back through the participant loop (AGE-306).
                    eprintln!("The agent asked a clarifying question; waiting for the parent.");
                } else if self.is_team_leader() {
                    // A `--team` leader is the top of its own chain: nothing
                    // is attended to relay this to (its own event_observer is
                    // always None — see `is_team_leader`'s doc), whether the
                    // question is the leader's own or one AGE-306 relayed up
                    // from a delegated worker's `ask_user`. `cancel_all()`
                    // would surface as a hard failure of whichever turn asked
                    // (AGE-452), so answer with a default instead of failing.
                    eprintln!(
                        "The agent asked a clarifying question; no human is available in this \
                         headless --team run, answering with a default."
                    );
                    let answers = questions
                        .iter()
                        .map(|q| ClarificationAnswer {
                            id: q.id.clone(),
                            answer: "No human is available to answer this; use your best \
                                     judgment and proceed."
                                .to_string(),
                            custom: true,
                        })
                        .collect();
                    self.session.clarifications().resolve(&id, answers);
                } else {
                    // Nobody can answer in plain headless mode: unblock the
                    // tool now rather than letting it wait out its timeout.
                    eprintln!(
                        "The agent asked a clarifying question; headless mode has no one to answer."
                    );
                    self.session.clarifications().cancel_all();
                }
            }
            AppEvent::ApiCallUsage(call) => {
                // Per model call, not per turn: a pass that stalls or fails
                // never gets its turn's `TokenUsage`, but the calls it made
                // before that still cost what they cost.
                self.usage.update(|t| t.add_call(&call));
                self.usage.checkpoint();
            }
            AppEvent::TokenUsage(usage) => {
                // The run's own spend, at the model it ran on unless the
                // line names one (DP-3).
                let mut line = usage.clone();
                line.model
                    .get_or_insert_with(|| self.config.model_config.model_ref());
                self.run_budget.record([line]);
                self.session.record_turn_usage(usage);
            }
            AppEvent::PluginUsage(usage) => {
                self.run_budget.record([usage.clone()]);
                // Spent inside a tool, on the agent's behalf: the run's
                // spend like a delegated worker's (PL-U2).
                self.usage.update(|t| t.add_delegated(&usage));
                self.usage.checkpoint();
                self.session.note_plugin_usage(usage);
            }
            AppEvent::TurnMessages(messages) => self.session.set_turn_messages(messages),
            // What runs nested under a delegation did, kept for the
            // full-run export (AGE-859).
            AppEvent::SwarmEvent(batch) => self.session.note_swarm_event(&batch),
            AppEvent::Delegation(progress) => {
                if let chatty_core::tools::invoke_agent_tool::InvokeAgentProgress::Finished {
                    usage,
                    ..
                } = &progress
                {
                    for line in usage {
                        self.usage.update(|t| t.add_delegated(line));
                    }
                }
                self.session.note_delegation(&progress);
                let call = self.session.delegation_call();
                let line = crate::engine::helpers::delegation_line(&progress);
                if matches!(
                    progress,
                    chatty_core::tools::invoke_agent_tool::InvokeAgentProgress::Finished { .. }
                ) {
                    self.transcript.delegation_finished(call, line);
                } else {
                    let line = crate::engine::sanitize_progress_line(&line);
                    if !line.is_empty() {
                        self.transcript.delegation_progress(call, line);
                    }
                }
            }
            AppEvent::StreamCompleted => {
                self.transcript.finish_streaming();
                self.finish_turn();
                self.usage.checkpoint();
                self.drain_mailbox(TurnEnd::Completed);
            }
            AppEvent::StreamError(error) => {
                self.transcript.mark_error(&error.to_string());
                self.session.note_turn_error(&error);
                self.finish_turn();
                self.usage.checkpoint();
                self.drain_mailbox(TurnEnd::Error);
            }
            AppEvent::StreamCancelled => {
                self.transcript.mark_cancelled();
                self.finish_turn();
                self.usage.checkpoint();
                self.drain_mailbox(TurnEnd::Cancelled);
            }
            AppEvent::AgentProtocolFollowUp(prompt) => {
                self.transcript
                    .add_system(format!("Agent protocol follow-up: {prompt}"));
                match self
                    .mailbox
                    .arrive(Arrival::FollowUp(prompt), self.is_streaming)
                {
                    Decision::Dispatch(next) => self.send_protocol_follow_up(next.message),
                    Decision::Refused(refusal) => {
                        warn!(%refusal, "Dropping a later agent protocol follow-up");
                    }
                    _ => {}
                }
            }
            // Lifecycle and terminal events are the interactive app's.
            _ => {}
        }
    }

    /// Commit the turn (no trace, no artifacts in headless mode) and reset.
    /// A second call for the same turn is a no-op inside the session.
    fn finish_turn(&mut self) {
        // The turn's trace goes with it: count what the report's footer
        // needs first (AGE-910).
        if let Some(tally) = self.team_tally.as_mut() {
            tally.add_trace(self.session.swarm_trace());
        }
        // Headless has no composer to restore a rolled-back message into;
        // it is kept for `take_rolled_back_message` instead.
        match self.session.finish_turn(None, vec![]) {
            Some(TurnOutcome::DroppedAndRolledBack(message)) => {
                self.rolled_back_message = Some(message);
            }
            Some(TurnOutcome::Persisted) => self.rolled_back_message = None,
            None => {}
        }
        self.is_streaming = false;
        self.session.clarifications().cancel_all();
    }

    /// The turn ended; send whatever the mailbox says is next.
    fn drain_mailbox(&mut self, end: TurnEnd) {
        if let Some(next) = self.mailbox.turn_ended(end) {
            self.send_protocol_follow_up(next.message);
        }
    }
}
