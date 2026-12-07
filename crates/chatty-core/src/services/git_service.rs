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
        // Get branch name
        let branch = self
            .run_git(&["branch", "--show-current"])
            .await
            .unwrap_or_else(|_| "HEAD (detached)".to_string())
            .trim()
            .to_string();

        // Get porcelain status for parsing
        let raw = self.run_git(&["status", "--porcelain=v1"]).await?;

        let mut staged = Vec::new();
        let mut modified = Vec::new();
        let mut untracked = Vec::new();

        for line in raw.lines() {
            if line.len() < 3 {
                continue;
            }
            let index_status = line.as_bytes()[0] as char;
            let worktree_status = line.as_bytes()[1] as char;
            let file = line[3..].to_string();

            // Staged changes (index column)
            if matches!(index_status, 'A' | 'M' | 'D' | 'R' | 'C') {
                staged.push(format!("{} {}", index_status, file));
            }

            // Unstaged changes (worktree column)
            if matches!(worktree_status, 'M' | 'D') {
                modified.push(format!("{} {}", worktree_status, file));
            }

            // Untracked
            if index_status == '?' {
                untracked.push(file);
            }
        }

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
        // macOS) are handled correctly.
        for p in paths {
            self.validator.validate(p).await?;
        }

        let path_refs: Vec<&str> = paths.iter().map(|s| s.as_str()).collect();
        let mut args = vec!["add", "--"];
        args.extend(path_refs.iter());

        self.run_git(&args).await?;

        info!(paths = ?paths, "Files staged");

        Ok(GitAddOutput {
            staged_files: paths.to_vec(),
            message: format!("Successfully staged {} file(s)", paths.len()),
        })
    }

    /// Create a new branch.
    pub async fn create_branch(&self, name: &str) -> Result<String> {
        // Validate branch name doesn't contain dangerous characters
        Self::validate_branch_name(name)?;

        self.run_git(&["branch", name]).await?;

        info!(branch = %name, "Branch created");
        Ok(format!("Branch '{}' created successfully", name))
    }

    /// Whether a local branch of this name exists. Branches are shared by
    /// every worktree of a repository, so this is also the check for "may a
    /// worktree still be created on it" (AGE-402).
    pub async fn branch_exists(&self, name: &str) -> Result<bool> {
        Self::validate_branch_name(name)?;

        let listed = self
            .run_git(&["branch", "--list", "--format=%(refname:short)", name])
            .await?;
        Ok(listed.lines().any(|line| line.trim() == name))
    }

    /// Whether `HEAD` names a commit: `false` in a fresh `git init` with
    /// nothing committed yet, whose branch is unborn — nothing a worktree
    /// can be branched from (AGE-822).
    pub async fn has_commits(&self) -> bool {
        self.run_git(&["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
            .await
            .is_ok()
    }

    /// The branch actually checked out at this tree's root, or `None` on a
    /// detached `HEAD` — a tree with no branch of its own to fall back to.
    ///
    /// What a nested worker's base falls back to when the branch it was
    /// told to start from no longer exists (AGE-820): whatever this tree is
    /// really on, read off `git` itself rather than trusted from a name a
    /// caller reconstructed or cached earlier.
    pub async fn current_branch(&self) -> Result<Option<String>> {
        let name = self.run_git(&["rev-parse", "--abbrev-ref", "HEAD"]).await?;
        let name = name.trim();
        if name.is_empty() || name == "HEAD" {
            Ok(None)
        } else {
            Ok(Some(name.to_string()))
        }
    }

    /// The commit this tree's `HEAD` is at, as a full hash: where a resumed
    /// handle's task starts, and so what its evidence is measured from
    /// (RC-3).
    pub async fn head_commit(&self) -> Result<String> {
        Ok(self
            .run_git(&["rev-parse", "HEAD"])
            .await?
            .trim()
            .to_string())
    }

    /// The repository's default branch: `main` or `master`, whichever
    /// exists locally. `None` when neither does.
    ///
    /// What a worker's branch is measured against (AGE-406). Deliberately
    /// not `origin/HEAD`: a worktree in a repository with no remote — a
    /// scratch clone, every test repository — has no symbolic ref to read,
    /// and the answer would then be "no evidence" rather than a diff.
    pub async fn default_branch(&self) -> Option<String> {
        for candidate in ["main", "master"] {
            if self.branch_exists(candidate).await.unwrap_or(false) {
                return Some(candidate.to_string());
            }
        }
        None
    }

    /// How many commits `branch` carries that `base` does not.
    pub async fn commits_ahead(&self, base: &str, branch: &str) -> Result<usize> {
        Self::validate_branch_name(base)?;
        Self::validate_branch_name(branch)?;

        let range = format!("{base}..{branch}");
        let counted = self.run_git(&["rev-list", "--count", &range]).await?;
        Ok(counted.trim().parse().unwrap_or(0))
    }

    /// The local branches whose tips `base` does not contain, most recently
    /// committed first (AGE-922: the open work a resumed session finds).
    pub async fn branches_not_merged(&self, base: &str) -> Result<Vec<String>> {
        Self::validate_branch_name(base)?;

        let listed = self
            .run_git(&[
                "for-each-ref",
                "--sort=-committerdate",
                &format!("--no-merged={base}"),
                "--format=%(refname:short)",
                "refs/heads/",
            ])
            .await?;
        Ok(listed
            .lines()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect())
    }

    /// The subject line of `branch`'s tip commit.
    pub async fn last_subject(&self, branch: &str) -> Result<String> {
        Self::validate_branch_name(branch)?;

        let subject = self
            .run_git(&["log", "-1", "--format=%s", branch, "--"])
            .await?;
        Ok(subject.trim().to_string())
    }

    /// How many paths `git status --porcelain` lists: staged, modified or
    /// untracked, each path once.
    pub async fn changed_path_count(&self) -> Result<usize> {
        let raw = self.run_git(&["status", "--porcelain=v1"]).await?;
        Ok(raw.lines().filter(|line| !line.trim().is_empty()).count())
    }

    /// `git diff --stat <base>..<branch>`: the summary of what a branch
    /// changed, as a reviewer reads it.
    pub async fn diff_stat(&self, base: &str, branch: &str) -> Result<String> {
        Self::validate_branch_name(base)?;
        Self::validate_branch_name(branch)?;

        let range = format!("{base}..{branch}");
        let stat = self.run_git(&["diff", "--stat", &range]).await?;
        Ok(stat.trim().to_string())
    }

    /// `git diff <base>..<head>`: what `head` changed relative to `base`,
    /// independent of the working tree — how a reviewer without a shell
    /// reads a worker's branch (AGE-404). `path` restricts it like
    /// [`Self::diff`] does.
    pub async fn diff_range(&self, base: &str, head: &str, path: Option<&str>) -> Result<String> {
        Self::validate_branch_name(base)?;
        Self::validate_branch_name(head)?;
        let validated_path = self.validate_diff_path(path).await?;

        let range = format!("{base}..{head}");
        let mut args = vec!["diff", &range];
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

    /// A `path` argument to a diff, checked to be inside the workspace.
    /// `validate_parent` rather than `validate`: a deleted file still has a
    /// diff.
    async fn validate_diff_path(&self, path: Option<&str>) -> Result<Option<String>> {
        match path {
            Some(p) => {
                let _ = self.validator.validate_parent(p).await.map_err(|e| {
                    anyhow!("Path '{}' is outside the workspace or invalid: {}", p, e)
                })?;
                Ok(Some(p.to_string()))
            }
            None => Ok(None),
        }
    }

    /// Merge `branch` into the current branch (AGE-404).
    ///
    /// `no_ff` forces a merge commit even when a fast-forward would do; the
    /// commit takes `message` when one is given and git's default otherwise.
    /// On a conflict the error names the conflicting files and the tree is
    /// left in the conflicted state, `MERGE_HEAD` and markers included: the
    /// `coder-reviewer` skill has the leader report the files and stop, not
    /// resolve them.
    pub async fn merge(
        &self,
        branch: &str,
        no_ff: bool,
        message: Option<&str>,
    ) -> Result<GitMergeOutput> {
        Self::validate_branch_name(branch)?;

        let mut args = vec!["merge", "--no-edit"];
        if no_ff {
            args.push("--no-ff");
        }
        if let Some(m) = message.map(str::trim).filter(|m| !m.is_empty()) {
            args.push("-m");
            args.push(m);
        }
        args.push(branch);

        let output = chatty_guard::process::async_command("git")
            .args(&args)
            .current_dir(&self.workspace_root)
            .output()
            .await
            .map_err(|e| anyhow!("Failed to execute git command: {}", e))?;

        if !output.status.success() {
            let conflicts = self
                .run_git(&["diff", "--name-only", "--diff-filter=U"])
                .await
                .unwrap_or_default();
            let conflicts: Vec<&str> = conflicts.lines().filter(|l| !l.is_empty()).collect();
            if !conflicts.is_empty() {
                return Err(anyhow!(
                    "Merge of '{}' has conflicts in: {}. The tree is left in the conflicted \
                     state (MERGE_HEAD set, markers in the files); nothing was committed.",
                    branch,
                    conflicts.join(", ")
                ));
            }
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            return Err(anyhow!(
                "git {} failed: {}",
                args.join(" "),
                format!("{}\n{}", stdout.trim(), stderr.trim()).trim()
            ));
        }

        let hash = self
            .run_git(&["rev-parse", "HEAD"])
            .await?
            .trim()
            .to_string();

        info!(branch = %branch, hash = %hash, no_ff, "Branch merged");

        Ok(GitMergeOutput {
            branch: branch.to_string(),
            hash,
            summary: String::from_utf8_lossy(&output.stdout).trim().to_string(),
        })
    }

    /// Switch to an existing branch.
    pub async fn switch_branch(&self, name: &str) -> Result<String> {
        Self::validate_branch_name(name)?;

        self.run_git(&["switch", name]).await?;

        info!(branch = %name, "Switched to branch");
        Ok(format!("Switched to branch '{}'", name))
    }

    /// Where [`Self::worktree_add`] puts the worktree called `name`.
    pub fn worktree_path(&self, name: &str) -> PathBuf {
        self.workspace_root.join(WORKTREE_DIR).join(name)
    }

    /// Create a worktree for one parallel worker, on its own new branch.
    ///
    /// ADR-0012: a worker gets its own copy and hands back a branch, so two
    /// workers editing one file produce a git conflict the leader can see
    /// rather than a last-writer-wins result neither of them reported.
    ///
    /// `name` is a single path segment; the worktree lands at
    /// `<workspace>/.chatty/worktrees/<name>` and the branch is created there,
    /// starting at `start_point` — a sub-leader's branch, for its worker
    /// (BI-5) — or at this checkout's `HEAD` when that is `None`.
    pub async fn worktree_add(
        &self,
        name: &str,
        branch: &str,
        start_point: Option<&str>,
    ) -> Result<PathBuf> {
        Self::validate_worktree_name(name)?;
        Self::validate_branch_name(branch)?;
        if let Some(start) = start_point {
            Self::validate_branch_name(start)?;
        }

        self.exclude_worktree_dir_locally().await?;

        let rel = format!("{WORKTREE_DIR}/{name}");
        let path = self.worktree_path(name);
        if path.exists() {
            return Err(anyhow!(
                "Worktree '{}' already exists at {}",
                name,
                path.display()
            ));
        }

        let mut args = vec!["worktree", "add", "-b", branch, &rel];
        args.extend(start_point);
        {
            let _guard = WORKTREE_ADD_LOCK.lock().await;
            self.run_git(&args).await?;
        }

        info!(worktree = %path.display(), branch = %branch, "Worktree created");
        Ok(path)
    }

    /// Remove a worker's worktree. The branch is kept — it is the worker's
    /// output, and the leader still has to merge it.
    ///
    /// `force` is off by default on purpose. `git worktree remove` refuses a
    /// tree with modified or untracked files, and that refusal is the only
    /// guard against destroying work no commit has captured yet. Removal is a
    /// separate step *after* a successful merge, never part of a worker's exit
    /// path; see [`Self::commit_all`].
    ///
    /// Test-only until the leader-merge step that will call it exists: the
    /// `force = false` default and the refusal it relies on are exercised by
    /// the tests below, and kept so that step starts from the safe design.
    #[cfg(test)]
    pub async fn worktree_remove(&self, name: &str, force: bool) -> Result<String> {
        Self::validate_worktree_name(name)?;

        let rel = format!("{WORKTREE_DIR}/{name}");
        let mut args = vec!["worktree", "remove"];
        if force {
            args.push("--force");
        }
        args.push(&rel);
        self.run_git(&args).await?;

        info!(worktree = %name, force, "Worktree removed");
        Ok(format!("Worktree '{}' removed", name))
    }

    /// Keep the harness's own worktrees out of the user's repository.
    ///
    /// [`WORKTREE_DIR`] sits inside the workspace so every worker path stays
    /// within the `PathValidator` root (ADR-0017). The cost is borne by the
    /// user's repo: `git status` reports `?? .chatty/`, and `git add -A`
    /// stages a worktree as an *embedded git repository*, dropping a gitlink
    /// into their history. `commit_all` is itself a `git add -A`, so this is
    /// reachable from the harness and not only from the user.
    ///
    /// `.git/info/exclude` is the right lever: it is git's per-clone ignore
    /// list, so the fix never touches the `.gitignore` the user tracks and
    /// owns. Written to the *common* git dir, which linked worktrees share.
    async fn exclude_worktree_dir_locally(&self) -> Result<()> {
        self.exclude_dir_locally(
            WORKTREE_DIR,
            "chatty sub-agent worktrees (ADR-0017); local-only, not your .gitignore",
        )
        .await
    }

    /// Add `<dir>` (relative to the workspace root) to `.git/info/exclude`
    /// with `comment` above it, once: harness state that lives in the
    /// workspace but must never show in `git status` or be staged by
    /// `git add -A`. The entry is anchored at the repository root, so a
    /// workspace below it gets its own path in front (`/sub/<dir>/`); at the
    /// root it is `/<dir>/`. See [`Self::exclude_worktree_dir_locally`].
    pub async fn exclude_dir_locally(&self, dir: &str, comment: &str) -> Result<()> {
        let prefix = self.run_git(&["rev-parse", "--show-prefix"]).await?;
        let entry = format!("/{}{}/", prefix.trim(), dir.trim_end_matches('/'));

        let common = self.run_git(&["rev-parse", "--git-common-dir"]).await?;
        let common = common.trim();
        let git_dir = if std::path::Path::new(common).is_absolute() {
            PathBuf::from(common)
        } else {
            self.workspace_root.join(common)
        };

        let info_dir = git_dir.join("info");
        let exclude = info_dir.join("exclude");

        let current = tokio::fs::read_to_string(&exclude)
            .await
            .unwrap_or_default();
        if current.lines().any(|line| line.trim() == entry) {
            return Ok(());
        }

        tokio::fs::create_dir_all(&info_dir)
            .await
            .map_err(|e| anyhow!("Failed to create {}: {}", info_dir.display(), e))?;

        let mut next = current;
        if !next.is_empty() && !next.ends_with('\n') {
            next.push('\n');
        }
        next.push_str(&format!("# {comment}\n"));
        next.push_str(&entry);
        next.push('\n');

        tokio::fs::write(&exclude, next)
            .await
            .map_err(|e| anyhow!("Failed to write {}: {}", exclude.display(), e))?;

        debug!(exclude = %exclude.display(), entry = %entry, "Excluded worktree dir locally");
        Ok(())
    }

    /// Stage everything and commit it, returning `None` when the tree is clean.
    ///
    /// This is the local form of ADR-0016's turn-commit barrier: a worker's
    /// output is durable on its branch before anything else may remove the
    /// tree it lives in.
    ///
    /// `git add -A` honours `.gitignore`, so build state stays out. It does
    /// *not* separate generated artifacts from tracked source — an un-ignored
    /// PDF lands in git history, which ADR-0016 rejects. Classifying it is
    /// that ADR's open question; committing everything is the choice that
    /// cannot lose data while the question is open.
    pub async fn commit_all(&self, message: &str) -> Result<Option<GitCommitOutput>> {
        if message.trim().is_empty() {
            return Err(anyhow!("Commit message cannot be empty"));
        }

        self.run_git(&["add", "-A"]).await?;

        let staged = self.run_git(&["diff", "--cached", "--stat"]).await?;
        if staged.trim().is_empty() {
            debug!("Nothing to commit; worktree is clean");
            return Ok(None);
        }

        let output = self.run_git(&["commit", "-m", message]).await?;
        let hash = self
            .run_git(&["rev-parse", "HEAD"])
            .await?
            .trim()
            .to_string();

        info!(hash = %hash, "Worker output committed");

        Ok(Some(GitCommitOutput {
            hash,
            message: message.to_string(),
            summary: output.trim().to_string(),
        }))
    }

    /// List the repository's worktrees, including the main one.
    #[cfg(test)]
    pub async fn worktree_list(&self) -> Result<Vec<GitWorktree>> {
        let output = self.run_git(&["worktree", "list", "--porcelain"]).await?;
        Ok(Self::parse_worktree_list(&output))
    }

    /// Parse `git worktree list --porcelain` into entries.
    ///
    /// Records are separated by a blank line; `worktree <path>` opens one and
    /// `branch refs/heads/<name>` names its branch. A detached worktree has a
    /// `detached` line and no branch.
    #[cfg(test)]
    fn parse_worktree_list(output: &str) -> Vec<GitWorktree> {
        let mut out = Vec::new();
        let mut path: Option<String> = None;
        let mut branch: Option<String> = None;

        for line in output.lines() {
            if let Some(rest) = line.strip_prefix("worktree ") {
                if let Some(p) = path.take() {
                    out.push(GitWorktree {
                        path: p,
                        branch: branch.take(),
                    });
                }
                path = Some(rest.trim().to_string());
            } else if let Some(rest) = line.strip_prefix("branch ") {
                branch = Some(
                    rest.trim()
                        .strip_prefix("refs/heads/")
                        .unwrap_or(rest.trim())
                        .to_string(),
                );
            }
        }
        if let Some(p) = path {
            out.push(GitWorktree { path: p, branch });
        }
        out
    }

    /// Validate a worktree name: one path segment, no traversal.
    ///
    /// The name reaches `git worktree add` as a path relative to the workspace
    /// root, so anything that could climb out of `WORKTREE_DIR` has to be
    /// rejected here rather than caught later by `PathValidator`.
    fn validate_worktree_name(name: &str) -> Result<()> {
        if name.is_empty() {
            return Err(anyhow!("Worktree name cannot be empty"));
        }
        if name.len() > 100 {
            return Err(anyhow!("Worktree name too long (max 100 characters)"));
        }
        if name.contains('/') || name.contains('\\') {
            return Err(anyhow!("Worktree name must be a single path segment"));
        }
        if name == "." || name == ".." || name.contains("..") {
            return Err(anyhow!("Worktree name cannot contain '..'"));
        }
        if name.starts_with('-') {
            return Err(anyhow!("Worktree name cannot start with '-'"));
        }
        if !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
        {
            return Err(anyhow!(
                "Worktree name may only contain letters, digits, '-', '_' and '.'"
            ));
        }
        Ok(())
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

#[cfg(test)]
mod tests {
    /// AGE-1288: a `core.fsmonitor` or hook planted in the repository is
    /// not run by host git.
    #[cfg(unix)]
    #[tokio::test]
    async fn host_git_ignores_planted_fsmonitor_and_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(root)
                .output()
                .unwrap();
            assert!(out.status.success(), "{:?}", out);
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "t@example.test"]);
        run(&["config", "user.name", "t"]);
        let marker = root.join("escaped");
        run(&[
            "config",
            "core.fsmonitor",
            &format!("touch '{}'; false", marker.display()),
        ]);
        let hook = root.join(".git/hooks/pre-commit");
        std::fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(root.join("a.txt"), "a").unwrap();

        let git = GitService::new(root.to_str().unwrap()).await.unwrap();
        git.run_git(&["status", "--porcelain=v1"]).await.unwrap();
        git.run_git(&["add", "-A"]).await.unwrap();
        git.run_git(&["commit", "-m", "x"]).await.unwrap();
        git.run_git(&["diff", "HEAD"]).await.unwrap();

        assert!(!marker.exists(), "host git ran a planted command");
    }

    use super::*;
    use std::fs;

    /// Helper to create a temporary git repository
    // ── Worktree isolation (AGE-314 / ADR-0012) ──────────────────────────

    #[test]
    fn worktree_name_rejects_traversal_and_flags() {
        for bad in ["", "..", "../evil", "a/b", "a..b", "-rf", "wt$(x)", "."] {
            assert!(
                GitService::validate_worktree_name(bad).is_err(),
                "should reject {bad:?}"
            );
        }
        for good in ["w1", "w-1700000000-0", "worker_2", "a.b"] {
            assert!(
                GitService::validate_worktree_name(good).is_ok(),
                "should accept {good:?}"
            );
        }
    }

    #[test]
    fn parses_worktree_list_porcelain() {
        let out = "worktree /repo\nHEAD abc\nbranch refs/heads/main\n\n\
                   worktree /repo/.chatty/worktrees/w1\nHEAD def\nbranch refs/heads/sub-agent/w1\n\n\
                   worktree /repo/.chatty/worktrees/w2\nHEAD 123\ndetached\n";
        let got = GitService::parse_worktree_list(out);
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].branch.as_deref(), Some("main"));
        assert_eq!(got[1].path, "/repo/.chatty/worktrees/w1");
        assert_eq!(got[1].branch.as_deref(), Some("sub-agent/w1"));
        assert_eq!(got[2].branch, None, "a detached worktree has no branch");
    }

    /// AGE-922: an exclude entry is anchored at the repository root. At the
    /// root it is `/<dir>/` (the worktree entry, as before); for a workspace
    /// in a subdirectory it carries that path, so the directory really is
    /// ignored there.
    #[tokio::test]
    async fn exclude_dir_locally_is_anchored_at_the_workspace() {
        let (tmp, git) = create_test_repo().await;
        git.exclude_worktree_dir_locally().await.unwrap();
        git.exclude_worktree_dir_locally().await.unwrap();
        let exclude = tmp.path().join(".git/info/exclude");
        let text = fs::read_to_string(&exclude).unwrap();
        assert!(
            text.ends_with(
                "# chatty sub-agent worktrees (ADR-0017); local-only, not your .gitignore\n\
                 /.chatty/worktrees/\n"
            ),
            "{text}"
        );
        assert_eq!(text.matches("/.chatty/worktrees/").count(), 1, "once");

        let sub = tmp.path().join("sub");
        fs::create_dir_all(sub.join(".chatty/team-state")).unwrap();
        fs::write(sub.join(".chatty/team-state/t.json"), "{}").unwrap();
        let nested = GitService::new(&sub.to_string_lossy()).await.unwrap();
        nested
            .exclude_dir_locally(".chatty/team-state", "records")
            .await
            .unwrap();
        let text = fs::read_to_string(&exclude).unwrap();
        assert!(
            text.ends_with("# records\n/sub/.chatty/team-state/\n"),
            "{text}"
        );
        assert_eq!(nested.changed_path_count().await.unwrap(), 0, "ignored");
    }

    #[tokio::test]
    async fn branch_exists_sees_a_branch_from_any_worktree() {
        let (tmp, git) = create_test_repo().await;
        // A worktree on an unborn branch has no ref yet; a real repository
        // has commits, so give this one one.
        fs::write(tmp.path().join("README"), "hi").unwrap();
        git.add(&["README".to_string()]).await.unwrap();
        git.commit("init").await.unwrap();
        assert!(!git.branch_exists("sub-agent/w1").await.unwrap());

        let path = git.worktree_add("w1", "sub-agent/w1", None).await.unwrap();
        assert!(git.branch_exists("sub-agent/w1").await.unwrap());
        assert!(
            !git.branch_exists("sub-agent/w10").await.unwrap(),
            "a prefix match is not a match"
        );

        let nested = GitService::new(&path.to_string_lossy()).await.unwrap();
        assert!(
            nested.branch_exists("sub-agent/w1").await.unwrap(),
            "branches are repository-wide, so a worktree sees them too"
        );
    }

    #[tokio::test]
    async fn worktree_add_creates_an_isolated_checkout() {
        let (tmp, git) = create_test_repo().await;
        let path = git.worktree_add("w1", "sub-agent/w1", None).await.unwrap();

        assert!(path.exists(), "worktree directory should exist");
        assert!(
            path.starts_with(tmp.path()),
            "worktree stays inside the workspace root"
        );

        let listed = git.worktree_list().await.unwrap();
        assert!(
            listed
                .iter()
                .any(|w| w.branch.as_deref() == Some("sub-agent/w1")),
            "new worktree should be listed: {listed:?}"
        );
    }

    /// A worker's worktree lives inside the user's repository, so it must be
    /// invisible to the user's own git. Without the local exclude, `git status`
    /// reports `?? .chatty/` and `git add -A` stages the worktree as an
    /// embedded repository — a gitlink in their history.
    #[tokio::test]
    async fn worktree_add_leaves_the_parent_repo_status_clean() {
        let (_tmp, git) = create_test_repo().await;
        git.worktree_add("w1", "sub-agent/w1", None).await.unwrap();

        let status = git.run_git(&["status", "--porcelain"]).await.unwrap();
        assert!(
            status.trim().is_empty(),
            "worktrees must not show up in the user's status, got: {status:?}"
        );

        git.run_git(&["add", "-A"]).await.unwrap();
        let staged = git
            .run_git(&["diff", "--cached", "--name-only"])
            .await
            .unwrap();
        assert!(
            staged.trim().is_empty(),
            "`git add -A` must not stage the worktree, got: {staged:?}"
        );
    }

    /// The property the whole teardown design rests on: a worker's uncommitted
    /// work is never destroyed as a side effect of cleanup.
    #[tokio::test]
    async fn worktree_remove_refuses_to_discard_uncommitted_work() {
        let (_tmp, git) = create_test_repo().await;
        let path = git.worktree_add("w1", "sub-agent/w1", None).await.unwrap();

        tokio::fs::write(path.join("worker.txt"), "unsaved work")
            .await
            .unwrap();

        let refused = git.worktree_remove("w1", false).await;
        assert!(refused.is_err(), "must not delete a dirty worktree");
        assert!(
            path.join("worker.txt").exists(),
            "the worker's file must survive the refused removal"
        );

        git.worktree_remove("w1", true)
            .await
            .expect("force removal is the explicit opt-in");
    }

    #[tokio::test]
    async fn commit_all_captures_worker_output_then_removal_succeeds() {
        let (_tmp, git) = create_test_repo().await;
        let path = git.worktree_add("w1", "sub-agent/w1", None).await.unwrap();

        tokio::fs::write(path.join("worker.txt"), "the answer")
            .await
            .unwrap();

        let worker_git = GitService::new(path.to_str().unwrap()).await.unwrap();
        let commit = worker_git
            .commit_all("sub-agent w1: do the task")
            .await
            .unwrap()
            .expect("a dirty worktree should produce a commit");
        assert!(!commit.hash.is_empty());

        // Committed, so the non-forced removal now succeeds.
        git.worktree_remove("w1", false)
            .await
            .expect("a clean worktree removes without force");

        // And the output survives on the branch.
        let log = git
            .run_git(&["log", "--oneline", "sub-agent/w1"])
            .await
            .unwrap();
        assert!(
            log.contains("sub-agent w1"),
            "branch keeps the output: {log}"
        );
    }

    #[tokio::test]
    async fn current_branch_is_none_on_a_detached_head() {
        let (tmp, git) = create_test_repo().await;
        fs::write(tmp.path().join("README"), "hi").unwrap();
        git.add(&["README".to_string()]).await.unwrap();
        git.commit("init").await.unwrap();
        git.current_branch()
            .await
            .unwrap()
            .expect("freshly initialized repo is on a branch");

        let head = git.run_git(&["rev-parse", "HEAD"]).await.unwrap();
        git.run_git(&["checkout", "--detach", head.trim()])
            .await
            .unwrap();
        assert_eq!(
            git.current_branch().await.unwrap(),
            None,
            "a detached HEAD is on no branch to report"
        );
    }

    #[tokio::test]
    async fn commit_all_on_a_clean_tree_is_none() {
        let (_tmp, git) = create_test_repo().await;
        let path = git.worktree_add("w1", "sub-agent/w1", None).await.unwrap();
        let worker_git = GitService::new(path.to_str().unwrap()).await.unwrap();
        assert!(
            worker_git.commit_all("nothing").await.unwrap().is_none(),
            "a worker that changed nothing produces no commit"
        );
    }

    async fn create_test_repo() -> (tempfile::TempDir, GitService) {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().to_str().unwrap();

        // Initialize git repo
        tokio::process::Command::new("git")
            .args(["init"])
            .current_dir(path)
            .output()
            .await
            .unwrap();

        // Configure git user for commits
        tokio::process::Command::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(path)
            .output()
            .await
            .unwrap();
        tokio::process::Command::new("git")
            .args(["config", "user.name", "Test User"])
            .current_dir(path)
            .output()
            .await
            .unwrap();

        // Disable commit signing so tests work in environments with
        // global gpgsign enabled (e.g. CI with signing servers).
        tokio::process::Command::new("git")
            .args(["config", "commit.gpgsign", "false"])
            .current_dir(path)
            .output()
            .await
            .unwrap();

        let service = GitService::new(path).await.unwrap();
        (tmp, service)
    }

    // ── Merging a worker's branch (AGE-404) ──────────────────────────────

    /// One commit on the default branch, a worker branch one commit ahead
    /// of it, and the default branch checked out again — where a leader
    /// stands when the reviewer says APPROVE.
    async fn repo_with_worker_branch() -> (tempfile::TempDir, GitService, String) {
        let (tmp, git) = create_test_repo().await;
        fs::write(tmp.path().join("base.txt"), "base\n").unwrap();
        git.add(&["base.txt".to_string()]).await.unwrap();
        git.commit("init").await.unwrap();
        let default = git
            .run_git(&["branch", "--show-current"])
            .await
            .unwrap()
            .trim()
            .to_string();

        git.run_git(&["switch", "-c", "sub-agent/w1"])
            .await
            .unwrap();
        fs::write(tmp.path().join("work.txt"), "work\n").unwrap();
        git.add(&["work.txt".to_string()]).await.unwrap();
        git.commit("worker change").await.unwrap();
        git.switch_branch(&default).await.unwrap();
        (tmp, git, default)
    }

    #[tokio::test]
    async fn merge_fast_forwards_when_it_can() {
        let (tmp, git, _) = repo_with_worker_branch().await;
        let tip = git
            .run_git(&["rev-parse", "sub-agent/w1"])
            .await
            .unwrap()
            .trim()
            .to_string();

        let out = git.merge("sub-agent/w1", false, None).await.unwrap();

        assert_eq!(out.hash, tip, "a fast-forward moves HEAD to the branch tip");
        assert_eq!(out.branch, "sub-agent/w1");
        assert!(tmp.path().join("work.txt").exists());
    }

    #[tokio::test]
    async fn merge_no_ff_creates_a_merge_commit_with_the_given_message() {
        let (_tmp, git, _) = repo_with_worker_branch().await;

        let out = git
            .merge("sub-agent/w1", true, Some("Merge worker w1"))
            .await
            .unwrap();

        let head = git.run_git(&["rev-parse", "HEAD"]).await.unwrap();
        assert_eq!(out.hash, head.trim());
        let parents = git.run_git(&["log", "-1", "--format=%P"]).await.unwrap();
        assert_eq!(
            parents.split_whitespace().count(),
            2,
            "a --no-ff merge commit has two parents"
        );
        let subject = git.run_git(&["log", "-1", "--format=%s"]).await.unwrap();
        assert_eq!(subject.trim(), "Merge worker w1");
    }

    #[tokio::test]
    async fn merge_conflict_names_the_files_and_leaves_the_tree_conflicted() {
        let (tmp, git, default) = repo_with_worker_branch().await;
        // Both sides edit base.txt differently.
        git.run_git(&["switch", "sub-agent/w1"]).await.unwrap();
        fs::write(tmp.path().join("base.txt"), "worker\n").unwrap();
        git.add(&["base.txt".to_string()]).await.unwrap();
        git.commit("worker edits base").await.unwrap();
        git.switch_branch(&default).await.unwrap();
        fs::write(tmp.path().join("base.txt"), "leader\n").unwrap();
        git.add(&["base.txt".to_string()]).await.unwrap();
        git.commit("leader edits base").await.unwrap();

        let err = git
            .merge("sub-agent/w1", true, None)
            .await
            .unwrap_err()
            .to_string();

        assert!(
            err.contains("base.txt"),
            "names the conflicting file: {err}"
        );
        assert!(
            !err.contains("work.txt"),
            "a cleanly merged file is not a conflict: {err}"
        );
        assert!(
            git.run_git(&["rev-parse", "-q", "--verify", "MERGE_HEAD"])
                .await
                .is_ok(),
            "the merge is left in progress for the leader to report"
        );
        assert!(
            fs::read_to_string(tmp.path().join("base.txt"))
                .unwrap()
                .contains("<<<<<<<"),
            "conflict markers stay in the tree"
        );
    }

    #[tokio::test]
    async fn merge_rejects_an_invalid_branch_name() {
        let (_tmp, git, _) = repo_with_worker_branch().await;
        assert!(git.merge("-rf", false, None).await.is_err());
        assert!(git.merge("a..b", false, None).await.is_err());
    }

    #[tokio::test]
    async fn diff_range_shows_the_branch_and_not_the_working_tree() {
        let (tmp, git, default) = repo_with_worker_branch().await;
        // An unstaged edit must not leak into a range diff.
        fs::write(tmp.path().join("base.txt"), "dirty\n").unwrap();

        let diff = git
            .diff_range(&default, "sub-agent/w1", None)
            .await
            .unwrap();
        assert!(diff.contains("work.txt"), "{diff}");
        assert!(diff.contains("+work"), "{diff}");
        assert!(!diff.contains("dirty"), "{diff}");

        let restricted = git
            .diff_range(&default, "sub-agent/w1", Some("base.txt"))
            .await
            .unwrap();
        assert_eq!(restricted, "No changes found.");

        assert!(git.diff_range("-rf", "sub-agent/w1", None).await.is_err());
        assert!(git.diff_range(&default, "..", None).await.is_err());
    }

    #[tokio::test]
    async fn test_new_not_a_repo() {
        let tmp = tempfile::tempdir().unwrap();
        let result = GitService::new(tmp.path().to_str().unwrap()).await;
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("not a git repository")
        );
    }

    #[tokio::test]
    async fn test_status_empty_repo() {
        let (tmp, service) = create_test_repo().await;

        // Create a file so we have something to track
        fs::write(tmp.path().join("test.txt"), "hello").unwrap();

        let status = service.status().await.unwrap();
        assert!(!status.branch.is_empty());
        assert!(status.untracked.iter().any(|f| f.contains("test.txt")));
    }

    #[tokio::test]
    async fn test_status_staged_file() {
        let (tmp, service) = create_test_repo().await;

        fs::write(tmp.path().join("staged.txt"), "content").unwrap();
        service.run_git(&["add", "staged.txt"]).await.unwrap();

        let status = service.status().await.unwrap();
        assert!(status.staged.iter().any(|f| f.contains("staged.txt")));
    }

    #[tokio::test]
    async fn test_diff_no_changes() {
        let (_tmp, service) = create_test_repo().await;
        let diff = service.diff(false, None).await.unwrap();
        assert_eq!(diff, "No changes found.");
    }

    #[tokio::test]
    async fn test_diff_unstaged_changes() {
        let (tmp, service) = create_test_repo().await;

        // Create initial commit
        fs::write(tmp.path().join("file.txt"), "original").unwrap();
        service.run_git(&["add", "file.txt"]).await.unwrap();
        service.run_git(&["commit", "-m", "initial"]).await.unwrap();

        // Modify file without staging
        fs::write(tmp.path().join("file.txt"), "modified").unwrap();

        let diff = service.diff(false, None).await.unwrap();
        assert!(diff.contains("modified"));
    }

    #[tokio::test]
    async fn test_diff_staged_changes() {
        let (tmp, service) = create_test_repo().await;

        // Create initial commit
        fs::write(tmp.path().join("file.txt"), "original").unwrap();
        service.run_git(&["add", "file.txt"]).await.unwrap();
        service.run_git(&["commit", "-m", "initial"]).await.unwrap();

        // Stage a change
        fs::write(tmp.path().join("file.txt"), "staged change").unwrap();
        service.run_git(&["add", "file.txt"]).await.unwrap();

        let diff = service.diff(true, None).await.unwrap();
        assert!(diff.contains("staged change"));
    }

    #[tokio::test]
    async fn test_log_with_commits() {
        let (tmp, service) = create_test_repo().await;

        // Create two commits
        fs::write(tmp.path().join("a.txt"), "a").unwrap();
        service.run_git(&["add", "a.txt"]).await.unwrap();
        service.run_git(&["commit", "-m", "first"]).await.unwrap();

        fs::write(tmp.path().join("b.txt"), "b").unwrap();
        service.run_git(&["add", "b.txt"]).await.unwrap();
        service.run_git(&["commit", "-m", "second"]).await.unwrap();

        let log = service.log(10).await.unwrap();
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].message, "second");
        assert_eq!(log[1].message, "first");
    }

    #[tokio::test]
    async fn test_log_max_count() {
        let (tmp, service) = create_test_repo().await;

        for i in 0..5 {
            fs::write(tmp.path().join(format!("{}.txt", i)), format!("{}", i)).unwrap();
            service
                .run_git(&["add", &format!("{}.txt", i)])
                .await
                .unwrap();
            service
                .run_git(&["commit", "-m", &format!("commit {}", i)])
                .await
                .unwrap();
        }

        let log = service.log(3).await.unwrap();
        assert_eq!(log.len(), 3);
    }

    #[tokio::test]
    async fn test_add_single_file() {
        let (tmp, service) = create_test_repo().await;

        fs::write(tmp.path().join("new_file.txt"), "content").unwrap();

        let result = service.add(&["new_file.txt".to_string()]).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert_eq!(output.staged_files, vec!["new_file.txt"]);

        // Verify the file is actually staged
        let status = service.status().await.unwrap();
        assert!(status.staged.iter().any(|f| f.contains("new_file.txt")));
    }

    #[tokio::test]
    async fn test_add_multiple_files() {
        let (tmp, service) = create_test_repo().await;

        fs::write(tmp.path().join("a.txt"), "a").unwrap();
        fs::write(tmp.path().join("b.txt"), "b").unwrap();

        let result = service
            .add(&["a.txt".to_string(), "b.txt".to_string()])
            .await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert_eq!(output.staged_files.len(), 2);

        let status = service.status().await.unwrap();
        assert!(status.staged.iter().any(|f| f.contains("a.txt")));
        assert!(status.staged.iter().any(|f| f.contains("b.txt")));
    }

    #[tokio::test]
    async fn test_add_empty_paths() {
        let (_tmp, service) = create_test_repo().await;

        let result = service.add(&[]).await;
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("At least one path")
        );
    }

    #[tokio::test]
    async fn test_add_nonexistent_file() {
        let (_tmp, service) = create_test_repo().await;

        let result = service.add(&["does_not_exist.txt".to_string()]).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("not exist"));
    }

    #[tokio::test]
    async fn test_add_outside_workspace() {
        let (_tmp, service) = create_test_repo().await;

        let result = service.add(&["../../etc/passwd".to_string()]).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_create_branch() {
        let (tmp, service) = create_test_repo().await;

        // Need at least one commit to create branches
        fs::write(tmp.path().join("init.txt"), "init").unwrap();
        service.run_git(&["add", "init.txt"]).await.unwrap();
        service.run_git(&["commit", "-m", "initial"]).await.unwrap();

        let result = service.create_branch("feature/test").await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_switch_branch() {
        let (tmp, service) = create_test_repo().await;

        fs::write(tmp.path().join("init.txt"), "init").unwrap();
        service.run_git(&["add", "init.txt"]).await.unwrap();
        service.run_git(&["commit", "-m", "initial"]).await.unwrap();

        service.create_branch("test-branch").await.unwrap();
        let result = service.switch_branch("test-branch").await;
        assert!(result.is_ok());

        let status = service.status().await.unwrap();
        assert_eq!(status.branch, "test-branch");
    }

    #[tokio::test]
    async fn test_commit() {
        let (tmp, service) = create_test_repo().await;

        fs::write(tmp.path().join("commit_test.txt"), "content").unwrap();
        service.run_git(&["add", "commit_test.txt"]).await.unwrap();

        let result = service.commit("test commit message").await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert_eq!(output.message, "test commit message");
        assert!(!output.hash.is_empty());
    }

    #[tokio::test]
    async fn test_commit_no_staged_changes() {
        let (_tmp, service) = create_test_repo().await;

        let result = service.commit("empty commit").await;
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("No staged changes")
        );
    }

    #[tokio::test]
    async fn test_commit_empty_message() {
        let (_tmp, service) = create_test_repo().await;

        let result = service.commit("").await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("cannot be empty"));
    }

    #[tokio::test]
    async fn test_validate_branch_name_valid() {
        assert!(GitService::validate_branch_name("feature/my-branch").is_ok());
        assert!(GitService::validate_branch_name("fix-123").is_ok());
        assert!(GitService::validate_branch_name("release/v1.0").is_ok());
    }

    #[tokio::test]
    async fn test_validate_branch_name_invalid() {
        // Original forbidden characters
        assert!(GitService::validate_branch_name("").is_err());
        assert!(GitService::validate_branch_name("branch name").is_err());
        assert!(GitService::validate_branch_name("branch..name").is_err());
        assert!(GitService::validate_branch_name("-branch").is_err());
        assert!(GitService::validate_branch_name("branch.lock").is_err());
        assert!(GitService::validate_branch_name("branch.").is_err());
        assert!(GitService::validate_branch_name("branch~1").is_err());
        assert!(GitService::validate_branch_name("branch^2").is_err());

        // Glob characters
        assert!(GitService::validate_branch_name("branch*").is_err());
        assert!(GitService::validate_branch_name("branch?name").is_err());
        assert!(GitService::validate_branch_name("branch[0]").is_err());

        // Consecutive slashes
        assert!(GitService::validate_branch_name("feat//branch").is_err());

        // Leading/trailing slash
        assert!(GitService::validate_branch_name("/branch").is_err());
        assert!(GitService::validate_branch_name("branch/").is_err());

        // Dot-prefixed path component
        assert!(GitService::validate_branch_name("feat/.hidden").is_err());
        assert!(GitService::validate_branch_name(".branch").is_err());
    }
}
