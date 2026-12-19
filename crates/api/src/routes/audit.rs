//! Activity log screen and its streamed CSV export.

use crate::auth::AuthContext;
use crate::forms::ReportParams;
use crate::routes::{nav, record_audit, require_audit_read, shops_for};
use crate::templates::AuditTemplate;
use crate::{render, ApiError, ApiResult, AppState};
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use sc_analytics::export::{write_csv_header, write_csv_row, CsvPreset, ExportCell};
use sc_db::repos::audit;

pub const AUDIT_PAGE_LIMIT: i64 = 200;
const AUDIT_COLUMNS: [&str; 6] = ["When", "Actor", "Action", "Shop", "Detail", "Tenant"];

pub async fn page(State(state): State<AppState>, ctx: AuthContext) -> ApiResult<Response> {
    require_audit_read(&ctx)?;
    let shops = shops_for(&state, ctx.tenant_id).await?;
    let rows = audit::list_audit_events(&state.pool, ctx.tenant_id, AUDIT_PAGE_LIMIT)
        .await
        .map_err(|error| ApiError::internal("list audit events", error))?;

    render(AuditTemplate {
        nav: nav(&ctx, &shops, "audit"),
        columns: AUDIT_COLUMNS
            .iter()
            .map(|value| value.to_string())
            .collect(),
        rows: rows
            .iter()
            .map(|row| {
                vec![
                    row.created_at.format("%Y-%m-%d %H:%M:%S").to_string(),
                    row.actor.clone(),
                    row.action.clone(),
                    row.shop_id.map(|id| id.to_string()).unwrap_or_default(),
                    row.detail.to_string(),
                    row.tenant_id.to_string(),
                ]
            })
            .collect(),
    })
}

pub async fn export(
    State(state): State<AppState>,
    ctx: AuthContext,
    Query(params): Query<ReportParams>,
) -> ApiResult<Response> {
    require_audit_read(&ctx)?;
    let preset = CsvPreset::from_slug(params.format.as_deref().unwrap_or("csv_cz_sk"))
        .ok_or_else(|| ApiError::bad_request("format must be csv_cz_sk or csv_rfc"))?;

    let rows = audit::list_audit_events(&state.pool, ctx.tenant_id, 500)
        .await
        .map_err(|error| ApiError::internal("list audit events", error))?;

    let columns = ["created_at", "actor", "action", "shop_id", "detail"]
        .iter()
        .map(|value| value.to_string())
        .collect::<Vec<String>>();

    let mut header_bytes = Vec::new();
    write_csv_header(&mut header_bytes, &columns, preset)
        .map_err(|error| ApiError::internal("render CSV header", error))?;

    let mut chunks: Vec<Result<Bytes, std::io::Error>> =
        Vec::with_capacity(rows.len().saturating_add(1));
    chunks.push(Ok(Bytes::from(header_bytes)));

    for row in &rows {
        let cells = vec![
            ExportCell::Text(row.created_at.to_rfc3339()),
            ExportCell::Text(row.actor.clone()),
            ExportCell::Text(row.action.clone()),
            row.shop_id
                .map(ExportCell::Int)
                .unwrap_or(ExportCell::Empty),
            ExportCell::Text(row.detail.to_string()),
        ];
        let mut buffer = Vec::new();
        write_csv_row(&mut buffer, &cells, preset)
            .map_err(|error| ApiError::internal("render CSV row", error))?;
        chunks.push(Ok(Bytes::from(buffer)));
    }

    record_audit(
        &state,
        &ctx,
        None,
        "export.audit",
        &serde_json::json!({ "format": params.format.unwrap_or_else(|| "csv_cz_sk".to_string()), "rows": rows.len() }),
    )
    .await?;

    let disposition = HeaderValue::from_static("attachment; filename=\"audit-log.csv\"");
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/csv; charset=utf-8")
        .header(header::CONTENT_DISPOSITION, disposition)
        .body(Body::from_stream(futures::stream::iter(chunks)))
        .map(|response| response.into_response())
        .map_err(|error| ApiError::internal("build audit export", anyhow::anyhow!(error)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_page_is_bounded() {
        const { assert!(AUDIT_PAGE_LIMIT >= 1 && AUDIT_PAGE_LIMIT <= 500) };
    }

    #[test]
    fn only_csv_presets_are_exportable() {
        assert!(CsvPreset::from_slug("csv_cz_sk").is_some());
        assert!(CsvPreset::from_slug("xlsx").is_none());
    }
}
