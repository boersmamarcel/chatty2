use super::*;

impl ShellSession {
    // ── Background tasks (AGE-2363) ─────────────────────────────────────────

    /// Turn background tasks on for this session: the receiver hears when
    /// one starts, is stopped or ends (with the note for the agent). Only an
    /// owner that delivers those notes to the conversation calls this — the
    /// interactive frontends; without it `shell_execute` keeps its
    /// `background` flag off. A second call replaces the first's channel.
    pub fn enable_background(&self) -> tokio::sync::mpsc::UnboundedReceiver<BackgroundEvent> {
        self.background.enable()
    }

    /// Whether a command can run in the background here: someone listens
    /// for its end.
    pub fn background_available(&self) -> bool {
        self.background.available()
    }

    /// Run `command` in the background: in a shell of its own, started the
    /// way the persistent one is (same sandbox, secrets and login profile),
    /// in the workspace directory. Returns once the command was sent.
    ///
    /// `approved_sandboxed`: the command was approved for a sandboxed shell
    /// (the persistent one was sandboxed when it was asked). The new shell
    /// can still end up outside the sandbox — a sandboxed shell that dies
    /// before its first prompt falls back to the host — and then the command
    /// is not run: that approval does not cover the host.
    pub async fn start_background(
        &self,
        command: &str,
        approved_sandboxed: bool,
    ) -> Result<TaskInfo> {
        if !self.background.available() {
            return Err(anyhow!("background tasks are not available in this run"));
        }
        self.background.check_room()?;
        let mut slot = None;
        self.start_in(&mut slot, false).await?;
        let proc = slot.ok_or_else(|| anyhow!("the background shell did not start"))?;
        if approved_sandboxed && !proc.is_sandboxed {
            let refused = anyhow!(
                "the background shell started outside the sandbox ({}), but the command was \
                 approved to run sandboxed; it was not run. Run it in the foreground instead.",
                proc.unsandboxed_reason
                    .as_deref()
                    .unwrap_or("the sandbox is not available")
            );
            proc.kill();
            return Err(refused);
        }
        self.send_command(&proc, command, false)?;
        Ok(self.background.adopt(proc, command))
    }

    /// The agent's command running in the foreground now, if one is and it
    /// could be moved to the background.
    pub fn foreground_command(&self) -> Option<String> {
        if !self.background.available() {
            return None;
        }
        self.foreground
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|(_, command)| command.clone())
    }

    /// Move the agent's running foreground command to the background (the
    /// user's Ctrl+B, a desktop button, "send now"): the persistent shell
    /// running it becomes a task, the command's tool call returns at once
    /// with the task id, and the next command starts a new shell. `None`
    /// when no agent command runs, background tasks are off, or
    /// [`MAX_RUNNING_TASKS`] already run.
    pub fn detach_foreground(&self) -> Option<TaskInfo> {
        if !self.background.available() || self.background.check_room().is_err() {
            return None;
        }
        let (proc, command, id) = {
            // The task's id is recorded before the slot's lock is let go:
            // the waiting command reads both under it. Nothing else is
            // locked meanwhile (the waiting command holds the shell's tap
            // while it asks for this lock).
            let mut slot = self.foreground.lock().unwrap_or_else(|e| e.into_inner());
            let (proc, command) = slot.take()?;
            let id = self.background.next_id();
            *self.detached.lock().unwrap_or_else(|e| e.into_inner()) = Some(id.clone());
            (proc, command, id)
        };
        let tap = Arc::clone(&proc.tap);
        let task = self.background.adopt_as(id, proc, &command);
        self.set_live(None);
        // Wake the waiting command.
        tap.update(|_| {});
        Some(task)
    }

    /// Tests: cap background tasks' output files at `bytes`.
    #[cfg(test)]
    pub(crate) fn set_background_log_cap(&self, bytes: u64) {
        self.background.set_log_cap(bytes);
    }

    /// Every background task of this session, oldest first.
    pub fn background_tasks(&self) -> Vec<TaskInfo> {
        self.background.list()
    }

    /// Stop a background task: its shell's process group is killed.
    pub fn stop_background(&self, id: &str, by: StopBy) -> Result<TaskInfo> {
        self.background.stop(id, by)
    }

    /// Wait up to `seconds` (capped at [`MAX_SHELL_CALL_TIMEOUT_SECONDS`])
    /// for a background task to end.
    pub async fn wait_background(&self, id: &str, seconds: u32) -> Result<TaskInfo> {
        let seconds = seconds.min(MAX_SHELL_CALL_TIMEOUT_SECONDS);
        self.background
            .wait(id, Duration::from_secs(seconds as u64))
            .await
    }

    /// Up to [`READ_CAP_BYTES`] of a background task's output, from
    /// `offset`, or its last bytes.
    pub fn background_output(&self, id: &str, offset: Option<u64>) -> Result<TaskOutput> {
        self.background.output(id, offset)
    }

    /// The command that sets `key` to `value` in the shell: `export KEY='value'`,
    /// the value single-quoted so nothing in it expands. Fails for a name that is
    /// not only alphanumerics and underscores. `shell_set_env` shows exactly this
    /// command on its approval card (AGE-536).
    pub(crate) fn set_env_command(key: &str, value: &str) -> Result<String> {
        // Validate key contains only safe characters
        if !key.chars().all(|c| c.is_alphanumeric() || c == '_') {
            return Err(anyhow!(
                "Invalid environment variable name '{}': only alphanumeric and underscore allowed",
                key
            ));
        }

        // Use single quotes for value to prevent expansion, escaping single quotes
        let escaped_value = value.replace('\'', "'\\''");
        Ok(format!("export {}='{}'", key, escaped_value))
    }

    /// Set an environment variable in the shell session.
    pub async fn set_env(&self, key: &str, value: &str) -> Result<ShellOutput> {
        let command = Self::set_env_command(key, value)?;
        self.execute(&command).await
    }

    /// Change the working directory of the shell session.
    ///
    /// If a workspace directory is configured, the target path must be within it.
    pub async fn cd(&self, path: &str) -> Result<ShellOutput> {
        // If workspace is set, validate the path stays within bounds
        if let Some(ref workspace) = self.workspace_dir {
            // Resolve the path relative to current working directory in the shell
            // We do this inside the shell itself for accuracy
            let check_cmd = format!(
                "target_dir=$(cd {} 2>/dev/null && pwd) && \
                 case \"$target_dir\" in {}*) echo \"OK\";; *) echo \"DENIED\";; esac",
                shell_escape(path),
                shell_escape(workspace)
            );

            let check_result = self.execute(&check_cmd).await?;
            if check_result.stdout.trim() == "DENIED" {
                return Err(anyhow!(
                    "Cannot change directory to '{}': path is outside workspace '{}'",
                    path,
                    workspace
                ));
            }
        }

        self.execute(&format!("cd {}", shell_escape(path))).await
    }

    /// Get the current status of the shell session.
    pub async fn status(&self) -> Result<ShellStatus> {
        let process = self.process.lock().await;
        if process.is_none() {
            let uptime = SystemTime::now()
                .duration_since(self.created_at)
                .unwrap_or_default()
                .as_secs();

            return Ok(ShellStatus {
                running: false,
                cwd: self
                    .workspace_dir
                    .clone()
                    .unwrap_or_else(|| "unknown".to_string()),
                env_vars: Vec::new(),
                pid: None,
                uptime_seconds: uptime,
            });
        }
        drop(process);

        // Get cwd and env from the running shell
        let cwd_result = self.execute("pwd").await?;
        let env_result = self.run("env", None, false).await?;

        let cwd = cwd_result.stdout.trim().to_string();
        let env_text = mask_secret_values(&env_result.stdout, &self.startup_env_vars);
        let env_vars = parse_env_output(&env_text);

        let pid = {
            let process = self.process.lock().await;
            process.as_ref().and_then(|p| p.terminal.pid())
        };

        let uptime = SystemTime::now()
            .duration_since(self.created_at)
            .unwrap_or_default()
            .as_secs();

        Ok(ShellStatus {
            running: true,
            cwd,
            env_vars,
            pid,
            uptime_seconds: uptime,
        })
    }

    /// Shut down the shell session, killing the bash process.
    pub async fn shutdown(&self) {
        self.background.stop_all();
        let mut process = self.process.lock().await;
        if let Some(proc) = process.take() {
            debug!("Shutting down shell session");
            proc.kill();
            self.set_live(None);
        }
    }

    /// Check if the session has a running process
    pub async fn is_running(&self) -> bool {
        let process = self.process.lock().await;
        process.is_some()
    }
}

/// Replace every occurrence of each non-empty secret value in `text` with
/// `****`, longest first, on the whole text: a multi-line value (a PEM key)
/// is replaced as one piece before the text is split into lines (AGE-3622).
fn mask_secret_values(text: &str, secrets: &[(String, String)]) -> String {
    let mut values: Vec<&str> = secrets
        .iter()
        .map(|(_, v)| v.as_str())
        .filter(|v| !v.is_empty())
        .collect();
    values.sort_by_key(|v| std::cmp::Reverse(v.len()));
    let mut out = text.to_string();
    for value in values {
        out = out.replace(value, "****");
    }
    out
}

/// Whether `key` is a shell variable name: `[A-Za-z_][A-Za-z0-9_]*`.
fn is_env_var_name(key: &str) -> bool {
    let mut chars = key.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Split the output of `env` into pairs. A line that does not start with
/// `NAME=` continues the previous value (joined with a newline) rather than
/// becoming a pair of its own. Internal/noisy names are dropped.
fn parse_env_output(text: &str) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        match line.split_once('=') {
            Some((key, value)) if is_env_var_name(key) => {
                pairs.push((key.to_string(), value.to_string()));
            }
            _ => {
                // A line before any pair has nothing to continue: drop it.
                if let Some((_, value)) = pairs.last_mut() {
                    value.push('\n');
                    value.push_str(line);
                }
            }
        }
    }
    pairs
        .into_iter()
        .filter(|(key, _)| !(key.starts_with("__chatty") || key.starts_with("BASH_")))
        .collect()
}
