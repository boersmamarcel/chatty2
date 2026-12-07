//! ADR-0012's worker isolation on the desktop: a `git worktree` per worker.
//!
//! The broker's local runner spawns each worker behind an A2A endpoint
//! (AGE-301) and, for a team that sets `"isolate": true` in its
//! `team.json` (AGE-822), gives it a tree of its own, so two workers on one
//! conversation cannot overwrite each other's edits (AGE-314). Every other
//! worker works in its caller's tree — the conversation's workspace — and
//! never reaches this module.
//!
//! # What a worker gets
//!
//! Its own checkout at `<workspace>/.chatty/worktrees/<name>` on its own
//! `sub-agent/<name>` branch. Two workers editing one file then produce a git
//! conflict the leader can see, rather than a last-writer-wins result neither
//! of them reported.
//!
//! The participant name is unique per root process's broker, but branches
//! and worktree paths live in one repository shared by every root process
//! on it, and a leftover tree from an earlier run keeps its branch
//! (AGE-402). So the name is taken as a wish: when `sub-agent/<name>` or the
//! directory already exists, the tree is `<name>-2`, `<name>-3`, … instead.
//! The evidence envelope the leader receives names the branch actually
//! created.
//!
//! # Nested trees (BI-5)
//!
//! A sub-leader's worker gets its tree under the sub-leader's own tree, on
//! a branch that starts at the sub-leader's branch, and its evidence diffs
//! against that branch: the grandchild's envelope shows the grandchild's
//! commits and nothing its sub-leader did. The root broker passes both in
//! from the spawn context; a worker spawned for the root starts at the
//! workspace's `HEAD` and is measured against the branch the workspace was
//! on (the default branch on a detached HEAD).
//!
//! The sub-leader's branch handed in this way can be stale: its own tree
//! may have collided with a leftover directory or branch from an earlier,
//! uncleaned run and been renamed to `name-N` (AGE-402). A grandchild told
//! to start from the un-renamed, nominal name would be handed a branch that
//! was never created. [`create`] guards against this itself (AGE-820): a
//! base that does not exist falls back to whatever branch the sub-leader's
//! tree is actually on, read off `git` rather than trusted from a cached or
//! reconstructed name.
//!
//! # What the leader is told
//!
//! Not the worker's word for it. When the task ends the runner commits the
//! tree and reads back the branch, the commit count, `git diff --stat`
//! against its base branch and — when the team declares one — the exit
//! code and last lines of a verification command run in the tree. That is
//! an [`Evidence`], rendered as a fenced `evidence` block and carried as a
//! structured field beside it (ADR-0011 C12, AGE-406). A branch with no
//! commits produces none at all: a read-only reviewer must not be handed
//! something to merge.
//!
//! # A resumed handle's tree (RC-3)
//!
//! A handle keeps its conversation across tasks, and each of its tasks runs
//! in a fresh worker. [`attach`] gives that worker the tree the handle's
//! first worker made — the same directory, the same branch, every earlier
//! commit — rather than a new one, which [`create`] never does. Its evidence
//! is per task: measured from the commit the tree was at when the task
//! started, so it shows this task's commits and none of the earlier ones.
//!
//! # What it does not get
//!
//! Automatic cleanup. The worktree is left on disk with the worker's output
//! committed to its branch; removing it is a separate step after a merge.
//! That is deliberate — `git worktree remove` refusing a dirty tree is the
//! only guard against destroying work no commit has captured.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::services::git_service::GitService;

/// A worker's isolated checkout.
#[derive(Clone, Debug)]
pub struct WorkerTree {
    /// Worktree directory name under `WORKTREE_DIR`.
    pub name: String,
    /// The branch created for it, where its output is committed.
    pub branch: String,
    /// Absolute path — the worker's `cwd` and the root its tools are
    /// confined to.
    pub path: PathBuf,
    /// The branch it started from and is measured against: its
    /// sub-leader's (BI-5), else the branch the workspace was on (AGE-529).
    /// `None` (detached HEAD) measures against the default branch.
    pub base: Option<String>,
}

/// Monotonic suffix so two workers started in the same millisecond cannot
/// collide on a directory name.
static WORKER_SEQ: AtomicU64 = AtomicU64::new(0);

/// A directory name no other worker will take.
pub fn next_worker_name(prefix: &str) -> String {
    let seq = WORKER_SEQ.fetch_add(1, Ordering::Relaxed);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("{prefix}{stamp}-{seq}")
}

/// How many `<name>-N` suffixes are tried before giving up. Far more than
/// any repository will accumulate; the bound only keeps a broken repository
/// from looping.
const MAX_NAME_ATTEMPTS: u32 = 1000;

/// Create a worktree for the worker called `name` under `workspace_root`.
///
/// `Ok(None)` means no isolation was available and the caller should fall
/// back to the shared tree: without a git repository there is no branch to
/// hand back and no conflict to surface, so parallel workers collide exactly
/// as they did before. AGE-314 carries the open question of whether a
/// non-git workspace should instead refuse to fan out.
///
/// In a git repository the tree is either created or the delegation fails:
/// a worker that silently ran in the shared tree would report a branch that
/// does not exist (AGE-402). A repository with no commits yet — a fresh
/// `git init` — fails at once, saying so: its branch is unborn, so there is
/// nothing to branch a tree from, and each nested worker would otherwise
/// fail on its sub-leader's empty branch instead (AGE-822). The tree's
/// name is `name` unless the repository already has that branch or
/// directory — another broker's worker, or a
/// tree left from an earlier run — in which case it is the first free
/// `name-N`. Its branch starts at `base` — the sub-leader's branch, for a
/// sub-leader's worker (BI-5) — or at the workspace's `HEAD`.
pub async fn create(
    workspace_root: &str,
    name: &str,
    base: Option<&str>,
) -> Result<Option<WorkerTree>> {
    let git = match GitService::new(workspace_root).await {
        Ok(git) => git,
        Err(e) => {
            warn!(
                workspace = %workspace_root,
                error = %e,
                "No worktree isolation: the workspace is not a git repository, \
                 so parallel workers share one tree"
            );
            return Ok(None);
        }
    };
    if !git.has_commits().await {
        bail!(
            "the workspace {workspace_root} is a git repository with no commits yet, so \
             there is no branch to give '{name}' a worktree on"
        );
    }

    let tree = add_worktree(&git, name, base)
        .await
        .with_context(|| format!("cannot isolate worker '{name}' in a worktree"))?;
    info!(worktree = %tree.path.display(), branch = %tree.branch, "Worker isolated in a worktree");
    Ok(Some(tree))
}

async fn add_worktree(git: &GitService, name: &str, base: Option<&str>) -> Result<WorkerTree> {
    let tree_name = free_worktree_name(git, name).await?;
    let branch = format!("sub-agent/{tree_name}");
    let base = resolve_base(git, base).await?;
    let path = git
        .worktree_add(&tree_name, &branch, base.as_deref())
        .await?;
    // AGE-529: no explicit base means the tree starts at the workspace's HEAD,
    // so measure it against that branch (None on a detached HEAD).
    let base = match base {
        Some(base) => Some(base),
        None => git.current_branch().await.ok().flatten(),
    };
    Ok(WorkerTree {
        name: tree_name,
        branch,
        path,
        base,
    })
}

/// What a nested worker's tree actually starts from (AGE-820).
///
/// `wanted` is the sub-leader's branch as the caller believes it to be —
/// ordinarily correct, but stale when the sub-leader's own tree collided
/// with a leftover directory or branch from an earlier, uncleaned run and
/// was renamed to `name-N` (AGE-402): `wanted` then names a branch nobody
/// ever created, and handing it straight to `git worktree add` is the
/// `fatal: invalid reference` a caller cannot recover from.
///
/// Rather than trust a name reconstructed or cached upstream, a `wanted`
/// that does not exist falls back to reading `git` directly: `workspace_root`
/// (the `GitService` this runs on) *is* the sub-leader's own tree for a
/// nested call, so whatever branch is actually checked out there is the
/// sub-leader's real one, renamed or not. `None` (no sub-leader, or one
/// with no tree of its own) passes through unchanged — the worker starts at
/// `HEAD`, exactly as a root-spawned worker does.
///
/// Only when even that cannot answer — the tree is on no branch at all —
/// does this fail, with a message naming the branch that was asked for;
/// silently starting somewhere else would hide a genuinely broken base
/// rather than report it.
async fn resolve_base(git: &GitService, wanted: Option<&str>) -> Result<Option<String>> {
    let Some(wanted) = wanted else {
        return Ok(None);
    };
    if git.branch_exists(wanted).await? {
        return Ok(Some(wanted.to_string()));
    }
    match git.current_branch().await? {
        Some(actual) => {
            warn!(
                wanted,
                actual = %actual,
                "The sub-leader's recorded branch no longer exists; starting its \
                 worker from its tree's actual branch instead"
            );
            Ok(Some(actual))
        }
        None => bail!(
            "worker tree base '{wanted}' does not exist, and its tree is not on any \
             branch to fall back to"
        ),
    }
}

/// `name`, or the first `name-N` (from 2) whose branch and directory are
/// both free in this repository.
async fn free_worktree_name(git: &GitService, name: &str) -> Result<String> {
    for attempt in 1..=MAX_NAME_ATTEMPTS {
        let candidate = if attempt == 1 {
            name.to_string()
        } else {
            format!("{name}-{attempt}")
        };
        let branch = format!("sub-agent/{candidate}");
        if git.worktree_path(&candidate).exists() {
            continue;
        }
        if git.branch_exists(&branch).await? {
            continue;
        }
        if attempt > 1 {
            info!(
                worker = %name,
                worktree = %candidate,
                "Worker name is taken in this repository; using a free one"
            );
        }
        return Ok(candidate);
    }
    bail!("no free worktree name for worker '{name}' after {MAX_NAME_ATTEMPTS} attempts")
}

/// Commit whatever the worker left behind onto its branch.
///
/// The worker's turn is not over until its output is durable. This runs
/// whether the worker succeeded or failed: a failed worker's partial edits
/// are still the only copy that exists. Failures are logged, never fatal —
/// the worktree stays on disk either way, so nothing is destroyed by one.
pub async fn commit(tree: &WorkerTree, task: &str) {
    let git = match GitService::new(&tree.path.to_string_lossy()).await {
        Ok(git) => git,
        Err(e) => {
            warn!(worktree = %tree.name, error = %e, "Cannot open the worker's worktree to commit it");
            return;
        }
    };

    let summary: String = task.chars().take(72).collect();
    let message = format!("sub-agent {}: {}", tree.name, summary);

    match git.commit_all(&message).await {
        Ok(Some(commit)) => {
            info!(branch = %tree.branch, hash = %commit.hash, "Worker output committed")
        }
        Ok(None) => info!(branch = %tree.branch, "Worker made no changes"),
        Err(e) => warn!(branch = %tree.branch, error = %e, "Failed to commit worker output"),
    }
}

/// The tree `name` that an earlier worker of a resumed handle made under
/// `workspace_root`, on `branch` (RC-3).
///
/// Nothing is created: the tree must still be at
/// `<workspace_root>/.chatty/worktrees/<name>`, on `branch`, or this fails
/// rather than hand the worker some other tree. The returned tree's `base`
/// is the commit it is at now, so its evidence is this task's commits and
/// nothing an earlier task left.
pub async fn attach(workspace_root: &str, name: &str, branch: &str) -> Result<WorkerTree> {
    let git = GitService::new(workspace_root)
        .await
        .with_context(|| format!("cannot attach to worktree '{name}'"))?;
    let path = git.worktree_path(name);
    if !path.is_dir() {
        bail!(
            "the worktree '{name}' is gone from {}; it cannot be resumed",
            path.display()
        );
    }
    let tree = GitService::new(&path.to_string_lossy())
        .await
        .with_context(|| format!("cannot open worktree '{name}'"))?;
    let actual = tree.current_branch().await?;
    if actual.as_deref() != Some(branch) {
        bail!(
            "the worktree '{name}' is on {}, not on its handle's branch {branch}",
            actual.as_deref().unwrap_or("a detached HEAD")
        );
    }
    let task_base = tree.head_commit().await?;
    info!(worktree = %path.display(), %branch, %task_base, "Worker attached to a handle's worktree");
    Ok(WorkerTree {
        name: name.to_string(),
        branch: branch.to_string(),
        path,
        base: Some(task_base),
    })
}

/// How many commits `base` — the caller's branch, else the branch the
/// workspace is on, else its default branch — carries that `branch` does
/// not: how far a resumed handle's tree has fallen behind (RC-3). `None`
/// when there is no base to measure against.
async fn behind_by(workspace_root: &str, branch: &str, base: Option<&str>) -> Option<u64> {
    let git = GitService::new(workspace_root).await.ok()?;
    let base = match base {
        Some(base) => base.to_string(),
        None => match git.current_branch().await.ok().flatten() {
            Some(current) => current,
            None => git.default_branch().await?,
        },
    };
    match git.commits_ahead(branch, &base).await {
        Ok(behind) => Some(behind as u64),
        Err(e) => {
            warn!(%branch, %base, error = %e, "Cannot count how far a handle's tree is behind");
            None
        }
    }
}

/// [`behind_by`] for a handle's tree at `tree_path`
/// (`<workspace>/.chatty/worktrees/<name>`) on `branch`, measured against
/// the branch its workspace is on: how far the leader has moved on since
/// the tree was made (RO-4). `None` when the path is not such a tree or
/// there is nothing to measure against.
pub async fn behind_by_of_tree(tree_path: &std::path::Path, branch: &str) -> Option<u64> {
    let workspace = tree_path.ancestors().nth(3)?;
    behind_by(&workspace.to_string_lossy(), branch, None).await
}

/// What runs when the worker's process exits, given whether its task
/// succeeded.
///
/// Mirrors the shape `chatty-protocol-gateway`'s `WorkerWorkspace::on_exit`
/// needs. This crate does not depend on that one — its optional `worker`
/// feature depends back on `chatty-core`, so the edge stays acyclic — which
/// is why [`create_with_commit_hook`] returns this instead of a
/// `WorkerWorkspace` directly; the caller (chatty-gpui's `broker_runner`,
/// chatty-tui's `--broker` wiring) wraps it in a couple of lines.
pub type ExitHook = Box<dyn FnOnce(bool) + Send>;

/// Commits the worker's output and reports what it left behind, once.
///
/// Awaited by the runner at the task's terminal status, which is the only
/// moment where the tree is final *and* something is still listening: the
/// commit has to have happened or the count and the diff stat are stale,
/// and the answer has to be collected before the terminal event or the
/// caller has already stopped reading.
pub type EvidenceHook =
    Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = Option<Evidence>> + Send>> + Send>;

/// How long the team's verification command gets before its process group
/// is killed.
///
/// Five minutes: long enough for a real unit-test suite, short enough that a
/// hung command does not hold the delegation open until the caller's own
/// HTTP timeout. The wait happens between the worker's last update and the
/// terminal event, so the caller sees nothing but the broker's 15 s SSE
/// keep-alives while it runs; the assertion below keeps it inside
/// [`DELEGATION_READ_TIMEOUT`](super::a2a_client::DELEGATION_READ_TIMEOUT)
/// anyway, so that a slow suite can never be the thing that looks like a
/// dead socket.
pub const VERIFICATION_TIMEOUT: Duration = Duration::from_secs(300);

const _: () = assert!(
    VERIFICATION_TIMEOUT.as_secs() < super::a2a_client::DELEGATION_READ_TIMEOUT.as_secs(),
    "a verification command must finish inside the delegation's silence \
     budget, or a slow suite fails the delegation as a dead socket"
);

/// How many lines of the verification command's output the envelope keeps.
const VERIFICATION_TAIL_LINES: usize = 20;

/// What the runner — not the worker — can say about a finished delegation
/// (ADR-0011 C12, AGE-406).
///
/// Leaders and reviewers trusted narrative over state: a report saying "all
/// 4 tests passing" over a branch with one inserted line, an APPROVE over a
/// test run with two failures. These are the facts that were in the tree
/// when the worker exited, collected by the process that owns the tree.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Evidence {
    /// The branch the worker's output was committed to.
    pub branch: String,
    /// What it is measured against: its sub-leader's branch (BI-5), else
    /// `main` or `master`.
    pub base: String,
    /// How many commits the branch carries that the base does not. Never
    /// zero — an envelope with no commits is not produced at all.
    pub commits: usize,
    /// `git diff --stat <base>..<branch>`, verbatim.
    pub diff_stat: String,
    /// The team's verification command, when one is declared and the
    /// worker's profile has a shell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<Verification>,
}

/// The team's verification command as the runner ran it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Verification {
    /// The command, as declared in `module_settings.team.verification`.
    pub command: String,
    /// Its exit code; `None` when it was killed by a signal or by
    /// [`VERIFICATION_TIMEOUT`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Whether it timed out rather than finishing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub timed_out: bool,
    /// The last [`VERIFICATION_TAIL_LINES`] lines of its combined output.
    pub output: String,
}

impl Evidence {
    /// The fenced block appended to the worker's answer.
    ///
    /// Fenced and titled `evidence` so a leader can tell it from the
    /// worker's own report at a glance: the block is the runner's, the
    /// prose above it is the worker's.
    pub fn block(&self) -> String {
        let mut text = format!(
            "\n\n```evidence\nbranch: {}\nbase: {}\ncommits: {}\ndiff --stat {}..{}:\n{}\n",
            self.branch, self.base, self.commits, self.base, self.branch, self.diff_stat
        );
        if let Some(check) = &self.verification {
            let outcome = if check.timed_out {
                "timed out".to_string()
            } else {
                match check.exit_code {
                    Some(code) => format!("exit code {code}"),
                    None => "killed by a signal".to_string(),
                }
            };
            text.push_str(&format!(
                "verification: {} — {outcome}\n{}\n",
                check.command, check.output
            ));
        }
        text.push_str("```");
        text
    }

    /// The same facts as JSON, for the A2A task result's structured field —
    /// so a trace, or Harbor's ATIF, reads them without parsing prose.
    pub fn json(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }
}

/// [`create`] plus the two hooks a broker's git-worktree `WorkspaceFactory`
/// needs: the evidence envelope the runner awaits when the task ends
/// (AGE-406), and the commit-on-exit fallback for a task that never got
/// there (AGE-376).
///
/// `base` is the branch the tree starts from and is measured against — the
/// sub-leader's, for its worker (BI-5). `verification` is the team's
/// command, already filtered by the caller for a worker whose profile has
/// no shell.
///
/// Both hooks commit, and only the first one to run does: the envelope has
/// to be collected *after* the commit or its commit count and diff stat are
/// stale, but a caller that hangs up mid-task never asks for an envelope and
/// its worker's partial edits still have to be durable.
pub async fn create_with_commit_hook(
    workspace_root: &str,
    worker: &str,
    base: Option<&str>,
    verification: Option<String>,
) -> Result<Option<IsolatedWorker>> {
    let Some(tree) = create(workspace_root, worker, base).await? else {
        return Ok(None);
    };
    // Where this task starts: what a handle records for its next task (RC-3).
    let task_base = match GitService::new(&tree.path.to_string_lossy()).await {
        Ok(git) => git.head_commit().await.ok(),
        Err(_) => None,
    };
    Ok(Some(with_commit_hook(tree, verification, task_base, None)))
}

/// [`attach`] plus the hooks of [`create_with_commit_hook`] (RC-3): a resumed
/// handle's worker works in `name`'s tree on `branch`, its evidence is this
/// task's commits only, and `behind_by` says how far the branch is behind
/// `base` (the caller's branch, as for a new tree).
pub async fn attach_with_commit_hook(
    workspace_root: &str,
    name: &str,
    branch: &str,
    base: Option<&str>,
    verification: Option<String>,
) -> Result<IsolatedWorker> {
    let tree = attach(workspace_root, name, branch).await?;
    let behind = behind_by(workspace_root, branch, base).await;
    let task_base = tree.base.clone();
    Ok(with_commit_hook(tree, verification, task_base, behind))
}

/// The tree a broker's worktree factory gives one worker: `attach`'s, a
/// resumed handle's tree (RC-3), else a new one under `workspace_root` named
/// for `worker` ([`create_with_commit_hook`]).
pub async fn prepare(
    workspace_root: &str,
    worker: &str,
    base: Option<&str>,
    verification: Option<String>,
    attach: Option<&chatty_fabric::WorkerTreeRef>,
) -> Result<Option<IsolatedWorker>> {
    let Some(tree) = attach else {
        return create_with_commit_hook(workspace_root, worker, base, verification).await;
    };
    let name = tree
        .path
        .file_name()
        .and_then(|name| name.to_str())
        .with_context(|| format!("a handle's worktree {} has no name", tree.path.display()))?;
    let attached =
        attach_with_commit_hook(workspace_root, name, &tree.branch, base, verification).await?;
    // Only the handle's own tree: a same-named one under another root is not.
    if attached.cwd != tree.path {
        bail!(
            "the handle's worktree {} is not under {workspace_root}",
            tree.path.display()
        );
    }
    Ok(Some(attached))
}

/// A tree, as an [`IsolatedWorker`] with its two commit hooks.
fn with_commit_hook(
    tree: WorkerTree,
    verification: Option<String>,
    task_base: Option<String>,
    behind_by: Option<u64>,
) -> IsolatedWorker {
    let cwd = tree.path.clone();
    let branch = tree.branch.clone();
    let tree = Arc::new(tree);
    let committed = Arc::new(AtomicBool::new(false));

    let evidence: EvidenceHook = {
        let tree = tree.clone();
        let committed = committed.clone();
        Box::new(move || {
            Box::pin(async move {
                commit_once(&tree, &committed).await;
                collect(&tree, verification.as_deref()).await
            })
        })
    };
    let on_exit: ExitHook = Box::new(move |_succeeded| {
        // `on_exit` runs from the runner's `Drop`, which cannot await;
        // committing is a `git` subprocess, so it is spawned. The tree is
        // the worker's alone, so nothing races this.
        tokio::spawn(async move {
            // Committed whether the worker succeeded or not: a failed
            // worker's partial edits are still the only copy that exists.
            commit_once(&tree, &committed).await;
        });
    });
    IsolatedWorker {
        cwd,
        branch,
        evidence,
        on_exit,
        task_base,
        behind_by,
    }
}

/// A worker's tree as [`create_with_commit_hook`] made it, or
/// [`attach_with_commit_hook`] found it.
pub struct IsolatedWorker {
    /// The worker's `cwd`.
    pub cwd: PathBuf,
    /// The branch its output is committed to: what its own workers start
    /// from (BI-5).
    pub branch: String,
    pub evidence: EvidenceHook,
    pub on_exit: ExitHook,
    /// The commit the tree was at when the worker got it (RC-3).
    pub task_base: Option<String>,
    /// How far an attached tree's branch is behind its base (RC-3); `None`
    /// for a new tree.
    pub behind_by: Option<u64>,
}

/// [`commit`], unless something already did.
async fn commit_once(tree: &WorkerTree, committed: &AtomicBool) {
    if committed.swap(true, Ordering::SeqCst) {
        return;
    }
    commit(tree, "delegated task").await;
}

/// What the worker's tree says once its output is committed.
///
/// `None` when there is nothing to report: no default branch to measure
/// against, or — the case the issue is about — a branch with no commits on
/// it. A read-only reviewer must not be handed a branch to merge.
pub async fn collect(tree: &WorkerTree, verification: Option<&str>) -> Option<Evidence> {
    let path = tree.path.to_string_lossy().to_string();
    let git = match GitService::new(&path).await {
        Ok(git) => git,
        Err(e) => {
            warn!(worktree = %tree.name, error = %e, "Cannot open the worker's worktree to collect its evidence");
            return None;
        }
    };

    let base = match tree.base.clone() {
        Some(base) => base,
        None => git.default_branch().await?,
    };
    let commits = git.commits_ahead(&base, &tree.branch).await.unwrap_or(0);
    if commits == 0 {
        info!(branch = %tree.branch, "Worker left no commits; no evidence envelope");
        return None;
    }
    let diff_stat = git
        .diff_stat(&base, &tree.branch)
        .await
        .unwrap_or_else(|e| format!("(diff --stat failed: {e})"));

    let verification = match verification {
        Some(command) => run_verification(&tree.path, command, VERIFICATION_TIMEOUT).await,
        None => None,
    };

    Some(Evidence {
        branch: tree.branch.clone(),
        base,
        commits,
        diff_stat,
        verification,
    })
}

/// Run the team's verification command in the worker's tree.
///
/// A plain subprocess rather than the agent's sandboxed shell tool: this is
/// the *runner's* check on a worker's claim, so running it through anything
/// the worker could influence would defeat the point.
///
/// `timeout` is [`VERIFICATION_TIMEOUT`] in production; a parameter only so
/// the timeout path is testable in under five minutes.
async fn run_verification(
    cwd: &std::path::Path,
    command: &str,
    timeout: Duration,
) -> Option<Verification> {
    let mut cmd = shell_command(command);
    cmd.current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    // A verification command is a test suite, so the `sh` the runner starts
    // is never the process that does the work. `kill_on_drop` reaches only
    // that shell, which would leave the suite itself running in the
    // worker's tree long after the delegation reported a timeout — so the
    // command gets a process group of its own and the timeout kills the
    // whole group.
    #[cfg(unix)]
    cmd.process_group(0);

    let started = tokio::time::Instant::now();
    let child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            return Some(Verification {
                command: command.to_string(),
                exit_code: None,
                timed_out: false,
                output: format!("the command could not be run: {e}"),
            });
        }
    };
    // Read before the child is consumed by `wait_with_output`, which is
    // what has to be killed if the wait is abandoned.
    let group = child.id().map(|id| id as i32);

    let finished = tokio::time::timeout(timeout, child.wait_with_output()).await;
    let (exit_code, timed_out, output) = match finished {
        Ok(Ok(out)) => {
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            (out.status.code(), false, text)
        }
        Ok(Err(e)) => (None, false, format!("the command could not be run: {e}")),
        Err(_) => {
            kill_process_group(group);
            (None, true, String::new())
        }
    };
    info!(
        command,
        ?exit_code,
        timed_out,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "Ran the team's verification command in a worker's worktree"
    );

    Some(Verification {
        command: command.to_string(),
        exit_code,
        timed_out,
        output: tail_lines(&output, VERIFICATION_TAIL_LINES),
    })
}

/// SIGKILL every process the verification command started.
///
/// The group leader is the `sh` the runner spawned, and by the time this
/// runs the timeout has already dropped it — but the kernel keeps a pid
/// reserved for as long as it names a process group with live members, so
/// the number cannot have been recycled underneath us. `ESRCH` is the
/// ordinary case of a command that had already finished forking: nothing
/// is left to kill.
#[cfg(unix)]
fn kill_process_group(group: Option<i32>) {
    use nix::errno::Errno;
    use nix::sys::signal::{Signal, killpg};
    use nix::unistd::Pid;

    let Some(group) = group else { return };
    match killpg(Pid::from_raw(group), Signal::SIGKILL) {
        Ok(()) => info!(
            group,
            "Killed the verification command's process group on timeout"
        ),
        Err(Errno::ESRCH) => {}
        Err(e) => {
            warn!(group, error = %e, "Could not kill the verification command's process group")
        }
    }
}

/// Windows has no process groups to signal; the command is left to
/// `kill_on_drop`, as it was before AGE-406.
#[cfg(not(unix))]
fn kill_process_group(_group: Option<i32>) {}

/// The platform shell, so a declared command is written the way the team
/// would type it rather than as an argv.
fn shell_command(command: &str) -> tokio::process::Command {
    #[cfg(windows)]
    {
        let mut cmd = chatty_guard::process::async_command("cmd");
        cmd.arg("/C").arg(command);
        cmd
    }
    #[cfg(not(windows))]
    {
        let mut cmd = chatty_guard::process::async_command("sh");
        cmd.arg("-c").arg(command);
        cmd
    }
}

/// The last `n` non-empty-trailing lines of `text`.
fn tail_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.trim_end().lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_names_are_unique_within_a_process() {
        let a = next_worker_name("w");
        let b = next_worker_name("w");
        assert_ne!(a, b, "two workers must not share a directory");
        assert!(a.starts_with('w') && b.starts_with('w'));
    }

    #[tokio::test]
    async fn a_non_git_workspace_falls_back_rather_than_failing() {
        let dir = tempfile::tempdir().unwrap();
        let result = create(&dir.path().to_string_lossy(), "w1", None).await;
        assert!(
            matches!(result, Ok(None)),
            "no repository means no isolation, not a failed delegation"
        );
    }

    async fn git(args: &[&str], dir: &std::path::Path) {
        let out = tokio::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .await
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A repository with one commit, so worktrees can be added. `-b main`
    /// so the default branch does not depend on the machine's
    /// `init.defaultBranch`.
    async fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(&["init", "-q", "-b", "main"], dir.path()).await;
        git(&["config", "user.email", "t@example.com"], dir.path()).await;
        git(&["config", "user.name", "T"], dir.path()).await;
        std::fs::write(dir.path().join("README"), "hi").unwrap();
        git(&["add", "."], dir.path()).await;
        git(&["commit", "-q", "-m", "init"], dir.path()).await;
        dir
    }

    /// AGE-822: a fresh `git init` with nothing committed has an unborn
    /// branch. Isolating a worker there fails before anything is spawned,
    /// saying why, instead of handing a nested worker a base that is no
    /// commit (`fatal: invalid reference: sub-agent/data-lead-4`).
    #[tokio::test]
    async fn a_repository_without_commits_refuses_isolation_up_front() {
        let dir = tempfile::tempdir().unwrap();
        git(&["init", "-q", "-b", "main"], dir.path()).await;
        let root = dir.path().to_string_lossy().to_string();

        let error = create(&root, "data-lead-0", None)
            .await
            .expect_err("no commit, no worktree");
        assert!(
            format!("{error:#}").contains("git repository with no commits yet"),
            "{error:#}"
        );
        assert!(
            !dir.path().join(".chatty/worktrees").exists(),
            "nothing was created"
        );
    }

    /// AGE-402: two root processes on one repository both name their first
    /// worker `local-coder-0`. Both get a tree and a branch of their own.
    #[tokio::test]
    async fn the_same_worker_name_twice_gets_two_branches() {
        let dir = repo().await;
        let root = dir.path().to_string_lossy().to_string();

        let first = create(&root, "local-coder-0", None).await.unwrap().unwrap();
        let second = create(&root, "local-coder-0", None).await.unwrap().unwrap();

        assert_eq!(first.branch, "sub-agent/local-coder-0");
        assert_eq!(second.branch, "sub-agent/local-coder-0-2");
        assert_ne!(first.path, second.path);
        assert!(first.path.is_dir() && second.path.is_dir());
    }

    /// BI-5: a sub-leader's worker gets its tree under the sub-leader's, on
    /// a branch that starts at the sub-leader's tip, and its evidence diffs
    /// against the sub-leader's branch — so it shows the worker's commit
    /// and not the one the sub-leader made before delegating.
    #[tokio::test]
    async fn a_nested_tree_starts_at_its_sub_leaders_branch_and_diffs_against_it() {
        let dir = repo().await;
        let root = dir.path().to_string_lossy().to_string();

        let lead = create(&root, "local-lead-0", None).await.unwrap().unwrap();
        std::fs::write(lead.path.join("lead.txt"), "lead\n").unwrap();
        git(&["add", "lead.txt"], &lead.path).await;
        git(&["commit", "-q", "-m", "lead"], &lead.path).await;

        let nested_root = lead.path.to_string_lossy().to_string();
        let nested = create(&nested_root, "local-coder-0", Some(&lead.branch))
            .await
            .unwrap()
            .unwrap();
        assert!(nested.path.starts_with(&lead.path));
        assert!(
            nested.path.join("lead.txt").exists(),
            "the tree starts at the sub-leader's tip"
        );
        std::fs::write(nested.path.join("coder.txt"), "coder\n").unwrap();
        commit(&nested, "coder").await;

        let evidence = collect(&nested, None).await.expect("one commit");
        assert_eq!(evidence.base, lead.branch);
        assert_eq!(evidence.commits, 1);
        assert!(evidence.diff_stat.contains("coder.txt"), "{evidence:?}");
        assert!(!evidence.diff_stat.contains("lead.txt"), "{evidence:?}");
    }

    /// AGE-820: a sub-leader that never got a tree of its own — the
    /// `coordinator` profile case, which writes nothing and so never asked
    /// for one — still lets its own workers start somewhere sane: directly
    /// under the workspace's own worktree directory, at `HEAD`, measured
    /// against the workspace's branch (`main` here), exactly like a worker
    /// spawned for the root. Nothing here reconstructs a branch name from the sub-leader's
    /// own name to send it to instead.
    #[tokio::test]
    async fn nested_worker_of_a_treeless_sub_leader_starts_at_head() {
        let dir = repo().await;
        let root = dir.path().to_string_lossy().to_string();

        // A treeless sub-leader passes its own context along unchanged: the
        // workspace root it was given, and no base branch, just as a
        // worker spawned for the root gets.
        let nested = create(&root, "local-coder-0", None).await.unwrap().unwrap();

        assert!(
            nested.path.starts_with(dir.path()),
            "with no sub-leader tree to nest under, the worker's tree sits directly \
             under the workspace's own worktree directory"
        );
        assert_eq!(nested.base.as_deref(), Some("main"));

        commit_a_change(&nested, "added.rs", "fn main() {}\n").await;
        let evidence = collect(&nested, None).await.expect("a commit was made");
        assert_eq!(
            evidence.base, "main",
            "a treeless sub-leader's worker is measured against the workspace's branch"
        );
    }

    /// AGE-529: a worker with no base is measured against the branch the
    /// workspace is on, not the default branch, so a lead's own commits on a
    /// feature branch are not credited to the worker.
    #[tokio::test]
    async fn a_worker_on_a_feature_branch_is_measured_against_that_branch() {
        let dir = repo().await;
        let root = dir.path().to_string_lossy().to_string();
        git(&["checkout", "-q", "-b", "feat/x"], dir.path()).await;
        std::fs::write(dir.path().join("lead.txt"), "lead\n").unwrap();
        git(&["add", "lead.txt"], dir.path()).await;
        git(&["commit", "-q", "-m", "lead"], dir.path()).await;

        let reviewer = create(&root, "local-reviewer-0", None)
            .await
            .unwrap()
            .unwrap();
        commit(&reviewer, "delegated task").await;
        assert!(collect(&reviewer, None).await.is_none(), "no changes");

        let coder = create(&root, "local-coder-0", None).await.unwrap().unwrap();
        commit_a_change(&coder, "coder.txt", "coder\n").await;
        let evidence = collect(&coder, None).await.expect("one commit");
        assert_eq!(evidence.base, "feat/x");
        assert_eq!(evidence.commits, 1);
        assert!(evidence.diff_stat.contains("coder.txt"), "{evidence:?}");
        assert!(!evidence.diff_stat.contains("lead.txt"), "{evidence:?}");
    }

    /// AGE-820: a sub-leader's tree collided with a leftover
    /// `.chatty/worktrees` directory from an earlier, uncleaned run of the
    /// same tutorial and was renamed to `local-lead-0-2`; the nominal,
    /// un-renamed branch `sub-agent/local-lead-0` was consequently never
    /// created. A grandchild told to start from that nominal name — the
    /// bug's "invalid reference" — is instead put on the sub-leader's
    /// *actual* branch.
    #[tokio::test]
    async fn nested_worker_base_follows_a_renamed_sub_leader_tree() {
        let dir = repo().await;
        let root = dir.path().to_string_lossy().to_string();

        // The leftover: no worktree metadata, just the path, which is
        // enough to make `local-lead-0` taken.
        std::fs::create_dir_all(dir.path().join(".chatty/worktrees/local-lead-0")).unwrap();

        let lead = create(&root, "local-lead-0", None).await.unwrap().unwrap();
        assert_eq!(
            lead.branch, "sub-agent/local-lead-0-2",
            "the leftover directory took the nominal name"
        );
        std::fs::write(lead.path.join("lead.txt"), "lead\n").unwrap();
        git(&["add", "lead.txt"], &lead.path).await;
        git(&["commit", "-q", "-m", "lead"], &lead.path).await;

        // The nominal, un-renamed branch genuinely does not exist — exactly
        // what a caller that rebuilds it from the sub-leader's name would
        // hand `create`.
        let nominal = "sub-agent/local-lead-0";
        let nested_root = lead.path.to_string_lossy().to_string();
        let nested = create(&nested_root, "local-coder-0", Some(nominal))
            .await
            .unwrap()
            .unwrap();

        assert_eq!(
            nested.base.as_deref(),
            Some(lead.branch.as_str()),
            "the nested worker's base follows the sub-leader's actual branch, not \
             the nominal name it was wrongly given"
        );
        assert!(
            nested.path.join("lead.txt").exists(),
            "its tree starts at the sub-leader's real tip"
        );
    }

    /// AGE-820: when the base a caller asked for is gone *and* the tree it
    /// would otherwise fall back to is on no branch at all, `create` fails
    /// with a message naming the missing base, rather than silently
    /// starting the worker somewhere arbitrary.
    #[tokio::test]
    async fn a_base_with_nothing_to_fall_back_to_fails_clearly() {
        let dir = repo().await;
        let root = dir.path().to_string_lossy().to_string();
        let head = {
            let out = tokio::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(dir.path())
                .output()
                .await
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["checkout", "--detach", &head], dir.path()).await;

        let err = create(&root, "local-coder-0", Some("sub-agent/gone"))
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("sub-agent/gone"), "{err:#}");
    }

    /// A tree left behind by an earlier run — same name, its branch still
    /// there — no longer sends the new worker into the shared tree.
    #[tokio::test]
    async fn a_leftover_tree_from_an_earlier_run_is_skipped() {
        let dir = repo().await;
        let root = dir.path().to_string_lossy().to_string();

        let earlier = create(&root, "local-coder-0", None).await.unwrap().unwrap();
        // The directory is gone but the branch remains, as after a manual
        // `rm -rf` of `.chatty/worktrees`.
        git(
            &[
                "worktree",
                "remove",
                "--force",
                &earlier.path.to_string_lossy(),
            ],
            dir.path(),
        )
        .await;
        let again = create(&root, "local-coder-0", None).await.unwrap().unwrap();
        assert_eq!(again.branch, "sub-agent/local-coder-0-2");
    }

    /// In a repository, a worktree that cannot be made fails the delegation
    /// rather than quietly running the worker in the shared tree.
    #[tokio::test]
    async fn a_failed_worktree_is_an_error_not_a_shared_tree() {
        let dir = repo().await;
        let root = dir.path().to_string_lossy().to_string();

        let err = create(&root, "../escape", None).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("cannot isolate worker '../escape'"),
            "{err:#}"
        );
    }

    // -----------------------------------------------------------------
    // The evidence envelope (ADR-0011 C12, AGE-406)
    // -----------------------------------------------------------------

    /// Write `file` into `tree` and commit it, standing in for a worker
    /// whose output was committed on the way out.
    async fn commit_a_change(tree: &WorkerTree, file: &str, body: &str) {
        std::fs::write(tree.path.join(file), body).unwrap();
        commit(tree, "delegated task").await;
    }

    /// Do item 1: branch, diff stat, commit count and the verification
    /// command's exit code and tail, all read off the tree by the runner.
    #[tokio::test]
    async fn a_worker_that_committed_gets_an_envelope_with_its_diff_and_verification() {
        let dir = repo().await;
        let tree = create(&dir.path().to_string_lossy(), "local-coder-0", None)
            .await
            .unwrap()
            .unwrap();
        commit_a_change(&tree, "added.rs", "fn main() {}\n").await;

        let evidence = collect(&tree, Some("echo checked; exit 3"))
            .await
            .expect("a branch with a commit on it has evidence");

        assert_eq!(evidence.branch, "sub-agent/local-coder-0");
        assert_eq!(evidence.base, "main");
        assert_eq!(evidence.commits, 1);
        assert!(evidence.diff_stat.contains("added.rs"), "{evidence:?}");
        let check = evidence.verification.as_ref().expect("it was declared");
        assert_eq!(check.exit_code, Some(3));
        assert!(!check.timed_out);
        assert_eq!(check.output, "checked");

        let block = evidence.block();
        assert!(
            block.starts_with("\n\n```evidence\n") && block.ends_with("```"),
            "{block}"
        );
        assert!(block.contains("branch: sub-agent/local-coder-0"), "{block}");
        assert!(block.contains("added.rs"), "{block}");
        assert!(block.contains("exit code 3"), "{block}");
        assert_eq!(evidence.json()["commits"], 1);
    }

    /// Do item 2: a reviewer that committed nothing gets no envelope, so it
    /// is never handed a branch to merge.
    #[tokio::test]
    async fn a_worker_that_committed_nothing_gets_no_envelope() {
        let dir = repo().await;
        let tree = create(&dir.path().to_string_lossy(), "local-reviewer-0", None)
            .await
            .unwrap()
            .unwrap();
        commit(&tree, "delegated task").await;

        assert!(
            collect(&tree, Some("exit 0")).await.is_none(),
            "an empty branch is not evidence of anything"
        );
    }

    /// `master` is as much a default branch as `main` is.
    #[tokio::test]
    async fn the_default_branch_may_be_master() {
        let dir = tempfile::tempdir().unwrap();
        git(&["init", "-q", "-b", "master"], dir.path()).await;
        git(&["config", "user.email", "t@example.com"], dir.path()).await;
        git(&["config", "user.name", "T"], dir.path()).await;
        std::fs::write(dir.path().join("README"), "hi").unwrap();
        git(&["add", "."], dir.path()).await;
        git(&["commit", "-q", "-m", "init"], dir.path()).await;

        let tree = create(&dir.path().to_string_lossy(), "local-coder-0", None)
            .await
            .unwrap()
            .unwrap();
        commit_a_change(&tree, "added.rs", "fn main() {}\n").await;

        let evidence = collect(&tree, None).await.expect("there is a commit");
        assert_eq!(evidence.base, "master");
        assert!(evidence.verification.is_none(), "none was declared");
        assert!(!evidence.block().contains("verification:"));
    }

    /// RC-3: a resumed handle's worker gets the tree its first worker made,
    /// on the same branch, with the earlier commits in it; its evidence is
    /// this task's commits only; and it is told how far the branch fell
    /// behind the base meanwhile.
    #[tokio::test]
    async fn attach_reuses_the_tree_measures_from_the_task_base_and_counts_behind() {
        let dir = repo().await;
        let root = dir.path().to_string_lossy().to_string();
        let first = create_with_commit_hook(&root, "coder-0", None, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.behind_by, None, "a new tree is behind nothing");
        std::fs::write(first.cwd.join("one.rs"), "// one\n").unwrap();
        let evidence = (first.evidence)().await.unwrap();
        assert_eq!((evidence.commits, evidence.base.as_str()), (1, "main"));

        // The base moves on while the handle is idle.
        std::fs::write(dir.path().join("main.rs"), "// main\n").unwrap();
        git(&["add", "."], dir.path()).await;
        git(&["commit", "-q", "-m", "main moves"], dir.path()).await;

        let second = attach_with_commit_hook(&root, "coder-0", "sub-agent/coder-0", None, None)
            .await
            .unwrap();
        assert_eq!(second.cwd, first.cwd, "the same directory");
        assert_eq!(second.branch, "sub-agent/coder-0", "the same branch");
        assert!(
            second.cwd.join("one.rs").is_file(),
            "the first task's work is there"
        );
        assert_eq!(second.behind_by, Some(1), "main gained one commit since");
        let task_base = second.task_base.clone().expect("recorded at attach");
        std::fs::write(second.cwd.join("two.rs"), "// two\n").unwrap();
        let evidence = (second.evidence)().await.unwrap();
        assert_eq!(evidence.commits, 1, "this task's commit only: {evidence:?}");
        assert_eq!(evidence.base, task_base);
        assert!(
            evidence.diff_stat.contains("two.rs") && !evidence.diff_stat.contains("one.rs"),
            "{evidence:?}"
        );
    }

    #[tokio::test]
    async fn attach_never_makes_a_tree_or_takes_another_branch() {
        let dir = repo().await;
        let root = dir.path().to_string_lossy().to_string();
        let missing = attach(&root, "gone-0", "sub-agent/gone-0")
            .await
            .unwrap_err();
        assert!(missing.to_string().contains("is gone"), "{missing}");
        assert!(!dir.path().join(".chatty/worktrees/gone-0").exists());

        create(&root, "coder-0", None).await.unwrap().unwrap();
        let wrong = attach(&root, "coder-0", "sub-agent/other")
            .await
            .unwrap_err();
        assert!(
            wrong.to_string().contains("not on its handle's branch"),
            "{wrong}"
        );
    }

    /// The commit has to have happened before the envelope is read, or the
    /// count and the diff stat describe the tree as it was one edit ago.
    #[tokio::test]
    async fn the_hook_commits_before_it_collects_and_the_exit_hook_does_not_commit_twice() {
        let dir = repo().await;
        let root = dir.path().to_string_lossy().to_string();
        let IsolatedWorker {
            cwd,
            evidence,
            on_exit,
            ..
        } = create_with_commit_hook(&root, "local-coder-0", None, None)
            .await
            .unwrap()
            .unwrap();
        // Uncommitted, exactly as a worker leaves its tree.
        std::fs::write(cwd.join("added.rs"), "fn main() {}\n").unwrap();

        let evidence = evidence().await.expect("the hook commits, then measures");
        assert_eq!(evidence.commits, 1);
        assert!(evidence.diff_stat.contains("added.rs"), "{evidence:?}");

        std::fs::write(cwd.join("later.rs"), "// after the envelope\n").unwrap();
        on_exit(true);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let after = collect(
            &WorkerTree {
                name: "local-coder-0".into(),
                branch: "sub-agent/local-coder-0".into(),
                path: cwd,
                base: None,
            },
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            after.commits, 1,
            "the envelope already committed, so the exit hook has nothing left to do"
        );
    }

    /// A command that never returns is killed and reported as timed out,
    /// rather than holding the delegation open — and the kill reaches what
    /// the command *started*, not only the `sh` the runner spawned.
    ///
    /// The probe is a backgrounded child that outlives its shell: with only
    /// `kill_on_drop` it survives the timeout and leaves `survivor` behind,
    /// and a `sleep` with a duration nothing else on this machine uses is
    /// still in the process table. Both are checked, because the file says
    /// the child *ran on* and `pgrep` says it is *still running*.
    #[tokio::test]
    async fn a_hanging_verification_command_times_out_and_takes_its_children_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let survivor = dir.path().join("survivor");
        let marker = format!("864.{}", std::process::id() % 1000);
        let script = format!("(sleep 0.4; : > survivor) & sleep {marker} & wait");

        let outcome = run_verification(dir.path(), &script, Duration::from_millis(150))
            .await
            .expect("a declared command always reports something");

        assert!(outcome.timed_out);
        assert_eq!(outcome.exit_code, None);

        tokio::time::sleep(Duration::from_millis(900)).await;
        assert!(
            !survivor.exists(),
            "the timeout killed only the shell; the command's own children ran on"
        );
        if let Ok(found) = std::process::Command::new("pgrep")
            .arg("-f")
            .arg(format!("sleep {marker}"))
            .output()
        {
            assert!(
                !found.status.success(),
                "a `sleep {marker}` from the verification command survived its timeout: {}",
                String::from_utf8_lossy(&found.stdout)
            );
        }
        assert!(
            Evidence {
                branch: "sub-agent/w1".into(),
                base: "main".into(),
                commits: 1,
                diff_stat: String::new(),
                verification: Some(outcome),
            }
            .block()
            .contains("timed out")
        );
    }

    #[test]
    fn only_the_last_lines_of_a_long_verification_run_are_kept() {
        let long: String = (1..=50).map(|i| format!("line {i}\n")).collect();
        let tail = tail_lines(&long, VERIFICATION_TAIL_LINES);
        assert_eq!(tail.lines().count(), VERIFICATION_TAIL_LINES);
        assert!(tail.starts_with("line 31"), "{tail}");
        assert!(tail.ends_with("line 50"), "{tail}");
    }
}
