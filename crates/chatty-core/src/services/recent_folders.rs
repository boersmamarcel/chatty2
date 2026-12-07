//! The folders the desktop composer's Project chip offers (AGE-2359): the
//! ones a chat was recently pointed at, newest first, each with the git
//! branch it is on. Kept in `<data dir>/chatty/recent-folders.json`.

use std::path::{Path, PathBuf};
use std::process::Stdio;

/// How many folders are remembered.
pub const MAX_RECENT: usize = 8;

fn file(data_dir: &Path) -> PathBuf {
    data_dir.join("chatty").join("recent-folders.json")
}

/// A folder as the chip shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderInfo {
    pub path: PathBuf,
    /// The folder's own name, or the whole path when it has none.
    pub name: String,
    /// The branch checked out (also before its first commit); `None` for a
    /// folder that is not a git checkout, or a detached `HEAD`.
    pub branch: Option<String>,
}

/// The folder's name and branch. Runs `git` once, quickly; a missing `git`
/// or a folder that is not a repository gives no branch.
pub fn folder_info(path: &Path) -> FolderInfo {
    let name = path.file_name().map_or_else(
        || path.to_string_lossy().to_string(),
        |name| name.to_string_lossy().to_string(),
    );
    let branch = chatty_guard::process::command("git")
        .arg("-C")
        .arg(path)
        .args(["symbolic-ref", "--short", "-q", "HEAD"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty());
    FolderInfo {
        path: path.to_path_buf(),
        name,
        branch,
    }
}

/// The remembered folders that still exist, newest first.
pub fn load_recent(data_dir: &Path) -> Vec<PathBuf> {
    let Ok(text) = std::fs::read_to_string(file(data_dir)) else {
        return Vec::new();
    };
    let paths: Vec<PathBuf> = serde_json::from_str(&text).unwrap_or_default();
    paths
        .into_iter()
        .filter(|path| path.is_dir())
        .take(MAX_RECENT)
        .collect()
}

/// Put `path` first in the remembered folders (once), keeping at most
/// [`MAX_RECENT`].
pub fn note_recent(data_dir: &Path, path: &Path) -> std::io::Result<()> {
    let mut paths = load_recent(data_dir);
    paths.retain(|existing| existing != path);
    paths.insert(0, path.to_path_buf());
    paths.truncate(MAX_RECENT);
    let target = file(data_dir);
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(&paths).map_err(std::io::Error::other)?;
    std::fs::write(target, text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn a_folder_is_remembered_once_and_goes_first() {
        let data = tempfile::tempdir().unwrap();
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        note_recent(data.path(), a.path()).unwrap();
        note_recent(data.path(), b.path()).unwrap();
        note_recent(data.path(), a.path()).unwrap();
        assert_eq!(
            load_recent(data.path()),
            vec![a.path().to_path_buf(), b.path().to_path_buf()]
        );
    }

    #[test]
    fn a_folder_that_is_gone_is_not_offered() {
        let data = tempfile::tempdir().unwrap();
        let gone = {
            let dir = tempfile::tempdir().unwrap();
            dir.path().to_path_buf()
        };
        note_recent(data.path(), &gone).unwrap();
        assert!(load_recent(data.path()).is_empty());
    }

    #[test]
    fn at_most_eight_are_kept() {
        let data = tempfile::tempdir().unwrap();
        let dirs: Vec<_> = (0..10).map(|_| tempfile::tempdir().unwrap()).collect();
        for dir in &dirs {
            note_recent(data.path(), dir.path()).unwrap();
        }
        let recent = load_recent(data.path());
        assert_eq!(recent.len(), MAX_RECENT);
        assert_eq!(recent[0], dirs[9].path());
    }

    #[test]
    fn a_plain_folder_has_a_name_and_no_branch() {
        let dir = tempfile::tempdir().unwrap();
        let info = folder_info(dir.path());
        assert_eq!(info.name, dir.path().file_name().unwrap().to_string_lossy());
        assert_eq!(info.branch, None);
    }

    #[test]
    fn a_git_checkout_reports_its_branch() {
        let dir = tempfile::tempdir().unwrap();
        let ok = Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["init", "-q", "-b", "trunk"])
            .status()
            .is_ok_and(|status| status.success());
        if !ok {
            return; // no git here: nothing to check
        }
        assert_eq!(folder_info(dir.path()).branch.as_deref(), Some("trunk"));
    }
}
