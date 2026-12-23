use super::*;

impl ShellSession {
    /// Check if sandboxing is available on this platform. On Linux this runs
    /// bubblewrap for real, the way a session without network isolation
    /// would (see [`Self::sandbox_check`]): an installed `bwrap` that can't
    /// create its namespaces (Ubuntu 24.04's AppArmor default) is not
    /// available.
    pub fn can_sandbox() -> bool {
        Self::sandbox_check(BWRAP, false).is_ok()
    }

    /// Whether a shell can be sandboxed here, and if not, why. Linux: the
    /// cached [`probe_bwrap`] of `bwrap`; macOS: `sandbox-exec` is always
    /// there.
    pub(super) fn sandbox_check(bwrap: &str, network_isolation: bool) -> Result<(), String> {
        #[cfg(target_os = "linux")]
        {
            probe_bwrap(bwrap, network_isolation)
        }

        #[cfg(target_os = "macos")]
        {
            let _ = (bwrap, network_isolation);
            Ok(())
        }

        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (bwrap, network_isolation);
            Err("sandboxing is not supported on this platform".into())
        }
    }

    /// The bubblewrap a caller outside the shell uses by default: `bwrap`
    /// from `PATH`.
    pub(crate) fn default_bwrap() -> &'static str {
        BWRAP
    }

    /// The program and arguments that run one `command` (program first) in
    /// the shell's sandbox: bubblewrap on Linux, sandbox-exec on macOS, with
    /// `workspace_dir` writable and the network off when
    /// `network_isolation`. `Err` carries why the sandbox cannot run here
    /// ([`Self::sandbox_check`]); then the command must not run at all.
    pub(crate) fn sandboxed_command(
        workspace_dir: &Option<String>,
        network_isolation: bool,
        bwrap: &str,
        command: &[String],
    ) -> Result<(String, Vec<String>)> {
        Self::sandbox_check(bwrap, network_isolation)
            .map_err(|reason| anyhow!("sandbox unavailable: {reason}"))?;

        #[cfg(target_os = "linux")]
        {
            let mut args = Self::bwrap_args(workspace_dir, network_isolation, None);
            args.extend(command.iter().cloned());
            Ok((bwrap.to_string(), args))
        }

        #[cfg(target_os = "macos")]
        {
            let profile = Self::build_macos_sandbox_profile(workspace_dir, network_isolation)?;
            let mut args = vec!["-p".to_string(), profile];
            args.extend(command.iter().cloned());
            Ok(("sandbox-exec".to_string(), args))
        }

        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (workspace_dir, command);
            Err(anyhow!("Sandboxing not supported on this platform"))
        }
    }

    /// The bubblewrap to run: `bwrap` from `PATH` (tests: a fake).
    pub(super) fn bwrap(&self) -> &str {
        #[cfg(test)]
        if let Some(bwrap) = &self.test_bwrap {
            return bwrap;
        }
        BWRAP
    }

    /// The sandbox wrapper as the PTY's program (Linux: bubblewrap, macOS:
    /// sandbox-exec), running bash.
    ///
    /// The persistent bash process runs inside the sandbox, inheriting all
    /// restrictions (filesystem isolation, network isolation). State (env vars,
    /// cwd) is maintained within the sandboxed process between commands.
    ///
    /// The login profile loads inside the sandbox too, so it only finds what
    /// the sandbox exposes (bubblewrap binds neither `/etc` nor `HOME`).
    ///
    /// `session_dir` (see [`ShellProcess::dir`]) is readable inside it.
    pub(super) fn sandboxed_config(
        workspace_dir: &Option<String>,
        network_isolation: bool,
        bwrap: &str,
        session_dir: &std::path::Path,
    ) -> Result<TerminalConfig> {
        #[cfg(target_os = "linux")]
        {
            let mut args = Self::bwrap_args(workspace_dir, network_isolation, Some(session_dir));
            args.push("/bin/bash".into());
            args.extend(bash_args());
            Ok(TerminalConfig {
                shell: Some(bwrap.to_string()),
                args,
                ..TerminalConfig::default()
            })
        }

        // macOS: the profile allows reads outside the credential paths it
        // lists, and the session directory is under `$TMPDIR`.
        #[cfg(target_os = "macos")]
        {
            let _ = (bwrap, session_dir);
            Self::sandboxed_config_macos(workspace_dir, network_isolation)
        }

        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (workspace_dir, network_isolation, bwrap, session_dir);
            Err(anyhow!("Sandboxing not supported on this platform"))
        }
    }

    /// bubblewrap's arguments around bash on Linux (the program to run
    /// inside goes after them).
    ///
    /// No `--new-session`: it would `setsid()` bash away from the PTY, and
    /// without a controlling terminal Ctrl+C and job control stop working.
    /// What it guards against, a sandboxed process pushing keystrokes into
    /// the terminal outside the sandbox with `TIOCSTI`, has no target here:
    /// the controlling terminal is this private PTY, whose only reader is
    /// the sandboxed bash itself.
    #[cfg(target_os = "linux")]
    pub(super) fn bwrap_args(
        workspace_dir: &Option<String>,
        network_isolation: bool,
        session_dir: Option<&std::path::Path>,
    ) -> Vec<String> {
        let mut args: Vec<String> = [
            // Bind essential system directories as read-only
            "--ro-bind",
            "/usr",
            "/usr",
            "--ro-bind",
            "/lib",
            "/lib",
            "--ro-bind",
            "/bin",
            "/bin",
            "--ro-bind",
            "/sbin",
            "/sbin",
            "--tmpfs",
            "/tmp",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            // --unshare-all includes --unshare-net; we re-enable network
            // below with --share-net when network_isolation is false.
            "--unshare-all",
            "--die-with-parent",
        ]
        .map(String::from)
        .to_vec();

        // Re-enable network access when isolation is not requested
        if !network_isolation {
            args.push("--share-net".into());
        }

        // Check for /lib64 (exists on many 64-bit Linux systems)
        if std::path::Path::new("/lib64").exists() {
            args.extend(["--ro-bind", "/lib64", "/lib64"].map(String::from));
        }

        // The session directory (runner and command files), read-only, at
        // its own path: after `--tmpfs /tmp`, so it shows through that. A
        // one-off command (see [`Self::sandboxed_command`]) has none.
        if let Some(session_dir) = session_dir {
            let session_dir = session_dir.to_string_lossy().into_owned();
            args.extend(["--ro-bind".into(), session_dir.clone(), session_dir]);
        }

        // Bind workspace at its original path so existing path references work
        if let Some(workspace) = workspace_dir {
            args.extend(["--bind", workspace, workspace].map(String::from));
            // A plain repository's `.git`, bound onto itself: a mount point
            // cannot be renamed, moved or replaced, so a sandboxed command
            // cannot swap in a `.git` file naming a git directory (and
            // config) it controls. Read-write, so git still works inside
            // (AGE-3585). A planted `commondir` is removed after each
            // command instead (`worktree_git::remove_planted_commondir`).
            if let Some(dot_git) = worktree_git::plain_repo_dot_git(std::path::Path::new(workspace))
            {
                let dot_git = dot_git.to_string_lossy().into_owned();
                args.extend(["--bind".to_string(), dot_git.clone(), dot_git]);
            }
            // A plain repository's git config and hooks are host code:
            // read-only inside the sandbox (AGE-1288).
            for path in worktree_git::plain_repo_host_code(std::path::Path::new(workspace)) {
                let path = path.to_string_lossy().into_owned();
                args.extend(["--ro-bind".to_string(), path.clone(), path]);
            }
            // A linked worktree's git lives outside it (AGE-757).
            if let Some(git) = worktree_git::worktree_git(std::path::Path::new(workspace)) {
                let groups = [
                    ("--ro-bind", git.read_only),
                    ("--bind", git.read_write),
                    ("--ro-bind", git.pinned),
                ];
                for (flag, paths) in groups {
                    for path in paths {
                        let path = path.to_string_lossy().into_owned();
                        args.extend([flag.to_string(), path.clone(), path]);
                    }
                }
            }
            args.extend(["--chdir", workspace].map(String::from));
        }
        args
    }

    /// sandbox-exec around bash on macOS.
    #[cfg(target_os = "macos")]
    fn sandboxed_config_macos(
        workspace_dir: &Option<String>,
        network_isolation: bool,
    ) -> Result<TerminalConfig> {
        let profile = Self::build_macos_sandbox_profile(workspace_dir, network_isolation)?;

        let mut args = vec!["-p".to_string(), profile, "/bin/bash".to_string()];
        args.extend(bash_args());
        Ok(TerminalConfig {
            shell: Some("sandbox-exec".to_string()),
            args,
            cwd: workspace_dir.as_ref().map(Into::into),
            // In sandboxed sessions we only allow writes under /tmp by default.
            // Point TMPDIR to /tmp so tools that rely on temporary files (e.g. `uv`)
            // don't attempt writes to /var/folders/... and fail with EPERM.
            env: HashMap::from([("TMPDIR".to_string(), "/tmp".to_string())]),
            ..TerminalConfig::default()
        })
    }
    /// Build the macOS sandbox profile (SBPL)
    ///
    /// - Allows default operations
    /// - Denies writes to sensitive system directories
    /// - Denies reads to credential files (.ssh, .aws, etc.)
    /// - Denies network access when `network_isolation` is true
    /// - Allows writes to /tmp and workspace
    #[cfg(target_os = "macos")]
    fn build_macos_sandbox_profile(
        workspace_dir: &Option<String>,
        network_isolation: bool,
    ) -> Result<String> {
        let workspace_write_rule = if let Some(workspace) = workspace_dir {
            let safe_workspace = Self::escape_sandbox_path(workspace)?;
            // A plain repository's git config and hooks are host code: the
            // later deny wins over the workspace allow (AGE-1288).
            format!(
                "\n                (allow file-write* (subpath \"{0}\"))\n                (deny file-write* (literal \"{0}/.git/config\") (literal \"{0}/.git/config.worktree\") (subpath \"{0}/.git/hooks\"))",
                safe_workspace
            )
        } else {
            String::new()
        };

        let network_rule = if network_isolation {
            "\n                ;; Deny network access (network isolation enabled)\n                (deny network*)"
        } else {
            "\n                ;; Network access allowed (network isolation disabled)"
        };

        Ok(format!(
            r#"
                (version 1)
                (allow default)

                ;; Deny write access to sensitive system directories
                (deny file-write*
                    (subpath "/System")
                    (subpath "/Library")
                    (subpath "/private/etc")
                    (subpath "/private/var")
                    (regex #"^/Users/[^/]+/\.ssh")
                    (regex #"^/Users/[^/]+/\.aws")
                    (regex #"^/Users/[^/]+/\.gnupg")
                )

                ;; Deny read access to sensitive credential files and directories
                (deny file-read*
                    (regex #"^/Users/[^/]+/\.ssh/")
                    (regex #"^/Users/[^/]+/\.aws/")
                    (regex #"^/Users/[^/]+/\.gnupg/")
                    (regex #"^/Users/[^/]+/\.docker/config\.json$")
                    (regex #"^/Users/[^/]+/\.kube/config$")
                    (regex #"^/Users/[^/]+/\.netrc$")
                    (subpath "/private/etc/ssh")
                    (literal "/etc/master.passwd")
                    (literal "/etc/shadow")
                )
                {}
                (allow file-write* (subpath "/tmp")){}
            "#,
            network_rule, workspace_write_rule
        ))
    }

    /// Validate and escape a workspace path for safe use in macOS sandbox profile.
    ///
    /// Prevents path injection attacks by:
    /// 1. Validating the path is absolute
    /// 2. Rejecting paths with suspicious characters (parentheses)
    /// 3. Canonicalizing to resolve symlinks and relative components
    /// 4. Escaping special characters (quotes, backslashes)
    #[cfg(target_os = "macos")]
    fn escape_sandbox_path(workspace: &str) -> Result<String> {
        use std::path::Path;

        let path = Path::new(workspace);
        if !path.is_absolute() {
            return Err(anyhow!(
                "Workspace path must be absolute, got: {}",
                workspace
            ));
        }

        if workspace.contains('(') || workspace.contains(')') {
            return Err(anyhow!(
                "Workspace path contains invalid characters (parentheses): {}",
                workspace
            ));
        }

        let canonical = path.canonicalize().map_err(|e| {
            anyhow!(
                "Failed to canonicalize workspace path '{}': {}",
                workspace,
                e
            )
        })?;

        let canonical_str = canonical
            .to_str()
            .ok_or_else(|| anyhow!("Workspace path contains invalid UTF-8"))?;

        let escaped = canonical_str.replace('\\', "\\\\").replace('"', "\\\"");

        if escaped.contains('(') || escaped.contains(')') {
            return Err(anyhow!(
                "Canonicalized workspace path contains invalid characters: {}",
                canonical_str
            ));
        }

        Ok(escaped)
    }
}

/// Whether `bwrap` can run the session's sandbox here: `Err` carries why
/// not. `bwrap --version` succeeding says nothing: with Ubuntu 24.04's
/// default `kernel.apparmor_restrict_unprivileged_userns = 1` it is
/// installed but can't create a user namespace, and a shell started in it
/// exits at once. So this runs `bwrap`, with the arguments a session
/// without a workspace uses (`network_isolation` picks `--share-net`), around
/// `bash -c true`; only exit 0 is available. Once per process for each
/// `(bwrap, network_isolation)`, bounded by [`SANDBOX_PROBE_TIMEOUT`]; a
/// failure is logged once.
#[cfg(target_os = "linux")]
fn probe_bwrap(bwrap: &str, network_isolation: bool) -> Result<(), String> {
    type Probes = HashMap<(String, bool), Result<(), String>>;
    static PROBES: std::sync::OnceLock<std::sync::Mutex<Probes>> = std::sync::OnceLock::new();
    // Held while probing: a second session waits for the first answer
    // rather than probing again.
    let mut probes = PROBES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    probes
        .entry((bwrap.to_string(), network_isolation))
        .or_insert_with(|| {
            let result = run_bwrap_probe(bwrap, network_isolation);
            match &result {
                Ok(()) => debug!(bwrap, network_isolation, "bubblewrap sandbox works"),
                Err(reason) => warn!(bwrap, network_isolation, %reason, "bubblewrap sandbox unavailable; the agent's shell runs unsandboxed"),
            }
            result
        })
        .clone()
}

/// One run of the [`probe_bwrap`] check.
#[cfg(target_os = "linux")]
fn run_bwrap_probe(bwrap: &str, network_isolation: bool) -> Result<(), String> {
    use std::io::Read;
    let dir = session_dir().map_err(|e| e.to_string())?;
    let mut args = ShellSession::bwrap_args(&None, network_isolation, Some(dir.path()));
    args.extend(["/bin/bash", "--norc", "--noprofile", "-c", "true"].map(String::from));
    let mut child = chatty_guard::process::command(bwrap)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => "bubblewrap (bwrap) is not installed".to_string(),
            _ => format!("bwrap could not be run: {e}"),
        })?;
    let deadline = std::time::Instant::now() + SANDBOX_PROBE_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "bwrap did not finish its check within {}s",
                    SANDBOX_PROBE_TIMEOUT.as_secs()
                ));
            }
            Err(e) => return Err(format!("bwrap could not be waited for: {e}")),
        }
    };
    if status.success() {
        return Ok(());
    }
    let mut said = String::new();
    if let Some(mut stderr) = child.stderr.take() {
        let _ = stderr.read_to_string(&mut said);
    }
    let restricted =
        std::fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns")
            .is_ok_and(|value| value.trim() == "1");
    let what = if restricted {
        "bwrap can't create a user namespace on this system (AppArmor)"
    } else {
        "bwrap can't start its sandbox on this system"
    };
    let said = said.trim();
    Err(if said.is_empty() {
        format!("{what} (exit status {status})")
    } else {
        format!("{what}: {said}")
    })
}

/// Where a frontend wants the one-time "shell is not sandboxed" notice
/// (headless: a stderr line; the TUI: a transcript notice). Without a sink
/// the reason stays in [`ShellSession::sandbox_unavailable_reason`] and the log.
static SANDBOX_NOTICE_SINK: std::sync::OnceLock<Box<dyn Fn(String) + Send + Sync>> =
    std::sync::OnceLock::new();

/// Set once per process the sink that [`announce_unsandboxed`] calls.
pub fn set_sandbox_notice_sink(sink: impl Fn(String) + Send + Sync + 'static) {
    let _ = SANDBOX_NOTICE_SINK.set(Box::new(sink));
}

/// Tell the sink, once per process, that a shell runs on the host.
pub(super) fn announce_unsandboxed(reason: &str) {
    static ANNOUNCED: AtomicBool = AtomicBool::new(false);
    if let Some(sink) = SANDBOX_NOTICE_SINK.get()
        && !ANNOUNCED.swap(true, Ordering::Relaxed)
    {
        sink(sandbox_notice(reason));
    }
}

/// What to name once a user's "sandboxed" setup is not: the fix for
/// Ubuntu's AppArmor restriction on user namespaces, else just the reason.
fn sandbox_fix_hint(reason: &str) -> &'static str {
    if reason.contains("AppArmor") {
        "Ubuntu's apparmor_restrict_unprivileged_userns=1 blocks bwrap. Fix: add an AppArmor \
         profile that allows bwrap to create user namespaces (Ubuntu documents one for 24.04), \
         or run the team in a container or VM."
    } else {
        "Install bubblewrap (bwrap) and make sure it can create user namespaces, or run the \
         team in a container or VM."
    }
}

/// The one line shown when a shell runs on the host.
pub fn sandbox_notice(reason: &str) -> String {
    format!(
        "shell: sandbox unavailable ({reason}); commands run on the host. {}",
        sandbox_fix_hint(reason)
    )
}

/// The error for `sandbox_required` when no sandbox can be had.
pub fn sandbox_required_error(reason: &str) -> String {
    format!(
        "shell: sandbox required but unavailable ({reason}). {} Or set sandbox_required to false to run on the host.",
        sandbox_fix_hint(reason)
    )
}
