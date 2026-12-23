use anyhow::{Result, anyhow};
use serde::Serialize;
use similar::{ChangeTag, TextDiff};
use std::path::{Path, PathBuf};
use tracing::{debug, info, warn};

use super::path_validator::PathValidator;

/// Result of applying a diff
#[derive(Debug, Serialize)]
pub struct DiffResult {
    /// Number of insertions
    pub insertions: usize,
    /// Number of deletions
    pub deletions: usize,
    /// Path that was patched
    pub path: String,
}

/// Metadata for a directory entry
#[derive(Debug, Serialize)]
pub struct DirectoryEntry {
    /// File or directory name
    pub name: String,
    /// "file" or "directory"
    pub entry_type: String,
    /// File size in bytes (0 for directories)
    pub size: u64,
}

/// Most patterns a brace expansion may produce.
const MAX_BRACE_PATTERNS: usize = 256;
/// Deepest nesting of brace expansion followed.
const MAX_BRACE_DEPTH: usize = 16;

/// Index just after a `[...]` class starting at `i`, or `None` if it is not closed.
fn skip_class(b: &[u8], i: usize) -> Option<usize> {
    let mut j = i + 1;
    if b.get(j) == Some(&b'!') {
        j += 1;
    }
    if b.get(j) == Some(&b']') {
        j += 1;
    }
    while j < b.len() {
        if b[j] == b']' {
            return Some(j + 1);
        }
        j += 1;
    }
    None
}

/// A brace group: its start, end (index of the closing brace) and the byte
/// ranges of its alternatives.
type BraceGroup = (usize, usize, Vec<(usize, usize)>);

/// First `{a,b,...}` group (with a top-level comma) in `s`.
fn find_brace_group(s: &str) -> Option<BraceGroup> {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'[' => i = skip_class(b, i).unwrap_or(i + 1),
            b'{' => {
                let mut depth = 0usize;
                let mut commas = Vec::new();
                let mut j = i + 1;
                while j < b.len() {
                    match b[j] {
                        b'[' => {
                            j = skip_class(b, j).unwrap_or(j + 1);
                            continue;
                        }
                        b'{' => depth += 1,
                        b'}' if depth == 0 => {
                            if commas.is_empty() {
                                break;
                            }
                            let mut ranges = Vec::new();
                            let mut start = i + 1;
                            for c in commas {
                                ranges.push((start, c));
                                start = c + 1;
                            }
                            ranges.push((start, j));
                            return Some((i, j, ranges));
                        }
                        b'}' => depth -= 1,
                        b',' if depth == 0 => commas.push(j),
                        _ => {}
                    }
                    j += 1;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

fn expand_into(s: &str, depth: usize, out: &mut Vec<String>) -> Result<()> {
    if depth > MAX_BRACE_DEPTH {
        return Err(anyhow!(
            "Glob pattern has braces nested too deeply; use fewer alternatives"
        ));
    }
    match find_brace_group(s) {
        None => {
            if out.len() >= MAX_BRACE_PATTERNS {
                return Err(anyhow!(
                    "Glob pattern expands to more than {MAX_BRACE_PATTERNS} patterns; use fewer alternatives"
                ));
            }
            out.push(s.to_string());
        }
        Some((start, end, ranges)) => {
            for (a, b) in ranges {
                let next = format!("{}{}{}", &s[..start], &s[a..b], &s[end + 1..]);
                expand_into(&next, depth + 1, out)?;
            }
        }
    }
    Ok(())
}

/// Turn one pattern with brace groups into the patterns without them:
/// `*.{json,toml}` gives `*.json` and `*.toml`. Unpaired braces, groups
/// without a comma and braces inside `[...]` stay as they are.
fn expand_braces(pattern: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    expand_into(pattern, 0, &mut out)?;
    Ok(out)
}

/// Result of a glob search
#[derive(Debug, Serialize)]
pub struct GlobResult {
    /// Matching file paths (relative to workspace)
    pub matches: Vec<String>,
    /// Total number of matches
    pub count: usize,
}

/// Result of reading a text file, potentially chunked to keep payloads bounded.
#[derive(Debug, Serialize)]
pub struct FileReadResult {
    /// File contents for the returned chunk.
    pub content: String,
    /// Total line count in the source file.
    pub total_lines: usize,
    /// First line number included in content (1-based, inclusive).
    pub returned_start_line: Option<usize>,
    /// Last line number included in content (1-based, inclusive).
    pub returned_end_line: Option<usize>,
    /// Whether more lines remain in the requested range.
    pub truncated: bool,
    /// Suggested next line to continue reading from when truncated.
    pub next_start_line: Option<usize>,
}

/// File system operations service (read and write).
///
/// All operations are workspace-restricted via PathValidator.
/// Read files are subject to a 10MB size limit.
/// Write operations require confirmation from the calling tool layer.
pub struct FileSystemService {
    validator: PathValidator,
}

impl FileSystemService {
    /// Lines returned when no `end_line` is given. Large enough that a model
    /// reading a typical source file gets it in one call instead of paging
    /// 30 lines at a time (AGE benchmark evidence: 203/269 SWE-bench
    /// `read_file` calls asking for >30 lines were cut to 30, driving up to
    /// 31 sequential reads or a `sed -n`/`cat` fallback in the shell).
    const DEFAULT_READ_FILE_LINES: usize = 2_000;
    /// Character cap applied to every read, explicit range or not, cut on a
    /// line boundary. Sized for the 32k-token windows chatty's local models
    /// run with: 20k characters of source is ~5-6k tokens, under the context
    /// shaper's recording cap (two fifths of the history budget, ~7k tokens
    /// at 32k), so a read is never cut again at record time, which would
    /// drop its line numbers and `next_start_line` and leave the model
    /// paging blind. Two such reads still fit a 32k history together.
    const MAX_READ_FILE_CHARS: usize = 20_000;

    fn slice_lines(
        content: &str,
        start_line: Option<usize>,
        end_line: Option<usize>,
    ) -> Result<FileReadResult> {
        if content.is_empty() {
            return Ok(FileReadResult {
                content: String::new(),
                total_lines: 0,
                returned_start_line: None,
                returned_end_line: None,
                truncated: false,
                next_start_line: None,
            });
        }

        let start_line = start_line.unwrap_or(1);
        if start_line == 0 {
            return Err(anyhow!("start_line must be 1 or greater"));
        }

        if let Some(end_line) = end_line
            && end_line < start_line
        {
            return Err(anyhow!(
                "end_line must be greater than or equal to start_line"
            ));
        }

        let lines: Vec<&str> = content.split_inclusive('\n').collect();
        let total_lines = lines.len();

        if start_line > total_lines {
            return Err(anyhow!(
                "start_line {} is beyond the end of the file ({} lines)",
                start_line,
                total_lines
            ));
        }

        let requested_end_line = end_line.unwrap_or(total_lines).min(total_lines);
        // An explicit end_line is honored in full; only the absence of one
        // falls back to the default window, so a model that asks for a
        // large range gets it in one call.
        let returned_end_line = if end_line.is_some() {
            requested_end_line
        } else {
            requested_end_line
                .min(start_line.saturating_add(Self::DEFAULT_READ_FILE_LINES.saturating_sub(1)))
        };
        // Whole lines up to the character cap, so `returned_end_line` and
        // `next_start_line` describe exactly what was returned: cutting
        // mid-window and still reporting the window's end made the next
        // ranged read skip every line between the cut and that end.
        let window = &lines[start_line - 1..returned_end_line];
        let mut kept_lines = 0;
        let mut kept_chars = 0;
        for line in window {
            let chars = line.chars().count();
            if kept_chars + chars > Self::MAX_READ_FILE_CHARS {
                break;
            }
            kept_chars += chars;
            kept_lines += 1;
        }
        let (selected, returned_end_line, char_truncated) = if kept_lines == window.len() {
            (window.concat(), returned_end_line, false)
        } else if kept_lines > 0 {
            let mut selected = window[..kept_lines].concat();
            selected.push_str(READ_FILE_TRUNCATED_NOTE);
            (selected, start_line + kept_lines - 1, true)
        } else {
            // A single line longer than the cap: return its head. Paging
            // cannot split a line, so the next read starts at the next one.
            let (selected, _) = truncate_text_chars(window[0], Self::MAX_READ_FILE_CHARS);
            (selected, start_line, true)
        };
        let line_truncated = returned_end_line < requested_end_line;
        let truncated = line_truncated || char_truncated;

        Ok(FileReadResult {
            content: selected,
            total_lines,
            returned_start_line: Some(start_line),
            returned_end_line: Some(returned_end_line),
            truncated,
            next_start_line: (truncated && returned_end_line < total_lines)
                .then_some(returned_end_line + 1),
        })
    }

    /// Create a new FileSystemService with the given workspace root.
    pub async fn new(workspace_root: &str) -> Result<Self> {
        let validator = PathValidator::new(workspace_root).await?;
        Ok(Self { validator })
    }

    /// Return the workspace root directory.
    pub fn workspace_root(&self) -> &Path {
        self.validator.workspace_root()
    }

    /// Resolve a path within the workspace and return the canonicalized absolute path.
    pub async fn resolve_path(&self, path: &str) -> Result<PathBuf> {
        self.validator.validate(path).await
    }

    /// Resolve a path for a file that may not yet exist (write operations).
    /// The parent directory must exist; the file itself need not.
    pub async fn resolve_new_path(&self, path: &str) -> Result<PathBuf> {
        self.validator.validate_new_path(path).await
    }

    /// Read a text file and return its contents as a string.
    ///
    /// The file must be within the workspace root (or, read-only, the
    /// system temp directory) and under 10MB.
    pub async fn read_file(&self, path: &str) -> Result<String> {
        let canonical = self.validator.validate_readable(path).await?;
        self.validator.validate_file_size(&canonical).await?;

        debug!(path = %canonical.display(), "Reading text file");

        tokio::fs::read_to_string(&canonical).await.map_err(|e| {
            anyhow!(
                "Failed to read file '{}': {}. The file may be binary - use read_binary instead.",
                path,
                e
            )
        })
    }

    /// Read a text file and optionally return only a line range.
    ///
    /// Line numbers are 1-based and inclusive.
    pub async fn read_file_range(
        &self,
        path: &str,
        start_line: Option<usize>,
        end_line: Option<usize>,
    ) -> Result<FileReadResult> {
        let content = self.read_file(path).await?;
        Self::slice_lines(&content, start_line, end_line)
    }

    /// Read a binary file and return its contents as base64-encoded data.
    ///
    /// Suitable for images and PDFs. The file must be within the workspace root and under 10MB.
    pub async fn read_binary(&self, path: &str) -> Result<String> {
        let (_, bytes) = self.read_binary_bytes(path).await?;

        Ok(base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            &bytes,
        ))
    }

    /// Read a binary file and return its canonical path plus raw bytes.
    ///
    /// Suitable for internal tool implementations that need the original bytes.
    /// The file must be within the workspace root and under 10MB.
    pub async fn read_binary_bytes(&self, path: &str) -> Result<(PathBuf, Vec<u8>)> {
        let canonical = self.validator.validate(path).await?;
        self.validator.validate_file_size(&canonical).await?;

        debug!(path = %canonical.display(), "Reading binary file");

        let bytes = tokio::fs::read(&canonical)
            .await
            .map_err(|e| anyhow!("Failed to read binary file '{}': {}", path, e))?;

        Ok((canonical, bytes))
    }

    /// List contents of a directory.
    ///
    /// Returns entries with name, type, and size metadata.
    pub async fn list_directory(&self, path: &str) -> Result<Vec<DirectoryEntry>> {
        let canonical = self.validator.validate(path).await?;

        if !canonical.is_dir() {
            return Err(anyhow!("'{}' is not a directory", path));
        }

        debug!(path = %canonical.display(), "Listing directory");

        let mut entries = Vec::new();
        let mut read_dir = tokio::fs::read_dir(&canonical)
            .await
            .map_err(|e| anyhow!("Failed to read directory '{}': {}", path, e))?;

        while let Some(entry) = read_dir
            .next_entry()
            .await
            .map_err(|e| anyhow!("Failed to read directory entry: {}", e))?
        {
            let metadata = entry.metadata().await;
            let (entry_type, size) = match metadata {
                Ok(meta) => {
                    let et = if meta.is_dir() { "directory" } else { "file" };
                    (et.to_string(), if meta.is_file() { meta.len() } else { 0 })
                }
                Err(e) => {
                    warn!(error = ?e, "Failed to read metadata for {:?}", entry.path());
                    ("unknown".to_string(), 0)
                }
            };

            entries.push(DirectoryEntry {
                name: entry.file_name().to_string_lossy().to_string(),
                entry_type,
                size,
            });
        }

        // Sort entries: directories first, then files, alphabetically within each group
        entries.sort_by(|a, b| {
            let type_order = |t: &str| if t == "directory" { 0 } else { 1 };
            type_order(&a.entry_type)
                .cmp(&type_order(&b.entry_type))
                .then(a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });

        Ok(entries)
    }

    /// Search for files matching a glob pattern within the workspace.
    ///
    /// Supports patterns like `**/*.rs`, `src/*.txt` and brace groups such as
    /// `*.{json,toml}` (expanded before the search, at most
    /// [`MAX_BRACE_PATTERNS`] patterns). Results are limited to 1000 matches
    /// in total to prevent excessive output.
    pub async fn glob_search(&self, pattern: &str) -> Result<GlobResult> {
        let workspace_root = self.validator.workspace_root().to_path_buf();

        let expanded = expand_braces(pattern)?;
        let mut full_patterns = Vec::with_capacity(expanded.len());
        let root_escaped = escape_glob_root(&workspace_root.to_string_lossy());
        for alt in &expanded {
            let rest: String = if Path::new(alt).is_absolute() {
                // Compare whole path parts, not letters.
                match Path::new(alt).strip_prefix(&workspace_root) {
                    Ok(rest) => rest.to_string_lossy().to_string(),
                    Err(_) => {
                        return Err(anyhow!(
                            "Access denied: glob pattern '{}' is outside the workspace root",
                            pattern
                        ));
                    }
                }
            } else {
                alt.clone()
            };
            full_patterns.push(format!("{}/{}", root_escaped, rest));
        }

        debug!(patterns = ?full_patterns, "Executing glob search");

        let original = pattern.to_string();
        let matches = tokio::task::spawn_blocking(move || -> Result<Vec<String>> {
            let mut seen = std::collections::HashSet::new();
            let mut matches: Vec<String> = Vec::new();
            for full_pattern in &full_patterns {
                let paths = glob::glob(full_pattern)
                    .map_err(|e| anyhow!("Invalid glob pattern '{}': {}", original, e))?;
                for entry in paths {
                    if matches.len() >= 1000 {
                        return Ok(matches);
                    }
                    match entry {
                        Ok(path) => {
                            // Ensure result is within workspace (extra safety)
                            if let Ok(canonical) = path.canonicalize()
                                && let Ok(rel) = canonical.strip_prefix(&workspace_root)
                            {
                                let rel = rel.to_string_lossy().to_string();
                                if seen.insert(rel.clone()) {
                                    matches.push(rel);
                                }
                            }
                        }
                        Err(e) => {
                            warn!(error = ?e, "Glob entry error");
                        }
                    }
                }
            }
            Ok(matches)
        })
        .await
        .map_err(|e| anyhow!("Glob search task failed: {}", e))??;

        let count = matches.len();
        Ok(GlobResult { matches, count })
    }

    // ─── Write Operations ───

    /// Write content to a file, creating it if it doesn't exist.
    /// Returns whether the file already existed (was overwritten).
    ///
    /// Never follows a symlink at the target (AGE-1113): a symlink or other
    /// non-regular file there is refused, a new file is created with
    /// `create_new`, and an existing one is replaced by renaming a fresh
    /// sibling over it (see [`no_follow_write`]).
    ///
    /// [`no_follow_write`]: super::no_follow_write
    pub async fn write_file(&self, path: &str, content: &str) -> Result<bool> {
        let canonical = self.validator.validate_new_path(path).await?;

        debug!(path = %canonical.display(), "Writing file");

        let target = canonical.clone();
        let bytes = content.as_bytes().to_vec();
        let existed = tokio::task::spawn_blocking(move || {
            super::no_follow_write::write_no_follow(&target, &bytes)
        })
        .await
        .map_err(|e| anyhow!("Failed to write file '{}': {}", path, e))?
        .map_err(|e| anyhow!("Failed to write file '{}': {}", path, e))?;

        info!(path = %canonical.display(), overwrite = existed, "File written successfully");
        Ok(existed)
    }

    /// Append content to the end of a file, creating it if it doesn't
    /// exist. Returns whether the file already existed. A large file is
    /// written in parts this way, so no one tool call has to carry all of
    /// it (AGE-983).
    ///
    /// Never follows a symlink at the target (AGE-1113): a symlink or other
    /// non-regular file there is refused, and on unix the open uses
    /// `O_NOFOLLOW` (see [`no_follow_write`]).
    ///
    /// [`no_follow_write`]: super::no_follow_write
    pub async fn append_file(&self, path: &str, content: &str) -> Result<bool> {
        let canonical = self.validator.validate_new_path(path).await?;

        debug!(path = %canonical.display(), "Appending to file");

        let target = canonical.clone();
        let bytes = content.as_bytes().to_vec();
        let existed = tokio::task::spawn_blocking(move || {
            super::no_follow_write::append_no_follow(&target, &bytes)
        })
        .await
        .map_err(|e| anyhow!("Failed to append to file '{}': {}", path, e))?
        .map_err(|e| anyhow!("Failed to append to file '{}': {}", path, e))?;

        info!(path = %canonical.display(), existed, "File appended successfully");
        Ok(existed)
    }

    /// Whether anything is at `path` (for an approval card's
    /// `is_overwrite`), without following a symlink there (AGE-1113). A
    /// path that does not resolve for writing reports `false`.
    pub async fn write_target_exists(&self, path: &str) -> bool {
        match self.validator.validate_new_path(path).await {
            Ok(canonical) => super::no_follow_write::entry_exists(&canonical),
            Err(_) => false,
        }
    }

    /// Create a directory and all parent directories.
    /// Returns whether the directory already existed.
    pub async fn create_directory(&self, path: &str) -> Result<bool> {
        let resolved = self.validator.validate_mkdir_path(path).await?;
        let existed = resolved.exists();

        if existed && !resolved.is_dir() {
            return Err(anyhow!("'{}' already exists and is not a directory", path));
        }

        debug!(path = %resolved.display(), "Creating directory");

        tokio::fs::create_dir_all(&resolved)
            .await
            .map_err(|e| anyhow!("Failed to create directory '{}': {}", path, e))?;

        info!(path = %resolved.display(), "Directory created successfully");
        Ok(existed)
    }

    /// Delete a file.
    ///
    /// Acts on the entry itself, not on what it points to: deleting a
    /// symlink to a file removes the link and leaves the file alone. `validate`
    /// runs first, so a link that points outside the workspace, or to nothing,
    /// is still refused. A folder, or a link to a folder, is not a file.
    pub async fn delete_file(&self, path: &str) -> Result<()> {
        let canonical = self.validator.validate(path).await?;

        if !canonical.is_file() {
            return Err(anyhow!("'{}' is not a file or does not exist", path));
        }

        // The entry's own path: resolved parent folder plus the file name.
        let entry = self.validator.validate_new_path(path).await?;
        let meta = tokio::fs::symlink_metadata(&entry)
            .await
            .map_err(|e| anyhow!("Failed to delete file '{}': {}", path, e))?;
        if !(meta.is_file() || meta.file_type().is_symlink()) {
            return Err(anyhow!("'{}' is not a file or does not exist", path));
        }

        debug!(path = %entry.display(), "Deleting file");

        tokio::fs::remove_file(&entry)
            .await
            .map_err(|e| anyhow!("Failed to delete file '{}': {}", path, e))?;

        info!(path = %entry.display(), "File deleted successfully");
        Ok(())
    }

    /// Move/rename a file or directory.
    ///
    /// The source is moved as the entry itself: a symlink is renamed, the
    /// file behind it stays. `validate` runs first, so a link that points
    /// outside the workspace, or to nothing, is refused. A destination that is
    /// taken, a broken symlink included, is refused.
    pub async fn move_file(&self, source: &str, destination: &str) -> Result<()> {
        // Checked for containment only; the rename uses the entry's own path.
        self.validator.validate(source).await?;
        let src_entry = self.validator.validate_new_path(source).await?;
        let dst_resolved = self.validator.validate_new_path(destination).await?;

        if super::no_follow_write::entry_exists(&dst_resolved) {
            return Err(anyhow!(
                "Destination '{}' already exists. Delete it first or choose a different name.",
                destination
            ));
        }

        debug!(
            from = %src_entry.display(),
            to = %dst_resolved.display(),
            "Moving file"
        );

        tokio::fs::rename(&src_entry, &dst_resolved)
            .await
            .map_err(|e| anyhow!("Failed to move '{}' to '{}': {}", source, destination, e))?;

        info!(
            from = %src_entry.display(),
            to = %dst_resolved.display(),
            "File moved successfully"
        );
        Ok(())
    }

    /// Apply a unified diff to a file.
    /// The `old_content` is matched against the current file content.
    /// `new_content` replaces the matching section.
    ///
    /// An empty `old_content` is refused before the file is read: it would
    /// match everywhere and put the new text at the start of the file.
    pub async fn apply_diff(
        &self,
        path: &str,
        old_content: &str,
        new_content: &str,
    ) -> Result<DiffResult> {
        if old_content.is_empty() {
            return Err(anyhow!(
                "old_content is empty. Give the exact text to replace, \
                 or use write_file to create a new file."
            ));
        }
        let canonical = self.validator.validate(path).await?;

        let current = tokio::fs::read_to_string(&canonical)
            .await
            .map_err(|e| anyhow!("Failed to read file '{}' for patching: {}", path, e))?;

        // Find and replace the old_content section
        if !current.contains(old_content) {
            return Err(anyhow!(
                "The specified old content was not found in '{}'. \
                 The file may have been modified. Read the file first to get current content.",
                path
            ));
        }

        let patched = current.replacen(old_content, new_content, 1);

        // Count changes using similar
        let diff = TextDiff::from_lines(&current, &patched);
        let mut insertions = 0;
        let mut deletions = 0;
        for change in diff.iter_all_changes() {
            match change.tag() {
                ChangeTag::Insert => insertions += 1,
                ChangeTag::Delete => deletions += 1,
                ChangeTag::Equal => {}
            }
        }

        tokio::fs::write(&canonical, &patched)
            .await
            .map_err(|e| anyhow!("Failed to write patched file '{}': {}", path, e))?;

        info!(
            path = %canonical.display(),
            insertions, deletions,
            "Diff applied successfully"
        );

        Ok(DiffResult {
            insertions,
            deletions,
            path: path.to_string(),
        })
    }
}

/// Appended to a read cut short by the character cap.
const READ_FILE_TRUNCATED_NOTE: &str = "\n... [read_file output truncated; use targeted ranges, profile_data, describe_data, or query_data for large docs/data] ...\n";

/// Escape a workspace root for use as a glob prefix.
///
/// A Windows verbatim prefix (`\\?\` or `\\?\UNC\`) is kept as it is: escaping
/// its `?` would turn it into a network path. Works on the string, so it
/// behaves the same on every platform.
fn escape_glob_root(root: &str) -> String {
    for prefix in [r"\\?\UNC\", r"\\?\"] {
        if let Some(rest) = root.strip_prefix(prefix) {
            return format!("{}{}", prefix, glob::Pattern::escape(rest));
        }
    }
    glob::Pattern::escape(root)
}

fn truncate_text_chars(text: &str, max_chars: usize) -> (String, bool) {
    if text.chars().count() <= max_chars {
        return (text.to_string(), false);
    }
    let mut truncated: String = text.chars().take(max_chars).collect();
    truncated.push_str(READ_FILE_TRUNCATED_NOTE);
    (truncated, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn test_escape_glob_root_verbatim_drive() {
        assert_eq!(
            escape_glob_root(r"\\?\C:\clients [2026]"),
            r"\\?\C:\clients [[]2026[]]"
        );
    }

    #[test]
    fn test_escape_glob_root_verbatim_unc() {
        assert_eq!(
            escape_glob_root(r"\\?\UNC\server\share [a]"),
            r"\\?\UNC\server\share [[]a[]]"
        );
    }

    #[test]
    fn test_escape_glob_root_plain() {
        assert_eq!(
            escape_glob_root("/home/me/proj [x]*"),
            "/home/me/proj [[]x[]][*]"
        );
        assert_eq!(escape_glob_root("/home/me/proj"), "/home/me/proj");
    }

    #[tokio::test]
    async fn test_read_file() {
        let tmp = tempfile::tempdir().unwrap();
        let test_file = tmp.path().join("test.txt");
        fs::write(&test_file, "Hello, world!").unwrap();

        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let content = service.read_file("test.txt").await.unwrap();
        assert_eq!(content, "Hello, world!");
    }

    #[tokio::test]
    async fn test_read_file_in_subdirectory() {
        let tmp = tempfile::tempdir().unwrap();
        let sub_dir = tmp.path().join("subdir");
        fs::create_dir(&sub_dir).unwrap();
        let test_file = sub_dir.join("test.txt");
        fs::write(&test_file, "nested content").unwrap();

        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let content = service.read_file("subdir/test.txt").await.unwrap();
        assert_eq!(content, "nested content");
    }

    #[tokio::test]
    async fn test_read_file_range() {
        let tmp = tempfile::tempdir().unwrap();
        let test_file = tmp.path().join("test.txt");
        fs::write(&test_file, "one\ntwo\nthree\nfour\n").unwrap();

        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let result = service
            .read_file_range("test.txt", Some(2), Some(3))
            .await
            .unwrap();

        assert_eq!(result.content, "two\nthree\n");
        assert_eq!(result.total_lines, 4);
        assert_eq!(result.returned_start_line, Some(2));
        assert_eq!(result.returned_end_line, Some(3));
        assert!(!result.truncated);
        assert_eq!(result.next_start_line, None);
    }

    #[tokio::test]
    async fn test_read_file_range_rejects_invalid_bounds() {
        let tmp = tempfile::tempdir().unwrap();
        let test_file = tmp.path().join("test.txt");
        fs::write(&test_file, "one\ntwo\n").unwrap();

        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let result = service.read_file_range("test.txt", Some(3), Some(2)).await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_read_file_range_chunks_large_requests_to_default_window() {
        let tmp = tempfile::tempdir().unwrap();
        let test_file = tmp.path().join("test.txt");
        let content = (1..=2_500)
            .map(|n| format!("line {n}\n"))
            .collect::<String>();
        fs::write(&test_file, content).unwrap();

        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let result = service
            .read_file_range("test.txt", None, None)
            .await
            .unwrap();

        assert_eq!(result.total_lines, 2_500);
        assert_eq!(result.returned_start_line, Some(1));
        assert_eq!(result.returned_end_line, Some(2_000));
        assert!(result.truncated);
        assert_eq!(result.next_start_line, Some(2_001));
        assert!(result.content.starts_with("line 1\n"));
        assert!(result.content.ends_with("line 2000\n"));
    }

    #[tokio::test]
    async fn test_read_file_range_honors_explicit_range_beyond_default_window() {
        let tmp = tempfile::tempdir().unwrap();
        let test_file = tmp.path().join("test.txt");
        let content = (1..=3_000)
            .map(|n| format!("line {n}\n"))
            .collect::<String>();
        fs::write(&test_file, content).unwrap();

        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        // Explicit range spans more than DEFAULT_READ_FILE_LINES (2000); it
        // should be honored in full since an end_line was given (2100 short
        // lines stay under the character cap).
        let result = service
            .read_file_range("test.txt", Some(1), Some(2_100))
            .await
            .unwrap();

        assert_eq!(result.total_lines, 3_000);
        assert_eq!(result.returned_start_line, Some(1));
        assert_eq!(result.returned_end_line, Some(2_100));
        assert!(!result.truncated);
        assert_eq!(result.next_start_line, None);
        assert!(result.content.starts_with("line 1\n"));
        assert!(result.content.ends_with("line 2100\n"));
    }

    #[tokio::test]
    async fn test_read_file_range_caps_large_lines() {
        let tmp = tempfile::tempdir().unwrap();
        let test_file = tmp.path().join("large.json");
        fs::write(&test_file, format!("{}\n", "x".repeat(100_000))).unwrap();

        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let result = service
            .read_file_range("large.json", None, None)
            .await
            .unwrap();

        assert!(result.truncated);
        assert!(result.content.chars().count() < 20_200);
        assert!(result.content.contains("read_file output truncated"));
        // One line, cut: nothing further to page to.
        assert_eq!(result.returned_end_line, Some(1));
        assert_eq!(result.next_start_line, None);
    }

    #[tokio::test]
    async fn test_read_file_range_char_cap_truncates_explicit_range_and_sets_next_start_line() {
        let tmp = tempfile::tempdir().unwrap();
        let test_file = tmp.path().join("wide.txt");
        // Each line is ~5010 chars; 12 lines exceed the 20_000 char cap so
        // the explicit range gets cut by chars, on a line boundary.
        let content = (1..=25)
            .map(|n| format!("line {n} {}\n", "x".repeat(5_000)))
            .collect::<String>();
        fs::write(&test_file, content).unwrap();

        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let result = service
            .read_file_range("wide.txt", Some(1), Some(12))
            .await
            .unwrap();

        assert!(result.truncated);
        assert_eq!(result.returned_start_line, Some(1));
        // Three whole lines fit (15_030 chars); a fourth would not. The
        // reported end and the next start follow what was returned, so no
        // line is skipped by the next ranged read.
        assert_eq!(result.returned_end_line, Some(3));
        assert_eq!(result.next_start_line, Some(4));
        assert!(result.content.starts_with("line 1 "));
        assert!(result.content.contains("line 3 "));
        assert!(!result.content.contains("line 4 "));
        assert!(result.content.contains("read_file output truncated"));
    }

    /// Paging a file bigger than the character cap with `next_start_line`
    /// returns every line exactly once.
    #[tokio::test]
    async fn test_read_file_range_paging_by_next_start_line_skips_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let test_file = tmp.path().join("big.py");
        let content = (1..=3_000)
            .map(|n| format!("value_{n} = compute({n})  # a typical line of code\n"))
            .collect::<String>();
        fs::write(&test_file, &content).unwrap();

        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let mut start = 1;
        let mut reads = 0;
        let mut seen = String::new();
        loop {
            let result = service
                .read_file_range("big.py", Some(start), None)
                .await
                .unwrap();
            reads += 1;
            assert!(result.content.chars().count() <= 20_000 + 200);
            let body = result
                .content
                .split(READ_FILE_TRUNCATED_NOTE)
                .next()
                .unwrap();
            seen.push_str(body);
            match result.next_start_line {
                Some(next) => {
                    assert_eq!(Some(next - 1), result.returned_end_line);
                    start = next;
                }
                None => break,
            }
            assert!(reads < 50, "paging did not terminate");
        }
        assert_eq!(seen, content);
        assert!(reads > 1);
    }

    #[tokio::test]
    async fn test_read_file_traversal_blocked() {
        let tmp = tempfile::tempdir().unwrap();
        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let result = service.read_file("../../../etc/passwd").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_read_binary() {
        let tmp = tempfile::tempdir().unwrap();
        let test_file = tmp.path().join("test.bin");
        fs::write(&test_file, [0u8, 1, 2, 3, 255]).unwrap();

        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let content = service.read_binary("test.bin").await.unwrap();
        // Verify it's valid base64
        let decoded =
            base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &content).unwrap();
        assert_eq!(decoded, vec![0u8, 1, 2, 3, 255]);
    }

    #[tokio::test]
    async fn test_list_directory() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("file1.txt"), "a").unwrap();
        fs::write(tmp.path().join("file2.txt"), "bb").unwrap();
        fs::create_dir(tmp.path().join("subdir")).unwrap();

        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let entries = service.list_directory(".").await.unwrap();

        assert_eq!(entries.len(), 3);
        // Directories should come first
        assert_eq!(entries[0].name, "subdir");
        assert_eq!(entries[0].entry_type, "directory");
        // Then files alphabetically
        assert_eq!(entries[1].name, "file1.txt");
        assert_eq!(entries[1].entry_type, "file");
        assert_eq!(entries[1].size, 1);
        assert_eq!(entries[2].name, "file2.txt");
        assert_eq!(entries[2].size, 2);
    }

    #[tokio::test]
    async fn test_list_directory_not_a_dir() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("file.txt"), "a").unwrap();

        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let result = service.list_directory("file.txt").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_glob_search() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("main.rs"), "fn main(){}").unwrap();
        fs::write(tmp.path().join("lib.rs"), "pub mod lib;").unwrap();
        fs::write(tmp.path().join("readme.md"), "# Readme").unwrap();
        let sub_dir = tmp.path().join("src");
        fs::create_dir(&sub_dir).unwrap();
        fs::write(sub_dir.join("utils.rs"), "pub fn util(){}").unwrap();

        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let result = service.glob_search("**/*.rs").await.unwrap();

        assert_eq!(result.count, 3);
        assert!(result.matches.iter().any(|m| m.contains("main.rs")));
        assert!(result.matches.iter().any(|m| m.contains("lib.rs")));
        assert!(result.matches.iter().any(|m| m.contains("utils.rs")));
    }

    #[tokio::test]
    async fn test_glob_search_no_matches() {
        let tmp = tempfile::tempdir().unwrap();
        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let result = service.glob_search("**/*.xyz").await.unwrap();
        assert_eq!(result.count, 0);
        assert!(result.matches.is_empty());
    }

    #[test]
    fn test_expand_braces() {
        assert_eq!(expand_braces("a{b,c{d,e}}").unwrap(), ["ab", "acd", "ace"]);
        assert_eq!(expand_braces("{a}").unwrap(), ["{a}"]);
        assert_eq!(expand_braces("{a,b").unwrap(), ["{a,b"]);
        assert_eq!(expand_braces("[{,}]x").unwrap(), ["[{,}]x"]);
        assert_eq!(expand_braces("file{,.bak}").unwrap(), ["file", "file.bak"]);
        assert_eq!(
            expand_braces("{a,b}{1,2}").unwrap(),
            ["a1", "a2", "b1", "b2"]
        );
    }

    #[test]
    fn test_expand_braces_too_many() {
        let group = "{0,1,2,3,4,5,6,7,8,9}";
        let err = expand_braces(&group.repeat(10)).unwrap_err().to_string();
        assert!(err.contains("fewer alternatives"), "{err}");
    }

    async fn brace_fixture(dir: &Path) {
        fs::write(dir.join("a.json"), "{}").unwrap();
        fs::write(dir.join("b.toml"), "").unwrap();
        fs::write(dir.join("c.yaml"), "").unwrap();
        fs::write(dir.join("d.txt"), "").unwrap();
    }

    #[tokio::test]
    async fn test_glob_search_braces() {
        let tmp = tempfile::tempdir().unwrap();
        brace_fixture(tmp.path()).await;
        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let mut m = service
            .glob_search("*.{json,toml,yaml}")
            .await
            .unwrap()
            .matches;
        m.sort();
        assert_eq!(m, ["a.json", "b.toml", "c.yaml"]);
    }

    #[tokio::test]
    async fn test_glob_search_braces_folders_and_dedup() {
        let tmp = tempfile::tempdir().unwrap();
        brace_fixture(tmp.path()).await;
        for d in ["src", "tests"] {
            fs::create_dir(tmp.path().join(d)).unwrap();
        }
        fs::write(tmp.path().join("src/x.rs"), "").unwrap();
        fs::write(tmp.path().join("tests/y.md"), "").unwrap();
        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let mut m = service
            .glob_search("{src,tests}/**/*.{rs,md}")
            .await
            .unwrap()
            .matches;
        m.sort();
        assert_eq!(m, ["src/x.rs", "tests/y.md"]);
        let r = service.glob_search("{*.json,a.*}").await.unwrap();
        assert_eq!(r.matches, ["a.json"]);
    }

    #[tokio::test]
    async fn test_glob_search_brackets_in_workspace_name() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("clients [2026]");
        fs::create_dir(&ws).unwrap();
        fs::write(ws.join("a.rs"), "").unwrap();
        let service = FileSystemService::new(ws.to_str().unwrap()).await.unwrap();
        assert_eq!(service.glob_search("*.rs").await.unwrap().matches, ["a.rs"]);
        let abs = format!("{}/*.rs", service.validator.workspace_root().display());
        assert_eq!(service.glob_search(&abs).await.unwrap().matches, ["a.rs"]);
    }

    #[tokio::test]
    async fn test_glob_search_absolute_sibling_prefix_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("work");
        let other = tmp.path().join("work-other");
        fs::create_dir(&ws).unwrap();
        fs::create_dir(&other).unwrap();
        fs::write(other.join("secret.txt"), "").unwrap();
        let service = FileSystemService::new(ws.to_str().unwrap()).await.unwrap();
        let pat = format!("{}/*.txt", other.canonicalize().unwrap().display());
        assert!(service.glob_search(&pat).await.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_glob_search_symlink_outside_gives_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let out = tmp.path().join("out");
        fs::create_dir(&ws).unwrap();
        fs::create_dir(&out).unwrap();
        fs::write(out.join("s.txt"), "").unwrap();
        std::os::unix::fs::symlink(&out, ws.join("link")).unwrap();
        let service = FileSystemService::new(ws.to_str().unwrap()).await.unwrap();
        assert!(
            service
                .glob_search("link/*.txt")
                .await
                .unwrap()
                .matches
                .is_empty()
        );
    }

    #[tokio::test]
    async fn test_read_nonexistent_file() {
        let tmp = tempfile::tempdir().unwrap();
        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let result = service.read_file("nonexistent.txt").await;
        assert!(result.is_err());
    }

    // ─── Write operation tests ───

    #[tokio::test]
    async fn test_write_new_file() {
        let tmp = tempfile::tempdir().unwrap();
        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();

        let existed = service
            .write_file("new_file.txt", "hello world")
            .await
            .unwrap();
        assert!(!existed);

        let content = service.read_file("new_file.txt").await.unwrap();
        assert_eq!(content, "hello world");
    }

    #[tokio::test]
    async fn test_write_overwrite_file() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("existing.txt"), "old content").unwrap();

        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let existed = service
            .write_file("existing.txt", "new content")
            .await
            .unwrap();
        assert!(existed);

        let content = service.read_file("existing.txt").await.unwrap();
        assert_eq!(content, "new content");
    }

    /// AGE-983: appending adds to the end of an existing file, creates a
    /// missing one, and is held to the workspace like a write.
    #[tokio::test]
    async fn test_append_file() {
        let tmp = tempfile::tempdir().unwrap();
        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();

        assert!(!service.append_file("report.typ", "= One\n").await.unwrap());
        assert!(service.append_file("report.typ", "= Two\n").await.unwrap());
        let content = service.read_file("report.typ").await.unwrap();
        assert_eq!(content, "= One\n= Two\n");

        assert!(
            service
                .append_file("../../etc/evil.txt", "hack")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn test_write_file_traversal_blocked() {
        let tmp = tempfile::tempdir().unwrap();
        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let result = service.write_file("../../etc/evil.txt", "hack").await;
        assert!(result.is_err());
    }

    /// AGE-1113: a symlink planted at the target (pointing out of the
    /// workspace, or dangling) is refused by write and append alike, and
    /// nothing is written where it points.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_write_and_append_refuse_a_symlink_at_the_target() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let victim = outside.path().join("victim.txt");
        fs::write(&victim, "keep").unwrap();
        std::os::unix::fs::symlink(&victim, tmp.path().join("link.txt")).unwrap();
        let would_be = outside.path().join("created.txt");
        std::os::unix::fs::symlink(&would_be, tmp.path().join("dangling.txt")).unwrap();

        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        for path in ["link.txt", "dangling.txt"] {
            let err = service.write_file(path, "pwned").await.unwrap_err();
            assert!(err.to_string().contains("not a regular file"), "{err}");
            let err = service.append_file(path, "pwned").await.unwrap_err();
            assert!(err.to_string().contains("not a regular file"), "{err}");
        }
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");
        assert!(!would_be.exists());
    }

    #[tokio::test]
    async fn test_create_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();

        let existed = service.create_directory("new_dir/sub_dir").await.unwrap();
        assert!(!existed);
        assert!(tmp.path().join("new_dir/sub_dir").is_dir());
    }

    #[tokio::test]
    async fn test_create_directory_rejects_dotdot_escape() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        fs::create_dir(&ws).unwrap();
        let service = FileSystemService::new(ws.to_str().unwrap()).await.unwrap();

        let result = service.create_directory("zz/../../escaped/x").await;
        assert!(result.is_err(), "escape was allowed: {result:?}");
        assert!(!tmp.path().join("escaped").exists());
        assert!(!ws.join("zz").exists());
    }

    #[tokio::test]
    async fn test_create_directory_rejects_absolute_dotdot_escape() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        fs::create_dir(&ws).unwrap();
        let service = FileSystemService::new(ws.to_str().unwrap()).await.unwrap();

        let path = ws.join("zz/../../escaped");
        let result = service.create_directory(path.to_str().unwrap()).await;
        assert!(result.is_err(), "escape was allowed: {result:?}");
        assert!(!tmp.path().join("escaped").exists());
        assert!(!ws.join("zz").exists());
        assert_eq!(fs::read_dir(&ws).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn test_create_directory_already_exists() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("existing_dir")).unwrap();

        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let existed = service.create_directory("existing_dir").await.unwrap();
        assert!(existed);
    }

    #[tokio::test]
    async fn test_delete_file() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("to_delete.txt"), "bye").unwrap();

        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        service.delete_file("to_delete.txt").await.unwrap();
        assert!(!tmp.path().join("to_delete.txt").exists());
    }

    #[tokio::test]
    async fn test_delete_nonexistent_file() {
        let tmp = tempfile::tempdir().unwrap();
        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let result = service.delete_file("nonexistent.txt").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_move_file() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("source.txt"), "content").unwrap();

        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        service.move_file("source.txt", "dest.txt").await.unwrap();

        assert!(!tmp.path().join("source.txt").exists());
        assert!(tmp.path().join("dest.txt").exists());
        let content = fs::read_to_string(tmp.path().join("dest.txt")).unwrap();
        assert_eq!(content, "content");
    }

    #[tokio::test]
    async fn test_move_file_destination_exists() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("source.txt"), "a").unwrap();
        fs::write(tmp.path().join("dest.txt"), "b").unwrap();

        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let result = service.move_file("source.txt", "dest.txt").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_apply_diff() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(
            tmp.path().join("code.rs"),
            "fn main() {\n    println!(\"hello\");\n}\n",
        )
        .unwrap();

        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let result = service
            .apply_diff(
                "code.rs",
                "    println!(\"hello\");",
                "    println!(\"goodbye\");",
            )
            .await
            .unwrap();

        assert!(result.insertions > 0 || result.deletions > 0);
        let content = service.read_file("code.rs").await.unwrap();
        assert!(content.contains("goodbye"));
        assert!(!content.contains("hello"));
    }

    #[tokio::test]
    async fn test_apply_diff_content_not_found() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("file.txt"), "actual content").unwrap();

        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let result = service
            .apply_diff("file.txt", "nonexistent content", "replacement")
            .await;
        assert!(result.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_delete_symlink_removes_link_not_target() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("reports")).unwrap();
        fs::write(tmp.path().join("reports/a.md"), "data").unwrap();
        std::os::unix::fs::symlink("reports/a.md", tmp.path().join("latest.md")).unwrap();
        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        service.delete_file("latest.md").await.unwrap();
        assert!(tmp.path().join("latest.md").symlink_metadata().is_err());
        assert_eq!(
            fs::read_to_string(tmp.path().join("reports/a.md")).unwrap(),
            "data"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_delete_and_move_regular_file_via_linked_parent() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("real")).unwrap();
        std::os::unix::fs::symlink("real", tmp.path().join("alias")).unwrap();
        fs::write(tmp.path().join("real/x.txt"), "x").unwrap();
        fs::write(tmp.path().join("real/y.txt"), "y").unwrap();
        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        service.delete_file("alias/x.txt").await.unwrap();
        assert!(!tmp.path().join("real/x.txt").exists());
        service
            .move_file("alias/y.txt", "alias/z.txt")
            .await
            .unwrap();
        assert!(!tmp.path().join("real/y.txt").exists());
        assert_eq!(
            fs::read_to_string(tmp.path().join("real/z.txt")).unwrap(),
            "y"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_move_symlink_moves_link_not_target() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("a.md"), "data").unwrap();
        std::os::unix::fs::symlink("a.md", tmp.path().join("latest.md")).unwrap();
        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        service.move_file("latest.md", "current.md").await.unwrap();
        assert!(tmp.path().join("latest.md").symlink_metadata().is_err());
        assert!(
            tmp.path()
                .join("current.md")
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(tmp.path().join("a.md")).unwrap(), "data");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_delete_and_move_refuse_link_pointing_outside() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let victim = outside.path().join("victim.txt");
        fs::write(&victim, "keep").unwrap();
        std::os::unix::fs::symlink(&victim, tmp.path().join("out.txt")).unwrap();
        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        assert!(service.delete_file("out.txt").await.is_err());
        assert!(service.move_file("out.txt", "moved.txt").await.is_err());
        assert!(tmp.path().join("out.txt").symlink_metadata().is_ok());
        assert!(!tmp.path().join("moved.txt").exists());
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_move_onto_broken_link_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("src.txt"), "s").unwrap();
        std::os::unix::fs::symlink("missing.txt", tmp.path().join("broken.txt")).unwrap();
        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        assert!(service.move_file("src.txt", "broken.txt").await.is_err());
        assert!(tmp.path().join("src.txt").exists());
        assert!(
            tmp.path()
                .join("broken.txt")
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[tokio::test]
    async fn test_apply_diff_empty_old_content_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("file.txt"), "actual content").unwrap();
        let service = FileSystemService::new(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        let err = service.apply_diff("file.txt", "", "new").await.unwrap_err();
        assert!(err.to_string().contains("write_file"), "{err}");
        assert_eq!(
            fs::read_to_string(tmp.path().join("file.txt")).unwrap(),
            "actual content"
        );
    }
}
