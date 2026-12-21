use anyhow::{Result, anyhow};
use regex::Regex;
use serde::Serialize;
use std::path::{Path, PathBuf};
use tracing::{debug, warn};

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

/// Service for code search and navigation operations.
///
/// Provides full-text search via ripgrep, glob-based file finding,
/// and regex-based symbol definition lookup. All operations are
/// restricted to the workspace root for security.
pub struct CodeSearchService {
    workspace_root: PathBuf,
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
        // Request one extra match so we can detect truncation without a separate pass.
        let rg_limit = max_results + 1;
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

        let output = chatty_guard::process::async_command("rg")
            .args(&args)
            .output()
            .await
            .map_err(|e| {
                anyhow!(
                    "Failed to run ripgrep: {}. Ensure 'rg' (ripgrep) is installed.",
                    e
                )
            })?;

        // ripgrep exits with 0 (matches), 1 (no matches), or 2+ (error)
        if let Some(code) = output.status.code()
            && code >= 2
        {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(anyhow!("ripgrep error: {}", stderr.trim()));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut matches = self.parse_ripgrep_json(&stdout);

        let truncated = matches.len() > max_results;
        if truncated {
            matches.truncate(max_results);
        }

        let count = matches.len();
        Ok(SearchResult {
            matches,
            count,
            truncated,
        })
    }

    /// Parse the JSON output from `rg --json` into `SearchMatch` structs.
    fn parse_ripgrep_json(&self, json_output: &str) -> Vec<SearchMatch> {
        let mut matches = Vec::new();

        for line in json_output.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }

            let value: serde_json::Value = match serde_json::from_str(line) {
                Ok(v) => v,
                Err(e) => {
                    warn!(error = ?e, "Failed to parse ripgrep JSON line");
                    continue;
                }
            };

            // ripgrep --json emits multiple message types: begin, match, end, summary
            // We only care about "match"
            if value.get("type").and_then(|t| t.as_str()) != Some("match") {
                continue;
            }

            let data = match value.get("data") {
                Some(d) => d,
                None => continue,
            };

            // Extract file path
            let abs_path = data
                .get("path")
                .and_then(|p| p.get("text"))
                .and_then(|t| t.as_str())
                .map(PathBuf::from);

            let rel_path = match abs_path {
                Some(p) => {
                    if let Ok(rel) = p.strip_prefix(&self.workspace_root) {
                        rel.to_string_lossy().to_string()
                    } else {
                        p.to_string_lossy().to_string()
                    }
                }
                None => continue,
            };

            // Extract line number
            let line_number = data
                .get("line_number")
                .and_then(|n| n.as_u64())
                .unwrap_or(0);

            // Extract matching line text, strip trailing newline
            let line_text = data
                .get("lines")
                .and_then(|l| l.get("text"))
                .and_then(|t| t.as_str())
                .unwrap_or("")
                .trim_end_matches('\n')
                .trim_end_matches('\r')
                .to_string();

            matches.push(SearchMatch {
                path: rel_path,
                line_number,
                line: line_text,
            });
        }

        matches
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

    #[tokio::test]
    async fn test_parse_ripgrep_json() {
        let tmp = tempfile::tempdir().unwrap();
        let service = CodeSearchService::new(tmp.path().to_str().unwrap()).unwrap();

        // Simulate ripgrep JSON output
        let json = format!(
            r#"{{"type":"begin","data":{{"path":{{"text":"{}/src/main.rs"}}}}}}
{{"type":"match","data":{{"path":{{"text":"{}/src/main.rs"}},"line_number":5,"lines":{{"text":"fn main() {{\n"}},"submatches":[]}}}}
{{"type":"end","data":{{"path":{{"text":"{}/src/main.rs"}},"binary_offset":null,"stats":{{}}}}}}
{{"type":"summary","data":{{"elapsed_total":{{"secs":0,"nanos":0,"human":"0s"}},"stats":{{}}}}}}
"#,
            tmp.path().display(),
            tmp.path().display(),
            tmp.path().display()
        );

        let matches = service.parse_ripgrep_json(&json);
        assert_eq!(matches.len(), 1);
        assert!(matches[0].path.contains("main.rs"));
        assert_eq!(matches[0].line_number, 5);
        assert!(matches[0].line.contains("fn main"));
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

    /// parse_ripgrep_json: verifies truncation flag and exact result count.
    /// We test this at the parse layer since we can't guarantee rg is installed in CI.
    #[tokio::test]
    async fn test_parse_ripgrep_json_truncation() {
        let tmp = tempfile::tempdir().unwrap();
        let service = CodeSearchService::new(tmp.path().to_str().unwrap()).unwrap();

        // Build 5 synthetic match lines for a max_results of 3
        let mut json = String::new();
        for i in 1..=5u64 {
            json.push_str(&format!(
                r#"{{"type":"match","data":{{"path":{{"text":"{}/file.rs"}},"line_number":{},"lines":{{"text":"fn foo() {{\n"}},"submatches":[]}}}}
"#,
                tmp.path().display(),
                i
            ));
        }

        let max_results = 3;
        let mut matches = service.parse_ripgrep_json(&json);
        let truncated = matches.len() > max_results;
        if truncated {
            matches.truncate(max_results);
        }

        assert!(truncated, "expected truncated=true");
        assert_eq!(matches.len(), max_results);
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
}
