use anyhow::{Result, anyhow};
use serde::Serialize;
use std::path::PathBuf;
use tracing::{debug, info};

use super::path_validator::PathValidator;

/// Serializes `git worktree add` across the process.
///
/// `git worktree add` is not safe to run concurrently against one
/// repository: it enumerates `.git/worktrees/*` to check for conflicts
/// while writing a new entry there, and a reader can catch another add's
/// entry mid-write (e.g. `failed to read .git/worktrees/<name>/commondir:
/// Success`). Every caller funnels through one broker process (the
/// worker's own `chatty-tui` subprocess is handed an already-created
/// worktree path, never adds one itself), so one process-wide lock is
/// enough to make concurrent worker fan-out safe.
static WORKTREE_ADD_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

/// Output from `git status`
#[derive(Debug, Serialize)]
pub struct GitStatusOutput {
    /// Current branch name
    pub branch: String,
    /// Staged files
    pub staged: Vec<String>,
    /// Modified (unstaged) files
    pub modified: Vec<String>,
    /// Untracked files
    pub untracked: Vec<String>,
    /// Raw status output
    pub raw: String,
}

/// A single entry from `git log`
#[derive(Debug, Serialize)]
pub struct GitLogEntry {
    pub hash: String,
    pub author: String,
    pub date: String,
    pub message: String,
}

/// Output from `git add`
#[derive(Debug, Serialize)]
pub struct GitAddOutput {
    /// Files that were staged
    pub staged_files: Vec<String>,
    /// Summary message
    pub message: String,
}

/// Output from `git commit`
#[derive(Debug, Serialize)]
pub struct GitCommitOutput {
    /// The commit hash
    pub hash: String,
    /// The commit message used
    pub message: String,
    /// Summary line from git (e.g., "1 file changed, 2 insertions(+)")
    pub summary: String,
}

/// Output from `git merge`
#[derive(Debug, Serialize)]
pub struct GitMergeOutput {
    /// The branch that was merged
    pub branch: String,
    /// HEAD after the merge: the branch tip on a fast-forward, the new
    /// merge commit otherwise
    pub hash: String,
    /// What git printed (e.g. "Fast-forward" or "Merge made by the 'ort' strategy.")
    pub summary: String,
}

/// A single entry from `git worktree list`
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct GitWorktree {
    /// Absolute path of the worktree's working directory
    pub path: String,
    /// Branch checked out there, if any (detached worktrees have none)
    pub branch: Option<String>,
}

/// Directory, relative to the workspace root, that holds per-worker worktrees.
///
/// ADR-0012 leaves the location open between "under the workspace" and "beside
/// it"; under it keeps every worker path inside the `PathValidator` root, which
/// is the property the filesystem tools rely on.
pub const WORKTREE_DIR: &str = ".chatty/worktrees";

/// Git operations service.
///
/// All operations are workspace-restricted via PathValidator and executed
/// using `tokio::process::Command`. Dangerous operations (force push,
/// hard reset) are intentionally excluded.
pub struct GitService {
    workspace_root: PathBuf,
    validator: PathValidator,
}

impl std::fmt::Debug for GitService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitService")
            .field("workspace_root", &self.workspace_root)
            .finish()
    }
}

/// `-c` options for every git command chatty runs on the host in an
/// agent-writable repository. A sandboxed command can write `.git/config`
/// or a hook where the sandbox allows it, and the user's checkout may
/// predate the read-only binds; these keep host git from running what was
/// planted there (AGE-1288). Git config given with `-c` wins over the
/// repository's own.
pub(crate) const HOST_GIT_HARDENING: &[&str] = &[
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.pager=cat",
    "-c",
    "protocol.ext.allow=never",
];

/// Insert `--no-ext-diff --no-textconv` after a subcommand that can run a
/// diff driver named by the repository's config.
fn harden_subcommand<'a>(args: &[&'a str]) -> Vec<&'a str> {
    let mut out = args.to_vec();
    if matches!(args.first(), Some(&("diff" | "log" | "show"))) {
        out.splice(1..1, ["--no-ext-diff", "--no-textconv"]);
    }
    out
}

/// Parse `git status --porcelain=v1 -z` into (staged, modified, untracked).
///
/// Entries are `XY name` separated by NUL; for a rename or copy the old name
/// is the next entry. Conflicts (`UU`, `AA`, `DU`, ...) go in `modified` with
/// both letters and not in `staged`.
pub(crate) fn parse_porcelain_z(raw: &str) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut staged = Vec::new();
    let mut modified = Vec::new();
    let mut untracked = Vec::new();

    let mut entries = raw.split('\0');
    while let Some(entry) = entries.next() {
        let bytes = entry.as_bytes();
        if bytes.len() < 4 || bytes[2] != b' ' || !entry.is_char_boundary(3) {
            continue;
        }
        let (x, y) = (bytes[0] as char, bytes[1] as char);
        let file = &entry[3..];
        // The old name of a rename or copy follows as its own entry.
        let old = if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') {
            entries.next()
        } else {
            None
        };

        if matches!(
            (x, y),
            ('D', 'D')
                | ('A', 'U')
                | ('U', 'D')
                | ('U', 'A')
                | ('D', 'U')
                | ('A', 'A')
                | ('U', 'U')
        ) {
            modified.push(format!("{x}{y} {file}"));
            continue;
        }
        if x == '?' {
            untracked.push(file.to_string());
            continue;
        }
        if matches!(x, 'A' | 'M' | 'D' | 'R' | 'C' | 'T') {
            match old {
                Some(old) if matches!(x, 'R' | 'C') => staged.push(format!("{x} {old} -> {file}")),
                _ => staged.push(format!("{x} {file}")),
            }
        }
        if matches!(y, 'M' | 'D' | 'T') {
            modified.push(format!("{y} {file}"));
        }
    }
    (staged, modified, untracked)
}

impl GitService {
    /// Create a new GitService with the given workspace root.
    ///
    /// Validates the workspace exists and is a git repository.
    pub async fn new(workspace_root: &str) -> Result<Self> {
        let validator = PathValidator::new(workspace_root).await?;
        let root = validator.workspace_root().to_path_buf();

        // Verify git is installed
        let git_check = chatty_guard::process::async_command("git")
            .arg("--version")
            .output()
            .await
            .map_err(|e| anyhow!("Git is not installed or not in PATH: {}", e))?;

        if !git_check.status.success() {
            return Err(anyhow!("Git is not available on this system"));
        }

        // Verify workspace is a git repository
        let repo_check = chatty_guard::process::async_command("git")
            .args(["rev-parse", "--git-dir"])
            .current_dir(&root)
            .output()
            .await
            .map_err(|e| anyhow!("Failed to check git repository: {}", e))?;

        if !repo_check.status.success() {
            return Err(anyhow!(
                "'{}' is not a git repository. Initialize with 'git init' first.",
                workspace_root
            ));
        }

        info!(workspace = %root.display(), "Git service initialized");

        Ok(Self {
            workspace_root: root,
            validator,
        })
    }

    /// Run a git command in the workspace directory.
    ///
    /// The workspace is writable by the agent's (sandboxed) shell, so its
    /// repository config and hooks are not trusted: every call turns off
    /// hooks, fsmonitor, the pager and external diff/textconv drivers
    /// (AGE-1288). See [`HOST_GIT_HARDENING`].
    async fn run_git(&self, args: &[&str]) -> Result<String> {
        debug!(args = ?args, "Running git command");

        // Pinned to the workspace's own `.git` and refused when the
        // repository config names a command git could run (AGE-1362).
        let mut git = crate::services::host_git::host_git(&self.workspace_root)
            .await
            .map_err(|why| anyhow!(why))?;
        let output = git
            .args(harden_subcommand(args))
            .output()
            .await
            .map_err(|e| anyhow!("Failed to execute git command: {}", e))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(anyhow!("git {} failed: {}", args.join(" "), stderr.trim()));
        }

        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        Ok(stdout)
    }

    /// Get repository status.
    pub async fn status(&self) -> Result<GitStatusOutput> {
        // Get branch name; git prints an empty line (and succeeds) when no
        // branch is checked out.
        let branch = self
            .run_git(&["branch", "--show-current"])
            .await
            .map(|b| b.trim().to_string())
            .unwrap_or_default();
        let branch = if branch.is_empty() {
            "HEAD (detached)".to_string()
        } else {
            branch
        };

        // NUL-separated, so names are never quoted or escaped.
        let raw = self.run_git(&["status", "--porcelain=v1", "-z"]).await?;
        let (staged, modified, untracked) = parse_porcelain_z(&raw);

        // Get human-readable status for raw output
        let human_status = self.run_git(&["status"]).await?;

        Ok(GitStatusOutput {
            branch,
            staged,
            modified,
            untracked,
            raw: human_status.trim().to_string(),
        })
    }

    /// Get diff output.
    ///
    /// If `staged` is true, shows staged changes (`git diff --cached`).
    /// Otherwise shows unstaged changes.
    /// If `path` is provided, it is validated to be within the workspace
    /// boundary before being passed to git.
    pub async fn diff(&self, staged: bool, path: Option<&str>) -> Result<String> {
        let validated_path = self.validate_diff_path(path).await?;

        let mut args = vec!["diff"];
        if staged {
            args.push("--cached");
        }
        if let Some(ref p) = validated_path {
            args.push("--");
            args.push(p);
        }

        let output = self.run_git(&args).await?;
        if output.trim().is_empty() {
            Ok("No changes found.".to_string())
        } else {
            Ok(output)
        }
    }

    /// Get commit log.
    ///
    /// Returns up to `max_count` recent commits.
    pub async fn log(&self, max_count: u32) -> Result<Vec<GitLogEntry>> {
        let count_str = max_count.to_string();
        let output = self
            .run_git(&[
                "log",
                &format!("--max-count={}", count_str),
                "--format=%H%n%an%n%ai%n%s%n---END---",
            ])
            .await?;

        let mut entries = Vec::new();
        let mut lines = output.lines();

        loop {
            let hash = match lines.next() {
                Some(h) if !h.is_empty() => h.to_string(),
                _ => break,
            };
            let author = lines.next().unwrap_or("").to_string();
            let date = lines.next().unwrap_or("").to_string();
            let message = lines.next().unwrap_or("").to_string();
            // Consume the ---END--- separator
            let _ = lines.next();

            entries.push(GitLogEntry {
                hash,
                author,
                date,
                message,
            });
        }

        Ok(entries)
    }

    /// Stage files for commit.
    ///
    /// Each path is validated to be within the workspace. Supports individual
    /// files and directories. Does NOT accept the "." shorthand — callers
    /// must enumerate paths explicitly to prevent accidentally staging
    /// secrets or large binaries.
    pub async fn add(&self, paths: &[String]) -> Result<GitAddOutput> {
        if paths.is_empty() {
            return Err(anyhow!("At least one path is required"));
        }

        // Validate every path is within the workspace.
        // Uses PathValidator::validate() which canonicalizes both the path and
        // the workspace root, so symlinked roots (e.g. /tmp → /private/tmp on
        // macOS) are handled correctly. A path that is gone from disk may
        // still be staged as a deletion when git knows it.
        for p in paths {
            self.validator.validate(p).await?;
        }

        let path_refs: Vec<&str> = paths.iter().map(|s| s.as_str()).collect();
        let mut args = vec!["--literal-pathspecs", "add", "--"];
        args.extend(path_refs.iter());

        self.run_git(&args).await?;

        info!(paths = ?paths, "Files staged");

        Ok(GitAddOutput {
            staged_files: paths.to_vec(),
            message: format!("Successfully staged {} file(s)", paths.len()),
        })
    }

    /// Check one path given to `add`. An entry on disk (a broken link
    /// included) goes through `validate`. One that is gone is accepted only
    /// as a deletion: no `..`, inside the workspace, and known to git.
    async fn check_add_path(&self, p: &str) -> Result<()> {
        let requested = std::path::Path::new(p);
        let full = if requested.is_absolute() {
            requested.to_path_buf()
        } else {
            self.workspace_root.join(requested)
        };
        if tokio::fs::symlink_metadata(&full).await.is_ok() {
            return self.validator.validate(p).await.map(|_| ());
        }
        if self.is_tracked_deletion(p, requested, &full).await {
            return Ok(());
        }
        self.validator.validate(p).await.map(|_| ())
    }

    async fn is_tracked_deletion(
        &self,
        p: &str,
        requested: &std::path::Path,
        full: &std::path::Path,
    ) -> bool {
        use std::path::Component;
        if p.is_empty() || requested.components().any(|c| c == Component::ParentDir) {
            return false;
        }
        // The nearest folder that still exists must resolve inside the workspace.
        let mut inside = false;
        for ancestor in full.ancestors().skip(1) {
            if let Ok(canonical) = tokio::fs::canonicalize(ancestor).await {
                inside = canonical.starts_with(&self.workspace_root);
                break;
            }
        }
        inside
            && self
                .run_git(&[
                    "--literal-pathspecs",
                    "ls-files",
                    "--error-unmatch",
                    "--",
                    p,
                ])
                .await
                .is_ok()
    }

    /// Create a commit with the given message.
    ///
    /// Only commits already-staged changes. Returns an error if there are
    /// no staged changes.
    pub async fn commit(&self, message: &str) -> Result<GitCommitOutput> {
        if message.trim().is_empty() {
            return Err(anyhow!("Commit message cannot be empty"));
        }

        // Check there are staged changes
        let staged_check = self.run_git(&["diff", "--cached", "--stat"]).await?;
        if staged_check.trim().is_empty() {
            return Err(anyhow!(
                "No staged changes to commit. Use 'git add' to stage changes first."
            ));
        }

        // Perform the commit
        let output = self.run_git(&["commit", "-m", message]).await?;

        // Get the commit hash
        let hash = self
            .run_git(&["rev-parse", "HEAD"])
            .await?
            .trim()
            .to_string();

        info!(hash = %hash, "Commit created");

        Ok(GitCommitOutput {
            hash,
            message: message.to_string(),
            summary: output.trim().to_string(),
        })
    }

    /// Validate a branch name per `git check-ref-format` rules.
    ///
    /// See <https://git-scm.com/docs/git-check-ref-format> for the full spec.
    fn validate_branch_name(name: &str) -> Result<()> {
        if name.is_empty() {
            return Err(anyhow!("Branch name cannot be empty"));
        }
        if name.len() > 255 {
            return Err(anyhow!("Branch name too long (max 255 characters)"));
        }

        // Forbidden characters: git-reserved + shell metacharacters + glob chars
        let forbidden = [
            '~', '^', ':', '\\', ' ', '\t', '\n', '\x7f', // original set
            '?', '*', '[', // glob characters rejected by git
        ];
        for ch in &forbidden {
            if name.contains(*ch) {
                return Err(anyhow!(
                    "Branch name contains invalid character: '{}'",
                    ch.escape_default()
                ));
            }
        }
        // No ASCII control characters (0x00–0x1F, 0x7F)
        if name.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(anyhow!("Branch name cannot contain control characters"));
        }

        // Sequence rules
        if name.contains("..") {
            return Err(anyhow!("Branch name cannot contain '..'"));
        }
        if name.contains("@{") {
            return Err(anyhow!("Branch name cannot contain '@{{'"));
        }
        if name.contains("//") {
            return Err(anyhow!("Branch name cannot contain consecutive slashes"));
        }

        // Start/end rules
        if name.starts_with('-') {
            return Err(anyhow!("Branch name cannot start with '-'"));
        }
        if name.starts_with('/') || name.ends_with('/') {
            return Err(anyhow!("Branch name cannot start or end with '/'"));
        }
        if name.ends_with('.') {
            return Err(anyhow!("Branch name cannot end with '.'"));
        }
        if name.ends_with(".lock") {
            return Err(anyhow!("Branch name cannot end with '.lock'"));
        }

        // No path component can start with '.' (e.g. "feat/.hidden" is invalid)
        for component in name.split('/') {
            if component.starts_with('.') {
                return Err(anyhow!(
                    "Branch name component cannot start with '.': '{}'",
                    component
                ));
            }
            if component.is_empty() {
                // Already caught by the "//" check, but be defensive
                return Err(anyhow!("Branch name cannot contain empty path components"));
            }
        }

        Ok(())
    }
}

mod branches;
#[cfg(test)]
mod tests;
mod worktree;
