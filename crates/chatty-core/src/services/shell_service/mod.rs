//! `shell_service` — persistent shell session for the agent.
//!
//! Runs a long-lived bash on a PTY (through `chatty-terminal`) and executes
//! the agent's commands in it. Used by the shell tool when the user enables
//! local execution.
//!
//! # What lives here
//!
//! - `ShellSession` — owns the shell's [`TerminalHandle`] and what the byte
//!   tap has read from it: prompt state, completion marks, command output.
//! - Spawning (bash, inside bubblewrap on Linux or sandbox-exec on macOS
//!   when available), the shell's init, timeouts, and shutdown.
//!
//! # How a command runs
//!
//! The shell's prompt marks itself with OSC 133 `A`/`B`, `PS0` prints `C`
//! when a command starts and `PROMPT_COMMAND` prints `D;<exit>` when it
//! ends. An agent command is written to a private file and run by typing
//! one short line that sources it through [`RUNNER`], which brackets it with
//! chatty's private OSC 6973 and the command's id. Only that line goes
//! through readline, so this works from bash 3.2 (macOS) up. Nothing of it
//! stays visible in a terminal view: the line is redrawn as the command, so
//! the view shows a normal prompt, the command and its output. The model's
//! result is the output between the two id marks, read from the byte
//! stream as clean text (see [`chatty_terminal::CleanText`]), not from the
//! grid.
//!
//! # What does NOT live here
//!
//! - The user-facing shell tool — `tools::shell_tool` (registers this
//!   service with the agent and shapes its tool calls).
//! - Approval prompts — `models::execution_approval_store`.
//! - Sandboxed execution (Docker / Daytona) — `sandbox/` and `tools::daytona_tool`.

use anyhow::{Result, anyhow};
use chatty_terminal::{Mark, MarkScanner, TerminalConfig, TerminalEvent, TerminalHandle};
use serde::Serialize;
use std::collections::HashMap;
#[cfg(target_os = "linux")]
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;
use tokio::sync::{Mutex, Notify};
use tokio::time::{Duration, Instant};
use tracing::{debug, info, warn};

/// Output from a shell command execution
#[derive(Debug, Serialize)]
pub struct ShellOutput {
    pub stdout: String,
    pub exit_code: i32,
    pub truncated: bool,
    /// True when the command hit the timeout and was killed. `stdout` still
    /// carries whatever output was captured before the kill, followed by a
    /// note saying so, rather than being discarded.
    pub timed_out: bool,
    /// The user moved the command to the background while it ran: the task
    /// it now runs as (AGE-2363). `stdout` says so.
    pub background_task: Option<String>,
}

/// Upper bound on the per-call `timeout_seconds` a model can request via
/// `shell_execute`, regardless of the configured default. Prevents a single
/// tool call from blocking a turn indefinitely.
pub const MAX_SHELL_CALL_TIMEOUT_SECONDS: u32 = 600;

/// Shell output the model sees whole. Longer output keeps its head and tail
/// around an omission line, whatever larger `max_output_bytes` is configured
/// (a smaller one still wins). 8 KB is about 2k tokens: a whole 51 KB dump,
/// the old cap, filled a sixth of a 32k window in one call, and on SWE-bench
/// runs the model paged through such dumps instead of filtering them.
pub const SHELL_OUTPUT_DEFAULT_CAP_BYTES: usize = 8_192;

/// Current status of the shell session
#[derive(Debug, Serialize)]
pub struct ShellStatus {
    pub running: bool,
    pub cwd: String,
    pub env_vars: Vec<(String, String)>,
    pub pid: Option<u32>,
    pub uptime_seconds: u64,
}

/// The running shell.
struct ShellProcess {
    terminal: Arc<TerminalHandle>,
    tap: Arc<Tap>,
    is_sandboxed: bool,
    /// Why it runs unsandboxed although a sandbox was wanted.
    unsandboxed_reason: Option<String>,
    /// Private (0700) directory holding [`RUNNER`] and each agent command's
    /// file while it runs; removed with the process.
    dir: tempfile::TempDir,
}

impl ShellProcess {
    /// Kill the shell (its whole process group) now, whoever else still
    /// holds the terminal.
    fn kill(&self) {
        self.terminal.kill();
    }
}

/// What [`ShellSession`] shares of the running shell outside its process
/// lock.
struct Live {
    terminal: Arc<TerminalHandle>,
    tap: Arc<Tap>,
    is_sandboxed: bool,
    unsandboxed_reason: Option<String>,
}

/// bubblewrap, from `PATH`.
const BWRAP: &str = "bwrap";

/// Whether this platform has a sandbox for the shell (bubblewrap,
/// sandbox-exec): only there is an unsandboxed shell worth a reason.
const SANDBOX_EXPECTED: bool = cfg!(any(target_os = "linux", target_os = "macos"));

/// How long the bubblewrap probe ([`probe_bwrap`]) may take.
#[cfg(target_os = "linux")]
const SANDBOX_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// How long the login-profile init may take before the session gives up on
/// it and runs without the profile (see [`LOGIN_PROFILE_INIT`]). Also bounds
/// the wait for the first prompt of a shell started without it.
const LOGIN_PROFILE_TIMEOUT: Duration = Duration::from_secs(10);

/// Loads what a login shell (`bash -l`, the way other agent harnesses run
/// commands) would: `/etc/profile`, then the first of `~/.bash_profile`,
/// `~/.bash_login`, `~/.profile` (Debian/Ubuntu's `~/.profile` sources
/// `~/.bashrc` in turn). The shell itself starts with `--norc --noprofile`
/// and runs this before its first prompt instead (see [`shell_init`]), so
/// output the profile prints stays out of the terminal, a `read` in it
/// cannot take keystrokes, and a hang is bounded: its stdin is `/dev/null`,
/// its output is discarded, `set -e`/`-u` it may leave behind are undone
/// (either would end the persistent shell on the model's first failing
/// command), as is `set -x`/`-v` (the trace would land in every command's
/// output), the starting directory is restored, and the caller bounds the
/// whole thing with [`LOGIN_PROFILE_TIMEOUT`].
///
/// `PATH` entries the shell inherited but the profile dropped are appended
/// back: Debian's `/etc/profile` resets `PATH` to the system directories,
/// which would otherwise lose a container's `ENV PATH` additions
/// (`/usr/local/cargo/bin`, `/usr/local/go/bin`, a venv). What the profile
/// prepends still comes first.
///
/// Without it the project's environment — a conda env activated in the
/// login profile, PATH additions — was missing: "No module named …" in
/// 20/20 SWE-bench trials, 3–10 turns lost each.
const LOGIN_PROFILE_INIT: &str = r#"__chatty_cwd=$PWD
__chatty_path=$PATH
{ if [ -r /etc/profile ]; then . /etc/profile; fi
for __chatty_f in "$HOME/.bash_profile" "$HOME/.bash_login" "$HOME/.profile"; do
if [ -r "$__chatty_f" ]; then . "$__chatty_f"; break; fi
done; } </dev/null >/dev/null 2>&1
set +euxv
cd "$__chatty_cwd" 2>/dev/null
IFS=: read -r -a __chatty_pa <<<"$__chatty_path"
for __chatty_p in "${__chatty_pa[@]}"; do
case ":$PATH:" in *":$__chatty_p:"*) ;; *) [ -n "$__chatty_p" ] && PATH=${PATH:+$PATH:}$__chatty_p ;; esac
done
export PATH
unset __chatty_cwd __chatty_f __chatty_path __chatty_pa __chatty_p
"#;

/// The rest of the shell's init, after the profile and the secrets.
///
/// The shell is interactive (it has a terminal), which a profile or a
/// command could notice; this keeps what the model's commands see as close
/// to the old non-interactive shell as a terminal allows: no job control
/// (every command stays in the shell's process group, so a timeout's kill
/// takes it down, and no job notices), no `!` history expansion (it would
/// rewrite `echo "hi!"`), no aliases from the profile (`rm -i`; an
/// interactive bash expands them whatever `expand_aliases` says), no history
/// file, no auto-logout, no command-not-found suggestions, and pagers that
/// print instead of waiting for a key.
///
/// The marks: `PS1` wraps the prompt in `A`/`B`, `PS0` prints `C` (bash
/// 4.4 and newer have it) and `PROMPT_COMMAND` prints `D;<exit>`.
/// `__chatty_marks` puts them back when something replaces `PS1` or
/// `PROMPT_COMMAND` (sourcing a stock `~/.bashrc`, `conda activate`), keeping
/// what that set: the new prompt goes between the marks, the new prompt
/// command runs after ours. An agent command runs through [`RUNNER`]. Only
/// plain bash 3.2 syntax, so macOS's `/bin/bash` runs it too. The last line
/// says the init is done.
const SHELL_INIT: &str = r#"set +m +H
shopt -u expand_aliases
unalias -a
unset HISTFILE MAILCHECK TMOUT ALACRITTY_WINDOW_ID WINDOWID __CHATTY_INIT PROMPT_COMMAND
unset -f command_not_found_handle
trap - DEBUG
export PAGER=cat GIT_PAGER=cat MANPAGER=cat LESS=-FRX
HISTCONTROL=ignoreboth
__chatty_a='\[\033]133;A\007\]'
__chatty_b='\[\033]133;B\007\]'
__chatty_marks() {
case $PS1 in "$__chatty_a"*"$__chatty_b") ;; *)
PS1=${PS1//"$__chatty_a"/}
PS1=${PS1//"$__chatty_b"/}
PS1=$__chatty_a$PS1$__chatty_b ;;
esac
case $PROMPT_COMMAND in __chatty_prompt*) ;; *)
PROMPT_COMMAND="__chatty_prompt${PROMPT_COMMAND:+;$PROMPT_COMMAND}" ;;
esac
PS0='\033]133;C\007'
}
__chatty_status() { return "$1"; }
__chatty_prompt() {
local ec=$?
printf '\033]133;D;%s\007' "$ec"
if [ -n "${__chatty_id-}" ]; then printf '\033]6973;D;%s;%s\007' "$__chatty_id" "$ec"; __chatty_id=; fi
__chatty_marks
}
PS1='\w\$ '
PS2='> '
PROMPT_COMMAND=
__chatty_marks
export -n PROMPT_COMMAND PS1 PS0
printf '\033]6973;ready\007'
"#;

/// Runs one agent command. The session writes the command to
/// `<dir>/cmd-<id>` and types ` . "$__chatty_r" <id> <column>` (a leading
/// space keeps it out of the history); this file then redraws that line as
/// the command itself (so a terminal view shows what ran, as if typed),
/// prints the start mark, and sources the command in the current shell. The
/// redrawn line carries an OSC 8 link to [`AGENT_LINK_PREFIX`] and the
/// command's id: invisible (the view draws no links), but kept per cell in
/// the grid, so a view can tell the agent's command lines from typed ones
/// and find a command's line again (see [`agent_command_id`]). So
/// `cd`, variables (`declare` too: this is not a function), functions,
/// heredocs, `set -e` and `exit` behave as typed, and the exit code is the
/// last command's. It prints the end mark itself (a `PROMPT_COMMAND` the
/// command replaced cannot lose it), puts the marks back, and returns the
/// command's exit code, so `$?` is what typing would have left. Nothing goes
/// through readline but the short line: no key bindings, no bracketed
/// paste, bash 3.2 and newer.
const RUNNER: &str = r#"__chatty_ec=$?
__chatty_id=$1
printf '\033[1A\033[%sG\033[K\033]8;;chatty-agent:%s\007%s\033]8;;\007\n' "$(($2 + 1))" "$1" "$(<"${__chatty_r%/*}/cmd-$1")"
printf '\033]6973;C;%s\007' "$1"
set --
__chatty_status "$__chatty_ec"
. "${__chatty_r%/*}/cmd-$__chatty_id"
__chatty_ec=$?
printf '\033]6973;D;%s;%s\007' "$__chatty_id" "$__chatty_ec"
__chatty_id=
__chatty_marks
return $__chatty_ec
"#;

/// Terminal size when no view is attached: wide, so programs that fit their
/// output to the terminal (`ls`, `git`, test runners) don't wrap it early.
const HEADLESS_COLS: u16 = 200;
const HEADLESS_ROWS: u16 = 50;

/// The terminal's size with no view attached, `(cols, rows)`. A view that
/// resized the agent's terminal gives it back this size when it detaches,
/// so the model's commands see the wide terminal again.
pub const HEADLESS_SIZE: (u16, u16) = (HEADLESS_COLS, HEADLESS_ROWS);

/// OSC 8 link target on the line [`RUNNER`] redraws as an agent command,
/// followed by the command's id.
pub const AGENT_LINK_PREFIX: &str = "chatty-agent:";

/// The id of the agent command a grid cell's OSC 8 link target names, or
/// `None` for a cell of anything else (a typed line, output).
pub fn agent_command_id(link_uri: &str) -> Option<&str> {
    link_uri.strip_prefix(AGENT_LINK_PREFIX)
}

/// The id of the agent command a typed runner line starts, the line the
/// session types for it (` . "$__chatty_r" <id> <column>`), as the
/// terminal's command marks record it: the record's text is that line, not
/// the command, which [`ShellSession::agent_commands`] has by this id
/// (AGE-587). `None` for a command the human typed.
pub fn runner_command_id(command_text: &str) -> Option<&str> {
    command_text
        .trim()
        .strip_prefix(". \"$__chatty_r\" ")?
        .split_whitespace()
        .next()
}

/// How many recent agent commands [`ShellSession::agent_commands`] keeps.
const AGENT_HISTORY: usize = 200;

/// What the shell is doing, for a view's status line (see
/// [`ShellSession::activity`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellActivity {
    /// No shell is running (not started yet, or gone).
    NotStarted,
    /// At an empty prompt, or between commands.
    Idle,
    /// Running the agent's command.
    AgentRunning { command: String },
    /// Someone has a partial line at the prompt.
    HumanTyping,
    /// A command typed at the prompt is running.
    HumanRunning { command: String },
}

/// How long an agent command waits for the terminal to be back at an empty
/// prompt (someone typing, a command started from a view) before giving up.
const BUSY_WAIT: Duration = Duration::from_secs(2);

/// How long the shell must have printed nothing, with no prompt, nothing
/// running and nobody typing, before the session stops waiting for a prompt
/// and acts on its own (see `execute_with_timeout`). Longer than
/// [`BUSY_WAIT`], so a shell that is merely slow to draw its prompt (a busy
/// machine, keystrokes it has not echoed yet) is not taken for a lost one.
const LOST_PROMPT_QUIET: Duration = Duration::from_secs(5);

/// Build the init the shell runs before its first prompt: the login profile
/// (when `load_login_profile`), then the user's secrets as exports, so a
/// profile cannot override them, then where [`RUNNER`] is and [`SHELL_INIT`].
/// A workspace that is a linked worktree (a worker's tree) also gets the
/// host's git commit identity ([`worktree_git::identity`]) and
/// [`worktree_git::GIT_INIT_GUARD`] (AGE-757).
fn shell_init(
    load_login_profile: bool,
    secrets: &[(String, String)],
    runner: &std::path::Path,
    workspace_dir: Option<&str>,
) -> String {
    let mut init = String::new();
    if load_login_profile {
        // Without a `PS1` the profile takes the non-interactive branches the
        // old piped shell took (`/etc/profile` skips `/etc/bash.bashrc` and
        // bash-completion, a stock root `.bashrc` returns early); the init
        // sets the prompt afterwards.
        init.push_str("unset PS1\n");
        init.push_str(LOGIN_PROFILE_INIT);
    }
    if !secrets.is_empty() {
        let secret_keys: Vec<&str> = secrets.iter().map(|(k, _)| k.as_str()).collect();
        info!(keys = ?secret_keys, "Injecting user secrets into shell session");
    }
    for (key, value) in secrets {
        // Validate key (same rules as set_env)
        if key.chars().all(|c| c.is_alphanumeric() || c == '_') && !key.is_empty() {
            let escaped_value = value.replace('\'', "'\\''");
            init.push_str(&format!("export {}='{}'\n", key, escaped_value));
        } else {
            warn!(key = %key, "Skipping invalid secret key name");
        }
    }
    init.push_str(&format!(
        "__chatty_r={}\n",
        shell_escape(&runner.to_string_lossy())
    ));
    if let Some(workspace) = workspace_dir
        && worktree_git::worktree_git(std::path::Path::new(workspace)).is_some()
    {
        init.push_str(&format!(
            "__chatty_ws={}\n",
            shell_escape(workspace.trim_end_matches('/'))
        ));
        for (key, value) in worktree_git::identity(std::path::Path::new(workspace)) {
            init.push_str(&format!("export {key}={}\n", shell_escape(&value)));
        }
        init.push_str(worktree_git::GIT_INIT_GUARD);
    }
    init.push_str(SHELL_INIT);
    init
}

/// What the byte tap has read from the shell, shared between the PTY
/// thread and the session.
struct Tap {
    state: std::sync::Mutex<TapState>,
    /// Woken whenever `state` may have changed.
    changed: Notify,
}

impl Tap {
    fn lock(&self) -> std::sync::MutexGuard<'_, TapState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn update(&self, f: impl FnOnce(&mut TapState)) {
        f(&mut self.lock());
        self.changed.notify_waiters();
    }

    /// Wait until `check` returns something, or `deadline` passes.
    async fn wait_for<T>(
        &self,
        deadline: Instant,
        mut check: impl FnMut(&mut TapState) -> Option<T>,
    ) -> Option<T> {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(value) = check(&mut self.lock()) {
                return Some(value);
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return check(&mut self.lock());
            }
        }
    }
}

/// Where the shell is, read from its marks.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Prompt {
    /// Nothing seen yet, or between a command's end and the next prompt.
    Between,
    /// Printing the prompt (after `A`, before `B`).
    Printing,
    /// At the prompt, reading a command line (after `B`).
    Reading,
    /// Running the command typed at the prompt (after `C`).
    Running { command_line: String },
}

struct AgentCommand {
    id: String,
    /// The command as sent, for a view's status line.
    command: String,
    /// Output is being kept (its start mark was seen, its end mark not yet).
    capturing: bool,
    /// Output and exit code, once its end mark was seen.
    done: Option<(String, i32)>,
}

struct TapState {
    scanner: MarkScanner,
    prompt: Prompt,
    /// The init finished.
    ready: bool,
    command: Option<AgentCommand>,
    /// The shell exited, with this code.
    exited: Option<i32>,
    /// Width of the last prompt, where readline puts the command line.
    prompt_width: usize,
    /// An agent command was the last thing to run and nothing started
    /// since: the shell is back at a prompt even if that prompt lost its
    /// marks.
    agent_last: bool,
    /// When the PTY last printed anything.
    last_output: Instant,
}

impl TapState {
    fn new() -> Self {
        let mut scanner = MarkScanner::new();
        // Keep what the shell prints before its first prompt: if it fails
        // to start (a sandbox error), that is the reason.
        scanner.text_mut().set_enabled(true);
        Self {
            scanner,
            prompt: Prompt::Between,
            ready: false,
            command: None,
            exited: None,
            prompt_width: 0,
            agent_last: false,
            last_output: Instant::now(),
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        self.last_output = Instant::now();
        let Self {
            scanner,
            prompt,
            ready,
            command,
            prompt_width,
            agent_last,
            ..
        } = self;
        scanner.feed(bytes, |mark, text| {
            let capturing = command.as_ref().is_some_and(|c| c.capturing);
            match mark {
                Mark::PromptStart => {
                    *prompt = Prompt::Printing;
                    if !capturing {
                        // Keep the prompt, to know where the command line
                        // starts on its row.
                        text.set_enabled(false);
                        text.set_enabled(true);
                    }
                }
                Mark::CommandStart => {
                    let was_printing = *prompt == Prompt::Printing;
                    *prompt = Prompt::Reading;
                    if !capturing && was_printing {
                        // From here on, keep what is typed at the prompt
                        // (to tell whether someone is typing, and what
                        // they ran). Readline redraws relative to the
                        // prompt's width, so start after it.
                        let shown = text.take();
                        let width = shown.rsplit('\n').next().unwrap_or("").chars().count();
                        *prompt_width = width;
                        text.set_enabled(true);
                        text.move_to_column(width);
                    }
                }
                Mark::OutputStart => {
                    let typed = if capturing {
                        String::new()
                    } else {
                        text.take()
                    };
                    let command_line = typed
                        .lines()
                        .rev()
                        .map(str::trim)
                        .find(|l| !l.is_empty())
                        .unwrap_or_default()
                        .to_string();
                    *prompt = Prompt::Running { command_line };
                    *agent_last = false;
                    if !capturing {
                        text.set_enabled(false);
                    }
                }
                Mark::CommandEnd { .. } => {
                    *prompt = Prompt::Between;
                    if !capturing {
                        text.set_enabled(false);
                    }
                }
                Mark::Private(fields) => {
                    let fields: Vec<&str> = fields.iter().map(String::as_str).collect();
                    match (fields.as_slice(), command.as_mut()) {
                        (["ready"], _) => *ready = true,
                        // `PS0` shows again for each command of a
                        // multi-line command line: the first one starts it.
                        (["C", id], Some(cmd))
                            if *id == cmd.id && !cmd.capturing && cmd.done.is_none() =>
                        {
                            cmd.capturing = true;
                            text.set_enabled(false);
                            text.set_enabled(true);
                        }
                        (["D", id, code], Some(cmd)) if *id == cmd.id && cmd.capturing => {
                            let code = code.parse().unwrap_or(-1);
                            cmd.done = Some((text.take(), code));
                            cmd.capturing = false;
                            text.set_enabled(false);
                            // Our command is over, whether or not a
                            // `PROMPT_COMMAND` says so.
                            *prompt = Prompt::Between;
                            *agent_last = true;
                        }
                        _ => {}
                    }
                }
            }
        });
    }

    /// Why an agent command can't be sent now, or `None` when the shell is
    /// at an empty prompt. [`Self::lost_prompt`] says whether a refusal is
    /// only for lack of marks.
    fn busy(&self) -> Option<String> {
        match &self.prompt {
            Prompt::Reading if self.scanner.text().is_blank() => None,
            Prompt::Reading => Some("someone is typing at the prompt".to_string()),
            Prompt::Running { command_line } if !command_line.is_empty() => {
                Some(format!("`{command_line}` is running"))
            }
            Prompt::Running { .. } => Some("a command is running".to_string()),
            Prompt::Between | Prompt::Printing => {
                Some("the shell is not at its prompt".to_string())
            }
        }
    }

    /// What the shell is doing, as a view shows it.
    fn activity(&self) -> ShellActivity {
        if self.exited.is_some() {
            return ShellActivity::NotStarted;
        }
        if let Some(cmd) = self.command.as_ref().filter(|c| c.done.is_none()) {
            return ShellActivity::AgentRunning {
                command: cmd.command.clone(),
            };
        }
        match &self.prompt {
            Prompt::Reading if !self.scanner.text().is_blank() => ShellActivity::HumanTyping,
            Prompt::Running { command_line } => ShellActivity::HumanRunning {
                command: command_line.clone(),
            },
            _ => ShellActivity::Idle,
        }
    }

    /// Nothing runs and nobody types, yet no prompt was seen: its marks are
    /// gone, or the shell is stuck between commands.
    fn lost_prompt(&self) -> bool {
        matches!(self.prompt, Prompt::Between | Prompt::Printing)
    }
}

/// A persistent shell session that maintains state across multiple commands.
///
/// The session keeps a bash process alive on a PTY, preserving environment
/// variables, working directory, and other shell state between invocations.
///
/// Security: When sandboxing is available (bubblewrap on Linux, sandbox-exec on macOS),
/// the shell process runs inside a sandbox with filesystem and network restrictions.
/// Network isolation is controlled by the `network_isolation` setting.
pub struct ShellSession {
    process: Mutex<Option<ShellProcess>>,
    /// The running shell's terminal and tap, readable while a command holds
    /// `process` (a view attaching, Ctrl+C from one, its status line).
    live: std::sync::Mutex<Option<Live>>,
    /// The agent command waiting for the terminal to be free (someone is
    /// typing or running something), while it waits.
    waiting: std::sync::Mutex<Option<String>>,
    /// Recent agent commands, oldest first: `(id, command)`.
    history: std::sync::Mutex<std::collections::VecDeque<(String, String)>>,
    workspace_dir: Option<String>,
    network_isolation: bool,
    timeout_seconds: u32,
    max_output_bytes: usize,
    created_at: SystemTime,
    /// Environment variables injected on shell startup (user secrets).
    /// Re-injected on every respawn so secrets survive shell restarts.
    startup_env_vars: Vec<(String, String)>,
    /// Key names of user secrets, for masking in status output.
    secret_key_names: Vec<String>,
    /// Whether a (re)spawned shell loads the login profile. Cleared once a
    /// profile hangs or kills the shell, so a respawn doesn't pay for it
    /// again.
    load_login_profile: AtomicBool,
    /// `HOME` for the shell when set; tests point it at a scratch profile.
    home_override: Option<String>,
    /// Refuse to start a shell outside the sandbox (`sandbox_required`)
    /// instead of falling back to the host.
    sandbox_required: bool,
    /// The agent's command in flight, parked here while it runs so the user
    /// can move it to the background ([`Self::detach_foreground`], AGE-2363).
    foreground: std::sync::Mutex<Option<(ShellProcess, String)>>,
    /// The task the last command moved to the background became, for the
    /// command's own result.
    detached: std::sync::Mutex<Option<String>>,
    /// Commands running in the background (AGE-2363).
    background: background::BackgroundTasks,
    /// Tests: run this instead of (sandboxed) `/bin/bash`, given the session
    /// directory (another bash version in a container).
    #[cfg(test)]
    test_shell: Option<TestShell>,
    /// Tests: this bubblewrap instead of the one on `PATH` (a fake).
    #[cfg(test)]
    test_bwrap: Option<String>,
}

#[cfg(test)]
type TestShell = Box<dyn Fn(&std::path::Path) -> TerminalConfig + Send + Sync>;

impl ShellSession {
    /// Create a new shell session with user secrets that will be injected
    /// as environment variables on every shell (re)start.
    ///
    /// The bash process is not spawned until the first command is executed.
    /// When spawned, it will run inside a sandbox if available (bubblewrap on Linux,
    /// sandbox-exec on macOS). Pass an empty `secrets` vec for no env injection.
    pub fn with_secrets(
        workspace_dir: Option<String>,
        timeout_seconds: u32,
        max_output_bytes: usize,
        network_isolation: bool,
        secrets: Vec<(String, String)>,
    ) -> Self {
        let secret_key_names = secrets.iter().map(|(k, _)| k.clone()).collect();
        Self {
            process: Mutex::new(None),
            live: std::sync::Mutex::new(None),
            waiting: std::sync::Mutex::new(None),
            history: std::sync::Mutex::new(std::collections::VecDeque::new()),
            workspace_dir,
            network_isolation,
            timeout_seconds,
            max_output_bytes,
            created_at: SystemTime::now(),
            startup_env_vars: secrets,
            secret_key_names,
            load_login_profile: AtomicBool::new(true),
            home_override: None,
            sandbox_required: false,
            foreground: std::sync::Mutex::new(None),
            detached: std::sync::Mutex::new(None),
            background: background::BackgroundTasks::default(),
            #[cfg(test)]
            test_shell: None,
            #[cfg(test)]
            test_bwrap: None,
        }
    }

    /// Fail to start a shell that would run outside the sandbox, rather than
    /// fall back to the host (the `sandbox_required` setting, AGE-918).
    pub fn with_sandbox_required(mut self, required: bool) -> Self {
        self.sandbox_required = required;
        self
    }

    /// Why a shell cannot be sandboxed here right now, `None` when it can.
    /// Runs (once per process) the same probe a session does.
    pub fn sandbox_blocker(network_isolation: bool) -> Option<String> {
        Self::sandbox_check(BWRAP, network_isolation).err()
    }

    /// Run the shell with `HOME` set to `home` (tests: a scratch profile).
    #[cfg(test)]
    fn with_home(mut self, home: &str) -> Self {
        self.home_override = Some(home.to_string());
        self
    }

    /// Return the key names of user secrets (for masking in tool output).
    pub fn secret_key_names(&self) -> &[String] {
        &self.secret_key_names
    }

    /// The terminal the shell runs in, while one is running: for a view to
    /// attach to (it may resize it and type into it) or a reader to take
    /// snapshots of. A respawned shell has a new one.
    pub fn terminal(&self) -> Option<Arc<TerminalHandle>> {
        self.live().as_ref().map(|live| Arc::clone(&live.terminal))
    }

    fn live(&self) -> std::sync::MutexGuard<'_, Option<Live>> {
        self.live.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Publish the running shell (or that none runs) to [`Self::terminal`]
    /// and [`Self::activity`].
    fn set_live(&self, proc: Option<&ShellProcess>) {
        *self.live() = proc.map(|proc| Live {
            terminal: Arc::clone(&proc.terminal),
            tap: Arc::clone(&proc.tap),
            is_sandboxed: proc.is_sandboxed,
            unsandboxed_reason: proc.unsandboxed_reason.clone(),
        });
    }

    /// Start the shell now if it is not running, as the agent's first
    /// command would: same workspace, sandbox, secrets and init. For a view
    /// that lets the human prepare the shell before asking the agent.
    pub async fn start(&self) -> Result<()> {
        let mut process = self.process.lock().await;
        self.ensure_started(&mut process).await
    }

    /// What the shell is doing now, without waiting for a running command.
    pub fn activity(&self) -> ShellActivity {
        self.live()
            .as_ref()
            .map_or(ShellActivity::NotStarted, |live| live.tap.lock().activity())
    }

    /// The agent command waiting for the terminal to be free, while it
    /// waits: someone is typing at the prompt or running a command there.
    pub fn waiting_command(&self) -> Option<String> {
        self.waiting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Whether the running shell is inside the sandbox; `None` when no
    /// shell runs.
    pub fn running_sandboxed(&self) -> Option<bool> {
        self.live().as_ref().map(|live| live.is_sandboxed)
    }

    /// Why the running shell is not sandboxed although this platform has a
    /// sandbox (bubblewrap can't create its namespaces here, isn't
    /// installed, or the sandboxed shell died before its first prompt).
    /// `None` when it is sandboxed, when no shell runs, or when there is no
    /// sandbox to expect (Windows).
    pub fn sandbox_unavailable_reason(&self) -> Option<String> {
        self.live()
            .as_ref()
            .and_then(|live| live.unsandboxed_reason.clone())
    }

    /// Recent agent commands, oldest first, as `(id, command)`. The id is
    /// the one in the command line's link (see [`agent_command_id`]).
    pub fn agent_commands(&self) -> Vec<(String, String)> {
        self.history
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    /// Return the network_isolation setting this session was created with
    pub fn network_isolation(&self) -> bool {
        self.network_isolation
    }

    /// Return the workspace directory this session was created with
    pub fn workspace_dir(&self) -> Option<&String> {
        self.workspace_dir.as_ref()
    }

    /// Cut `output` to its head and tail when it is over the effective cap:
    /// the smaller of [`SHELL_OUTPUT_DEFAULT_CAP_BYTES`] and the configured
    /// `max_output_bytes`. The middle gives way, not one end: a build or test
    /// run says what it is doing at the top and how it ended at the bottom.
    /// The omission line tells the model how to get the rest. Returns whether
    /// anything was cut.
    fn bound_output(output: &mut String, max_output_bytes: usize) -> bool {
        let cap = max_output_bytes.min(SHELL_OUTPUT_DEFAULT_CAP_BYTES);
        if output.len() <= cap {
            return false;
        }
        let head_end = output.floor_char_boundary(cap / 2);
        let tail_start = output.ceil_char_boundary(output.len() - (cap - cap / 2));
        let omitted = tail_start - head_end;
        *output = format!(
            "{}\n... [{omitted} bytes omitted; rerun with a filter (grep/tail) to see more] ...\n{}",
            &output[..head_end],
            &output[tail_start..]
        );
        true
    }

    fn exit_code_from_status(status: std::process::ExitStatus) -> i32 {
        status.code().unwrap_or(-1)
    }
}

impl Drop for ShellSession {
    fn drop(&mut self) {
        // The conversation is gone: so are its background tasks (AGE-2363).
        self.background.stop_all();
        if let Some((proc, _)) = self
            .foreground
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            proc.kill();
        }
        // Best-effort synchronous cleanup
        if let Ok(mut process) = self.process.try_lock()
            && let Some(proc) = process.take()
        {
            debug!("Shell session dropped, killing process");
            // Dropping the last handle kills it too, but a terminal view may
            // still hold one.
            proc.kill();
        }
    }
}

mod background;
mod control;
mod run;
mod sandbox;
mod spawn;
#[cfg(test)]
mod tests;
mod worktree_git;

pub use background::{
    BACKGROUND_NOTE_PREFIX, BackgroundEvent, MAX_RUNNING_TASKS, NOTE_TAIL_BYTES,
    OUTPUT_FILE_CAP_BYTES, OVERFLOW_TAIL_BYTES, READ_CAP_BYTES, StopBy, TaskInfo, TaskOutput,
    TaskStatus,
};
pub use sandbox::{sandbox_notice, sandbox_required_error, set_sandbox_notice_sink};
pub(crate) use worktree_git::plain_repo_host_code;

#[cfg(test)]
use run::resolve_call_timeout_seconds;
use run::shell_escape;
use sandbox::announce_unsandboxed;
use spawn::{bash_args, session_dir, write_private};
