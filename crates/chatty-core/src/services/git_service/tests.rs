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

// ── AGE-3518: deleted files, conflicts, odd names, detached HEAD ─────

async fn commit_file(tmp: &tempfile::TempDir, git: &GitService, name: &str) {
    let path = tmp.path().join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "x\n").unwrap();
    git.add(&[name.to_string()]).await.unwrap();
    git.commit(&format!("add {name}")).await.unwrap();
}

#[tokio::test]
async fn add_stages_a_deleted_file() {
    let (tmp, git) = create_test_repo().await;
    commit_file(&tmp, &git, "gone.txt").await;
    commit_file(&tmp, &git, "keep.txt").await;
    fs::remove_file(tmp.path().join("gone.txt")).unwrap();
    git.add(&["gone.txt".to_string()]).await.unwrap();
    git.commit("remove gone").await.unwrap();
    let files = git.run_git(&["ls-files"]).await.unwrap();
    assert_eq!(files.trim(), "keep.txt");
}

#[tokio::test]
async fn add_stages_a_deleted_file_in_a_deleted_folder() {
    let (tmp, git) = create_test_repo().await;
    commit_file(&tmp, &git, "d/e/gone.txt").await;
    fs::remove_dir_all(tmp.path().join("d")).unwrap();
    git.add(&["d/e/gone.txt".to_string()]).await.unwrap();
    git.commit("remove folder").await.unwrap();
    assert!(git.run_git(&["ls-files"]).await.unwrap().trim().is_empty());
}

#[tokio::test]
async fn add_still_rejects_unknown_and_outside_paths() {
    let (tmp, git) = create_test_repo().await;
    assert!(git.add(&["never.txt".to_string()]).await.is_err());
    assert!(git.add(&["../outside.txt".to_string()]).await.is_err());

    // Tracked in the repo, deleted, and reached through `..`.
    commit_file(&tmp, &git, "sub/f.txt").await;
    fs::remove_file(tmp.path().join("sub/f.txt")).unwrap();
    assert!(git.add(&["sub/../sub/f.txt".to_string()]).await.is_err());
    assert!(git.add(&["../outside.txt".to_string()]).await.is_err());
}

#[tokio::test]
async fn add_stages_a_deleted_file_by_absolute_path() {
    let (tmp, git) = create_test_repo().await;
    commit_file(&tmp, &git, "gone.txt").await;
    commit_file(&tmp, &git, "keep.txt").await;
    fs::remove_file(tmp.path().join("gone.txt")).unwrap();
    let abs = git.workspace_root.join("gone.txt");
    git.add(&[abs.to_string_lossy().into_owned()])
        .await
        .unwrap();
    git.commit("remove gone").await.unwrap();
    let files = git.run_git(&["ls-files"]).await.unwrap();
    assert_eq!(files.trim(), "keep.txt");
}

#[tokio::test]
async fn add_rejects_a_deleted_name_outside_the_workspace() {
    // A workspace in a subfolder of a larger repository: a deleted file of
    // the repository outside the workspace is not ours to stage.
    let (tmp, outer) = create_test_repo().await;
    commit_file(&tmp, &outer, "outside.txt").await;
    fs::create_dir(tmp.path().join("ws")).unwrap();
    let ws = GitService::new(tmp.path().join("ws").to_str().unwrap())
        .await
        .unwrap();
    fs::remove_file(tmp.path().join("outside.txt")).unwrap();
    assert!(ws.add(&["../outside.txt".to_string()]).await.is_err());
}

#[tokio::test]
async fn add_takes_names_literally() {
    let (tmp, git) = create_test_repo().await;
    commit_file(&tmp, &git, "a.txt").await;
    fs::write(tmp.path().join("*"), "star").unwrap();
    git.add(&["*".to_string()]).await.unwrap();
    let staged = git
        .run_git(&["diff", "--cached", "--name-only"])
        .await
        .unwrap();
    assert_eq!(staged.trim(), "*");
}

#[tokio::test]
async fn status_lists_conflicts_as_modified_only() {
    let (tmp, git, default) = repo_with_worker_branch().await;
    git.run_git(&["switch", "sub-agent/w1"]).await.unwrap();
    fs::write(tmp.path().join("base.txt"), "worker\n").unwrap();
    git.add(&["base.txt".to_string()]).await.unwrap();
    git.commit("worker").await.unwrap();
    git.switch_branch(&default).await.unwrap();
    fs::write(tmp.path().join("base.txt"), "leader\n").unwrap();
    git.add(&["base.txt".to_string()]).await.unwrap();
    git.commit("leader").await.unwrap();
    let _ = git.merge("sub-agent/w1", true, None).await;

    let st = git.status().await.unwrap();
    assert!(st.modified.contains(&"UU base.txt".to_string()), "{st:?}");
    assert!(!st.staged.iter().any(|s| s.contains("base.txt")), "{st:?}");
}

#[test]
fn parse_porcelain_z_handles_conflicts_types_and_renames() {
    let raw = "UU a\0AA b\0DU c\0T  d\0 T e\0R  new.txt\0old.txt\0?? f g\0";
    let (staged, modified, untracked) = parse_porcelain_z(raw);
    assert_eq!(modified, ["UU a", "AA b", "DU c", "T e"]);
    assert_eq!(staged, ["T d", "R old.txt -> new.txt"]);
    assert_eq!(untracked, ["f g"]);
}

#[tokio::test]
async fn status_and_add_use_plain_names() {
    let (tmp, git) = create_test_repo().await;
    fs::write(tmp.path().join("café.txt"), "1").unwrap();
    fs::write(tmp.path().join("a \"b\".txt"), "2").unwrap();
    let st = git.status().await.unwrap();
    assert!(st.untracked.contains(&"café.txt".to_string()), "{st:?}");
    assert!(st.untracked.contains(&"a \"b\".txt".to_string()), "{st:?}");
    git.add(&["café.txt".to_string(), "a \"b\".txt".to_string()])
        .await
        .unwrap();
    let st = git.status().await.unwrap();
    assert!(st.untracked.is_empty());
    assert_eq!(st.staged.len(), 2);
}

#[tokio::test]
async fn status_shows_a_staged_rename() {
    let (tmp, git) = create_test_repo().await;
    commit_file(&tmp, &git, "old.txt").await;
    git.run_git(&["mv", "old.txt", "new.txt"]).await.unwrap();
    let st = git.status().await.unwrap();
    assert_eq!(st.staged, ["R old.txt -> new.txt"], "{st:?}");
}

#[tokio::test]
async fn status_branch_on_detached_head() {
    let (tmp, git) = create_test_repo().await;
    commit_file(&tmp, &git, "a.txt").await;
    assert_ne!(git.status().await.unwrap().branch, "HEAD (detached)");
    git.run_git(&["checkout", "--detach"]).await.unwrap();
    assert_eq!(git.status().await.unwrap().branch, "HEAD (detached)");
}
