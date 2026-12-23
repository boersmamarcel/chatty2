//! Rewriting the references of a formula when rows of one sheet are deleted
//! (AGE-3515).
//!
//! umya's own adjustment code panics on whole-column references, leaves
//! absolute references alone and gives a range that starts inside the deleted
//! rows a wrong start, so the text is scanned here with Excel's rules.

/// The most rows a sheet has.
const MAX_ROW: u32 = 1_048_576;
/// The last column, XFD.
const MAX_COL: u32 = 16_384;

/// The formula with its references to `edited_sheet` adjusted for the deletion
/// of `count` rows from row `first` (1-based), or `None` when nothing changes.
/// `own_sheet` is the sheet the formula stands on: a reference without a sheet
/// name points there.
pub(super) fn shift_formula_rows(
    formula: &str,
    own_sheet: &str,
    edited_sheet: &str,
    first: u32,
    count: u32,
) -> Option<String> {
    if first == 0 || count == 0 {
        return None;
    }
    let chars: Vec<char> = formula.chars().collect();
    let n = chars.len();
    let rows = Deleted {
        first,
        end: first.saturating_add(count),
        count,
    };
    let mut out = String::with_capacity(formula.len());
    let mut i = 0;
    while i < n {
        let c = chars[i];
        if c == '"' {
            // Text: copy to the closing quote (`""` is an escaped quote).
            out.push(c);
            i += 1;
            while i < n {
                out.push(chars[i]);
                i += 1;
                if chars[i - 1] == '"' {
                    if i < n && chars[i] == '"' {
                        out.push('"');
                        i += 1;
                    } else {
                        break;
                    }
                }
            }
            continue;
        }
        if c == '[' {
            // A table column or structured reference: copy it unchanged.
            let mut depth = 0usize;
            while i < n {
                let ch = chars[i];
                out.push(ch);
                i += 1;
                if ch == '[' {
                    depth += 1;
                } else if ch == ']' {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
            }
            continue;
        }
        let prev_inside = i > 0 && (is_ident(chars[i - 1]) || chars[i - 1] == ']');
        if prev_inside || !(is_ident(c) || c == '\'') {
            out.push(c);
            i += 1;
            continue;
        }

        // An optional sheet prefix.
        let (sheet, ref_pos) = match parse_prefix(&chars, i) {
            Some((name, end)) => (Some(name), end),
            None => (None, i),
        };
        let target = match &sheet {
            Some(s) => s.to_lowercase() == edited_sheet.to_lowercase(),
            None => own_sheet.to_lowercase() == edited_sheet.to_lowercase(),
        };
        match parse_ref(&chars, ref_pos) {
            Some((end, reference)) => {
                let text: String = chars[i..end].iter().collect();
                if target {
                    let prefix: String = chars[i..ref_pos].iter().collect();
                    out.push_str(&rewrite(&prefix, &reference, &rows).unwrap_or(text));
                } else {
                    out.push_str(&text);
                }
                i = end;
            }
            None => {
                // A name, a function, a number: copy it whole.
                out.extend(&chars[i..ref_pos]);
                i = ref_pos;
                let start = i;
                while i < n && is_ident(chars[i]) {
                    i += 1;
                }
                if i == start {
                    if i < n {
                        out.push(chars[i]);
                        i += 1;
                    }
                } else {
                    out.extend(&chars[start..i]);
                }
            }
        }
    }
    (out != formula).then_some(out)
}

struct Deleted {
    first: u32,
    /// The first row after the deleted ones.
    end: u32,
    count: u32,
}

enum Reference {
    Cell(CellRef),
    CellRange(CellRef, CellRef),
    RowRange((bool, u32), (bool, u32)),
    /// `A:C`: rows do not matter.
    Columns,
}

struct CellRef {
    abs_col: bool,
    col: String,
    abs_row: bool,
    row: u32,
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '.' || c == '$' || c == '\\'
}

/// `Sheet!` or `'My Sheet'!` at `i`: the sheet's name and the position after
/// the `!`.
fn parse_prefix(chars: &[char], i: usize) -> Option<(String, usize)> {
    let n = chars.len();
    if chars[i] == '\'' {
        let mut name = String::new();
        let mut j = i + 1;
        while j < n {
            if chars[j] == '\'' {
                if j + 1 < n && chars[j + 1] == '\'' {
                    name.push('\'');
                    j += 2;
                    continue;
                }
                break;
            }
            name.push(chars[j]);
            j += 1;
        }
        if j + 1 < n && chars[j] == '\'' && chars[j + 1] == '!' {
            return Some((name, j + 2));
        }
        return None;
    }
    let mut j = i;
    while j < n && (chars[j].is_alphanumeric() || chars[j] == '_' || chars[j] == '.') {
        j += 1;
    }
    (j > i && j < n && chars[j] == '!').then(|| (chars[i..j].iter().collect(), j + 1))
}

fn boundary(chars: &[char], end: usize) -> bool {
    chars
        .get(end)
        .is_none_or(|&c| !(is_ident(c) || c == '(' || c == '!' || c == '['))
}

fn parse_cell(chars: &[char], i: usize) -> Option<(usize, CellRef)> {
    let n = chars.len();
    let mut j = i;
    let abs_col = chars.get(j) == Some(&'$');
    if abs_col {
        j += 1;
    }
    let cs = j;
    while j < n && chars[j].is_ascii_alphabetic() {
        j += 1;
    }
    if !(1..=3).contains(&(j - cs)) {
        return None;
    }
    let col: String = chars[cs..j].iter().collect();
    if col_number(&col) > MAX_COL {
        return None;
    }
    let abs_row = chars.get(j) == Some(&'$');
    if abs_row {
        j += 1;
    }
    let (end, row) = parse_digits(chars, j)?;
    Some((
        end,
        CellRef {
            abs_col,
            col,
            abs_row,
            row,
        },
    ))
}

fn parse_digits(chars: &[char], i: usize) -> Option<(usize, u32)> {
    let mut j = i;
    while j < chars.len() && chars[j].is_ascii_digit() {
        j += 1;
    }
    if j == i || j - i > 7 {
        return None;
    }
    let row: u32 = chars[i..j].iter().collect::<String>().parse().ok()?;
    (1..=MAX_ROW).contains(&row).then_some((j, row))
}

fn parse_row_part(chars: &[char], i: usize) -> Option<(usize, (bool, u32))> {
    let abs = chars.get(i) == Some(&'$');
    let (end, row) = parse_digits(chars, i + usize::from(abs))?;
    Some((end, (abs, row)))
}

fn parse_col_part(chars: &[char], i: usize) -> Option<usize> {
    let mut j = i + usize::from(chars.get(i) == Some(&'$'));
    let cs = j;
    while j < chars.len() && chars[j].is_ascii_alphabetic() {
        j += 1;
    }
    if !(1..=3).contains(&(j - cs)) {
        return None;
    }
    let col: String = chars[cs..j].iter().collect();
    (col_number(&col) <= MAX_COL).then_some(j)
}

/// The number of a column name of 1 to 3 ASCII letters (`A` is 1).
fn col_number(col: &str) -> u32 {
    col.bytes().fold(0, |acc, b| {
        acc * 26 + u32::from(b.to_ascii_uppercase() - b'A' + 1)
    })
}

fn parse_ref(chars: &[char], i: usize) -> Option<(usize, Reference)> {
    if i >= chars.len() {
        return None;
    }
    if let Some((end, c1)) = parse_cell(chars, i) {
        if chars.get(end) == Some(&':')
            && let Some((end2, c2)) = parse_cell(chars, end + 1)
            && boundary(chars, end2)
        {
            return Some((end2, Reference::CellRange(c1, c2)));
        }
        return boundary(chars, end).then_some((end, Reference::Cell(c1)));
    }
    if let Some((end, r1)) = parse_row_part(chars, i)
        && chars.get(end) == Some(&':')
        && let Some((end2, r2)) = parse_row_part(chars, end + 1)
        && boundary(chars, end2)
    {
        return Some((end2, Reference::RowRange(r1, r2)));
    }
    if let Some(end) = parse_col_part(chars, i)
        && chars.get(end) == Some(&':')
        && let Some(end2) = parse_col_part(chars, end + 1)
        && boundary(chars, end2)
    {
        return Some((end2, Reference::Columns));
    }
    None
}

impl Deleted {
    /// A single row: its new number, or `None` when it is deleted.
    fn cell(&self, row: u32) -> Option<u32> {
        if row < self.first {
            Some(row)
        } else if row >= self.end {
            Some(row - self.count)
        } else {
            None
        }
    }

    /// A span of rows: its new first and last, or `None` when nothing is left.
    fn span(&self, a: u32, b: u32) -> Option<(u32, u32)> {
        let (a, b) = (a.min(b), a.max(b));
        let start = if a < self.first {
            a
        } else if a < self.end {
            self.first
        } else {
            a - self.count
        };
        let end = if b < self.first {
            b
        } else if b < self.end {
            self.first - 1
        } else {
            b - self.count
        };
        (start <= end && end >= 1).then_some((start, end))
    }
}

fn fmt_cell(c: &CellRef, row: u32) -> String {
    format!(
        "{}{}{}{}",
        if c.abs_col { "$" } else { "" },
        c.col,
        if c.abs_row { "$" } else { "" },
        row
    )
}

fn fmt_row((abs, _): (bool, u32), row: u32) -> String {
    format!("{}{}", if abs { "$" } else { "" }, row)
}

/// The new text of a reference, with its sheet prefix, or `None` when it does
/// not change.
fn rewrite(prefix: &str, reference: &Reference, rows: &Deleted) -> Option<String> {
    let new = match reference {
        Reference::Columns => return None,
        Reference::Cell(c) => match rows.cell(c.row) {
            Some(row) if row == c.row => return None,
            Some(row) => format!("{prefix}{}", fmt_cell(c, row)),
            None => "#REF!".to_string(),
        },
        Reference::CellRange(c1, c2) => match rows.span(c1.row, c2.row) {
            Some((s, e)) if (s, e) == (c1.row, c2.row) => return None,
            Some((s, e)) => format!("{prefix}{}:{}", fmt_cell(c1, s), fmt_cell(c2, e)),
            None => "#REF!".to_string(),
        },
        Reference::RowRange(r1, r2) => match rows.span(r1.1, r2.1) {
            Some((s, e)) if (s, e) == (r1.1, r2.1) => return None,
            Some((s, e)) => format!("{prefix}{}:{}", fmt_row(*r1, s), fmt_row(*r2, e)),
            None => "#REF!".to_string(),
        },
    };
    Some(new)
}

#[cfg(test)]
mod tests {
    use super::shift_formula_rows;

    /// Delete rows 2 to 4 of `Sales`, for a formula on `on`.
    fn del(formula: &str, on: &str) -> Option<String> {
        shift_formula_rows(formula, on, "Sales", 2, 3)
    }

    #[test]
    fn table_column_names_are_not_cells() {
        assert_eq!(del("SUM(Table1[FY2024])", "Sales"), None);
        assert_eq!(del("[@Q3]+A9", "Sales").as_deref(), Some("[@Q3]+A6"));
        assert_eq!(del("[@Q3]+[@Q4]", "Sales"), None);
        assert_eq!(
            del("T[[#This Row],[Q3]]+A9", "Sales").as_deref(),
            Some("T[[#This Row],[Q3]]+A6")
        );
        assert_eq!(del("SUM(T[Q3", "Sales"), None);
    }

    #[test]
    fn names_past_xfd_are_not_cells() {
        assert_eq!(del("YTD2024*2", "Sales"), None);
        assert_eq!(del("XFD9+XFE9", "Sales").as_deref(), Some("XFD6+XFE9"));
    }

    #[test]
    fn absolute_cell_moves() {
        assert_eq!(del("$A$9+B9", "Sales").as_deref(), Some("$A$6+B6"));
    }

    #[test]
    fn range_starting_inside_starts_at_first_deleted_row() {
        assert_eq!(del("SUM(A2:A10)", "Sales").as_deref(), Some("SUM(A2:A7)"));
    }

    #[test]
    fn range_ending_inside_ends_before() {
        assert_eq!(del("SUM(A1:A3)", "Sales").as_deref(), Some("SUM(A1:A1)"));
    }

    #[test]
    fn cell_inside_becomes_ref_error() {
        assert_eq!(del("A3*2", "Sales").as_deref(), Some("#REF!*2"));
        assert_eq!(del("SUM(A3:A4)", "Sales").as_deref(), Some("SUM(#REF!)"));
    }

    #[test]
    fn cells_above_do_not_change() {
        assert_eq!(del("A1+B1", "Sales"), None);
    }

    #[test]
    fn whole_columns_do_not_change() {
        assert_eq!(del("SUM(A:A)", "Sales"), None);
        assert_eq!(
            del("SUM($A:$C)+A9", "Sales").as_deref(),
            Some("SUM($A:$C)+A6")
        );
    }

    #[test]
    fn whole_rows_follow_the_range_rule() {
        assert_eq!(del("SUM(5:9)", "Sales").as_deref(), Some("SUM(2:6)"));
        assert_eq!(del("SUM(2:3)", "Sales").as_deref(), Some("SUM(#REF!)"));
    }

    #[test]
    fn text_is_not_touched() {
        assert_eq!(del("\"A9\"&A9", "Sales").as_deref(), Some("\"A9\"&A6"));
        assert_eq!(del("\"say \"\"A9\"\"\"", "Sales"), None);
    }

    #[test]
    fn function_names_and_defined_names_are_not_touched() {
        assert_eq!(del("LOG10(A9)", "Sales").as_deref(), Some("LOG10(A6)"));
        assert_eq!(del("LOG10(2)+Rate2024", "Sales"), None);
    }

    #[test]
    fn only_references_to_the_edited_sheet_change() {
        assert_eq!(del("A9", "Other"), None);
        assert_eq!(del("Sales!A9", "Other").as_deref(), Some("Sales!A6"));
        assert_eq!(del("sales!A9", "Other").as_deref(), Some("sales!A6"));
        assert_eq!(del("Other!A9+A9", "Sales").as_deref(), Some("Other!A9+A6"));
    }

    #[test]
    fn quoted_sheet_names() {
        let f = |s: &str| shift_formula_rows(s, "Other", "My Sheet", 2, 3);
        assert_eq!(f("'My Sheet'!A9").as_deref(), Some("'My Sheet'!A6"));
        assert_eq!(f("'my sheet'!A3").as_deref(), Some("#REF!"));
        assert_eq!(f("'Your Sheet'!A9"), None);
        assert_eq!(f("'My Sheet'!A1:B9").as_deref(), Some("'My Sheet'!A1:B6"));
    }

    #[test]
    fn nothing_to_do() {
        assert_eq!(shift_formula_rows("A9", "Sales", "Sales", 2, 0), None);
        assert_eq!(shift_formula_rows("A9", "Sales", "Sales", 0, 3), None);
    }
}
