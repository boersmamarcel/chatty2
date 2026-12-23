use std::path::{Path, PathBuf};

use chatty_core::services::is_agent_todo_tool;

pub fn is_tabular_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "csv" | "tsv" | "parquet"))
}

/// Raster/vector image paths the artifact panel can preview (charts, exports).
pub fn is_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "bmp"
            )
        })
}

/// Lane A browser tools (AGE-142/AGE-155). Matched by exact name rather than
/// a `browser_` prefix — `browser_use` is a distinct, unrelated tool.
pub fn is_lane_a_browser_tool(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "browser_navigate"
            | "browser_snapshot"
            | "browser_screenshot"
            | "browser_console"
            | "browser_network"
            | "browser_resize"
            | "browser_click"
            | "browser_type"
            | "browser_select"
    )
}

/// True when `path` looks like a PDF (extension only — we do not sniff bytes).
pub fn is_pdf_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
}

/// True when `path` looks like a PowerPoint deck (AGE-138). Extension only,
/// and `.pptx` only — legacy `.ppt` is a different, binary format the PPTX
/// parser cannot read.
pub fn is_pptx_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("pptx"))
}

/// Longest edge, in pixels, of an inline attachment thumbnail rendered under a
/// chat bubble.
///
/// The renderer clamps the thumbnail's wrapper to this box and the transcript
/// height estimator reserves a slot derived from it, so the two cannot drift.
/// A thumbnail taller than its reserved slot paints over the following block —
/// that is what put a full-page screenshot under the to-do panel (AGE-183).
pub const INLINE_IMAGE_MAX_PX: f32 = 300.0;

/// Attachment paths shown inline under a message bubble (images, charts).
/// PDFs use artifact cards in the typed transcript instead.
///
/// Duplicates are dropped, keeping first occurrence. One file can reach the
/// queue by more than one route — a tool that attaches its own output plus an
/// explicit `add_attachment` on the same path — and rendering it twice reads
/// as a bug to the user, not as two results.
pub fn inline_chat_attachments(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut seen = std::collections::HashSet::new();
    paths
        .into_iter()
        .filter(|path| !is_pdf_path(path))
        .filter(|path| seen.insert(path.clone()))
        .collect()
}

#[cfg(test)]
mod inline_attachment_tests {
    use super::*;

    #[test]
    fn drops_duplicate_paths() {
        let shot = PathBuf::from("/ws/.chatty/browser/shot.png");
        let out = inline_chat_attachments(vec![shot.clone(), shot.clone()]);
        assert_eq!(out, vec![shot], "the same image must render once");
    }

    #[test]
    fn keeps_distinct_images_in_order() {
        let a = PathBuf::from("/ws/a.png");
        let b = PathBuf::from("/ws/b.png");
        let out = inline_chat_attachments(vec![a.clone(), b.clone(), a.clone()]);
        assert_eq!(out, vec![a, b], "distinct screenshots each keep their slot");
    }

    #[test]
    fn still_excludes_pdfs() {
        let out = inline_chat_attachments(vec![
            PathBuf::from("/ws/report.pdf"),
            PathBuf::from("/ws/a.png"),
        ]);
        assert_eq!(out, vec![PathBuf::from("/ws/a.png")]);
    }
}

/// Syntax-highlighter language id for a workspace file (gpui-component names).
pub fn artifact_language_for_path(path: &Path) -> Option<String> {
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())?;
    let lang = match ext.as_str() {
        "rs" => "rust",
        "py" => "python",
        "js" | "jsx" | "mjs" | "cjs" => "javascript",
        "ts" => "typescript",
        "tsx" => "tsx",
        "go" => "go",
        "java" => "java",
        "c" | "h" => "c",
        "cpp" | "cc" | "cxx" | "hpp" | "hh" => "cpp",
        "cs" => "csharp",
        "rb" => "ruby",
        "swift" => "swift",
        "sql" => "sql",
        "sh" | "bash" | "zsh" => "bash",
        "yaml" | "yml" => "yaml",
        "toml" => "toml",
        "json" | "jsonc" => "json",
        "html" | "htm" => "html",
        "css" | "scss" => "css",
        "md" | "mdx" => "markdown",
        "txt" => "plaintext",
        "zig" => "zig",
        "proto" => "proto",
        "graphql" | "gql" => "graphql",
        "ex" | "exs" => "elixir",
        "scala" => "scala",
        _ => return None,
    };
    Some(lang.to_string())
}

pub fn is_markdown_artifact_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "md" | "mdx"))
}

pub fn is_code_artifact_path(path: &Path) -> bool {
    !is_pdf_path(path)
        && !is_image_path(path)
        && !is_tabular_path(path)
        && !is_markdown_artifact_path(path)
        && artifact_language_for_path(path).is_some()
}

/// Images, PDFs, decks, and tabular exports stay as full artifact cards — not
/// batched receipts.
pub fn is_standalone_artifact_path(path: &Path) -> bool {
    is_image_path(path) || is_pdf_path(path) || is_pptx_path(path) || is_tabular_path(path)
}

/// Deliverables that earn a transcript artifact receipt card.
pub fn is_transcript_artifact_receipt(path: &Path) -> bool {
    is_markdown_artifact_path(path)
        || is_pdf_path(path)
        || is_pptx_path(path)
        || is_image_path(path)
        || is_tabular_path(path)
}

/// Previous file body for diff view when a tool carried it (e.g. `apply_diff`).
pub fn artifact_old_content_from_tool(
    tool: &chatty_core::models::message_types::ToolCallBlock,
) -> Option<String> {
    let name = tool.tool_name.to_ascii_lowercase();
    if !(name.contains("diff") || name.contains("apply") || name.contains("edit")) {
        return None;
    }
    let json = serde_json::from_str::<serde_json::Value>(&tool.input).ok()?;
    json.get("old_content")
        .or_else(|| json.get("old_string"))
        .or_else(|| json.get("old"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

/// Path for UI display: relative to workspace when possible.
pub fn artifact_display_path(path: &Path, workspace: Option<&Path>) -> String {
    let resolved = resolve_artifact_path(path, workspace);
    if let Some(ws) = workspace.filter(|w| !w.as_os_str().is_empty())
        && let Ok(rel) = resolved.strip_prefix(ws)
    {
        let trimmed = rel
            .to_string_lossy()
            .trim_start_matches('/')
            .trim_start_matches('\\')
            .to_string();
        if !trimmed.is_empty() {
            return trimmed.replace('\\', "/");
        }
    }
    if path.is_relative() {
        return path.to_string_lossy().replace('\\', "/");
    }
    resolved.to_string_lossy().replace('\\', "/")
}

/// Resolve a tool-produced path against the workspace (and cwd). Relative
/// paths like `poem.md` otherwise fail to read and the Rendered tab is blank.
pub fn resolve_artifact_path(path: &Path, workspace: Option<&Path>) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    if let Some(ws) = workspace {
        let joined = ws.join(path);
        if joined.exists() {
            return joined;
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        let joined = cwd.join(path);
        if joined.exists() {
            return joined;
        }
    }
    path.to_path_buf()
}

/// Largest file the Source editor reads or saves as text.
const MAX_EDITABLE_BYTES: u64 = 5 * 1024 * 1024;

/// Whether the file may be edited and saved back as text. False for binaries
/// the panel renders from disk, `.parquet`, and an existing file over 5 MiB or
/// not valid UTF-8 (saving would destroy its bytes). True for a path that does
/// not exist yet.
pub fn is_editable_text_file(path: &Path) -> bool {
    if is_pdf_path(path) || is_pptx_path(path) || is_image_path(path) {
        return false;
    }
    if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("parquet"))
    {
        return false;
    }
    match std::fs::metadata(path) {
        Err(_) => true,
        Ok(m) => m.len() <= MAX_EDITABLE_BYTES && std::fs::read_to_string(path).is_ok(),
    }
}

/// Source text for the artifact panel. PDFs and `.pptx` decks are binary —
/// return empty and let the view render pages / slides and extract the text
/// (pdfium for PDFs, the PPTX parser for decks). Decoding a ZIP as UTF-8 puts
/// OOXML noise, or nothing at all, in the Source tab.
pub fn read_artifact_source(path: &Path) -> String {
    if is_pdf_path(path) || is_pptx_path(path) || is_image_path(path) {
        String::new()
    } else if std::fs::metadata(path).is_ok_and(|m| m.len() > MAX_EDITABLE_BYTES) {
        String::new()
    } else {
        std::fs::read_to_string(path).unwrap_or_default()
    }
}

/// On-disk PNG from a successful `create_chart` — only when `saved_path` exists on disk.
/// Never use the input `save_path` alone; that path may never have been written.
pub fn chart_artifact_path(
    tool: &chatty_core::models::message_types::ToolCallBlock,
) -> Option<PathBuf> {
    if tool.tool_name != "create_chart" {
        return None;
    }
    let output = tool.output.as_deref()?;
    let json: serde_json::Value = serde_json::from_str(output).ok()?;
    let path = json.get("saved_path").and_then(|v| v.as_str())?;
    let path = PathBuf::from(path);
    if is_image_path(&path) && path.exists() {
        Some(path)
    } else {
        None
    }
}

/// Image path from a successful `add_attachment` tool call.
pub fn attachment_image_path(
    tool: &chatty_core::models::message_types::ToolCallBlock,
) -> Option<PathBuf> {
    if tool.tool_name != "add_attachment" {
        return None;
    }
    let output = tool.output.as_deref()?;
    let json: serde_json::Value = serde_json::from_str(output).ok()?;
    let path = json.get("path").and_then(|v| v.as_str())?;
    let path = PathBuf::from(path);
    if is_image_path(&path) && path.exists() {
        Some(path)
    } else {
        None
    }
}

pub use chatty_core::presentation::tool_verb::tool_file_path;

/// Write/create tools, Typst PDF compile, PDF tools that name a `.pdf` path,
/// and `read_pptx` on a `.pptx`.
///
/// `read_pptx` is here for the same reason `pdf_*` is: opening an existing
/// deck should grow a card the user can click, and the deck is not readable
/// any other way in the panel (AGE-138).
///
/// Agent plan tools (`write_todos`, …) are not file artifacts — they own the
/// Plan block and must not auto-open the document panel.
pub fn is_produced_file_tool(tool_name: &str, input: &str) -> bool {
    let name = tool_name.to_ascii_lowercase();
    if is_agent_todo_tool(&name) {
        return false;
    }
    // Directory creation is an activity-row event, not a document artifact.
    if name == "create_directory" {
        return false;
    }
    if (name.contains("write") || name.contains("create")) && !name.contains("diff") {
        return true;
    }
    // Typst always writes a PDF via output_path / saved_path.
    if name == "compile_typst" || name.contains("typst") {
        return tool_file_path(input).is_some_and(|p| is_pdf_path(&p)) || name == "compile_typst";
    }
    // Reading a document (`read_pptx`, `pdf_info`, `pdf_extract_text`,
    // `pdf_to_image` on its source PDF) produces nothing: a card for the file
    // the agent read cluttered the turn and auto-docked the panel. The file
    // explorer is the route to open a file the agent did not write.
    false
}

/// Verbatim basename. Never slugified — `agentic-chat-ui-gpui.md` stays that way.
pub fn artifact_file_name(path: &Path) -> String {
    path.file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| path.display().to_string())
}

/// Format token (`MD`, `RS`, `CSV`, `PNG`, `PDF`, `FILE`).
pub fn artifact_format_token(path: &Path) -> String {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_uppercase())
        .unwrap_or_else(|| "FILE".to_string())
}

/// Type token (`Document`, `Code`, `Image`, `Data`).
pub fn artifact_type_token(path: &Path) -> &'static str {
    if is_tabular_path(path) {
        "Data"
    } else if is_pdf_path(path) {
        "Document"
    } else if is_image_path(path) {
        "Image"
    } else if is_code_artifact_path(path) {
        "Code"
    } else {
        "Document"
    }
}

/// Exactly two muted tokens: `Document · MD`.
pub fn artifact_meta_line(path: &Path) -> String {
    format!(
        "{} · {}",
        artifact_type_token(path),
        artifact_format_token(path)
    )
}

/// Panel title, character-identical to the card filename plus `· MD`.
pub fn artifact_panel_title(path: &Path) -> String {
    format!(
        "{} · {}",
        artifact_file_name(path),
        artifact_format_token(path)
    )
}

/// First `n` source lines for the card peek popover.
pub fn artifact_peek_lines(source: &str, n: usize) -> String {
    source.lines().take(n).collect::<Vec<_>>().join("\n")
}

/// `(rows, columns)` from a CSV/TSV body. Rows count non-empty lines.
pub fn csv_shape(source: &str) -> Option<(usize, usize)> {
    let mut lines = source.lines().filter(|line| !line.trim().is_empty());
    let header = lines.next()?;
    let delim = if header.contains('\t') { '\t' } else { ',' };
    let columns = header.split(delim).count().max(1);
    let rows = 1 + lines.count();
    Some((rows, columns))
}

pub fn format_count(n: usize) -> String {
    let raw = n.to_string();
    let mut out = String::new();
    for (i, ch) in raw.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

pub fn csv_stat_line(source: &str) -> Option<String> {
    let (rows, cols) = csv_shape(source)?;
    Some(format!(
        "{} rows · {} columns",
        format_count(rows),
        format_count(cols)
    ))
}

/// On-disk identity used to detect an open panel going stale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArtifactVersion {
    pub mtime_secs: u64,
    pub len: u64,
}

pub fn artifact_version(path: &Path) -> Option<ArtifactVersion> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime_secs = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    Some(ArtifactVersion {
        mtime_secs,
        len: meta.len(),
    })
}

/// Lines the artifact card's peek popover shows.
pub const CARD_PEEK_LINES: usize = 20;
/// Most bytes the card peek reads from a non-tabular file (AGE-543).
pub const CARD_PEEK_PREFIX_BYTES: u64 = 64 * 1024;
/// Paths whose card preview stays cached.
const CARD_PREVIEW_CACHE_CAP: usize = 64;

/// What an artifact card shows from the file's contents.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CardPreview {
    /// First [`CARD_PEEK_LINES`] lines; empty for binary formats.
    pub peek: String,
    /// `rows · columns` for CSV/TSV.
    pub csv_stat: Option<String>,
}

type CardPreviewCache = Vec<(PathBuf, ArtifactVersion, CardPreview)>;

static CARD_PREVIEW_CACHE: std::sync::LazyLock<std::sync::Mutex<CardPreviewCache>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(Vec::new()));

#[cfg(test)]
thread_local! {
    /// `(reads, bytes read)` by `card_preview` on this thread, for tests.
    static CARD_PREVIEW_READS: std::cell::Cell<(usize, u64)> = const { std::cell::Cell::new((0, 0)) };
}

fn note_card_read(_bytes: usize) {
    #[cfg(test)]
    CARD_PREVIEW_READS.with(|c| {
        let (reads, bytes) = c.get();
        c.set((reads + 1, bytes + _bytes as u64));
    });
}

/// Card peek and CSV stat line, cached per `(path, ArtifactVersion)` so a
/// render reads nothing while the file is unchanged. The peek reads at most
/// [`CARD_PEEK_PREFIX_BYTES`]; a CSV/TSV is read whole once per version for
/// its row count.
pub fn card_preview(path: &Path) -> CardPreview {
    let Some(version) = artifact_version(path) else {
        return CardPreview::default();
    };
    let mut cache = CARD_PREVIEW_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((_, _, preview)) = cache
        .iter()
        .find(|(p, v, _)| p.as_path() == path && *v == version)
    {
        return preview.clone();
    }
    let preview = load_card_preview(path);
    cache.retain(|(p, _, _)| p.as_path() != path);
    cache.push((path.to_path_buf(), version, preview.clone()));
    if cache.len() > CARD_PREVIEW_CACHE_CAP {
        cache.remove(0);
    }
    preview
}

fn load_card_preview(path: &Path) -> CardPreview {
    if is_pdf_path(path) || is_pptx_path(path) || is_image_path(path) {
        return CardPreview::default();
    }
    if is_tabular_path(path) {
        let bytes = std::fs::read(path).unwrap_or_default();
        note_card_read(bytes.len());
        let text = String::from_utf8(bytes).unwrap_or_default();
        return CardPreview {
            peek: artifact_peek_lines(&text, CARD_PEEK_LINES),
            csv_stat: csv_stat_line(&text),
        };
    }
    CardPreview {
        peek: artifact_peek_lines(
            &read_text_prefix(path, CARD_PEEK_PREFIX_BYTES),
            CARD_PEEK_LINES,
        ),
        csv_stat: None,
    }
}

/// UTF-8 text of the first `limit` bytes; a character cut at the bound is
/// dropped, any other invalid UTF-8 gives empty (as `read_to_string` would).
fn read_text_prefix(path: &Path, limit: u64) -> String {
    use std::io::Read;
    let Ok(file) = std::fs::File::open(path) else {
        return String::new();
    };
    let mut buf = Vec::new();
    if std::io::BufReader::new(file)
        .take(limit)
        .read_to_end(&mut buf)
        .is_err()
    {
        return String::new();
    }
    note_card_read(buf.len());
    match String::from_utf8(buf) {
        Ok(text) => text,
        Err(err) if err.utf8_error().error_len().is_none() => {
            let valid = err.utf8_error().valid_up_to();
            let mut bytes = err.into_bytes();
            bytes.truncate(valid);
            String::from_utf8(bytes).unwrap_or_default()
        }
        Err(_) => String::new(),
    }
}

/// Markdown ATX heading (`#`–`######`) with 0-based source line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArtifactHeading {
    pub level: u8,
    pub title: String,
    pub line: u32,
}

pub fn markdown_headings(source: &str) -> Vec<ArtifactHeading> {
    source
        .lines()
        .enumerate()
        .filter_map(|(ix, line)| {
            let trimmed = line.trim_start();
            if !trimmed.starts_with('#') {
                return None;
            }
            let hashes = trimmed.bytes().take_while(|b| *b == b'#').count();
            if !(1..=6).contains(&hashes) {
                return None;
            }
            let rest = &trimmed[hashes..];
            if !rest.is_empty() && !rest.starts_with(' ') && !rest.starts_with('\t') {
                return None;
            }
            let title = rest.trim().trim_end_matches('#').trim();
            if title.is_empty() {
                return None;
            }
            Some(ArtifactHeading {
                level: hashes as u8,
                title: title.to_string(),
                line: ix as u32,
            })
        })
        .collect()
}

/// Content position for the rendered↔source toggle.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ViewAnchor {
    SourceLine(u32),
    BlockIndex(usize),
}

/// Nearest heading at or before `line`.
pub fn heading_index_for_line(headings: &[ArtifactHeading], line: u32) -> Option<usize> {
    headings
        .iter()
        .enumerate()
        .rev()
        .find(|(_, heading)| heading.line <= line)
        .map(|(ix, _)| ix)
        .or_else(|| headings.first().map(|_| 0))
}

pub fn source_line_from_anchor(headings: &[ArtifactHeading], anchor: ViewAnchor) -> u32 {
    match anchor {
        ViewAnchor::SourceLine(line) => line,
        ViewAnchor::BlockIndex(ix) => headings.get(ix).map(|h| h.line).unwrap_or(0),
    }
}

pub fn block_index_from_anchor(headings: &[ArtifactHeading], anchor: ViewAnchor) -> Option<usize> {
    match anchor {
        ViewAnchor::BlockIndex(ix) if ix < headings.len() => Some(ix),
        ViewAnchor::BlockIndex(_) => headings.len().checked_sub(1),
        ViewAnchor::SourceLine(line) => heading_index_for_line(headings, line),
    }
}

/// Whether a path a tool reported is worth offering to open.
///
/// An absolute path must exist: tools report where they *would* write before
/// they write it, and a card for a file that was never created ends at a
/// "No such file or directory" in the viewer. A relative path cannot be judged
/// here — it is resolved against the workspace later, by
/// [`resolve_artifact_path`] — so it is taken on trust.
pub fn produced_path_is_openable(path: &Path) -> bool {
    !path.is_absolute() || path.exists()
}

/// True when a produced-file tool result is a PDF the artifact panel should open.
///
/// The input path is a fallback, not a source of truth: it is the path the
/// model *asked* for, still present verbatim when the tool failed. Reading it
/// unconditionally is how a failed `compile_typst` opened the viewer on a PDF
/// that was never written, so the result must also be openable — and callers
/// check the call actually succeeded.
pub fn is_pdf_artifact_tool(tool_name: &str, input: &str, output: Option<&str>) -> bool {
    if !is_produced_file_tool(tool_name, input) {
        // compile_typst may only expose the absolute path on output.
        let name = tool_name.to_ascii_lowercase();
        if name != "compile_typst" && !name.contains("typst") {
            return false;
        }
    }
    output
        .and_then(tool_file_path)
        .or_else(|| tool_file_path(input))
        .is_some_and(|p| is_pdf_path(&p) && produced_path_is_openable(&p))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn editable_helper_rejects_non_utf8_and_parquet() {
        let d = tempfile::tempdir().unwrap();
        let bad = d.path().join("x.txt");
        std::fs::write(&bad, [0xff, 0xfe, 0x00, 0x41]).unwrap();
        assert!(!is_editable_text_file(&bad));
        let ok = d.path().join("ok.txt");
        std::fs::write(&ok, "hi").unwrap();
        assert!(is_editable_text_file(&ok));
        assert!(is_editable_text_file(&d.path().join("new.txt")));
        let pq = d.path().join("x.parquet");
        std::fs::write(&pq, "hi").unwrap();
        assert!(!is_editable_text_file(&pq));
        let big = d.path().join("big.txt");
        std::fs::write(&big, vec![b'a'; 6 * 1024 * 1024]).unwrap();
        assert_eq!(read_artifact_source(&big), "");
        let small = d.path().join("s.txt");
        std::fs::write(&small, "hi").unwrap();
        assert_eq!(read_artifact_source(&small), "hi");
    }

    #[test]
    fn pdf_extension_is_case_insensitive() {
        assert!(is_pdf_path(Path::new("/tmp/Report.PDF")));
        assert!(is_pdf_path(Path::new("notes.pdf")));
        assert!(!is_pdf_path(Path::new("notes.md")));
        assert!(!is_pdf_path(Path::new("notes")));
    }

    /// AGE-138. `.ppt` is deliberately excluded: it is legacy binary, not the
    /// OOXML zip the parser reads.
    #[test]
    fn pptx_extension_is_case_insensitive() {
        assert!(is_pptx_path(Path::new("/tmp/Deck.PPTX")));
        assert!(is_pptx_path(Path::new("slides.pptx")));
        assert!(!is_pptx_path(Path::new("slides.ppt")));
        assert!(!is_pptx_path(Path::new("notes.md")));
        assert!(!is_pptx_path(Path::new("slides")));
    }

    /// A deck is a deliverable and gets its own card, never folded into a
    /// batched receipt with the text files written alongside it.
    #[test]
    fn pptx_is_a_standalone_receipt() {
        let deck = Path::new("/ws/deck.pptx");
        assert!(is_transcript_artifact_receipt(deck));
        assert!(is_standalone_artifact_path(deck));
    }

    /// Cards are for what the agent produced. Reading a document it was given
    /// is exploration, not an artifact.
    #[test]
    fn reading_a_document_is_not_a_produced_file_tool() {
        for tool in ["read_pptx", "pdf_info", "pdf_extract_text", "pdf_to_image"] {
            assert!(
                !is_produced_file_tool(tool, r#"{"path":"docs/report.pdf"}"#),
                "{tool}"
            );
            assert!(
                !is_produced_file_tool(tool, r#"{"path":"decks/q3.pptx"}"#),
                "{tool}"
            );
        }
        // read_file on a deck is not an artifact tool either.
        assert!(!is_produced_file_tool(
            "read_file",
            r#"{"path":"decks/q3.pptx"}"#
        ));
        // write_pptx already matched on the `write` substring; keep it that way.
        assert!(is_produced_file_tool(
            "write_pptx",
            r#"{"path":"decks/q3.pptx"}"#
        ));
    }

    #[test]
    fn image_extension_detection() {
        assert!(is_image_path(Path::new("charts/revenue.PNG")));
        assert!(is_image_path(Path::new("plot.svg")));
        assert!(!is_image_path(Path::new("data.csv")));
        assert!(!is_code_artifact_path(Path::new("chart.png")));
    }

    #[test]
    fn inline_chat_attachments_skip_pdfs() {
        let paths = inline_chat_attachments(vec![
            PathBuf::from("chart.png"),
            PathBuf::from("notes.pdf"),
            PathBuf::from("/tmp/report.PDF"),
        ]);
        assert_eq!(paths, vec![PathBuf::from("chart.png")]);
    }

    #[test]
    fn artifact_language_from_extension() {
        assert_eq!(
            artifact_language_for_path(Path::new("main.rs")).as_deref(),
            Some("rust")
        );
        assert_eq!(
            artifact_language_for_path(Path::new("app.py")).as_deref(),
            Some("python")
        );
        assert!(is_code_artifact_path(Path::new("lib.go")));
        assert!(is_code_artifact_path(Path::new("requirements.txt")));
        assert!(is_markdown_artifact_path(Path::new("README.md")));
    }

    #[test]
    fn artifact_old_content_from_apply_diff() {
        use chatty_core::models::message_types::{ToolCallBlock, ToolCallState, ToolSource};
        let tool = ToolCallBlock {
            id: "d1".into(),
            tool_name: "apply_diff".into(),
            display_name: "apply_diff".into(),
            input:
                r#"{"path":"src/main.rs","old_content":"fn old()\n","new_content":"fn new()\n"}"#
                    .into(),
            output: None,
            output_preview: None,
            state: ToolCallState::Success,
            duration: None,
            text_before: String::new(),
            source: ToolSource::Local,
            execution_engine: None,
        };
        assert_eq!(
            artifact_old_content_from_tool(&tool).as_deref(),
            Some("fn old()\n")
        );
    }

    #[test]
    fn read_source_skips_binary_pdfs() {
        let dir = std::env::temp_dir();
        let pdf = dir.join("artifact_kind_skip.pdf");
        let mut file = std::fs::File::create(&pdf).expect("create pdf");
        file.write_all(b"%PDF-1.4 binary\x00\xff").expect("write");
        drop(file);
        assert_eq!(read_artifact_source(&pdf), "");
        let _ = std::fs::remove_file(&pdf);
    }

    /// A `.pptx` is a ZIP; decoding it as UTF-8 is what put OOXML noise in the
    /// Rendered/Source tabs (AGE-138). The extraction goes through the PPTX
    /// parser instead, so this function must refuse the path on its extension
    /// alone.
    ///
    /// The fixture is deliberately **valid UTF-8**: binary bytes would make
    /// this assertion true even without the guard, because
    /// `read_to_string().unwrap_or_default()` also yields `""` for them. Text
    /// on a `.pptx` path is the only fixture that can tell the two apart —
    /// unguarded, it returns `"hello slides"`.
    #[test]
    fn read_source_never_decodes_a_pptx_even_when_it_is_valid_utf8() {
        let dir = std::env::temp_dir();
        let deck = dir.join("artifact_kind_skip.pptx");
        let mut file = std::fs::File::create(&deck).expect("create pptx");
        file.write_all(b"hello slides").expect("write");
        drop(file);
        assert_eq!(
            read_artifact_source(&deck),
            "",
            "the extension decides; a .pptx is never read as text"
        );
        let _ = std::fs::remove_file(&deck);

        // The same holds for the real thing, which is binary. Both routes feed
        // the card's peek popover as well as the panel (artifact_card.rs).
        let binary = dir.join("artifact_kind_skip_binary.pptx");
        std::fs::write(&binary, b"PK\x03\x04\x00\xff binary").expect("write");
        assert_eq!(read_artifact_source(&binary), "");
        let _ = std::fs::remove_file(&binary);
    }

    /// AGE-138: a real deck written by `write_pptx`. The panel must report the
    /// deck's slide count from the parser and must not try to decode the ZIP
    /// as the Source tab's text.
    ///
    /// The tool's arguments are deserialized through
    /// `<WritePptxTool as Tool>::Args` rather than named directly, so this
    /// fixture needs no widening of `pptx_tool`'s public surface — the args
    /// type already derives `Deserialize` for the model to call it.
    #[tokio::test]
    async fn write_pptx_fixture_reports_slides_and_never_decodes_as_source() {
        use chatty_guard::filesystem_service::FileSystemService;
        use chatty_tools_docs::pptx_tool::{WritePptxTool, read_pptx_slides};
        use rig_agent::tool::{Tool, ToolContext};
        use std::sync::Arc;

        let tmp = tempfile::tempdir().expect("tempdir");
        let service = Arc::new(
            FileSystemService::new(tmp.path().to_str().expect("utf8 tmp"))
                .await
                .expect("filesystem service"),
        );
        let deck = tmp.path().join("quarterly.pptx");

        let args: <WritePptxTool as Tool>::Args = serde_json::from_value(serde_json::json!({
            "path": deck.to_str().expect("utf8 path"),
            "slides": [
                {
                    "title": "Agenda",
                    "shapes": [{
                        "type": "bullet_list",
                        "x": 0.8, "y": 1.7, "width": 8.0, "height": 2.2,
                        "items": ["Revenue", "Roadmap"],
                    }],
                },
                { "title": "Revenue", "shapes": [] },
            ],
        }))
        .expect("write_pptx args");

        WritePptxTool::new(service)
            .call(&mut ToolContext::new(), args)
            .await
            .expect("write deck");

        let slides = read_pptx_slides(&deck, false).expect("parse deck");
        assert_eq!(slides.len(), 2, "the pager needs the real slide count");
        assert_eq!(slides[0].title.as_deref(), Some("Agenda"));

        // The Source tab is fed by the parser, never by `read_to_string`.
        // (`read_source_never_decodes_a_pptx_even_when_it_is_valid_utf8` is
        // what proves the guard is load-bearing; a binary fixture cannot.)
        assert_eq!(
            read_artifact_source(&deck),
            "",
            "a .pptx must never be decoded as UTF-8 into the panel"
        );
        let bytes = std::fs::read(&deck).expect("read deck bytes");
        assert!(
            String::from_utf8(bytes).is_err(),
            "a real deck is binary; the panel has nothing to decode"
        );

        // A deck this size opens as its own card in the transcript.
        assert!(is_transcript_artifact_receipt(&deck));
    }

    #[test]
    fn resolve_relative_path_against_workspace() {
        let dir = std::env::temp_dir().join("artifact_kind_resolve_ws");
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("poem.md");
        std::fs::write(&file, "# hi").expect("write");
        let resolved = resolve_artifact_path(Path::new("poem.md"), Some(&dir));
        assert_eq!(resolved, file);
        assert_eq!(read_artifact_source(&resolved), "# hi");
        assert_eq!(artifact_display_path(&file, Some(&dir)), "poem.md");
        assert_eq!(
            artifact_display_path(&dir.join("docs/report.md"), Some(&dir),),
            "docs/report.md"
        );
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn read_source_loads_text_files() {
        let dir = std::env::temp_dir();
        let md = dir.join("artifact_kind_read.md");
        std::fs::write(&md, "# hello").expect("write md");
        assert_eq!(read_artifact_source(&md), "# hello");
        let _ = std::fs::remove_file(&md);
    }

    #[test]
    fn tool_path_and_pdf_tools() {
        assert_eq!(
            tool_file_path(r#"{"path":"docs/report.pdf"}"#),
            Some(PathBuf::from("docs/report.pdf"))
        );
        assert_eq!(
            tool_file_path(r#"{"output_path":"reports/sales.pdf"}"#),
            Some(PathBuf::from("reports/sales.pdf"))
        );
        assert_eq!(
            tool_file_path(r#"{"saved_path":"/tmp/out.pdf","page_count":2}"#),
            Some(PathBuf::from("/tmp/out.pdf"))
        );
        assert!(!is_produced_file_tool(
            "pdf_extract_text",
            r#"{"path":"docs/report.pdf"}"#
        ));
        assert!(is_produced_file_tool(
            "compile_typst",
            r#"{"content":"= Hi","output_path":"out.pdf"}"#
        ));
        let dir = std::env::temp_dir().join("chatty-pdf-artifact-test");
        std::fs::create_dir_all(&dir).expect("temp dir");
        let written = dir.join("out.pdf");
        std::fs::write(&written, b"%PDF-1.4").expect("write pdf");
        assert!(
            is_pdf_artifact_tool(
                "compile_typst",
                r#"{"content":"= Hi","output_path":"out.pdf"}"#,
                Some(&format!(
                    r#"{{"saved_path":"{}","page_count":1}}"#,
                    written.display()
                )),
            ),
            "a compile that wrote its PDF opens in the panel"
        );
        assert!(
            !is_pdf_artifact_tool(
                "compile_typst",
                r#"{"content":"= Hi","output_path":"/abs/never_written.pdf"}"#,
                Some("Error: compile_typst: Typst compilation failed:\nunknown variable"),
            ),
            "a failed compile must not offer a card for a file that does not exist"
        );
        assert!(
            !is_pdf_artifact_tool(
                "compile_typst",
                r#"{"content":"= Hi","output_path":"/abs/never_written.pdf"}"#,
                Some(r#"{"saved_path":"/abs/never_written.pdf","page_count":1}"#),
            ),
            "an absolute path that is not on disk is not openable"
        );
        // A *relative* requested path cannot be judged here — it is resolved
        // against the workspace later — so this predicate still accepts it.
        // Callers are what keep a failed run from reaching the viewer: they
        // require the call to have succeeded.
        assert!(is_pdf_artifact_tool(
            "compile_typst",
            r#"{"content":"= Hi","output_path":"never_written.pdf"}"#,
            Some("Error: compile_typst: Typst compilation failed"),
        ));
        assert!(is_produced_file_tool("write_file", r#"{"path":"a.md"}"#));
        assert!(!is_produced_file_tool(
            "create_directory",
            r#"{"path":"src/components"}"#
        ));
        assert!(!is_produced_file_tool(
            "google_search",
            r#"{"query":"pdf"}"#
        ));
        assert!(!is_pdf_artifact_tool(
            "write_file",
            r#"{"path":"a.md"}"#,
            None
        ));
    }

    #[test]
    fn chart_artifact_from_saved_path() {
        use chatty_core::models::message_types::{ToolCallBlock, ToolCallState, ToolSource};
        let dir = std::env::temp_dir().join("artifact_kind_chart_png");
        let _ = std::fs::create_dir_all(&dir);
        let png = dir.join("sales.png");
        std::fs::write(&png, b"\x89PNG").expect("write png");
        let tool = ToolCallBlock {
            id: "c1".into(),
            tool_name: "create_chart".into(),
            display_name: "Creating chart".into(),
            input: r#"{"chart_type":"bar","save_path":"charts/sales.png","data":[]}"#.into(),
            output: Some(format!(
                r#"{{"chart_type":"bar","data":[],"saved_path":"{}"}}"#,
                png.display()
            )),
            output_preview: None,
            state: ToolCallState::Success,
            duration: None,
            text_before: String::new(),
            source: ToolSource::Local,
            execution_engine: None,
        };
        assert_eq!(chart_artifact_path(&tool), Some(png.clone()));
        // Missing file must not become an artifact path.
        let missing = ToolCallBlock {
            output: Some(
                r#"{"chart_type":"bar","data":[],"saved_path":"/app/charts/missing.png"}"#.into(),
            ),
            ..tool
        };
        assert_eq!(chart_artifact_path(&missing), None);
        let _ = std::fs::remove_file(&png);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn display_title_is_not_unslugified() {
        let path = Path::new("docs/agentic-chat-ui-gpui.md");
        assert_eq!(artifact_file_name(path), "agentic-chat-ui-gpui.md");
        assert_eq!(artifact_meta_line(path), "Document · MD");
        assert_eq!(artifact_panel_title(path), "agentic-chat-ui-gpui.md · MD");
        assert_eq!(artifact_type_token(Path::new("lib.rs")), "Code");
        assert_eq!(
            artifact_meta_line(Path::new("requirements.txt")),
            "Code · TXT"
        );
        assert_eq!(artifact_type_token(Path::new("sales.csv")), "Data");
        assert_eq!(artifact_type_token(Path::new("plot.png")), "Image");
    }

    #[test]
    fn csv_shape_and_peek() {
        let csv = "a,b,c\n1,2,3\n4,5,6\n\n";
        assert_eq!(csv_shape(csv), Some((3, 3)));
        assert_eq!(csv_stat_line(csv).as_deref(), Some("3 rows · 3 columns"));
        assert_eq!(format_count(1240), "1,240");
        assert_eq!(artifact_peek_lines("one\ntwo\nthree\nfour", 2), "one\ntwo");
    }

    #[test]
    fn headings_and_toggle_anchor_stay_on_same_heading() {
        let source = "# Intro\n\npara\n## Details\nmore\n# End\n";
        let headings = markdown_headings(source);
        assert_eq!(headings.len(), 3);
        assert_eq!(headings[1].title, "Details");
        assert_eq!(headings[1].line, 3);

        assert_eq!(
            source_line_from_anchor(&headings, ViewAnchor::BlockIndex(1)),
            3
        );
        assert_eq!(heading_index_for_line(&headings, 4), Some(1));
        assert_eq!(
            block_index_from_anchor(&headings, ViewAnchor::SourceLine(4)),
            Some(1)
        );
    }

    #[test]
    fn opening_another_path_returns_to_docked() {
        use super::super::artifact_view::{ArtifactMode, presentation_on_open};
        assert_eq!(
            presentation_on_open(ArtifactMode::Closed, false),
            ArtifactMode::Docked
        );
        assert_eq!(
            presentation_on_open(ArtifactMode::Full, false),
            ArtifactMode::Docked
        );
        assert_eq!(
            presentation_on_open(ArtifactMode::Full, true),
            ArtifactMode::Full
        );
        assert_eq!(
            presentation_on_open(ArtifactMode::Docked, false),
            ArtifactMode::Docked
        );
    }

    #[test]
    fn transcript_artifact_receipt_allowlist() {
        assert!(is_transcript_artifact_receipt(Path::new("README.md")));
        assert!(is_transcript_artifact_receipt(Path::new("report.pdf")));
        assert!(is_transcript_artifact_receipt(Path::new("chart.png")));
        assert!(is_transcript_artifact_receipt(Path::new("data.csv")));
        assert!(is_transcript_artifact_receipt(Path::new("deck.pptx")));
        // Legacy binary PowerPoint stays out: nothing can render it.
        assert!(!is_transcript_artifact_receipt(Path::new("deck.ppt")));
        assert!(!is_transcript_artifact_receipt(Path::new("index.html")));
        assert!(!is_transcript_artifact_receipt(Path::new("main.rs")));
        assert!(!is_transcript_artifact_receipt(Path::new("app.py")));
    }

    #[test]
    fn artifact_version_changes_when_file_rewritten() {
        let path = std::env::temp_dir().join("artifact_kind_version.md");
        std::fs::write(&path, "v1").expect("write");
        let first = artifact_version(&path).expect("stat");
        std::fs::write(&path, "v2-longer").expect("rewrite");
        let second = artifact_version(&path).expect("stat");
        assert_ne!(first.len, second.len);
        let _ = std::fs::remove_file(&path);
    }

    fn card_reads() -> (usize, u64) {
        CARD_PREVIEW_READS.with(|c| c.get())
    }

    #[test]
    fn card_preview_is_cached_until_the_file_changes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("sales.csv");
        std::fs::write(&path, "a,b\n1,2\n").expect("write");

        let before = card_reads().0;
        let first = card_preview(&path);
        assert_eq!(first.peek, "a,b\n1,2");
        assert_eq!(first.csv_stat.as_deref(), Some("2 rows · 2 columns"));
        assert_eq!(card_reads().0, before + 1);

        let second = card_preview(&path);
        assert_eq!(second, first);
        assert_eq!(card_reads().0, before + 1, "unchanged file read again");

        std::fs::write(&path, "x,y,z\n1,2,3\n4,5,6\n").expect("rewrite");
        let third = card_preview(&path);
        assert_eq!(third.peek, "x,y,z\n1,2,3\n4,5,6");
        assert_eq!(third.csv_stat.as_deref(), Some("3 rows · 3 columns"));
        assert_eq!(card_reads().0, before + 2);
    }

    #[test]
    fn card_preview_peek_reads_only_a_bounded_prefix() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("big.md");
        let line = "x".repeat(99) + "\n";
        std::fs::write(&path, line.repeat(20_000)).expect("write");

        let (reads, bytes) = card_reads();
        let preview = card_preview(&path);
        let (reads_after, bytes_after) = card_reads();
        assert_eq!(reads_after, reads + 1);
        assert!(bytes_after - bytes <= CARD_PEEK_PREFIX_BYTES);
        assert_eq!(preview.peek.lines().count(), CARD_PEEK_LINES);
        assert_eq!(preview.csv_stat, None);
    }

    #[test]
    fn card_preview_prefix_drops_a_character_cut_at_the_bound() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("cut.txt");
        std::fs::write(&path, "aé").expect("write");
        assert_eq!(read_text_prefix(&path, 2), "a");
        assert_eq!(read_text_prefix(&path, 3), "aé");
    }
}
