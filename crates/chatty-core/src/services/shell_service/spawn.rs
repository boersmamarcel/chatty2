use super::*;

impl ShellSession {
    /// Whether the shell the next command will run in is inside a sandbox.
    ///
    /// Starts the shell first (or respawns one that exited), so the answer
    /// is about the process that will actually run the command: a sandboxed
    /// spawn that fails falls back to an unsandboxed shell, which
    /// `bwrap --version` alone cannot tell (AGE-627). A shell that cannot be
    /// started at all reads as unsandboxed.
    pub async fn is_sandboxed(&self) -> bool {
        let mut process = self.process.lock().await;
        if let Err(e) = self.ensure_started(&mut process).await {
            warn!(error = ?e, "Shell did not start; treating it as unsandboxed");
            return false;
        }
        process.as_ref().is_some_and(|p| p.is_sandboxed)
    }

    /// Ensure the shell is running, spawning it if necessary.
    ///
    /// Attempts to spawn inside a sandbox (bubblewrap on Linux, sandbox-exec on macOS).
    /// Falls back to unsandboxed execution if sandboxing is unavailable.
    /// The shell runs its init ([`shell_init`]: the login profile, the
    /// secrets, the marks) before its first prompt; a login profile that
    /// hangs or ends the shell respawns it without the profile. A sandboxed
    /// shell that still exits before its first prompt is replaced, once, by
    /// an unsandboxed one.
    pub(super) async fn ensure_started(&self, process: &mut Option<ShellProcess>) -> Result<()> {
        self.start_in(process, true).await
    }

    /// [`Self::ensure_started`] for `process`, which is the persistent
    /// shell when `publish` (a view and the status line see it), or a
    /// background task's own shell when not.
    pub(super) async fn start_in(
        &self,
        process: &mut Option<ShellProcess>,
        publish: bool,
    ) -> Result<()> {
        if let Some(proc) = process.as_ref() {
            match proc.tap.lock().exited {
                None => return Ok(()), // Still running
                Some(code) => {
                    warn!(
                        exit_code = code,
                        "Shell process exited unexpectedly, respawning"
                    );
                }
            }
            *process = None;
            if publish {
                self.set_live(None);
            }
        }

        info!(workspace = ?self.workspace_dir, "Spawning persistent shell session");

        // Set once a sandboxed shell died before its first prompt: why the
        // next one runs without the sandbox.
        let mut sandbox_died: Option<String> = None;
        loop {
            let load_login_profile = self.load_login_profile.load(Ordering::Relaxed);
            let dir = session_dir()?;
            let runner = dir.path().join("run");
            let init = shell_init(
                load_login_profile,
                &self.startup_env_vars,
                &runner,
                self.workspace_dir.as_deref(),
            );
            #[cfg(test)]
            let custom = self.test_shell.as_ref().map(|shell| shell(dir.path()));
            #[cfg(not(test))]
            let custom = None;
            let sandbox = match &sandbox_died {
                Some(reason) => Err(reason.clone()),
                None => Self::sandbox_check(self.bwrap(), self.network_isolation),
            };
            let proc = Self::spawn_shell(
                &self.workspace_dir,
                self.network_isolation,
                self.bwrap(),
                sandbox,
                self.home_override.as_deref(),
                &init,
                dir,
                custom,
            )?;
            if self.sandbox_required
                && let Some(reason) = &proc.unsandboxed_reason
            {
                proc.kill();
                return Err(anyhow!("{}", sandbox_required_error(reason)));
            }
            match Self::wait_ready(&proc).await {
                Ok(()) => {
                    if let Some(reason) = &proc.unsandboxed_reason {
                        announce_unsandboxed(reason);
                    }
                    info!(pid = ?proc.terminal.pid(), sandboxed = proc.is_sandboxed, "Shell session started");
                    if publish {
                        self.set_live(Some(&proc));
                    }
                    *process = Some(proc);
                    return Ok(());
                }
                Err(e) if load_login_profile => {
                    // A profile that hangs, exits or execs: run this session
                    // without it rather than lose the shell.
                    warn!(error = %e, "Login profile did not load; continuing without it");
                    self.load_login_profile.store(false, Ordering::Relaxed);
                    proc.kill();
                }
                Err(e)
                    if proc.is_sandboxed
                        && sandbox_died.is_none()
                        && proc.tap.lock().exited.is_some() =>
                {
                    warn!(error = %e, "The sandboxed shell died before its first prompt; falling back to an unsandboxed shell");
                    sandbox_died = Some(format!("the sandboxed shell did not start: {e}"));
                    proc.kill();
                }
                Err(e) => {
                    proc.kill();
                    return Err(e);
                }
            }
        }
    }

    /// Wait, up to [`LOGIN_PROFILE_TIMEOUT`], for a freshly spawned shell to
    /// finish its init and show its first prompt. An error means the shell
    /// is unusable (hung, exited) and must be killed.
    async fn wait_ready(proc: &ShellProcess) -> Result<()> {
        let deadline = Instant::now() + LOGIN_PROFILE_TIMEOUT;
        let outcome = proc
            .tap
            .wait_for(deadline, |state| {
                if let Some(code) = state.exited {
                    let said = state.scanner.text_mut().take();
                    let said = said.trim();
                    return Some(Err(if said.is_empty() {
                        anyhow!("the shell exited before its first prompt (exit code {code})")
                    } else {
                        anyhow!(
                            "the shell exited before its first prompt (exit code {code}): {said}"
                        )
                    }));
                }
                (state.ready && state.prompt == Prompt::Reading).then_some(Ok(()))
            })
            .await;
        outcome.unwrap_or_else(|| {
            Err(anyhow!(
                "the shell's init took longer than {}s",
                LOGIN_PROFILE_TIMEOUT.as_secs()
            ))
        })
    }

    /// Spawn the shell: inside a sandbox when `sandbox` says one is
    /// available, else (or when the sandboxed spawn fails) unsandboxed,
    /// keeping the reason.
    #[allow(clippy::too_many_arguments)]
    fn spawn_shell(
        workspace_dir: &Option<String>,
        network_isolation: bool,
        bwrap: &str,
        sandbox: Result<(), String>,
        home: Option<&str>,
        init: &str,
        dir: tempfile::TempDir,
        custom: Option<TerminalConfig>,
    ) -> Result<ShellProcess> {
        let session_dir = dir.path().to_path_buf();
        let process = |(terminal, tap), unsandboxed_reason: Option<String>| ShellProcess {
            terminal,
            tap,
            is_sandboxed: unsandboxed_reason.is_none(),
            // Only where a sandbox was to be expected (not Windows).
            unsandboxed_reason: unsandboxed_reason.filter(|_| SANDBOX_EXPECTED),
            dir,
        };
        if let Some(config) = custom {
            return Ok(ShellProcess {
                is_sandboxed: false,
                ..process(Self::spawn_terminal(config, home, init)?, None)
            });
        }
        let reason = match &sandbox {
            Ok(()) => {
                match Self::sandboxed_config(workspace_dir, network_isolation, bwrap, &session_dir)
                    .and_then(|config| Self::spawn_terminal(config, home, init))
                {
                    Ok(spawned) => {
                        info!("Shell session spawned inside sandbox");
                        return Ok(process(spawned, None));
                    }
                    Err(e) => {
                        warn!(error = ?e, "Sandboxed shell spawn failed, falling back to unsandboxed");
                        format!("the sandboxed shell could not be spawned: {e}")
                    }
                }
            }
            Err(reason) => {
                info!(reason = %reason, "Sandboxing not available, spawning unsandboxed shell session");
                reason.clone()
            }
        };
        let config = TerminalConfig {
            shell: Some("/bin/bash".to_string()),
            args: bash_args(),
            cwd: workspace_dir.as_ref().map(Into::into),
            ..TerminalConfig::default()
        };
        Ok(process(
            Self::spawn_terminal(config, home, init)?,
            Some(reason),
        ))
    }

    /// Start `config` on a PTY with the agent's environment and the byte tap.
    fn spawn_terminal(
        mut config: TerminalConfig,
        home: Option<&str>,
        init: &str,
    ) -> Result<(Arc<TerminalHandle>, Arc<Tap>)> {
        config.size = (HEADLESS_COLS, HEADLESS_ROWS);
        config.env.extend(agent_env());
        if let Some(home) = home {
            config.env.insert("HOME".into(), home.into());
        }
        // The init runs as the first prompt command, so nothing is typed
        // into the terminal to start the shell.
        config.env.insert("__CHATTY_INIT".into(), init.into());
        config
            .env
            .insert("PROMPT_COMMAND".into(), "eval \"$__CHATTY_INIT\"".into());

        let tap = Arc::new(Tap {
            state: std::sync::Mutex::new(TapState::new()),
            changed: Notify::new(),
        });
        let (terminal, events) = TerminalHandle::spawn_with_tap(config, {
            let tap = Arc::clone(&tap);
            move |bytes| tap.update(|state| state.feed(bytes))
        })
        .map_err(|e| anyhow!("Failed to spawn shell process: {}", e))?;
        watch_exit(events, Arc::clone(&tap));

        Ok((Arc::new(terminal), tap))
    }
}

/// A fresh private directory for one shell: [`RUNNER`] in it, and room for
/// the command files, 0700.
pub(super) fn session_dir() -> Result<tempfile::TempDir> {
    let dir = tempfile::Builder::new()
        .prefix("chatty-shell-")
        .tempdir()
        .map_err(|e| anyhow!("Failed to create the shell's session directory: {}", e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).map_err(
            |e| {
                anyhow!(
                    "Failed to make the shell's session directory private: {}",
                    e
                )
            },
        )?;
    }
    write_private(&dir.path().join("run"), RUNNER.as_bytes())?;
    Ok(dir)
}

/// Write `contents` to `path`, readable by this user only: an agent command
/// may carry secrets.
pub(super) fn write_private(path: &std::path::Path, contents: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
        .open(path)
        .and_then(|mut file| file.write_all(contents))
        .map_err(|e| anyhow!("Failed to write {}: {}", path.display(), e))
}

/// bash's arguments: no rc files (the init loads the login profile itself,
/// bounded), interactive (it has a terminal; this makes it explicit).
pub(super) fn bash_args() -> Vec<String> {
    ["--norc", "--noprofile", "-i"].map(String::from).to_vec()
}

/// Environment for the agent's terminal: pagers that print instead of
/// waiting for a key, and a width to match [`HEADLESS_COLS`]. The init sets
/// the pagers again after the login profile, which may have its own.
fn agent_env() -> HashMap<String, String> {
    let cols = HEADLESS_COLS.to_string();
    [
        ("PAGER", "cat"),
        ("GIT_PAGER", "cat"),
        ("MANPAGER", "cat"),
        ("LESS", "-FRX"),
        ("TERM", "xterm-256color"),
        ("COLUMNS", cols.as_str()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect()
}

/// Record the shell's exit code in `tap` once the PTY has been drained
/// after it: the `Wakeup` that follows `ChildExit` comes after the last read.
fn watch_exit(events: std::sync::mpsc::Receiver<TerminalEvent>, tap: Arc<Tap>) {
    let spawned = std::thread::Builder::new()
        .name("chatty-shell-exit".into())
        .spawn(move || {
            let mut exit_code = None;
            for event in events {
                match event {
                    TerminalEvent::ChildExit(status) => {
                        exit_code = Some(ShellSession::exit_code_from_status(status));
                    }
                    TerminalEvent::Wakeup if exit_code.is_some() => break,
                    _ => {}
                }
            }
            // Also reached when the terminal is dropped: a shell with no
            // exit status seen is gone all the same.
            tap.update(|state| state.exited = Some(exit_code.unwrap_or(-1)));
        });
    if let Err(e) = spawned {
        warn!(error = %e, "Could not start the shell exit watcher");
    }
}
