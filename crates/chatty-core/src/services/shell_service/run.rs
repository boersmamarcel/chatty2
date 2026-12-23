use super::*;

impl ShellSession {
    /// Execute a command in the persistent shell session, using the
    /// session's configured default timeout.
    ///
    /// The command's stdout and stderr both go to the terminal, so they are
    /// merged. Returns the combined output and exit code.
    pub async fn execute(&self, command: &str) -> Result<ShellOutput> {
        self.execute_with_timeout(command, None).await
    }

    /// Execute a command in the persistent shell session, optionally
    /// overriding the session's configured default timeout for this one
    /// call. The override is bounded by [`MAX_SHELL_CALL_TIMEOUT_SECONDS`].
    ///
    /// The command's stdout and stderr both go to the terminal, so they are
    /// merged. Returns the combined output and exit code. If the command
    /// times out, this does not error: it returns whatever output was
    /// captured before the session was killed, with a note appended saying
    /// the command timed out (`timed_out: true`) so the caller sees the
    /// partial progress instead of losing it.
    ///
    /// The command is only sent when the shell is at an empty prompt. If
    /// someone is typing at it or running something from a terminal view,
    /// this waits up to [`BUSY_WAIT`] and then fails saying so; it never
    /// types into a running program.
    pub async fn execute_with_timeout(
        &self,
        command: &str,
        timeout_override: Option<u32>,
    ) -> Result<ShellOutput> {
        self.run(command, timeout_override, true).await
    }

    /// [`Self::execute_with_timeout`], with the output cap optional: `status`
    /// reads the whole environment, which the cap for model-facing output
    /// would cut the middle out of.
    ///
    /// After every command, on every return path, a `commondir` planted in
    /// a plain repository's `.git` is removed, so the user's own git does
    /// not follow it to a config the command wrote (AGE-3585). A background
    /// process can still plant one between commands; this only narrows
    /// that window.
    pub(super) async fn run(
        &self,
        command: &str,
        timeout_override: Option<u32>,
        bound: bool,
    ) -> Result<ShellOutput> {
        let result = self.run_inner(command, timeout_override, bound).await;
        if let Some(workspace) = &self.workspace_dir {
            worktree_git::remove_planted_commondir(std::path::Path::new(workspace));
        }
        result
    }

    async fn run_inner(
        &self,
        command: &str,
        timeout_override: Option<u32>,
        bound: bool,
    ) -> Result<ShellOutput> {
        let effective_timeout_seconds =
            resolve_call_timeout_seconds(self.timeout_seconds, timeout_override);

        let mut process = self.process.lock().await;
        self.ensure_started(&mut process).await?;

        // SAFETY: ensure_started() guarantees process is Some on Ok return
        let proc = process.as_mut().unwrap();

        // A view shows what waits for the human while it waits (not the
        // moment between our last command's end and the next prompt).
        let held = {
            let state = proc.tap.lock();
            state.busy().is_some() && !state.lost_prompt()
        };
        let _waiting = held.then(|| Waiting::set(&self.waiting, command));
        let at_prompt = proc
            .tap
            .wait_for(Instant::now() + BUSY_WAIT, |state| {
                state.busy().is_none().then_some(())
            })
            .await;
        let mut restarted = false;
        if at_prompt.is_none() {
            // No prompt yet, nothing running, nobody typing: give the shell
            // until it has been quiet for LOST_PROMPT_QUIET.
            loop {
                let (free, lost_prompt, quiet) = {
                    let state = proc.tap.lock();
                    (
                        state.busy().is_none(),
                        state.lost_prompt(),
                        state.last_output.elapsed(),
                    )
                };
                if free || !lost_prompt || quiet >= LOST_PROMPT_QUIET {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let (free, reason, lost_prompt, agent_last) = {
                let state = proc.tap.lock();
                (
                    state.busy().is_none(),
                    state.busy().unwrap_or_default(),
                    state.lost_prompt(),
                    state.agent_last,
                )
            };
            if !free && !lost_prompt {
                // Someone is typing, or a command they started is running.
                return Err(anyhow!(
                    "the terminal is busy: {reason}. The command was not sent; \
                     run it again once the shell is back at its prompt."
                ));
            }
            // Quiet, no prompt, nothing running, nobody typing. After our
            // own command that is a prompt without its marks: go ahead.
            // Otherwise the shell is stuck; never refuse forever, restart
            // it like a timeout does.
            if !free && !agent_last {
                warn!("Shell lost its prompt, restarting the session");
                if let Some(stuck) = process.take() {
                    stuck.kill();
                }
                self.set_live(None);
                self.ensure_started(&mut process).await?;
                restarted = true;
            }
        }
        drop(_waiting);
        // SAFETY: still Some, or just restarted by ensure_started()
        let proc = process.as_mut().unwrap();
        let tap = Arc::clone(&proc.tap);
        let command_file = self.send_command(proc, command, true)?;

        // While the command runs, its shell waits in `foreground`, where the
        // user can move it to the background (AGE-2363); it is back in its
        // slot when the wait ends, however it ends.
        let mut parked = Parked::new(&mut process, &self.foreground, command);
        let deadline = Instant::now() + Duration::from_secs(effective_timeout_seconds as u64);
        let foreground = &self.foreground;
        let ended = tap
            .wait_for(deadline, |state| {
                // Under the slot's lock, so a move to the background either
                // takes the shell before the command ends or not at all.
                let mut slot = foreground.lock().unwrap_or_else(|e| e.into_inner());
                if slot.is_none() {
                    return Some(Ended::Detached);
                }
                if let Some((output, exit_code)) =
                    state.command.as_mut().and_then(|c| c.done.take())
                {
                    let (proc, _) = slot.take().expect("checked above");
                    return Some(Ended::Done(output, exit_code, false, proc));
                }
                let exit_code = state.exited?;
                // `exit N`: the shell is gone; what it printed since the
                // command started is the output.
                let capturing = state.command.as_ref().is_some_and(|c| c.capturing);
                let output = if capturing {
                    state.scanner.text_mut().take()
                } else {
                    String::new()
                };
                let (proc, _) = slot.take().expect("checked above");
                Some(Ended::Done(output, exit_code, true, proc))
            })
            .await;
        let finished = match ended {
            Some(Ended::Done(output, exit_code, shell_exited, proc)) => {
                parked.put_back(proc);
                Some((output, exit_code, shell_exited))
            }
            // The deadline passed: unless the user moved it away just then,
            // the command timed out.
            None if parked.reclaim() => None,
            Some(Ended::Detached) | None => {
                drop(parked);
                let task = self
                    .detached
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                    .unwrap_or_default();
                return Ok(ShellOutput {
                    stdout: format!(
                        "[shell_execute: the user moved this command to the background as task \
                         {task}; it keeps running. Its result arrives as a message when it \
                         ends; use background_task to read its output, wait for it or stop it. \
                         The next shell_execute starts a new shell: the working directory and \
                         exported variables are back to their defaults.]"
                    ),
                    exit_code: -1,
                    truncated: false,
                    timed_out: false,
                    background_task: Some(task),
                });
            }
        };
        drop(parked);
        let _ = std::fs::remove_file(&command_file);
        // Said at the end of the result, like the timeout note.
        let restart_note = restarted.then_some(
            "[shell_execute: the shell had lost its prompt and was restarted before this \
             command ran: the working directory and any exported variables were back to \
             their defaults.]",
        );

        match finished {
            Some((mut output, exit_code, shell_exited)) => {
                if let Some(proc) = process.as_ref() {
                    proc.tap.lock().command = None;
                }
                if shell_exited {
                    // An interactive bash says `exit` as it leaves; the old
                    // non-interactive shell did not.
                    strip_exit_notice(&mut output);
                    process.take();
                    self.set_live(None);
                }

                // The piped shell's end marker began with a newline, so the
                // text it capped was one `\n` longer; keep omission counts
                // the same.
                output.push('\n');
                let truncated = bound && Self::bound_output(&mut output, self.max_output_bytes);
                let mut stdout = output.trim_end().to_string();
                if let Some(note) = restart_note {
                    if !stdout.is_empty() {
                        stdout.push('\n');
                    }
                    stdout.push_str(note);
                }

                Ok(ShellOutput {
                    stdout,
                    exit_code,
                    truncated,
                    timed_out: false,
                    background_task: None,
                })
            }
            None => {
                // Timeout - the process may be stuck. Kill it and respawn on
                // next use, but keep whatever output the command produced
                // before that instead of discarding it (AGE evidence: models
                // were retrying with hand-written `timeout N ... &`
                // wrappers because the error swallowed all prior output).
                warn!(
                    timeout = effective_timeout_seconds,
                    "Shell command timed out, killing session"
                );
                let mut output = {
                    let mut state = tap.lock();
                    let capturing = state.command.as_ref().is_some_and(|c| c.capturing);
                    if capturing {
                        state.scanner.text_mut().take()
                    } else {
                        String::new()
                    }
                };
                // The shell leads its own process group, and no job control
                // keeps the command in it; bubblewrap's `--die-with-parent`
                // and PID namespace take a sandboxed one down with bwrap.
                if let Some(proc) = process.take() {
                    proc.kill();
                }
                self.set_live(None);

                let truncated = bound && Self::bound_output(&mut output, self.max_output_bytes);
                let mut stdout = output.trim_end().to_string();
                if !stdout.is_empty() {
                    stdout.push('\n');
                }
                stdout.push_str(&format!(
                    "[shell_execute: command timed out after {} seconds and was killed; \
                     output above is partial. The shell session was restarted: the working \
                     directory and any exported variables are back to their defaults.]",
                    effective_timeout_seconds
                ));
                if let Some(note) = restart_note {
                    stdout.push('\n');
                    stdout.push_str(note);
                }

                Ok(ShellOutput {
                    stdout,
                    exit_code: -1,
                    truncated,
                    timed_out: true,
                    background_task: None,
                })
            }
        }
    }

    /// Send `command` to `proc`'s shell, which is at an empty prompt: write
    /// it to a private file and type the one short line that sources it
    /// through [`RUNNER`]. The command never goes through readline. Its
    /// file, for the caller to remove once the command ended. `record`
    /// keeps it in [`Self::agent_commands`] (the persistent shell's, for a
    /// view).
    pub(super) fn send_command(
        &self,
        proc: &ShellProcess,
        command: &str,
        record: bool,
    ) -> Result<std::path::PathBuf> {
        let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
        let command_file = proc.dir.path().join(format!("cmd-{id}"));
        write_private(&command_file, format!("{command}\n").as_bytes())?;
        let column = {
            let mut state = proc.tap.lock();
            state.command = Some(AgentCommand {
                id: id.clone(),
                command: command.to_string(),
                capturing: false,
                done: None,
            });
            state.prompt_width
        };

        if record {
            let mut history = self.history.lock().unwrap_or_else(|e| e.into_inner());
            if history.len() == AGENT_HISTORY {
                history.pop_front();
            }
            history.push_back((id.clone(), command.to_string()));
        }

        let line = format!(" . \"$__chatty_r\" {id} {column}\r");
        if let Err(e) = proc.terminal.write(line.as_bytes()) {
            let _ = std::fs::remove_file(&command_file);
            return Err(anyhow!("Failed to write to the shell's terminal: {}", e));
        }
        Ok(command_file)
    }
}

/// How the wait for an agent command ended.
enum Ended {
    /// Its end mark (or the shell's exit): output, exit code, whether the
    /// shell exited, and the shell, out of the foreground slot.
    Done(String, i32, bool, ShellProcess),
    /// The user moved it to the background.
    Detached,
}

/// The persistent shell, parked in [`ShellSession::foreground`] while an
/// agent command runs (AGE-2363). Back in its slot when the wait ends —
/// also when the wait is dropped (a cancelled turn) — unless the user moved
/// it to the background meanwhile.
struct Parked<'a> {
    slot: &'a mut Option<ShellProcess>,
    foreground: &'a std::sync::Mutex<Option<(ShellProcess, String)>>,
}

impl<'a> Parked<'a> {
    fn new(
        slot: &'a mut Option<ShellProcess>,
        foreground: &'a std::sync::Mutex<Option<(ShellProcess, String)>>,
        command: &str,
    ) -> Self {
        if let Some(proc) = slot.take() {
            *foreground.lock().unwrap_or_else(|e| e.into_inner()) =
                Some((proc, command.to_string()));
        }
        Self { slot, foreground }
    }

    fn put_back(&mut self, proc: ShellProcess) {
        *self.slot = Some(proc);
    }

    /// Back from the foreground slot; `false` when it is not there (moved
    /// to the background).
    fn reclaim(&mut self) -> bool {
        match self
            .foreground
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            Some((proc, _)) => {
                *self.slot = Some(proc);
                true
            }
            None => false,
        }
    }
}

impl Drop for Parked<'_> {
    fn drop(&mut self) {
        self.reclaim();
    }
}

/// Holds [`ShellSession::waiting_command`] for as long as it lives.
struct Waiting<'a>(&'a std::sync::Mutex<Option<String>>);

impl<'a> Waiting<'a> {
    fn set(slot: &'a std::sync::Mutex<Option<String>>, command: &str) -> Self {
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(command.to_string());
        Self(slot)
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// Drop the `exit` line an interactive bash prints when it exits.
fn strip_exit_notice(output: &mut String) {
    let trimmed = output.trim_end();
    if let Some(rest) = trimmed.strip_suffix("exit")
        && (rest.is_empty() || rest.ends_with('\n'))
    {
        output.truncate(rest.len());
    }
}

/// Resolve the timeout to use for one `execute_with_timeout` call: the
/// per-call override when given, bounded by [`MAX_SHELL_CALL_TIMEOUT_SECONDS`]
/// so a single tool call can't block a turn indefinitely, else the session's
/// configured default.
pub(super) fn resolve_call_timeout_seconds(
    default_timeout_seconds: u32,
    timeout_override: Option<u32>,
) -> u32 {
    timeout_override
        // 0 reads as "no particular limit" to a model; as a Duration it would
        // kill the command before it produced anything.
        .filter(|t| *t > 0)
        .map(|t| t.min(MAX_SHELL_CALL_TIMEOUT_SECONDS))
        .unwrap_or(default_timeout_seconds)
}

/// Escape a string for safe use in a shell command.
pub(super) fn shell_escape(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}
