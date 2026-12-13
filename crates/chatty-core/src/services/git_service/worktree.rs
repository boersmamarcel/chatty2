use super::*;

impl GitService {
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
    pub(super) async fn exclude_worktree_dir_locally(&self) -> Result<()> {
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
    pub(super) fn parse_worktree_list(output: &str) -> Vec<GitWorktree> {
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
    pub(super) fn validate_worktree_name(name: &str) -> Result<()> {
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
}
