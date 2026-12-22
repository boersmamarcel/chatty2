use calamine::{Reader, open_workbook_auto};
use rig_agent::tool::{Tool, ToolContext, ToolExecutionError};
use rust_xlsxwriter::{Formula, Workbook};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;
use tracing::warn;
use umya_spreadsheet::{reader, writer};

use chatty_guard::filesystem_service::FileSystemService;
use chatty_tool_api::execution_types::ApprovalMode;
use chatty_tool_api::write_approval_store::{PendingWriteApprovals, WriteOperation};

use super::ExcelToolError;
use super::formula_eval::{
    CellInput, Evaluation, WorkbookModel, XlError, XlValue, col_letters, evaluate,
};
use super::parsing::{
    build_format, calamine_to_json, parse_cell_ref, parse_range, write_cell_value,
};
use super::row_refs::shift_formula_rows;
use super::write::{CellFormatSpec, formula_warning};

// Re-use the write approval helper from filesystem_write_tool
use chatty_tool_api::write_approval_store::request_write_approval;

fn excel_cell_value_schema() -> Value {
    serde_json::json!({
        "anyOf": [
            { "type": "string" },
            { "type": "number" },
            { "type": "boolean" },
            { "type": "null" }
        ]
    })
}

fn excel_cell_matrix_schema() -> Value {
    serde_json::json!({
        "type": "array",
        "items": {
            "type": "array",
            "items": excel_cell_value_schema()
        }
    })
}

fn operation_type_schema(operation: &str) -> Value {
    serde_json::json!({
        "type": "string",
        "enum": [operation]
    })
}

fn edit_excel_parameters_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "path": {
                "type": "string",
                "description": "Path to the existing Excel file"
            },
            "output_path": {
                "type": "string",
                "description": "Optional output path for the edited workbook. If omitted, the input file is edited in place."
            },
            "operations": {
                "type": "array",
                "description": "Array of edit operations to apply in order",
                "items": {
                    "anyOf": [
                        {
                            "type": "object",
                            "properties": {
                                "type": operation_type_schema("set_cell"),
                                "sheet": { "type": "string" },
                                "cell": { "type": "string", "description": "Cell reference, e.g. 'B2'" },
                                "value": excel_cell_value_schema()
                            },
                            "required": ["type", "sheet", "cell", "value"]
                        },
                        {
                            "type": "object",
                            "properties": {
                                "type": operation_type_schema("set_range"),
                                "sheet": { "type": "string" },
                                "start_cell": { "type": "string", "description": "Top-left cell, e.g. 'A1'" },
                                "data": excel_cell_matrix_schema()
                            },
                            "required": ["type", "sheet", "start_cell", "data"]
                        },
                        {
                            "type": "object",
                            "properties": {
                                "type": operation_type_schema("add_sheet"),
                                "name": { "type": "string" },
                                "data": excel_cell_matrix_schema()
                            },
                            "required": ["type", "name"]
                        },
                        {
                            "type": "object",
                            "properties": {
                                "type": operation_type_schema("delete_rows"),
                                "sheet": { "type": "string" },
                                "start_row": { "type": "integer", "description": "1-based row index" },
                                "count": { "type": "integer" }
                            },
                            "required": ["type", "sheet", "start_row", "count"]
                        },
                        {
                            "type": "object",
                            "properties": {
                                "type": operation_type_schema("set_formula"),
                                "sheet": { "type": "string" },
                                "cell": { "type": "string" },
                                "formula": { "type": "string" }
                            },
                            "required": ["type", "sheet", "cell", "formula"]
                        },
                        {
                            "type": "object",
                            "properties": {
                                "type": operation_type_schema("format_range"),
                                "sheet": { "type": "string" },
                                "range": { "type": "string" },
                                "bold": { "type": "boolean" },
                                "italic": { "type": "boolean" },
                                "font_color": { "type": "string" },
                                "bg_color": { "type": "string" },
                                "number_format": { "type": "string" },
                                "border": { "type": "string" }
                            },
                            "required": ["type", "sheet", "range"]
                        }
                    ]
                }
            }
        },
        "required": ["path", "operations"]
    })
}

#[derive(Deserialize, Serialize)]
pub struct EditExcelArgs {
    pub path: String,
    #[serde(default)]
    pub output_path: Option<String>,
    pub operations: Vec<EditOperation>,
}

#[derive(Deserialize, Serialize, Clone)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EditOperation {
    SetCell {
        sheet: String,
        cell: String,
        value: Value,
    },
    SetRange {
        sheet: String,
        start_cell: String,
        data: Vec<Vec<Value>>,
    },
    AddSheet {
        name: String,
        #[serde(default)]
        data: Vec<Vec<Value>>,
    },
    DeleteRows {
        sheet: String,
        start_row: usize,
        count: usize,
    },
    SetFormula {
        sheet: String,
        cell: String,
        formula: String,
    },
    FormatRange {
        sheet: String,
        range: String,
        #[serde(default)]
        bold: Option<bool>,
        #[serde(default)]
        italic: Option<bool>,
        #[serde(default)]
        font_color: Option<String>,
        #[serde(default)]
        bg_color: Option<String>,
        #[serde(default)]
        number_format: Option<String>,
        #[serde(default)]
        border: Option<String>,
    },
}

#[derive(Debug, Serialize)]
pub struct EditExcelOutput {
    pub path: String,
    pub operations_applied: usize,
    pub sheets: Vec<String>,
    pub message: String,
    pub warning: Option<String>,
}

#[derive(Clone)]
pub struct EditExcelTool {
    service: Arc<FileSystemService>,
    approval_mode: ApprovalMode,
    pending_approvals: PendingWriteApprovals,
    /// Where a relative `output_path` goes, inside the workspace (AGE-1747).
    /// `None`: relative to the workspace root, as always.
    output_root: Option<std::path::PathBuf>,
}

impl EditExcelTool {
    pub fn new(
        service: Arc<FileSystemService>,
        approval_mode: ApprovalMode,
        pending_approvals: PendingWriteApprovals,
    ) -> Self {
        Self {
            service,
            approval_mode,
            pending_approvals,
            output_root: None,
        }
    }

    /// Place a relative `output_path` under `output_root` (the execution
    /// settings' `output_root`, AGE-1747); an in-place edit stays where it
    /// is, and `None` keeps today's behaviour.
    pub fn with_output_root(mut self, output_root: Option<std::path::PathBuf>) -> Self {
        self.output_root = output_root;
        self
    }
}

/// Internal representation of sheet data for editing.
struct SheetData {
    name: String,
    rows: Vec<Vec<Value>>,
    formulas: Vec<(u32, u16, String)>,
    formats: Vec<(String, CellFormatSpec)>,
}

fn has_xlsx_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("xlsx"))
        .unwrap_or(false)
}

fn write_umya_cell_value(cell: &mut umya_spreadsheet::Cell, value: &Value) {
    match value {
        Value::String(s) => {
            cell.set_value_string(s);
        }
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                cell.set_value_number(i as f64);
            } else if let Some(u) = n.as_u64() {
                cell.set_value_number(u as f64);
            } else if let Some(f) = n.as_f64() {
                cell.set_value_number(f);
            } else {
                cell.set_blank();
            }
        }
        Value::Bool(b) => {
            cell.set_value_bool(*b);
        }
        Value::Null => {
            cell.set_blank();
        }
        Value::Array(_) | Value::Object(_) => {
            warn!("Writing complex JSON value to Excel cell as stringified JSON");
            cell.set_value_string(value.to_string());
        }
    }
}

/// A umya cell's stored value, as the evaluator sees it. Values read from a
/// file are typed lazily; this follows umya's own guess.
fn umya_value(raw: &umya_spreadsheet::CellRawValue) -> XlValue {
    use umya_spreadsheet::CellRawValue;
    match raw {
        CellRawValue::Empty => XlValue::Empty,
        CellRawValue::Numeric(n) => XlValue::Number(*n),
        CellRawValue::Bool(b) => XlValue::Bool(*b),
        CellRawValue::Error(e) => {
            XlValue::Error(XlError::parse(&e.to_string()).unwrap_or(XlError::Value))
        }
        CellRawValue::String(s) => XlValue::Text(s.to_string()),
        CellRawValue::RichText(t) => XlValue::Text(t.text().into_owned()),
        CellRawValue::Lazy(s) => {
            if s.is_empty() {
                XlValue::Empty
            } else if s.eq_ignore_ascii_case("TRUE") {
                XlValue::Bool(true)
            } else if s.eq_ignore_ascii_case("FALSE") {
                XlValue::Bool(false)
            } else if let Some(e) = XlError::parse(s) {
                XlValue::Error(e)
            } else if let Some(n) = s.parse::<f64>().ok().filter(|n| n.is_finite()) {
                XlValue::Number(n)
            } else {
                XlValue::Text(s.to_string())
            }
        }
    }
}

/// Recompute the cached result of every formula in the edited workbook,
/// including cells this edit did not touch (AGE-1790). A formula that
/// cannot be evaluated keeps the cached value it has: Excel's last result
/// for one already in the file, 0 for one this edit set.
fn refresh_cached_results(workbook: &mut umya_spreadsheet::Workbook) -> Evaluation {
    let sheets = workbook.sheet_collection_mut();
    let mut model = WorkbookModel::default();
    for ws in sheets.iter() {
        let s = model.add_sheet(ws.name());
        for cell in ws.collection_to_hashmap().values() {
            let coord = cell.coordinate();
            let (Some(r), Ok(c)) = (
                coord.row_num().checked_sub(1),
                u16::try_from(coord.col_num().saturating_sub(1)),
            ) else {
                continue;
            };
            let input = if cell.is_formula() {
                CellInput::Formula(cell.formula().to_string())
            } else {
                CellInput::Value(umya_value(cell.raw_value()))
            };
            model.set(s, r, c, input);
        }
    }
    let evaluation = evaluate(&model);
    for (s, ws) in sheets.iter_mut().enumerate() {
        for ((r, c), v) in evaluation.sheet_results(s) {
            let cell = ws.cell_mut((u32::from(c) + 1, r + 1));
            match v {
                XlValue::Number(n) => cell.set_formula_result_number(*n),
                XlValue::Text(t) => cell.set_formula_result_string(t.as_str()),
                XlValue::Bool(b) => cell.set_formula_result_bool(*b),
                XlValue::Error(e) => match e.as_str().parse() {
                    Ok(e) => cell.set_formula_result_error(e),
                    Err(_) => cell.set_formula_result_number(0),
                },
                XlValue::Empty => cell.set_formula_result_number(0),
            };
        }
    }
    evaluation
}

/// The most rows a sheet has.
const MAX_SHEET_ROWS: usize = 1_048_576;

/// The rows `delete_rows` removes, as (first row, count), both clamped to the
/// sheet: `None` when there is nothing to remove. Rows count from 1.
fn delete_span(start_row: usize, count: usize) -> Result<Option<(u32, u32)>, ExcelToolError> {
    if start_row == 0 {
        return Err(ExcelToolError::OperationError(anyhow::anyhow!(
            "delete_rows: start_row must be 1 or more, rows count from 1"
        )));
    }
    if count == 0 || start_row > MAX_SHEET_ROWS {
        return Ok(None);
    }
    let count = count.min(MAX_SHEET_ROWS - start_row + 1);
    // Both are at most 1_048_576, so the casts do not cut anything.
    Ok(Some((start_row as u32, count as u32)))
}

/// Delete rows of one sheet of an .xlsx workbook, and adjust the formulas of
/// every sheet that point at it (AGE-3515). umya's workbook-level `remove_row`
/// deletes the rows of every sheet, and its formula code panics on `A:A`, so:
/// new formulas are worked out here, the sheet's formulas are taken out while
/// its own `remove_row` runs, and put back on the cells' new rows. The cached
/// results stay with the cells.
fn delete_rows_xlsx(
    workbook: &mut umya_spreadsheet::Workbook,
    sheet: &str,
    first: u32,
    count: u32,
) {
    let end = first + count;
    let sheets = workbook.sheet_collection_mut();
    let Some(edited) = sheets.iter().position(|ws| ws.name() == sheet) else {
        return;
    };
    let edited_name = sheets[edited].name().to_string();

    for (si, ws) in sheets.iter_mut().enumerate() {
        let own = ws.name().to_string();
        let mut saved = Vec::new();
        for cell in ws.collection_to_hashmap_mut().values_mut() {
            if !cell.is_formula() {
                continue;
            }
            let (col, row) = (cell.coordinate().col_num(), cell.coordinate().row_num());
            let Some(mut obj) = cell.formula_obj().cloned() else {
                continue;
            };
            let new = shift_formula_rows(obj.text(), &own, &edited_name, first, count);
            if let Some(text) = &new {
                obj.set_text(text.as_str());
            }
            if si == edited {
                // Taken out, so umya's own code cannot rewrite or panic on it.
                cell.cell_value_mut().remove_formula();
                if row < first || row >= end {
                    saved.push((col, row, obj));
                }
            } else if new.is_some() {
                cell.cell_value_mut().set_formula_obj(obj);
            }
        }
        if si == edited {
            ws.remove_row(first, count);
            for (col, row, obj) in saved {
                let row = if row >= end { row - count } else { row };
                ws.cell_mut((col, row))
                    .cell_value_mut()
                    .set_formula_obj(obj);
            }
        }
    }
}

/// Gives every cell of a shared (filled-down) formula group its own formula
/// text (AGE-3579). umya keeps a child's text only in a read-only view that the
/// writer ignores, so editing it in place leaves stale values and empty
/// formulas. The cached results stay as they are.
fn unshare_formulas(workbook: &mut umya_spreadsheet::Workbook) {
    use umya_spreadsheet::{CellFormula, CellFormulaValues};
    for ws in workbook.sheet_collection_mut().iter_mut() {
        for cell in ws.cells_mut() {
            let Some(old) = cell.formula_obj() else {
                continue;
            };
            if old.formula_type() != &CellFormulaValues::Shared {
                continue;
            }
            let mut fresh = CellFormula::default();
            fresh.set_text(old.text());
            cell.cell_value_mut().set_formula_obj(fresh);
        }
    }
}

/// Returns the final sheet names and the formula evaluation.
fn apply_preserving_template_edits(
    canonical: &Path,
    output_canonical: &Path,
    operations: &[EditOperation],
) -> Result<(Vec<String>, Evaluation), ExcelToolError> {
    let mut workbook = reader::xlsx::read(canonical).map_err(|e| {
        ExcelToolError::OperationError(anyhow::anyhow!(
            "Failed to open '{}' with style-preserving editor: {}",
            canonical.display(),
            e
        ))
    })?;
    unshare_formulas(&mut workbook);

    for op in operations {
        match op {
            EditOperation::SetCell { sheet, cell, value } => {
                let ws = workbook.sheet_by_name_mut(sheet).map_err(|_| {
                    ExcelToolError::OperationError(anyhow::anyhow!("Sheet '{}' not found", sheet))
                })?;
                let (r, c) = parse_cell_ref(cell)?;
                write_umya_cell_value(ws.cell_mut((u32::from(c) + 1, r + 1)), value);
            }
            EditOperation::SetRange {
                sheet,
                start_cell,
                data,
            } => {
                let (sr, sc) = parse_cell_ref(start_cell)?;
                let ws = workbook.sheet_by_name_mut(sheet).map_err(|_| {
                    ExcelToolError::OperationError(anyhow::anyhow!("Sheet '{}' not found", sheet))
                })?;
                for (ri, row_data) in data.iter().enumerate() {
                    for (ci, val) in row_data.iter().enumerate() {
                        let row = sr + ri as u32 + 1;
                        let col = sc as u32 + ci as u32 + 1;
                        write_umya_cell_value(ws.cell_mut((col, row)), val);
                    }
                }
            }
            EditOperation::AddSheet { name, data } => {
                if workbook.sheet_by_name(name).is_ok() {
                    warn!(sheet = %name, "Sheet already exists, skipping add_sheet");
                    continue;
                }
                workbook.new_sheet(name).map_err(|e| {
                    ExcelToolError::OperationError(anyhow::anyhow!(
                        "Failed to add sheet '{}': {}",
                        name,
                        e
                    ))
                })?;
                let ws = workbook.sheet_by_name_mut(name).map_err(|_| {
                    ExcelToolError::OperationError(anyhow::anyhow!(
                        "Failed to retrieve newly created sheet '{}'",
                        name
                    ))
                })?;
                for (ri, row_data) in data.iter().enumerate() {
                    for (ci, val) in row_data.iter().enumerate() {
                        write_umya_cell_value(ws.cell_mut((ci as u32 + 1, ri as u32 + 1)), val);
                    }
                }
            }
            EditOperation::DeleteRows {
                sheet,
                start_row,
                count,
            } => {
                if workbook.sheet_by_name(sheet).is_err() {
                    return Err(ExcelToolError::OperationError(anyhow::anyhow!(
                        "Sheet '{}' not found",
                        sheet
                    )));
                }
                let Some((first, n)) = delete_span(*start_row, *count)? else {
                    continue;
                };
                delete_rows_xlsx(&mut workbook, sheet, first, n);
            }
            EditOperation::SetFormula {
                sheet,
                cell,
                formula,
            } => {
                let ws = workbook.sheet_by_name_mut(sheet).map_err(|_| {
                    ExcelToolError::OperationError(anyhow::anyhow!("Sheet '{}' not found", sheet))
                })?;
                // A new formula starts at 0, not at the cell's old value;
                // `refresh_cached_results` replaces it when it can (AGE-1790).
                let (r, c) = parse_cell_ref(cell)?;
                ws.cell_mut((u32::from(c) + 1, r + 1))
                    .set_formula(formula.strip_prefix('=').unwrap_or(formula))
                    .set_formula_result_number(0);
            }
            EditOperation::FormatRange { .. } => {
                return Err(ExcelToolError::OperationError(anyhow::anyhow!(
                    "format_range operations require legacy edit mode"
                )));
            }
        }
    }

    let evaluation = refresh_cached_results(&mut workbook);

    // In memory, then never through a symlink at the target (AGE-1113):
    // `writer::xlsx::write` would `File::create` a `.xlsxtmp` sibling,
    // following a link planted there.
    let mut bytes = Vec::new();
    writer::xlsx::write_writer(&workbook, &mut bytes)
        .map_err(|e| e.to_string())
        .and_then(|()| {
            chatty_guard::no_follow_write::write_no_follow(output_canonical, &bytes)
                .map_err(|e| e.to_string())
        })
        .map_err(|e| {
            ExcelToolError::WriteError(format!(
                "Failed to save '{}' with style-preserving editor: {}",
                output_canonical.display(),
                e
            ))
        })?;

    let names = workbook
        .sheet_collection_no_check()
        .iter()
        .map(|s| s.name().to_string())
        .collect();
    Ok((names, evaluation))
}

impl Tool for EditExcelTool {
    const NAME: &'static str = "edit_excel";
    type Error = ExcelToolError;
    type Args = EditExcelArgs;
    type Output = EditExcelOutput;

    fn description(&self) -> String {
        "Edit an existing Excel file by applying targeted modifications.\n\
                         Reads the file, applies operations, and writes the updated workbook.\n\
                         For .xlsx files (except format_range operations), the tool preserves existing template formatting and workbook structures while editing.\n\
                         \n\
                         NOTE: When style-preserving editing isn't available, this tool falls back to calamine + rust_xlsxwriter.\n\
                         In fallback mode, original formatting, macros, charts, images, and formulas may be lost.\n\
                         Only use when modifications are needed.\n\
                         \n\
                         Supported operations: set_cell, set_range, add_sheet, delete_rows, set_formula, format_range\n\
                         In fallback mode, delete_rows moves formulas and formats with their rows but does not rewrite references inside formula text.\n\
                         Formula results are recomputed over the whole workbook; any formula cell the tool cannot compute is listed in the result, and previews may show a stale value or 0 for it until Excel recalculates.\n\
                         \n\
                         Examples:\n\
                         - Set a cell: {\"path\": \"data.xlsx\", \"operations\": [{\"type\": \"set_cell\", \"sheet\": \"Sheet1\", \"cell\": \"B2\", \"value\": 42}]}\n\
                         - Add a sheet: {\"path\": \"data.xlsx\", \"operations\": [{\"type\": \"add_sheet\", \"name\": \"NewSheet\", \"data\": [[\"A\",\"B\"],[1,2]]}]}\n\
                         - Delete rows: {\"path\": \"data.xlsx\", \"operations\": [{\"type\": \"delete_rows\", \"sheet\": \"Sheet1\", \"start_row\": 5, \"count\": 3}]}"
                .to_string()
            + &chatty_tool_api::path_utils::output_root_note(self.output_root.as_deref(), "output_path")
    }

    fn parameters(&self) -> serde_json::Value {
        edit_excel_parameters_schema()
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
        let canonical = self.service.resolve_path(&args.path).await?;
        let output_canonical = if let Some(ref out) = args.output_path {
            let out =
                chatty_tool_api::path_utils::under_output_root(self.output_root.as_deref(), out);
            self.service.resolve_new_path(&out).await?
        } else {
            canonical.clone()
        };

        // Request approval
        let op_summary = args
            .operations
            .iter()
            .map(|op| match op {
                EditOperation::SetCell { sheet, cell, .. } => {
                    format!("set_cell({}.{})", sheet, cell)
                }
                EditOperation::SetRange {
                    sheet,
                    start_cell,
                    data,
                    ..
                } => {
                    format!("set_range({}.{}, {} rows)", sheet, start_cell, data.len())
                }
                EditOperation::AddSheet { name, .. } => format!("add_sheet({})", name),
                EditOperation::DeleteRows {
                    sheet,
                    start_row,
                    count,
                    ..
                } => {
                    format!("delete_rows({}, row {} x{})", sheet, start_row, count)
                }
                EditOperation::SetFormula { sheet, cell, .. } => {
                    format!("set_formula({}.{})", sheet, cell)
                }
                EditOperation::FormatRange { sheet, range, .. } => {
                    format!("format_range({}.{})", sheet, range)
                }
            })
            .collect::<Vec<_>>()
            .join(", ");

        let approved = request_write_approval(
            &self.pending_approvals,
            &self.approval_mode,
            WriteOperation::WriteFile {
                path: output_canonical.display().to_string(),
                // `symlink_metadata`: a link is not shown as its target (AGE-1113).
                is_overwrite: chatty_guard::no_follow_write::entry_exists(&output_canonical),
                content_preview: format!(
                    "Edit Excel: {} operation(s) [{}]",
                    args.operations.len(),
                    approval_preview(&op_summary)
                ),
            },
        )
        .await?;

        if !approved {
            return Err(ExcelToolError::OperationError(anyhow::anyhow!(
                "Edit denied by user"
            )));
        }

        let ops_count = args.operations.len();
        let use_style_preserving_mode = has_xlsx_extension(&canonical)
            && args
                .operations
                .iter()
                .all(|op| !matches!(op, EditOperation::FormatRange { .. }));

        if use_style_preserving_mode {
            let (final_sheet_names, evaluation) =
                apply_preserving_template_edits(&canonical, &output_canonical, &args.operations)?;
            return Ok(EditExcelOutput {
                path: output_canonical.display().to_string(),
                operations_applied: ops_count,
                sheets: final_sheet_names,
                message: format!(
                    "Applied {} operation(s) to '{}' and saved to '{}'.",
                    ops_count,
                    canonical.display(),
                    output_canonical.display()
                ),
                warning: evaluation.summary().map(|s| {
                    format!(
                        "{s}. They keep their previous cached value (0 for a formula set by this edit), \
                         possibly stale if this edit changed their inputs: Excel recalculates them on open, \
                         but previews and readers that trust cached values show that value."
                    )
                }),
            });
        }

        // PHASE 1: Read existing data with calamine
        let mut workbook = open_workbook_auto(&canonical).map_err(|e| {
            ExcelToolError::OperationError(anyhow::anyhow!("Failed to open '{}': {}", args.path, e))
        })?;

        let sheet_names: Vec<String> = workbook.sheet_names().to_vec();
        let mut sheets: Vec<SheetData> = Vec::new();

        for name in &sheet_names {
            super::check_sheet_size(&mut workbook, name)
                .map_err(|why| ExcelToolError::OperationError(anyhow::anyhow!(why)))?;
            let range = workbook.worksheet_range(name).map_err(|e| {
                ExcelToolError::OperationError(anyhow::anyhow!(
                    "Failed to read sheet '{}': {}",
                    name,
                    e
                ))
            })?;

            // calamine's range starts at the first used cell, not at A1.
            let (start_row, start_col) = range.start().unwrap_or((0, 0));
            let mut rows = vec![Vec::new(); start_row as usize];
            for r in 0..range.height() {
                let mut row_data = vec![Value::Null; start_col as usize];
                for c in 0..range.width() {
                    let val = range
                        .get((r, c))
                        .map(calamine_to_json)
                        .unwrap_or(Value::Null);
                    row_data.push(val);
                }
                rows.push(row_data);
            }

            sheets.push(SheetData {
                name: name.clone(),
                rows,
                formulas: Vec::new(),
                formats: Vec::new(),
            });
        }

        // PHASE 2: Apply operations
        for op in &args.operations {
            match op {
                EditOperation::SetCell { sheet, cell, value } => {
                    let (r, c) = parse_cell_ref(cell)?;
                    let sd = sheets
                        .iter_mut()
                        .find(|s| s.name == *sheet)
                        .ok_or_else(|| {
                            ExcelToolError::OperationError(anyhow::anyhow!(
                                "Sheet '{}' not found",
                                sheet
                            ))
                        })?;
                    // Expand rows/cols if needed
                    while sd.rows.len() <= r as usize {
                        sd.rows.push(Vec::new());
                    }
                    let row = &mut sd.rows[r as usize];
                    while row.len() <= c as usize {
                        row.push(Value::Null);
                    }
                    row[c as usize] = value.clone();
                    // A value replaces an earlier formula on the cell.
                    sd.formulas.retain(|(fr, fc, _)| !(*fr == r && *fc == c));
                }
                EditOperation::SetRange {
                    sheet,
                    start_cell,
                    data,
                } => {
                    let (sr, sc) = parse_cell_ref(start_cell)?;
                    let sd = sheets
                        .iter_mut()
                        .find(|s| s.name == *sheet)
                        .ok_or_else(|| {
                            ExcelToolError::OperationError(anyhow::anyhow!(
                                "Sheet '{}' not found",
                                sheet
                            ))
                        })?;
                    for (ri, row_data) in data.iter().enumerate() {
                        let target_row = sr as usize + ri;
                        while sd.rows.len() <= target_row {
                            sd.rows.push(Vec::new());
                        }
                        let row = &mut sd.rows[target_row];
                        for (ci, val) in row_data.iter().enumerate() {
                            let target_col = sc as usize + ci;
                            while row.len() <= target_col {
                                row.push(Value::Null);
                            }
                            row[target_col] = val.clone();
                            sd.formulas.retain(|(fr, fc, _)| {
                                !(*fr as usize == target_row && *fc as usize == target_col)
                            });
                        }
                    }
                }
                EditOperation::AddSheet { name, data } => {
                    if sheets.iter().any(|s| s.name == *name) {
                        warn!(sheet = %name, "Sheet already exists, skipping add_sheet");
                        continue;
                    }
                    sheets.push(SheetData {
                        name: name.clone(),
                        rows: data.clone(),
                        formulas: Vec::new(),
                        formats: Vec::new(),
                    });
                }
                EditOperation::DeleteRows {
                    sheet,
                    start_row,
                    count,
                } => {
                    let sd = sheets
                        .iter_mut()
                        .find(|s| s.name == *sheet)
                        .ok_or_else(|| {
                            ExcelToolError::OperationError(anyhow::anyhow!(
                                "Sheet '{}' not found",
                                sheet
                            ))
                        })?;
                    // start_row is 1-based
                    let Some((first, n)) = delete_span(*start_row, *count)? else {
                        continue;
                    };
                    let (idx, n) = (first as usize - 1, n as usize);
                    let end = (idx + n).min(sd.rows.len());
                    if idx < sd.rows.len() {
                        sd.rows.drain(idx..end);
                    }
                    // Formulas and formats below move up with their rows;
                    // those inside the deleted rows go. Formula text is not
                    // rewritten (Excel would adjust references; we do not).
                    let (d0, d1) = (idx as i64, (idx + n) as i64);
                    let shift = |r: i64| if r >= d1 { r - n as i64 } else { r };
                    sd.formulas.retain_mut(|(fr, _, _)| {
                        let r = i64::from(*fr);
                        if r >= d0 && r < d1 {
                            return false;
                        }
                        *fr = shift(r) as u32;
                        true
                    });
                    sd.formats.retain_mut(|(range_str, spec)| {
                        let Ok(((sr, sc), (er, ec))) = parse_range(&spec.range) else {
                            return true;
                        };
                        let (sr, er) = (i64::from(sr), i64::from(er));
                        let ns = if sr >= d0 && sr < d1 { d0 } else { shift(sr) };
                        let ne = if er >= d0 && er < d1 {
                            d0 - 1
                        } else {
                            shift(er)
                        };
                        if ns > ne {
                            return false;
                        }
                        let new_range = format!(
                            "{}{}:{}{}",
                            col_letters(sc),
                            ns + 1,
                            col_letters(ec),
                            ne + 1
                        );
                        *range_str = new_range.clone();
                        spec.range = new_range;
                        true
                    });
                }
                EditOperation::SetFormula {
                    sheet,
                    cell,
                    formula,
                } => {
                    let (r, c) = parse_cell_ref(cell)?;
                    let sd = sheets
                        .iter_mut()
                        .find(|s| s.name == *sheet)
                        .ok_or_else(|| {
                            ExcelToolError::OperationError(anyhow::anyhow!(
                                "Sheet '{}' not found",
                                sheet
                            ))
                        })?;
                    sd.formulas.push((r, c, formula.clone()));
                }
                EditOperation::FormatRange {
                    sheet,
                    range,
                    bold,
                    italic,
                    font_color,
                    bg_color,
                    number_format,
                    border,
                } => {
                    let sd = sheets
                        .iter_mut()
                        .find(|s| s.name == *sheet)
                        .ok_or_else(|| {
                            ExcelToolError::OperationError(anyhow::anyhow!(
                                "Sheet '{}' not found",
                                sheet
                            ))
                        })?;
                    sd.formats.push((
                        range.clone(),
                        CellFormatSpec {
                            range: range.clone(),
                            bold: *bold,
                            italic: *italic,
                            font_color: font_color.clone(),
                            bg_color: bg_color.clone(),
                            number_format: number_format.clone(),
                            border: border.clone(),
                        },
                    ));
                }
            }
        }

        // PHASE 3: Precompute the formulas over the edited cells (AGE-1790)
        let mut model = WorkbookModel::default();
        for sd in &sheets {
            let s = model.add_sheet(&sd.name);
            for (r, row) in sd.rows.iter().enumerate() {
                for (c, val) in row.iter().enumerate() {
                    if let (Ok(r), Ok(c)) = (u32::try_from(r), u16::try_from(c)) {
                        model.set(s, r, c, CellInput::Value(XlValue::from_json(val)));
                    }
                }
            }
            for (r, c, formula) in &sd.formulas {
                model.set(s, *r, *c, CellInput::Formula(formula.clone()));
            }
        }
        let mut evaluation = evaluate(&model);
        evaluation.demote_unstorable_text();

        // PHASE 4: Write back with rust_xlsxwriter
        let mut wb = Workbook::new();
        let final_sheet_names: Vec<String> = sheets.iter().map(|s| s.name.clone()).collect();

        for (sheet_index, sd) in sheets.iter().enumerate() {
            let ws = wb
                .add_worksheet()
                .set_name(&sd.name)
                .map_err(|e| ExcelToolError::WriteError(e.to_string()))?;

            // Write cell data
            for (r, row) in sd.rows.iter().enumerate() {
                for (c, val) in row.iter().enumerate() {
                    write_cell_value(ws, r as u32, c as u16, val, None)?;
                }
            }

            // Write formulas
            for (r, c, formula) in &sd.formulas {
                let mut f = Formula::new(formula.as_str());
                if let Some(v) = evaluation.result(sheet_index, *r, *c) {
                    f = f.set_result(v.to_cached_result());
                }
                ws.write_formula(*r, *c, f)
                    .map_err(|e| ExcelToolError::WriteError(e.to_string()))?;
            }

            // Apply formats
            for (_range_str, spec) in &sd.formats {
                let fmt = build_format(spec)?;
                let ((sr, sc), (er, ec)) = parse_range(&spec.range)?;
                for r in sr..=er {
                    for c in sc..=ec {
                        let existing = sd
                            .rows
                            .get(r as usize)
                            .and_then(|row| row.get(c as usize))
                            .cloned()
                            .unwrap_or(Value::Null);
                        // A formatted formula cell stays a formula.
                        if let Some((_, _, formula)) = sd
                            .formulas
                            .iter()
                            .rev()
                            .find(|(fr, fc, _)| *fr == r && *fc == c)
                        {
                            let mut f = Formula::new(formula.as_str());
                            if let Some(v) = evaluation.result(sheet_index, r, c) {
                                f = f.set_result(v.to_cached_result());
                            }
                            ws.write_formula_with_format(r, c, f, &fmt)
                                .map_err(|e| ExcelToolError::WriteError(e.to_string()))?;
                        } else {
                            write_cell_value(ws, r, c, &existing, Some(&fmt))?;
                        }
                    }
                }
            }
        }

        // In memory, then never through a symlink at the target (AGE-1113).
        let bytes = wb
            .save_to_buffer()
            .map_err(|e| ExcelToolError::WriteError(format!("Failed to save: {}", e)))?;
        chatty_guard::no_follow_write::write_no_follow(&output_canonical, &bytes)
            .map_err(|e| ExcelToolError::WriteError(format!("Failed to save: {}", e)))?;

        Ok(EditExcelOutput {
            path: output_canonical.display().to_string(),
            operations_applied: ops_count,
            sheets: final_sheet_names,
            message: format!(
                "Applied {} operation(s) to '{}' and saved to '{}'.",
                ops_count,
                canonical.display(),
                output_canonical.display()
            ),
            warning: Some(
                std::iter::once(
                    "Original formatting, macros, charts, and images may have been lost during the read-modify-write cycle."
                        .to_string(),
                )
                .chain(formula_warning(&evaluation))
                .collect::<Vec<_>>()
                .join(" "),
            ),
        })
    }
}

/// The approval card's summary of the operations: at most 150 characters,
/// then `...` (AGE-1089). Cut by characters: sheet names need not be ASCII,
/// and a byte cut can land inside a character and panic.
fn approval_preview(summary: &str) -> String {
    const MAX_CHARS: usize = 150;
    if summary.chars().count() > MAX_CHARS {
        let head: String = summary.chars().take(MAX_CHARS).collect();
        format!("{head}...")
    } else {
        summary.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::approval_preview;
    use super::edit_excel_parameters_schema;
    use serde_json::Value;

    #[test]
    fn edit_excel_schema_defines_nested_array_items() {
        let schema = edit_excel_parameters_schema();
        let variants = schema["properties"]["operations"]["items"]["anyOf"]
            .as_array()
            .expect("operations.anyOf should be an array");

        let set_range_data = &variants[1]["properties"]["data"];
        assert_eq!(set_range_data["type"], "array");
        assert_eq!(set_range_data["items"]["type"], "array");
        assert!(set_range_data["items"].get("items").is_some());

        let add_sheet_data = &variants[2]["properties"]["data"];
        assert_eq!(add_sheet_data["type"], "array");
        assert_eq!(add_sheet_data["items"]["type"], "array");
        assert!(add_sheet_data["items"].get("items").is_some());
    }

    #[test]
    fn edit_excel_schema_uses_anyof_not_oneof() {
        let schema = edit_excel_parameters_schema();
        // Operations should use anyOf (OpenAI-compatible), not oneOf
        assert!(
            schema["properties"]["operations"]["items"]
                .get("anyOf")
                .is_some(),
            "operations.items should use anyOf"
        );
        assert!(
            schema["properties"]["operations"]["items"]
                .get("oneOf")
                .is_none(),
            "operations.items should NOT use oneOf"
        );
    }

    /// Recursively assert that every schema node states or implies a type
    /// (a copy of chatty-core's `gemini_compat_tests` helper).
    fn assert_no_empty_types(schema: &serde_json::Value, path: &str) {
        use serde_json::Value;
        let Some(node) = schema.as_object() else {
            return;
        };
        let typed = node.get("type").is_some_and(|t| match t {
            Value::String(t) => !t.is_empty(),
            Value::Array(types) => !types.is_empty(),
            _ => false,
        });
        let implied = ["properties", "anyOf", "oneOf", "allOf", "enum", "$ref"]
            .iter()
            .any(|key| node.contains_key(*key));
        assert!(
            typed || implied,
            "Gemini schema 'type' is empty at path '{path}'"
        );
        if let Some(items) = node.get("items") {
            assert_no_empty_types(items, &format!("{path}.items"));
        }
        if let Some(Value::Object(props)) = node.get("properties") {
            for (key, val) in props {
                assert_no_empty_types(val, &format!("{path}.{key}"));
            }
        }
        for key in ["anyOf", "oneOf", "allOf"] {
            if let Some(Value::Array(variants)) = node.get(key) {
                for (i, variant) in variants.iter().enumerate() {
                    assert_no_empty_types(variant, &format!("{path}.{key}[{i}]"));
                }
            }
        }
    }

    #[test]
    fn edit_excel_schema_converts_to_gemini_without_empty_types() {
        assert_no_empty_types(&edit_excel_parameters_schema(), "edit_excel");
    }

    #[test]
    fn edit_excel_operation_type_tags_are_string_enums() {
        let schema = edit_excel_parameters_schema();
        let variants = schema["properties"]["operations"]["items"]["anyOf"]
            .as_array()
            .expect("operations.anyOf should be an array");

        for variant in variants {
            let type_schema = &variant["properties"]["type"];
            assert_eq!(type_schema["type"], Value::String("string".to_string()));
            assert_eq!(
                type_schema["enum"].as_array().map(Vec::len),
                Some(1),
                "operation type tags should be single-value enums"
            );
        }
    }

    #[test]
    fn approval_preview_cuts_by_characters() {
        let long = format!("x{}", "日".repeat(200));
        let out = approval_preview(&long);
        assert_eq!(out.chars().count(), 153);
        assert!(out.starts_with("x日"));
        assert!(out.ends_with("..."));
        let mid = format!("x{}", "日".repeat(60));
        assert_eq!(approval_preview(&mid), mid);
    }

    #[test]
    fn approval_preview_keeps_a_short_summary() {
        assert_eq!(
            approval_preview("set_cell(Sheet1.A1)"),
            "set_cell(Sheet1.A1)"
        );
        assert_eq!(
            approval_preview(&"a".repeat(151)),
            format!("{}...", "a".repeat(150))
        );
    }

    // --- AGE-3515: delete_rows, bad cell names ---

    use super::{EditOperation, apply_preserving_template_edits};
    use umya_spreadsheet::{reader, writer};

    /// Sales and Other, ten rows each: column A holds the row number (Other:
    /// 100 + row), with formulas in column B and C.
    fn fixture() -> (tempfile::TempDir, std::path::PathBuf) {
        let mut book = umya_spreadsheet::new_file();
        book.sheet_mut(0).unwrap().set_name("Sales");
        book.new_sheet("Other").unwrap();
        for (name, base) in [("Sales", 0u32), ("Other", 100)] {
            let ws = book.sheet_by_name_mut(name).unwrap();
            for r in 1..=10u32 {
                ws.cell_mut((1, r)).set_value_number(f64::from(base + r));
            }
        }
        let ws = book.sheet_by_name_mut("Sales").unwrap();
        ws.cell_mut((2, 1)).set_formula("SUM(A:A)");
        ws.cell_mut((2, 2))
            .set_formula("A9")
            .set_formula_result_number(9);
        ws.cell_mut((3, 1))
            .set_formula("FOOBAR(A9)")
            .set_formula_result_number(42);
        let ws = book.sheet_by_name_mut("Other").unwrap();
        ws.cell_mut((2, 1)).set_formula("Sales!A9");
        ws.cell_mut((2, 2)).set_formula("A9");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("book.xlsx");
        writer::xlsx::write(&book, &path).unwrap();
        (dir, path)
    }

    fn delete(sheet: &str, start_row: usize, count: usize) -> EditOperation {
        EditOperation::DeleteRows {
            sheet: sheet.into(),
            start_row,
            count,
        }
    }

    fn run(path: &std::path::Path, ops: &[EditOperation]) -> Result<(), super::ExcelToolError> {
        apply_preserving_template_edits(path, path, ops).map(|_| ())
    }

    fn column_a(book: &umya_spreadsheet::Workbook, sheet: &str) -> Vec<String> {
        let ws = book.sheet_by_name(sheet).unwrap();
        (1..=ws.highest_row()).map(|r| ws.value((1, r))).collect()
    }

    // --- AGE-3579: shared (filled-down) formulas ---

    /// Data and Summary, A1:A12 = n on both. A shared group is written per
    /// `(sheet, column, first row, last row, master text)`: a master with the
    /// text and the reference, children with type and index only.
    fn shared_fixture(
        groups: &[(&str, u32, u32, u32, &str)],
    ) -> (tempfile::TempDir, std::path::PathBuf) {
        use umya_spreadsheet::{CellFormula, CellFormulaValues};
        let mut book = umya_spreadsheet::new_file();
        book.sheet_mut(0).unwrap().set_name("Data");
        book.new_sheet("Summary").unwrap();
        for name in ["Data", "Summary"] {
            let ws = book.sheet_by_name_mut(name).unwrap();
            for r in 1..=12u32 {
                ws.cell_mut((1, r)).set_value_number(f64::from(r));
            }
        }
        for (sheet, col, first, last, text) in groups {
            let ws = book.sheet_by_name_mut(sheet).unwrap();
            for r in *first..=*last {
                let mut f = CellFormula::default();
                f.set_formula_type(CellFormulaValues::Shared);
                f.set_shared_index(0);
                if r == *first {
                    f.set_text(*text);
                    let letter = (b'A' + (*col as u8) - 1) as char;
                    f.set_reference(format!("{letter}{first}:{letter}{last}"));
                }
                ws.cell_mut((*col, r)).cell_value_mut().set_formula_obj(f);
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared.xlsx");
        writer::xlsx::write(&book, &path).unwrap();
        (dir, path)
    }

    fn formula_at(book: &umya_spreadsheet::Workbook, sheet: &str, col: u32, row: u32) -> String {
        let ws = book.sheet_by_name(sheet).unwrap();
        ws.cell((col, row)).unwrap().formula().to_string()
    }

    fn value_at(book: &umya_spreadsheet::Workbook, sheet: &str, col: u32, row: u32) -> String {
        book.sheet_by_name(sheet).unwrap().value((col, row))
    }

    #[test]
    fn shared_child_formula_text_is_readable_from_a_file() {
        let (_dir, path) = shared_fixture(&[("Summary", 2, 2, 10, "A2*2")]);
        let book = reader::xlsx::read(&path).unwrap();
        assert_eq!(formula_at(&book, "Summary", 2, 7), "A7*2");
    }

    #[test]
    fn delete_rows_fixes_a_filled_down_local_formula() {
        let (_dir, path) = shared_fixture(&[("Summary", 2, 2, 10, "A2*2")]);
        run(&path, &[delete("Summary", 5, 2)]).unwrap();
        let book = reader::xlsx::read(&path).unwrap();
        assert_eq!(formula_at(&book, "Summary", 2, 3), "A3*2");
        assert_eq!(value_at(&book, "Summary", 2, 3), "6");
        assert_eq!(formula_at(&book, "Summary", 2, 5), "A5*2");
        assert_eq!(value_at(&book, "Summary", 2, 5), "14");
        assert_eq!(formula_at(&book, "Summary", 2, 8), "A8*2");
        assert_eq!(value_at(&book, "Summary", 2, 8), "20");
    }

    #[test]
    fn delete_rows_fixes_a_filled_down_formula_pointing_at_another_sheet() {
        let (_dir, path) = shared_fixture(&[("Summary", 2, 2, 10, "Data!B2")]);
        run(&path, &[delete("Summary", 5, 2)]).unwrap();
        let book = reader::xlsx::read(&path).unwrap();
        assert_eq!(formula_at(&book, "Summary", 2, 3), "Data!B3");
        assert_eq!(formula_at(&book, "Summary", 2, 5), "Data!B7");
    }

    #[test]
    fn delete_rows_on_the_master_row_leaves_no_empty_formula() {
        let (_dir, path) = shared_fixture(&[("Summary", 2, 2, 10, "Data!B2")]);
        run(&path, &[delete("Summary", 2, 1)]).unwrap();
        let book = reader::xlsx::read(&path).unwrap();
        assert_eq!(formula_at(&book, "Summary", 2, 2), "Data!B3");
        assert_eq!(formula_at(&book, "Summary", 2, 3), "Data!B4");
        for r in 2..=9 {
            assert!(!formula_at(&book, "Summary", 2, r).is_empty(), "row {r}");
        }
    }

    #[test]
    fn delete_rows_fixes_a_shared_group_on_another_sheet() {
        let (_dir, path) = shared_fixture(&[("Data", 3, 2, 6, "Summary!A2")]);
        run(&path, &[delete("Summary", 3, 1)]).unwrap();
        let book = reader::xlsx::read(&path).unwrap();
        assert_eq!(formula_at(&book, "Data", 3, 2), "Summary!A2");
        assert_eq!(formula_at(&book, "Data", 3, 3), "#REF!");
        assert_eq!(formula_at(&book, "Data", 3, 4), "Summary!A3");
        for r in 2..=6 {
            assert!(!formula_at(&book, "Data", 3, r).is_empty(), "row {r}");
        }
    }

    #[test]
    fn delete_rows_touches_only_the_named_sheet() {
        let (_dir, path) = fixture();
        run(&path, &[delete("Sales", 3, 2)]).unwrap();
        let book = reader::xlsx::read(&path).unwrap();
        assert_eq!(
            column_a(&book, "Sales"),
            ["1", "2", "5", "6", "7", "8", "9", "10"]
        );
        assert_eq!(column_a(&book, "Other").len(), 10);
        assert_eq!(column_a(&book, "Other")[2], "103");
    }

    #[test]
    fn delete_rows_adjusts_formulas_on_other_sheets_only_for_their_target() {
        let (_dir, path) = fixture();
        run(&path, &[delete("Sales", 3, 2)]).unwrap();
        let book = reader::xlsx::read(&path).unwrap();
        let other = book.sheet_by_name("Other").unwrap();
        assert_eq!(other.cell((2, 1)).unwrap().formula(), "Sales!A7");
        assert_eq!(other.cell((2, 2)).unwrap().formula(), "A9");
    }

    #[test]
    fn delete_rows_keeps_whole_column_formulas_and_cached_results() {
        let (_dir, path) = fixture();
        run(&path, &[delete("Sales", 3, 2)]).unwrap();
        let book = reader::xlsx::read(&path).unwrap();
        let sales = book.sheet_by_name("Sales").unwrap();
        assert_eq!(sales.cell((2, 1)).unwrap().formula(), "SUM(A:A)");
        assert_eq!(sales.cell((2, 2)).unwrap().formula(), "A7");
        let c1 = sales.cell((3, 1)).unwrap();
        assert_eq!(c1.formula(), "FOOBAR(A7)");
        assert_eq!(c1.value(), "42");
    }

    #[test]
    fn delete_rows_start_zero_is_an_error_and_leaves_the_file_alone() {
        let (_dir, path) = fixture();
        let before = std::fs::read(&path).unwrap();
        let err = run(&path, &[delete("Sales", 0, 2)]).unwrap_err();
        assert!(err.to_string().contains("count from 1"), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn delete_rows_count_zero_changes_nothing_and_a_huge_count_deletes_to_the_end() {
        let (_dir, path) = fixture();
        run(&path, &[delete("Sales", 3, 0)]).unwrap();
        let book = reader::xlsx::read(&path).unwrap();
        assert_eq!(column_a(&book, "Sales").len(), 10);
        run(&path, &[delete("Sales", 4, 5_000_000_000)]).unwrap();
        let book = reader::xlsx::read(&path).unwrap();
        assert_eq!(column_a(&book, "Sales"), ["1", "2", "3"]);
        assert_eq!(column_a(&book, "Other").len(), 10);
    }

    #[test]
    fn bad_cell_names_are_errors_and_leave_the_file_alone() {
        let (_dir, path) = fixture();
        let before = std::fs::read(&path).unwrap();
        let set_cell = EditOperation::SetCell {
            sheet: "Sales".into(),
            cell: "B".into(),
            value: serde_json::json!(1),
        };
        let err = run(&path, &[set_cell]).unwrap_err();
        assert!(
            matches!(err, super::ExcelToolError::InvalidCellRef(_)),
            "{err}"
        );
        let set_formula = EditOperation::SetFormula {
            sheet: "Sales".into(),
            cell: "Total".into(),
            formula: "=1+1".into(),
        };
        let err = run(&path, &[set_formula]).unwrap_err();
        assert!(
            matches!(err, super::ExcelToolError::InvalidCellRef(_)),
            "{err}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}
