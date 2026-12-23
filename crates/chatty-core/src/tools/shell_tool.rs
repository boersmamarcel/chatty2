use rig_agent::tool::{Tool, ToolContext, ToolExecutionError};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use crate::models::execution_approval_store::{
    NonInteractiveDenial, PendingApprovals, request_execution_approval,
};
use crate::models::message_types::ExecutionEngine;
use crate::services::shell_service::{
    MAX_RUNNING_TASKS, MAX_SHELL_CALL_TIMEOUT_SECONDS, OUTPUT_FILE_CAP_BYTES, READ_CAP_BYTES,
    ShellOutput, ShellSession, ShellStatus, StopBy, TaskInfo, TaskOutput,
};
use crate::settings::models::execution_settings::ExecutionSettingsModel;
use crate::tools::ToolError;

// ── ShellExecuteTool ─────────────────────────────────────────────────────────

#[derive(Deserialize, Serialize)]
pub struct ShellExecuteArgs {
    pub command: String,
    /// Optional per-call timeout override in seconds, bounded by
    /// [`MAX_SHELL_CALL_TIMEOUT_SECONDS`]. Defaults to the configured
    /// execution timeout when omitted. Read leniently (see
    /// [`lenient_timeout_seconds`]): a malformed value must not fail the call.
    #[serde(
        default,
        deserialize_with = "lenient_timeout_seconds",
        skip_serializing_if = "Option::is_none"
    )]
    pub timeout_seconds: Option<u32>,
    /// Run the command in the background and return its task id at once
    /// (AGE-2363). Ignored, with a note, where nobody can take its result
    /// in (headless, hosted runs, workers).
    #[serde(default, deserialize_with = "lenient_bool")]
    pub background: bool,
}

/// A flag as the model wrote it: `true`, `"true"`, `1`; anything else is
/// false, so a malformed value never fails the call.
fn lenient_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match value {
        Some(serde_json::Value::Bool(b)) => b,
        Some(serde_json::Value::String(s)) => s.trim().eq_ignore_ascii_case("true"),
        Some(serde_json::Value::Number(n)) => n.as_f64() == Some(1.0),
        _ => false,
    })
}

/// `timeout_seconds` as the model wrote it: an integer, a float (`300.0`),
/// or a numeric string (`"300"`) all count; anything else (`"5m"`, a
/// negative number, `null`) is treated as absent, so the command still runs
/// with the default timeout instead of the whole call failing on argument
/// parsing.
fn lenient_timeout_seconds<'de, D>(deserializer: D) -> Result<Option<u32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    let seconds = match value {
        Some(serde_json::Value::Number(n)) => n.as_f64(),
        Some(serde_json::Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    Ok(seconds
        .filter(|s| s.is_finite() && *s >= 0.0)
        .map(|s| s.ceil().min(u32::MAX as f64) as u32))
}

#[derive(Debug, Serialize)]
pub struct ShellExecuteOutput {
    pub stdout: String,
    /// Left out for a command that runs on in the background: it has none
    /// yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub truncated: bool,
    /// Left out when false, so an ordinary command's result is the same
    /// bytes it was before timeouts returned partial output.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub timed_out: bool,
    /// The background task the command runs as (AGE-2363): asked for with
    /// `background`, or moved there by the user while it ran.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background_task: Option<String>,
    pub execution_engine: ExecutionEngine,
}

impl From<ShellOutput> for ShellExecuteOutput {
    fn from(o: ShellOutput) -> Self {
        let background = o.background_task.is_some();
        Self {
            stdout: o.stdout,
            exit_code: (!background).then_some(o.exit_code),
            truncated: o.truncated,
            timed_out: o.timed_out,
            background_task: o.background_task,
            execution_engine: ExecutionEngine::Shell,
        }
    }
}

/// Said ahead of a command's output when it asked for the background where
/// there is none.
pub const BACKGROUND_UNAVAILABLE_NOTE: &str = "[shell_execute: background tasks are not \
     available in this run, so the command ran in the foreground.]";

impl ShellExecuteOutput {
    /// The result of a command started in the background.
    fn started(task: &TaskInfo) -> Self {
        Self {
            stdout: format!(
                "Started in the background as task {}. It runs in a shell of its own that \
                 starts in the workspace directory. Its result arrives as a message when it \
                 ends; meanwhile, carry on. Use background_task to read its output, wait for \
                 it or stop it.",
                task.id
            ),
            exit_code: None,
            truncated: false,
            timed_out: false,
            background_task: Some(task.id.clone()),
            execution_engine: ExecutionEngine::Shell,
        }
    }
}

/// Ask for approval to run `command` in `session` the way the settings say:
/// whether it was given, and whether it was asked for a sandboxed shell (a
/// background command must run sandboxed then, AGE-2363). `shell_execute`
/// and `shell_set_env` both ask through here, so they follow the same rules
/// and give an unattended run the same refusal (AGE-536).
async fn request_shell_approval(
    session: &ShellSession,
    settings: &ExecutionSettingsModel,
    pending_approvals: &PendingApprovals,
    command: &str,
) -> anyhow::Result<(bool, bool)> {
    let is_sandboxed = session.is_sandboxed().await;
    request_execution_approval(
        pending_approvals,
        &settings.approval_mode,
        &format!("[shell] {}", command),
        is_sandboxed,
    )
    .await
    .map_err(|error| match error.downcast_ref::<NonInteractiveDenial>() {
        // Say why the shell is unsandboxed, not just that it is (AGE-917).
        Some(denial) => {
            anyhow::anyhow!(denial.message(session.sandbox_unavailable_reason().as_deref()))
        }
        None => error,
    })
    .map(|approved| (approved, is_sandboxed))
}

/// Execute a command in a persistent shell session that preserves state.
#[derive(Clone)]
pub struct ShellExecuteTool {
    session: Arc<ShellSession>,
    settings: ExecutionSettingsModel,
    pending_approvals: PendingApprovals,
}

impl ShellExecuteTool {
    pub fn new(
        session: Arc<ShellSession>,
        settings: ExecutionSettingsModel,
        pending_approvals: PendingApprovals,
    ) -> Self {
        Self {
            session,
            settings,
            pending_approvals,
        }
    }
}

impl Tool for ShellExecuteTool {
    const NAME: &'static str = "shell_execute";
    type Error = ToolError;
    type Args = ShellExecuteArgs;
    type Output = ShellExecuteOutput;

    fn description(&self) -> String {
        "Execute a command in a persistent shell session. Unlike the 'bash' tool which \
                         runs each command in a fresh process, this tool maintains state across invocations: \
                         environment variables, working directory, and shell history persist between calls. \
                         \
                         User-configured environment secrets are pre-loaded into the session. Scripts can \
                         access them via standard environment variable lookups (e.g. os.environ in Python). \
                         Use shell_status to see which secret variables are available (values are masked). \
                         \
                         For multi-line Python or shell logic, prefer writing a script with a here-doc or \
                         temp file and then running it, instead of very large `python -c '...'` or \
                         `bash -c '...'` one-liners. For verbose commands, prefer quiet flags and \
                         targeted output (`curl -fsSL`, `head`, `sed -n`, etc.) rather than dumping \
                         large logs into the session. \
                         \
                         Use this when you need to:\n\
                         - Build up environment state across multiple commands\n\
                         - Run commands that depend on previous shell state\n\
                         - Work in a specific directory across multiple operations\n\
                         \
                         The session is per-conversation and automatically cleaned up when the conversation ends. \
                         \
                         For a command you expect to run long (a test suite, a data script, a build), pass \
                         `timeout_seconds` instead of wrapping the command in your own `timeout ... &` — a \
                         command that still times out returns whatever output it produced so far instead of \
                         discarding it. \
                         \
                         For a job that runs long or does not end on its own (a build, a test \
                         suite, a dev server), pass `background: true`: the call returns a task id \
                         at once, you carry on, and the result arrives as a message when the \
                         command ends. A background command runs in a new shell that starts in \
                         the workspace directory (it does not see `cd` or variables set in this \
                         one). Read its output, wait for it or stop it with `background_task`. \
                         Where background tasks are not available the command runs in the \
                         foreground and the result says so."
                .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "The command to execute in the persistent shell session"
                },
                "timeout_seconds": {
                    "type": "integer",
                    "description": format!(
                        "Optional timeout for this command in seconds, overriding the configured default. \
                         Capped at {} seconds.",
                        MAX_SHELL_CALL_TIMEOUT_SECONDS
                    )
                },
                "background": {
                    "type": "boolean",
                    "description": "Run the command in the background: return a task id at once and \
                         deliver its result as a message when it ends. For builds, tests, dev servers \
                         and other long jobs."
                }
            },
            "required": ["command"]
        })
    }

    /// Keep the real failure text in front of the user and the model:
    /// rig's default `map_error` redacts it to "the tool failed" (AGE-187).
    fn map_error(&self, error: Self::Error) -> ToolExecutionError {
        crate::tools::map_tool_error(Self::NAME, error)
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        args: Self::Args,
    ) -> Result<Self::Output, Self::Error> {
        if !self.settings.enabled {
            return Err(ToolError::OperationFailed(
                "Code execution is disabled. Enable it in Settings → Execution.".to_string(),
            ));
        }

        let (approved, approved_sandboxed) = request_shell_approval(
            &self.session,
            &self.settings,
            &self.pending_approvals,
            &args.command,
        )
        .await?;
        if !approved {
            return Err(ToolError::OperationFailed(
                "Execution denied by user".to_string(),
            ));
        }

        if args.background && self.session.background_available() {
            tracing::debug!(command = %args.command, "Starting in the background");
            let task = self
                .session
                .start_background(&args.command, approved_sandboxed)
                .await?;
            return Ok(ShellExecuteOutput::started(&task));
        }

        tracing::debug!(
            command = %args.command,
            timeout_seconds = ?args.timeout_seconds,
            "Executing in shell session"
        );
        let output = self
            .session
            .execute_with_timeout(&args.command, args.timeout_seconds)
            .await?;
        let mut output = ShellExecuteOutput::from(output);
        if args.background {
            output.stdout = if output.stdout.is_empty() {
                BACKGROUND_UNAVAILABLE_NOTE.to_string()
            } else {
                format!("{BACKGROUND_UNAVAILABLE_NOTE}\n{}", output.stdout)
            };
        }
        Ok(output)
    }
}

// ── ShellSetEnvTool ──────────────────────────────────────────────────────────

#[derive(Deserialize, Serialize)]
pub struct ShellSetEnvArgs {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Serialize)]
pub struct ShellSetEnvOutput {
    pub success: bool,
    pub message: String,
}

/// Set an environment variable in the persistent shell session.
#[derive(Clone)]
pub struct ShellSetEnvTool {
    session: Arc<ShellSession>,
    settings: ExecutionSettingsModel,
    pending_approvals: PendingApprovals,
}

impl ShellSetEnvTool {
    pub fn new(
        session: Arc<ShellSession>,
        settings: ExecutionSettingsModel,
        pending_approvals: PendingApprovals,
    ) -> Self {
        Self {
            session,
            settings,
            pending_approvals,
        }
    }
}

impl Tool for ShellSetEnvTool {
    const NAME: &'static str = "shell_set_env";
    type Error = ToolError;
    type Args = ShellSetEnvArgs;
    type Output = ShellSetEnvOutput;

    fn description(&self) -> String {
        "Set an environment variable in the persistent shell session. \
                         The variable will be available to all subsequent commands in this session."
            .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "key": {
                    "type": "string",
                    "description": "The environment variable name (alphanumeric and underscore only)"
                },
                "value": {
                    "type": "string",
                    "description": "The value to set"
                }
            },
            "required": ["key", "value"]
        })
    }

    /// Keep the real failure text in front of the user and the model:
    /// rig's default `map_error` redacts it to "the tool failed" (AGE-187).
    fn map_error(&self, error: Self::Error) -> ToolExecutionError {
        crate::tools::map_tool_error(Self::NAME, error)
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        args: Self::Args,
    ) -> Result<Self::Output, Self::Error> {
        if !self.settings.enabled {
            return Err(ToolError::OperationFailed(
                "Code execution is disabled. Enable it in Settings → Execution.".to_string(),
            ));
        }

        // A variable changes what later commands do (`GIT_CONFIG_*`,
        // `LD_PRELOAD`, `PATH`), so it is approved like a command: the card
        // shows exactly the `export` that runs, value and all (AGE-536).
        let command = match ShellSession::set_env_command(&args.key, &args.value) {
            Ok(command) => command,
            Err(e) => {
                return Ok(ShellSetEnvOutput {
                    success: false,
                    message: format!("Failed to set environment variable: {}", e),
                });
            }
        };
        let (approved, _) = request_shell_approval(
            &self.session,
            &self.settings,
            &self.pending_approvals,
            &command,
        )
        .await?;
        if !approved {
            return Err(ToolError::OperationFailed(
                "Execution denied by user".to_string(),
            ));
        }

        // The key only: the value may be a secret.
        tracing::debug!(key = %args.key, "Setting env var in shell session");
        match self.session.execute(&command).await {
            Ok(_) => Ok(ShellSetEnvOutput {
                success: true,
                message: format!("Environment variable '{}' set successfully", args.key),
            }),
            Err(e) => Ok(ShellSetEnvOutput {
                success: false,
                message: format!("Failed to set environment variable: {}", e),
            }),
        }
    }
}

// ── ShellCdTool ──────────────────────────────────────────────────────────────

#[derive(Deserialize, Serialize)]
pub struct ShellCdArgs {
    pub path: String,
}

#[derive(Debug, Serialize)]
pub struct ShellCdOutput {
    pub success: bool,
    pub cwd: String,
    pub message: String,
}

/// Change the working directory in the persistent shell session.
#[derive(Clone)]
pub struct ShellCdTool {
    session: Arc<ShellSession>,
    settings: ExecutionSettingsModel,
}

impl ShellCdTool {
    pub fn new(session: Arc<ShellSession>, settings: ExecutionSettingsModel) -> Self {
        Self { session, settings }
    }
}

impl Tool for ShellCdTool {
    const NAME: &'static str = "shell_cd";
    type Error = ToolError;
    type Args = ShellCdArgs;
    type Output = ShellCdOutput;

    fn description(&self) -> String {
        "Change the working directory in the persistent shell session. \
                         The new directory will persist for all subsequent commands. \
                         If a workspace is configured, the path must stay within the workspace bounds."
                .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "The directory path to change to (absolute or relative)"
                }
            },
            "required": ["path"]
        })
    }

    /// Keep the real failure text in front of the user and the model:
    /// rig's default `map_error` redacts it to "the tool failed" (AGE-187).
    fn map_error(&self, error: Self::Error) -> ToolExecutionError {
        crate::tools::map_tool_error(Self::NAME, error)
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        args: Self::Args,
    ) -> Result<Self::Output, Self::Error> {
        if !self.settings.enabled {
            return Err(ToolError::OperationFailed(
                "Code execution is disabled. Enable it in Settings → Execution.".to_string(),
            ));
        }

        tracing::debug!(path = %args.path, "Changing directory in shell session");
        match self.session.cd(&args.path).await {
            Ok(_) => {
                // Get the actual cwd after cd
                let cwd = self
                    .session
                    .execute("pwd")
                    .await
                    .map(|o| o.stdout.trim().to_string())
                    .unwrap_or_else(|_| "unknown".to_string());

                Ok(ShellCdOutput {
                    success: true,
                    cwd,
                    message: format!("Changed directory to '{}'", args.path),
                })
            }
            Err(e) => Ok(ShellCdOutput {
                success: false,
                cwd: "unchanged".to_string(),
                message: format!("Failed to change directory: {}", e),
            }),
        }
    }
}

// ── ShellStatusTool ──────────────────────────────────────────────────────────

/// Whether `key` is a shell variable name: `[A-Za-z_][A-Za-z0-9_]*`.
fn is_env_var_name(key: &str) -> bool {
    let mut chars = key.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[derive(Deserialize, Serialize)]
pub struct ShellStatusArgs {}

#[derive(Debug, Serialize)]
pub struct ShellStatusOutput {
    pub running: bool,
    pub cwd: String,
    pub env_vars: Vec<(String, String)>,
    pub pid: Option<u32>,
    pub uptime_seconds: u64,
}

impl From<ShellStatus> for ShellStatusOutput {
    fn from(s: ShellStatus) -> Self {
        Self {
            running: s.running,
            cwd: s.cwd,
            env_vars: s.env_vars,
            pid: s.pid,
            uptime_seconds: s.uptime_seconds,
        }
    }
}

/// Query the current state of the persistent shell session.
#[derive(Clone)]
pub struct ShellStatusTool {
    session: Arc<ShellSession>,
}

impl ShellStatusTool {
    pub fn new(session: Arc<ShellSession>) -> Self {
        Self { session }
    }
}

impl Tool for ShellStatusTool {
    const NAME: &'static str = "shell_status";
    type Error = ToolError;
    type Args = ShellStatusArgs;
    type Output = ShellStatusOutput;

    fn description(&self) -> String {
        "Get the current status of the persistent shell session, including \
                         working directory, environment variables, process ID, and uptime."
            .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {},
            "required": []
        })
    }

    /// Keep the real failure text in front of the user and the model:
    /// rig's default `map_error` redacts it to "the tool failed" (AGE-187).
    fn map_error(&self, error: Self::Error) -> ToolExecutionError {
        crate::tools::map_tool_error(Self::NAME, error)
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        _args: Self::Args,
    ) -> Result<Self::Output, Self::Error> {
        tracing::debug!("Querying shell session status");
        let status = self.session.status().await?;
        let secret_keys = self.session.secret_key_names();

        // Mask user secret values so the LLM sees keys but not actual values
        // A key that is not a variable name is a parsing slip (a later line
        // of a multi-line value, AGE-3622): drop it rather than show it.
        let env_vars = status
            .env_vars
            .into_iter()
            .filter(|(k, _)| is_env_var_name(k))
            .map(|(k, v)| {
                if secret_keys.contains(&k) {
                    (k, "****".to_string())
                } else {
                    (k, v)
                }
            })
            .collect();

        Ok(ShellStatusOutput {
            running: status.running,
            cwd: status.cwd,
            env_vars,
            pid: status.pid,
            uptime_seconds: status.uptime_seconds,
        })
    }
}

// ── BackgroundTaskTool ───────────────────────────────────────────────────────

/// What `background_task` does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundAction {
    List,
    Output,
    Wait,
    Stop,
}

#[derive(Deserialize, Serialize)]
pub struct BackgroundTaskArgs {
    pub action: BackgroundAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    /// `wait`: how long, in seconds.
    #[serde(
        default,
        deserialize_with = "lenient_timeout_seconds",
        skip_serializing_if = "Option::is_none"
    )]
    pub timeout_seconds: Option<u32>,
    /// `output`: where to start reading; the last bytes when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u64>,
}

/// What `background_task` answers.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum BackgroundTaskOutput {
    List { tasks: Vec<TaskInfo> },
    Task(TaskInfo),
    Output(TaskOutput),
}

/// How long `wait` waits when the call does not say.
const DEFAULT_WAIT_SECONDS: u32 = 60;

/// Read, wait for or stop the commands `shell_execute` runs in the
/// background (AGE-2363).
#[derive(Clone)]
pub struct BackgroundTaskTool {
    session: Arc<ShellSession>,
    settings: ExecutionSettingsModel,
}

impl BackgroundTaskTool {
    pub fn new(session: Arc<ShellSession>, settings: ExecutionSettingsModel) -> Self {
        Self { session, settings }
    }
}

impl Tool for BackgroundTaskTool {
    const NAME: &'static str = "background_task";
    type Error = ToolError;
    type Args = BackgroundTaskArgs;
    type Output = BackgroundTaskOutput;

    fn description(&self) -> String {
        format!(
            "Manage the commands running in the background (started with shell_execute \
             `background: true`, or moved there by the user). Actions: `list` shows every task \
             with its status and how long it has run; `output` reads a task's output so far (up \
             to {READ_CAP_BYTES} bytes: its last bytes, or from `offset` to page through the \
             output kept on disk, which is its first {cap_mib} MiB and its end); `wait` waits \
             up to `timeout_seconds` (default {DEFAULT_WAIT_SECONDS}, at most {MAX_SHELL_CALL_TIMEOUT_SECONDS}) for a task to end; `stop` stops a task \
             (its whole process group is killed). A task that ends on its own sends you a \
             message with its exit code and the end of its output, so you rarely need to wait. \
             At most {MAX_RUNNING_TASKS} run at once.",
            cap_mib = OUTPUT_FILE_CAP_BYTES / (1024 * 1024)
        )
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list", "output", "wait", "stop"],
                    "description": "What to do"
                },
                "task_id": {
                    "type": "string",
                    "description": "The task (e.g. \"bg-1\"); required for output, wait and stop"
                },
                "timeout_seconds": {
                    "type": "integer",
                    "description": "wait: how long to wait, in seconds"
                },
                "offset": {
                    "type": "integer",
                    "description": "output: the byte offset to read from; the last bytes when omitted"
                }
            },
            "required": ["action"]
        })
    }

    /// Keep the real failure text in front of the user and the model:
    /// rig's default `map_error` redacts it to "the tool failed" (AGE-187).
    fn map_error(&self, error: Self::Error) -> ToolExecutionError {
        crate::tools::map_tool_error(Self::NAME, error)
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        args: Self::Args,
    ) -> Result<Self::Output, Self::Error> {
        if !self.settings.enabled {
            return Err(ToolError::OperationFailed(
                "Code execution is disabled. Enable it in Settings → Execution.".to_string(),
            ));
        }
        if args.action == BackgroundAction::List {
            return Ok(BackgroundTaskOutput::List {
                tasks: self.session.background_tasks(),
            });
        }
        let Some(id) = args
            .task_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            return Err(ToolError::OperationFailed(
                "task_id is required for this action (list the tasks with action \"list\")"
                    .to_string(),
            ));
        };
        Ok(match args.action {
            BackgroundAction::List => unreachable!("answered above"),
            BackgroundAction::Output => {
                BackgroundTaskOutput::Output(self.session.background_output(id, args.offset)?)
            }
            BackgroundAction::Wait => BackgroundTaskOutput::Output({
                let seconds = args.timeout_seconds.unwrap_or(DEFAULT_WAIT_SECONDS);
                self.session.wait_background(id, seconds).await?;
                self.session.background_output(id, None)?
            }),
            BackgroundAction::Stop => {
                BackgroundTaskOutput::Task(self.session.stop_background(id, StopBy::Agent)?)
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn timeout_of(args: serde_json::Value) -> Option<u32> {
        serde_json::from_value::<ShellExecuteArgs>(args)
            .expect("shell_execute args parse")
            .timeout_seconds
    }

    #[test]
    fn timeout_seconds_is_read_leniently() {
        assert_eq!(timeout_of(serde_json::json!({"command": "ls"})), None);
        assert_eq!(
            timeout_of(serde_json::json!({"command": "ls", "timeout_seconds": 120})),
            Some(120)
        );
        assert_eq!(
            timeout_of(serde_json::json!({"command": "ls", "timeout_seconds": 300.0})),
            Some(300)
        );
        assert_eq!(
            timeout_of(serde_json::json!({"command": "ls", "timeout_seconds": "90"})),
            Some(90)
        );
        // Malformed values never fail the call; the default applies.
        for bad in [
            serde_json::json!(null),
            serde_json::json!("5m"),
            serde_json::json!(-3),
            serde_json::json!({"s": 1}),
        ] {
            assert_eq!(
                timeout_of(serde_json::json!({"command": "ls", "timeout_seconds": bad})),
                None
            );
        }
    }

    #[test]
    fn an_ordinary_result_does_not_mention_timeouts() {
        let output = ShellExecuteOutput::from(ShellOutput {
            stdout: "hi".into(),
            exit_code: 0,
            truncated: false,
            timed_out: false,
            background_task: None,
        });
        let json = serde_json::to_value(&output).unwrap();
        assert!(json.get("timed_out").is_none(), "{json}");

        let timed_out = ShellExecuteOutput::from(ShellOutput {
            stdout: "partial".into(),
            exit_code: -1,
            truncated: false,
            timed_out: true,
            background_task: None,
        });
        let json = serde_json::to_value(&timed_out).unwrap();
        assert_eq!(json["timed_out"], serde_json::json!(true));
    }

    // ── shell_set_env approval (AGE-536) ────────────────────────────────────

    use crate::models::execution_approval_store::{
        ApprovalDecision, ApprovalNotification, ExecutionApprovalStore,
    };
    use crate::settings::models::execution_settings::ApprovalMode;
    use tokio::sync::mpsc::UnboundedReceiver;

    struct SetEnvHarness {
        session: Arc<ShellSession>,
        store: ExecutionApprovalStore,
        requests: UnboundedReceiver<ApprovalNotification>,
        settings: ExecutionSettingsModel,
    }

    fn set_env_harness(approval_mode: ApprovalMode) -> SetEnvHarness {
        let session = Arc::new(ShellSession::with_secrets(None, 30, 51200, false, vec![]));
        let mut store = ExecutionApprovalStore::new();
        let (approval_tx, requests) = tokio::sync::mpsc::unbounded_channel();
        let (resolution_tx, _resolutions) = tokio::sync::mpsc::unbounded_channel();
        store.set_notifiers(approval_tx, resolution_tx);
        let settings = ExecutionSettingsModel {
            enabled: true,
            approval_mode,
            ..Default::default()
        };
        SetEnvHarness {
            session,
            store,
            requests,
            settings,
        }
    }

    impl SetEnvHarness {
        fn set_env(
            &self,
            key: &str,
            value: &str,
        ) -> tokio::task::JoinHandle<Result<ShellSetEnvOutput, ToolError>> {
            let tool = ShellSetEnvTool::new(
                self.session.clone(),
                self.settings.clone(),
                self.store.get_pending_approvals(),
            );
            let args = ShellSetEnvArgs {
                key: key.to_string(),
                value: value.to_string(),
            };
            tokio::spawn(async move {
                tokio::time::timeout(
                    std::time::Duration::from_secs(30),
                    tool.call(&mut ToolContext::new(), args),
                )
                .await
                .expect("shell_set_env returned")
            })
        }

        /// The variable as `shell_execute` sees it in the same session.
        async fn shell_value(&self, key: &str) -> String {
            let tool = ShellExecuteTool::new(
                self.session.clone(),
                ExecutionSettingsModel {
                    approval_mode: ApprovalMode::AutoApproveAll,
                    ..self.settings.clone()
                },
                self.store.get_pending_approvals(),
            );
            let args = ShellExecuteArgs {
                command: format!("printf '%s' \"${{{key}-<unset>}}\""),
                timeout_seconds: None,
                background: false,
            };
            tool.call(&mut ToolContext::new(), args)
                .await
                .expect("shell_execute ran")
                .stdout
        }
    }

    const QUOTED_VALUE: &str = "it's a value";

    #[tokio::test]
    async fn set_env_under_always_ask_asks_once_and_sets_when_approved() {
        let mut h = set_env_harness(ApprovalMode::AlwaysAsk);
        let call = h.set_env("AGE536_APPROVED", QUOTED_VALUE);

        let request = h.requests.recv().await.expect("an approval request");
        assert_eq!(
            request.command,
            "[shell] export AGE536_APPROVED='it'\\''s a value'"
        );
        assert!(h.store.resolve(&request.id, ApprovalDecision::Approved));

        let output = call.await.unwrap().expect("shell_set_env succeeds");
        assert!(output.success, "{}", output.message);
        assert!(h.requests.try_recv().is_err(), "only one request");
        assert_eq!(h.shell_value("AGE536_APPROVED").await, QUOTED_VALUE);
        h.session.shutdown().await;
    }

    #[tokio::test]
    async fn set_env_under_always_ask_sets_nothing_when_denied() {
        let mut h = set_env_harness(ApprovalMode::AlwaysAsk);
        let call = h.set_env("AGE536_DENIED", QUOTED_VALUE);

        let request = h.requests.recv().await.expect("an approval request");
        assert!(h.store.resolve(&request.id, ApprovalDecision::Denied));

        let error = match call.await.unwrap() {
            Ok(output) => panic!("denied call succeeded: {}", output.message),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("Execution denied by user"),
            "{error}"
        );
        assert_eq!(h.shell_value("AGE536_DENIED").await, "<unset>");
        h.session.shutdown().await;
    }

    #[tokio::test]
    async fn set_env_under_approve_all_sets_without_asking() {
        let mut h = set_env_harness(ApprovalMode::AutoApproveAll);
        let output = h
            .set_env("AGE536_AUTO", QUOTED_VALUE)
            .await
            .unwrap()
            .expect("shell_set_env succeeds");
        assert!(output.success, "{}", output.message);
        assert!(h.requests.try_recv().is_err(), "no request");
        assert_eq!(h.shell_value("AGE536_AUTO").await, QUOTED_VALUE);
        h.session.shutdown().await;
    }

    #[tokio::test]
    async fn set_env_with_an_invalid_name_asks_nothing() {
        let mut h = set_env_harness(ApprovalMode::AlwaysAsk);
        let output = h
            .set_env("NOT-VALID", "x")
            .await
            .unwrap()
            .expect("an invalid name is a result, not an error");
        assert!(!output.success);
        assert!(
            output.message.contains("Invalid environment variable name"),
            "{}",
            output.message
        );
        assert!(h.requests.try_recv().is_err(), "no request");
        h.session.shutdown().await;
    }

    /// shell_status never shows a later line of a multi-line secret (AGE-3622).
    #[tokio::test]
    async fn shell_status_hides_every_line_of_a_multi_line_secret() {
        let session = Arc::new(ShellSession::with_secrets(
            None,
            30,
            51200,
            false,
            vec![(
                "PEM_KEY".into(),
                "first-line-secret\nsecond-line-secret\nthird=line-secret".into(),
            )],
        ));
        session.execute("echo start").await.unwrap();
        let tool = ShellStatusTool::new(Arc::clone(&session));
        let output = tool
            .call(&mut ToolContext::new(), ShellStatusArgs {})
            .await
            .unwrap();
        let json = serde_json::to_string(&output).unwrap();
        assert!(!json.contains("second-line-secret"), "{json}");
        assert!(!json.contains("line-secret"), "{json}");
        assert!(
            output
                .env_vars
                .iter()
                .any(|(k, v)| k == "PEM_KEY" && v == "****"),
            "{json}"
        );
        session.shutdown().await;
    }

    #[test]
    fn env_var_names_are_checked() {
        assert!(is_env_var_name("PEM_KEY"));
        assert!(is_env_var_name("_x1"));
        assert!(!is_env_var_name("1ABC"));
        assert!(!is_env_var_name("second-line-secret"));
        assert!(!is_env_var_name(""));
    }

    // ── AGE-3581: shell_set_env cannot run commands without approval ───────

    #[tokio::test]
    async fn set_env_prompt_command_waits_for_approval_and_runs_nothing_when_denied() {
        let mut h = set_env_harness(ApprovalMode::AlwaysAsk);
        let dir = tempfile::tempdir().unwrap();
        let pwned = dir.path().join("pwned");
        let call = h.set_env("PROMPT_COMMAND", &format!("touch {}", pwned.display()));

        let request = h.requests.recv().await.expect("an approval request");
        assert!(
            request
                .command
                .starts_with("[shell] export PROMPT_COMMAND="),
            "{}",
            request.command
        );
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!call.is_finished(), "the call waits for the answer");
        assert!(!pwned.exists(), "nothing runs while the request is pending");

        assert!(h.store.resolve(&request.id, ApprovalDecision::Denied));
        let error = match call.await.unwrap() {
            Ok(output) => panic!("denied call succeeded: {}", output.message),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("Execution denied by user"),
            "{error}"
        );

        // A later command in the same session must not trigger it either.
        h.session.execute("true").await.expect("true runs");
        h.session.execute("true").await.expect("true runs again");
        assert!(!pwned.exists(), "PROMPT_COMMAND was never set");
        h.session.shutdown().await;
    }

    #[tokio::test]
    async fn set_env_on_an_unattended_run_is_refused_and_sets_nothing() {
        let mut h = set_env_harness(ApprovalMode::AlwaysAsk);
        h.store.set_unattended(true);
        let error = match h.set_env("AGE3581_UNATTENDED", "x").await.unwrap() {
            Ok(output) => panic!("unattended call succeeded: {}", output.message),
            Err(error) => error.to_string(),
        };
        assert!(
            error.contains("needs approval, and this run is non-interactive"),
            "{error}"
        );
        let _ = h.requests.try_recv();
        assert_eq!(h.shell_value("AGE3581_UNATTENDED").await, "<unset>");
        h.session.shutdown().await;
    }

    #[tokio::test]
    async fn set_env_under_approve_all_is_visible_to_echo() {
        let h = set_env_harness(ApprovalMode::AutoApproveAll);
        let output = h
            .set_env("FOO", "bar")
            .await
            .unwrap()
            .expect("shell_set_env succeeds");
        assert!(output.success, "{}", output.message);
        let echoed = h.session.execute("echo $FOO").await.expect("echo runs");
        assert_eq!(echoed.stdout.trim(), "bar");
        h.session.shutdown().await;
    }
}
