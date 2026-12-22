use calamine::{Reader, open_workbook_auto};
use rig_agent::tool::{Tool, ToolContext, ToolExecutionError};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

use chatty_guard::filesystem_service::FileSystemService;

use super::ExcelToolError;
use super::formula_eval::col_letters;
use super::parsing::{calamine_to_json, format_markdown_table, parse_range};

#[derive(Deserialize, Serialize)]
pub struct ReadExcelArgs {
    pub path: String,
    #[serde(default)]
    pub sheet: Option<String>,
    #[serde(default)]
    pub range: Option<String>,
    #[serde(default)]
    pub max_rows: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct ReadExcelOutput {
    pub path: String,
    pub sheet_names: Vec<String>,
    pub selected_sheet: String,
    pub dimensions: String,
    pub total_rows: usize,
    /// The cell the first value of the first row comes from, such as `B3`.
    pub first_cell: String,
    pub rows_returned: usize,
    pub data: Vec<Vec<Value>>,
    pub markdown_preview: String,
}

/// A cell as JSON. A date becomes ISO text; the rest goes through
/// `calamine_to_json`.
fn cell_to_json(cell: &calamine::Data) -> Value {
    match cell {
        calamine::Data::DateTime(dt) if dt.is_datetime() => {
            let (y, mo, d, h, mi, s, _) = dt.to_ymd_hms_milli();
            let serial = dt.as_f64();
            if !serial.is_finite() || serial < 0.0 {
                return calamine_to_json(cell);
            }
            if serial < 1.0 {
                return Value::String(format!("{h:02}:{mi:02}:{s:02}"));
            }
            if (h, mi, s) == (0, 0, 0) {
                Value::String(format!("{y:04}-{mo:02}-{d:02}"))
            } else {
                Value::String(format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}"))
            }
        }
        other => calamine_to_json(other),
    }
}

#[derive(Clone)]
pub struct ReadExcelTool {
    service: Arc<FileSystemService>,
}

impl ReadExcelTool {
    pub fn new(service: Arc<FileSystemService>) -> Self {
        Self { service }
    }
}

impl Tool for ReadExcelTool {
    const NAME: &'static str = "read_excel";
    type Error = ExcelToolError;
    type Args = ReadExcelArgs;
    type Output = ReadExcelOutput;

    fn description(&self) -> String {
        "Read an Excel spreadsheet file and return its contents as structured data.\n\
                         Returns sheet names, cell data as JSON arrays, and a markdown table preview.\n\
                         \n\
                         Supported formats: .xlsx, .xls, .xlsm, .xlsb, .ods\n\
                         \n\
                         Examples:\n\
                         - Read first sheet: {\"path\": \"data/report.xlsx\"}\n\
                         - Read specific sheet: {\"path\": \"data/report.xlsx\", \"sheet\": \"Sales\"}\n\
                         - Read a range: {\"path\": \"data/report.xlsx\", \"range\": \"A1:D50\"}\n\
                         - Limit rows: {\"path\": \"data/report.xlsx\", \"max_rows\": 100}"
                .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the Excel file, relative to workspace root or absolute within workspace"
                },
                "sheet": {
                    "type": "string",
                    "description": "Sheet name to read. Defaults to the first sheet."
                },
                "range": {
                    "type": "string",
                    "description": "Cell range to read, e.g. 'A1:D50'. Defaults to all used cells."
                },
                "max_rows": {
                    "type": "integer",
                    "description": "Maximum number of rows to return. Defaults to 500."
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
        let canonical = self.service.resolve_path(&args.path).await?;
        let max_rows = args.max_rows.unwrap_or(500);

        // Open the workbook (calamine auto-detects format)
        let mut workbook = open_workbook_auto(&canonical).map_err(|e| {
            ExcelToolError::OperationError(anyhow::anyhow!("Failed to open '{}': {}", args.path, e))
        })?;

        let sheet_names: Vec<String> = workbook.sheet_names().to_vec();
        if sheet_names.is_empty() {
            return Err(ExcelToolError::OperationError(anyhow::anyhow!(
                "Workbook has no sheets"
            )));
        }

        // Select sheet
        let selected_sheet = args.sheet.unwrap_or_else(|| sheet_names[0].clone());
        super::check_sheet_size(&mut workbook, &selected_sheet)
            .map_err(|why| ExcelToolError::OperationError(anyhow::anyhow!(why)))?;
        let range_data = workbook.worksheet_range(&selected_sheet).map_err(|e| {
            ExcelToolError::OperationError(anyhow::anyhow!(
                "Failed to read sheet '{}': {}",
                selected_sheet,
                e
            ))
        })?;

        let total_rows = range_data.height();
        let total_cols = range_data.width();

        // Build at most max_rows + 1 rows (header + max_rows data rows).
        let keep = max_rows.saturating_add(1);
        let mut rows: Vec<Vec<Value>> = Vec::new();
        let total_named;
        let first_cell;

        if let Some(ref range_str) = args.range {
            let ((sr, sc), (er, ec)) = parse_range(range_str)?;
            total_named = if er >= sr { (er - sr) as usize + 1 } else { 0 };
            first_cell = format!("{}{}", col_letters(sc), sr as u64 + 1);
            // `get_value` takes the position on the sheet; `get` counts from
            // the first used cell.
            for r in (sr..=er).take(keep) {
                let row_data = (sc..=ec)
                    .map(|c| {
                        range_data
                            .get_value((r, u32::from(c)))
                            .map(cell_to_json)
                            .unwrap_or(Value::Null)
                    })
                    .collect();
                rows.push(row_data);
            }
        } else {
            total_named = total_rows;
            first_cell = match range_data.start() {
                Some((r, c)) => format!("{}{}", col_letters(c as u16), r as u64 + 1),
                None => "A1".to_string(),
            };
            for r in 0..total_rows.min(keep) {
                let row_data = (0..total_cols)
                    .map(|c| {
                        range_data
                            .get((r, c))
                            .map(cell_to_json)
                            .unwrap_or(Value::Null)
                    })
                    .collect();
                rows.push(row_data);
            }
        }
        let rows_returned_final = rows.len();

        let markdown_preview = format_markdown_table(&rows, 20);
        let dimensions = format!("{}R x {}C", total_rows, total_cols);

        Ok(ReadExcelOutput {
            path: canonical.display().to_string(),
            sheet_names,
            selected_sheet,
            dimensions,
            total_rows: total_named,
            first_cell,
            rows_returned: rows_returned_final,
            data: rows,
            markdown_preview,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_xlsxwriter::{ExcelDateTime, Format, Workbook};

    async fn read(
        dir: &std::path::Path,
        range: Option<&str>,
        max_rows: Option<usize>,
    ) -> ReadExcelOutput {
        let service = Arc::new(FileSystemService::new(dir.to_str().unwrap()).await.unwrap());
        ReadExcelTool::new(service)
            .call(
                &mut ToolContext::new(),
                ReadExcelArgs {
                    path: dir.join("t.xlsx").to_str().unwrap().to_string(),
                    sheet: None,
                    range: range.map(String::from),
                    max_rows,
                },
            )
            .await
            .unwrap()
    }

    /// Values only in B3:D5: 1..=9 row by row.
    fn offset_sheet(dir: &std::path::Path) {
        let mut wb = Workbook::new();
        let ws = wb.add_worksheet();
        for r in 0..3u32 {
            for c in 0..3u16 {
                ws.write_number(2 + r, 1 + c, f64::from(r * 3 + u32::from(c) + 1))
                    .unwrap();
            }
        }
        wb.save(dir.join("t.xlsx")).unwrap();
    }

    #[tokio::test]
    async fn range_counts_from_a1_not_first_used_cell() {
        let tmp = tempfile::tempdir().unwrap();
        offset_sheet(tmp.path());
        let out = read(tmp.path(), Some("B3:C4"), None).await;
        assert_eq!(out.first_cell, "B3");
        assert_eq!(
            out.data,
            vec![
                vec![Value::from(1.0), Value::from(2.0)],
                vec![Value::from(4.0), Value::from(5.0)]
            ]
        );
        let out = read(tmp.path(), Some("A1:B3"), None).await;
        assert_eq!(out.first_cell, "A1");
        assert_eq!(out.data.len(), 3);
        assert_eq!(out.data[0], vec![Value::Null, Value::Null]);
        assert_eq!(out.data[2], vec![Value::Null, Value::from(1.0)]);
    }

    #[tokio::test]
    async fn no_range_reports_where_data_starts() {
        let tmp = tempfile::tempdir().unwrap();
        offset_sheet(tmp.path());
        let out = read(tmp.path(), None, None).await;
        assert_eq!(out.first_cell, "B3");
        assert_eq!(out.total_rows, 3);
        assert_eq!(out.data[0][0], Value::from(1.0));
    }

    #[tokio::test]
    async fn huge_range_builds_only_max_rows_plus_one() {
        let tmp = tempfile::tempdir().unwrap();
        offset_sheet(tmp.path());
        let out = read(tmp.path(), Some("A1:D1048576"), Some(10)).await;
        assert_eq!(out.data.len(), 11);
        assert_eq!(out.rows_returned, 11);
        assert_eq!(out.total_rows, 1_048_576);
    }

    #[tokio::test]
    async fn dates_read_as_iso_text() {
        let tmp = tempfile::tempdir().unwrap();
        let mut wb = Workbook::new();
        let ws = wb.add_worksheet();
        let date = Format::new().set_num_format("yyyy-mm-dd");
        let stamp = Format::new().set_num_format("yyyy-mm-dd hh:mm:ss");
        ws.write_datetime_with_format(0, 0, ExcelDateTime::from_ymd(2024, 1, 1).unwrap(), &date)
            .unwrap();
        ws.write_datetime_with_format(
            0,
            1,
            ExcelDateTime::from_ymd(2024, 1, 1)
                .unwrap()
                .and_hms(12, 0, 0)
                .unwrap(),
            &stamp,
        )
        .unwrap();
        wb.save(tmp.path().join("t.xlsx")).unwrap();
        let out = read(tmp.path(), None, None).await;
        assert_eq!(out.data[0][0], Value::from("2024-01-01"));
        assert_eq!(out.data[0][1], Value::from("2024-01-01 12:00:00"));
    }

    #[tokio::test]
    async fn times_read_as_time_text() {
        let tmp = tempfile::tempdir().unwrap();
        let mut wb = Workbook::new();
        let ws = wb.add_worksheet();
        let fmt = Format::new().set_num_format("hh:mm");
        ws.write_number_with_format(0, 0, 0.375, &fmt).unwrap();
        ws.write_number_with_format(0, 1, 0.0, &fmt).unwrap();
        wb.save(tmp.path().join("t.xlsx")).unwrap();
        let out = read(tmp.path(), None, None).await;
        assert_eq!(out.data[0][0], Value::from("09:00:00"));
        assert_eq!(out.data[0][1], Value::from("00:00:00"));
    }

    #[tokio::test]
    async fn empty_sheet_still_previews() {
        let tmp = tempfile::tempdir().unwrap();
        let mut wb = Workbook::new();
        wb.add_worksheet();
        wb.save(tmp.path().join("t.xlsx")).unwrap();
        let out = read(tmp.path(), None, None).await;
        assert_eq!(out.markdown_preview, "(empty sheet)");
        assert_eq!(out.first_cell, "A1");
    }
}
