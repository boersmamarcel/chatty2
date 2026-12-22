use std::sync::Arc;

use rig_agent::tool::{Tool, ToolContext, ToolExecutionError};
use serde::{Deserialize, Serialize};

use chatty_guard::filesystem_service::FileSystemService;

use super::DocxToolError;

#[derive(Deserialize, Serialize)]
pub struct ReadDocxArgs {
    pub path: String,
    /// Whether to include tables as markdown. Defaults to true.
    #[serde(default)]
    pub include_tables: Option<bool>,
    /// Maximum characters to return. Defaults to 50_000.
    #[serde(default)]
    pub max_chars: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct ReadDocxOutput {
    pub path: String,
    pub text: String,
    pub char_count: usize,
    pub truncated: bool,
    pub paragraph_count: usize,
}

#[derive(Clone)]
pub struct ReadDocxTool {
    service: Arc<FileSystemService>,
}

impl ReadDocxTool {
    pub fn new(service: Arc<FileSystemService>) -> Self {
        Self { service }
    }
}

impl Tool for ReadDocxTool {
    const NAME: &'static str = "read_docx";
    type Error = DocxToolError;
    type Args = ReadDocxArgs;
    type Output = ReadDocxOutput;

    fn description(&self) -> String {
        "Read a Word document (.docx) and return its text content as markdown.\n\
                         Returns paragraphs, headings, and optionally tables formatted as markdown.\n\
                         \n\
                         Use this for .docx files — do NOT use read_file (binary garbage).\n\
                         \n\
                         Examples:\n\
                         - Read full document: {\"path\": \"report.docx\"}\n\
                         - Read without tables: {\"path\": \"report.docx\", \"include_tables\": false}\n\
                         - Limit output: {\"path\": \"report.docx\", \"max_chars\": 10000}"
                .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the .docx file, relative to workspace root or absolute within workspace"
                },
                "include_tables": {
                    "type": "boolean",
                    "description": "Include table content as markdown tables. Defaults to true."
                },
                "max_chars": {
                    "type": "integer",
                    "description": "Maximum characters to return. Defaults to 50000."
                }
            },
            "required": ["path"]
        })
    }

    /// Keep the real failure text in front of the user and the model:
    /// rig's default `map_error` redacts it to "the tool failed" (AGE-187).
    fn map_error(&self, error: Self::Error) -> ToolExecutionError {
        chatty_tool_api::tool_error::map_tool_error(Self::NAME, error)
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        args: Self::Args,
    ) -> Result<Self::Output, Self::Error> {
        let (canonical, bytes) = self.service.read_binary_bytes(&args.path).await?;
        let max_chars = args.max_chars.unwrap_or(50_000);
        let include_tables = args.include_tables.unwrap_or(true);
        let requested_path = args.path.clone();
        let (full_text, paragraph_count) = tokio::task::spawn_blocking(move || {
            parse_docx_bytes(bytes, include_tables, &requested_path)
        })
        .await
        .map_err(|e| anyhow::anyhow!("Failed to parse DOCX '{}': {}", args.path, e))??;
        let char_count = full_text.chars().count();
        let truncated = char_count > max_chars;
        let text = if truncated {
            full_text.chars().take(max_chars).collect::<String>() + "\n\n[... truncated ...]"
        } else {
            full_text
        };

        Ok(ReadDocxOutput {
            path: canonical.display().to_string(),
            text,
            char_count,
            truncated,
            paragraph_count,
        })
    }
}

fn parse_docx_bytes(
    bytes: Vec<u8>,
    include_tables: bool,
    requested_path: &str,
) -> anyhow::Result<(String, usize)> {
    let docx = docx_rs::read_docx(&bytes)
        .map_err(|e| anyhow::anyhow!("Failed to parse DOCX '{}': {:?}", requested_path, e))?;

    let mut output_parts: Vec<String> = Vec::new();
    let mut paragraph_count = 0usize;

    for child in &docx.document.children {
        match child {
            docx_rs::DocumentChild::Paragraph(para) => {
                let rendered = render_paragraph(para);
                if !rendered.is_empty() {
                    output_parts.push(rendered);
                    paragraph_count += 1;
                }
            }
            docx_rs::DocumentChild::Table(table) if include_tables => {
                let rendered = render_table(table);
                if !rendered.is_empty() {
                    output_parts.push(rendered);
                    paragraph_count += 1;
                }
            }
            docx_rs::DocumentChild::StructuredDataTag(tag) => {
                let mut blocks = Vec::new();
                render_tag_blocks(tag, include_tables, 0, &mut blocks);
                paragraph_count += blocks.len();
                output_parts.extend(blocks);
            }
            _ => {}
        }
    }

    Ok((output_parts.join("\n\n"), paragraph_count))
}

/// Render a docx paragraph to a markdown string.
fn render_paragraph(para: &docx_rs::Paragraph) -> String {
    // Detect heading style from paragraph properties
    let heading_level = para
        .property
        .style
        .as_ref()
        .and_then(|s| heading_level_from_style(&s.val));

    let mut text = collect_paragraph_text(para);
    if text.trim().is_empty() {
        return String::new();
    }
    if heading_level.is_some() {
        // A heading stays on one line.
        text = text.replace(['\r', '\n'], " ");
    }

    match heading_level {
        Some(1) => format!("# {}", text.trim()),
        Some(2) => format!("## {}", text.trim()),
        Some(3) => format!("### {}", text.trim()),
        Some(4) => format!("#### {}", text.trim()),
        Some(5) => format!("##### {}", text.trim()),
        _ => text.trim().to_string(),
    }
}

fn heading_level_from_style(style: &str) -> Option<u8> {
    match style {
        "Heading1" | "heading1" | "Heading 1" => Some(1),
        "Heading2" | "heading2" | "Heading 2" => Some(2),
        "Heading3" | "heading3" | "Heading 3" => Some(3),
        "Heading4" | "heading4" | "Heading 4" => Some(4),
        "Heading5" | "heading5" | "Heading 5" => Some(5),
        _ => {
            // Handle "Heading1", "Heading2" etc. with numeric suffix
            if let Some(stripped) = style.strip_prefix("Heading") {
                stripped.trim().parse::<u8>().ok()
            } else {
                None
            }
        }
    }
}

/// Nesting bound for content controls and nested tables, so a made-up file
/// cannot overflow the stack.
const MAX_NESTING: usize = 32;

/// The text of one run: text as it is, a tab as a tab, any break as a newline.
/// Deleted text is left out.
fn run_text(run: &docx_rs::Run) -> String {
    let mut text = String::new();
    for child in &run.children {
        match child {
            docx_rs::RunChild::Text(t) => text.push_str(&t.text),
            docx_rs::RunChild::Tab(_) | docx_rs::RunChild::PTab(_) => text.push('\t'),
            docx_rs::RunChild::Break(_) => text.push('\n'),
            _ => {}
        }
    }
    text
}

fn push_paragraph_children(children: &[docx_rs::ParagraphChild], text: &mut String, depth: usize) {
    if depth > MAX_NESTING {
        return;
    }
    for child in children {
        match child {
            docx_rs::ParagraphChild::Run(run) => text.push_str(&run_text(run)),
            docx_rs::ParagraphChild::Insert(ins) => {
                for c in &ins.children {
                    // Deletions, also inside an insertion, stay out.
                    if let docx_rs::InsertChild::Run(run) = c {
                        text.push_str(&run_text(run));
                    }
                }
            }
            docx_rs::ParagraphChild::Hyperlink(link) => {
                push_paragraph_children(&link.children, text, depth + 1);
            }
            docx_rs::ParagraphChild::StructuredDataTag(tag) => {
                push_tag_inline(tag, text, depth + 1);
            }
            _ => {}
        }
    }
}

/// The text of a content control that sits inside a paragraph.
fn push_tag_inline(tag: &docx_rs::StructuredDataTag, text: &mut String, depth: usize) {
    if depth > MAX_NESTING {
        return;
    }
    for child in &tag.children {
        match child {
            docx_rs::StructuredDataTagChild::Run(run) => text.push_str(&run_text(run)),
            docx_rs::StructuredDataTagChild::Paragraph(p) => {
                push_paragraph_children(&p.children, text, depth + 1)
            }
            docx_rs::StructuredDataTagChild::StructuredDataTag(t) => {
                push_tag_inline(t, text, depth + 1)
            }
            _ => {}
        }
    }
}

fn collect_paragraph_text(para: &docx_rs::Paragraph) -> String {
    let mut text = String::new();
    push_paragraph_children(&para.children, &mut text, 0);
    text
}

/// Render the blocks of a content control at the top of the document, in order.
fn render_tag_blocks(
    tag: &docx_rs::StructuredDataTag,
    include_tables: bool,
    depth: usize,
    out: &mut Vec<String>,
) {
    if depth > MAX_NESTING {
        return;
    }
    let mut runs = String::new();
    let flush = |runs: &mut String, out: &mut Vec<String>| {
        if !runs.trim().is_empty() {
            out.push(runs.trim().to_string());
        }
        runs.clear();
    };
    for child in &tag.children {
        match child {
            docx_rs::StructuredDataTagChild::Run(run) => runs.push_str(&run_text(run)),
            docx_rs::StructuredDataTagChild::Paragraph(p) => {
                flush(&mut runs, out);
                let r = render_paragraph(p);
                if !r.is_empty() {
                    out.push(r);
                }
            }
            docx_rs::StructuredDataTagChild::Table(t) => {
                flush(&mut runs, out);
                if include_tables {
                    let r = render_table(t);
                    if !r.is_empty() {
                        out.push(r);
                    }
                }
            }
            docx_rs::StructuredDataTagChild::StructuredDataTag(t) => {
                flush(&mut runs, out);
                render_tag_blocks(t, include_tables, depth + 1, out);
            }
            _ => {}
        }
    }
    flush(&mut runs, out);
}

/// Texts of a content control inside a table cell, in order.
fn tag_cell_texts(tag: &docx_rs::StructuredDataTag, depth: usize, out: &mut Vec<String>) {
    if depth > MAX_NESTING {
        return;
    }
    let mut runs = String::new();
    let flush = |runs: &mut String, out: &mut Vec<String>| {
        if !runs.trim().is_empty() {
            out.push(runs.trim().to_string());
        }
        runs.clear();
    };
    for child in &tag.children {
        match child {
            docx_rs::StructuredDataTagChild::Run(run) => runs.push_str(&run_text(run)),
            docx_rs::StructuredDataTagChild::Paragraph(p) => {
                flush(&mut runs, out);
                push_nonempty(collect_paragraph_text(p), out);
            }
            docx_rs::StructuredDataTagChild::Table(t) => {
                flush(&mut runs, out);
                push_nonempty(flat_table_text(t, depth + 1), out);
            }
            docx_rs::StructuredDataTagChild::StructuredDataTag(t) => {
                flush(&mut runs, out);
                tag_cell_texts(t, depth + 1, out);
            }
            _ => {}
        }
    }
    flush(&mut runs, out);
}

fn push_nonempty(text: String, out: &mut Vec<String>) {
    let t = text.trim();
    if !t.is_empty() {
        out.push(t.to_string());
    }
}

/// The texts of a table's cells, joined with spaces (used for a table nested in a cell).
fn flat_table_text(table: &docx_rs::Table, depth: usize) -> String {
    if depth > MAX_NESTING {
        return String::new();
    }
    let mut parts = Vec::new();
    for row_child in &table.rows {
        let docx_rs::TableChild::TableRow(row) = row_child;
        for cell_child in &row.cells {
            let docx_rs::TableRowChild::TableCell(cell) = cell_child;
            push_nonempty(cell_text(cell, depth), &mut parts);
        }
    }
    parts.join(" ")
}

/// The text of one cell, safe inside a markdown table row.
fn cell_text(cell: &docx_rs::TableCell, depth: usize) -> String {
    let mut parts = Vec::new();
    for c in &cell.children {
        match c {
            docx_rs::TableCellContent::Paragraph(p) => {
                push_nonempty(collect_paragraph_text(p), &mut parts)
            }
            docx_rs::TableCellContent::Table(t) => {
                push_nonempty(flat_table_text(t, depth + 1), &mut parts)
            }
            docx_rs::TableCellContent::StructuredDataTag(tag) => {
                tag_cell_texts(tag, depth + 1, &mut parts)
            }
            _ => {}
        }
    }
    let joined = parts.join(" ");
    let mut out = String::with_capacity(joined.len());
    for ch in joined.chars() {
        match ch {
            '\n' | '\r' | '\t' => out.push(' '),
            '|' => out.push_str("\\|"),
            c => out.push(c),
        }
    }
    out
}

/// Render a DOCX table as a markdown table string.
fn render_table(table: &docx_rs::Table) -> String {
    let mut rows: Vec<Vec<String>> = Vec::new();

    for row_child in &table.rows {
        let docx_rs::TableChild::TableRow(row) = row_child;
        let mut cells: Vec<String> = Vec::new();
        for cell_child in &row.cells {
            let docx_rs::TableRowChild::TableCell(cell) = cell_child;
            let cell_text = cell_text(cell, 0);
            cells.push(cell_text);
        }
        if !cells.is_empty() {
            rows.push(cells);
        }
    }

    if rows.is_empty() {
        return String::new();
    }

    // Build markdown table
    let col_count = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    let mut lines: Vec<String> = Vec::new();

    for (i, row) in rows.iter().enumerate() {
        let padded: Vec<String> = (0..col_count)
            .map(|c| row.get(c).cloned().unwrap_or_default())
            .collect();
        lines.push(format!("| {} |", padded.join(" | ")));
        if i == 0 {
            // separator
            let sep = (0..col_count)
                .map(|_| "---")
                .collect::<Vec<_>>()
                .join(" | ");
            lines.push(format!("| {} |", sep));
        }
    }

    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use docx_rs::{
        Delete, Docx, Insert, Paragraph, Run, StructuredDataTag, Table, TableCell, TableRow,
    };

    use super::parse_docx_bytes;

    fn bytes(docx: Docx) -> Vec<u8> {
        let mut buf = std::io::Cursor::new(Vec::new());
        docx.build().pack(&mut buf).unwrap();
        buf.into_inner()
    }

    fn read(docx: Docx, include_tables: bool) -> (String, usize) {
        parse_docx_bytes(bytes(docx), include_tables, "t.docx").unwrap()
    }

    fn para(text: &str) -> Paragraph {
        Paragraph::new().add_run(Run::new().add_text(text))
    }

    fn table(cells: Vec<TableCell>) -> Table {
        Table::new(vec![TableRow::new(cells)])
    }

    #[test]
    fn insertion_is_read_and_deletion_is_not() {
        let p = Paragraph::new()
            .add_run(Run::new().add_text("plain "))
            .add_insert(Insert::new(Run::new().add_text("added ")))
            .add_delete(Delete::new().add_run(Run::new().add_delete_text("removed ")))
            .add_run(Run::new().add_text("end"));
        let (text, _) = read(Docx::new().add_paragraph(p), true);
        assert_eq!(text, "plain added end");
    }

    #[test]
    fn content_control_gives_paragraph_and_table_in_place() {
        let tag = StructuredDataTag::new()
            .add_paragraph(para("inside"))
            .add_table(table(vec![TableCell::new().add_paragraph(para("cell"))]));
        let docx = Docx::new()
            .add_paragraph(para("before"))
            .add_structured_data_tag(tag)
            .add_paragraph(para("after"));
        let (text, count) = read(docx.clone(), true);
        assert_eq!(text, "before\n\ninside\n\n| cell |\n| --- |\n\nafter");
        assert_eq!(count, 4);
        let (text, count) = read(docx, false);
        assert_eq!(text, "before\n\ninside\n\nafter");
        assert_eq!(count, 3);
    }

    #[test]
    fn nested_content_controls_and_cell_content_controls() {
        let inner = StructuredDataTag::new().add_paragraph(para("deep"));
        let outer = StructuredDataTag::new().add_paragraph(para("top"));
        let docx = Docx::new()
            .add_structured_data_tag(outer)
            .add_table(table(vec![TableCell::new().add_structured_data_tag(inner)]));
        let (text, _) = read(docx, true);
        assert!(text.contains("top"));
        assert!(text.contains("| deep |"));
    }

    #[test]
    fn tab_and_break_are_kept() {
        let p = Paragraph::new().add_run(Run::new().add_text("Total").add_tab().add_text("1,250"));
        let (text, _) = read(Docx::new().add_paragraph(p), true);
        assert_eq!(text, "Total\t1,250");
        let p = Paragraph::new().add_run(
            Run::new()
                .add_text("line one")
                .add_break(docx_rs::BreakType::TextWrapping)
                .add_text("line two"),
        );
        let (text, _) = read(Docx::new().add_paragraph(p), true);
        assert_eq!(text, "line one\nline two");
    }

    #[test]
    fn heading_break_becomes_space() {
        let p = Paragraph::new().style("Heading1").add_run(
            Run::new()
                .add_text("One")
                .add_break(docx_rs::BreakType::TextWrapping)
                .add_text("Title"),
        );
        let (text, _) = read(Docx::new().add_paragraph(p), true);
        assert_eq!(text, "# One Title");
    }

    #[test]
    fn pipe_tab_and_newline_in_cell_keep_the_table_valid() {
        let cell_a = TableCell::new().add_paragraph(para("a|b"));
        let cell_b = TableCell::new().add_paragraph(
            Paragraph::new().add_run(
                Run::new()
                    .add_text("x")
                    .add_tab()
                    .add_text("y")
                    .add_break(docx_rs::BreakType::TextWrapping)
                    .add_text("z"),
            ),
        );
        let t = Table::new(vec![
            TableRow::new(vec![
                TableCell::new().add_paragraph(para("h1")),
                TableCell::new().add_paragraph(para("h2")),
            ]),
            TableRow::new(vec![cell_a, cell_b]),
        ]);
        let (text, _) = read(Docx::new().add_table(t), true);
        assert_eq!(text, "| h1 | h2 |\n| --- | --- |\n| a\\|b | x y z |");
    }

    #[test]
    fn nested_table_text_is_in_its_cell() {
        let nested = table(vec![
            TableCell::new().add_paragraph(para("n1")),
            TableCell::new().add_paragraph(para("n2")),
        ]);
        let outer = table(vec![
            TableCell::new()
                .add_paragraph(para("outer"))
                .add_table(nested),
            TableCell::new().add_paragraph(para("next")),
        ]);
        let (text, _) = read(Docx::new().add_table(outer), true);
        assert_eq!(text, "| outer n1 n2 | next |\n| --- | --- |");
    }
}
