//! Scheduled custom-report delivery (`05a`).
//!
//! The worker has no tenant of its own, so it reads due schedules through
//! `sc_due_scheduled_reports` and then does every tenant-scoped write inside `begin_tenant_tx`. The
//! artifact is written to disk *before* the schedule is advanced, and the advance is a single
//! statement, so a crash mid-run re-delivers rather than silently skipping a week. An email the mailer
//! refuses fails the delivery outright, so `next_run_at` never advances past an undelivered report.

use anyhow::Context;
use arrow::array::{ArrayRef, Float64Array, Int64Array, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use chrono::{DateTime, Utc};
use sc_analytics::compiler::ReportQuery;
use sc_analytics::export::{build_xlsx, write_csv_header, write_csv_row, CsvPreset, ExportCell};
use sc_analytics::reports::run_report_json;
use sc_core::TenantId;
use sc_db::repos::reports::{self as reports_repo, DueScheduledReport};
use serde_json::Value;
use sqlx::PgPool;
use std::path::{Path, PathBuf};
use std::time::Duration as StdDuration;
use tokio::sync::watch;

use crate::weekly_report::Mailer;

/// How many due schedules one pass claims.
pub const SCHEDULED_REPORT_BATCH: i64 = 25;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ScheduledReportTick {
    pub due: usize,
    pub delivered: usize,
    pub skipped: usize,
}

fn export_cell(value: &Value) -> ExportCell {
    match value {
        Value::Null => ExportCell::Empty,
        Value::String(text) => ExportCell::Text(text.clone()),
        Value::Bool(flag) => ExportCell::Text(flag.to_string()),
        Value::Number(number) => match number.as_i64() {
            Some(int) => ExportCell::Int(int),
            None => ExportCell::Text(number.to_string()),
        },
        other => ExportCell::Text(other.to_string()),
    }
}

/// The Arrow type a JSON column maps to. A column of integers stays an integer (never widened to a
/// float), so money and counters keep their exact value in the artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnKind {
    Int,
    Float,
    Text,
}

/// Infers one column's type from its values; a column with no number is text.
pub fn column_kind(rows: &[serde_json::Map<String, Value>], column: &str) -> ColumnKind {
    let mut saw_number = false;
    let mut saw_float = false;
    for row in rows {
        match row.get(column) {
            Some(Value::Number(number)) => {
                saw_number = true;
                if number.as_i64().is_none() {
                    saw_float = true;
                }
            }
            Some(Value::Null) | None => {}
            Some(_) => return ColumnKind::Text,
        }
    }
    match (saw_number, saw_float) {
        (false, _) => ColumnKind::Text,
        (true, true) => ColumnKind::Float,
        (true, false) => ColumnKind::Int,
    }
}

fn text_of(value: Option<&Value>) -> Option<String> {
    match value {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(Value::Bool(flag)) => Some(flag.to_string()),
        Some(other) => Some(other.to_string()),
    }
}

/// Builds one Arrow batch from the semantic layer's columns and rows.
pub fn build_record_batch(
    columns: &[String],
    rows: &[serde_json::Map<String, Value>],
) -> anyhow::Result<RecordBatch> {
    let mut fields = Vec::with_capacity(columns.len());
    let mut arrays: Vec<ArrayRef> = Vec::with_capacity(columns.len());

    for column in columns {
        match column_kind(rows, column) {
            ColumnKind::Int => {
                fields.push(Field::new(column, DataType::Int64, true));
                let values: Vec<Option<i64>> = rows
                    .iter()
                    .map(|row| row.get(column).and_then(Value::as_i64))
                    .collect();
                arrays.push(std::sync::Arc::new(Int64Array::from(values)) as ArrayRef);
            }
            ColumnKind::Float => {
                fields.push(Field::new(column, DataType::Float64, true));
                let values: Vec<Option<f64>> = rows
                    .iter()
                    .map(|row| row.get(column).and_then(Value::as_f64))
                    .collect();
                arrays.push(std::sync::Arc::new(Float64Array::from(values)) as ArrayRef);
            }
            ColumnKind::Text => {
                fields.push(Field::new(column, DataType::Utf8, true));
                let values: Vec<Option<String>> =
                    rows.iter().map(|row| text_of(row.get(column))).collect();
                arrays.push(std::sync::Arc::new(StringArray::from(values)) as ArrayRef);
            }
        }
    }

    let schema = std::sync::Arc::new(Schema::new(fields));
    RecordBatch::try_new(schema, arrays).context("build the scheduled Parquet record batch")
}

/// Serialises a batch as a Parquet file with the workspace's zstd codec.
pub fn render_parquet(
    columns: &[String],
    rows: &[serde_json::Map<String, Value>],
) -> anyhow::Result<Vec<u8>> {
    let batch = build_record_batch(columns, rows)?;
    let mut buffer: Vec<u8> = Vec::new();
    let mut writer = parquet::arrow::ArrowWriter::try_new(&mut buffer, batch.schema(), None)
        .context("open the scheduled Parquet writer")?;
    writer
        .write(&batch)
        .context("write the scheduled Parquet batch")?;
    writer
        .close()
        .context("close the scheduled Parquet writer")?;
    Ok(buffer)
}

/// Renders one artifact. CSV, XLSX and Parquet are all supported; an unknown format is refused
/// rather than written as a mislabelled file.
pub fn render_artifact(
    columns: &[String],
    rows: &[serde_json::Map<String, Value>],
    format: &str,
) -> anyhow::Result<Vec<u8>> {
    match format {
        "csv" => {
            let mut buffer = Vec::new();
            write_csv_header(&mut buffer, columns, CsvPreset::ExcelCzSk)
                .context("render the scheduled CSV header")?;
            for row in rows {
                let cells: Vec<ExportCell> = columns
                    .iter()
                    .map(|column| {
                        row.get(column)
                            .map(export_cell)
                            .unwrap_or(ExportCell::Empty)
                    })
                    .collect();
                write_csv_row(&mut buffer, &cells, CsvPreset::ExcelCzSk)
                    .context("render a scheduled CSV row")?;
            }
            Ok(buffer)
        }
        "xlsx" => {
            let cells: Vec<Vec<ExportCell>> = rows
                .iter()
                .map(|row| {
                    columns
                        .iter()
                        .map(|column| {
                            row.get(column)
                                .map(export_cell)
                                .unwrap_or(ExportCell::Empty)
                        })
                        .collect()
                })
                .collect();
            build_xlsx(columns, &cells).context("render the scheduled XLSX workbook")
        }
        "parquet" => render_parquet(columns, rows),
        other => anyhow::bail!("unknown schedule format `{other}`"),
    }
}

/// The rolling window one delivery covers, ending at `now`.
///
/// A saved report keeps its metric/dimension/filter shape but never its literal dates: the spec was
/// saved once, so `query.from..query.to` is re-anchored to the last day, week or month on every run.
/// A daily schedule therefore covers the last day, a weekly one the last seven days, and a monthly
/// one the last thirty.
pub fn cadence_window(
    cadence: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<(DateTime<Utc>, DateTime<Utc>)> {
    let days = match cadence.trim() {
        "daily" => 1,
        "weekly" => 7,
        "monthly" => 30,
        other => anyhow::bail!("unknown schedule cadence `{other}`"),
    };
    Ok((now - chrono::Duration::days(days), now))
}

/// The merchant-facing body. It names the file format and the window, never a server-side path:
/// `export_dir` is an internal detail of the worker's filesystem.
pub fn email_body(query: &ReportQuery, format: &str, row_count: usize) -> String {
    format!(
        "Your scheduled {format} report is ready. {row_count} rows, {} to {}.",
        query.from.to_rfc3339(),
        query.to.to_rfc3339()
    )
}

fn artifact_name(schedule: &DueScheduledReport, query: &ReportQuery, format: &str) -> String {
    let extension = match format {
        "xlsx" => "xlsx",
        "parquet" => "parquet",
        _ => "csv",
    };
    format!(
        "report-{}-{}-{}.{extension}",
        schedule.saved_report_id,
        query.from.format("%Y-%m-%d"),
        schedule.id
    )
}

async fn deliver(
    pool: &PgPool,
    client: &clickhouse::Client,
    mailer: &dyn Mailer,
    export_dir: &Path,
    schedule: &DueScheduledReport,
    now: DateTime<Utc>,
) -> anyhow::Result<PathBuf> {
    let tenant_id = TenantId(schedule.tenant_id);
    let mut query: ReportQuery = serde_json::from_value(schedule.spec_json.clone())
        .context("a saved report carries a report spec this build cannot read")?;
    query.comparison = None;
    let (from, to) = cadence_window(&schedule.cadence, now)?;
    query.from = from;
    query.to = to;

    let result = run_report_json(client, tenant_id, &query).await?;
    let bytes = render_artifact(&result.columns, &result.rows, &schedule.format)?;

    tokio::fs::create_dir_all(export_dir)
        .await
        .context("create the export directory")?;
    let path = export_dir.join(artifact_name(schedule, &query, &schedule.format));
    tokio::fs::write(&path, &bytes)
        .await
        .context("write the scheduled report artifact")?;

    let delivery = deliver_email(mailer, schedule, &query, result.rows.len()).await;
    let next_run_at = next_run_at_after(now, &schedule.cadence, delivery)?;
    reports_repo::mark_scheduled_report_run(pool, tenant_id, schedule.id, now, next_run_at).await?;
    Ok(path)
}

/// Sends one scheduled report, or does nothing when the destination is not an email.
async fn deliver_email(
    mailer: &dyn Mailer,
    schedule: &DueScheduledReport,
    query: &ReportQuery,
    row_count: usize,
) -> anyhow::Result<()> {
    if schedule.destination_kind != "email" {
        return Ok(());
    }
    let recipient = schedule
        .destination_cfg
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if recipient.is_empty() {
        return Ok(());
    }
    let subject = format!(
        "Scheduled report {}-{} ({row_count} rows)",
        query.from.format("%Y-%m-%d"),
        query.to.format("%Y-%m-%d"),
    );
    let body = email_body(query, &schedule.format, row_count);
    mailer
        .send(&recipient, &subject, &body, &body)
        .await
        .context("send the scheduled report email")
}

/// The next run instant, advanced only once the delivery actually reached its destination.
///
/// A mailer that refuses the message must leave `next_run_at` untouched, so the next pass retries it
/// instead of recording a week nobody received.
pub fn next_run_at_after(
    now: DateTime<Utc>,
    cadence: &str,
    delivery: anyhow::Result<()>,
) -> anyhow::Result<DateTime<Utc>> {
    delivery?;
    reports_repo::advance_by(now, cadence)
}

/// One delivery pass over every due schedule.
pub async fn run_scheduled_reports_once(
    pool: &PgPool,
    client: &clickhouse::Client,
    mailer: &dyn Mailer,
    export_dir: &Path,
    now: DateTime<Utc>,
) -> anyhow::Result<ScheduledReportTick> {
    let due = reports_repo::due_scheduled_reports(pool, SCHEDULED_REPORT_BATCH).await?;
    let mut tick = ScheduledReportTick {
        due: due.len(),
        ..ScheduledReportTick::default()
    };
    for schedule in due {
        match deliver(pool, client, mailer, export_dir, &schedule, now).await {
            Ok(path) => {
                tick.delivered += 1;
                tracing::info!(
                    schedule_id = schedule.id,
                    tenant_id = schedule.tenant_id,
                    artifact = %path.display(),
                    "scheduled report delivered"
                );
            }
            Err(error) => {
                tick.skipped += 1;
                tracing::warn!(
                    schedule_id = schedule.id,
                    tenant_id = schedule.tenant_id,
                    %error,
                    "scheduled report skipped"
                );
            }
        }
    }
    Ok(tick)
}

pub async fn run_scheduled_report_loop(
    pool: PgPool,
    client: clickhouse::Client,
    mailer: std::sync::Arc<dyn Mailer>,
    export_dir: PathBuf,
    interval: StdDuration,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                match run_scheduled_reports_once(
                    &pool,
                    &client,
                    mailer.as_ref(),
                    &export_dir,
                    Utc::now(),
                )
                .await
                {
                    Ok(tick) => tracing::info!(
                        due = tick.due,
                        delivered = tick.delivered,
                        skipped = tick.skipped,
                        "scheduled report pass complete"
                    ),
                    Err(error) => tracing::warn!(%error, "scheduled report pass failed"),
                }
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query() -> ReportQuery {
        ReportQuery {
            metrics: vec!["renders".to_string()],
            dimensions: vec!["day".to_string()],
            filters: Vec::new(),
            from: chrono::DateTime::<Utc>::from_naive_utc_and_offset(
                chrono::NaiveDate::from_ymd_opt(2026, 12, 8)
                    .and_then(|date| date.and_hms_opt(0, 0, 0))
                    .expect("date"),
                Utc,
            ),
            to: chrono::DateTime::<Utc>::from_naive_utc_and_offset(
                chrono::NaiveDate::from_ymd_opt(2026, 12, 15)
                    .and_then(|date| date.and_hms_opt(0, 0, 0))
                    .expect("date"),
                Utc,
            ),
            time_zone: "Europe/Prague".to_string(),
            exclude_ivt: true,
            limit: 100,
            comparison: None,
        }
    }

    fn rows() -> Vec<serde_json::Map<String, Value>> {
        vec![serde_json::json!({ "day": "2026-12-08", "renders": 12 })
            .as_object()
            .cloned()
            .expect("object")]
    }

    fn schedule(format: &str) -> DueScheduledReport {
        DueScheduledReport {
            id: 4,
            tenant_id: 7,
            saved_report_id: 3,
            cadence: "daily".to_string(),
            format: format.to_string(),
            destination_kind: "email".to_string(),
            destination_cfg: serde_json::json!({ "email": "owner@example.eu" }),
            spec_json: serde_json::json!({}),
        }
    }

    #[test]
    fn a_scheduled_csv_artifact_is_rendered_with_the_shared_export_writer() {
        let columns = vec!["day".to_string(), "renders".to_string()];
        let bytes = render_artifact(&columns, &rows(), "csv").expect("csv");
        let text = String::from_utf8(bytes).expect("utf-8");
        assert!(text.contains("2026-12-08"), "{text}");
    }

    #[test]
    fn a_scheduled_xlsx_artifact_is_a_zip_container() {
        let columns = vec!["day".to_string(), "renders".to_string()];
        let bytes = render_artifact(&columns, &rows(), "xlsx").expect("xlsx");
        assert_eq!(&bytes[..2], b"PK");
    }

    #[test]
    fn a_scheduled_parquet_artifact_is_a_parquet_container_with_typed_columns() {
        let columns = vec!["day".to_string(), "renders".to_string(), "ctr".to_string()];
        let rows = vec![serde_json::json!({
            "day": "2026-12-08",
            "renders": 12,
            "ctr": 0.5
        })
        .as_object()
        .cloned()
        .expect("object")];

        let bytes = render_artifact(&columns, &rows, "parquet").expect("parquet");
        assert_eq!(&bytes[..4], b"PAR1", "the Parquet magic header");
        assert_eq!(&bytes[bytes.len() - 4..], b"PAR1", "and its footer");

        let batch = build_record_batch(&columns, &rows).expect("batch");
        let schema = batch.schema();
        assert_eq!(schema.field(1).data_type(), &DataType::Int64);
        assert_eq!(schema.field(2).data_type(), &DataType::Float64);
        assert_eq!(schema.field(0).data_type(), &DataType::Utf8);
    }

    #[test]
    fn an_unknown_format_is_refused_instead_of_writing_a_mislabelled_file() {
        let columns = vec!["day".to_string()];
        assert!(render_artifact(&columns, &rows(), "ndjson").is_err());
    }

    #[test]
    fn column_types_are_inferred_from_the_values() {
        let rows = vec![
            serde_json::json!({ "count": 3, "share": 1.5, "label": "a" })
                .as_object()
                .cloned()
                .expect("object"),
        ];
        assert_eq!(column_kind(&rows, "count"), ColumnKind::Int);
        assert_eq!(column_kind(&rows, "share"), ColumnKind::Float);
        assert_eq!(column_kind(&rows, "label"), ColumnKind::Text);
        assert_eq!(
            column_kind(&rows, "missing"),
            ColumnKind::Text,
            "an absent column stays a nullable text field"
        );
    }

    #[test]
    fn an_empty_result_still_writes_a_valid_parquet_file() {
        let columns = vec!["day".to_string(), "renders".to_string()];
        let bytes = render_parquet(&columns, &[]).expect("parquet");
        assert_eq!(&bytes[..4], b"PAR1");
    }

    #[test]
    fn artifact_names_carry_the_window_and_the_schedule() {
        let name = artifact_name(&schedule("xlsx"), &query(), "xlsx");
        assert_eq!(name, "report-3-2026-12-08-4.xlsx");
        assert!(artifact_name(&schedule("csv"), &query(), "csv").ends_with(".csv"));
        assert!(artifact_name(&schedule("parquet"), &query(), "parquet").ends_with(".parquet"));
    }

    #[test]
    fn a_delivery_window_rolls_forward_to_now_by_its_cadence() {
        let now = chrono::DateTime::<Utc>::from_naive_utc_and_offset(
            chrono::NaiveDate::from_ymd_opt(2026, 12, 15)
                .and_then(|date| date.and_hms_opt(6, 0, 0))
                .expect("date"),
            Utc,
        );
        for (cadence, days) in [("daily", 1), ("weekly", 7), ("monthly", 30)] {
            let (from, to) = cadence_window(cadence, now).expect("window");
            assert_eq!(to, now, "{cadence} ends at the run instant");
            assert_eq!((to - from).num_days(), days, "{cadence} covers {days} days");
        }
        assert!(cadence_window("hourly", now).is_err());
    }

    #[test]
    fn a_refused_email_never_advances_the_schedule() {
        let now = chrono::DateTime::<Utc>::from_naive_utc_and_offset(
            chrono::NaiveDate::from_ymd_opt(2026, 12, 15)
                .and_then(|date| date.and_hms_opt(6, 0, 0))
                .expect("date"),
            Utc,
        );

        let refused = anyhow::anyhow!("Resend rejected the message");
        assert!(
            next_run_at_after(now, "daily", Err(refused)).is_err(),
            "an undelivered report must not move next_run_at"
        );

        let advanced = next_run_at_after(now, "daily", Ok(())).expect("advance");
        assert_eq!(advanced, now + chrono::Duration::days(1));
    }

    #[test]
    fn the_merchant_email_never_leaks_the_export_directory() {
        let mut query = query();
        let (from, to) = cadence_window("weekly", query.to).expect("window");
        query.from = from;
        query.to = to;

        let body = email_body(&query, "xlsx", 12);

        assert!(body.contains("xlsx"));
        assert!(body.contains("12 rows"));
        assert!(!body.contains("export"), "{body}");
        assert!(
            !body.contains('/'),
            "a filesystem path never reaches a merchant: {body}"
        );
    }
}
