mod acp;
mod app;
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
#[cfg(test)]
mod spec_golden;
#[cfg(test)]
mod team_fixture;
mod ui;

use anyhow::{Context, Result, bail};
use chatty_core::services::McpService;
use chatty_core::settings::models::ModelsModel;
pub(crate) use chatty_core::settings::models::execution_settings::{
    TOOL_GROUPS as ALL_TOOL_GROUPS, VALID_TOOL_GROUPS, set_tool_group, tool_group_enabled,
};
use chatty_core::settings::models::models_store::{ModelConfig, resolve_model_query};
use chatty_core::settings::models::providers_store::{ProviderConfig, ProviderType};
use clap::{Parser, Subcommand, ValueEnum};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::{info, warn};

use engine::{ChatEngine, ChatEngineConfig};
use events::AppEvent;

pub(crate) const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Parser)]
#[command(
    name = "chatty-tui",
    version,
    about = "Terminal chat interface for Chatty — chat with LLMs from your terminal",
    long_about = "\
Terminal chat interface for Chatty — chat with LLMs from your terminal.

chatty-tui provides four operating modes:

  INTERACTIVE (default):  Full TUI with message history, streaming responses,
                          tool approval prompts, and inline model/tool switching.
                          Keybindings: Enter=send, Ctrl+C=stop/quit, Ctrl+Q=quit,
                          y/n=approve/deny tool calls. Slash commands: /model,
                          /tools, /modules, /add-dir, /agent, /clear(/new), /compact,
                           /context, /copy, /update, /cwd(/cd), /send-to-cloud,
                           /continue-here,
                           /conversations, /open.

  HEADLESS (--headless):  Send a single message via --message, print the full
                          response to stdout, then exit. Useful for scripting
                          and automation. Requires --message.

  PIPE (--pipe):          Read input from stdin, send it as a message, print
                          the response to stdout. Works with shell pipes:
                          echo \"explain this\" | chatty-tui --pipe

  ACP (acp):              Serve the Agent Client Protocol on stdin/stdout, so
                          an editor such as Zed or VS Code (through an ACP
                          extension) can run chatty as its agent.
                          Global flags go before the subcommand:
                          chatty-tui --model claude-3.5-sonnet acp

PREREQUISITES:
  Providers and models must be configured first. chatty-tui reads settings from
  the shared Chatty config directory (~/.config/chatty/ or platform equivalent).
  Run the Chatty desktop app once to configure providers and API keys, or edit
  the JSON config files directly.

TOOL GROUPS:
  The LLM can use built-in tools during conversations. Each tool group can be
  enabled or disabled at launch with --enable/--disable, or toggled at runtime
  with the /tools command. Available groups:

    shell        Shell command execution (run commands, read env vars)
    fs-read      Read files, list directories, glob, search, PDF/Excel reading
    fs-write     Write, delete, move files, apply diffs, Excel writing
    fetch        HTTP GET requests (zero-config web access)
    git          Git operations (status, diff, log, add, branch, commit)
    code-exec    Expose the execute_code tool (Monty-backed Python fast path)
    docker-exec  Allow Docker fallback for execute_code (requires Docker)
    ask-user     Allow the model to ask the user a clarifying question
    terminal     Let the model read your tmux panes (read-only, terminal_read)

  Names are case-insensitive, `_` works for `-` (ask_user, fs_read), and an
  unknown name is an error.

  Defaults come from the persisted Chatty execution settings. CLI flags override
  those defaults for the session. --only replaces the defaults outright with a
  strict allow-list instead of adding to or subtracting from them.

EXAMPLES:
  chatty-tui                                     # Interactive, default model
  chatty-tui --model claude-3.5-sonnet           # Use a specific model
  chatty-tui --ollama                            # Auto-discover local Ollama models
  chatty-tui --ollama --model llama3.2           # Use a specific Ollama model
  chatty-tui --openai-compat-url http://localhost:8000  # Connect to vllm/llama.cpp
  chatty-tui --enable git,shell --disable fetch   # Custom tool set
  chatty-tui --only fs-read,fs-write              # Strict allow-list
  chatty-tui --headless -m \"What is Rust?\"        # One-shot query
  cat src/main.rs | chatty-tui --pipe             # Pipe file contents as input"
)]
struct Cli {
    /// Select which LLM model to use for the conversation.
    ///
    /// Accepts a model ID, display name, or partial model identifier.
    /// Matching is tried in this order: exact ID, case-insensitive name,
    /// substring match on model identifier. If omitted, uses the model marked
    /// default in the desktop app's model list (the first configured model
    /// when none is). On mismatch, lists all available models.
    #[arg(long, value_name = "MODEL")]
    model: Option<String>,

    /// Run in headless mode: send one message and print the response to stdout.
    ///
    /// Requires --message (-m). No TUI is displayed. The process exits after
    /// the response completes. Exit code 0 on success, non-zero on error.
    /// Logging is suppressed to keep stdout clean.
    #[arg(long)]
    headless: bool,

    /// The message to send in headless mode.
    ///
    /// Only used with --headless. The message is sent as the user prompt
    /// and the full LLM response is printed to stdout.
    #[arg(short, long, value_name = "TEXT")]
    message: Option<String>,

    /// Run in pipe mode: read stdin as the message, print the response to stdout.
    ///
    /// Reads all of stdin until EOF, sends it as the user prompt, and prints
    /// the LLM response to stdout. Useful for shell pipelines:
    ///   cat file.rs | chatty-tui --pipe
    ///   echo "summarize this" | chatty-tui --pipe
    /// Logging is suppressed to keep stdout clean.
    #[arg(long)]
    pipe: bool,

    /// Enable specific tool groups for this session (comma-separated).
    ///
    /// Overrides the persisted Chatty execution settings. Multiple groups
    /// can be specified as a comma-separated list. Valid tool group names:
    ///   shell, fs-read, fs-write, fetch, git, code-exec, docker-exec, ask-user
    ///
    /// An unknown name is a hard error, not a warning.
    ///
    /// Example: --enable shell,git,fetch
    #[arg(long, value_delimiter = ',', value_name = "GROUPS")]
    enable: Vec<String>,

    /// Disable specific tool groups for this session (comma-separated).
    ///
    /// Overrides the persisted Chatty execution settings. Same valid group
    /// names as --enable. Applied after --enable, so if a group appears in
    /// both, it will be disabled. An unknown name is a hard error.
    ///
    /// Example: --disable fetch,docker-exec
    #[arg(long, value_delimiter = ',', value_name = "GROUPS")]
    disable: Vec<String>,

    /// Run with exactly these tool groups and no others (comma-separated
    /// strict allow-list). Same group names as --enable/--disable. Unlike
    /// --enable, which adds to the persisted defaults, --only ignores them:
    /// every unnamed group is turned off. Applied after --enable/--disable
    /// (which are otherwise unaffected — --only just replaces their effect
    /// for the groups it manages) and before --tools/--tool-loading.
    ///
    /// It covers the groups listed under TOOL GROUPS only; tools outside
    /// them (web search, memory, browser, MCP servers) keep following their
    /// own settings. Use --tools <profile> to narrow by tool name.
    ///
    /// Example: --only fs-read,fs-write
    #[arg(long, value_delimiter = ',', value_name = "GROUPS")]
    only: Vec<String>,

    /// Turn the built-in browser tools on for this session (browser_navigate,
    /// browser_snapshot, browser_click, ...). Only in a build with the
    /// `browser` cargo feature. Needs a workspace: screenshots are written
    /// there. The first use downloads a pinned Chrome unless one is installed
    /// or CHATTY_CHROME names one.
    #[cfg(feature = "browser")]
    #[arg(long)]
    browser: bool,

    /// Launch the browser's Chrome with --no-sandbox, for a container whose
    /// user cannot start Chrome's own sandbox (root in Docker). The container
    /// is the sandbox then; never use it on a desktop.
    #[cfg(feature = "browser")]
    #[arg(long, requires = "browser")]
    browser_no_sandbox: bool,

    /// How the model is offered its tools: `all` (default) sends every
    /// enabled tool's schema with every request; `dynamic` sends a small
    /// core — shell_execute, read_file, write_file, apply_diff, search_code,
    /// glob_search, the todo plan — plus `load_tools`, with which the model
    /// loads a group (web, git, files, documents, data, ...) when the task
    /// needs it. A loaded group stays loaded. Overrides the persisted
    /// setting for this session; valid with --headless, --pipe and the
    /// interactive TUI.
    ///
    /// Example: --tool-loading dynamic
    #[arg(long, value_name = "MODE")]
    tool_loading: Option<chatty_core::settings::models::ToolLoading>,

    /// Run with a named tool profile: an allowlist of tool *names*.
    ///
    /// Where --enable/--disable work on tool groups, a profile is the whole
    /// tool set of a role (ADR-0011 C11) — anything it does not name is
    /// dropped, MCP tools included. It only ever removes tools: a profile
    /// cannot turn a group back on that the settings switched off.
    /// Valid profiles: coordinator, coder, reviewer, typesetter, web-researcher.
    ///
    /// Applied after --enable/--disable, and it wins over both.
    ///
    /// Example: --tools reviewer
    #[arg(long, value_name = "PROFILE")]
    tools: Option<String>,

    /// Standing instructions for this process's role, appended to the system
    /// prompt after the base preamble (ADR-0011 C11).
    ///
    /// Beats the preamble of the agent spec this process runs as.
    ///
    /// Example: --preamble "You are the reviewer. Never edit the tree."
    #[arg(long, value_name = "TEXT")]
    preamble: Option<String>,

    /// Override this process's turn budget, replacing the persisted
    /// `execution_settings.max_agent_turns` for this run. `0` is no cap.
    ///
    /// A run without a human (--headless, --pipe, a participant) ignores the
    /// persisted value: it runs under this flag, else a team's budget, else
    /// no turn cap and a --max-duration budget.
    ///
    /// Applied after `--team` and the agent spec's own `budget`, so it wins
    /// over both.
    ///
    /// Example: --max-agent-turns 30
    #[arg(long, value_name = "N")]
    max_agent_turns: Option<u32>,

    /// Wall-clock budget of a run without a human (--headless, --pipe, a
    /// participant): seconds, or numbers with `s`, `m` or `h` (`90`, `30m`,
    /// `1h30m`). From 85 % of it on, tool results tell the model how much
    /// time is left; once it is spent the model answers with tools
    /// disabled, and a pass that overruns it is stopped for that answer.
    ///
    /// Defaults to 30m when the run has no turn cap (no --max-agent-turns
    /// or team budget, or an explicit 0). Ignored by the interactive TUI,
    /// which has Stop.
    ///
    /// Example: --max-duration 2h
    #[arg(long, value_name = "DURATION", value_parser = chatty_core::services::turn_budget::parse_duration)]
    max_duration: Option<std::time::Duration>,

    /// For this run only, do not put memory hits in front of the model
    /// (the memory bench's arms). Memory itself stays on.
    #[arg(long)]
    no_memory_auto_recall: bool,

    /// For this run only, do not extract facts after each turn (the memory
    /// bench's arms). Memory itself stays on.
    #[arg(long)]
    no_memory_auto_extract: bool,

    /// Write what a --headless or --pipe run spent to PATH as one JSON
    /// object, for scripts that compare runs. stdout, stderr and the exit
    /// code do not change.
    ///
    /// Written when the run ends — completed, out of time, failed, or
    /// interrupted by SIGINT/SIGTERM/SIGHUP — and rewritten after every
    /// model call while it runs, through a temporary file and a rename so
    /// a reader never sees half of it. Fields (schema 1): schema,
    /// input_tokens (cached included), output_tokens (reasoning included),
    /// cache_read_tokens, cache_write_tokens, reasoning_tokens (null when
    /// the provider reported none), model_calls, tool_calls,
    /// tool_calls_failed, turns, follow_up_passes, duration_ms, exit
    /// (running | completed | deadline | error | cancelled), model.
    ///
    /// Example: --usage-file /tmp/run-usage.json
    #[arg(long, value_name = "PATH")]
    usage_file: Option<std::path::PathBuf>,

    /// Start a --headless run from a saved conversation instead of an empty
    /// one: PATH holds the JSON array of messages a worker's captured
    /// conversation carries (RC-0), as --save-conversation writes it. The
    /// --message is the next turn on that history.
    ///
    /// Used by the resume spike (harbor-chatty `experiments/resume-spike/`, AGE-650).
    ///
    /// Example: --restore /tmp/first/conversation.json
    #[arg(long, value_name = "PATH", requires = "headless", conflicts_with_all = ["pipe", "participant_fd"])]
    restore: Option<std::path::PathBuf>,

    /// Write a --headless run's whole conversation to PATH when it ends, as
    /// the JSON array of messages --restore reads. A restore file, not an
    /// analysis export; for analysis use --export-atif.
    ///
    /// Example: --save-conversation /tmp/first/conversation.json
    #[arg(long, value_name = "PATH", requires = "headless", conflicts_with_all = ["pipe", "participant_fd"])]
    save_conversation: Option<std::path::PathBuf>,

    /// Write a --headless run's conversation to PATH as ATIF when it ends,
    /// also when it fails or is stopped. `-` writes to stdout.
    ///
    /// Example: --export-atif /tmp/run.atif.json
    #[arg(long, value_name = "PATH", requires = "headless", conflicts_with_all = ["pipe", "participant_fd"])]
    export_atif: Option<std::path::PathBuf>,

    /// Export the saved conversation with this id as ATIF and exit.
    ///
    /// Example: --export 3f2a... --out /tmp/c.atif.json
    #[arg(long, value_name = "CONVERSATION_ID", conflicts_with_all = ["headless", "pipe", "participant_fd"])]
    export: Option<String>,

    /// Where --export writes (default: the exports directory; `-` is stdout).
    #[arg(long, value_name = "PATH", requires = "export")]
    out: Option<std::path::PathBuf>,

    /// Auto-approve all tool executions without prompting.
    ///
    /// Skips the y/n approval prompt for shell commands, file writes,
    /// git operations, and all other tool calls. Useful for scripting,
    /// automation, and AI agent workflows where human confirmation is
    /// not needed. Use with caution — the LLM will be able to execute
    /// any enabled tool without user review.
    #[arg(long)]
    auto_approve: bool,

    /// Connect to a local Ollama instance and auto-discover models.
    ///
    /// No pre-configuration needed — chatty-tui queries the Ollama API
    /// to discover available models and starts immediately. Combine with
    /// --model to pick a specific Ollama model.
    ///
    /// Examples:
    ///   chatty-tui --ollama
    ///   chatty-tui --ollama --model llama3.2
    ///   chatty-tui --ollama http://remote:11434
    #[arg(long, value_name = "URL", default_missing_value = "http://localhost:11434", num_args = 0..=1)]
    ollama: Option<String>,

    /// Connect to any OpenAI-compatible server (vllm, llama.cpp, LM Studio, etc.)
    /// and auto-discover models via /v1/models.
    ///
    /// No pre-configuration needed — just point chatty-tui at your server.
    /// Combine with --model to pick a specific model and --api-key if auth
    /// is required.
    ///
    /// Examples:
    ///   chatty-tui --openai-compat-url http://localhost:8000
    ///   chatty-tui --openai-compat-url http://localhost:8000 --model my-model
    ///   chatty-tui --openai-compat-url https://api.example.com --api-key sk-...
    #[arg(long, value_name = "URL")]
    openai_compat_url: Option<String>,

    /// API key for the OpenAI-compatible server (used with --openai-compat-url).
    ///
    /// Some servers (e.g. hosted vllm endpoints) require an API key.
    /// For servers that don't need auth, this can be omitted.
    #[arg(long, value_name = "KEY")]
    api_key: Option<String>,

    /// Force a reasoning model's extended-thinking mode on or off for this
    /// session, overriding any persisted model config (AGE-455).
    ///
    /// Ollama gets the request's top-level `think` field (the same switch
    /// AGE-400 wired up via a persisted `extra_params.think`); OpenAI-compat
    /// servers with a reasoning parser (e.g. vLLM's `--reasoning-parser`) get
    /// `chat_template_kwargs.enable_thinking`. Works with a bare
    /// `--openai-compat-url`/`--ollama` session — no `~/.config/chatty/`
    /// directory required. Omit to leave the provider's default behavior
    /// untouched.
    ///
    /// Example: --think false
    #[arg(long, value_name = "BOOL")]
    think: Option<bool>,

    /// Workspace root for this session, overriding the persisted setting.
    ///
    /// Every filesystem, shell and git tool resolves paths against this root.
    /// Without it a process falls back to the shared `execution_settings.json`
    /// value, which is why parallel sub-agents all wrote one tree (AGE-314);
    /// a worker is given its own `git worktree` through this flag.
    ///
    /// Example: --workspace /repo/.chatty/worktrees/w1
    #[arg(long, value_name = "DIR")]
    workspace: Option<String>,

    /// Run as a worker of the broker that spawned this process, over the
    /// connection it handed over on this inherited descriptor.
    ///
    /// The broker made the connection (a socket pair), so it already knows
    /// who is on it: the process says hello, learns its name from the
    /// broker's welcome, waits for one delegated task, runs it, and reports
    /// its progress and result over the connection rather than on stderr
    /// (ADR-0011 / AGE-301, ADR-0020). Implies the headless turn loop;
    /// `--message` is not used, the prompt arrives from the broker. The
    /// descriptor is made close-on-exec before anything else runs, so no
    /// shell or tool this worker starts inherits it. Unix only; set by the
    /// broker, not by hand.
    ///
    /// Example: --participant-fd 3
    #[arg(long, value_name = "FD", hide = true)]
    participant_fd: Option<i32>,

    /// Run this leader's own broker, so it can delegate to `local-agent`.
    ///
    /// Starts a protocol gateway on an ephemeral port and a participant
    /// socket next to it, and offers a `local-agent` virtual worker
    /// (ADR-0011 C2) that `invoke_agent`/`list_agents` can reach — the same
    /// wiring the desktop's module settings turn on, minus the WASM module
    /// runtime. Valid with --headless, --pipe and the interactive TUI.
    /// A worker is a `chatty-tui` process next to this one, working in the
    /// same workspace; a team with `"isolate": true` in a git repository
    /// gives each worker its own `git worktree`, as on the desktop
    /// (AGE-822). Unix only.
    ///
    /// Only a root process starts a broker (ADR-0020, BI-5): inside a
    /// worker (--participant-fd) this means "use my connection", which a
    /// worker does anyway, and starts nothing.
    #[arg(long)]
    broker: bool,

    /// Run as the leader of a team directory (ADR-0011 C13): `teams/<ID>/`
    /// holds `team.json` — the leader's agent spec, the roster's spec names,
    /// the verification command, the skill and the turn budget — and the
    /// `SKILL.md` beside it (AGE-614).
    ///
    /// Implies --broker. The roster replaces module settings'
    /// `virtual_agents` for this run (nothing is written back), this process
    /// runs as the leader's spec (--model / --tools / --preamble still beat
    /// it), `max_agent_turns` replaces the persisted budget, and the first turn opens with
    /// "read_skill <skill> and follow it". Searched in
    /// `<workspace>/.chatty/teams/`, then the platform data directory's
    /// `chatty/teams/`, then the presets compiled in. Experimental presets
    /// are not listed; they run when named by their exact id.
    /// Valid with --headless, --pipe and the interactive TUI.
    ///
    /// Example: --team my-team --headless -m "Why did revenue fall in orders.csv?"
    #[arg(long, value_name = "ID")]
    team: Option<String>,

    /// Whether a --headless --team leader that resumes an earlier session's
    /// task starts from a resume brief (AGE-922): `auto` (default) or `off`.
    ///
    /// Every headless leader keeps a session record in
    /// `<workspace>/.chatty/team-state/<team>.json` (excluded from git):
    /// how it ended, the end of its answer and its unfinished todos. With
    /// `auto`, a leader that finds one opens its first turn, before the
    /// task, with a few lines of facts: the checked-out branch, uncommitted
    /// paths, branches not merged into main/master, that record, and the
    /// instruction to finish open work before starting anything new. A
    /// first run has no record and gets nothing. `off` skips the brief; the
    /// record is still written.
    ///
    /// Example: --team devteam --headless --resume-brief off -m "…"
    #[arg(long, value_name = "MODE", default_value = "auto", requires = "team")]
    resume_brief: ResumeBriefMode,

    /// Run as an agent spec (AGE-614): `<NAME>.toml` in
    /// `<workspace>/.chatty/agents/`, then the platform data directory's
    /// `chatty/agents/`, then the presets compiled in.
    ///
    /// The spec gives this process its model, tool profile, disabled tool
    /// groups, preamble, skills and budgets; --model, --tools, --preamble,
    /// --max-agent-turns and --max-duration still beat it. Implies nothing
    /// else — not --broker, not --team.
    ///
    /// Example: --agent reviewer --headless -m "Check report.md against data.csv"
    #[arg(long, value_name = "NAME", conflicts_with_all = ["team", "agent_json"])]
    agent: Option<String>,

    /// An agent spec as JSON: how a broker hands a delegated worker the spec
    /// it runs as. Otherwise exactly --agent.
    #[arg(long, value_name = "JSON", hide = true, conflicts_with = "team")]
    agent_json: Option<String>,

    /// The model the delegating agent chose for this worker (ADR-0123): set
    /// by the local runner from the task. Applied to the spec through
    /// `choose_model` (a pinned spec keeps its own), and beaten by an
    /// explicit --model.
    #[arg(long, value_name = "MODEL", hide = true)]
    requested_model: Option<String>,

    /// Install a published team from the Hive marketplace, then exit
    /// (MK-T1): the leader's spec and its members', each signature-checked
    /// against the trusted registry root, and every plugin they lock at its
    /// exact version and hash. The specs go to the data directory's
    /// `chatty/agents/`, so the leader joins the roster. Installing again
    /// updates to the given (default: latest) version. Needs a Hive
    /// sign-in; paid teams are refused for now.
    ///
    /// Example: --install-team payments-lead@1.0.0
    #[arg(long, value_name = "NAME[@VERSION]", conflicts_with_all = ["headless", "pipe", "participant_fd", "team", "agent"])]
    install_team: Option<String>,

    /// Print the single agent derived from team ID as an agent spec in
    /// JSON, then exit (TD-1, AGE-1136): the team's tools, strongest
    /// model and summed budget, and no one to delegate to. It is what
    /// `--agent-json` takes, so a benchmark harness can run a team's
    /// baseline without writing it. The team is looked up as for `--team`
    /// (`--workspace` first, then the data directory, then the presets);
    /// models resolve against the saved models, and no role is priced.
    ///
    /// Example: --derive-single data-analysis
    #[arg(long, value_name = "TEAM", conflicts_with_all = [
        "headless", "pipe", "participant_fd", "team", "agent", "agent_json", "install_team",
        "message", "model", "enable", "disable", "only", "tool_loading", "tools", "preamble",
        "max_agent_turns", "max_duration", "usage_file", "restore", "save_conversation",
        "export_atif", "export", "out", "auto_approve", "ollama", "openai_compat_url",
        "api_key", "think", "broker",
    ])]
    derive_single: Option<String>,

    #[command(subcommand)]
    command: Option<Command>,
}

/// `--resume-brief` (AGE-922).
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum ResumeBriefMode {
    /// Brief a leader whose workspace holds an earlier session's record.
    Auto,
    /// Never brief.
    Off,
}

#[derive(Subcommand, Debug, PartialEq, Eq)]
enum Command {
    /// Serve the Agent Client Protocol (ACP) on stdin/stdout.
    ///
    /// For editors that run an external agent over ACP, such as Zed, or VS
    /// Code through an ACP extension: each ACP session is a conversation
    /// rooted at the editor's project directory, tool approvals are asked
    /// through the editor, and the model's ask_user tool is off. Logs go
    /// to stderr. Flags such as --model and --auto-approve go before `acp`.
    Acp,
    /// Sign in to Hive as the TUI.
    ///
    /// Prompts for the email and password (the password without echo) and
    /// keeps the TUI's own sign-in, separate from the desktop's.
    Login,
}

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

/// Read the session record an earlier leader of `team` left in `workspace`
/// and, under `--resume-brief auto`, open the first turn with the brief built
/// from it and the workspace's git facts; then mark this session as running
/// and have the runner record its end (AGE-922).
async fn start_session_record(
    engine: &mut headless::HeadlessRunner,
    team: &str,
    workspace: &Path,
    mode: ResumeBriefMode,
) {
    use chatty_core::services::resume_brief::{
        SessionRecord, load_record, render_resume_brief, snapshot_workspace, store_record,
    };
    if mode == ResumeBriefMode::Auto
        && let Some(previous) = load_record(workspace, team)
    {
        let snapshot = snapshot_workspace(workspace).await;
        engine.set_resume_brief(render_resume_brief(snapshot.as_ref(), &previous));
        eprintln!("Resuming team {team}: the first turn opens with a resume brief.");
    }
    if let Err(error) = store_record(workspace, team, &SessionRecord::started()).await {
        eprintln!("session record: {error:#}");
    }
    engine.set_session_record(workspace.to_path_buf(), team.to_string());
}

/// Whether this process starts a broker: a root run with `--broker` or
/// `--team`. Only a root process starts one (ADR-0020, BI-5); inside a
/// worker `--broker` means "use my connection", which it does anyway.
fn starts_a_broker(cli: &Cli) -> bool {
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
fn run_spec(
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
fn apply_run_limits(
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

/// Load all deferred services concurrently (MCP, memory, user secrets, search settings).
async fn load_deferred_services(
    execution_settings: &chatty_core::settings::models::ExecutionSettingsModel,
) -> (
    Vec<(String, String)>,
    Option<McpService>,
    Option<chatty_core::services::MemoryService>,
    Option<chatty_core::settings::models::search_settings::SearchSettingsModel>,
) {
    let memory_enabled = execution_settings.memory_enabled;
    tokio::join!(
        async {
            match chatty_core::user_secrets_repository().load().await {
                Ok(secrets) => secrets.as_env_pairs(),
                Err(e) => {
                    eprintln!("warning: user secrets not loaded: {e}");
                    vec![]
                }
            }
        },
        start_mcp_servers(),
        async {
            if !memory_enabled {
                info!("Agent memory disabled by settings");
                return None;
            }
            let Some(data_dir) = chatty_core::services::memory_service::memory_data_dir() else {
                warn!("Could not determine data directory for agent memory");
                return None;
            };
            match chatty_core::services::MemoryService::open_or_create(&data_dir).await {
                Ok(service) => {
                    info!("Agent memory service initialized");
                    start_memory_sync(&service, &data_dir).await;
                    Some(service)
                }
                Err(e) => {
                    warn!(error = ?e, "Failed to initialize agent memory service");
                    None
                }
            }
        },
        async {
            match chatty_core::search_settings_repository().load().await {
                Ok(settings) => Some(settings),
                Err(e) => {
                    // Loud, like the user secrets above: without them a
                    // configured provider is silently replaced by the
                    // keyless engines (AGE-1293). A fixed message: a parse
                    // error can quote a value from the file, such as a key
                    // pasted into the wrong field.
                    let _ = e;
                    eprintln!(
                        "warning: search_settings.json in the chatty config directory could not be read or parsed; searching keyless"
                    );
                    tracing::warn!("Failed to load search settings, using None");
                    None
                }
            }
        },
    )
}

/// Keep the memory in step with Hive in the background, when signed in. Signed
/// out, nothing changes: no loop, no sidecar, no request (AGE-2543). The agent
/// factory picks the synced store up from the process-wide install.
async fn start_memory_sync(service: &chatty_core::services::MemoryService, data_dir: &Path) {
    {
        let Some(auth) = hive_auth::signed_in_session().await else {
            return;
        };
        let desktop = chatty_core::hive_settings_repository()
            .load()
            .await
            .unwrap_or_default();
        let hive_url = chatty_core::tui_hive::hive_url(&desktop).to_string();
        let secrets = match chatty_core::user_secrets_repository().load().await {
            Ok(secrets) => secrets
                .as_env_pairs()
                .into_iter()
                .map(|(_, value)| value)
                .collect(),
            Err(_) => Vec::new(),
        };
        let store = chatty_core::memory::mv2::Mv2MemoryStore::new(service.clone())
            .with_saved_secrets(secrets);
        let sync = std::sync::Arc::new(chatty_core::memory::sync::MemorySyncService::with_store(
            store,
            &hive_url,
            Some(auth),
            data_dir,
        ));
        sync.start();
        memory_offer::remember(sync.clone());
        chatty_core::memory::sync::service::install(sync);
        info!("Memory sync with Hive started");
    }
}

/// Initialize embedding service for semantic memory search (if configured).
async fn init_embedding_service(
    execution_settings: &chatty_core::settings::models::ExecutionSettingsModel,
    providers: &[ProviderConfig],
    memory_service: &Option<chatty_core::services::MemoryService>,
) -> Option<chatty_core::services::EmbeddingService> {
    if !execution_settings.embedding_enabled {
        return None;
    }

    let (embed_provider_type, embed_model) = match (
        execution_settings.embedding_provider.as_ref(),
        execution_settings.embedding_model.as_ref(),
    ) {
        (Some(pt), Some(m)) => (pt, m),
        _ => {
            info!("Semantic search enabled but no embedding provider/model configured");
            return None;
        }
    };

    let embed_provider_config = providers
        .iter()
        .find(|p| &p.provider_type == embed_provider_type);
    let api_key = embed_provider_config.and_then(|p| p.api_key.as_deref());
    let base_url = embed_provider_config.and_then(|p| p.base_url.as_deref());

    let is_azure_entra = *embed_provider_type
        == chatty_core::settings::models::providers_store::ProviderType::AzureOpenAI
        && embed_provider_config.map(|p| p.azure_auth_method())
            == Some(chatty_core::settings::models::providers_store::AzureAuthMethod::EntraId);

    let svc = if is_azure_entra {
        chatty_core::services::embedding_service::try_create_azure_entra_embedding_service(
            embed_model,
            base_url,
        )
        .await
    } else {
        chatty_core::services::embedding_service::try_create_embedding_service(
            embed_provider_type,
            embed_model,
            api_key,
            base_url,
        )
    };

    // Enable vector index on memory service if embedding service is available
    if let (Some(embed_svc), Some(mem_svc)) = (&svc, memory_service) {
        if let Err(e) = mem_svc.enable_vec().await {
            warn!(error = ?e, "Failed to enable vector index on memory service");
        } else if let Err(e) = mem_svc.set_vec_model(&embed_svc.model_identifier()).await {
            warn!(error = ?e, "Failed to set vector model — falling back to BM25-only");
        }
    }

    svc
}

fn resolve_model(query: Option<&str>, models: &ModelsModel) -> Result<ModelConfig> {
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

fn apply_tool_overrides(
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
fn apply_tool_only(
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

async fn start_mcp_servers() -> Option<McpService> {
    let mcp_repo = chatty_core::mcp_repository();
    let mut servers = match mcp_repo.load_all().await {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(error = ?e, "Failed to load MCP server configs");
            vec![]
        }
    };

    // Load extensions and ensure the built-in Hive MCP server exists
    let ext_repo = chatty_core::extensions_repository();
    let hive_repo = chatty_core::hive_settings_repository();
    let (ext_result, hive_result) = tokio::join!(ext_repo.load(), hive_repo.load());

    let mut extensions = ext_result.unwrap_or_default();
    // A file that did not load was already reported at startup.
    let hive_settings = hive_result.unwrap_or_default();

    let hive_added = chatty_core::install::ensure_default_hive_mcp(
        hive_settings.registry_url(),
        &mut extensions,
    );
    if hive_added
        && !servers.iter().any(|s| s.name == "hive")
        && let Some(hive) = extensions
            .mcp_server_configs()
            .into_iter()
            .find(|s| s.name == "hive")
    {
        servers.push(hive);
    }
    // Seed the curated catalog of well-known external MCP servers
    // (Hugging Face, Notion, Atlassian, …). Entries default to disabled.
    let curated_added =
        chatty_core::curated_mcp::ensure_curated_mcp_servers(&mut extensions, &mut servers);

    // Merge enabled MCP servers from extensions into the server list
    for ext_server in extensions.mcp_servers() {
        if !servers.iter().any(|s| s.name == ext_server.name) {
            servers.push(ext_server.clone());
        }
    }

    // Persist if we added the default Hive MCP entry or any curated entries
    if hive_added || curated_added {
        if let Err(e) = ext_repo.save(extensions).await {
            tracing::warn!(error = ?e, "Failed to persist seeded MCP extensions");
        }
        if let Err(e) = mcp_repo.save_all(servers.clone()).await {
            tracing::warn!(error = ?e, "Failed to persist MCP servers after seeding defaults");
        }
    }

    let enabled_servers: Vec<_> = servers.into_iter().filter(|s| s.enabled).collect();
    if enabled_servers.is_empty() {
        return None;
    }

    let service = McpService::new();

    let svc = service.clone();
    tokio::spawn(async move {
        if let Err(e) = svc.connect_all(enabled_servers).await {
            tracing::error!(error = ?e, "Failed to connect to MCP servers");
        }
    });

    Some(service)
}

// ---------------------------------------------------------------------------
// Zero-config server discovery (--ollama / --openai-compat-url)
// ---------------------------------------------------------------------------

/// A discovered model from a running server (identifier + display name + vision flag).
struct DiscoveredModel {
    identifier: String,
    display_name: String,
    supports_vision: bool,
}

/// Query a running Ollama instance at `base_url` via `/api/tags` (and `/api/show`
/// for vision detection). Returns an error if Ollama is unreachable.
async fn discover_ollama(base_url: &str) -> Result<Vec<DiscoveredModel>> {
    use chatty_core::settings::providers::ollama::discovery::discover_ollama_models;

    let models = discover_ollama_models(base_url).await.with_context(|| {
        format!(
            "Could not connect to Ollama at {base_url} — is it running?\n\
                 Start it with: ollama serve"
        )
    })?;

    if models.is_empty() {
        bail!(
            "Ollama is running at {base_url} but has no models installed.\n\
             Pull one with: ollama pull llama3.2"
        );
    }

    Ok(models
        .into_iter()
        .map(
            |(identifier, display_name, supports_vision)| DiscoveredModel {
                identifier,
                display_name,
                supports_vision,
            },
        )
        .collect())
}

/// JSON shape returned by the OpenAI-compatible `/v1/models` endpoint
/// (used by vllm, llama.cpp, LM Studio, etc.).
#[derive(serde::Deserialize)]
struct OpenAIModelList {
    data: Vec<OpenAIModelEntry>,
}

#[derive(serde::Deserialize)]
struct OpenAIModelEntry {
    id: String,
}

/// Normalize an `--openai-compat-url` value to the canonical form the
/// OpenRouter-shaped client this injects expects as a provider `base_url`:
/// always ending in `/v1`, with no trailing slash.
///
/// Accepts either `http://host:port` (the flag's documented form) or
/// `http://host:port/v1` (how vllm/llama.cpp document their own base URL) so
/// both discover at the same `/v1/models` endpoint and store the same
/// `base_url` for chat completions (AGE-403).
fn normalize_openai_compat_base_url(url: &str) -> String {
    let trimmed = url.trim_end_matches('/');
    let base = trimmed.strip_suffix("/v1").unwrap_or(trimmed);
    format!("{base}/v1")
}

/// Query an OpenAI-compatible server via `GET {base_url}/models`, where
/// `base_url` is already normalized to end in `/v1`
/// (see [`normalize_openai_compat_base_url`]).
async fn discover_openai_compat(
    base_url: &str,
    api_key: Option<&str>,
) -> Result<Vec<DiscoveredModel>> {
    let url = format!("{base_url}/models");
    let client = chatty_guard::http_client::default_client(15);

    let mut req = client.get(&url);
    if let Some(key) = api_key {
        req = req.bearer_auth(key);
    }

    let resp = req.send().await.with_context(|| {
        format!("Could not connect to OpenAI-compatible server at {base_url} — is it running?")
    })?;

    if !resp.status().is_success() {
        bail!(
            "Server at {} returned HTTP {} when listing models",
            url,
            resp.status()
        );
    }

    let list: OpenAIModelList = resp
        .json()
        .await
        .context("Failed to parse /v1/models response (is this an OpenAI-compatible server?)")?;

    if list.data.is_empty() {
        bail!(
            "Server at {base_url} returned an empty model list.\n\
             Make sure at least one model is loaded."
        );
    }

    Ok(list
        .data
        .into_iter()
        .map(|entry| {
            let display_name = entry.id.clone();
            DiscoveredModel {
                identifier: entry.id,
                display_name,
                supports_vision: false,
            }
        })
        .collect())
}

/// Inject discovered models and a synthetic provider config into the existing
/// provider/model lists. This is ephemeral — nothing is persisted to disk.
fn inject_discovered(
    providers: &mut Vec<ProviderConfig>,
    models_list: &mut Vec<ModelConfig>,
    discovered: Vec<DiscoveredModel>,
    provider_type: ProviderType,
    provider_name: &str,
    base_url: Option<String>,
    api_key: Option<String>,
) {
    // Add a synthetic provider if one of this type doesn't already exist
    if !providers.iter().any(|p| p.provider_type == provider_type) {
        let mut config = ProviderConfig::new(provider_name.to_string(), provider_type.clone());
        config.base_url = base_url.clone();
        config.api_key = api_key;
        providers.push(config);
    } else if let Some(existing) = providers
        .iter_mut()
        .find(|p| p.provider_type == provider_type)
    {
        // Update base_url if the user provided one via CLI
        if let Some(ref url) = base_url {
            existing.base_url = Some(url.clone());
        }
    }

    // Add discovered models that aren't already configured
    let existing_identifiers: std::collections::HashSet<String> = models_list
        .iter()
        .filter(|m| m.provider_type == provider_type)
        .map(|m| m.model_identifier.clone())
        .collect();

    for dm in discovered {
        if existing_identifiers.contains(&dm.identifier) {
            continue;
        }
        let id = format!(
            "cli-{}-{}",
            provider_type
                .display_name()
                .to_lowercase()
                .replace(' ', "-"),
            dm.identifier.replace([':', '/'], "-")
        );
        let mut mc = ModelConfig::new(id, dm.display_name, provider_type.clone(), dm.identifier);
        mc.supports_images = dm.supports_vision;
        models_list.push(mc);
    }
}

/// A headless run's time budget when neither --max-duration nor a turn cap
/// is given.
const DEFAULT_UNATTENDED_MAX_DURATION: std::time::Duration =
    std::time::Duration::from_secs(30 * 60);

/// The turn cap and time budget of a run without a human: the turn cap is
/// `--max-agent-turns`, else the team's budget, else none (`0`) -- never the
/// persisted interactive setting. The time budget is `--max-duration`, else
/// [`DEFAULT_UNATTENDED_MAX_DURATION`] when the run has no turn cap (none
/// given, or an explicit `0`), so no unattended run is unbounded; with a
/// cap and no --max-duration the run keeps its old, cap-only shape.
fn unattended_run_limits(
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

#[cfg(test)]
mod cli_smoke_tests {
    use super::Cli;
    use clap::CommandFactory;
    use clap::Parser;

    /// Replaces the old CI `cargo build -p chatty-tui && ./target/debug/chatty-tui --help`
    /// step. `cargo test` already compiles this crate; a second non-test bin
    /// build was rebuilding for ~15 minutes on GitHub-hosted runners.
    #[test]
    fn help_renders_and_names_core_modes() {
        let help = Cli::command().render_long_help().to_string();
        assert!(help.contains("chatty-tui"), "{help}");
        assert!(help.contains("--headless"), "{help}");
        assert!(help.contains("--pipe"), "{help}");
        assert!(help.contains("--broker"), "{help}");
    }

    /// AGE-696: an experimental preset is named nowhere in `--help`.
    #[test]
    fn experimental_preset_hidden_from_help() {
        use chatty_core::services::team::{PRESETS, TeamFile};
        let help = Cli::command().render_long_help().to_string();
        assert!(help.contains("--team"), "{help}");
        let experimental: Vec<&str> = PRESETS
            .iter()
            .filter(|preset| TeamFile::parse(preset.team_json).unwrap().experimental)
            .map(|preset| preset.id)
            .collect();
        assert!(experimental.contains(&"crosscheck"), "{experimental:?}");
        for id in experimental {
            assert!(!help.contains(id), "{id} is in --help:\n{help}");
        }
    }

    /// AGE-2565: `--browser` exists only in a build with the `browser`
    /// feature, and `--browser-no-sandbox` only together with it.
    #[cfg(feature = "browser")]
    #[test]
    fn browser_flags_parse_and_no_sandbox_needs_browser() {
        let cli = Cli::try_parse_from(["chatty-tui", "--browser", "--browser-no-sandbox"])
            .expect("both flags parse");
        assert!(cli.browser && cli.browser_no_sandbox);
        let cli = Cli::try_parse_from(["chatty-tui", "--browser"]).expect("--browser parses");
        assert!(cli.browser && !cli.browser_no_sandbox);
        assert!(Cli::try_parse_from(["chatty-tui", "--browser-no-sandbox"]).is_err());
    }

    /// AGE-2565: a build without the feature does not know the flag, so a
    /// released chatty-tui's command line is unchanged.
    #[cfg(not(feature = "browser"))]
    #[test]
    fn browser_flag_is_unknown_without_the_feature() {
        assert!(Cli::try_parse_from(["chatty-tui", "--browser"]).is_err());
    }

    /// AGE-696: `--team <exact id>` runs an experimental preset, and its
    /// run says once that it is experimental and where its results are.
    #[test]
    fn experimental_preset_runs_by_exact_id() {
        let cli = Cli::try_parse_from(["chatty-tui", "--team", "crosscheck", "--headless"])
            .expect("--team crosscheck parses");
        let id = cli.team.as_deref().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let team = chatty_core::services::team::load_team(id, Some(workspace.path()), None)
            .expect("an experimental preset loads by its exact id");
        assert_eq!(team.file.leader, "crosscheck-lead");
        let notice = team.experimental_notice().expect("a notice");
        assert_eq!(
            notice,
            "Crosscheck is experimental: see https://boersmamarcel.github.io/chatty2/user/crosscheck.html"
        );
        assert_eq!(notice.lines().count(), 1);
        assert!(chatty_core::services::team::load_team("Crosscheck", None, None).is_err());
    }

    /// AGE-414: `acp` is a subcommand; the global flags come before it.
    #[test]
    fn acp_subcommand_parses_after_global_flags() {
        let cli = Cli::try_parse_from(["chatty-tui", "--model", "m", "--auto-approve", "acp"])
            .expect("acp parses");
        assert_eq!(cli.command, Some(super::Command::Acp));
        assert_eq!(cli.model.as_deref(), Some("m"));
        assert!(
            Cli::try_parse_from(["chatty-tui"])
                .unwrap()
                .command
                .is_none()
        );
    }

    /// AGE-376: `--broker` is valid with `--headless`, `--pipe` and the bare
    /// interactive TUI — clap must not reject any combination.
    #[test]
    fn broker_flag_parses_with_headless_pipe_and_interactive() {
        assert!(Cli::try_parse_from(["chatty-tui", "--broker"]).is_ok());
        assert!(Cli::try_parse_from(["chatty-tui", "--broker", "--headless", "-m", "hi"]).is_ok());
        assert!(Cli::try_parse_from(["chatty-tui", "--broker", "--pipe"]).is_ok());
    }

    /// BI-5: only a root process starts a broker. `--broker` in a worker
    /// is its connection, and starts nothing.
    #[test]
    fn one_broker_per_root_a_worker_with_broker_starts_none() {
        use crate::starts_a_broker;
        let parse = |args: &[&str]| {
            let mut argv = vec!["chatty-tui"];
            argv.extend_from_slice(args);
            Cli::try_parse_from(argv).expect("the flags parse")
        };
        assert!(starts_a_broker(&parse(&[
            "--broker",
            "--headless",
            "-m",
            "hi"
        ])));
        assert!(starts_a_broker(&parse(&["--team", "coder-reviewer"])));
        assert!(!starts_a_broker(&parse(&["--headless", "-m", "hi"])));
        assert!(!starts_a_broker(&parse(&[
            "--broker",
            "--participant-fd",
            "3"
        ])));
    }

    /// AGE-407: `--team <id>` is valid with `--headless`, `--pipe` and the
    /// bare interactive TUI, and needs no `--broker` beside it.
    #[test]
    fn team_flag_parses_with_headless_pipe_and_interactive() {
        let team = |args: &[&str]| {
            let mut argv = vec!["chatty-tui", "--team", "coder-reviewer"];
            argv.extend_from_slice(args);
            Cli::try_parse_from(argv).expect("--team parses")
        };
        assert_eq!(team(&[]).team.as_deref(), Some("coder-reviewer"));
        assert!(
            !team(&[]).broker,
            "--broker is implied at run time, not parsed"
        );
        assert!(team(&["--headless", "-m", "hi"]).headless);
        assert!(team(&["--pipe"]).pipe);
        assert!(Cli::try_parse_from(["chatty-tui", "--team"]).is_err());
    }

    /// AGE-922: `--resume-brief` defaults to `auto` and needs `--team`.
    #[test]
    fn resume_brief_defaults_to_auto_and_needs_a_team() {
        let parsed = Cli::try_parse_from(["chatty-tui", "--headless", "-m", "hi"]).unwrap();
        assert_eq!(parsed.resume_brief, crate::ResumeBriefMode::Auto);
        let parsed =
            Cli::try_parse_from(["chatty-tui", "--team", "devteam", "--resume-brief", "off"])
                .unwrap();
        assert_eq!(parsed.resume_brief, crate::ResumeBriefMode::Off);
        assert!(Cli::try_parse_from(["chatty-tui", "--resume-brief", "off"]).is_err());
        assert!(
            Cli::try_parse_from(["chatty-tui", "--team", "t", "--resume-brief", "maybe"]).is_err()
        );
    }

    /// `--tool-loading all|dynamic`, absent by default so the persisted
    /// setting (default `all`) applies.
    #[test]
    fn tool_loading_flag_parses() {
        use chatty_core::settings::models::ToolLoading;
        let parse = |args: &[&str]| {
            let mut argv = vec!["chatty-tui"];
            argv.extend_from_slice(args);
            Cli::try_parse_from(argv).map(|cli| cli.tool_loading)
        };
        assert_eq!(parse(&[]).unwrap(), None);
        assert_eq!(
            parse(&["--tool-loading", "dynamic", "--headless", "-m", "hi"]).unwrap(),
            Some(ToolLoading::Dynamic)
        );
        assert_eq!(
            parse(&["--tool-loading", "all"]).unwrap(),
            Some(ToolLoading::All)
        );
        assert!(parse(&["--tool-loading", "some"]).is_err());
    }
}

#[cfg(test)]
mod openai_compat_url_tests {
    use super::normalize_openai_compat_base_url;

    /// AGE-403: discovery used to append `/v1/models` to whatever the flag
    /// was given, while the stored provider `base_url` (used for
    /// `/chat/completions`) kept the flag's value unchanged. `--openai-compat-url
    /// http://host:port` (the documented form) and `--openai-compat-url
    /// http://host:port/v1` (how vllm/llama.cpp document their own base URL)
    /// must normalize to the same `.../v1` base — used both as the stored
    /// provider `base_url` and to build the `/v1/models` discovery URL —
    /// or exactly one of the two shapes 404s.
    #[test]
    fn bare_host_and_trailing_v1_normalize_to_the_same_base_url() {
        let bare = normalize_openai_compat_base_url("http://172.17.0.1:11434");
        let with_v1 = normalize_openai_compat_base_url("http://172.17.0.1:11434/v1");

        assert_eq!(bare, with_v1);
        assert_eq!(bare, "http://172.17.0.1:11434/v1");
    }

    /// The same normalized base is what `discover_openai_compat` appends
    /// `/models` to, so the discovery URL must match too.
    #[test]
    fn bare_host_and_trailing_v1_produce_the_same_discovery_url() {
        let bare = normalize_openai_compat_base_url("http://localhost:8000");
        let with_v1 = normalize_openai_compat_base_url("http://localhost:8000/v1");

        let discovery_url_bare = format!("{bare}/models");
        let discovery_url_with_v1 = format!("{with_v1}/models");

        assert_eq!(discovery_url_bare, discovery_url_with_v1);
        assert_eq!(discovery_url_bare, "http://localhost:8000/v1/models");
    }

    /// A trailing slash on either shape must not produce a double slash or
    /// an extra `/v1`.
    #[test]
    fn trailing_slashes_are_tolerated() {
        assert_eq!(
            normalize_openai_compat_base_url("http://localhost:8000/"),
            "http://localhost:8000/v1"
        );
        assert_eq!(
            normalize_openai_compat_base_url("http://localhost:8000/v1/"),
            "http://localhost:8000/v1"
        );
    }
}
