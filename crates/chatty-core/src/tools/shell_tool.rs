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

    /// Ask for approval the way the settings say; whether it was given,
    /// and whether it was asked for a sandboxed shell (a background command
    /// must run sandboxed then, AGE-2363).
    async fn request_approval(&self, command: &str) -> anyhow::Result<(bool, bool)> {
        let is_sandboxed = self.session.is_sandboxed().await;
        request_execution_approval(
            &self.pending_approvals,
            &self.settings.approval_mode,
            &format!("[shell] {}", command),
            is_sandboxed,
        )
        .await
        .map_err(|error| match error.downcast_ref::<NonInteractiveDenial>() {
            // Say why the shell is unsandboxed, not just that it is (AGE-917).
            Some(denial) => anyhow::anyhow!(
                denial.message(self.session.sandbox_unavailable_reason().as_deref())
            ),
            None => error,
        })
        .map(|approved| (approved, is_sandboxed))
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

        let (approved, approved_sandboxed) = self.request_approval(&args.command).await?;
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
}

impl ShellSetEnvTool {
    pub fn new(session: Arc<ShellSession>, settings: ExecutionSettingsModel) -> Self {
        Self { session, settings }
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

        tracing::debug!(key = %args.key, "Setting env var in shell session");
        match self.session.set_env(&args.key, &args.value).await {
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
        let env_vars = status
            .env_vars
            .into_iter()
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
}
