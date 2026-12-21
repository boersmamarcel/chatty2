use duckdb::Connection;
use rig_agent::tool::{Tool, ToolContext, ToolExecutionError};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::services::filesystem_service::FileSystemService;
use crate::tools::ToolError;

const DEFAULT_MAX_FILES: usize = 60;
const HARD_MAX_FILES: usize = 120;
const DEFAULT_SAMPLE_ROWS: u32 = 2;
const MAX_SAMPLE_ROWS: u32 = 3;
const MAX_SAMPLE_COLUMNS: usize = 8;
const MAX_HEADINGS: usize = 40;
const MAX_JSON_KEYS: usize = 24;
const MAX_CELL_CHARS: usize = 80;
/// A `.json` file above this size gets no `json_shape`.
const MAX_JSON_BYTES: u64 = 20 * 1024 * 1024;
/// At most this much of the first line of a `.jsonl` / `.ndjson` file is read.
const MAX_JSONL_LINE_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Deserialize, Serialize)]
pub struct FileStructureArgs {
    /// Directory to inspect, relative to the workspace root. Defaults to the workspace root.
    pub path: Option<String>,
    /// Maximum number of files to inspect. Defaults to 60, capped at 120.
    pub max_files: Option<usize>,
    /// Number of preview rows for data files. Defaults to 2, capped at 3.
    pub sample_rows: Option<u32>,
}

#[derive(Debug, Serialize)]
pub struct FileStructureOutput {
    pub root: String,
    pub files_seen: usize,
    pub entries: Vec<FileStructureEntry>,
    pub notes: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct FileStructureEntry {
    pub path: String,
    pub kind: String,
    pub size_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row_count: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<SimpleColumn>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sample_rows: Vec<Vec<String>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub markdown_headings: Vec<MarkdownHeading>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub json_shape: Option<JsonShapeSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SimpleColumn {
    pub name: String,
    pub data_type: String,
}

#[derive(Debug, Serialize)]
pub struct MarkdownHeading {
    pub level: u8,
    pub title: String,
    pub line: usize,
}

#[derive(Debug, Serialize)]
pub struct JsonShapeSummary {
    pub top_level: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub array_len: Option<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sample_object_keys: Vec<String>,
}

/// Folders below the start folder that could not be read during a walk.
#[derive(Debug, Default)]
struct SkippedDirs {
    count: usize,
    first: Option<PathBuf>,
}

#[derive(Clone)]
pub struct FileStructureTool {
    service: Arc<FileSystemService>,
}

impl FileStructureTool {
    pub fn new(service: Arc<FileSystemService>) -> Self {
        Self { service }
    }
}

impl Tool for FileStructureTool {
    const NAME: &'static str = "file_structure_detector";
    type Error = ToolError;
    type Args = FileStructureArgs;
    type Output = FileStructureOutput;

    fn description(&self) -> String {
        "Inspect the workspace or a subdirectory and return a compact file structure map. \
                          For CSV/JSON/Parquet files it returns DuckDB schema, row count, and a tiny preview; \
                          for Markdown it returns heading outlines with line numbers; for JSON it also reports top-level shape. \
                          Use this before reading manuals or profiling many files in data-analysis tasks."
                .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Directory to inspect, relative to workspace root. Defaults to workspace root."
                },
                "max_files": {
                    "type": "integer",
                    "description": "Maximum files to inspect. Default: 60. Max: 120."
                },
                "sample_rows": {
                    "type": "integer",
                    "description": "Preview rows for data files. Default: 2. Max: 3."
                }
            }
        })
    }

    /// Keep the real failure text in front of the user and the model:
    /// rig's default `map_error` redacts it to "the tool failed" (AGE-187).
    fn map_error(&self, error: Self::Error) -> ToolExecutionError {
        crate::tools::map_tool_error(Self::NAME, error)
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        args: Self::Args,
    ) -> Result<Self::Output, Self::Error> {
        let requested_path = args.path.unwrap_or_else(|| ".".to_string());
        let root = self
            .service
            .resolve_path(&requested_path)
            .await
            .map_err(|e| ToolError::OperationFailed(e.to_string()))?;
        if !root.exists() {
            return Err(ToolError::OperationFailed(format!(
                "Path not found: {requested_path}"
            )));
        }
        if !root.is_dir() {
            return Err(ToolError::OperationFailed(format!(
                "Path is not a directory: {requested_path}"
            )));
        }

        let workspace_root = self.service.workspace_root().to_path_buf();
        let max_files = args
            .max_files
            .unwrap_or(DEFAULT_MAX_FILES)
            .clamp(1, HARD_MAX_FILES);
        let sample_rows = args
            .sample_rows
            .unwrap_or(DEFAULT_SAMPLE_ROWS)
            .clamp(1, MAX_SAMPLE_ROWS);

        tokio::task::spawn_blocking(move || {
            inspect_directory(&workspace_root, &root, max_files, sample_rows)
                .map_err(|e| ToolError::OperationFailed(e.to_string()))
        })
        .await
        .map_err(|e| ToolError::OperationFailed(format!("Task error: {e}")))?
    }
}

fn inspect_directory(
    workspace_root: &Path,
    root: &Path,
    max_files: usize,
    sample_rows: u32,
) -> anyhow::Result<FileStructureOutput> {
    let (files, skipped) = walk_files(root, max_files + 1)?;
    let truncated = files.len() > max_files;
    let inspected = files.into_iter().take(max_files).collect::<Vec<_>>();
    let mut entries = Vec::with_capacity(inspected.len());
    for path in inspected {
        entries.push(inspect_file(workspace_root, &path, sample_rows));
    }

    let mut notes = Vec::new();
    if truncated {
        notes.push(format!(
            "File listing truncated to {max_files} files; inspect a narrower path for more detail."
        ));
    }

    if skipped.count > 0 {
        if let Some(first) = &skipped.first {
            notes.push(format!(
                "{} could not be read and {} skipped (first: {}).",
                if skipped.count == 1 {
                    "1 folder".to_string()
                } else {
                    format!("{} folders", skipped.count)
                },
                if skipped.count == 1 { "was" } else { "were" },
                relative_path(workspace_root, first)
            ));
        }
    }

    Ok(FileStructureOutput {
        root: relative_path(workspace_root, root),
        files_seen: entries.len(),
        entries,
        notes,
    })
}

#[cfg(test)]
fn collect_files(root: &Path, limit: usize) -> anyhow::Result<Vec<PathBuf>> {
    walk_files(root, limit).map(|(files, _)| files)
}

fn walk_files(root: &Path, limit: usize) -> anyhow::Result<(Vec<PathBuf>, SkippedDirs)> {
    let mut skipped = SkippedDirs::default();
    let mut files = Vec::new();
    let mut dirs = VecDeque::from([root.to_path_buf()]);
    while let Some(dir) = dirs.pop_front() {
        let read = match std::fs::read_dir(&dir) {
            Ok(read) => read,
            // Only the start folder is an error; a folder below it that
            // cannot be read (or vanished) is skipped and counted.
            Err(e) if dir == root => return Err(e.into()),
            Err(_) => {
                skipped.count += 1;
                skipped.first.get_or_insert(dir);
                continue;
            }
        };
        let mut children = read
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect::<Vec<_>>();
        children.sort();
        for path in children {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            if name.starts_with('.') {
                continue;
            }
            // Never follow a symlink: it can point outside the workspace
            // (AGE-1289).
            if std::fs::symlink_metadata(&path)
                .map(|meta| meta.file_type().is_symlink())
                .unwrap_or(true)
            {
                continue;
            }
            if path.is_dir() {
                dirs.push_back(path);
            } else if path.is_file() {
                files.push(path);
                if files.len() >= limit {
                    return Ok((files, skipped));
                }
            }
        }
    }
    Ok((files, skipped))
}

fn inspect_file(workspace_root: &Path, path: &Path, sample_rows: u32) -> FileStructureEntry {
    inspect_file_with_limit(workspace_root, path, sample_rows, MAX_JSON_BYTES)
}

fn inspect_file_with_limit(
    workspace_root: &Path,
    path: &Path,
    sample_rows: u32,
    max_json_bytes: u64,
) -> FileStructureEntry {
    let size_bytes = std::fs::metadata(path)
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut entry = FileStructureEntry {
        path: relative_path(workspace_root, path),
        kind: file_kind(&ext).to_string(),
        size_bytes,
        row_count: None,
        columns: Vec::new(),
        sample_rows: Vec::new(),
        markdown_headings: Vec::new(),
        json_shape: None,
        note: None,
    };

    match ext.as_str() {
        "csv" | "tsv" | "parquet" | "json" | "jsonl" | "ndjson" => {
            if matches!(ext.as_str(), "json" | "jsonl" | "ndjson") {
                match summarize_json_shape(path, &ext, max_json_bytes) {
                    Ok(shape) => entry.json_shape = shape,
                    Err(JsonShapeError::TooLarge) => {
                        entry.note = Some("file too large for json_shape".to_string());
                    }
                    Err(JsonShapeError::Other) => {}
                }
            }
            match inspect_data_file(path, &ext, sample_rows) {
                Ok((row_count, columns, rows)) => {
                    entry.row_count = Some(row_count);
                    entry.columns = columns;
                    entry.sample_rows = rows;
                }
                Err(e) => {
                    let msg = format!("data summary unavailable: {e}");
                    entry.note = Some(match entry.note.take() {
                        Some(prev) => format!("{prev}; {msg}"),
                        None => msg,
                    });
                }
            }
        }
        "md" | "markdown" => match summarize_markdown(path) {
            Ok(headings) => entry.markdown_headings = headings,
            Err(e) => entry.note = Some(format!("markdown summary unavailable: {e}")),
        },
        _ => {}
    }

    entry
}

fn inspect_data_file(
    path: &Path,
    ext: &str,
    sample_rows: u32,
) -> anyhow::Result<(u64, Vec<SimpleColumn>, Vec<Vec<String>>)> {
    let conn = Connection::open_in_memory()?;
    conn.execute_batch(
        "SET autoinstall_known_extensions = false;
         SET autoload_known_extensions = false;
         SET allow_community_extensions = false;",
    )?;
    let escaped = path.to_string_lossy().replace('\'', "''");
    let source = match ext {
        "parquet" => format!("read_parquet('{escaped}')"),
        "json" | "jsonl" | "ndjson" => format!("read_json_auto('{escaped}')"),
        _ => format!("read_csv('{escaped}')"),
    };

    let columns = describe_source(&conn, &source)?;
    let row_count = conn.query_row(&format!("SELECT COUNT(*) FROM {source}"), [], |row| {
        row.get(0)
    })?;
    let sample_columns = columns
        .iter()
        .take(MAX_SAMPLE_COLUMNS)
        .map(|column| format!("CAST({} AS VARCHAR)", quote_identifier(&column.name)))
        .collect::<Vec<_>>();
    let sample_select = if sample_columns.is_empty() {
        "*".to_string()
    } else {
        sample_columns.join(", ")
    };
    let rows = sample_source_rows(
        &conn,
        &format!("SELECT {sample_select} FROM {source} LIMIT {sample_rows}"),
        columns.len().min(MAX_SAMPLE_COLUMNS),
    )?;

    Ok((row_count, columns, rows))
}

fn describe_source(conn: &Connection, source: &str) -> anyhow::Result<Vec<SimpleColumn>> {
    let mut stmt = conn.prepare(&format!("DESCRIBE SELECT * FROM {source}"))?;
    let rows = stmt.query([])?;
    let mut row_iter = rows;
    let mut columns = Vec::new();
    while let Some(row) = row_iter.next()? {
        columns.push(SimpleColumn {
            name: row.get(0).unwrap_or_default(),
            data_type: row.get(1).unwrap_or_default(),
        });
    }
    Ok(columns)
}

fn sample_source_rows(
    conn: &Connection,
    sql: &str,
    column_count: usize,
) -> anyhow::Result<Vec<Vec<String>>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query([])?;
    let mut row_iter = rows;
    let mut out = Vec::new();
    while let Some(row) = row_iter.next()? {
        let mut values = Vec::with_capacity(column_count);
        for idx in 0..column_count {
            let value = row
                .get::<_, Option<String>>(idx)
                .ok()
                .flatten()
                .map(|text| compact_string(&text))
                .unwrap_or_else(|| "NULL".to_string());
            values.push(value);
        }
        out.push(values);
    }
    Ok(out)
}

fn summarize_markdown(path: &Path) -> anyhow::Result<Vec<MarkdownHeading>> {
    let text = std::fs::read_to_string(path)?;
    let mut headings = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim_start();
        let level = trimmed.chars().take_while(|ch| *ch == '#').count();
        if (1..=6).contains(&level) && trimmed.chars().nth(level) == Some(' ') {
            headings.push(MarkdownHeading {
                level: level as u8,
                title: trimmed[level + 1..].trim().chars().take(120).collect(),
                line: idx + 1,
            });
            if headings.len() >= MAX_HEADINGS {
                break;
            }
        }
    }
    Ok(headings)
}

enum JsonShapeError {
    TooLarge,
    Other,
}

fn summarize_json_shape(
    path: &Path,
    ext: &str,
    max_bytes: u64,
) -> Result<Option<JsonShapeSummary>, JsonShapeError> {
    if ext == "json" {
        let size = std::fs::metadata(path)
            .map_err(|_| JsonShapeError::Other)?
            .len();
        if size > max_bytes {
            return Err(JsonShapeError::TooLarge);
        }
        let text = std::fs::read_to_string(path).map_err(|_| JsonShapeError::Other)?;
        let value: JsonValue = serde_json::from_str(&text).map_err(|_| JsonShapeError::Other)?;
        return Ok(Some(json_value_shape(value)));
    }
    Ok(summarize_jsonl_shape(path))
}

/// First non-empty line only, at most `MAX_JSONL_LINE_BYTES` of it.
fn summarize_jsonl_shape(path: &Path) -> Option<JsonShapeSummary> {
    use std::io::{BufRead, BufReader, Read};
    let mut reader = BufReader::new(std::fs::File::open(path).ok()?);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = reader
            .by_ref()
            .take(MAX_JSONL_LINE_BYTES)
            .read_until(b'\n', &mut buf)
            .ok()?;
        if n == 0 {
            return None;
        }
        if !buf.iter().all(u8::is_ascii_whitespace) {
            break;
        }
    }
    match serde_json::from_slice::<JsonValue>(&buf).ok()? {
        JsonValue::Object(map) => Some(JsonShapeSummary {
            top_level: "lines".to_string(),
            array_len: None,
            keys: Vec::new(),
            sample_object_keys: map
                .keys()
                .take(MAX_JSON_KEYS)
                .map(ToString::to_string)
                .collect(),
        }),
        _ => None,
    }
}

fn json_value_shape(value: JsonValue) -> JsonShapeSummary {
    match value {
        JsonValue::Array(items) => {
            let sample_object_keys = items
                .iter()
                .find_map(|item| match item {
                    JsonValue::Object(map) => Some(
                        map.keys()
                            .take(MAX_JSON_KEYS)
                            .map(ToString::to_string)
                            .collect::<Vec<_>>(),
                    ),
                    _ => None,
                })
                .unwrap_or_default();
            JsonShapeSummary {
                top_level: "array".to_string(),
                array_len: Some(items.len()),
                keys: Vec::new(),
                sample_object_keys,
            }
        }
        JsonValue::Object(map) => JsonShapeSummary {
            top_level: "object".to_string(),
            array_len: None,
            keys: map
                .keys()
                .take(MAX_JSON_KEYS)
                .map(ToString::to_string)
                .collect(),
            sample_object_keys: Vec::new(),
        },
        other => JsonShapeSummary {
            top_level: json_type_name(&other).to_string(),
            array_len: None,
            keys: Vec::new(),
            sample_object_keys: Vec::new(),
        },
    }
}

fn file_kind(ext: &str) -> &'static str {
    match ext {
        "csv" | "tsv" => "table_csv",
        "parquet" => "table_parquet",
        "json" | "jsonl" | "ndjson" => "data_json",
        "md" | "markdown" => "markdown",
        "txt" => "text",
        _ => "file",
    }
}

fn relative_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .trim_start_matches('/')
        .to_string()
}

fn quote_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn compact_string(value: &str) -> String {
    let normalized = value
        .replace(['\n', '\r', '\t'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if normalized.chars().count() <= MAX_CELL_CHARS {
        normalized
    } else {
        format!(
            "{}...",
            normalized
                .chars()
                .take(MAX_CELL_CHARS.saturating_sub(3))
                .collect::<String>()
        )
    }
}

fn json_type_name(value: &JsonValue) -> &'static str {
    match value {
        JsonValue::Null => "null",
        JsonValue::Bool(_) => "boolean",
        JsonValue::Number(_) => "number",
        JsonValue::String(_) => "string",
        JsonValue::Array(_) => "array",
        JsonValue::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AGE-1289: the walk skips symlinked files and directories, so it never
    /// reads outside the workspace.
    #[cfg(unix)]
    #[test]
    fn walk_skips_symlinks() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.md"), "# secret").unwrap();
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("own.md"), "# own").unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("secret.md"),
            root.path().join("link.md"),
        )
        .unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("linkdir")).unwrap();

        let files = collect_files(root.path(), 100).unwrap();
        assert_eq!(files, vec![root.path().join("own.md")]);
    }

    #[cfg(unix)]
    fn locked_dir(root: &Path) -> Option<PathBuf> {
        use std::os::unix::fs::PermissionsExt;
        let locked = root.join("pg");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&locked).is_ok() {
            // Running as root: the folder cannot be closed, skip the test.
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
            return None;
        }
        Some(locked)
    }

    #[cfg(unix)]
    fn unlock(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// AGE-3523: a closed subfolder is skipped and reported, not fatal.
    #[cfg(unix)]
    #[test]
    fn unreadable_subfolder_is_skipped_and_noted() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("own.md"), "# own").unwrap();
        let Some(locked) = locked_dir(dir.path()) else {
            return;
        };
        let out = inspect_directory(dir.path(), dir.path(), 10, 2);
        unlock(&locked);
        let out = out.unwrap();
        assert_eq!(out.files_seen, 1);
        assert!(
            out.notes
                .contains(&"1 folder could not be read and was skipped (first: pg).".to_string()),
            "{:?}",
            out.notes
        );
    }

    /// AGE-3523: a start folder that cannot be read is still an error.
    #[cfg(unix)]
    #[test]
    fn unreadable_start_folder_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let Some(locked) = locked_dir(dir.path()) else {
            return;
        };
        let res = inspect_directory(dir.path(), &locked, 10, 2);
        unlock(&locked);
        assert!(res.is_err());
    }

    /// AGE-3523: dates and times read as text, an empty cell as NULL.
    #[test]
    fn sample_rows_show_dates_and_nulls_as_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.csv");
        std::fs::write(
            &path,
            "d,t,n,s\n2024-01-01,2024-01-01 12:00:00,5,abc\n,,7,x\n",
        )
        .unwrap();
        let (_, _, rows) = inspect_data_file(&path, "csv", 2).unwrap();
        assert_eq!(
            rows[0],
            vec!["2024-01-01", "2024-01-01 12:00:00", "5", "abc"]
        );
        assert_eq!(rows[1], vec!["NULL", "NULL", "7", "x"]);
    }

    /// AGE-3523: a jsonl file has one object per line.
    #[test]
    fn jsonl_shape_reads_first_line_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        std::fs::write(&path, "\n{\"a\":1,\"b\":2}\n{\"c\":3}\n").unwrap();
        let shape = summarize_json_shape(&path, "jsonl", MAX_JSON_BYTES)
            .ok()
            .flatten()
            .unwrap();
        assert_eq!(shape.top_level, "lines");
        assert_eq!(shape.sample_object_keys, vec!["a", "b"]);

        std::fs::write(&path, "[1,2]\n").unwrap();
        assert!(
            summarize_json_shape(&path, "jsonl", MAX_JSON_BYTES)
                .ok()
                .flatten()
                .is_none()
        );
    }

    /// AGE-3523: a `.json` over the limit gets no shape and a note, but keeps
    /// its rows and columns.
    #[test]
    fn oversized_json_has_note_and_no_shape() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.json");
        std::fs::write(&path, r#"[{"k":1},{"k":2}]"#).unwrap();
        assert!(matches!(
            summarize_json_shape(&path, "json", 5),
            Err(JsonShapeError::TooLarge)
        ));
        let entry = inspect_file_with_limit(dir.path(), &path, 2, 5);
        assert!(entry.json_shape.is_none());
        assert!(entry.note.as_deref().unwrap().contains("too large"));
        assert_eq!(entry.row_count, Some(2));
        assert_eq!(entry.columns.len(), 1);
    }

    #[tokio::test]
    async fn detects_markdown_and_data_structure() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("data")).unwrap();
        std::fs::write(
            dir.path().join("manual.md"),
            "# Manual\n\n## Fees\nText\n\n### Formula\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("data").join("payments.csv"),
            "merchant,amount,flag\nA,10,True\nB,20,False\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("data").join("merchant_data.json"),
            r#"[{"merchant":"A","capture_delay":"1","account_type":"R"}]"#,
        )
        .unwrap();

        let service = Arc::new(
            FileSystemService::new(dir.path().to_str().unwrap())
                .await
                .unwrap(),
        );
        let tool = FileStructureTool::new(service);
        let output = tool
            .call(
                &mut ToolContext::new(),
                FileStructureArgs {
                    path: None,
                    max_files: Some(10),
                    sample_rows: Some(2),
                },
            )
            .await
            .unwrap();

        assert_eq!(output.files_seen, 3);
        let manual = output
            .entries
            .iter()
            .find(|entry| entry.path == "manual.md")
            .unwrap();
        assert_eq!(manual.markdown_headings.len(), 3);

        let payments = output
            .entries
            .iter()
            .find(|entry| entry.path == "data/payments.csv")
            .unwrap();
        assert_eq!(payments.row_count, Some(2));
        assert!(payments.columns.iter().any(|column| column.name == "flag"));

        let json = output
            .entries
            .iter()
            .find(|entry| entry.path == "data/merchant_data.json")
            .unwrap();
        assert_eq!(json.json_shape.as_ref().unwrap().top_level, "array");
        assert!(
            json.json_shape
                .as_ref()
                .unwrap()
                .sample_object_keys
                .contains(&"merchant".to_string())
        );
    }
}
