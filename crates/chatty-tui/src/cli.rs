//! The command line of `chatty-tui`: every flag, the `--resume-brief` mode and the
//! subcommands.

use clap::{Parser, Subcommand, ValueEnum};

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
pub(crate) struct Cli {
    /// Select which LLM model to use for the conversation.
    ///
    /// Accepts a model ID, display name, or partial model identifier.
    /// Matching is tried in this order: exact ID, case-insensitive name,
    /// substring match on model identifier. If omitted, uses the model marked
    /// default in the desktop app's model list (the first configured model
    /// when none is). On mismatch, lists all available models.
    #[arg(long, value_name = "MODEL")]
    pub(crate) model: Option<String>,

    /// Run in headless mode: send one message and print the response to stdout.
    ///
    /// Requires --message (-m). No TUI is displayed. The process exits after
    /// the response completes. Exit code 0 on success, non-zero on error.
    /// Logging is suppressed to keep stdout clean.
    #[arg(long)]
    pub(crate) headless: bool,

    /// The message to send in headless mode.
    ///
    /// Only used with --headless. The message is sent as the user prompt
    /// and the full LLM response is printed to stdout.
    #[arg(short, long, value_name = "TEXT")]
    pub(crate) message: Option<String>,

    /// Run in pipe mode: read stdin as the message, print the response to stdout.
    ///
    /// Reads all of stdin until EOF, sends it as the user prompt, and prints
    /// the LLM response to stdout. Useful for shell pipelines:
    ///   cat file.rs | chatty-tui --pipe
    ///   echo "summarize this" | chatty-tui --pipe
    /// Logging is suppressed to keep stdout clean.
    #[arg(long)]
    pub(crate) pipe: bool,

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
    pub(crate) enable: Vec<String>,

    /// Disable specific tool groups for this session (comma-separated).
    ///
    /// Overrides the persisted Chatty execution settings. Same valid group
    /// names as --enable. Applied after --enable, so if a group appears in
    /// both, it will be disabled. An unknown name is a hard error.
    ///
    /// Example: --disable fetch,docker-exec
    #[arg(long, value_delimiter = ',', value_name = "GROUPS")]
    pub(crate) disable: Vec<String>,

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
    pub(crate) only: Vec<String>,

    /// Turn the built-in browser tools on for this session (browser_navigate,
    /// browser_snapshot, browser_click, ...). Only in a build with the
    /// `browser` cargo feature. Needs a workspace: screenshots are written
    /// there. The first use downloads a pinned Chrome unless one is installed
    /// or CHATTY_CHROME names one.
    #[cfg(feature = "browser")]
    #[arg(long)]
    pub(crate) browser: bool,

    /// Launch the browser's Chrome with --no-sandbox, for a container whose
    /// user cannot start Chrome's own sandbox (root in Docker). The container
    /// is the sandbox then; never use it on a desktop.
    #[cfg(feature = "browser")]
    #[arg(long, requires = "browser")]
    pub(crate) browser_no_sandbox: bool,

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
    pub(crate) tool_loading: Option<chatty_core::settings::models::ToolLoading>,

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
    pub(crate) tools: Option<String>,

    /// Standing instructions for this process's role, appended to the system
    /// prompt after the base preamble (ADR-0011 C11).
    ///
    /// Beats the preamble of the agent spec this process runs as.
    ///
    /// Example: --preamble "You are the reviewer. Never edit the tree."
    #[arg(long, value_name = "TEXT")]
    pub(crate) preamble: Option<String>,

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
    pub(crate) max_agent_turns: Option<u32>,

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
    pub(crate) max_duration: Option<std::time::Duration>,

    /// For this run only, do not put memory hits in front of the model
    /// (the memory bench's arms). Memory itself stays on.
    #[arg(long)]
    pub(crate) no_memory_auto_recall: bool,

    /// For this run only, do not extract facts after each turn (the memory
    /// bench's arms). Memory itself stays on.
    #[arg(long)]
    pub(crate) no_memory_auto_extract: bool,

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
    pub(crate) usage_file: Option<std::path::PathBuf>,

    /// Start a --headless run from a saved conversation instead of an empty
    /// one: PATH holds the JSON array of messages a worker's captured
    /// conversation carries (RC-0), as --save-conversation writes it. The
    /// --message is the next turn on that history.
    ///
    /// Used by the resume spike (harbor-chatty `experiments/resume-spike/`, AGE-650).
    ///
    /// Example: --restore /tmp/first/conversation.json
    #[arg(long, value_name = "PATH", requires = "headless", conflicts_with_all = ["pipe", "participant_fd"])]
    pub(crate) restore: Option<std::path::PathBuf>,

    /// Write a --headless run's whole conversation to PATH when it ends, as
    /// the JSON array of messages --restore reads. A restore file, not an
    /// analysis export; for analysis use --export-atif.
    ///
    /// Example: --save-conversation /tmp/first/conversation.json
    #[arg(long, value_name = "PATH", requires = "headless", conflicts_with_all = ["pipe", "participant_fd"])]
    pub(crate) save_conversation: Option<std::path::PathBuf>,

    /// Write a --headless run's conversation to PATH as ATIF when it ends,
    /// also when it fails or is stopped. `-` writes to stdout.
    ///
    /// Example: --export-atif /tmp/run.atif.json
    #[arg(long, value_name = "PATH", requires = "headless", conflicts_with_all = ["pipe", "participant_fd"])]
    pub(crate) export_atif: Option<std::path::PathBuf>,

    /// Export the saved conversation with this id as ATIF and exit.
    ///
    /// Example: --export 3f2a... --out /tmp/c.atif.json
    #[arg(long, value_name = "CONVERSATION_ID", conflicts_with_all = ["headless", "pipe", "participant_fd"])]
    pub(crate) export: Option<String>,

    /// Where --export writes (default: the exports directory; `-` is stdout).
    #[arg(long, value_name = "PATH", requires = "export")]
    pub(crate) out: Option<std::path::PathBuf>,

    /// Auto-approve all tool executions without prompting.
    ///
    /// Skips the y/n approval prompt for shell commands, file writes,
    /// git operations, and all other tool calls. Useful for scripting,
    /// automation, and AI agent workflows where human confirmation is
    /// not needed. Use with caution — the LLM will be able to execute
    /// any enabled tool without user review.
    #[arg(long)]
    pub(crate) auto_approve: bool,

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
    pub(crate) ollama: Option<String>,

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
    pub(crate) openai_compat_url: Option<String>,

    /// API key for the OpenAI-compatible server (used with --openai-compat-url).
    ///
    /// Some servers (e.g. hosted vllm endpoints) require an API key.
    /// For servers that don't need auth, this can be omitted.
    #[arg(long, value_name = "KEY")]
    pub(crate) api_key: Option<String>,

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
    pub(crate) think: Option<bool>,

    /// Workspace root for this session, overriding the persisted setting.
    ///
    /// Every filesystem, shell and git tool resolves paths against this root.
    /// Without it a process falls back to the shared `execution_settings.json`
    /// value, which is why parallel sub-agents all wrote one tree (AGE-314);
    /// a worker is given its own `git worktree` through this flag.
    ///
    /// Example: --workspace /repo/.chatty/worktrees/w1
    #[arg(long, value_name = "DIR")]
    pub(crate) workspace: Option<String>,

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
    pub(crate) participant_fd: Option<i32>,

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
    pub(crate) broker: bool,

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
    pub(crate) team: Option<String>,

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
    pub(crate) resume_brief: ResumeBriefMode,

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
    pub(crate) agent: Option<String>,

    /// An agent spec as JSON: how a broker hands a delegated worker the spec
    /// it runs as. Otherwise exactly --agent.
    #[arg(long, value_name = "JSON", hide = true, conflicts_with = "team")]
    pub(crate) agent_json: Option<String>,

    /// The model the delegating agent chose for this worker (ADR-0123): set
    /// by the local runner from the task. Applied to the spec through
    /// `choose_model` (a pinned spec keeps its own), and beaten by an
    /// explicit --model.
    #[arg(long, value_name = "MODEL", hide = true)]
    pub(crate) requested_model: Option<String>,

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
    pub(crate) install_team: Option<String>,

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
    pub(crate) derive_single: Option<String>,

    #[command(subcommand)]
    pub(crate) command: Option<Command>,
}

/// `--resume-brief` (AGE-922).
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum ResumeBriefMode {
    /// Brief a leader whose workspace holds an earlier session's record.
    Auto,
    /// Never brief.
    Off,
}

#[derive(Subcommand, Debug, PartialEq, Eq)]
pub(crate) enum Command {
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
        assert_eq!(parsed.resume_brief, super::ResumeBriefMode::Auto);
        let parsed =
            Cli::try_parse_from(["chatty-tui", "--team", "devteam", "--resume-brief", "off"])
                .unwrap();
        assert_eq!(parsed.resume_brief, super::ResumeBriefMode::Off);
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
