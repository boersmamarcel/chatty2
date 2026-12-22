//! MontySandbox — a lightweight Python execution backend that runs code
//! with the system `python3` interpreter inside the shell tool's sandbox
//! (bubblewrap on Linux, sandbox-exec on macOS; no Docker required).
//!
//! ## What protects the computer
//!
//! The sandbox does: the code sees the workspace (writable) and the system's
//! read-only binaries and libraries, not the user's files, and no network
//! unless [`SandboxConfig::network`] is on. In a hosted guest VM, which is
//! itself the sandbox, [`SandboxConfig::machine_is_sandbox`] runs Python
//! directly. Anywhere else where the sandbox cannot run,
//! [`MontySandbox::execute`] returns an error naming why and Python does not
//! run at all; [`super::SandboxManager`] then uses Docker when allowed.
//! The import list and blocked words in [`MontySandbox::can_handle`] are a
//! heuristic stop-gap, not a security boundary: they keep obviously risky
//! code (`os`, `pathlib`, `io`, `open(`, `eval(`, `os.system`, ...) off this
//! fast path and send it to Docker, but a text check cannot prove code
//! harmless, so the sandbox remains what confines it.
//!
//! This backend is intended as a fast path for simple Python scripts that
//! don't need third-party packages, filesystem persistence, or network
//! access.  It complements [`DockerSandbox`] by handling the common case
//! (math, logic, string operations, data transformation) with near-zero
//! startup overhead while Docker remains available for full environments.
//!
//! ## Backend selection heuristic
//!
//! [`MontySandbox::can_handle`] inspects the code and returns `true` when
//! the code only uses stdlib modules and avoids constructs that require a
//! full CPython environment (e.g. class definitions with metaclasses, C
//! extensions, etc.).  The [`SandboxManager`] calls this before deciding
//! which backend to use.
//!
//! ## Resource limits
//!
//! Resource limits are enforced at the process level:
//! - **Execution time** — a `tokio::time::timeout` kills the child process
//!   when the deadline is exceeded.
//! - **Memory** — on Linux the child's `RLIMIT_AS` is set to `memory_mb`
//!   before `exec`, preventing the interpreter from allocating beyond the
//!   configured cap.  On other platforms a best-effort approach is used.
//!
//! ## External function bridge
//!
//! Phase 2 of the integration (see [`super::monty_bridge`]) will allow
//! LLM-generated code to call chatty2 tools as Python functions by
//! injecting stubs that communicate back to the host process.  This file
//! deliberately keeps that concern separate; the bridge will wrap
//! `MontySandbox` and handle the snapshot / resume loop.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use tokio::io::AsyncReadExt;
use tokio::time::timeout;
use tracing::{debug, info, warn};

use super::backend::{ExecutionResult, Language, SandboxBackend, SandboxConfig};
use crate::models::message_types::ExecutionEngine;
use crate::services::shell_service::ShellSession;

// ─── Constants ────────────────────────────────────────────────────────────────

/// Python modules the host's `python3` provides, so code importing only
/// these needs no Docker container. Modules with host access (`os`,
/// `pathlib`, `io`, `asyncio`, `signal`, `inspect`, `gc`) are left out on
/// purpose. A heuristic, not a safety list: the sandbox confines the code.
const SUPPORTED_STDLIB_MODULES: &[&str] = &[
    "sys",
    "typing",
    "re",
    "csv",
    "json",
    "math",
    "random",
    "string",
    "itertools",
    "functools",
    "collections",
    "copy",
    "datetime",
    "time",
    "struct",
    "hashlib",
    "base64",
    "decimal",
    "fractions",
    "statistics",
    "enum",
    "dataclasses",
    "abc",
    "contextlib",
    "operator",
    "heapq",
    "bisect",
    "array",
    "pprint",
    "textwrap",
    "difflib",
    "unicodedata",
    "calendar",
    "locale",
    "types",
    "traceback",
    "warnings",
    "weakref",
    "platform",
    "errno",
];

// ─── MontySandbox ─────────────────────────────────────────────────────────────

/// A fast, Docker-free Python execution sandbox.
///
/// Uses the host `python3` interpreter, inside the shell's sandbox and with
/// resource limits, rather than a container, eliminating the 200–500 ms
/// Docker cold-start cost for simple code.
pub struct MontySandbox {
    config: SandboxConfig,
    /// The bubblewrap program (Linux): `bwrap` from `PATH`, tests: a fake.
    bwrap: String,
}

impl MontySandbox {
    /// Create a new `MontySandbox` using the provided configuration.
    pub fn new(config: SandboxConfig) -> Self {
        Self {
            config,
            bwrap: ShellSession::default_bwrap().to_string(),
        }
    }

    /// Use `bwrap` as the bubblewrap program (tests: one that is missing or
    /// fails).
    #[cfg(test)]
    fn with_bwrap(mut self, bwrap: &str) -> Self {
        self.bwrap = bwrap.to_string();
        self
    }

    /// Return `true` if this backend can execute the given Python code
    /// without needing a full Docker environment. This decides only the
    /// backend, not whether the code is safe: the sandbox confines it.
    ///
    /// **This is a heuristic stop-gap, not a security boundary.** The code
    /// runs on the host `python3`, confined by the shell's sandbox and
    /// resource limits; a text check cannot prove a snippet harmless. It
    /// only sends obviously risky code
    /// to Docker (or, with the Docker fallback off, makes the manager
    /// refuse it).
    ///
    /// It rejects code that:
    /// - has an `import`/`from` line whose top-level module is not in
    ///   [`SUPPORTED_STDLIB_MODULES`] (third-party packages, and stdlib
    ///   modules with host access such as `os`, `pathlib`, `io`, `asyncio`,
    ///   `signal`, `inspect` and `gc`)
    /// - contains any of these substrings on a non-comment line:
    ///   `subprocess`, `socket`, `ctypes`, `cffi`, `__import__`,
    ///   `importlib.import_module`, `exec(`, `eval(`, `compile(`, `open(`,
    ///   `getattr(`, `globals(`, `__builtins__`, `__class__`,
    ///   `__subclasses__`, `__bases__`, `modules`, `os.system`, `os.popen`
    /// - has a line starting with `match` (structural pattern matching needs
    ///   Python 3.10+, which an older system interpreter may lack)
    ///
    /// Class definitions (`class Foo: ...`) are allowed.
    ///
    /// The [`SandboxManager`] falls back to Docker whenever `can_handle`
    /// returns `false`, or returns an error when the fallback is off.
    pub fn can_handle(code: &str) -> bool {
        for line in code.lines() {
            let trimmed = line.trim();

            // Skip comments and blank lines
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }

            // Check import statements
            if (trimmed.starts_with("import ") || trimmed.starts_with("from "))
                && !Self::is_supported_import(trimmed)
            {
                debug!(import = trimmed, "MontySandbox: unsupported import");
                return false;
            }

            // Reject patterns that reach the host (processes, network, files,
            // dynamic code and introspection escapes).
            for blocked in &[
                "subprocess",
                "socket",
                "ctypes",
                "cffi",
                "__import__",
                "importlib.import_module",
                "exec(",
                "eval(",
                "compile(",
                "open(",
                "getattr(",
                "globals(",
                "__builtins__",
                "__class__",
                "__subclasses__",
                "__bases__",
                "modules",
                "os.system",
                "os.popen",
            ] {
                if trimmed.contains(blocked) {
                    debug!(pattern = blocked, "MontySandbox: blocked pattern");
                    return false;
                }
            }
        }

        // Reject structural pattern matching (match/case) as a conservative
        // guard — older Python 3 versions (< 3.10) don't support it.
        // Check for `match ` at the start of a line (after optional indentation),
        // which avoids false positives from string literals like `"match pattern"`.
        !code.lines().any(|line| {
            let t = line.trim_start();
            t.starts_with("match ") || t.starts_with("match\t")
        })
    }

    /// Returns `true` if the import line only imports supported stdlib modules.
    fn is_supported_import(line: &str) -> bool {
        // Extract the module name from `import foo` or `from foo import bar`
        let module = if let Some(rest) = line.strip_prefix("from ") {
            rest.split_whitespace().next().unwrap_or("")
        } else if let Some(rest) = line.strip_prefix("import ") {
            rest.split([' ', ','])
                .next()
                .unwrap_or("")
                .split('.')
                .next()
                .unwrap_or("")
        } else {
            return false;
        };

        // Allow the top-level module name (e.g. `os.path` → `os`)
        let top_level = module.split('.').next().unwrap_or(module);

        SUPPORTED_STDLIB_MODULES.contains(&top_level)
    }

    /// Build a small Python wrapper that enforces memory limits via
    /// `resource.setrlimit` (Linux/macOS) before running user code.
    fn wrap_with_limits(code: &str, memory_mb: u64) -> String {
        let memory_bytes = memory_mb * 1024 * 1024;
        format!(
            r#"import resource as _r, sys as _sys
try:
    _r.setrlimit(_r.RLIMIT_AS, ({memory_bytes}, {memory_bytes}))
except Exception:
    pass  # best-effort; not all platforms support RLIMIT_AS

{code}
"#
        )
    }
}

#[async_trait]
impl SandboxBackend for MontySandbox {
    async fn execute(&self, code: &str, language: &Language) -> Result<ExecutionResult> {
        // MontySandbox only handles Python.
        if *language != Language::Python {
            anyhow::bail!("MontySandbox only supports Python; got {:?}", language);
        }

        let wrapped = Self::wrap_with_limits(code, self.config.memory_mb);
        let timeout_secs = self.config.timeout_secs;

        info!(
            timeout_secs,
            memory_mb = self.config.memory_mb,
            "MontySandbox: executing Python snippet"
        );

        // `python3 -c <code>` inside the shell's sandbox, never without it
        // unless the machine is itself the sandbox: when the sandbox cannot
        // run this is an error with the reason. The bubblewrap probe can
        // block for a moment, so off the async thread.
        let workspace = self.config.workspace_path.clone();
        let network_isolation = !self.config.network;
        let bwrap = self.bwrap.clone();
        let python = vec!["python3".to_string(), "-c".to_string(), wrapped];
        let (program, args) = if self.config.machine_is_sandbox {
            ("python3".to_string(), python[1..].to_vec())
        } else {
            tokio::task::spawn_blocking(move || {
                ShellSession::sandboxed_command(&workspace, network_isolation, &bwrap, &python)
            })
            .await
            .context("MontySandbox: the sandbox check did not finish")?
            .map_err(|e| anyhow::anyhow!("MontySandbox: Python not run: {e}"))?
        };

        let mut command = chatty_guard::process::async_command(&program);
        command
            .args(&args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            // Isolate the child from the parent's environment to reduce the
            // attack surface — pass only a minimal set of safe variables.
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/local/bin")
            .env("LANG", "en_US.UTF-8")
            .kill_on_drop(true);
        // sandbox-exec has no `--chdir`, and its profile only allows writes
        // under /tmp and the workspace.
        #[cfg(target_os = "macos")]
        {
            if let Some(workspace) = &self.config.workspace_path {
                command.current_dir(workspace);
            }
            command.env("TMPDIR", "/tmp");
        }
        let mut child = command
            .spawn()
            .with_context(|| format!("Failed to spawn python3 in the sandbox ({program})"))?;

        let mut stdout_handle = child.stdout.take().expect("stdout piped");
        let mut stderr_handle = child.stderr.take().expect("stderr piped");

        let collect = async {
            let mut stdout_buf = Vec::new();
            let mut stderr_buf = Vec::new();

            // Read both streams concurrently.
            tokio::try_join!(
                stdout_handle.read_to_end(&mut stdout_buf),
                stderr_handle.read_to_end(&mut stderr_buf),
            )?;

            let status = child.wait().await?;
            let exit_code = status.code().unwrap_or(-1) as i64;

            Ok::<ExecutionResult, anyhow::Error>(ExecutionResult {
                stdout: String::from_utf8_lossy(&stdout_buf).into_owned(),
                stderr: String::from_utf8_lossy(&stderr_buf).into_owned(),
                exit_code,
                timed_out: false,
                port_mappings: HashMap::new(),
                execution_engine: ExecutionEngine::Monty,
            })
        };

        match timeout(Duration::from_secs(timeout_secs), collect).await {
            Ok(result) => result,
            Err(_) => {
                // Best-effort kill
                let _ = child.kill().await;
                warn!(timeout_secs, "MontySandbox: execution timed out");
                Ok(ExecutionResult {
                    stdout: String::new(),
                    stderr: format!("Execution timed out after {} seconds.", timeout_secs),
                    exit_code: -1,
                    timed_out: true,
                    port_mappings: HashMap::new(),
                    execution_engine: ExecutionEngine::Monty,
                })
            }
        }
    }

    async fn destroy(self: Box<Self>) -> Result<()> {
        // Nothing to clean up — no containers, no persistent processes.
        Ok(())
    }

    fn has_port_exposed(&self, _port: u16) -> bool {
        // MontySandbox does not bind or publish any ports itself.  A future
        // Phase 5 REPL mode could expose ports via an embedded HTTP server,
        // but that is out of scope for Phase 1.
        false
    }

    async fn is_available(_docker_host: Option<&str>) -> Result<bool>
    where
        Self: Sized,
    {
        // Check that python3 is present and executable.
        let result = chatty_guard::process::async_command("python3")
            .arg("--version")
            .output()
            .await;

        Ok(result.map(|o| o.status.success()).unwrap_or(false))
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    // ── can_handle ────────────────────────────────────────────────────────────

    #[test]
    fn can_handle_simple_math() {
        assert!(MontySandbox::can_handle("x = 1 + 2\nprint(x)"));
    }

    #[test]
    fn can_handle_stdlib_math_import() {
        assert!(MontySandbox::can_handle("import math\nprint(math.sqrt(2))"));
    }

    #[test]
    fn can_handle_from_import() {
        assert!(MontySandbox::can_handle(
            "from collections import Counter\nprint(Counter('hello'))"
        ));
    }

    #[test]
    fn can_handle_csv_and_collections_imports_together() {
        assert!(MontySandbox::can_handle(
            "import csv\nfrom collections import Counter\nprint(csv, Counter)"
        ));
    }

    #[test]
    fn cannot_handle_third_party_import() {
        assert!(!MontySandbox::can_handle(
            "import numpy as np\nprint(np.array([1,2,3]))"
        ));
    }

    #[test]
    fn cannot_handle_subprocess() {
        assert!(!MontySandbox::can_handle(
            "import subprocess\nsubprocess.run(['ls'])"
        ));
    }

    #[test]
    fn cannot_handle_socket() {
        assert!(!MontySandbox::can_handle(
            "import socket\ns = socket.socket()"
        ));
    }

    #[test]
    fn cannot_handle_match_case() {
        let code = "x = 1\nmatch x:\n    case 1:\n        print('one')";
        assert!(!MontySandbox::can_handle(code));
    }

    #[test]
    fn can_handle_classes_are_allowed() {
        // Classes are allowed — the conservative heuristic only blocks
        // known-dangerous constructs, not class definitions.
        assert!(MontySandbox::can_handle(
            "class Foo:\n    pass\nprint(Foo())"
        ));
    }

    #[test]
    fn cannot_handle_os_system() {
        assert!(!MontySandbox::can_handle("import os\nos.system('id')"));
    }

    #[test]
    fn cannot_handle_os_popen() {
        assert!(!MontySandbox::can_handle("import os\nos.popen('id')"));
    }

    #[test]
    fn cannot_handle_import_os() {
        // Only the module list catches this one (mutation-check test).
        assert!(!MontySandbox::can_handle("import os\nprint(os.getcwd())"));
    }

    #[test]
    fn cannot_handle_asyncio_network() {
        assert!(!MontySandbox::can_handle(
            "import asyncio\nasyncio.open_connection('127.0.0.1', 1)"
        ));
    }

    #[test]
    fn cannot_handle_pathlib_read() {
        assert!(!MontySandbox::can_handle(
            "import pathlib\nprint(pathlib.Path('~/.ssh/id_rsa').read_text())"
        ));
    }

    #[test]
    fn cannot_handle_exec_string_concat() {
        assert!(!MontySandbox::can_handle("exec('imp'+'ort sub'+'process')"));
    }

    #[test]
    fn cannot_handle_sys_modules_lookup() {
        assert!(!MontySandbox::can_handle(
            "import sys\nsys.modules['o'+'s'].system('id')"
        ));
    }

    #[test]
    fn cannot_handle_open_file() {
        assert!(!MontySandbox::can_handle("open('/etc/passwd').read()"));
    }

    #[test]
    fn can_handle_plain_stdlib_still_allowed() {
        assert!(MontySandbox::can_handle("import math\nprint(math.sqrt(2))"));
        assert!(MontySandbox::can_handle(
            "from collections import Counter\nprint(Counter('hello'))"
        ));
    }

    #[tokio::test]
    async fn manager_rejects_import_os_without_docker_fallback() {
        let config = SandboxConfig {
            allow_docker_fallback: false,
            ..SandboxConfig::default()
        };
        let manager = crate::sandbox::manager::SandboxManager::new(config);
        let result = manager
            .execute("import os\nprint(1)", &Language::Python, None)
            .await;
        let err = result.expect_err("import os must not run in Monty-only mode");
        assert!(
            err.to_string().contains("Monty-only mode supports stdlib"),
            "should be rejected before running, got: {err}"
        );
    }

    // ── is_supported_import ───────────────────────────────────────────────────

    #[test]
    fn unsupported_import_os_path() {
        assert!(!MontySandbox::is_supported_import(
            "from os.path import join"
        ));
    }

    #[test]
    fn unsupported_import_requests() {
        assert!(!MontySandbox::is_supported_import("import requests"));
    }

    #[test]
    fn unsupported_import_pandas() {
        assert!(!MontySandbox::is_supported_import(
            "from pandas import DataFrame"
        ));
    }

    // ── wrap_with_limits ─────────────────────────────────────────────────────

    #[test]
    fn wrap_injects_resource_limits() {
        let wrapped = MontySandbox::wrap_with_limits("print(42)", 256);
        assert!(wrapped.contains("setrlimit"));
        assert!(wrapped.contains("print(42)"));
        // 256 MB in bytes
        assert!(wrapped.contains(&(256u64 * 1024 * 1024).to_string()));
    }

    // ── execute (integration, requires python3 and a working sandbox) ────────

    /// Whether the shell's sandbox runs here; says so when it does not.
    fn sandbox_works() -> bool {
        let works = ShellSession::can_sandbox();
        if !works {
            eprintln!("Skipping: the shell's sandbox cannot run here");
        }
        works
    }

    fn config_with_workspace(workspace: &std::path::Path) -> SandboxConfig {
        SandboxConfig {
            workspace_path: Some(workspace.to_string_lossy().into_owned()),
            ..SandboxConfig::default()
        }
    }

    #[tokio::test]
    async fn execute_hello_world() {
        if !sandbox_works() {
            return;
        }
        let sandbox = MontySandbox::new(SandboxConfig::default());
        let result = sandbox
            .execute("print('hello world')", &Language::Python)
            .await;

        let r = result.expect("execution succeeded");
        assert_eq!(r.stdout.trim(), "hello world");
        assert_eq!(r.exit_code, 0);
        assert!(!r.timed_out);
    }

    #[tokio::test]
    async fn execute_stderr_captured() {
        if !sandbox_works() {
            return;
        }
        let sandbox = MontySandbox::new(SandboxConfig::default());
        let result = sandbox
            .execute("import sys\nsys.stderr.write('err\\n')", &Language::Python)
            .await;

        let r = result.unwrap();
        assert!(r.stderr.contains("err"), "stderr should contain 'err'");
    }

    #[tokio::test]
    async fn execute_stops_a_script_that_runs_too_long() {
        if !sandbox_works() {
            return;
        }
        let config = SandboxConfig {
            timeout_secs: 1,
            ..SandboxConfig::default()
        };
        let started = std::time::Instant::now();
        let r = MontySandbox::new(config)
            .execute("import time\ntime.sleep(30)", &Language::Python)
            .await
            .unwrap();
        assert!(r.timed_out, "{r:?}");
        assert!(r.stderr.contains("timed out"), "{r:?}");
        assert!(started.elapsed() < Duration::from_secs(15));
    }

    /// AGE-524: the code sees the workspace, not the rest of the computer,
    /// and neither does a command it starts with `os.system`.
    #[tokio::test]
    async fn execute_cannot_read_outside_the_workspace_but_writes_inside() {
        if !sandbox_works() {
            return;
        }
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret.txt");
        std::fs::write(&secret, "age524-outside-secret").unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let made = workspace.path().join("made.txt");
        let code = format!(
            r#"import os
try:
    print("READ:" + open({secret:?}).read())
except Exception as e:
    print("refused:", type(e).__name__)
open({made:?}, "w").write("inside")
os.system("cat {secret} 2>/dev/null")
"#,
            secret = secret.to_string_lossy(),
            made = made.to_string_lossy(),
        );
        let r = MontySandbox::new(config_with_workspace(workspace.path()))
            .execute(&code, &Language::Python)
            .await
            .unwrap();
        assert_eq!(r.exit_code, 0, "{r:?}");
        assert!(r.stdout.contains("refused:"), "{r:?}");
        assert!(!r.stdout.contains("age524-outside-secret"), "{r:?}");
        assert_eq!(std::fs::read_to_string(&made).unwrap(), "inside");
    }

    /// AGE-524: with the network off the code sees only the loopback
    /// interface.
    #[tokio::test]
    async fn execute_without_network_sees_only_loopback() {
        if !sandbox_works() {
            return;
        }
        let code = r#"names = [l.split(":")[0].strip() for l in open("/proc/net/dev").read().splitlines()[2:]]
print(",".join(sorted(n for n in names if n)))
"#;
        let r = MontySandbox::new(SandboxConfig::default())
            .execute(code, &Language::Python)
            .await
            .unwrap();
        assert_eq!(r.exit_code, 0, "{r:?}");
        assert_eq!(r.stdout.trim(), "lo", "{r:?}");
    }

    /// AGE-524: where the sandbox cannot run, `execute` says why and the
    /// code does not run on the computer.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn execute_without_a_sandbox_is_an_error_and_runs_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let made = dir.path().join("made.txt");
        let code = format!("open({:?}, 'w').write('ran')", made.to_string_lossy());
        let error = MontySandbox::new(SandboxConfig::default())
            .with_bwrap("/nonexistent/age-524-bwrap")
            .execute(&code, &Language::Python)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("sandbox unavailable"), "{error}");
        assert!(error.contains("not installed"), "{error}");
        // Give a stray process a moment, then check nothing ran.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!made.exists(), "the code ran without the sandbox");
    }

    /// AGE-524: in a hosted guest the VM is the sandbox, so Python runs there
    /// without bubblewrap; it is off by default.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn execute_runs_directly_when_the_machine_is_the_sandbox() {
        assert!(!SandboxConfig::default().machine_is_sandbox);
        let config = SandboxConfig {
            machine_is_sandbox: true,
            ..SandboxConfig::default()
        };
        let r = MontySandbox::new(config)
            .with_bwrap("/nonexistent/age-524-bwrap")
            .execute("print(6 * 7)", &Language::Python)
            .await
            .unwrap();
        assert_eq!(r.stdout.trim(), "42", "{r:?}");
    }

    #[tokio::test]
    async fn execute_rejects_non_python() {
        let sandbox = MontySandbox::new(SandboxConfig::default());
        let result = sandbox
            .execute("console.log('hi')", &Language::JavaScript)
            .await;
        assert!(result.is_err(), "should reject non-Python language");
    }
}
