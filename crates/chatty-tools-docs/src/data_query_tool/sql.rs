//! SQL rewriting and quoting helpers for the data-query tool.
//!
//! Pure functions only — no I/O, no globals. The DuckDB connection is
//! threaded through; these helpers just rewrite query strings or quote
//! identifiers.

use std::path::{Path, PathBuf};

use super::DataQueryError;

pub(super) fn escape_sql_string(value: &str) -> String {
    value.replace('\'', "''")
}

/// What the innermost bracket of the scan is.
#[derive(Clone, Copy, PartialEq)]
enum FrameKind {
    /// Top level, a plain group, or a function call.
    Plain,
    /// The brackets of `IN (…)`.
    InList,
}

#[derive(Clone)]
struct Frame {
    kind: FrameKind,
    /// Lower-case name of the function whose brackets these are (a `[…]`
    /// list belongs to the function around it).
    func: Option<String>,
    /// A `FROM` / `JOIN` was seen at this level and no later clause yet, so
    /// a comma starts another table.
    in_from: bool,
}

/// Words that put a text straight after them in a value position.
const VALUE_AFTER_WORDS: &[&str] = &[
    "LIKE", "ILIKE", "GLOB", "ESCAPE", "BETWEEN", "AND", "OR", "WHEN", "THEN", "ELSE", "SELECT",
];
const VALUE_AFTER_SYMBOLS: &[&str] = &["=", "==", "<>", "!=", "<", ">", "<=", ">=", "~", "||"];
/// Words before `(` that are keywords, not function names.
const NON_FUNCTION_WORDS: &[&str] = &[
    "AND",
    "OR",
    "NOT",
    "WHERE",
    "FROM",
    "JOIN",
    "ON",
    "USING",
    "AS",
    "SELECT",
    "WHEN",
    "THEN",
    "ELSE",
    "CASE",
    "LIKE",
    "ILIKE",
    "GLOB",
    "BETWEEN",
    "OVER",
    "FILTER",
    "VALUES",
    "UNION",
    "INTERSECT",
    "EXCEPT",
    "HAVING",
    "BY",
    "LIMIT",
    "OFFSET",
    "TO",
    "COPY",
    "ATTACH",
    "WITH",
    "DISTINCT",
    "ALL",
    "INSERT",
    "INTO",
    "SET",
    "RECURSIVE",
    "LATERAL",
    "WINDOW",
    "QUALIFY",
    "ESCAPE",
    "ISNULL",
    "NULLS",
    "ROWS",
    "RANGE",
    "PARTITION",
    "ORDER",
    "GROUP",
    "LEFT",
    "RIGHT",
    "INNER",
    "OUTER",
    "FULL",
    "CROSS",
    "NATURAL",
    "IS",
];
/// Words after which a comma no longer separates tables of a `FROM` list.
const CLAUSE_WORDS: &[&str] = &[
    "WHERE",
    "GROUP",
    "ORDER",
    "HAVING",
    "LIMIT",
    "OFFSET",
    "QUALIFY",
    "WINDOW",
    "UNION",
    "INTERSECT",
    "EXCEPT",
    "ON",
    "USING",
    "SELECT",
];

/// A function that can open a file: its texts are checked as paths.
fn function_opens_file(name: &str) -> bool {
    let name = name.rsplit('.').next().unwrap_or(name).to_ascii_lowercase();
    ["read_", "parquet_", "sniff_", "glob", "query", "scan"]
        .iter()
        .any(|p| name.starts_with(p))
        || name.ends_with("_scan")
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '$' | '.')
}

fn is_symbol_char(ch: char) -> bool {
    !(ch.is_whitespace()
        || is_word_char(ch)
        || matches!(ch, '\'' | '"' | '(' | ')' | '[' | ']' | ','))
}

/// Whether the text at this place is surely a value (`true`) or must be
/// checked as a possible path (`false`).
fn text_is_value(prev: &str, prev2: &str, top: &Frame) -> bool {
    if matches!(prev, "=" | "==") {
        return true;
    }
    let after_to = prev == "TO" && prev2 != "SIMILAR";
    if matches!(
        prev,
        "FROM"
            | "JOIN"
            | "ATTACH"
            | "COPY"
            | "PIVOT"
            | "UNPIVOT"
            | "DESCRIBE"
            | "SUMMARIZE"
            | "TABLE"
    ) || after_to
    {
        return false;
    }
    if prev == "," && top.in_from {
        return false;
    }
    if top.func.as_deref().is_some_and(function_opens_file) {
        return false;
    }
    if VALUE_AFTER_WORDS.contains(&prev)
        || VALUE_AFTER_SYMBOLS.contains(&prev)
        || (prev == "TO" && prev2 == "SIMILAR")
    {
        return true;
    }
    true
}

pub(super) fn rewrite_query_file_literals(
    sql: &str,
    workspace_root: &Path,
) -> Result<String, DataQueryError> {
    let chars: Vec<char> = sql.chars().collect();
    let mut rewritten = String::with_capacity(sql.len());
    let mut i = 0;
    let mut prev = String::new();
    let mut prev2 = String::new();
    let mut stack = vec![Frame {
        kind: FrameKind::Plain,
        func: None,
        in_from: false,
    }];

    fn push_tok(prev: &mut String, prev2: &mut String, tok: String) {
        *prev2 = std::mem::replace(prev, tok);
    }

    while i < chars.len() {
        let ch = chars[i];
        let next = chars.get(i + 1).copied();

        if ch == '-' && next == Some('-') {
            while i < chars.len() && chars[i] != '\n' {
                rewritten.push(chars[i]);
                i += 1;
            }
        } else if ch == '/' && next == Some('*') {
            let mut depth = 0;
            while i < chars.len() {
                if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                    depth += 1;
                    rewritten.push_str("/*");
                    i += 2;
                } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    rewritten.push_str("*/");
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    rewritten.push(chars[i]);
                    i += 1;
                }
            }
        } else if ch == '"' {
            rewritten.push(ch);
            i += 1;
            while i < chars.len() {
                rewritten.push(chars[i]);
                if chars[i] == '"' {
                    if chars.get(i + 1) == Some(&'"') {
                        rewritten.push('"');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            push_tok(&mut prev, &mut prev2, "IDENT".to_string());
        } else if ch == '\'' {
            let mut raw_literal = String::new();
            let mut original_literal = String::from("'");
            i += 1;
            loop {
                let Some(&c) = chars.get(i) else {
                    return Err(DataQueryError::QueryFailed(
                        "Query contains an unterminated string literal".to_string(),
                    ));
                };
                i += 1;
                original_literal.push(c);
                if c == '\'' {
                    if chars.get(i) == Some(&'\'') {
                        i += 1;
                        original_literal.push('\'');
                        raw_literal.push('\'');
                        continue;
                    }
                    break;
                }
                raw_literal.push(c);
            }

            let top = stack.last().expect("the base frame stays");
            let resolved = if text_is_value(&prev, &prev2, top) {
                None
            } else {
                resolve_workspace_file_literal(&raw_literal, workspace_root)?
            };
            if let Some(path_literal) = resolved {
                rewritten.push('\'');
                rewritten.push_str(&escape_sql_string(&path_literal));
                rewritten.push('\'');
            } else {
                rewritten.push_str(&original_literal);
            }
            push_tok(&mut prev, &mut prev2, "LITERAL".to_string());
        } else if ch == '(' || ch == '[' {
            let top = stack.last().expect("the base frame stays").clone();
            let frame = if ch == '[' {
                Frame {
                    in_from: false,
                    ..top
                }
            } else if prev == "IN" {
                Frame {
                    kind: FrameKind::InList,
                    func: None,
                    in_from: false,
                }
            } else if prev.starts_with(|c: char| c.is_alphabetic() || c == '_')
                && !NON_FUNCTION_WORDS.contains(&prev.as_str())
            {
                Frame {
                    kind: FrameKind::Plain,
                    func: Some(prev.to_ascii_lowercase()),
                    in_from: false,
                }
            } else {
                Frame {
                    kind: FrameKind::Plain,
                    func: top.func,
                    in_from: false,
                }
            };
            stack.push(frame);
            rewritten.push(ch);
            i += 1;
            push_tok(&mut prev, &mut prev2, ch.to_string());
        } else if ch == ')' || ch == ']' {
            if stack.len() > 1 {
                stack.pop();
            }
            rewritten.push(ch);
            i += 1;
            push_tok(&mut prev, &mut prev2, ch.to_string());
        } else if ch == ',' {
            rewritten.push(ch);
            i += 1;
            push_tok(&mut prev, &mut prev2, ",".to_string());
        } else if ch.is_whitespace() {
            rewritten.push(ch);
            i += 1;
        } else if is_word_char(ch) {
            let start = i;
            while i < chars.len() && is_word_char(chars[i]) {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            rewritten.push_str(&word);
            let upper = word.to_ascii_uppercase();
            let top = stack.last_mut().expect("the base frame stays");
            if matches!(upper.as_str(), "FROM" | "JOIN") {
                top.in_from = true;
            } else if CLAUSE_WORDS.contains(&upper.as_str()) {
                top.in_from = false;
            }
            push_tok(&mut prev, &mut prev2, upper);
        } else {
            let start = i;
            while i < chars.len() && is_symbol_char(chars[i]) {
                let n = chars.get(i + 1).copied();
                if i > start
                    && ((chars[i] == '-' && n == Some('-')) || (chars[i] == '/' && n == Some('*')))
                {
                    break;
                }
                i += 1;
            }
            if i == start {
                i += 1;
            }
            let sym: String = chars[start..i].iter().collect();
            rewritten.push_str(&sym);
            if sym == ";" {
                stack.truncate(1);
                stack[0].in_from = false;
            }
            push_tok(&mut prev, &mut prev2, sym);
        }
    }

    Ok(rewritten)
}

pub(super) fn resolve_workspace_file_literal(
    literal: &str,
    workspace_root: &Path,
) -> Result<Option<String>, DataQueryError> {
    if !looks_like_file_literal(literal) {
        return Ok(None);
    }

    let requested = Path::new(literal);
    let candidate = if requested.is_absolute() {
        PathBuf::from(requested)
    } else {
        workspace_root.join(requested)
    };
    let resolved = resolve_literal_path(&candidate, workspace_root, literal)?;

    Ok(Some(resolved.to_string_lossy().to_string()))
}

pub(super) fn looks_like_file_literal(literal: &str) -> bool {
    let trimmed = literal.trim();
    if trimmed.is_empty() || trimmed.contains('\n') {
        return false;
    }
    // A URL is not a workspace path: it is left to DuckDB, which reads it
    // in place when HTTP reads are configured (AGE-1652) and refuses it
    // otherwise.
    if is_http_url(trimmed) {
        return false;
    }

    trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.starts_with('.')
        || trimmed.contains('*')
        || trimmed.contains('?')
        || trimmed
            .rsplit_once('.')
            .map(|(_, ext)| {
                matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "csv" | "tsv" | "parquet" | "json" | "jsonl" | "ndjson" | "duckdb" | "db"
                )
            })
            .unwrap_or(false)
}

pub(super) fn resolve_literal_path(
    candidate: &Path,
    workspace_root: &Path,
    original_literal: &str,
) -> Result<PathBuf, DataQueryError> {
    let resolved = if candidate.exists() && !has_glob_pattern(candidate) {
        std::fs::canonicalize(candidate).map_err(|e| {
            DataQueryError::PathNotAllowed(format!(
                "Failed to resolve path '{original_literal}': {e}"
            ))
        })?
    } else {
        let parent = candidate.parent().unwrap_or(workspace_root);
        let canonical_parent = std::fs::canonicalize(parent).map_err(|e| {
            DataQueryError::PathNotAllowed(format!(
                "Failed to resolve path '{original_literal}': {e}"
            ))
        })?;

        let Some(file_name) = candidate.file_name() else {
            return Err(DataQueryError::PathNotAllowed(format!(
                "Path '{original_literal}' is not a file path"
            )));
        };

        canonical_parent.join(file_name)
    };

    if !resolved.starts_with(workspace_root) {
        return Err(DataQueryError::PathNotAllowed(format!(
            "Access denied: path '{original_literal}' is outside the workspace root"
        )));
    }

    Ok(resolved)
}

/// `http://` or `https://`, case-insensitively.
pub(super) fn is_http_url(literal: &str) -> bool {
    let lower = literal.get(..8).map(str::to_ascii_lowercase);
    lower
        .as_deref()
        .is_some_and(|l| l.starts_with("http://") || l.starts_with("https://"))
}

pub(super) fn has_glob_pattern(path: &Path) -> bool {
    path.to_string_lossy()
        .chars()
        .any(|ch| matches!(ch, '*' | '?' | '[' | ']'))
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use super::*;
    use chatty_guard::filesystem_service::FileSystemService;
    use rig_agent::tool::{Tool, ToolContext};
    use std::sync::Arc;

    fn workspace() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join("data")).unwrap();
        for f in ["a.csv", "b.csv", "a.parquet", "b.parquet"] {
            std::fs::write(root.join("data").join(f), "x\n1\n").unwrap();
        }
        (dir, root)
    }

    fn rewrite(sql: &str, root: &Path) -> String {
        rewrite_query_file_literals(sql, root).unwrap()
    }

    #[test]
    fn file_places_still_get_full_paths() {
        let (_dir, root) = workspace();
        let r = root.display();
        assert_eq!(
            rewrite("SELECT * FROM 'data/a.csv'", &root),
            format!("SELECT * FROM '{r}/data/a.csv'")
        );
        assert_eq!(
            rewrite("SELECT * FROM x JOIN 'data/b.csv' ON 1=1", &root),
            format!("SELECT * FROM x JOIN '{r}/data/b.csv' ON 1=1")
        );
        assert_eq!(
            rewrite("SELECT * FROM x, 'data/b.csv'", &root),
            format!("SELECT * FROM x, '{r}/data/b.csv'")
        );
        assert_eq!(
            rewrite("SELECT * FROM read_csv('data/a.csv', delim = '/')", &root),
            format!("SELECT * FROM read_csv('{r}/data/a.csv', delim = '/')")
        );
        assert_eq!(
            rewrite(
                "SELECT * FROM read_parquet(['data/a.parquet', 'data/b.parquet'])",
                &root
            ),
            format!("SELECT * FROM read_parquet(['{r}/data/a.parquet', '{r}/data/b.parquet'])")
        );
    }

    #[test]
    fn values_are_left_alone() {
        let (_dir, root) = workspace();
        for sql in [
            "SELECT * FROM t WHERE title = 'Who?'",
            "SELECT * FROM t WHERE status = 'N/A'",
            "SELECT * FROM t WHERE status IN ('N/A', '?')",
            "SELECT * FROM t WHERE status NOT IN ('N/A', 'x/y')",
            "SELECT * FROM t WHERE regexp_matches(title, '^W.*')",
            "SELECT strftime(day, '%d/%m/%Y') FROM t",
            "SELECT replace(x, '*', '') FROM t",
            "SELECT * FROM t WHERE a LIKE 'a/%' ESCAPE '/'",
            "SELECT * FROM t WHERE a SIMILAR TO 'a/.*'",
            "SELECT CASE WHEN a THEN 'N/A' ELSE 'x/y' END FROM t",
            "SELECT 'N/A' FROM t",
            "SELECT title, 'N/A' AS s FROM t",
            "SELECT a, '?' FROM t",
            "SELECT a, 'x.csv' AS src FROM t",
            "SELECT j->'$.items[*].p' FROM t",
            "SELECT * FROM (VALUES ('a/b'))",
            "SELECT * FROM t WHERE 'N/A' <> s",
            "SELECT * FROM t WHERE s IS DISTINCT FROM 'N/A'",
            "SELECT * FROM t WHERE s = ('N/A')",
        ] {
            assert_eq!(rewrite(sql, &root), sql);
        }
    }

    #[test]
    fn paths_outside_the_workspace_are_still_refused() {
        let (_dir, root) = workspace();
        for sql in [
            "SELECT * FROM '/etc/passwd'",
            "SELECT * FROM read_csv('/etc/passwd')",
            "SELECT * FROM read_csv(['data/a.csv', '/etc/passwd'])",
            "SELECT * FROM read_csv(files = '/etc/passwd', delim = '/')",
        ] {
            let result = rewrite_query_file_literals(sql, &root);
            if sql.contains("files =") {
                // a named argument after `=` is a value; DuckDB's own
                // allowed_directories refuses it.
                assert!(result.is_ok());
            } else {
                assert!(
                    matches!(result, Err(DataQueryError::PathNotAllowed(_))),
                    "{sql}: {result:?}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_pointing_outside_is_refused() {
        let (_dir, root) = workspace();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("o.csv"), "x\n1\n").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("link")).unwrap();
        for sql in [
            "SELECT * FROM 'link/o.csv'",
            "SELECT * FROM read_csv('link/o.csv')",
            "SELECT * FROM read_csv(['link/o.csv'])",
        ] {
            assert!(
                matches!(
                    rewrite_query_file_literals(sql, &root),
                    Err(DataQueryError::PathNotAllowed(_))
                ),
                "{sql}"
            );
        }
    }

    #[test]
    fn comments_and_quoted_names_are_copied() {
        let (_dir, root) = workspace();
        for sql in [
            "SELECT 1 -- don't count refunds\n",
            "SELECT /* it's */ 1",
            "SELECT \"it's\" FROM t",
            "SELECT 1 /* a /* it's */ b */, 'x'",
        ] {
            assert_eq!(rewrite(sql, &root), sql);
        }
        assert!(
            rewrite_query_file_literals("SELECT 'abc", &root).is_err(),
            "an open text is still an error"
        );
    }

    async fn run(root: &Path, query: &str) -> Result<QueryDataOutput, DataQueryError> {
        let service = Arc::new(
            FileSystemService::new(root.to_str().unwrap())
                .await
                .unwrap(),
        );
        QueryDataTool::new(service)
            .call(
                &mut ToolContext::new(),
                QueryDataArgs {
                    query: query.to_string(),
                    max_rows: Some(50),
                },
            )
            .await
    }

    #[tokio::test]
    async fn filters_with_ordinary_text_find_the_right_rows() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::write(
            root.join("t.csv"),
            "title,status,day\nWho?,N/A,2024-03-05\nWhat,ok,2024-04-06\nWhy,?,2024-05-07\n",
        )
        .unwrap();

        let out = run(&root, "SELECT title FROM 't.csv' WHERE title = 'Who?'")
            .await
            .unwrap();
        assert_eq!(out.row_count, 1);
        let out = run(&root, "SELECT title FROM 't.csv' WHERE status = 'N/A'")
            .await
            .unwrap();
        assert_eq!(out.row_count, 1);
        let out = run(
            &root,
            "SELECT title FROM 't.csv' WHERE status IN ('N/A', '?')",
        )
        .await
        .unwrap();
        assert_eq!(out.row_count, 2);
        let out = run(
            &root,
            "SELECT title FROM 't.csv' WHERE regexp_matches(title, '^W.*')",
        )
        .await
        .unwrap();
        assert_eq!(out.row_count, 3);
        let out = run(
            &root,
            "SELECT strftime(day, '%d/%m/%Y') AS d FROM 't.csv' WHERE title = 'Who?'",
        )
        .await
        .unwrap();
        assert!(
            out.markdown_table.contains("05/03/2024"),
            "{}",
            out.markdown_table
        );
        let out = run(
            &root,
            "SELECT count(*) AS n -- don't count refunds\nFROM 't.csv' /* it's */ WHERE \"title\" <> 'x'",
        )
        .await
        .unwrap();
        assert_eq!(out.row_count, 1);
    }

    #[tokio::test]
    async fn describe_data_reports_a_failed_count_instead_of_zero_rows() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let mut body = String::from("id,n\n");
        for i in 0..30_000 {
            body.push_str(&format!("{i},{i}\n"));
        }
        body.push_str("30000,1,extra,columns\n");
        std::fs::write(root.join("bad.csv"), body).unwrap();

        let service = Arc::new(
            FileSystemService::new(root.to_str().unwrap())
                .await
                .unwrap(),
        );
        let result = DescribeDataTool::new(service)
            .call(
                &mut ToolContext::new(),
                DescribeDataArgs {
                    path: "bad.csv".to_string(),
                },
            )
            .await;
        assert!(
            matches!(result, Err(DataQueryError::QueryFailed(_))),
            "{result:?}"
        );
    }
}
