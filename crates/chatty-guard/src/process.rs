//! The one place a host process is created (AGE-2580). Every non-test spawn in
//! `chatty-core`, `chatty-browser` and `chatty-secrets` starts from one of the
//! two constructors here, so what the agent's host may run is reviewed in one
//! module and `scripts/check-spawn.sh` can hold the line.
//!
//! The constructors change nothing: same program, same arguments, same
//! environment (inherited until the caller says otherwise), same working
//! directory, same stdio. The caller still sets those on the returned command.

use std::ffi::OsStr;

/// A blocking [`std::process::Command`] for `program`, exactly as
/// `Command::new(program)` would build it.
pub fn command(program: impl AsRef<OsStr>) -> std::process::Command {
    std::process::Command::new(program)
}

/// A [`tokio::process::Command`] for `program`, exactly as
/// `tokio::process::Command::new(program)` would build it.
pub fn async_command(program: impl AsRef<OsStr>) -> tokio::process::Command {
    tokio::process::Command::new(program)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_keeps_program_and_inherits_environment() {
        let cmd = command("git");
        assert_eq!(cmd.get_program(), "git");
        assert_eq!(cmd.get_args().count(), 0);
        assert_eq!(cmd.get_envs().count(), 0);
        assert!(cmd.get_current_dir().is_none());
    }

    #[tokio::test]
    async fn async_command_keeps_program_and_runs() {
        let mut cmd = async_command("git");
        assert_eq!(cmd.as_std().get_program(), "git");
        assert_eq!(cmd.as_std().get_envs().count(), 0);
        if let Ok(out) = cmd.arg("--version").output().await {
            assert!(out.status.success());
        }
    }
}
