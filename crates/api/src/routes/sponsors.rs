//! Sponsor Portal: sponsor-scoped reads, revocable share links and the read-only `/share/{token}`
//! proof report (`05b`).
//!
//! A share token is the only credential on the share routes, so their scope comes exclusively from the
//! stored link row: the sponsor, the campaign and the `date_from..date_to` range are locked and any
//! query-string override is ignored. Expired and unknown tokens answer an identical `404` so a caller
//! cannot enumerate live links.

use crate::auth::{hash_token, AuthContext};
use crate::routes::reports::{csv_body, MAX_INLINE_EXPORT_ROWS};
use crate::routes::{record_audit, require_write, shops_for};
use crate::templates::{Nav, SponsorPortalTemplate, SponsorShareLinkRow, SponsorShareTemplate};
use crate::{render, ApiError, ApiResult, AppState};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Duration, NaiveDate, TimeZone, Utc};
use sc_analytics::compiler::{FilterOp, ReportFilter, ReportQuery};
use sc_analytics::export::CsvPreset;
use sc_analytics::reports::{run_report_json, ReportResult, StandardReport};
use sc_db::repos::sponsors::{self as sponsors_repo, NewShareLink};
use serde_json::Value;

/// Default lifetime of a share link when the form omits one.
const DEFAULT_SHARE_DAYS: i64 = 30;

/// Upper bound on a share link's lifetime: a partner link is a short-lived artifact.
const MAX_SHARE_DAYS: i64 = 365;

/// Plain-language explanation of a `traffic_class` value, so a sponsor reads why traffic was filtered
/// instead of guessing from a slug.
pub fn traffic_class_explanation(slug: &str) -> &'static str {
    match slug {
        "valid" => "Counted and billed: a real visitor saw or clicked the ad.",
        "suspect" => "Counted, but flagged for review: the signals were inconclusive.",
        "givt" => "Excluded: known crawler or data-centre traffic.",
        "sivt" => "Excluded: behaviour that looks automated, such as impossible click timing.",
        "stale" => "Excluded: the impression arrived too late to be billed in this period.",
        _ => "Unclassified traffic class.",
    }
}

fn iso_date(raw: Option<&str>, field: &str, fallback: NaiveDate) -> ApiResult<NaiveDate> {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        Some(text) => NaiveDate::parse_from_str(text, "%Y-%m-%d")
            .map_err(|_| ApiError::unprocessable(format!("{field} must be a YYYY-MM-DD date"))),
        None => Ok(fallback),
    }
}

fn utc_midnight(date: NaiveDate) -> ApiResult<DateTime<Utc>> {
    let midnight = date
        .and_hms_opt(0, 0, 0)
        .ok_or_else(|| ApiError::unprocessable("invalid date"))?;
    Ok(Utc.from_utc_datetime(&midnight))
}

/// 32 cryptographically random bytes, hex encoded: the URL token. Only its SHA-256 is stored.
pub fn new_share_token() -> String {
    let mut bytes = Vec::with_capacity(sponsors_repo::SHARE_TOKEN_BYTES);
    while bytes.len() < sponsors_repo::SHARE_TOKEN_BYTES {
        bytes.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    }
    bytes.truncate(sponsors_repo::SHARE_TOKEN_BYTES);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Builds the locked report query for a share link: sponsor, optional campaign and the stored date
/// range. Nothing here comes from the request.
pub fn share_query(
    sponsor_id: i64,
    campaign_id: Option<i64>,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> ReportQuery {
    let mut query = StandardReport::DataQuality.into_query(None, from, to, "UTC", false);
    query
        .filters
        .retain(|filter| filter.dimension != "sponsor_id");
    query.filters.push(ReportFilter {
        dimension: "sponsor_id".to_string(),
        op: FilterOp::Eq,
        values: vec![sponsor_id.to_string()],
    });
    if let Some(campaign_id) = campaign_id {
        query.filters.push(ReportFilter {
            dimension: "campaign_id".to_string(),
            op: FilterOp::Eq,
            values: vec![campaign_id.to_string()],
        });
    }
    query.limit = MAX_INLINE_EXPORT_ROWS as u32;
    query
}

/// Rendered rows plus the plain-language reason for each traffic class present.
struct Annotated {
    columns: Vec<String>,
    rows: Vec<Vec<String>>,
    reasons: Vec<(String, String)>,
}

fn annotated(result: &ReportResult) -> Annotated {
    let rows = result
        .rows
        .iter()
        .map(|row| {
            result
                .columns
                .iter()
                .map(|column| row.get(column).map(crate::json_text).unwrap_or_default())
                .collect()
        })
        .collect();
    let mut reasons = Vec::new();
    if let Some(index) = result
        .columns
        .iter()
        .position(|column| column == "traffic_class")
    {
        for row in &result.rows {
            if let Some(Value::String(slug)) = row.get(&result.columns[index]) {
                if !reasons
                    .iter()
                    .any(|(known, _): &(String, String)| known == slug)
                {
                    reasons.push((slug.clone(), traffic_class_explanation(slug).to_string()));
                }
            }
        }
    }
    Annotated {
        columns: result.columns.clone(),
        rows,
        reasons,
    }
}

async fn load_share(
    state: &AppState,
    token: &str,
) -> ApiResult<(sc_db::repos::sponsors::ResolvedShareLink, ReportResult)> {
    let resolved = sponsors_repo::resolve_share_link(&state.pool, &hash_token(token))
        .await
        .map_err(|error| ApiError::internal("resolve the share link", error))?
        .ok_or_else(|| ApiError::not_found("share link not found"))?;

    let from = utc_midnight(resolved.date_from)?;
    let to = utc_midnight(resolved.date_to)? + Duration::days(1);
    let query = share_query(resolved.sponsor_id, resolved.campaign_id, from, to);
    let result = run_report_json(&state.ch, sc_core::TenantId(resolved.tenant_id), &query)
        .await
        .map_err(|error| ApiError::internal("run the share report", error))?;
    Ok((resolved, result))
}

fn nav_for_share(tenant_id: i64) -> Nav {
    Nav {
        tenant_id,
        role: "sponsor".to_string(),
        kill_switch: false,
        active: "share".to_string(),
        embed_url: String::new(),
    }
}

pub async fn share_page(
    State(state): State<AppState>,
    Path(token): Path<String>,
) -> ApiResult<Response> {
    let (resolved, result) = load_share(&state, &token).await?;
    let annotated = annotated(&result);
    render(SponsorShareTemplate {
        nav: nav_for_share(resolved.tenant_id),
        sponsor_id: resolved.sponsor_id,
        campaign_id: resolved.campaign_id.map(|id| id.to_string()),
        from: resolved.date_from.format("%Y-%m-%d").to_string(),
        to: resolved.date_to.format("%Y-%m-%d").to_string(),
        columns: annotated.columns,
        rows: annotated.rows,
        reasons: annotated.reasons,
        token: token.clone(),
    })
}

pub async fn share_export(
    State(state): State<AppState>,
    Path(token): Path<String>,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> ApiResult<Response> {
    let (resolved, result) = load_share(&state, &token).await?;
    if result.rows.len() >= MAX_INLINE_EXPORT_ROWS {
        return Err(ApiError::unprocessable(
            "this range has too many rows for a direct download",
        ));
    }
    let annotated = annotated(&result);
    let body = csv_body(&annotated.columns, &result.rows, CsvPreset::ExcelCzSk)?;

    tracing::info!(
        share_link_id = resolved.id,
        sponsor_id = resolved.sponsor_id,
        campaign_id = resolved.campaign_id,
        rows = result.rows.len(),
        ignored_query = ignored_overrides(&params),
        "share link export"
    );

    let filename = format!(
        "sponsor-{}-{}.csv",
        resolved.sponsor_id,
        resolved.date_from.format("%Y-%m-%d")
    );
    let disposition = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
        .map_err(|error| ApiError::internal("export filename", anyhow::anyhow!(error)))?;
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/csv; charset=utf-8")
        .header(header::CONTENT_DISPOSITION, disposition)
        .body(body)
        .map_err(|error| ApiError::internal("build export response", anyhow::anyhow!(error)))
}

/// Whether a share export request carried overrides. They are read and then discarded: the stored
/// link row decides the scope, never the query string.
pub fn ignored_overrides(params: &std::collections::HashMap<String, String>) -> bool {
    ["sponsor_id", "from", "to", "shop_id", "campaign_id"]
        .iter()
        .any(|key| params.contains_key(*key))
}

pub async fn create_share_link(
    State(state): State<AppState>,
    ctx: AuthContext,
    Path(sponsor_id): Path<i64>,
    axum::extract::Form(form): axum::extract::Form<crate::forms::CreateShareLinkForm>,
) -> ApiResult<Response> {
    require_write(&ctx)?;
    let sponsor = sponsors_repo::get_sponsor(&state.pool, ctx.tenant_id, sponsor_id)
        .await
        .map_err(|error| ApiError::internal("load sponsor", error))?
        .ok_or_else(|| ApiError::unprocessable("unknown sponsor for this tenant"))?;

    let now = Utc::now();
    let today = now.date_naive();
    let date_from = iso_date(form.from.as_deref(), "from", today - Duration::days(30))?;
    let date_to = iso_date(form.to.as_deref(), "to", today)?;
    if date_to < date_from {
        return Err(ApiError::unprocessable("to must not be earlier than from"));
    }

    let days = crate::forms::parse_optional_i64(form.expires_in_days.as_deref(), "expires_in_days")
        .map_err(ApiError::unprocessable)?
        .unwrap_or(DEFAULT_SHARE_DAYS);
    if !(1..=MAX_SHARE_DAYS).contains(&days) {
        return Err(ApiError::unprocessable(format!(
            "expires_in_days must be between 1 and {MAX_SHARE_DAYS}"
        )));
    }

    let campaign_id = crate::forms::parse_optional_i64(form.campaign_id.as_deref(), "campaign_id")
        .map_err(ApiError::unprocessable)?;

    let token = new_share_token();
    let created = sponsors_repo::create_share_link(
        &state.pool,
        ctx.tenant_id,
        &NewShareLink {
            shop_id: sponsor.shop_id,
            sponsor_id: sponsor.id,
            campaign_id,
            token_hash: hash_token(&token),
            date_from,
            date_to,
            expires_at: now + Duration::days(days),
            created_by: ctx.role.clone(),
        },
    )
    .await
    .map_err(|error| ApiError::unprocessable(error.to_string()))?;

    record_audit(
        &state,
        &ctx,
        Some(sponsor.shop_id),
        "sponsor.share_link.create",
        &serde_json::json!({
            "share_link_id": created,
            "sponsor_id": sponsor.id,
            "campaign_id": campaign_id,
            "from": date_from,
            "to": date_to,
            "expires_in_days": days,
        }),
    )
    .await?;

    let payload = serde_json::json!({
        "id": created,
        "sponsor_id": sponsor.id,
        "campaign_id": campaign_id,
        "from": date_from,
        "to": date_to,
        "expires_at": (now + Duration::days(days)).to_rfc3339(),
        "share_url": format!("/share/{token}"),
    });
    Ok((
        StatusCode::CREATED,
        [(header::CONTENT_TYPE, "application/json")],
        payload.to_string(),
    )
        .into_response())
}

pub async fn revoke_share_link(
    State(state): State<AppState>,
    ctx: AuthContext,
    Path(link_id): Path<i64>,
) -> ApiResult<Response> {
    require_write(&ctx)?;
    let revoked = sponsors_repo::revoke_share_link(&state.pool, ctx.tenant_id, link_id)
        .await
        .map_err(|error| ApiError::internal("revoke the share link", error))?;
    if !revoked {
        return Err(ApiError::not_found("share link not found"));
    }
    record_audit(
        &state,
        &ctx,
        None,
        "sponsor.share_link.revoke",
        &serde_json::json!({ "share_link_id": link_id }),
    )
    .await?;
    let payload = serde_json::json!({ "id": link_id, "revoked": true });
    Ok((
        [(header::CONTENT_TYPE, "application/json")],
        payload.to_string(),
    )
        .into_response())
}

/// The Sponsor Portal. A `sponsor` session sees only its own sponsor; a merchant role sees every
/// sponsor in the tenant and can mint or revoke share links.
pub async fn page(State(state): State<AppState>, ctx: AuthContext) -> ApiResult<Response> {
    let shops = shops_for(&state, ctx.tenant_id).await?;
    let nav = crate::routes::nav(&ctx, &shops, "sponsors");
    let all = sponsors_repo::list_sponsors(&state.pool, ctx.tenant_id)
        .await
        .map_err(|error| ApiError::internal("list sponsors", error))?;
    let scope = ctx.sponsor_scope();
    let visible: Vec<_> = all
        .into_iter()
        .filter(|row| scope.is_none_or(|sponsor_id| row.id == sponsor_id))
        .collect();

    let mut links = Vec::new();
    for sponsor in &visible {
        let rows = sponsors_repo::list_share_links(&state.pool, ctx.tenant_id, sponsor.id)
            .await
            .map_err(|error| ApiError::internal("list share links", error))?;
        for row in rows {
            let expired = row.expires_at <= Utc::now();
            let state_label = if row.revoked_at.is_some() {
                "revoked"
            } else if expired {
                "expired"
            } else {
                "active"
            };
            links.push(SponsorShareLinkRow {
                id: row.id,
                sponsor_name: sponsor.name.clone(),
                campaign_id: row.campaign_id.map(|id| id.to_string()),
                from: row.date_from.format("%Y-%m-%d").to_string(),
                to: row.date_to.format("%Y-%m-%d").to_string(),
                expires_at: row.expires_at.format("%Y-%m-%d %H:%M").to_string(),
                state: state_label.to_string(),
                created_by: row.created_by.clone(),
            });
        }
    }

    render(SponsorPortalTemplate {
        nav,
        sponsors: visible
            .iter()
            .map(|row| crate::templates::SponsorOption {
                id: row.id,
                label: format!("{} ({})", row.name, row.advertiser_name),
            })
            .collect(),
        links,
        read_only: !ctx.can_write(),
        today: Utc::now().format("%Y-%m-%d").to_string(),
        default_from: (Utc::now() - Duration::days(30))
            .format("%Y-%m-%d")
            .to_string(),
        error: String::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn share_tokens_are_32_random_bytes_of_hex() {
        let token = new_share_token();
        assert_eq!(token.len(), 64);
        assert!(token.chars().all(|ch| ch.is_ascii_hexdigit()));
        assert_ne!(token, new_share_token());
    }

    #[test]
    fn only_its_sha256_is_stored() {
        let token = "0123456789abcdef";
        let digest = hash_token(token);
        assert_eq!(digest.len(), 32);
        assert_ne!(digest, token.as_bytes().to_vec());
        assert_eq!(digest, sponsors_repo::hash_share_token(token));
    }

    #[test]
    fn the_share_query_is_locked_to_the_stored_scope() {
        let from = Utc
            .with_ymd_and_hms(2025, 1, 1, 0, 0, 0)
            .single()
            .expect("date");
        let to = Utc
            .with_ymd_and_hms(2025, 2, 1, 0, 0, 0)
            .single()
            .expect("date");
        let query = share_query(7, Some(11), from, to);
        assert_eq!(query.from, from);
        assert_eq!(query.to, to);
        assert!(!query.exclude_ivt, "a sponsor sees filtered traffic too");
        let sponsor = query
            .filters
            .iter()
            .find(|filter| filter.dimension == "sponsor_id")
            .expect("sponsor filter");
        assert_eq!(sponsor.values, vec!["7".to_string()]);
        let campaign = query
            .filters
            .iter()
            .find(|filter| filter.dimension == "campaign_id")
            .expect("campaign filter");
        assert_eq!(campaign.values, vec!["11".to_string()]);
        assert_eq!(
            query
                .filters
                .iter()
                .filter(|f| f.dimension == "sponsor_id")
                .count(),
            1,
            "no duplicate sponsor filter can widen the scope"
        );
    }

    #[test]
    fn a_share_query_without_a_campaign_stays_sponsor_wide() {
        let at = Utc
            .with_ymd_and_hms(2025, 3, 1, 0, 0, 0)
            .single()
            .expect("date");
        let query = share_query(7, None, at, at);
        assert!(query
            .filters
            .iter()
            .all(|filter| filter.dimension != "campaign_id"));
    }

    #[test]
    fn query_string_overrides_are_recognised_and_discarded() {
        let mut params = std::collections::HashMap::new();
        assert!(!ignored_overrides(&params));
        params.insert("sponsor_id".to_string(), "999".to_string());
        params.insert("from".to_string(), "2020-01-01".to_string());
        assert!(ignored_overrides(&params));
    }

    #[test]
    fn a_sponsor_scope_replaces_any_caller_supplied_sponsor_filter() {
        let caller = vec![ReportFilter {
            dimension: "sponsor_id".to_string(),
            op: FilterOp::Eq,
            values: vec!["999".to_string()],
        }];
        let scoped = crate::routes::reports::scoped_filters(&caller, Some(41));
        let ids: Vec<&str> = scoped
            .iter()
            .filter(|filter| filter.dimension == "sponsor_id")
            .flat_map(|filter| filter.values.iter().map(String::as_str))
            .collect();
        assert_eq!(
            ids,
            vec!["41"],
            "the caller's own sponsor_id never survives"
        );
        let merchant = crate::routes::reports::scoped_filters(&caller, None);
        assert_eq!(merchant.len(), 1);
        assert_eq!(merchant[0].values, vec!["999".to_string()]);
    }

    #[test]
    fn every_traffic_class_has_plain_language_wording() {
        for slug in ["valid", "suspect", "givt", "sivt", "stale", "mystery"] {
            assert!(!traffic_class_explanation(slug).is_empty());
        }
        assert!(traffic_class_explanation("sivt").contains("automated"));
    }
}
