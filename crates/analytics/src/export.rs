//! Streamed CSV (RFC 4180 and the CZ/SK Excel preset) and XLSX export (`ARCHITECTURE.md` §9b).
//!
//! Rows are written straight to any `std::io::Write`, so the API can stream a large export
//! without ever buffering the whole table in memory.

use anyhow::Context;
use std::io::Write;

pub const MAX_XLSX_ROWS: usize = 100_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CsvPreset {
    /// Comma, dot decimals, no BOM — for tools and agencies.
    Rfc4180,
    /// Semicolon, decimal comma, UTF-8 BOM — what Czech and Slovak Excel expects.
    ExcelCzSk,
}

impl CsvPreset {
    pub fn delimiter(self) -> char {
        match self {
            Self::Rfc4180 => ',',
            Self::ExcelCzSk => ';',
        }
    }

    pub fn uses_bom(self) -> bool {
        matches!(self, Self::ExcelCzSk)
    }

    pub fn decimal_comma(self) -> bool {
        matches!(self, Self::ExcelCzSk)
    }

    pub fn from_slug(slug: &str) -> Option<Self> {
        match slug {
            "csv_rfc" => Some(Self::Rfc4180),
            "csv_cz_sk" => Some(Self::ExcelCzSk),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ExportCell {
    Text(String),
    Int(i64),
    Float(f64),
    Empty,
}

/// Spreadsheet formula injection guard: values starting with `=`, `+`, `-`, `@` are prefixed
/// with `'` unless they are plain numbers.
fn formula_guard(text: &str) -> bool {
    let trimmed = text.trim_start();
    let first = match trimmed.chars().next() {
        Some(ch) => ch,
        None => return false,
    };
    if !matches!(first, '=' | '+' | '-' | '@') {
        return false;
    }
    trimmed.parse::<f64>().is_err()
}

fn quote_field(value: &str, delimiter: char) -> String {
    let escaped = value.replace('"', "\"\"");
    let needs_quotes = value.contains(delimiter)
        || value.contains('"')
        || value.contains('\n')
        || value.contains('\r');
    if needs_quotes {
        format!("\"{escaped}\"")
    } else {
        escaped
    }
}

fn render_cell(cell: &ExportCell, preset: CsvPreset) -> String {
    match cell {
        ExportCell::Text(text) => {
            if formula_guard(text) {
                format!("'{text}")
            } else {
                text.clone()
            }
        }
        ExportCell::Int(value) => value.to_string(),
        ExportCell::Float(value) => {
            let text = value.to_string();
            if preset.decimal_comma() {
                text.replace('.', ",")
            } else {
                text
            }
        }
        ExportCell::Empty => String::new(),
    }
}

pub fn write_csv_header<W: Write>(
    writer: &mut W,
    columns: &[String],
    preset: CsvPreset,
) -> anyhow::Result<()> {
    if preset.uses_bom() {
        writer
            .write_all("\u{feff}".as_bytes())
            .context("write UTF-8 BOM")?;
    }
    let delimiter = preset.delimiter();
    let line = columns
        .iter()
        .map(|name| quote_field(name, delimiter))
        .collect::<Vec<_>>()
        .join(&delimiter.to_string());
    writer
        .write_all(line.as_bytes())
        .context("write CSV header")?;
    writer.write_all(b"\r\n").context("terminate CSV header")?;
    Ok(())
}

pub fn write_csv_row<W: Write>(
    writer: &mut W,
    values: &[ExportCell],
    preset: CsvPreset,
) -> anyhow::Result<()> {
    let delimiter = preset.delimiter();
    let line = values
        .iter()
        .map(|cell| quote_field(&render_cell(cell, preset), delimiter))
        .collect::<Vec<_>>()
        .join(&delimiter.to_string());
    writer.write_all(line.as_bytes()).context("write CSV row")?;
    writer.write_all(b"\r\n").context("terminate CSV row")?;
    Ok(())
}

/// Builds a single-sheet XLSX workbook. Capped at 100k rows; larger exports become a job.
pub fn build_xlsx(columns: &[String], rows: &[Vec<ExportCell>]) -> anyhow::Result<Vec<u8>> {
    if rows.len() > MAX_XLSX_ROWS {
        anyhow::bail!(
            "XLSX export is limited to {MAX_XLSX_ROWS} rows, got {}",
            rows.len()
        );
    }

    let mut workbook = rust_xlsxwriter::Workbook::new();
    let sheet = workbook.add_worksheet();

    for (index, name) in columns.iter().enumerate() {
        sheet
            .write_string(0, index as u16, name.as_str())
            .context("write XLSX header")?;
    }

    for (row_index, row) in rows.iter().enumerate() {
        let r = (row_index + 1) as u32;
        for (col_index, cell) in row.iter().enumerate() {
            let c = col_index as u16;
            match cell {
                ExportCell::Text(text) => {
                    sheet.write_string(r, c, text.as_str())?;
                }
                ExportCell::Int(value) => {
                    sheet.write_number(r, c, *value as f64)?;
                }
                ExportCell::Float(value) => {
                    sheet.write_number(r, c, *value)?;
                }
                ExportCell::Empty => {}
            }
        }
    }

    workbook.save_to_buffer().context("serialize XLSX workbook")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row() -> Vec<ExportCell> {
        vec![
            ExportCell::Text("Czechia".to_string()),
            ExportCell::Int(42),
            ExportCell::Float(12.34),
            ExportCell::Empty,
        ]
    }

    #[test]
    fn excel_cz_sk_uses_bom_semicolon_and_decimal_comma() {
        let mut out = Vec::new();
        write_csv_header(
            &mut out,
            &["country".to_string(), "renders".to_string()],
            CsvPreset::ExcelCzSk,
        )
        .expect("header");
        write_csv_row(&mut out, &row(), CsvPreset::ExcelCzSk).expect("row");

        assert!(out.starts_with(&[0xEF, 0xBB, 0xBF]), "UTF-8 BOM required");
        let text = String::from_utf8(out[3..].to_vec()).expect("utf8");
        assert!(text.contains("country;renders"));
        assert!(text.contains("12,34"), "decimal comma expected: {text}");
        assert!(!text.contains("12.34"));
    }

    #[test]
    fn rfc4180_uses_comma_and_dot_without_bom() {
        let mut out = Vec::new();
        write_csv_header(&mut out, &["a".to_string()], CsvPreset::Rfc4180).expect("header");
        write_csv_row(&mut out, &row(), CsvPreset::Rfc4180).expect("row");

        assert!(!out.starts_with(&[0xEF, 0xBB, 0xBF]), "no BOM for RFC 4180");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("Czechia,42,12.34"));
    }

    #[test]
    fn formula_injection_is_neutralized() {
        let mut out = Vec::new();
        write_csv_row(
            &mut out,
            &[
                ExportCell::Text("=CMD|'/c calc'!A1".to_string()),
                ExportCell::Text("+1234".to_string()),
                ExportCell::Text("-12abc".to_string()),
                ExportCell::Text("-12".to_string()),
                ExportCell::Text("@sum".to_string()),
            ],
            CsvPreset::Rfc4180,
        )
        .expect("row");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("'=CMD|"), "{text}");
        assert!(
            text.contains(",+1234,"),
            "pure numbers stay untouched: {text}"
        );
        assert!(text.contains("'-12abc"), "{text}");
        assert!(
            text.contains(",-12,"),
            "pure numbers stay untouched: {text}"
        );
        assert!(text.contains("'@sum"), "{text}");
    }

    #[test]
    fn fields_with_delimiters_and_quotes_are_quoted() {
        let mut out = Vec::new();
        write_csv_row(
            &mut out,
            &[
                ExportCell::Text("a,b".to_string()),
                ExportCell::Text("say \"hi\"".to_string()),
            ],
            CsvPreset::Rfc4180,
        )
        .expect("row");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("\"a,b\""), "{text}");
        assert!(text.contains("\"say \"\"hi\"\"\""), "{text}");
    }

    #[test]
    fn xlsx_output_has_zip_magic_bytes() {
        let bytes = build_xlsx(
            &["country".to_string(), "renders".to_string()],
            &[vec![ExportCell::Text("CZ".to_string()), ExportCell::Int(7)]],
        )
        .expect("xlsx");
        assert!(bytes.starts_with(b"PK\x03\x04"), "XLSX is a ZIP archive");
    }

    #[test]
    fn xlsx_rejects_more_than_the_row_cap() {
        let rows = vec![vec![ExportCell::Int(1)]; MAX_XLSX_ROWS + 1];
        let error = build_xlsx(&["n".to_string()], &rows).expect_err("must reject");
        assert!(error.to_string().contains("limited to"));
    }

    #[test]
    fn preset_slugs_match_the_api_contract() {
        assert_eq!(CsvPreset::from_slug("csv_rfc"), Some(CsvPreset::Rfc4180));
        assert_eq!(
            CsvPreset::from_slug("csv_cz_sk"),
            Some(CsvPreset::ExcelCzSk)
        );
        assert_eq!(CsvPreset::from_slug("xlsx"), None);
    }
}
