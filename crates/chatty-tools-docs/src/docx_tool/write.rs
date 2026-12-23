use std::io::Cursor;
use std::sync::Arc;

use anyhow::Context;
use rig_agent::tool::{Tool, ToolContext, ToolExecutionError};
use serde::{Deserialize, Serialize};

use chatty_guard::filesystem_service::FileSystemService;
use chatty_tool_api::execution_types::ApprovalMode;
use chatty_tool_api::write_approval_store::request_write_approval;
use chatty_tool_api::write_approval_store::{PendingWriteApprovals, WriteOperation};

use super::DocxToolError;

#[derive(Deserialize, Serialize)]
pub struct WriteDocxArgs {
    pub path: String,
    /// Document content in simplified markdown:
    /// - `# Heading 1`, `## Heading 2`, `### Heading 3`
    /// - Plain paragraphs (blank-line separated)
    /// - `- item` for bullet lists
    /// - `| col1 | col2 |` markdown tables
    pub content: String,
}

#[derive(Debug, Serialize)]
pub struct WriteDocxOutput {
    pub path: String,
    pub bytes_written: usize,
    pub paragraphs_written: usize,
}

#[derive(Clone)]
pub struct WriteDocxTool {
    service: Arc<FileSystemService>,
    write_approval: Option<(ApprovalMode, PendingWriteApprovals)>,
    /// Where a relative `path` goes, inside the workspace (AGE-1747).
    /// `None`: relative to the workspace root, as always.
    output_root: Option<std::path::PathBuf>,
}

impl WriteDocxTool {
    pub fn new(service: Arc<FileSystemService>) -> Self {
        Self {
            service,
            write_approval: None,
            output_root: None,
        }
    }

    /// Place a relative `path` under `output_root` (the execution
    /// settings' `output_root`, AGE-1747); `None` keeps today's behaviour.
    pub fn with_output_root(mut self, output_root: Option<std::path::PathBuf>) -> Self {
        self.output_root = output_root;
        self
    }

    /// Ask for write approval under `mode` before every write (AGE-1096,
    /// ADR-0023 § 2). The agent factory always sets this; `new` alone is for
    /// callers that are not an agent (deck rendering, tests).
    pub fn with_write_approval(
        mut self,
        mode: ApprovalMode,
        pending: PendingWriteApprovals,
    ) -> Self {
        self.write_approval = Some((mode, pending));
        self
    }
}

impl Tool for WriteDocxTool {
    const NAME: &'static str = "write_docx";
    type Error = DocxToolError;
    type Args = WriteDocxArgs;
    type Output = WriteDocxOutput;

    fn description(&self) -> String {
        "Create a Word document (.docx) from simplified markdown content.\n\
                         The path must end in .docx.\n\
                         Supports headings (#/##/###), paragraphs, bullet lists (- item), and tables.\n\
                         \n\
                         Content format:\n\
                         - Headings: lines starting with `#`, `##`, or `###`\n\
                         - Paragraphs: plain text separated by blank lines\n\
                         - Bullet list: lines starting with `- ` or `* `\n\
                         - Table: `| col1 | col2 |` rows with separator `|---|---|`\n\
                         \n\
                         Examples:\n\
                         - Simple doc: {\"path\": \"report.docx\", \"content\": \"# Title\\n\\nParagraph text.\"}\n\
                         - With table: {\"path\": \"data.docx\", \"content\": \"# Summary\\n\\n| Name | Value |\\n|---|---|\\n| Alice | 100 |\"}".to_string()
            + &chatty_tool_api::path_utils::output_root_note(self.output_root.as_deref(), "path")
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to write the .docx file, relative to workspace root or absolute within workspace"
                },
                "content": {
                    "type": "string",
                    "description": "Document content in simplified markdown (headings, paragraphs, bullets, tables)"
                }
            },
            "required": ["path", "content"]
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
        let is_docx = std::path::Path::new(&args.path)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("docx"));
        if !is_docx {
            return Err(anyhow::anyhow!(
                "write_docx only writes .docx files; '{}' does not end in .docx",
                args.path
            )
            .into());
        }

        let path =
            chatty_tool_api::path_utils::under_output_root(self.output_root.as_deref(), &args.path);
        let canonical = self.service.resolve_new_path(&path).await?;

        if let Some((mode, pending)) = &self.write_approval {
            let approved = request_write_approval(
                pending,
                mode,
                WriteOperation::WriteFile {
                    path: canonical.display().to_string(),
                    // `symlink_metadata`: a link is not shown as its target (AGE-1113).
                    is_overwrite: chatty_guard::no_follow_write::entry_exists(&canonical),
                    content_preview: format!(
                        "Word document from {} bytes of markdown",
                        args.content.len()
                    ),
                },
            )
            .await?;
            if !approved {
                return Err(anyhow::anyhow!("Write denied by user").into());
            }
        }

        // Ensure parent directory exists
        if let Some(parent) = canonical.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create directory '{}'", parent.display()))?;
        }

        let (docx_bytes, paragraphs_written) = build_docx(&args.content)?;
        let bytes_written = docx_bytes.len();

        // Never through a symlink at the target (AGE-1113).
        chatty_guard::no_follow_write::write_no_follow(&canonical, &docx_bytes)
            .map_err(|e| anyhow::anyhow!("Failed to write '{}': {e}", canonical.display()))?;

        Ok(WriteDocxOutput {
            path: canonical.display().to_string(),
            bytes_written,
            paragraphs_written,
        })
    }
}

/// One block of the document, before it is turned into Word parts.
#[derive(Debug, PartialEq, Eq)]
enum Block {
    Heading(u8, String),
    Paragraph(String),
    Bullets(Vec<String>),
    /// Items as written, with their number.
    Numbered(Vec<String>),
    Table(Vec<Vec<String>>),
}

/// Parse simplified markdown content and build a DOCX document, returning the raw bytes.
fn build_docx(content: &str) -> Result<(Vec<u8>, usize), DocxToolError> {
    use docx_rs::*;

    let mut doc = Docx::new();
    for (level, size) in [(1, 40), (2, 32), (3, 28), (4, 24), (5, 22)] {
        let id = format!("Heading{level}");
        doc = doc.add_style(
            Style::new(&id, StyleType::Paragraph)
                .name(format!("Heading {level}"))
                .bold()
                .size(size),
        );
    }
    doc = doc.add_style(Style::new("ListParagraph", StyleType::Paragraph).name("List Paragraph"));
    let mut paragraphs_written = 0usize;

    for block in parse_blocks(content) {
        let is_bullets = matches!(block, Block::Bullets(_));
        match block {
            Block::Heading(level, text) => {
                let style = match level {
                    1 => "Heading1",
                    2 => "Heading2",
                    3 => "Heading3",
                    4 => "Heading4",
                    _ => "Heading5",
                };
                let para = Paragraph::new()
                    .add_run(Run::new().add_text(text))
                    .style(style);
                doc = doc.add_paragraph(para);
                paragraphs_written += 1;
            }
            Block::Paragraph(text) => {
                doc = doc.add_paragraph(Paragraph::new().add_run(Run::new().add_text(text)));
                paragraphs_written += 1;
            }
            Block::Bullets(items) | Block::Numbered(items) => {
                let bullets = is_bullets;
                for text in items {
                    let text = if bullets { format!("• {text}") } else { text };
                    let para = Paragraph::new()
                        .add_run(Run::new().add_text(text))
                        .style("ListParagraph");
                    doc = doc.add_paragraph(para);
                    paragraphs_written += 1;
                }
            }
            Block::Table(rows) => {
                let col_count = rows.iter().map(Vec::len).max().unwrap_or(0);
                let table_rows: Vec<TableRow> = rows
                    .iter()
                    .enumerate()
                    .map(|(row_idx, row)| {
                        let cells = (0..col_count)
                            .map(|col| {
                                let text = row.get(col).map(String::as_str).unwrap_or("");
                                let mut run = Run::new().add_text(text);
                                if row_idx == 0 {
                                    run = run.bold();
                                }
                                TableCell::new().add_paragraph(Paragraph::new().add_run(run))
                            })
                            .collect();
                        TableRow::new(cells)
                    })
                    .collect();
                doc = doc.add_table(Table::new(table_rows));
                paragraphs_written += 1;
            }
        }
    }

    let mut buf = Cursor::new(Vec::<u8>::new());
    doc.build()
        .pack(&mut buf)
        .map_err(|e| anyhow::anyhow!("Failed to pack DOCX: {}", e))?;
    let bytes = buf.into_inner();

    Ok((bytes, paragraphs_written))
}

/// Heading level and text of a `#`..`######` line.
fn heading(line: &str) -> Option<(u8, String)> {
    let t = line.trim();
    let hashes = t.chars().take_while(|&c| c == '#').count();
    if (1..=6).contains(&hashes) && t[hashes..].starts_with(' ') {
        Some((hashes as u8, t[hashes..].trim().to_string()))
    } else {
        None
    }
}

fn bullet_item(line: &str) -> Option<String> {
    let t = line.trim_start_matches([' ', '\t']);
    let rest = t.strip_prefix("- ").or_else(|| t.strip_prefix("* "))?;
    Some(rest.trim().to_string())
}

fn numbered_item(line: &str) -> Option<String> {
    let t = line.trim_start_matches([' ', '\t']);
    let digits = t.chars().take_while(char::is_ascii_digit).count();
    let rest = &t[digits..];
    if digits > 0 && (rest.starts_with(". ") || rest.starts_with(") ")) {
        Some(t.trim().to_string())
    } else {
        None
    }
}

fn is_rule(line: &str) -> bool {
    let t = line.trim();
    t.len() >= 3
        && ["-", "*", "_"]
            .iter()
            .any(|c| t.chars().all(|x| c.starts_with(x)))
}

fn is_row(line: &str) -> bool {
    line.trim_start().starts_with('|')
}

/// Cut a table row into cells at each `|` without a backslash before it.
fn split_row(line: &str) -> Vec<String> {
    let mut t = line.trim();
    t = t.strip_prefix('|').unwrap_or(t);
    if !t.ends_with("\\|") {
        t = t.strip_suffix('|').unwrap_or(t);
    }
    let mut cells = Vec::new();
    let mut cell = String::new();
    let mut chars = t.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && chars.peek() == Some(&'|') {
            cell.push('|');
            chars.next();
        } else if c == '|' {
            cells.push(cell.trim().to_string());
            cell.clear();
        } else {
            cell.push(c);
        }
    }
    cells.push(cell.trim().to_string());
    cells
}

/// The line under a table header: only `|`, `-`, `:` and spaces, a `-` in each cell.
fn is_separator(line: &str) -> bool {
    is_row(line)
        && line
            .chars()
            .all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'))
        && split_row(line).iter().all(|c| c.contains('-'))
}

/// Turn the content into blocks, line by line, whether or not blank lines
/// separate the parts.
fn parse_blocks(content: &str) -> Vec<Block> {
    fn flush_para(para: &mut Vec<String>, blocks: &mut Vec<Block>) {
        if !para.is_empty() {
            blocks.push(Block::Paragraph(para.join(" ")));
            para.clear();
        }
    }
    fn flush_list(list: &mut Option<(bool, Vec<String>)>, blocks: &mut Vec<Block>) {
        if let Some((numbered, items)) = list.take() {
            blocks.push(if numbered {
                Block::Numbered(items)
            } else {
                Block::Bullets(items)
            });
        }
    }

    let lines: Vec<&str> = content.lines().collect();
    let mut blocks = Vec::new();
    let mut para: Vec<String> = Vec::new();
    let mut list: Option<(bool, Vec<String>)> = None;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        if line.trim().is_empty() || is_rule(line) {
            flush_para(&mut para, &mut blocks);
            flush_list(&mut list, &mut blocks);
            continue;
        }
        let item = bullet_item(line)
            .map(|t| (false, t))
            .or_else(|| numbered_item(line).map(|t| (true, t)));
        if let Some((numbered, text)) = item {
            flush_para(&mut para, &mut blocks);
            if list.as_ref().is_some_and(|(n, _)| *n != numbered) {
                flush_list(&mut list, &mut blocks);
            }
            list.get_or_insert_with(|| (numbered, Vec::new()))
                .1
                .push(text);
            continue;
        }
        if let Some((_, items)) = list.as_mut()
            && line.starts_with([' ', '\t'])
            && let Some(last) = items.last_mut()
        {
            last.push(' ');
            last.push_str(line.trim());
            continue;
        }
        flush_list(&mut list, &mut blocks);
        if let Some((level, text)) = heading(line) {
            flush_para(&mut para, &mut blocks);
            blocks.push(Block::Heading(level, text));
        } else if is_row(line) && i < lines.len() && is_row(lines[i]) {
            flush_para(&mut para, &mut blocks);
            let mut rows = vec![split_row(line)];
            if is_separator(lines[i]) {
                i += 1;
            }
            while i < lines.len() && is_row(lines[i]) {
                rows.push(split_row(lines[i]));
                i += 1;
            }
            blocks.push(Block::Table(rows));
        } else {
            para.push(line.trim().to_string());
        }
    }
    flush_para(&mut para, &mut blocks);
    flush_list(&mut list, &mut blocks);
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn heading_paragraph_list_without_blank_lines() {
        let b = parse_blocks("## Results\nRevenue grew.\n- a\n- b");
        assert_eq!(
            b,
            vec![
                Block::Heading(2, "Results".into()),
                Block::Paragraph("Revenue grew.".into()),
                Block::Bullets(s(&["a", "b"])),
            ]
        );
        let spaced = parse_blocks("## Results\n\nRevenue grew.\n\n- a\n- b");
        assert_eq!(b, spaced);
    }

    #[test]
    fn sentence_then_list_and_numbered() {
        assert_eq!(
            parse_blocks("We found:\n- one\n- two"),
            vec![
                Block::Paragraph("We found:".into()),
                Block::Bullets(s(&["one", "two"]))
            ]
        );
        assert_eq!(
            parse_blocks("1. one\n2) two"),
            vec![Block::Numbered(s(&["1. one", "2) two"]))]
        );
    }

    #[test]
    fn table_with_text_under_it() {
        let b = parse_blocks("| A | B |\n|---|---|\n| 1 | 2 |\nSource: annual report");
        assert_eq!(
            b,
            vec![
                Block::Table(vec![s(&["A", "B"]), s(&["1", "2"])]),
                Block::Paragraph("Source: annual report".into())
            ]
        );
    }

    #[test]
    fn table_keeps_dash_and_empty_cells() {
        let b = parse_blocks("| A | B |\n|---|:-:|\n| - | - |\n|| 5 |");
        assert_eq!(
            b,
            vec![Block::Table(vec![
                s(&["A", "B"]),
                s(&["-", "-"]),
                s(&["", "5"])
            ])]
        );
    }

    #[test]
    fn escaped_pipe_is_one_cell() {
        let b = parse_blocks("| x | y |\n|---|---|\n| a\\|b | c |");
        assert_eq!(
            b,
            vec![Block::Table(vec![s(&["x", "y"]), s(&["a|b", "c"])])]
        );
    }

    #[test]
    fn indented_bullet_and_continuation() {
        assert_eq!(
            parse_blocks("  - x\n    more\n\ttext"),
            vec![Block::Bullets(s(&["x more text"]))]
        );
    }

    #[test]
    fn rules_dropped_and_deep_heading() {
        assert_eq!(
            parse_blocks("a\n---\nb\n***\n###### deep"),
            vec![
                Block::Paragraph("a".into()),
                Block::Paragraph("b".into()),
                Block::Heading(6, "deep".into())
            ]
        );
    }

    #[test]
    fn empty_content_gives_no_blocks() {
        assert!(parse_blocks("").is_empty());
        assert!(parse_blocks("\n  \n\n").is_empty());
        assert!(build_docx("").is_ok());
    }

    #[test]
    fn wrapped_lines_join_into_one_paragraph() {
        assert_eq!(
            parse_blocks("one\ntwo\n\nthree"),
            vec![
                Block::Paragraph("one two".into()),
                Block::Paragraph("three".into())
            ]
        );
        assert_eq!(build_docx("one\ntwo").unwrap().1, 1);
        assert!(matches!(
            parse_blocks("para\n## H").as_slice(),
            [Block::Paragraph(_), Block::Heading(2, _)]
        ));
        assert!(matches!(
            parse_blocks("para\n- a").as_slice(),
            [Block::Paragraph(_), Block::Bullets(_)]
        ));
    }

    #[test]
    fn styles_exist_and_bullets_have_marker() {
        let (bytes, _) = build_docx("# T\n\n- a\n\n1. a").unwrap();
        let docx = docx_rs::read_docx(&bytes).unwrap();
        assert!(docx.styles.find_style_by_id("Heading1").is_some());
        assert!(docx.styles.find_style_by_id("ListParagraph").is_some());
        use docx_rs::{DocumentChild, ParagraphChild, RunChild};
        let mut texts = Vec::new();
        for child in &docx.document.children {
            if let DocumentChild::Paragraph(p) = child {
                let text: String = p
                    .children
                    .iter()
                    .filter_map(|c| match c {
                        ParagraphChild::Run(r) => Some(r),
                        _ => None,
                    })
                    .flat_map(|r| r.children.iter())
                    .filter_map(|c| match c {
                        RunChild::Text(t) => Some(t.text.clone()),
                        _ => None,
                    })
                    .collect();
                texts.push(text);
            }
        }
        assert_eq!(texts, ["T", "• a", "1. a"]);
    }

    #[test]
    fn only_the_heading_line_has_heading_style() {
        use docx_rs::{DocumentChild, ParagraphChild, RunChild};
        let (bytes, n) = build_docx("## Results\nRevenue grew.\n- a\n- b").unwrap();
        assert_eq!(n, 4);
        let docx = docx_rs::read_docx(&bytes).unwrap();
        let mut found = Vec::new();
        for child in &docx.document.children {
            if let DocumentChild::Paragraph(p) = child {
                let text: String = p
                    .children
                    .iter()
                    .filter_map(|c| match c {
                        ParagraphChild::Run(r) => Some(r),
                        _ => None,
                    })
                    .flat_map(|r| r.children.iter())
                    .filter_map(|c| match c {
                        RunChild::Text(t) => Some(t.text.clone()),
                        _ => None,
                    })
                    .collect();
                let style = p.property.style.as_ref().map(|s| s.val.clone());
                found.push((text, style));
            }
        }
        let headings: Vec<_> = found
            .iter()
            .filter(|(_, st)| st.as_deref().is_some_and(|v| v.starts_with("Heading")))
            .collect();
        assert_eq!(headings.len(), 1, "{found:?}");
        assert_eq!(headings[0].0, "Results");
    }
}
