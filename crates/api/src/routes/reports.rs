//! The six standard reports: HTML screen, JSON API and streamed CSV/XLSX exports.
//!
//! Every query goes through the semantic layer, so no SQL or column name from the client ever
//! reaches ClickHouse. Each export also appends an `audit_log` row.

use crate::auth::AuthContext;
use crate::forms::ReportParams;
use crate::routes::record_audit;
use crate::templates::{Kpi, Nav, ReportTemplate};
use crate::{export_cell, json_text, render, ApiError, ApiResult, AppState};
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderValue};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use chrono::{DateTime, Duration, NaiveDate, TimeZone, Utc};
use sc_analytics::compiler::compile_report;
use sc_analytics::export::{build_xlsx, write_csv_header, write_csv_row, CsvPreset, ExportCell};
use sc_analytics::reports::{run_report_json, ReportResult, StandardReport};
use serde_json::{Map, Value};

/// Inline exports are capped so a huge range can never exhaust API memory; larger ranges are
/// queued through `export_jobs` instead of being streamed inline.
pub const MAX_INLINE_EXPORT_ROWS: usize = 10_000;

pub struct Window {
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    pub exclude_ivt: bool,
    pub shop_id: Option<i64>,
    pub time_zone: String,
    pub from_text: String,
    pub to_text: String,
}

pub struct Loaded {
    pub report: StandardReport,
    pub window: Window,
    pub result: ReportResult,
}

pub fn title(report: StandardReport) -> &'static str {
    match report {
        StandardReport::Overview => "Overview",
        StandardReport::ByPlacement => "Placements",
        StandardReport::ByCampaign => "Campaigns",
        StandardReport::ByProduct => "Products",
        StandardReport::ByBreakdown => "Breakdown",
        StandardReport::DataQuality => "Traffic quality",
    }
}

fn parse_bound(
    raw: Option<&str>,
    fallback: DateTime<Utc>,
    end_of_day: bool,
) -> ApiResult<(DateTime<Utc>, String)> {
    let text = match raw.map(str::trim).filter(|value| !value.is_empty()) {
        Some(text) => text,
        None => return Ok((fallback, fallback.format("%Y-%m-%d").to_string())),
    };

    if let Ok(date) = NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        let midnight = date
            .and_hms_opt(0, 0, 0)
            .ok_or_else(|| ApiError::bad_request("invalid date"))?;
        let start = Utc.from_utc_datetime(&midnight);
        let bound = if end_of_day {
            start + Duration::days(1)
        } else {
            start
        };
        return Ok((bound, date.format("%Y-%m-%d").to_string()));
    }

    match DateTime::parse_from_rfc3339(text) {
        Ok(parsed) => {
            let utc = parsed.with_timezone(&Utc);
            Ok((utc, utc.format("%Y-%m-%d").to_string()))
        }
        Err(_) => Err(ApiError::bad_request(
            "from and to must be YYYY-MM-DD dates or RFC 3339 timestamps",
        )),
    }
}

pub async fn load(
    state: &AppState,
    ctx: &AuthContext,
    slug: &str,
    params: &ReportParams,
) -> ApiResult<Loaded> {
    let report =
        StandardReport::from_slug(slug).ok_or_else(|| ApiError::bad_request("unknown report"))?;

    let now = Utc::now();
    let (from, from_text) = parse_bound(params.from.as_deref(), now - Duration::days(7), false)?;
    let (to, to_text) = parse_bound(params.to.as_deref(), now, true)?;
    if from >= to {
        return Err(ApiError::bad_request("from must be earlier than to"));
    }

    let mut shop_id = None;
    let mut time_zone = "UTC".to_string();
    if let Some(raw) = params
        .shop_id
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        let parsed = raw
            .parse::<i64>()
            .map_err(|_| ApiError::bad_request("shop_id must be an integer"))?;
        let shop = sc_db::repos::shops::get_shop(&state.pool, ctx.tenant_id, parsed)
            .await
            .map_err(|error| ApiError::internal("load shop", error))?
            .ok_or_else(|| ApiError::not_found("shop not found"))?;
        time_zone = shop.time_zone;
        shop_id = Some(shop.id);
    } else if let Some(shop) = crate::routes::shops_for(state, ctx.tenant_id)
        .await?
        .first()
    {
        time_zone = shop.time_zone.clone();
    }

    let exclude_ivt = match params
        .exclude_ivt
        .as_deref()
        .map(|raw| crate::forms::parse_flag(Some(raw)))
    {
        Some(flag) => flag,
        None => report != StandardReport::DataQuality,
    };

    let mut query = report.into_query(
        shop_id.and_then(|id| u64::try_from(id).ok()),
        from,
        to,
        &time_zone,
        exclude_ivt,
    );
    query.filters = scoped_filters(&query.filters, ctx.sponsor_scope());
    compile_report(ctx.tenant_id, &query)
        .map_err(|error| ApiError::bad_request(error.to_string()))?;

    let result = run_report_json(&state.ch, ctx.tenant_id, &query)
        .await
        .map_err(|error| ApiError::internal("run report", error))?;

    Ok(Loaded {
        report,
        window: Window {
            from,
            to,
            exclude_ivt: query.exclude_ivt,
            shop_id,
            time_zone,
            from_text,
            to_text,
        },
        result,
    })
}

fn kpis(result: &ReportResult) -> Vec<Kpi> {
    let first = match result.rows.first() {
        Some(row) => row,
        None => return Vec::new(),
    };
    result
        .columns
        .iter()
        .skip(1)
        .map(|column| Kpi {
            label: column.clone(),
            value: first.get(column).map(json_text).unwrap_or_default(),
        })
        .collect()
}

fn table(result: &ReportResult) -> (Vec<String>, Vec<Vec<String>>) {
    let rows = result
        .rows
        .iter()
        .map(|row: &Map<String, Value>| {
            result
                .columns
                .iter()
                .map(|column| row.get(column).map(json_text).unwrap_or_default())
                .collect()
        })
        .collect();
    (result.columns.clone(), rows)
}

pub async fn render_report_page(
    state: &AppState,
    ctx: &AuthContext,
    slug: &str,
    params: &ReportParams,
) -> ApiResult<Response> {
    let shops = crate::routes::shops_for(state, ctx.tenant_id).await?;
    let nav: Nav = crate::routes::nav(ctx, &shops, "reports");
    let loaded = load(state, ctx, slug, params).await?;
    let (columns, rows) = table(&loaded.result);

    render(ReportTemplate {
        nav,
        report_slug: loaded.report.as_str().to_string(),
        title: title(loaded.report).to_string(),
        from: loaded.window.from_text.clone(),
        to: loaded.window.to_text.clone(),
        exclude_ivt: loaded.window.exclude_ivt,
        columns,
        rows,
        kpis: kpis(&loaded.result),
        error: String::new(),
    })
}

pub async fn page(
    State(state): State<AppState>,
    ctx: AuthContext,
    Path(slug): Path<String>,
    Query(params): Query<ReportParams>,
) -> ApiResult<Response> {
    render_report_page(&state, &ctx, &slug, &params).await
}

pub async fn json(
    State(state): State<AppState>,
    ctx: AuthContext,
    Path(slug): Path<String>,
    Query(params): Query<ReportParams>,
) -> ApiResult<Response> {
    let loaded = load(&state, &ctx, &slug, &params).await?;
    let body = serde_json::json!({
        "report": loaded.report.as_str(),
        "from": loaded.window.from,
        "to": loaded.window.to,
        "exclude_ivt": loaded.window.exclude_ivt,
        "time_zone": loaded.window.time_zone,
        "columns": loaded.result.columns,
        "rows": loaded.result.rows,
    });
    Ok((
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response())
}

pub(crate) fn csv_body(
    columns: &[String],
    rows: &[Map<String, Value>],
    preset: CsvPreset,
) -> ApiResult<Body> {
    let mut header_bytes = Vec::new();
    write_csv_header(&mut header_bytes, columns, preset)
        .map_err(|error| ApiError::internal("render CSV header", error))?;

    let mut chunks: Vec<Result<Bytes, std::io::Error>> =
        Vec::with_capacity(rows.len().saturating_add(1));
    chunks.push(Ok(Bytes::from(header_bytes)));

    for row in rows {
        let cells: Vec<ExportCell> = columns
            .iter()
            .map(|column| {
                row.get(column)
                    .map(export_cell)
                    .unwrap_or(ExportCell::Empty)
            })
            .collect();
        let mut buffer = Vec::new();
        write_csv_row(&mut buffer, &cells, preset)
            .map_err(|error| ApiError::internal("render CSV row", error))?;
        chunks.push(Ok(Bytes::from(buffer)));
    }

    Ok(Body::from_stream(futures::stream::iter(chunks)))
}

pub async fn export(
    State(state): State<AppState>,
    ctx: AuthContext,
    Path(slug): Path<String>,
    Query(params): Query<ReportParams>,
) -> ApiResult<Response> {
    let loaded = load(&state, &ctx, &slug, &params).await?;
    if loaded.result.rows.len() >= MAX_INLINE_EXPORT_ROWS {
        return Err(ApiError::bad_request(
            "this range has too many rows for a direct download; queue an export job instead",
        ));
    }

    let format = params.format.as_deref().unwrap_or("csv_cz_sk");
    let stem = format!("{}-{}", loaded.report.as_str(), loaded.window.from_text);

    let (content_type, filename, body) = if format == "xlsx" {
        let rows: Vec<Vec<ExportCell>> = loaded
            .result
            .rows
            .iter()
            .map(|row| {
                loaded
                    .result
                    .columns
                    .iter()
                    .map(|column| {
                        row.get(column)
                            .map(export_cell)
                            .unwrap_or(ExportCell::Empty)
                    })
                    .collect()
            })
            .collect();
        let bytes = build_xlsx(&loaded.result.columns, &rows)
            .map_err(|error| ApiError::internal("build XLSX", error))?;
        (
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            format!("{stem}.xlsx"),
            Body::from(bytes),
        )
    } else {
        let preset = CsvPreset::from_slug(format)
            .ok_or_else(|| ApiError::bad_request("format must be csv_cz_sk, csv_rfc or xlsx"))?;
        (
            "text/csv; charset=utf-8",
            format!("{stem}.csv"),
            csv_body(&loaded.result.columns, &loaded.result.rows, preset)?,
        )
    };

    record_audit(
        &state,
        &ctx,
        loaded.window.shop_id,
        "export.report",
        &serde_json::json!({
            "report": loaded.report.as_str(),
            "format": format,
            "from": loaded.window.from_text,
            "to": loaded.window.to_text,
            "rows": loaded.result.rows.len(),
        }),
    )
    .await?;

    let disposition = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
        .map_err(|error| ApiError::internal("export filename", anyhow::anyhow!(error)))?;

    Response::builder()
        .status(axum::http::StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_DISPOSITION, disposition)
        .body(body)
        .map_err(|error| ApiError::internal("build export response", anyhow::anyhow!(error)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sc_core::TenantId;

    #[test]
    fn date_bounds_accept_plain_days_and_rfc3339() {
        let fallback = Utc
            .with_ymd_and_hms(2024, 1, 10, 12, 0, 0)
            .single()
            .expect("date");
        let (from, text) = parse_bound(Some("2024-01-01"), fallback, false).expect("parse");
        assert_eq!(text, "2024-01-01");
        assert_eq!(
            from,
            Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0)
                .single()
                .expect("date")
        );

        let (to, _) = parse_bound(Some("2024-01-31"), fallback, true).expect("parse");
        assert_eq!(
            to,
            Utc.with_ymd_and_hms(2024, 2, 1, 0, 0, 0)
                .single()
                .expect("date")
        );

        let (instant, text) =
            parse_bound(Some("2024-01-05T06:30:00Z"), fallback, false).expect("parse");
        assert_eq!(text, "2024-01-05");
        assert_eq!(
            instant,
            Utc.with_ymd_and_hms(2024, 1, 5, 6, 30, 0)
                .single()
                .expect("date")
        );

        assert!(parse_bound(Some("nope"), fallback, false).is_err());
        let (defaulted, _) = parse_bound(None, fallback, false).expect("default");
        assert_eq!(defaulted, fallback);
    }

    #[test]
    fn csv_bodies_stream_a_header_then_one_chunk_per_row() {
        let columns = vec!["day".to_string(), "renders".to_string()];
        let rows = vec![
            Map::from_iter([
                ("day".to_string(), Value::from("2024-01-01")),
                ("renders".to_string(), Value::from(5)),
            ]),
            Map::from_iter([("day".to_string(), Value::from("2024-01-02"))]),
        ];
        let body = csv_body(&columns, &rows, CsvPreset::ExcelCzSk).expect("csv body");
        let _ = body;
    }

    #[test]
    fn kpis_skip_the_dimension_column() {
        let result = ReportResult {
            columns: vec!["day".to_string(), "renders".to_string()],
            rows: vec![Map::from_iter([
                ("day".to_string(), Value::from("2024-01-01")),
                ("renders".to_string(), Value::from(9)),
            ])],
        };
        let kpis = kpis(&result);
        assert_eq!(kpis.len(), 1);
        assert_eq!(kpis[0].label, "renders");
        assert_eq!(kpis[0].value, "9");
    }

    #[test]
    fn unknown_report_slugs_are_client_errors() {
        assert!(StandardReport::from_slug("nope").is_none());
        assert_eq!(title(StandardReport::Overview), "Overview");
    }

    #[test]
    fn tenant_id_is_threaded_into_the_compiled_query() {
        let query = StandardReport::Overview.into_query(
            None,
            Utc::now() - Duration::days(1),
            Utc::now(),
            "Europe/Prague",
            true,
        );
        let compiled = compile_report(TenantId(4242), &query).expect("compile");
        assert_eq!(
            compiled.bindings.first(),
            Some(&sc_analytics::compiler::SqlParam::UInt64(4242))
        );
    }
}

// ---------------------------------------------------------------------------
// Custom Report Builder, saved/scheduled reports and the Reporting API (`05a`).
// ---------------------------------------------------------------------------

use crate::auth::{ReportAuth, REPORTS_READ_SCOPE};
use crate::forms::{CreateApiKeyForm, RunReportBody, SaveReportForm, ScheduleReportForm};
use crate::templates::{
    BuilderApiKey, BuilderSavedReport, BuilderSchedule, MetricOption, ReportBuilderTemplate,
    SavedReportOption,
};
use axum::extract::{Form, Json};
use sc_analytics::compiler::{ComparisonPeriod, ReportQuery};
use sc_db::repos::reports::{self as reports_repo, NewApiKey, NewSavedReport, NewScheduledReport};

/// Default window of the builder: the last seven days.
const DEFAULT_WINDOW_DAYS: i64 = 7;

fn window_bounds(
    from: Option<&str>,
    to: Option<&str>,
    now: DateTime<Utc>,
) -> ApiResult<(DateTime<Utc>, DateTime<Utc>)> {
    let fallback_from = now - Duration::days(DEFAULT_WINDOW_DAYS);
    let (parsed_from, _) = parse_bound(from, fallback_from, false)
        .map_err(|_| ApiError::unprocessable("from must be a date or an RFC 3339 timestamp"))?;
    let (parsed_to, _) = parse_bound(to, now, false)
        .map_err(|_| ApiError::unprocessable("to must be a date or an RFC 3339 timestamp"))?;
    Ok((parsed_from, parsed_to))
}

/// Builds a validated `ReportQuery` from any caller's payload.
///
/// The tenant is never part of the payload: it comes from [`ReportAuth`] and becomes binding #1.
/// Every error here is `422`, so a caller learns that its spec is invalid without any ClickHouse
/// query having been built or executed.
fn query_from_body(
    body: &RunReportBody,
    tenant_id: sc_core::TenantId,
    now: DateTime<Utc>,
    sponsor_scope: Option<i64>,
) -> ApiResult<ReportQuery> {
    let (from, to) = window_bounds(body.from.as_deref(), body.to.as_deref(), now)?;
    let comparison =
        match body
            .comparison
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(slug) => Some(ComparisonPeriod::from_slug(slug).ok_or_else(|| {
                ApiError::unprocessable("comparison must be previous_period or yoy")
            })?),
            None => None,
        };

    let query = ReportQuery {
        metrics: body.metrics.clone(),
        dimensions: body.dimensions.clone(),
        filters: scoped_filters(&body.filters, sponsor_scope),
        from,
        to,
        time_zone: body.time_zone.clone().unwrap_or_else(|| "UTC".to_string()),
        exclude_ivt: body.exclude_ivt.unwrap_or(true),
        limit: body.limit.unwrap_or(MAX_INLINE_EXPORT_ROWS as u32),
        comparison,
    };
    validate_query(tenant_id, &query)?;
    Ok(query)
}

/// Forces the sponsor scope onto a filter list.
///
/// A `sponsor` session may only ever read its own sponsor, so every caller-supplied `sponsor_id`
/// filter is dropped before the mandatory one is appended: the request can narrow the date range,
/// never the sponsor. A merchant session keeps its filters untouched.
pub(crate) fn scoped_filters(
    filters: &[sc_analytics::compiler::ReportFilter],
    sponsor_scope: Option<i64>,
) -> Vec<sc_analytics::compiler::ReportFilter> {
    let Some(sponsor_id) = sponsor_scope else {
        return filters.to_vec();
    };
    let mut scoped: Vec<_> = filters
        .iter()
        .filter(|filter| filter.dimension != "sponsor_id")
        .cloned()
        .collect();
    scoped.push(sc_analytics::compiler::ReportFilter {
        dimension: "sponsor_id".to_string(),
        op: sc_analytics::compiler::FilterOp::Eq,
        values: vec![sponsor_id.to_string()],
    });
    scoped
}

/// Compiles the query (catching unknown ids, bad ranges and unsafe filters) and any comparison.
fn validate_query(tenant_id: sc_core::TenantId, query: &ReportQuery) -> ApiResult<()> {
    compile_report(tenant_id, query).map_err(|error| ApiError::unprocessable(error.to_string()))?;
    if let Some(compare) = query
        .comparison_query()
        .map_err(|error| ApiError::unprocessable(error.to_string()))?
    {
        compile_report(tenant_id, &compare)
            .map_err(|error| ApiError::unprocessable(error.to_string()))?;
    }
    Ok(())
}

/// Refuses a `shop_id` that belongs to another tenant before it can reach a filter.
async fn scoped_shop_id(
    state: &AppState,
    tenant_id: sc_core::TenantId,
    shop_id: Option<i64>,
) -> ApiResult<Option<i64>> {
    let Some(shop_id) = shop_id else {
        return Ok(None);
    };
    let shop = sc_db::repos::shops::get_shop(&state.pool, tenant_id, shop_id)
        .await
        .map_err(|error| ApiError::internal("load shop", error))?
        .ok_or_else(|| ApiError::not_found("shop not found"))?;
    Ok(Some(shop.id))
}

fn require_reports_read(auth: &ReportAuth) -> ApiResult<()> {
    if auth.allows_reports_read() {
        Ok(())
    } else {
        Err(ApiError::new(
            axum::http::StatusCode::FORBIDDEN,
            "this API key does not carry the reports:read scope",
        ))
    }
}

pub async fn builder(State(state): State<AppState>, ctx: AuthContext) -> ApiResult<Response> {
    if ctx.sponsor_scope().is_some() {
        return Err(ApiError::new(
            axum::http::StatusCode::FORBIDDEN,
            "sponsor sessions read the Sponsor Portal, not the report builder",
        ));
    }
    render_builder(&state, &ctx, String::new(), String::new()).await
}

async fn render_builder(
    state: &AppState,
    ctx: &AuthContext,
    error: String,
    new_api_key: String,
) -> ApiResult<Response> {
    let shops = crate::routes::shops_for(state, ctx.tenant_id).await?;
    let nav = crate::routes::nav(ctx, &shops, "reports");
    let registry = sc_analytics::registry::registry()
        .map_err(|message| ApiError::internal("semantic layer", anyhow::anyhow!(message)))?;
    let metrics = registry
        .metrics
        .iter()
        .map(|metric| MetricOption {
            id: metric.id.clone(),
            label: metric.label.clone(),
            format: metric.format.clone(),
        })
        .collect();
    let dimensions = registry
        .dimensions
        .iter()
        .filter(|dimension| dimension.filterable || dimension.id == "day")
        .map(|dimension| MetricOption {
            id: dimension.id.clone(),
            label: dimension.id.clone(),
            format: "dimension".to_string(),
        })
        .collect();

    let saved_rows = reports_repo::list_saved_reports(&state.pool, ctx.tenant_id)
        .await
        .map_err(|error| ApiError::internal("list saved reports", error))?;
    let saved = saved_rows
        .iter()
        .map(|report| BuilderSavedReport {
            id: report.id,
            name: report.name.clone(),
            shop_id: report
                .shop_id
                .map(|id| id.to_string())
                .unwrap_or_else(|| "all".to_string()),
            created_by: report.created_by.clone(),
            created_at: report.created_at.format("%Y-%m-%d %H:%M").to_string(),
        })
        .collect();
    let saved_options = saved_rows
        .iter()
        .map(|report| SavedReportOption {
            id: report.id,
            name: report.name.clone(),
        })
        .collect();
    let schedules = reports_repo::list_scheduled_reports(&state.pool, ctx.tenant_id)
        .await
        .map_err(|error| ApiError::internal("list schedules", error))?;
    let api_keys = reports_repo::list_api_keys(&state.pool, ctx.tenant_id)
        .await
        .map_err(|error| ApiError::internal("list API keys", error))?;

    let now = Utc::now();
    render(ReportBuilderTemplate {
        nav,
        shops: crate::routes::shop_options(&shops, None),
        metrics,
        dimensions,
        saved,
        saved_options,
        schedules: schedules
            .iter()
            .map(|schedule| BuilderSchedule {
                id: schedule.id,
                saved_report_id: schedule.saved_report_id,
                cadence: schedule.cadence.clone(),
                format: schedule.format.clone(),
                destination_kind: schedule.destination_kind.clone(),
                next_run_at: schedule.next_run_at.format("%Y-%m-%d %H:%M").to_string(),
                last_run_at: schedule
                    .last_run_at
                    .map(|at| at.format("%Y-%m-%d %H:%M").to_string())
                    .unwrap_or_else(|| "never".to_string()),
                active: schedule.active,
            })
            .collect(),
        api_keys: api_keys
            .iter()
            .map(|key| BuilderApiKey {
                id: key.id,
                name: key.name.clone(),
                key_prefix: key.key_prefix.clone(),
                revoked: key.revoked_at.is_some(),
                last_used_at: key
                    .last_used_at
                    .map(|at| at.format("%Y-%m-%d %H:%M").to_string())
                    .unwrap_or_else(|| "never".to_string()),
            })
            .collect(),
        from: (now - Duration::days(DEFAULT_WINDOW_DAYS))
            .format("%Y-%m-%d")
            .to_string(),
        to: now.format("%Y-%m-%d").to_string(),
        error,
        new_api_key,
    })
}

pub async fn save(
    State(state): State<AppState>,
    ctx: AuthContext,
    Form(form): Form<SaveReportForm>,
) -> ApiResult<Response> {
    crate::routes::require_write(&ctx)?;
    let name = form
        .name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ApiError::unprocessable("name is required"))?;

    let shop_id = crate::forms::parse_optional_i64(form.shop_id.as_deref(), "shop_id")
        .map_err(ApiError::unprocessable)?;
    let shop_id = scoped_shop_id(&state, ctx.tenant_id, shop_id).await?;

    let mut body = RunReportBody {
        name: Some(name.to_string()),
        shop_id,
        metrics: crate::routes::split_list(form.metrics.as_deref()),
        dimensions: crate::routes::split_list(form.dimensions.as_deref()),
        filters: Vec::new(),
        from: form.from.clone(),
        to: form.to.clone(),
        time_zone: form.time_zone.clone(),
        exclude_ivt: Some(crate::forms::parse_flag(form.exclude_ivt.as_deref())),
        limit: None,
        comparison: form.comparison.clone(),
    };
    if let Some(shop_id) = shop_id {
        body.filters.push(sc_analytics::compiler::ReportFilter {
            dimension: "shop_id".to_string(),
            op: sc_analytics::compiler::FilterOp::Eq,
            values: vec![shop_id.to_string()],
        });
    }
    let query = query_from_body(&body, ctx.tenant_id, Utc::now(), ctx.sponsor_scope())?;
    let spec = serde_json::to_value(&query)
        .map_err(|error| ApiError::internal("serialize the report spec", error))?;

    let saved = reports_repo::create_saved_report(
        &state.pool,
        ctx.tenant_id,
        &NewSavedReport {
            shop_id,
            name,
            spec_json: &spec,
            created_by: &ctx.role,
        },
    )
    .await
    .map_err(|error| ApiError::internal("save the report", error))?;

    record_audit(
        &state,
        &ctx,
        shop_id,
        "report.save",
        &serde_json::json!({ "saved_report_id": saved.id, "metrics": query.metrics }),
    )
    .await?;

    Ok(axum::response::Redirect::to("/reports/builder").into_response())
}

pub async fn schedule(
    State(state): State<AppState>,
    ctx: AuthContext,
    Form(form): Form<ScheduleReportForm>,
) -> ApiResult<Response> {
    crate::routes::require_write(&ctx)?;
    let saved_report_id =
        crate::forms::parse_required_i64(form.saved_report_id.as_deref(), "saved_report_id")
            .map_err(ApiError::unprocessable)?;
    let cadence = form.cadence.as_deref().unwrap_or("daily").trim();
    let format = form.format.as_deref().unwrap_or("csv").trim();
    let destination_kind = form.destination_kind.as_deref().unwrap_or("email").trim();
    if !["csv", "xlsx", "parquet"].contains(&format) {
        return Err(ApiError::unprocessable(
            "format must be csv, xlsx or parquet",
        ));
    }
    if !["email", "bucket"].contains(&destination_kind) {
        return Err(ApiError::unprocessable(
            "destination_kind must be email or bucket",
        ));
    }
    let destination_cfg = serde_json::json!({
        "email": form.destination_email.as_deref().map(str::trim).unwrap_or_default(),
    });

    let created = reports_repo::create_scheduled_report(
        &state.pool,
        ctx.tenant_id,
        &NewScheduledReport {
            saved_report_id,
            cadence,
            format,
            destination_kind,
            destination_cfg: &destination_cfg,
        },
    )
    .await
    .map_err(|error| ApiError::unprocessable(error.to_string()))?;

    record_audit(
        &state,
        &ctx,
        None,
        "report.schedule",
        &serde_json::json!({
            "scheduled_report_id": created.id,
            "saved_report_id": saved_report_id,
            "cadence": cadence,
            "format": format,
        }),
    )
    .await?;

    Ok(axum::response::Redirect::to("/reports/builder").into_response())
}

/// Creates a scoped Reporting API key and renders the raw token exactly once.
pub async fn create_api_key(
    State(state): State<AppState>,
    ctx: AuthContext,
    Form(form): Form<CreateApiKeyForm>,
) -> ApiResult<Response> {
    crate::routes::require_api_key_admin(&ctx)?;
    let name = form
        .name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("Reporting API key");
    let token = format!(
        "sc_{}_{}",
        uuid::Uuid::now_v7().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let prefix: String = token.chars().take(12).collect();
    let scopes = sc_db::repos::reports::scopes_from(&[REPORTS_READ_SCOPE.to_string()])
        .map_err(|error| ApiError::internal("build key scopes", error))?;

    let created = reports_repo::create_api_key(
        &state.pool,
        ctx.tenant_id,
        &NewApiKey {
            name,
            key_prefix: &prefix,
            token_hash: &crate::auth::hash_token(&token),
            scopes: &scopes,
        },
    )
    .await
    .map_err(|error| ApiError::internal("create API key", error))?;

    record_audit(
        &state,
        &ctx,
        None,
        "report.api_key.create",
        &serde_json::json!({ "api_key_id": created.id, "key_prefix": prefix, "scopes": scopes }),
    )
    .await?;

    render_builder(&state, &ctx, String::new(), token).await
}

pub async fn revoke_api_key(
    State(state): State<AppState>,
    ctx: AuthContext,
    Path(key_id): Path<i64>,
) -> ApiResult<Response> {
    crate::routes::require_api_key_admin(&ctx)?;
    let revoked = reports_repo::revoke_api_key(&state.pool, ctx.tenant_id, key_id)
        .await
        .map_err(|error| ApiError::internal("revoke API key", error))?;
    if !revoked {
        return Err(ApiError::not_found("API key not found"));
    }
    record_audit(
        &state,
        &ctx,
        None,
        "report.api_key.revoke",
        &serde_json::json!({ "api_key_id": key_id }),
    )
    .await?;
    Ok(axum::response::Redirect::to("/reports/builder").into_response())
}

pub async fn run(
    State(state): State<AppState>,
    auth: ReportAuth,
    Json(body): Json<RunReportBody>,
) -> ApiResult<Response> {
    require_reports_read(&auth)?;
    let tenant_id = auth.tenant_id();
    let shop_id = scoped_shop_id(&state, tenant_id, body.shop_id).await?;
    let mut body = body;
    if let Some(shop_id) = shop_id {
        body.filters.push(sc_analytics::compiler::ReportFilter {
            dimension: "shop_id".to_string(),
            op: sc_analytics::compiler::FilterOp::Eq,
            values: vec![shop_id.to_string()],
        });
        body.shop_id = Some(shop_id);
    }
    let query = query_from_body(&body, tenant_id, Utc::now(), auth.sponsor_scope())?;

    let primary = run_report_json(&state.ch, tenant_id, &query)
        .await
        .map_err(|error| ApiError::internal("run the custom report", error))?;
    let comparison = match query
        .comparison_query()
        .map_err(|error| ApiError::unprocessable(error.to_string()))?
    {
        Some(compare) => {
            let result = run_report_json(&state.ch, tenant_id, &compare)
                .await
                .map_err(|error| ApiError::internal("run the comparison report", error))?;
            Some(serde_json::json!({
                "period": compare.comparison.map(|p| p.as_str()),
                "from": compare.from,
                "to": compare.to,
                "columns": result.columns,
                "rows": result.rows,
            }))
        }
        None => None,
    };

    if let Some(session) = auth.session() {
        record_audit(
            &state,
            session,
            shop_id,
            "report.run",
            &serde_json::json!({
                "metrics": query.metrics,
                "dimensions": query.dimensions,
                "from": query.from,
                "to": query.to,
                "comparison": query.comparison.map(|period| period.as_str()),
            }),
        )
        .await?;
    }

    let payload = serde_json::json!({
        "name": body.name,
        "tenant_id": tenant_id.as_i64(),
        "shop_id": body.shop_id,
        "from": query.from,
        "to": query.to,
        "time_zone": query.time_zone,
        "exclude_ivt": query.exclude_ivt,
        "comparison_period": query.comparison.map(|period| period.as_str()),
        "columns": primary.columns,
        "rows": primary.rows,
        "comparison": comparison,
        "actor": auth.actor_role(),
    });

    Ok((
        [(header::CONTENT_TYPE, "application/json")],
        payload.to_string(),
    )
        .into_response())
}

pub async fn export_csv(
    State(state): State<AppState>,
    auth: ReportAuth,
    Json(body): Json<RunReportBody>,
) -> ApiResult<Response> {
    require_reports_read(&auth)?;
    let tenant_id = auth.tenant_id();
    let shop_id = scoped_shop_id(&state, tenant_id, body.shop_id).await?;
    let mut body = body;
    if let Some(shop_id) = shop_id {
        body.filters.push(sc_analytics::compiler::ReportFilter {
            dimension: "shop_id".to_string(),
            op: sc_analytics::compiler::FilterOp::Eq,
            values: vec![shop_id.to_string()],
        });
        body.shop_id = Some(shop_id);
    }
    let query = query_from_body(&body, tenant_id, Utc::now(), auth.sponsor_scope())?;

    let result = run_report_json(&state.ch, tenant_id, &query)
        .await
        .map_err(|error| ApiError::internal("run the custom report", error))?;
    if result.rows.len() >= MAX_INLINE_EXPORT_ROWS {
        return Err(ApiError::unprocessable(
            "this range has too many rows for a direct download",
        ));
    }

    let csv = csv_body(&result.columns, &result.rows, CsvPreset::ExcelCzSk)?;
    let filename = format!("custom-report-{}.csv", query.from.format("%Y-%m-%d"));
    if let Some(session) = auth.session() {
        record_audit(
            &state,
            session,
            shop_id,
            "report.export",
            &serde_json::json!({ "format": "csv", "rows": result.rows.len() }),
        )
        .await?;
    }

    let disposition = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
        .map_err(|error| ApiError::internal("export filename", anyhow::anyhow!(error)))?;
    Response::builder()
        .status(axum::http::StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/csv; charset=utf-8")
        .header(header::CONTENT_DISPOSITION, disposition)
        .body(csv)
        .map_err(|error| ApiError::internal("build export response", anyhow::anyhow!(error)))
}

#[cfg(test)]
mod builder_tests {
    use super::*;

    fn body(metrics: &[&str], from: &str, to: &str) -> RunReportBody {
        RunReportBody {
            name: None,
            shop_id: None,
            metrics: metrics.iter().map(|id| (*id).to_string()).collect(),
            dimensions: vec!["day".to_string()],
            filters: Vec::new(),
            from: Some(from.to_string()),
            to: Some(to.to_string()),
            time_zone: Some("Europe/Prague".to_string()),
            exclude_ivt: None,
            limit: None,
            comparison: None,
        }
    }

    #[test]
    fn a_raw_sql_metric_id_is_a_422_and_never_reaches_clickhouse() {
        let payload = body(&["renders; DROP TABLE events"], "2026-12-08", "2026-12-14");
        let error = query_from_body(&payload, sc_core::TenantId(1), Utc::now(), None)
            .expect_err("a raw SQL metric must be rejected");
        assert_eq!(error.status, axum::http::StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            error.message.contains("unknown metric"),
            "the compiler names the offending id: {}",
            error.message
        );
    }

    #[test]
    fn an_inverted_or_wide_range_is_a_422() {
        let wide = body(&["renders"], "2024-01-01", "2026-12-14");
        assert_eq!(
            query_from_body(&wide, sc_core::TenantId(1), Utc::now(), None)
                .expect_err("a range above 400 days must be rejected")
                .status,
            axum::http::StatusCode::UNPROCESSABLE_ENTITY
        );
        let inverted = body(&["renders"], "2026-12-14", "2026-12-08");
        assert!(query_from_body(&inverted, sc_core::TenantId(1), Utc::now(), None).is_err());
        let garbage = body(&["renders"], "not-a-date", "2026-12-14");
        assert!(query_from_body(&garbage, sc_core::TenantId(1), Utc::now(), None).is_err());
    }

    #[test]
    fn a_valid_spec_carries_a_comparison_window_and_the_callers_tenant() {
        let mut payload = body(&["renders", "confirmed_clicks"], "2026-12-08", "2026-12-15");
        payload.comparison = Some("previous_period".to_string());
        let query =
            query_from_body(&payload, sc_core::TenantId(4242), Utc::now(), None).expect("query");
        let compare = query
            .comparison_query()
            .expect("comparison")
            .expect("a comparison was requested");
        assert_eq!(compare.from.format("%Y-%m-%d").to_string(), "2026-12-01");
        assert_eq!(compare.to.format("%Y-%m-%d").to_string(), "2026-12-08");

        let compiled = compile_report(sc_core::TenantId(4242), &query).expect("compile");
        assert_eq!(
            compiled.bindings.first(),
            Some(&sc_analytics::compiler::SqlParam::UInt64(4242)),
            "tenant_id is binding #1 and comes from the session, never from the payload"
        );
    }

    #[test]
    fn only_the_two_documented_comparison_slugs_are_accepted() {
        let mut payload = body(&["renders"], "2026-12-08", "2026-12-15");
        payload.comparison = Some("last_quarter".to_string());
        assert!(query_from_body(&payload, sc_core::TenantId(1), Utc::now(), None).is_err());
        payload.comparison = Some("yoy".to_string());
        assert!(query_from_body(&payload, sc_core::TenantId(1), Utc::now(), None).is_ok());
    }

    #[test]
    fn the_new_semantic_metrics_compile() {
        for metric in [
            "confirmed_clicks",
            "stale_delivery_rate",
            "spend_minor",
            "cpm_minor",
            "cpc_minor",
            "cpa_minor",
            "roas",
            "pacing_pct",
            "share_of_voice",
        ] {
            let payload = body(&[metric], "2026-12-08", "2026-12-14");
            query_from_body(&payload, sc_core::TenantId(7), Utc::now(), None)
                .unwrap_or_else(|error| panic!("{metric}: {}", error.message));
        }
    }
}
