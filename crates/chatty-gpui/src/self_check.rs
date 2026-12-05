//! `chatty --self-check`: is every tool in this binary, and do its libraries load?
//!
//! No window, no model, no network. It prints one line per check and the hash
//! of the tools the app would offer a model, and exits 0 when every check
//! passed, 1 otherwise. A release runner runs it on Linux, macOS and Windows:
//! `cargo check` there shows the app compiles, this shows the built binary
//! works where compiling is not enough (pdfium binds, DuckDB opens, no tool
//! went missing). The checks themselves are
//! [`chatty_core::services::self_check`] (AGE-2567).
//!
//! The check must not touch the profile of whoever runs it, and the
//! repositories resolve the profile directory when they are initialized. So
//! `--self-check` does nothing itself: it starts this same binary again as
//! `--self-check-run`, with the profile pointed at a temporary directory and
//! the file secret store selected, and reports what that process found.
//! On Windows the profile directory comes from the system, not from the
//! environment, so there it is read where it is; the file secret store still
//! keeps the keychain untouched.

use std::path::Path;
use std::process::Command;

const FLAG: &str = "--self-check";
const RUN_FLAG: &str = "--self-check-run";

/// The exit code when the process was started for a self-check, `None` when
/// it is an ordinary start of the app.
pub fn from_args() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(at) = args.iter().position(|arg| arg == RUN_FLAG) {
        let Some(workspace) = args.get(at + 1) else {
            eprintln!("{RUN_FLAG} needs a workspace directory");
            return Some(2);
        };
        return Some(run(Path::new(workspace)));
    }
    args.iter().any(|arg| arg == FLAG).then(isolate_and_run)
}

/// Start `--self-check-run` in a process whose profile is a temporary directory.
fn isolate_and_run() -> i32 {
    let scratch = match tempfile::tempdir() {
        Ok(dir) => dir,
        Err(error) => {
            eprintln!("FAIL  scratch directory: {error}");
            return 1;
        }
    };
    let home = scratch.path().join("home");
    let workspace = scratch.path().join("workspace");
    for dir in [&home, &workspace] {
        if let Err(error) = std::fs::create_dir_all(dir) {
            eprintln!("FAIL  scratch directory: {error}");
            return 1;
        }
    }
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => {
            eprintln!("FAIL  own path: {error}");
            return 1;
        }
    };
    let status = Command::new(exe)
        .arg(RUN_FLAG)
        .arg(&workspace)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("CHATTY_SECRET_STORE", "file")
        .status();
    match status {
        Ok(status) => status.code().unwrap_or(1),
        Err(error) => {
            eprintln!("FAIL  starting the check: {error}");
            1
        }
    }
}

/// Run the checks in this process and print what they found.
fn run(workspace: &Path) -> i32 {
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            println!("FAIL  runtime: {error}");
            return 1;
        }
    };
    let report = runtime.block_on(chatty_core::services::self_check::run(workspace));
    for step in &report.steps {
        match &step.outcome {
            Ok(found) => println!("ok    {}: {found}", step.name),
            Err(why) => println!("FAIL  {}: {why}", step.name),
        }
    }
    if let Some(surface) = &report.surface {
        println!("tools {} {}", surface.key, surface.sha256);
    }
    if report.passed() {
        println!("self-check: passed ({} checks)", report.steps.len());
        0
    } else {
        println!("self-check: FAILED");
        1
    }
}
