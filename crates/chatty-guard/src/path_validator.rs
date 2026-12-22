use anyhow::{Result, anyhow};
use std::path::{Component, Path, PathBuf};
use tokio::fs;

/// Maximum file size allowed for read operations (10MB)
const MAX_FILE_SIZE: u64 = 10 * 1024 * 1024;

/// When this process first built a [`PathValidator`]: the start of the
/// session whose temp-dir scratch files `validate_readable` lets through.
static SESSION_START: std::sync::LazyLock<std::time::SystemTime> =
    std::sync::LazyLock::new(std::time::SystemTime::now);

/// Slack for file-system timestamp granularity: a file written right as the
/// session started can carry an mtime a little before the clock read.
const MTIME_SLACK: std::time::Duration = std::time::Duration::from_secs(2);

/// Validates and restricts file system paths to a workspace root directory.
///
/// All paths are canonicalized to resolve symlinks and `..` sequences,
/// then checked to ensure they remain within the workspace boundary.
pub struct PathValidator {
    workspace_root: PathBuf,
}

/// Whether a temp-dir file is this session's scratch output: owned by this
/// user and modified since the session started.
fn is_this_sessions(metadata: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.uid() != nix::unistd::geteuid().as_raw() {
            return false;
        }
    }
    let since = SESSION_START
        .checked_sub(MTIME_SLACK)
        .unwrap_or(*SESSION_START);
    metadata.modified().is_ok_and(|modified| modified >= since)
}

impl PathValidator {
    /// Create a new PathValidator with the given workspace root.
    /// The workspace root is canonicalized at creation time.
    pub async fn new(workspace_root: &str) -> Result<Self> {
        std::sync::LazyLock::force(&SESSION_START);
        let root = PathBuf::from(workspace_root);
        let canonical_root = fs::canonicalize(&root).await.map_err(|e| {
            anyhow!(
                "Failed to canonicalize workspace root '{}': {}",
                workspace_root,
                e
            )
        })?;

        Ok(Self {
            workspace_root: canonical_root,
        })
    }

    /// Validate that a path is within the workspace root.
    /// Returns the canonicalized absolute path on success.
    pub async fn validate(&self, path: &str) -> Result<PathBuf> {
        if path.is_empty() {
            return Err(anyhow!("Path cannot be empty"));
        }

        let requested = if Path::new(path).is_absolute() {
            PathBuf::from(path)
        } else {
            self.workspace_root.join(path)
        };

        // Canonicalize to resolve symlinks, `.`, `..`, etc.
        let canonical = fs::canonicalize(&requested).await.map_err(|e| {
            anyhow!(
                "Failed to resolve path '{}': {}. The file or directory may not exist.",
                path,
                e
            )
        })?;

        // Check that the canonical path starts with the workspace root
        if !canonical.starts_with(&self.workspace_root) {
            return Err(anyhow!(
                "Access denied: path '{}' is outside the workspace root",
                path
            ));
        }

        Ok(canonical)
    }

    /// [`validate`](Self::validate) for a read-only text read, which may
    /// also reach scratch files in the system temp directory (`/tmp`): the
    /// model writes them there from the shell (`python ... > /tmp/out.txt`)
    /// and then could not read them back. Read-only: writes, listings and
    /// deletes still go through `validate`, and a symlink out of the temp
    /// dir is resolved and refused like any other outside path.
    ///
    /// Only this session's scratch output: a regular file owned by this
    /// user and modified since the session started. On a desktop, `/tmp`
    /// also holds other programs' files (and read_file, unlike the
    /// sandboxed shell, needs no approval and sees the host `/tmp`), so an
    /// older file there, or another user's, stays out of reach.
    pub async fn validate_readable(&self, path: &str) -> Result<PathBuf> {
        let error = match self.validate(path).await {
            Ok(canonical) => return Ok(canonical),
            Err(error) => error,
        };
        if !Path::new(path).is_absolute() {
            return Err(error);
        }
        let Ok(canonical) = fs::canonicalize(path).await else {
            return Err(error);
        };
        match fs::canonicalize(std::env::temp_dir()).await {
            Ok(temp) if temp.parent().is_some() && canonical.starts_with(&temp) => {}
            _ => return Err(error),
        }
        let Ok(metadata) = fs::metadata(&canonical).await else {
            return Err(error);
        };
        if !metadata.is_file() || !is_this_sessions(&metadata) {
            return Err(anyhow!(
                "Access denied: '{}' is in the temp directory but is not a file this session \
                 wrote; only scratch files written since the session started can be read there",
                path
            ));
        }
        Ok(canonical)
    }

    /// Validate a path for a file that may not yet exist (write operations).
    /// Ensures the parent directory exists and is within the workspace root.
    /// Returns the resolved absolute path.
    pub async fn validate_new_path(&self, path: &str) -> Result<PathBuf> {
        if path.is_empty() {
            return Err(anyhow!("Path cannot be empty"));
        }

        let requested = if Path::new(path).is_absolute() {
            PathBuf::from(path)
        } else {
            self.workspace_root.join(path)
        };

        // The parent directory must exist
        let parent = requested
            .parent()
            .ok_or_else(|| anyhow!("Invalid path: no parent directory for '{}'", path))?;

        if !fs::try_exists(parent).await.unwrap_or(false) {
            return Err(anyhow!(
                "Parent directory does not exist for '{}'. Use create_directory first.",
                path
            ));
        }

        // Canonicalize the parent to check workspace boundary
        let canonical_parent = fs::canonicalize(parent)
            .await
            .map_err(|e| anyhow!("Failed to resolve parent path for '{}': {}", path, e))?;

        if !canonical_parent.starts_with(&self.workspace_root) {
            return Err(anyhow!(
                "Access denied: path '{}' is outside the workspace root",
                path
            ));
        }

        // Return parent + filename (canonical parent with the original filename)
        let filename = requested
            .file_name()
            .ok_or_else(|| anyhow!("Invalid path: no filename in '{}'", path))?;

        Ok(canonical_parent.join(filename))
    }

    /// Validate a path for creating directories (ancestors may not exist).
    /// Ensures the resolved path would be within the workspace root.
    ///
    /// The first ancestor that exists is canonicalized and must be inside the
    /// workspace. The parts below it do not exist yet, so a `..` there cannot
    /// be resolved before the folders are made: such a path is refused. A `.`
    /// part is dropped. The result is the canonical ancestor joined with those
    /// parts, so what was checked is what gets created.
    pub async fn validate_mkdir_path(&self, path: &str) -> Result<PathBuf> {
        if path.is_empty() {
            return Err(anyhow!("Path cannot be empty"));
        }

        let requested = if Path::new(path).is_absolute() {
            PathBuf::from(path)
        } else {
            self.workspace_root.join(path)
        };

        // Walk up to find an existing ancestor and canonicalize it
        let mut check = requested.as_path();
        let base = loop {
            if fs::try_exists(check).await.unwrap_or(false) {
                let canonical = fs::canonicalize(check)
                    .await
                    .map_err(|e| anyhow!("Failed to resolve path '{}': {}", check.display(), e))?;
                if !canonical.starts_with(&self.workspace_root) {
                    return Err(anyhow!(
                        "Access denied: path '{}' is outside the workspace root",
                        path
                    ));
                }
                break canonical;
            }
            check = match check.parent() {
                Some(p) => p,
                None => {
                    return Err(anyhow!(
                        "Access denied: path '{}' is outside the workspace root",
                        path
                    ));
                }
            };
        };

        let rest = requested
            .strip_prefix(check)
            .map_err(|_| anyhow!("Invalid path: '{}'", path))?;
        let mut resolved = base;
        for part in rest.components() {
            match part {
                Component::CurDir => {}
                Component::Normal(name) => resolved.push(name),
                _ => {
                    return Err(anyhow!(
                        "Access denied: path '{}' may leave the workspace root; \
                         use a path without `..`",
                        path
                    ));
                }
            }
        }

        Ok(resolved)
    }

    /// Validate a path that may not exist yet (for glob patterns).
    /// Returns the resolved path without canonicalization.
    pub async fn validate_parent(&self, path: &str) -> Result<PathBuf> {
        if path.is_empty() {
            return Err(anyhow!("Path cannot be empty"));
        }

        let requested = if Path::new(path).is_absolute() {
            PathBuf::from(path)
        } else {
            self.workspace_root.join(path)
        };

        // For glob patterns, validate the parent directory exists and is within workspace
        if let Some(parent) = requested.parent()
            && fs::try_exists(parent).await.unwrap_or(false)
        {
            let canonical_parent = fs::canonicalize(parent)
                .await
                .map_err(|e| anyhow!("Failed to resolve parent path: {}", e))?;
            if !canonical_parent.starts_with(&self.workspace_root) {
                return Err(anyhow!(
                    "Access denied: path '{}' is outside the workspace root",
                    path
                ));
            }
        }

        Ok(requested)
    }

    /// Check that a file is within the size limit.
    pub async fn validate_file_size(&self, path: &Path) -> Result<u64> {
        let metadata = fs::metadata(path).await.map_err(|e| {
            anyhow!(
                "Failed to read file metadata for '{}': {}",
                path.display(),
                e
            )
        })?;

        let size = metadata.len();
        if size > MAX_FILE_SIZE {
            return Err(anyhow!(
                "File '{}' is too large ({} bytes, max {} bytes / 10MB)",
                path.display(),
                size,
                MAX_FILE_SIZE
            ));
        }

        Ok(size)
    }

    /// Get the workspace root path.
    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Scratch files the model wrote to /tmp can be read back, but only
    /// read: `validate` (writes, listings) still refuses them, and a
    /// symlink from /tmp to outside it is refused.
    #[tokio::test]
    async fn test_validate_readable_allows_the_temp_dir_read_only() {
        let workspace = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let validator = PathValidator::new(workspace.path().to_str().unwrap())
            .await
            .unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let note = scratch.path().join("out.txt");
        fs::write(&note, "42").unwrap();

        let note_path = note.to_str().unwrap();
        assert!(validator.validate_readable(note_path).await.is_ok());
        assert!(validator.validate(note_path).await.is_err());

        let outside = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
        assert!(validator.validate_readable(outside).await.is_err());

        // A temp file from before the session (another program's) is refused.
        let old = scratch.path().join("old.txt");
        fs::write(&old, "secret").unwrap();
        fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(86_400))
            .unwrap();
        let refused = validator
            .validate_readable(old.to_str().unwrap())
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("not a file this session"),
            "{refused}"
        );

        // A directory in the temp dir is not readable as a file.
        assert!(
            validator
                .validate_readable(scratch.path().to_str().unwrap())
                .await
                .is_err()
        );

        #[cfg(unix)]
        {
            let link = scratch.path().join("escape");
            std::os::unix::fs::symlink(outside, &link).unwrap();
            assert!(
                validator
                    .validate_readable(link.to_str().unwrap())
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn test_validate_relative_path() {
        let tmp = tempfile::tempdir().unwrap();
        let test_file = tmp.path().join("test.txt");
        fs::write(&test_file, "hello").unwrap();

        let validator = PathValidator::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let result = validator.validate("test.txt").await;
        assert!(result.is_ok());
        assert_eq!(
            result.unwrap(),
            tokio::fs::canonicalize(&test_file).await.unwrap()
        );
    }

    #[tokio::test]
    async fn test_validate_absolute_path_inside_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let test_file = tmp.path().join("test.txt");
        fs::write(&test_file, "hello").unwrap();

        let validator = PathValidator::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let result = validator.validate(test_file.to_str().unwrap()).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_validate_rejects_traversal() {
        let tmp = tempfile::tempdir().unwrap();
        let validator = PathValidator::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();

        // Create a file outside the workspace to traverse to
        let result = validator.validate("../../../etc/passwd").await;
        // This should either fail validation (outside workspace) or fail to resolve
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_validate_rejects_empty_path() {
        let tmp = tempfile::tempdir().unwrap();
        let validator = PathValidator::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let result = validator.validate("").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_validate_nonexistent_file() {
        let tmp = tempfile::tempdir().unwrap();
        let validator = PathValidator::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let result = validator.validate("nonexistent.txt").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_validate_file_size() {
        let tmp = tempfile::tempdir().unwrap();
        let test_file = tmp.path().join("small.txt");
        fs::write(&test_file, "hello").unwrap();

        let validator = PathValidator::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let result = validator.validate_file_size(&test_file).await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), 5);
    }

    #[tokio::test]
    async fn test_subdirectory_access() {
        let tmp = tempfile::tempdir().unwrap();
        let sub_dir = tmp.path().join("subdir");
        fs::create_dir(&sub_dir).unwrap();
        let test_file = sub_dir.join("test.txt");
        fs::write(&test_file, "hello").unwrap();

        let validator = PathValidator::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let result = validator.validate("subdir/test.txt").await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_mkdir_path_refuses_dotdot_below_missing_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        fs::create_dir(&ws).unwrap();
        let validator = PathValidator::new(ws.to_str().unwrap()).await.unwrap();

        let err = validator
            .validate_mkdir_path("new/../../outside")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("without `..`"), "{err}");
        let abs = format!("{}/new/../../outside", ws.display());
        assert!(validator.validate_mkdir_path(&abs).await.is_err());
        assert!(!tmp.path().join("outside").exists());
        assert!(!ws.join("new").exists());
    }

    #[tokio::test]
    async fn test_mkdir_path_keeps_working_cases() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        fs::create_dir_all(ws.join("existing")).unwrap();
        let validator = PathValidator::new(ws.to_str().unwrap()).await.unwrap();
        let root = fs::canonicalize(&ws).unwrap();

        assert_eq!(
            validator.validate_mkdir_path("a/b/c").await.unwrap(),
            root.join("a/b/c")
        );
        assert_eq!(
            validator.validate_mkdir_path("./a/b").await.unwrap(),
            root.join("a/b")
        );
        assert_eq!(
            validator
                .validate_mkdir_path("existing/../a")
                .await
                .unwrap(),
            root.join("a")
        );
        assert_eq!(
            validator.validate_mkdir_path("existing").await.unwrap(),
            root.join("existing")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_mkdir_path_below_outside_symlink_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let out = tmp.path().join("out");
        fs::create_dir(&ws).unwrap();
        fs::create_dir(&out).unwrap();
        std::os::unix::fs::symlink(&out, ws.join("link")).unwrap();
        let validator = PathValidator::new(ws.to_str().unwrap()).await.unwrap();
        assert!(validator.validate_mkdir_path("link/x/y").await.is_err());
    }
}
