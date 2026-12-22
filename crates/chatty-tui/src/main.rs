mod acp;
mod app;
mod bootstrap;
mod cli;
mod discovery;
mod engine;
mod events;
mod export;
mod headless;
mod hive_auth;
mod install_team;
mod memory_offer;
// Participant mode reaches the broker over a Unix socket; there is no Windows
// equivalent yet, and `chatty_protocol_gateway::worker`'s server half is
// `#[cfg(unix)]` too.
#[cfg(unix)]
mod participant;
mod run_config;
#[cfg(test)]
mod spec_golden;
#[cfg(test)]
mod team_fixture;
mod ui;

use anyhow::{Context, Result, bail};
use chatty_core::settings::models::ModelsModel;
pub(crate) use chatty_core::settings::models::execution_settings::{
    TOOL_GROUPS as ALL_TOOL_GROUPS, VALID_TOOL_GROUPS, set_tool_group, tool_group_enabled,
};
use chatty_core::settings::models::models_store::ModelConfig;
use chatty_core::settings::models::providers_store::ProviderType;
use clap::Parser;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::{info, warn};

use discovery::{
    discover_ollama, discover_openai_compat, inject_discovered, normalize_openai_compat_base_url,
    unknown_window_notice,
};
use engine::{ChatEngine, ChatEngineConfig};
use events::AppEvent;

use bootstrap::{init_embedding_service, load_deferred_services, start_session_record};
use cli::{Cli, Command};
#[cfg(test)]
use run_config::apply_tool_overrides;
use run_config::{apply_run_limits, resolve_model, run_spec, starts_a_broker};

pub(crate) const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

#[tokio::main]
async fn main() -> Result<()> {
    // First, before anything can start a process (ADR-0020 invariant 2):
    // the broker's connection must not leak into a shell or tool.
    #[cfg(unix)]
    let sealed = participant::seal_participant_fd(std::env::args_os());
    let cli = Cli::parse();
    #[cfg(unix)]
    sealed?;
    let usage = match cli.usage_file.clone() {
        Some(_) if !(cli.headless || cli.pipe) || cli.participant_fd.is_some() => {
            bail!("--usage-file needs --headless or --pipe");
        }
        path => {
            headless::usage_file::UsageRecorder::new(path, cli.model.clone().unwrap_or_default())
        }
    };
    let result = run(cli, usage.clone()).await;
    // A run that failed before (or while) its runner was built still
    // leaves an `error` object; one that already wrote its last is kept.
    if result.is_err() {
        usage.finish(headless::RunExit::Error);
    }
    result
}

async fn run(cli: Cli, usage: headless::usage_file::UsageRecorder) -> Result<()> {
    let acp_mode = cli.command == Some(Command::Acp);
    if acp_mode && (cli.headless || cli.pipe || cli.participant_fd.is_some()) {
        bail!("acp cannot be combined with --headless, --pipe or --participant-fd");
    }
    if acp_mode && cli.team.is_some() {
        bail!("acp does not support --team yet");
    }

    // Initialize logging
    if acp_mode {
        // ACP: stdout carries the protocol; the client keeps stderr as the
        // agent's log.
        tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::from_default_env()
                    .add_directive(tracing::Level::WARN.into()),
            )
            .with_writer(std::io::stderr)
            .with_ansi(false)
            .init();
    } else if cli.headless || cli.pipe || cli.participant_fd.is_some() {
        // Headless/pipe: suppress all logging to keep stdout clean
    } else {
        // Interactive TUI: log to file to avoid corrupting the terminal
        let log_dir = dirs::data_dir()
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join("chatty");
        std::fs::create_dir_all(&log_dir).ok();
        let log_file = std::fs::File::create(log_dir.join("chatty-tui.log"))
            .unwrap_or_else(|_| std::fs::File::create("/dev/null").unwrap());

        tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::from_default_env()
                    .add_directive(tracing::Level::WARN.into()),
            )
            .with_writer(std::sync::Mutex::new(log_file))
            .with_ansi(false)
            .init();
    }

    // Initialize repositories
    // A run without a human must never wait on the OS keychain (AGE-914); the
    // interactive TUI waits, since an unlock prompt takes longer than any
    // timeout and a fallback would lose the keys it cannot resolve.
    let non_interactive = acp_mode || cli.headless || cli.pipe || cli.participant_fd.is_some();
    chatty_core::init_repositories_with(
        non_interactive.then_some(chatty_secrets::NON_INTERACTIVE_KEYCHAIN_TIMEOUT),
    )
    .context("Failed to initialize settings repositories (is HOME set?)")?;

    if cli.command == Some(Command::Login) {
        return hive_auth::run_login().await;
    }

    if let Some(team) = &cli.install_team {
        return install_team::run(team).await;
    }

    if let Some(id) = &cli.export {
        let repo = chatty_core::repositories::ConversationSqliteRepository::deferred()
            .map_err(|e| anyhow::anyhow!("cannot open the conversation store: {e}"))?;
        let wrote = export::export_saved(&repo, id, cli.out.as_deref()).await?;
        eprintln!("Exported conversation {id} to {wrote}");
        return Ok(());
    }

    // Load providers, models, execution settings, module settings, and A2A agents
    let (
        providers_result,
        models_result,
        exec_settings_result,
        module_settings_result,
        a2a_agents_result,
    ) = tokio::join!(
        chatty_core::provider_repository().load_all(),
        chatty_core::models_repository().load_all(),
        chatty_core::execution_settings_repository().load(),
        chatty_core::module_settings_repository().load(),
        chatty_core::a2a_repository().load_all(),
    );

    let mut providers = providers_result.context("Failed to load providers")?;
    let mut models_list = models_result.context("Failed to load models")?;
    // A settings file that exists but does not parse is an error naming the
    // file, not defaults (shell off) the run then silently works with (AGE-919).
    let mut execution_settings = exec_settings_result
        .map_err(|e| anyhow::anyhow!("Failed to load execution settings: {e}"))?;
    // A module settings file in a shape no longer read (agent objects in
    // `virtual_agents`, AGE-614) is an error to fix, not a default to run.
    let module_settings = module_settings_result.context("Failed to load module settings")?;
    if let Some(id) = &cli.derive_single {
        let workspace = match cli.workspace.as_deref() {
            Some(dir) => std::path::PathBuf::from(dir),
            None => std::env::current_dir().context("Failed to read the current directory")?,
        };
        let team = chatty_core::services::team::load_team(
            id,
            Some(workspace.as_path()),
            dirs::data_dir().as_deref(),
        )
        .with_context(|| format!("--derive-single '{id}' could not be loaded"))?;
        let single = chatty_core::services::team_scorecard::derive_single(
            &team,
            &models_list,
            &chatty_core::models::token_usage::PriceBook::default(),
        );
        println!("{}", single.to_json()?);
        return Ok(());
    }
    let remote_agents = a2a_agents_result.unwrap_or_default();
    // Before any agent is built: every spec plugin call is metered (AGE-837).
    engine::install_plugin_meter(cli.participant_fd.is_none()).await;

    // --ollama / --openai-compat-url: auto-discover models from a running server
    // and inject ephemeral provider + model configs so no pre-configuration is needed.
    if let Some(ref ollama_url) = cli.ollama {
        let discovered = discover_ollama(ollama_url).await?;
        inject_discovered(
            &mut providers,
            &mut models_list,
            discovered,
            ProviderType::Ollama,
            "Ollama (CLI)",
            Some(ollama_url.clone()),
            None,
        );
    }
    if let Some(ref compat_url) = cli.openai_compat_url {
        // AGE-403: accept either `http://host:port` or `http://host:port/v1`
        // and discover/store the same canonical `.../v1` base either way —
        // the OpenRouter-shaped client this injects posts `/chat/completions`
        // under the stored base_url, so it must already end in `/v1`.
        let compat_base_url = normalize_openai_compat_base_url(compat_url);
        let discovered = discover_openai_compat(&compat_base_url, cli.api_key.as_deref()).await?;
        // OpenAI-compatible servers may not require auth, but rig's OpenAI
        // client always needs an API key string. Use a placeholder when none
        // is provided — most local servers (vllm, llama.cpp) ignore it.
        let api_key = match cli.api_key.clone() {
            Some(key) => key,
            None => {
                info!(
                    "No --api-key provided; using placeholder (most local servers don't need auth)"
                );
                "no-key-required".to_string()
            }
        };
        inject_discovered(
            &mut providers,
            &mut models_list,
            discovered,
            ProviderType::OpenRouter,
            "OpenAI-compat (CLI)",
            Some(compat_base_url),
            Some(api_key),
        );
    }

    // `--workspace` overrides the persisted setting, at the same precedence as
    // `--enable` / `--disable` / `--auto-approve`. AGE-314: a sub-agent needs a
    // root of its own, and the settings file is shared with the parent that
    // spawned it, so the flag is the only seam that can separate them.
    if let Some(workspace) = cli.workspace.as_deref() {
        let path = std::path::Path::new(workspace);
        if !path.is_dir() {
            anyhow::bail!("--workspace '{workspace}' is not an existing directory");
        }
        let root = std::fs::canonicalize(path)
            .with_context(|| format!("Failed to resolve --workspace '{workspace}'"))?;
        execution_settings.workspace_dir = Some(root.to_string_lossy().to_string());
    }

    // Default workspace_dir to CWD at launch so tools have an explicit root
    if execution_settings.workspace_dir.is_none()
        && let Ok(cwd) = std::env::current_dir()
    {
        execution_settings.workspace_dir = Some(cwd.to_string_lossy().to_string());
    }

    // --team (AGE-407): the team directory is declared for this run only —
    // its roster and verification go to the broker as a copy of the module
    // settings, so `/modules` still saves exactly what was on disk
    // (AGE-382), and its turn budget to this run's execution settings.
    // Resolved after `--workspace`, since the workspace is the first place
    // a team is looked for.
    let team = match cli.team.as_deref() {
        Some(id) => Some(
            chatty_core::services::team::load_team(
                id,
                execution_settings.workspace_dir.as_deref().map(Path::new),
                dirs::data_dir().as_deref(),
            )
            .with_context(|| format!("--team '{id}' could not be loaded"))?,
        ),
        None => None,
    };
    if let Some(notice) = team.as_ref().and_then(|team| team.experimental_notice()) {
        eprintln!("{notice}");
    }
    let broker_module_settings = match team.as_ref() {
        Some(team) => {
            info!(team = %team.id, source = ?team.source, "Running as a team leader");
            team.run_module_settings(&module_settings)
        }
        None => module_settings.clone(),
    };
    // The spec this process runs as (AGE-614): `--agent`, a worker's
    // `--agent-json`, the team's leader, or a bare one — with the flags
    // that override it applied.
    let mut spec = run_spec(
        &cli,
        team.as_ref(),
        execution_settings.workspace_dir.as_deref().map(Path::new),
    )?;
    let max_duration = apply_run_limits(&cli, team.as_ref(), &mut spec, &mut execution_settings)?;
    // A named spec, not the bare root: offered its callers-only members
    // when no team decides the roster (AGE-998).
    let runs_as_spec = cli.agent.is_some() || cli.agent_json.is_some();
    // AGE-921: an unattended team run says up front which tools its agents
    // expect but the run has off; nobody is there to notice them missing.
    if cli.headless || cli.pipe || cli.participant_fd.is_some() {
        for line in team
            .iter()
            .flat_map(|team| team.tool_gap_warnings(&execution_settings))
        {
            eprintln!("{line}");
        }
    }

    let models = {
        let mut m = ModelsModel::new();
        // Apply default capabilities
        let models_with_defaults: Vec<ModelConfig> = models_list
            .into_iter()
            .map(|mut mc| {
                if !mc.supports_images && !mc.supports_pdf {
                    let (img, pdf) = mc.provider_type.default_capabilities();
                    mc.supports_images = img;
                    mc.supports_pdf = pdf;
                }
                mc
            })
            .collect();
        m.replace_all(models_with_defaults);
        m
    };

    // The team's roster for this run: `--model` runs every member on that
    // model, pinned ones included (AGE-808), as it does the leader.
    let run_roster = team
        .as_ref()
        .map(|team| team.run_roster(cli.model.as_deref()));
    // AGE-808: a pinned model that cannot run fails here, naming the agent,
    // the pin and the override: this process's own spec, and a team's whole
    // roster before any worker is spawned. With `--model` nothing is pinned
    // for this run, and a mistyped flag gets the "not found" list below.
    if cli.model.is_none() {
        chatty_core::services::team::check_model_providers(
            std::iter::once(&spec).chain(run_roster.iter().flatten()),
            models.models(),
            &providers,
        )
        .context("the agents' models cannot run")?;
    }

    // Resolve which model to use: the spec's (--model already applied to
    // it), else the roster's default.
    let mut model_config = resolve_model(spec.agent.model.as_deref(), &models)?;

    // These runs compact their history for the window; nobody is there to
    // notice that it was guessed.
    if (cli.headless || cli.pipe || cli.participant_fd.is_some())
        && let Some(notice) = unknown_window_notice(&model_config)
    {
        eprintln!("{notice}");
    }

    // --think (AGE-455): explicit override of the model's `extra_params.think`
    // switch, so a bare `--openai-compat-url`/`--ollama` session can toggle
    // extended thinking with no persisted config. `ollama_think` and
    // `openai_compat_think` in provider_builder.rs both read this same field.
    if let Some(think) = cli.think {
        model_config
            .extra_params
            .insert("think".to_string(), think.to_string());
    }
    // ... and the spec's own `agent.think` over both (AGE-853): a judge
    // that must not think does not, whatever the run was started with.
    if let Some(think) = spec.agent.think {
        model_config
            .extra_params
            .insert("think".to_string(), think.to_string());
    }

    // Find the provider config for this model
    let provider_config = providers
        .iter()
        .find(|p| p.provider_type == model_config.provider_type)
        .cloned()
        .context(format!(
            "No provider configured for {:?}",
            model_config.provider_type
        ))?;

    info!(
        model = %model_config.name,
        provider = ?model_config.provider_type,
        "Using model"
    );

    // --broker (AGE-376): this leader's own protocol gateway, so
    // `invoke_agent`/`list_agents` can reach its virtual agents —
    // the roster's specs: the team's, else what module settings declare,
    // else `local-agent` and every exposed spec (AGE-377, PL-U5) —
    // the same wiring chatty-gpui's module-settings controller turns on for
    // the desktop. The leader's own provider flags ride along to every
    // worker: a leader configured by `--ollama`/`--openai-compat-url` has
    // no config dir a child could read. Unix only — the participant socket
    // underneath it does not exist elsewhere yet.
    //
    // The broker starts on the first `list_agents`/`invoke_agent` call, not
    // here (BI-2, AGE-634): this only captures what `Broker::start` will
    // need, so nothing is bound and no task is spawned until a delegation
    // actually asks for one.
    // `--team` implies `--broker`: a team is nothing without its workers.
    // A worker never starts one (BI-5): it delegates over its connection.
    let run_broker = starts_a_broker(&cli);
    // The roster's specs: the team's, else the names module settings list,
    // else every exposed spec (PL-U5).
    let broker_agents = match run_roster {
        Some(roster) => roster,
        None if run_broker => chatty_core::agent_spec::load_roster(
            &module_settings.virtual_agents,
            execution_settings.workspace_dir.as_deref().map(Path::new),
        )
        .context("module settings' virtual_agents could not be loaded")?,
        None => Vec::new(),
    };
    // The spec the broker checks the leader's own calls against: a
    // `--team` leader's or an `--agent <spec>` root's. A bare root is the
    // human's own agent and may call anyone it can reach (AGE-745).
    #[cfg(unix)]
    let root_spec = (team.is_some() || cli.agent.is_some()).then(|| spec.clone());
    #[cfg(unix)]
    let broker: Option<Arc<dyn chatty_core::services::lazy_broker::LazyBroker>> =
        run_broker.then(|| {
            Arc::new(participant::broker::PendingBroker::new(
                root_spec.clone(),
                model_config.clone(),
                models.models().to_vec(),
                providers.clone(),
                broker_module_settings.clone(),
                broker_agents.clone(),
                team.as_ref()
                    .map(|team| team.handoffs.clone())
                    .unwrap_or_default(),
                execution_settings.workspace_dir.clone(),
                matches!(
                    execution_settings.approval_mode,
                    chatty_tool_api::execution_types::ApprovalMode::AutoApproveAll
                ),
                // The leader's tool-group flags ride along with its provider
                // flags: a worker reads the settings file itself, so without
                // them `--enable shell` would reach the leader only (AGE-924).
                participant::broker::provider_flags(
                    cli.ollama.as_deref(),
                    cli.openai_compat_url.as_deref(),
                    cli.api_key.as_deref(),
                    cli.think,
                )
                .into_iter()
                .chain(participant::broker::execution_flags(
                    &cli.enable,
                    &cli.disable,
                    &cli.only,
                ))
                .collect(),
            )) as Arc<dyn chatty_core::services::lazy_broker::LazyBroker>
        });
    #[cfg(not(unix))]
    if run_broker {
        bail!("--broker needs a Unix socket, which this platform has not got");
    }
    #[cfg(not(unix))]
    let broker: Option<Arc<dyn chatty_core::services::lazy_broker::LazyBroker>> = None;

    // Create event channel
    let (event_tx, event_rx) = mpsc::unbounded_channel::<AppEvent>();

    // A settings file that did not load is write-protected until it does.
    // Said once, where the user will see it: stderr without a terminal UI, a
    // transcript notice with one (stderr is hidden behind the full screen).
    for notice in
        chatty_core::settings::repositories::secret_json_repository::unloaded_settings_notices()
    {
        if non_interactive {
            eprintln!("chatty: {notice}");
        } else {
            let _ = event_tx.send(AppEvent::Notice(notice));
        }
    }

    // A shell that runs on the host although a sandbox was expected is said
    // once: a stderr line in a headless run, a transcript notice in the TUI.
    // `sandbox_required` fails the run up front instead (AGE-918).
    if execution_settings.enabled {
        if execution_settings.sandbox_required
            && let Some(reason) =
                chatty_core::services::shell_service::ShellSession::sandbox_blocker(
                    execution_settings.network_isolation,
                )
        {
            bail!(
                "{}",
                chatty_core::services::shell_service::sandbox_required_error(&reason)
            );
        }
        if non_interactive {
            chatty_core::services::shell_service::set_sandbox_notice_sink(|notice| {
                eprintln!("{notice}")
            });
        } else {
            let tx = event_tx.clone();
            chatty_core::services::shell_service::set_sandbox_notice_sink(move |notice| {
                let _ = tx.send(AppEvent::Notice(notice));
            });
        }
    }

    // Route based on mode — headless/pipe load all services eagerly (latency
    // doesn't matter for non-interactive use), while the interactive TUI defers
    // heavy services to a background task so the UI appears instantly.
    let participant_mode = cli.participant_fd.is_some();
    let result = if acp_mode {
        // ── ACP: load everything, then serve sessions until stdin closes ──
        let (user_secrets, mcp_service, memory_service, search_settings) =
            load_deferred_services(&execution_settings).await;
        let embedding_service =
            init_embedding_service(&execution_settings, &providers, &memory_service).await;
        acp::run(ChatEngineConfig {
            model_config,
            provider_config,
            execution_settings,
            module_settings,
            broker: broker.clone(),
            models,
            providers,
            mcp_service,
            memory_service,
            search_settings,
            embedding_service,
            user_secrets,
            remote_agents,
            spec: spec.clone(),
            team: None,
            runs_as_spec,
            is_sub_agent: false,
            services_loaded: true,
            surface: chatty_core::services::StreamSurface::InteractiveTui,
        })
        .await
    } else if cli.pipe || cli.headless || participant_mode {
        // ── Headless / pipe / participant: load everything before running ──
        let (user_secrets, mcp_service, memory_service, search_settings) =
            load_deferred_services(&execution_settings).await;

        let embedding_service =
            init_embedding_service(&execution_settings, &providers, &memory_service).await;

        // Headless rides the session directly: no engine, no terminal state
        // (AGE-196).
        let mut engine = headless::HeadlessRunner::new(
            ChatEngineConfig {
                model_config,
                provider_config,
                execution_settings,
                module_settings,
                broker: broker.clone(),
                models,
                providers,
                mcp_service,
                memory_service,
                search_settings,
                embedding_service,
                user_secrets,
                remote_agents,
                spec: spec.clone(),
                team: team.clone(),
                runs_as_spec,
                is_sub_agent: true,
                services_loaded: true,
                surface: chatty_core::services::StreamSurface::Headless,
            },
            event_tx,
        );

        engine.set_max_duration(max_duration);
        engine.set_usage_recorder(usage);
        // A --headless run knows its task before its agent exists; pipe
        // and participant runs read theirs later.
        if cli.headless
            && !cli.pipe
            && !participant_mode
            && let Some(message) = cli.message.as_deref()
        {
            engine.note_task(message);
        }
        // A worker connects before it builds its agent (ADR-0020, BI-4): the
        // broker's welcome comes first, so the agent's `invoke_agent`,
        // `list_agents` and `send_message` hold the connection's transport
        // from the start.
        #[cfg(unix)]
        let participant = match cli.participant_fd {
            Some(fd) => {
                let connection = participant::connect(fd).await?;
                engine.set_fabric_transport(connection.transport(), connection.owner());
                Some(connection)
            }
            None => None,
        };
        match cli.restore.as_deref() {
            Some(path) => engine.restore_conversation(path).await?,
            None => engine.init_conversation().await?,
        }
        engine.set_save_conversation(cli.save_conversation.clone());
        engine.set_export(cli.export_atif.clone());
        // AGE-922: a headless team leader resumes from the record an
        // earlier session left, and leaves one for the next.
        if cli.headless
            && !cli.pipe
            && !participant_mode
            && let (Some(team), Some(workspace)) = (
                team.as_ref(),
                engine.execution_settings.workspace_dir.clone(),
            )
        {
            start_session_record(
                &mut engine,
                &team.id,
                Path::new(&workspace),
                cli.resume_brief,
            )
            .await;
        }
        if let Some(fd) = cli.participant_fd {
            #[cfg(unix)]
            {
                let _ = fd;
                let connection = participant.context("--participant-fd connected above")?;
                participant::run_participant(engine, event_rx, connection).await
            }
            #[cfg(not(unix))]
            {
                // `bail!` would return from `main` and skip the shutdown below;
                // this branch has to hand back an `Err` like every other arm.
                let _ = (fd, event_rx, engine);
                Err(anyhow::anyhow!(
                    "--participant-fd needs a Unix socket, which this platform has not got"
                ))
            }
        } else if cli.pipe {
            headless::run_pipe(engine, event_rx).await
        } else {
            let message = cli
                .message
                .context("--message is required in headless mode")?;
            headless::run_headless(engine, event_rx, message).await
        }
    } else {
        // ── Interactive TUI: start immediately, load services in background ──
        let mut engine = ChatEngine::new(
            ChatEngineConfig {
                model_config,
                provider_config,
                execution_settings: execution_settings.clone(),
                module_settings,
                broker: broker.clone(),
                models,
                providers: providers.clone(),
                mcp_service: None,
                memory_service: None,
                search_settings: None,
                embedding_service: None,
                user_secrets: vec![],
                remote_agents,
                spec,
                team,
                runs_as_spec,
                is_sub_agent: false,
                services_loaded: false,
                surface: chatty_core::services::StreamSurface::InteractiveTui,
            },
            event_tx.clone(),
        );

        // Show TUI first, then init conversation once services arrive.
        // Spawn background tasks for heavy services and git branch detection.
        let memory_enabled = execution_settings.memory_enabled;
        let bg_tx = event_tx.clone();
        tokio::spawn(async move {
            let (user_secrets, mcp_service, memory_service, search_settings) =
                load_deferred_services(&execution_settings).await;

            let embedding_service =
                init_embedding_service(&execution_settings, &providers, &memory_service).await;
            memory_offer::settled();

            let _ = bg_tx.send(AppEvent::ServicesReady(Box::new(
                events::DeferredServices {
                    user_secrets,
                    mcp_service,
                    memory_service,
                    search_settings,
                    embedding_service,
                },
            )));
        });

        // Detect the git branch and its pull request in the background
        // (avoids blocking on subprocess spawn).
        engine.refresh_workspace_context();

        // Start conversation init immediately (without heavy services).
        // It will be re-initialized once ServicesReady arrives with full context.
        engine.spawn_init_conversation();

        // The one-time offer to upload the memories already on this computer
        // (AGE-2544): asked before the first turn, only for a signed-in person
        // with memory on. Counts only, never memory text.
        if memory_offer::may_prompt(false)
            && memory_enabled
            && hive_auth::signed_in_session().await.is_some()
            && let Some(service) = memory_offer::wait_for_service().await
        {
            use std::io::IsTerminal;
            let stdin = std::io::stdin();
            let on_terminal = stdin.is_terminal();
            let mut input = stdin.lock();
            let mut out = std::io::stdout();
            let input: Option<&mut dyn std::io::BufRead> = on_terminal.then_some(&mut input);
            if let Some(run) = memory_offer::ask(&service, true, input, &mut out).await {
                memory_offer::report_when_done(run, event_tx.clone());
            }
        }
        app::run(engine, event_rx).await
    };

    // Stop serving once the turn (or the interactive session) ends; workers
    // already spawned are reaped by the runner's own `Drop`, not by this
    // (Do item 4).
    #[cfg(unix)]
    if let Some(broker) = broker {
        broker.shutdown();
    }

    // The engine (and with it any `SandboxManager`) is gone, but its `Drop`
    // could only spawn a detached cleanup task, which dies with the runtime
    // this function returns into. Sandbox containers run `sleep infinity`
    // with no `--rm`, so tear them down here instead. Headless and
    // participant runs are short-lived and spawned per task, so this is the
    // path that would accumulate containers fastest.
    if let Err(e) = chatty_core::sandbox::shutdown_all().await {
        warn!(error = %e, "Failed to destroy sandbox containers during shutdown");
    }

    // End the background memory sync loop, if one was started.
    chatty_core::memory::sync::service::stop_installed().await;

    result
}
