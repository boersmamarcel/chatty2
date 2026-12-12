use super::*;

impl GitService {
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
    pub(super) async fn validate_diff_path(&self, path: Option<&str>) -> Result<Option<String>> {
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
}
