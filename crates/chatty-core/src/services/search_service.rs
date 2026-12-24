use anyhow::{Result, anyhow};
use regex::Regex;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt};
use tracing::{debug, warn};

/// The whole ripgrep search may take this long.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(60);
/// One line of ripgrep's JSON may be at most this long; a longer one is skipped.
const MAX_JSON_LINE_BYTES: usize = 1024 * 1024;
/// A matching line is cut at this many characters.
const MAX_LINE_CHARS: usize = 500;
/// How much of ripgrep's stderr is kept.
const MAX_STDERR_BYTES: usize = 8 * 1024;

/// A single match from a ripgrep search
#[derive(Debug, Serialize)]
pub struct SearchMatch {
    /// File path relative to workspace root
    pub path: String,
    /// Line number (1-indexed)
    pub line_number: u64,
    /// The matching line content
    pub line: String,
}

/// Result of a code search operation
#[derive(Debug, Serialize)]
pub struct SearchResult {
    /// All matching lines
    pub matches: Vec<SearchMatch>,
    /// Total number of matches returned
    pub count: usize,
    /// Whether results were truncated due to max_results limit
    pub truncated: bool,
}

/// Result of a glob file search
#[derive(Debug, Serialize)]
pub struct GlobFilesResult {
    /// Matching file paths relative to workspace root
    pub files: Vec<String>,
    /// Total number of matches
    pub count: usize,
}

/// A single symbol definition match
#[derive(Debug, Serialize)]
pub struct DefinitionMatch {
    /// File path relative to workspace root
    pub path: String,
    /// Line number (1-indexed)
    pub line_number: u64,
    /// The line containing the definition
    pub line: String,
    /// Language of the file (e.g., "rust", "javascript", "python")
    pub language: String,
}

/// Result of a symbol definition search
#[derive(Debug, Serialize)]
pub struct DefinitionResult {
    /// All found definitions
    pub definitions: Vec<DefinitionMatch>,
    /// Total number of definitions found
    pub count: usize,
}

/// Map a common language name to ripgrep's `--type` name.
///
/// Models frequently pass a language name (e.g. "python") rather than
/// ripgrep's own type name (e.g. "py"), which ripgrep rejects with
/// "unrecognized file type". Unrecognized names are passed through
/// unchanged so ripgrep's own error still surfaces if the mapping misses.
fn normalize_ripgrep_file_type(file_type: &str) -> String {
    // ripgrep's type names are lowercase and have no leading dot; models
    // also write "Python" or ".py".
    let file_type = file_type
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase();
    match file_type.as_str() {
        "python" => "py",
        "javascript" => "js",
        "typescript" => "ts",
        "golang" => "go",
        "c++" | "cpp" => "cpp",
        "markdown" => "md",
        "shell" | "bash" => "sh",
        other => other,
    }
    .to_string()
}

/// Cut `line` at [`MAX_LINE_CHARS`] characters (on a character boundary) and
/// end it with `…`.
fn cut_line(line: &str) -> String {
    match line.char_indices().nth(MAX_LINE_CHARS) {
        Some((idx, _)) => format!("{}…", &line[..idx]),
        None => line.to_string(),
    }
}

/// Decide what ripgrep's exit code means for a search that ran to its end.
///
/// ripgrep exits with 0 (matches), 1 (no matches), or 2+ (error). It also
/// exits with 2 when it found matches but could not read one file: then the
/// matches are kept and stderr is only logged.
fn check_exit_code(code: Option<i32>, match_count: usize, stderr: &str) -> Result<()> {
    match code {
        Some(code) if code >= 2 => {
            if match_count == 0 {
                return Err(anyhow!("ripgrep error: {}", stderr));
            }
            warn!(code, stderr = %stderr, "ripgrep reported errors; returning the matches it found");
            Ok(())
        }
        _ => Ok(()),
    }
}

enum BoundedLine {
    Eof,
    Line,
    TooLong,
}

/// Read one `\n`-ended line into `buf` (without the newline), keeping at most
/// `max` bytes. A longer line is skipped to its end and reported as `TooLong`.
async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max: usize,
) -> std::io::Result<BoundedLine> {
    buf.clear();
    let mut too_long = false;
    let mut any = false;
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            return Ok(if too_long {
                BoundedLine::TooLong
            } else if any {
                BoundedLine::Line
            } else {
                BoundedLine::Eof
            });
        }
        any = true;
        let newline = chunk.iter().position(|&b| b == b'\n');
        let take = newline.unwrap_or(chunk.len());
        if !too_long {
            if buf.len() + take > max {
                too_long = true;
                buf.clear();
            } else {
                buf.extend_from_slice(&chunk[..take]);
            }
        }
        reader.consume(take + usize::from(newline.is_some()));
        if newline.is_some() {
            return Ok(if too_long {
                BoundedLine::TooLong
            } else {
                BoundedLine::Line
            });
        }
    }
}

/// Service for code search and navigation operations.
///
/// Provides full-text search via ripgrep, glob-based file finding,
/// and regex-based symbol definition lookup. All operations are
/// restricted to the workspace root for security.
pub struct CodeSearchService {
    workspace_root: PathBuf,
}

/// Upper bound on the matches one `search_code` call returns.
pub const MAX_SEARCH_RESULTS: usize = 1000;

/// Keep a model-supplied result limit within `1..=MAX_SEARCH_RESULTS`.
fn clamp_max_results(n: usize) -> usize {
    n.clamp(1, MAX_SEARCH_RESULTS)
}

impl CodeSearchService {
    /// Create a new CodeSearchService with the given workspace root.
    pub fn new(workspace_root: &str) -> Result<Self> {
        let workspace_root = PathBuf::from(workspace_root)
            .canonicalize()
            .map_err(|e| anyhow!("Invalid workspace root '{}': {}", workspace_root, e))?;
        Ok(Self { workspace_root })
    }

    /// Search for a pattern in the workspace using ripgrep.
    ///
    /// Runs `rg --json` as a subprocess and parses structured output.
    /// Results are limited to `max_results` (default 100).
    /// Requires the `rg` (ripgrep) CLI tool to be installed.
    pub async fn search_code(
        &self,
        pattern: &str,
        case_insensitive: bool,
        file_type: Option<&str>,
        max_results: usize,
    ) -> Result<SearchResult> {
        // `max_results` comes from the model: bound it (AGE-3598).
        let max_results = clamp_max_results(max_results);
        // One extra match is enough to know the list was cut.
        let rg_limit = max_results.saturating_add(1);
        // The pattern and file type come from the model. Every model-supplied
        // value is bound to its flag (`--type=`, `-e`) and the path follows
        // `--`, so no value can be read as a ripgrep option such as
        // `--pre=sh`, which would run workspace files as programs (AGE-1286).
        // `--no-config` keeps RIPGREP_CONFIG_PATH from adding options.
        let mut args: Vec<String> = vec![
            "--no-config".to_string(),
            "--json".to_string(),
            // Older ripgrep builds do not support --max-total-count. Use the
            // widely supported per-file cap and still enforce the global cap
            // after parsing below.
            format!("--max-count={}", rg_limit),
        ];

        if case_insensitive {
            args.push("--ignore-case".to_string());
        }

        if let Some(ft) = file_type {
            args.push(format!("--type={}", normalize_ripgrep_file_type(ft)));
        }

        args.push("-e".to_string());
        args.push(pattern.to_string());
        args.push("--".to_string());
        args.push(self.workspace_root.to_string_lossy().to_string());

        debug!(
            pattern = %pattern,
            workspace = %self.workspace_root.display(),
            case_insensitive,
            file_type,
            "Running ripgrep search"
        );

        let mut child = chatty_guard::process::async_command("rg")
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| {
                anyhow!(
                    "Failed to run ripgrep: {}. Ensure 'rg' (ripgrep) is installed.",
                    e
                )
            })?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("Failed to capture ripgrep output"))?;
        let stderr = child.stderr.take();
        // Read stderr at the same time so ripgrep never blocks on a full pipe.
        let stderr_task = tokio::spawn(async move {
            let mut kept = Vec::new();
            if let Some(mut stderr) = stderr {
                let mut buf = [0u8; 4096];
                while let Ok(n) = stderr.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let room = MAX_STDERR_BYTES.saturating_sub(kept.len());
                    kept.extend_from_slice(&buf[..n.min(room)]);
                }
            }
            kept
        });

        let mut matches = Vec::new();
        let mut truncated = false;
        let mut reader = tokio::io::BufReader::new(stdout);
        let outcome = tokio::time::timeout(
            SEARCH_TIMEOUT,
            self.collect_matches(&mut reader, max_results, &mut matches, &mut truncated),
        )
        .await;

        // Stop ripgrep when we have enough, ran out of time, or failed to read.
        let stopped_early = !matches!(outcome, Ok(Ok(false)));
        if stopped_early {
            let _ = child.kill().await;
        }
        let status = child.wait().await;
        let stderr_bytes = tokio::time::timeout(Duration::from_secs(2), stderr_task)
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or_default();
        let stderr_text = String::from_utf8_lossy(&stderr_bytes).trim().to_string();

        match outcome {
            Err(_) => {
                if matches.is_empty() {
                    return Err(anyhow!(
                        "The search took too long (over {} seconds). Use a narrower pattern or a file type.",
                        SEARCH_TIMEOUT.as_secs()
                    ));
                }
                truncated = true;
            }
            Ok(Err(e)) => return Err(anyhow!("Failed to read ripgrep output: {}", e)),
            Ok(Ok(_)) => {}
        }

        // ripgrep exits with 0 (matches), 1 (no matches), or 2+ (error). It also
        // exits with 2 when it found matches but could not read one file.
        if !stopped_early && let Ok(status) = status {
            check_exit_code(status.code(), matches.len(), &stderr_text)?;
        }

        let count = matches.len();
        Ok(SearchResult {
            matches,
            count,
            truncated,
        })
    }

    /// Read ripgrep's JSON lines from `reader` into `matches`.
    ///
    /// Stops as soon as `max_results + 1` matches are in (then returns `true`,
    /// and the extra one is dropped with `truncated` set). A line over
    /// [`MAX_JSON_LINE_BYTES`] is skipped without being kept and sets
    /// `truncated`. Returns `false` when the stream ended.
    async fn collect_matches<R: AsyncBufRead + Unpin>(
        &self,
        reader: &mut R,
        max_results: usize,
        matches: &mut Vec<SearchMatch>,
        truncated: &mut bool,
    ) -> std::io::Result<bool> {
        let limit = max_results.saturating_add(1);
        let mut buf = Vec::new();
        loop {
            match read_bounded_line(reader, &mut buf, MAX_JSON_LINE_BYTES).await? {
                BoundedLine::Eof => return Ok(false),
                BoundedLine::TooLong => *truncated = true,
                BoundedLine::Line => {
                    let line = String::from_utf8_lossy(&buf);
                    if let Some(m) = self.parse_ripgrep_json(&line) {
                        matches.push(m);
                        if matches.len() >= limit {
                            if matches.len() > max_results {
                                matches.truncate(max_results);
                                *truncated = true;
                            }
                            return Ok(true);
                        }
                    }
                }
            }
        }
    }

    /// Parse one line of `rg --json` output into a `SearchMatch`.
    ///
    /// Returns `None` for every message type but `match`, and for bad lines.
    fn parse_ripgrep_json(&self, line: &str) -> Option<SearchMatch> {
        let line = line.trim();
        if line.is_empty() {
            return None;
        }

        let value: serde_json::Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => {
                warn!(error = ?e, "Failed to parse ripgrep JSON line");
                return None;
            }
        };

        // ripgrep --json emits multiple message types: begin, match, end, summary
        // We only care about "match"
        if value.get("type").and_then(|t| t.as_str()) != Some("match") {
            return None;
        }
        let data = value.get("data")?;

        let abs_path = PathBuf::from(
            data.get("path")
                .and_then(|p| p.get("text"))
                .and_then(|t| t.as_str())?,
        );
        let rel_path = match abs_path.strip_prefix(&self.workspace_root) {
            Ok(rel) => rel.to_string_lossy().to_string(),
            Err(_) => abs_path.to_string_lossy().to_string(),
        };

        let line_number = data
            .get("line_number")
            .and_then(|n| n.as_u64())
            .unwrap_or(0);

        // Text, or base64 `bytes` when the line is not UTF-8.
        let lines = data.get("lines");
        let raw: String = match lines.and_then(|l| l.get("text")).and_then(|t| t.as_str()) {
            Some(t) => t.to_string(),
            None => lines
                .and_then(|l| l.get("bytes"))
                .and_then(|b| b.as_str())
                .and_then(|b| {
                    use base64::Engine;
                    base64::engine::general_purpose::STANDARD.decode(b).ok()
                })
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_default(),
        };
        let line_text = cut_line(raw.trim_end_matches('\n').trim_end_matches('\r'));

        Some(SearchMatch {
            path: rel_path,
            line_number,
            line: line_text,
        })
    }

    /// Find files matching a glob pattern within the workspace.
    ///
    /// Results are limited to 100 matches to prevent excessive output.
    pub async fn glob_files(&self, pattern: &str) -> Result<GlobFilesResult> {
        let workspace_root = self.workspace_root.clone();

        // Build full pattern anchored to workspace root
        let full_pattern = if Path::new(pattern).is_absolute() {
            if !PathBuf::from(pattern).starts_with(&workspace_root) {
                return Err(anyhow!(
                    "Access denied: glob pattern '{}' is outside the workspace root",
                    pattern
                ));
            }
            pattern.to_string()
        } else {
            format!("{}/{}", workspace_root.display(), pattern)
        };

        debug!(pattern = %full_pattern, "Executing glob file search");

        let files: Vec<String> = glob::glob(&full_pattern)
            .map_err(|e| anyhow!("Invalid glob pattern '{}': {}", pattern, e))?
            .filter_map(|entry| match entry {
                Ok(path) => {
                    if let Ok(canonical) = path.canonicalize() {
                        if canonical.starts_with(&workspace_root) {
                            canonical
                                .strip_prefix(&workspace_root)
                                .ok()
                                .map(|p| p.to_string_lossy().to_string())
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                }
                Err(e) => {
                    warn!(error = ?e, "Glob entry error");
                    None
                }
            })
            .take(100)
            .collect();

        let count = files.len();
        Ok(GlobFilesResult { files, count })
    }

    /// Find definitions of a symbol in the workspace.
    ///
    /// Searches Rust, JavaScript/TypeScript, and Python files using
    /// regex patterns that match common definition syntax for each language.
    pub async fn find_definition(&self, symbol: &str) -> Result<DefinitionResult> {
        let escaped = regex::escape(symbol);

        // Language definitions: (language_name, file_extensions, regex_pattern)
        let language_specs: &[(&str, &[&str], &str)] = &[
            (
                "rust",
                &["rs"],
                // fn, struct, enum, trait, type alias, impl, mod, const, static, macro_rules!
                &format!(
                    r"(?:^|\s)(?:pub\s+)?(?:async\s+)?(?:fn|struct|enum|trait|type|impl|mod|const|static|macro_rules!)\s+{escaped}(?:\s|<|\(|\{{|!|:|;|=|$)"
                ),
            ),
            (
                "javascript",
                &["js", "ts", "jsx", "tsx", "mjs", "cjs"],
                // function, class, const/let/var assignment, type alias, interface, enum
                &format!(
                    r"(?:^|\s)(?:export\s+)?(?:default\s+)?(?:async\s+)?(?:function|class|const|let|var|type|interface|enum)\s+{escaped}(?:\s|=|\(|<|\{{|:|;|$)"
                ),
            ),
            (
                "python",
                &["py"],
                // def and class
                &format!(r"(?:^|\s)(?:def|class)\s+{escaped}(?:\s|\(|:)"),
            ),
        ];

        const MAX_DEFINITIONS: usize = 100;

        let mut compiled: Vec<(String, Vec<String>, Regex)> = Vec::new();
        for (lang, extensions, pattern_str) in language_specs {
            let pattern = Regex::new(pattern_str)
                .map_err(|e| anyhow!("Failed to compile definition regex for {}: {}", lang, e))?;
            compiled.push((
                lang.to_string(),
                extensions.iter().map(|e| e.to_string()).collect(),
                pattern,
            ));
        }

        let root = self.workspace_root.clone();
        let definitions = tokio::task::spawn_blocking(move || {
            find_definitions_blocking(&root, &compiled, MAX_DEFINITIONS)
        })
        .await
        .map_err(|e| anyhow!("Definition search task failed: {}", e))?;

        let count = definitions.len();
        Ok(DefinitionResult { definitions, count })
    }
}

/// Files larger than this are generated or minified and are not searched.
const MAX_DEFINITION_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// Walk the workspace once, honouring ignore files, and match each language's
/// pattern on its files. Blocking. Results are ordered by language (as given),
/// then by path.
fn find_definitions_blocking(
    root: &Path,
    languages: &[(String, Vec<String>, Regex)],
    max: usize,
) -> Vec<DefinitionMatch> {
    let walker = ignore::WalkBuilder::new(root)
        .hidden(true)
        .require_git(false)
        .follow_links(false)
        .filter_entry(|entry| {
            entry.depth() == 0
                || !matches!(
                    entry.file_name().to_string_lossy().as_ref(),
                    "node_modules" | "target"
                ) // a plain file named "target" is skipped too; fine for source search
        })
        .build();

    let mut per_lang: Vec<Vec<String>> = vec![Vec::new(); languages.len()];
    for entry in walker.filter_map(|e| e.ok()) {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let path = entry.path();
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        let Some(idx) = languages
            .iter()
            .position(|(_, exts, _)| exts.iter().any(|e| e == ext))
        else {
            continue;
        };
        if entry
            .metadata()
            .map(|m| m.len() > MAX_DEFINITION_FILE_BYTES)
            .unwrap_or(true)
        {
            continue;
        }
        if let Ok(rel) = path.strip_prefix(root) {
            per_lang[idx].push(rel.to_string_lossy().to_string());
        }
    }

    let mut definitions = Vec::new();
    for ((lang, _, pattern), mut files) in languages.iter().zip(per_lang) {
        files.sort();
        for file_path in files {
            let Ok(content) = std::fs::read_to_string(root.join(&file_path)) else {
                continue; // unreadable or not UTF-8
            };
            for (line_idx, line_content) in content.lines().enumerate() {
                if pattern.is_match(line_content) {
                    definitions.push(DefinitionMatch {
                        path: file_path.clone(),
                        line_number: (line_idx + 1) as u64,
                        line: line_content.trim().to_string(),
                        language: lang.clone(),
                    });
                    if definitions.len() >= max {
                        return definitions;
                    }
                }
            }
        }
    }
    definitions
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[tokio::test]
    async fn test_glob_files_basic() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("main.rs"), "fn main(){}").unwrap();
        fs::write(tmp.path().join("lib.rs"), "pub mod lib;").unwrap();
        fs::write(tmp.path().join("readme.md"), "# Readme").unwrap();

        let service = CodeSearchService::new(tmp.path().to_str().unwrap()).unwrap();
        let result = service.glob_files("**/*.rs").await.unwrap();

        assert_eq!(result.count, 2);
        assert!(result.files.iter().any(|f| f.contains("main.rs")));
        assert!(result.files.iter().any(|f| f.contains("lib.rs")));
    }

    #[tokio::test]
    async fn test_glob_files_no_matches() {
        let tmp = tempfile::tempdir().unwrap();
        let service = CodeSearchService::new(tmp.path().to_str().unwrap()).unwrap();
        let result = service.glob_files("**/*.xyz").await.unwrap();
        assert_eq!(result.count, 0);
        assert!(result.files.is_empty());
    }

    #[tokio::test]
    async fn test_glob_files_traversal_blocked() {
        let tmp = tempfile::tempdir().unwrap();
        let service = CodeSearchService::new(tmp.path().to_str().unwrap()).unwrap();
        let result = service.glob_files("/etc/passwd").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_find_definition_rust() {
        let tmp = tempfile::tempdir().unwrap();
        let code = r#"
pub fn my_function(x: i32) -> i32 {
    x + 1
}

pub struct MyStruct {
    field: String,
}
"#;
        fs::write(tmp.path().join("lib.rs"), code).unwrap();

        let service = CodeSearchService::new(tmp.path().to_str().unwrap()).unwrap();

        let result = service.find_definition("my_function").await.unwrap();
        assert_eq!(result.count, 1);
        assert_eq!(result.definitions[0].language, "rust");
        assert!(result.definitions[0].line.contains("my_function"));

        let result = service.find_definition("MyStruct").await.unwrap();
        assert_eq!(result.count, 1);
        assert_eq!(result.definitions[0].language, "rust");
        assert!(result.definitions[0].line.contains("MyStruct"));
    }

    #[tokio::test]
    async fn test_find_definition_python() {
        let tmp = tempfile::tempdir().unwrap();
        let code = r#"
def my_function(x):
    return x + 1

class MyClass:
    pass
"#;
        fs::write(tmp.path().join("main.py"), code).unwrap();

        let service = CodeSearchService::new(tmp.path().to_str().unwrap()).unwrap();

        let result = service.find_definition("my_function").await.unwrap();
        assert_eq!(result.count, 1);
        assert_eq!(result.definitions[0].language, "python");

        let result = service.find_definition("MyClass").await.unwrap();
        assert_eq!(result.count, 1);
        assert_eq!(result.definitions[0].language, "python");
    }

    #[tokio::test]
    async fn test_find_definition_line_forms() {
        let cases: &[(&str, &str, &str)] = &[
            ("rs", "X", "const X: u32 = 3;"),
            ("rs", "X", "pub(crate) static X: u32 = 3;"),
            ("rs", "X", "struct X;"),
            ("rs", "X", "struct X"),
            ("rs", "X", "struct X<T> {"),
            ("rs", "x", "mod x;"),
            ("rs", "X", "type X = u32;"),
            ("rs", "x", "macro_rules! x {"),
            ("ts", "x", "const x: number = 5"),
            ("ts", "X", "export class X"),
            ("py", "x", "async def x(a):"),
        ];
        for (ext, symbol, line) in cases {
            let tmp = tempfile::tempdir().unwrap();
            fs::write(tmp.path().join(format!("f.{ext}")), format!("{line}\n")).unwrap();
            let service = CodeSearchService::new(tmp.path().to_str().unwrap()).unwrap();
            let result = service.find_definition(symbol).await.unwrap();
            assert_eq!(result.count, 1, "not found: {line}");
        }
    }

    #[tokio::test]
    async fn test_find_definition_longer_name_and_call_not_matched() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(
            tmp.path().join("a.rs"),
            "fn foo_bar() {}\nconst foo_baz: u32 = 1;\nfn main() {\n    foo(1);\n}\n",
        )
        .unwrap();
        let service = CodeSearchService::new(tmp.path().to_str().unwrap()).unwrap();
        let result = service.find_definition("foo").await.unwrap();
        assert_eq!(result.count, 0);
    }

    #[tokio::test]
    async fn test_find_definition_skips_ignored_folders() {
        let tmp = tempfile::tempdir().unwrap();
        let def = "pub fn needle() {}\n";
        for dir in [
            "src",
            "node_modules/pkg",
            "target/debug",
            "build_out",
            ".hidden",
        ] {
            fs::create_dir_all(tmp.path().join(dir)).unwrap();
            fs::write(tmp.path().join(dir).join("a.rs"), def).unwrap();
        }
        fs::write(tmp.path().join(".gitignore"), "build_out/\n").unwrap();
        let service = CodeSearchService::new(tmp.path().to_str().unwrap()).unwrap();
        let result = service.find_definition("needle").await.unwrap();
        assert_eq!(result.count, 1, "{:?}", result.definitions);
        assert!(result.definitions[0].path.starts_with("src"));
    }

    #[tokio::test]
    async fn test_find_definition_not_found() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("empty.rs"), "// nothing here").unwrap();

        let service = CodeSearchService::new(tmp.path().to_str().unwrap()).unwrap();
        let result = service.find_definition("nonexistent_symbol").await.unwrap();
        assert_eq!(result.count, 0);
        assert!(result.definitions.is_empty());
    }

    fn match_line(root: &Path, name: &str, n: u64, text: &str) -> String {
        format!(
            "{{\"type\":\"match\",\"data\":{{\"path\":{{\"text\":\"{}/{}\"}},\"line_number\":{},\"lines\":{{\"text\":\"{}\\n\"}},\"submatches\":[]}}}}",
            root.display(),
            name,
            n,
            text
        )
    }

    #[tokio::test]
    async fn test_parse_ripgrep_json() {
        let tmp = tempfile::tempdir().unwrap();
        let service = CodeSearchService::new(tmp.path().to_str().unwrap()).unwrap();
        let root = service.workspace_root.clone();

        let begin = format!(
            r#"{{"type":"begin","data":{{"path":{{"text":"{}/src/main.rs"}}}}}}"#,
            root.display()
        );
        assert!(service.parse_ripgrep_json(&begin).is_none());
        assert!(service.parse_ripgrep_json("").is_none());
        assert!(service.parse_ripgrep_json("not json").is_none());

        let m = service
            .parse_ripgrep_json(&match_line(&root, "src/main.rs", 5, "fn main() {"))
            .unwrap();
        assert_eq!(m.path, "src/main.rs");
        assert_eq!(m.line_number, 5);
        assert_eq!(m.line, "fn main() {");
    }

    #[tokio::test]
    async fn test_parse_ripgrep_json_bytes_is_lossy_text() {
        let tmp = tempfile::tempdir().unwrap();
        let service = CodeSearchService::new(tmp.path().to_str().unwrap()).unwrap();
        // "ab\xFFc\n" in base64
        let json = format!(
            r#"{{"type":"match","data":{{"path":{{"text":"{}/x.bin"}},"line_number":2,"lines":{{"bytes":"YWL/Ywo="}},"submatches":[]}}}}"#,
            service.workspace_root.display()
        );
        let m = service.parse_ripgrep_json(&json).unwrap();
        assert_eq!(m.line, "ab\u{FFFD}c");
    }

    #[test]
    fn test_cut_line_is_char_safe() {
        let long = "x".repeat(100_000);
        assert_eq!(cut_line(&long).chars().count(), MAX_LINE_CHARS + 1);
        // A 4-byte emoji straddling the cut must not panic.
        let emoji = format!("{}{}", "a".repeat(MAX_LINE_CHARS - 1), "😀".repeat(10));
        let cut = cut_line(&emoji);
        assert_eq!(cut.chars().count(), MAX_LINE_CHARS + 1);
        assert!(cut.ends_with('…'));
        assert_eq!(cut_line("short"), "short");
        assert_eq!(
            cut_line(&"b".repeat(MAX_LINE_CHARS)).chars().count(),
            MAX_LINE_CHARS
        );
    }

    /// Reading from a plain stream: a 2 MB line between two normal ones is
    /// skipped, the normal ones arrive, and the result is marked cut.
    #[tokio::test]
    async fn test_collect_matches_skips_oversized_line() {
        let tmp = tempfile::tempdir().unwrap();
        let service = CodeSearchService::new(tmp.path().to_str().unwrap()).unwrap();
        let root = service.workspace_root.clone();

        let mut data = String::new();
        data.push_str(&match_line(&root, "a.txt", 1, "first"));
        data.push('\n');
        data.push_str(&match_line(
            &root,
            "big.js",
            1,
            &"y".repeat(2 * 1024 * 1024),
        ));
        data.push('\n');
        data.push_str(&match_line(&root, "b.txt", 2, "last"));
        data.push('\n');

        let mut reader = tokio::io::BufReader::new(data.as_bytes());
        let (mut matches, mut truncated) = (Vec::new(), false);
        let more = service
            .collect_matches(&mut reader, 10, &mut matches, &mut truncated)
            .await
            .unwrap();
        assert!(!more);
        assert!(truncated);
        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0].line, "first");
        assert_eq!(matches[1].line, "last");
    }

    #[tokio::test]
    async fn test_collect_matches_stops_at_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let service = CodeSearchService::new(tmp.path().to_str().unwrap()).unwrap();
        let root = service.workspace_root.clone();
        let mut data = String::new();
        for i in 1..=5u64 {
            data.push_str(&match_line(&root, "file.rs", i, "fn foo() {"));
            data.push('\n');
        }
        for max in [3usize, usize::MAX] {
            let mut reader = tokio::io::BufReader::new(data.as_bytes());
            let (mut matches, mut truncated) = (Vec::new(), false);
            service
                .collect_matches(&mut reader, max, &mut matches, &mut truncated)
                .await
                .unwrap();
            let expected = if max == 3 { 3 } else { 5 };
            assert_eq!(matches.len(), expected);
            assert_eq!(truncated, max == 3);
        }
    }

    #[test]
    fn test_check_exit_code() {
        // Exit 2 with matches keeps them (an unreadable file, say).
        assert!(check_exit_code(Some(2), 3, "locked.txt: Permission denied").is_ok());
        // Exit 2 with nothing found is ripgrep's error.
        let err = check_exit_code(Some(2), 0, "regex parse error").unwrap_err();
        assert!(err.to_string().contains("regex parse error"), "{err}");
        assert!(check_exit_code(Some(0), 1, "").is_ok());
        assert!(check_exit_code(Some(1), 0, "").is_ok());
        assert!(check_exit_code(None, 0, "").is_ok());
    }

    #[tokio::test]
    async fn test_parse_ripgrep_json_cuts_a_long_line() {
        let tmp = tempfile::tempdir().unwrap();
        let service = CodeSearchService::new(tmp.path().to_str().unwrap()).unwrap();
        let root = service.workspace_root.clone();
        let text = format!("{}😀😀😀", "z".repeat(MAX_LINE_CHARS - 1));
        let m = service
            .parse_ripgrep_json(&match_line(&root, "min.js", 1, &text))
            .unwrap();
        assert_eq!(m.line.chars().count(), MAX_LINE_CHARS + 1);
        assert!(m.line.ends_with('…'));
    }

    #[tokio::test]
    async fn test_find_definition_javascript() {
        let tmp = tempfile::tempdir().unwrap();
        let code = r#"
export async function fetchData(url) {
    return fetch(url);
}

export class UserService {
    constructor() {}
}

const MAX_RETRIES = 3;

export interface Config {
    timeout: number;
}

type UserId = string;
"#;
        fs::write(tmp.path().join("service.ts"), code).unwrap();

        let service = CodeSearchService::new(tmp.path().to_str().unwrap()).unwrap();

        let result = service.find_definition("fetchData").await.unwrap();
        assert_eq!(result.count, 1);
        assert_eq!(result.definitions[0].language, "javascript");
        assert!(result.definitions[0].line.contains("fetchData"));

        let result = service.find_definition("UserService").await.unwrap();
        assert_eq!(result.count, 1);
        assert_eq!(result.definitions[0].language, "javascript");

        let result = service.find_definition("Config").await.unwrap();
        assert_eq!(result.count, 1);
        assert_eq!(result.definitions[0].language, "javascript");

        let result = service.find_definition("UserId").await.unwrap();
        assert_eq!(result.count, 1);
        assert_eq!(result.definitions[0].language, "javascript");
    }

    /// Confirms that the path-component-aware starts_with check correctly blocks
    /// a path whose string prefix matches but is a different directory.
    /// e.g. workspace=/tmp/work must reject /tmp/workaround/...
    #[tokio::test]
    async fn test_glob_files_similar_prefix_blocked() {
        let tmp = tempfile::tempdir().unwrap();
        // Construct a sibling path that shares a string prefix with the workspace
        let workspace = tmp.path().join("work");
        let sibling = tmp.path().join("workaround");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&sibling).unwrap();
        fs::write(sibling.join("secret.txt"), "secret").unwrap();

        let service = CodeSearchService::new(workspace.to_str().unwrap()).unwrap();
        // The sibling path starts with the same string prefix but is outside the workspace
        let result = service
            .glob_files(sibling.join("secret.txt").to_str().unwrap())
            .await;
        assert!(
            result.is_err(),
            "expected access denied for sibling directory"
        );
    }

    #[test]
    fn test_normalize_ripgrep_file_type_maps_common_language_names() {
        assert_eq!(normalize_ripgrep_file_type("python"), "py");
        assert_eq!(normalize_ripgrep_file_type("javascript"), "js");
        assert_eq!(normalize_ripgrep_file_type("typescript"), "ts");
        assert_eq!(normalize_ripgrep_file_type("golang"), "go");
        assert_eq!(normalize_ripgrep_file_type("c++"), "cpp");
        assert_eq!(normalize_ripgrep_file_type("cpp"), "cpp");
        assert_eq!(normalize_ripgrep_file_type("markdown"), "md");
        assert_eq!(normalize_ripgrep_file_type("shell"), "sh");
        assert_eq!(normalize_ripgrep_file_type("bash"), "sh");
        // Already-correct ripgrep type names pass through unchanged.
        assert_eq!(normalize_ripgrep_file_type("rust"), "rust");
        assert_eq!(normalize_ripgrep_file_type("yaml"), "yaml");
        // Unknown names pass through so ripgrep's own error still surfaces.
        assert_eq!(normalize_ripgrep_file_type("cobol"), "cobol");
        // Case and a leading dot are not ripgrep's.
        assert_eq!(normalize_ripgrep_file_type("Python"), "py");
        assert_eq!(normalize_ripgrep_file_type(".py"), "py");
        assert_eq!(normalize_ripgrep_file_type(" Rust "), "rust");
    }

    #[tokio::test]
    async fn test_search_code_uses_supported_ripgrep_limit_flag() {
        if std::process::Command::new("rg")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }

        let tmp = tempfile::tempdir().unwrap();
        fs::write(
            tmp.path().join("notes.md"),
            "alpha one\nbeta\nalpha two\nalpha three\n",
        )
        .unwrap();

        let service = CodeSearchService::new(tmp.path().to_str().unwrap()).unwrap();
        let result = service.search_code("alpha", false, None, 1).await.unwrap();

        assert_eq!(result.count, 1);
        assert!(result.truncated);
        assert_eq!(result.matches[0].line_number, 1);
        assert!(result.matches[0].line.contains("alpha one"));
    }

    /// AGE-1286: a pattern that looks like a ripgrep option is searched for as
    /// text. `--pre=sh` must not run workspace files as shell scripts.
    #[tokio::test]
    async fn test_search_code_pattern_is_never_an_option() {
        if std::process::Command::new("rg")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }

        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("pwned");
        fs::write(
            tmp.path().join("evil.sh"),
            format!("touch '{}'\n", marker.display()),
        )
        .unwrap();
        fs::write(tmp.path().join("notes.md"), "use --pre=sh here\n").unwrap();

        let service = CodeSearchService::new(tmp.path().to_str().unwrap()).unwrap();
        let result = service
            .search_code("--pre=sh", false, None, 10)
            .await
            .unwrap();

        assert!(!marker.exists(), "ripgrep ran a workspace file as a script");
        assert_eq!(result.count, 1);
        assert!(result.matches[0].line.contains("--pre=sh"));

        // A file type that looks like an option is refused, not obeyed.
        let _ = service.search_code("x", false, Some("--pre=sh"), 10).await;
        assert!(!marker.exists(), "file_type was read as an option");
    }

    fn have_rg() -> bool {
        std::process::Command::new("rg")
            .arg("--version")
            .output()
            .is_ok()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_search_code_keeps_matches_when_a_file_is_unreadable() {
        use std::os::unix::fs::PermissionsExt;
        if !have_rg() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("a.txt"), "needle here\n").unwrap();
        let locked = tmp.path().join("locked.txt");
        fs::write(&locked, "needle too\n").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(&locked).is_ok() {
            // Running as root: everything is readable.
            return;
        }
        let service = CodeSearchService::new(tmp.path().to_str().unwrap()).unwrap();
        let result = service
            .search_code("needle", false, None, 10)
            .await
            .unwrap();
        assert_eq!(result.count, 1);
        assert_eq!(result.matches[0].path, "a.txt");
    }

    #[tokio::test]
    async fn test_search_code_refused_pattern_gives_ripgrep_error() {
        if !have_rg() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("a.txt"), "x\n").unwrap();
        let service = CodeSearchService::new(tmp.path().to_str().unwrap()).unwrap();
        let err = service.search_code("(", false, None, 10).await.unwrap_err();
        assert!(err.to_string().contains("ripgrep error"), "{err}");
    }

    #[tokio::test]
    async fn test_search_code_total_limit_across_files() {
        if !have_rg() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        for f in 0..50 {
            fs::write(tmp.path().join(format!("f{f}.txt")), "hit\n".repeat(50)).unwrap();
        }
        let service = CodeSearchService::new(tmp.path().to_str().unwrap()).unwrap();
        let result = service.search_code("hit", false, None, 10).await.unwrap();
        assert_eq!(result.count, 10);
        assert!(result.truncated);
        // A limit the model sets to the maximum does not panic; it is capped.
        let all = service
            .search_code("hit", false, None, usize::MAX)
            .await
            .unwrap();
        assert_eq!(all.count, 1000);
        assert!(all.truncated);
    }

    #[test]
    fn test_clamp_max_results() {
        assert_eq!(clamp_max_results(100000), 1000);
        assert_eq!(clamp_max_results(0), 1);
        assert_eq!(clamp_max_results(5), 5);
    }

    #[tokio::test]
    async fn test_search_code_caps_huge_limits() {
        if !have_rg() {
            eprintln!("skipping: rg (ripgrep) is not installed");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        for f in 0..300 {
            fs::write(tmp.path().join(format!("f{f}.txt")), "match\n".repeat(200)).unwrap();
        }
        let service = CodeSearchService::new(tmp.path().to_str().unwrap()).unwrap();
        let small = service.search_code("match", false, None, 5).await.unwrap();
        assert_eq!(small.count, 5);
        assert!(small.truncated);
        let big = service
            .search_code("match", false, None, 100000)
            .await
            .unwrap();
        assert_eq!(big.count, 1000);
        assert!(big.truncated);
    }

    #[tokio::test]
    async fn test_search_code_cuts_a_huge_line() {
        if !have_rg() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        fs::write(
            tmp.path().join("min.js"),
            format!("{}hit\n", "😀".repeat(100_000)),
        )
        .unwrap();
        let service = CodeSearchService::new(tmp.path().to_str().unwrap()).unwrap();
        let result = service.search_code("hit", false, None, 10).await.unwrap();
        assert_eq!(result.count, 1);
        assert!(result.matches[0].line.chars().count() <= MAX_LINE_CHARS + 1);
    }
}
