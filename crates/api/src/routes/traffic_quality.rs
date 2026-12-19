//! Traffic Quality ("Bot Shield") dashboard and per-shop allow-list management (`05c`).
//!
//! Two guarantees live here. A `sponsor` session never reads the shop-wide traffic-quality view
//! (`403`), because the breakdown is merchant-only competitive information. And an address the
//! owner submits is hashed with `TOKEN_ENCRYPTION_KEY`-keyed HMAC-SHA256 before it is stored, so
//! no raw address ever reaches Postgres, ClickHouse or a log line (`AGENTS.md` §4).

use crate::auth::AuthContext;
use crate::forms::parse_required_i64;
use crate::routes::{nav, record_audit, require_shop, shop_options, shops_for};
use crate::templates::{AllowlistRow, LabelRow, TrafficQualityTemplate};
use crate::{render, ApiError, ApiResult, AppState};
use axum::extract::{Form, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use chrono::{DateTime, Duration, Utc};
use sc_analytics::traffic_quality::{
    count_sivt_labels, query_ivt_flag_breakdown, query_sivt_reason_breakdown,
    query_traffic_quality_summary, LabelCount, TrafficQualitySummary,
};
use sc_db::repos::traffic_quality as tq_repo;
use serde::Deserialize;
use serde_json::json;

/// Default dashboard window: the seven days an owner checks first.
pub const DEFAULT_WINDOW_DAYS: i64 = 7;

/// Longest window the dashboard accepts, bounded by the 60-day raw `events` TTL.
pub const MAX_WINDOW_DAYS: i64 = 60;

#[derive(Debug, Clone, Deserialize)]
pub struct WindowParams {
    #[serde(default)]
    pub shop_id: Option<i64>,
    #[serde(default)]
    pub days: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AllowlistForm {
    #[serde(default)]
    pub shop_id: Option<String>,
    #[serde(default)]
    pub entry_kind: Option<String>,
    #[serde(default)]
    pub entry: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
}

/// The Traffic Quality view is merchant-only: a `sponsor` session must not see a shop's whole
/// traffic composition.
pub fn require_traffic_quality_read(ctx: &AuthContext) -> ApiResult<()> {
    if crate::auth::MERCHANT_READ_ROLES.contains(&ctx.role.as_str()) {
        Ok(())
    } else {
        Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "this role cannot read the traffic-quality report",
        ))
    }
}

/// Allow-list writes are `owner`/`admin` only (`05c` RBAC matrix); an `editor` deliberately
/// cannot widen traffic filters, because that changes what sponsors are billed for.
pub fn require_allowlist_admin(ctx: &AuthContext) -> ApiResult<()> {
    if matches!(ctx.role.as_str(), "owner" | "admin") {
        Ok(())
    } else {
        Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "only owner and admin may change the traffic-quality allow-list",
        ))
    }
}

fn unprocessable(message: &str) -> ApiError {
    ApiError::unprocessable(message)
}

fn window_days(raw: Option<i64>) -> ApiResult<i64> {
    match raw {
        None => Ok(DEFAULT_WINDOW_DAYS),
        Some(days) if (1..=MAX_WINDOW_DAYS).contains(&days) => Ok(days),
        Some(_) => Err(unprocessable("days must be between 1 and 60")),
    }
}

fn window_bounds(days: i64) -> (DateTime<Utc>, DateTime<Utc>) {
    let to = Utc::now();
    (to - Duration::days(days), to)
}

fn share_display(summary: &TrafficQualitySummary, part: i64) -> String {
    let bp = summary.share_bp(part);
    format!("{}.{:02}%", bp / 100, bp % 100)
}

fn share_bp_display(bp: i64) -> String {
    format!("{}.{:02}%", bp / 100, bp % 100)
}

fn breakdown_rows(counts: &[LabelCount], labels: &[(&str, &str)]) -> Vec<LabelRow> {
    labels
        .iter()
        .map(|(slug, title)| {
            let events = counts
                .iter()
                .find(|count| count.label.eq_ignore_ascii_case(slug))
                .map(|count| count.events)
                .unwrap_or_default();
            LabelRow {
                label: (*title).to_string(),
                events: events.to_string(),
            }
        })
        .collect()
}

const IVT_TITLES: [(&str, &str); 6] = [
    ("KNOWN_BOT_UA", "Known bot user agent"),
    ("DATACENTER_IP", "Data-centre address"),
    ("DATACENTER_ASN", "Data-centre network"),
    ("HEADLESS_SIGNAL", "Headless browser signal"),
    ("IMPOSSIBLE_SEQUENCE", "Impossible event sequence"),
    ("STALE_DELIVERY", "Stale delivery"),
];

const SIVT_TITLES: [(&str, &str); 5] = [
    ("honeypot", "Honeypot interaction"),
    ("fast_click", "Sub-300 ms click"),
    ("repeat_impression", "Duplicate impression click"),
    ("cluster", "Attribute cluster"),
    ("ctr_outlier", "Robust CTR outlier"),
];

pub async fn page(
    State(state): State<AppState>,
    ctx: AuthContext,
    Query(params): Query<WindowParams>,
) -> ApiResult<Response> {
    require_traffic_quality_read(&ctx)?;
    let shops = shops_for(&state, ctx.tenant_id).await?;
    let shop_id = match params.shop_id {
        Some(shop_id) => {
            require_shop(&shops, shop_id)?;
            shop_id
        }
        None => shops
            .first()
            .map(|shop| shop.id)
            .ok_or_else(|| ApiError::not_found("no shop yet"))?,
    };
    let days = window_days(params.days)?;
    let (from, to) = window_bounds(days);

    let summary = query_traffic_quality_summary(&state.ch, ctx.tenant_id, shop_id, from, to)
        .await
        .map_err(|error| ApiError::internal("query traffic-quality summary", error))?;
    let ivt_breakdown = query_ivt_flag_breakdown(&state.ch, ctx.tenant_id, shop_id, from, to)
        .await
        .map_err(|error| ApiError::internal("query the IVT breakdown", error))?;
    let sivt_breakdown = query_sivt_reason_breakdown(&state.ch, ctx.tenant_id, shop_id, from, to)
        .await
        .map_err(|error| ApiError::internal("query the SIVT breakdown", error))?;
    let labelled_events = count_sivt_labels(&state.ch, ctx.tenant_id, shop_id)
        .await
        .map_err(|error| ApiError::internal("count SIVT labels", error))?;

    let entries = tq_repo::list_allowlist_entries(&state.pool, ctx.tenant_id, shop_id)
        .await
        .map_err(|error| ApiError::internal("list allow-list entries", error))?;

    let yesterday = Utc::now()
        .date_naive()
        .pred_opt()
        .ok_or_else(|| ApiError::internal("clock", "date underflow"))?;
    let sivt_complete =
        tq_repo::is_sivt_complete_for_day(&state.pool, ctx.tenant_id, shop_id, yesterday)
            .await
            .map_err(|error| ApiError::internal("read the SIVT run", error))?;

    render(TrafficQualityTemplate {
        nav: nav(&ctx, &shops, "traffic-quality"),
        shop_options: shop_options(&shops, Some(shop_id)),
        days: days.to_string(),
        total_events: summary.total_events.to_string(),
        valid_events: summary.valid_events.to_string(),
        givt_events: summary.givt_events.to_string(),
        sivt_events: summary.sivt_events.to_string(),
        suspect_events: summary.suspect_events.to_string(),
        stale_events: summary.stale_events.to_string(),
        total_clicks: summary.total_clicks.to_string(),
        confirmed_clicks: summary.confirmed_clicks.to_string(),
        confirmed_share: share_bp_display(summary.confirmed_click_share_bp()),
        datacenter_share: share_display(&summary, summary.datacenter_events),
        honeypot_hits: summary.honeypot_hits.to_string(),
        stale_share: share_display(&summary, summary.stale_events),
        labelled_events: labelled_events.to_string(),
        sivt_complete,
        ivt_breakdown: breakdown_rows(&ivt_breakdown, &IVT_TITLES),
        sivt_breakdown: breakdown_rows(&sivt_breakdown, &SIVT_TITLES),
        allowlist: entries
            .iter()
            .map(|entry| AllowlistRow {
                id: entry.id.to_string(),
                entry_kind: entry.entry_kind.clone(),
                entry_hash: entry.entry_hash.clone(),
                label: entry.label.clone(),
                created_by: entry.created_by.clone(),
            })
            .collect(),
        error: String::new(),
    })
}

/// Resolves the submitted allow-list payload into `(shop_id, entry_kind, stored, label)`.
///
/// The address is hashed here, before any database call: the plaintext exists only for the
/// duration of this function.
pub fn resolve_allowlist_entry(
    key: &[u8; 32],
    form: &AllowlistForm,
) -> ApiResult<(i64, String, String, String)> {
    let shop_id = parse_required_i64(form.shop_id.as_deref(), "shop_id")
        .map_err(|error| unprocessable(&error))?;
    let entry_kind = form
        .entry_kind
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_string();
    if !tq_repo::ENTRY_KINDS.contains(&entry_kind.as_str()) {
        return Err(unprocessable(
            "entry_kind must be ip_hash, asn or ua_substring",
        ));
    }
    let entry = form.entry.as_deref().unwrap_or_default().trim().to_string();
    if entry.is_empty() {
        return Err(unprocessable("entry is required"));
    }

    let stored = if entry_kind == tq_repo::ENTRY_KIND_IP_HASH {
        tq_repo::hash_ip_entry(key, &entry).map_err(|error| unprocessable(&error.to_string()))?
    } else {
        tq_repo::canonical_entry(&entry_kind, &entry)
            .map_err(|error| unprocessable(&error.to_string()))?
    };
    let label = form.label.as_deref().unwrap_or_default().trim().to_string();
    Ok((shop_id, entry_kind, stored, label))
}

pub async fn create_allowlist_entry(
    State(state): State<AppState>,
    ctx: AuthContext,
    Form(form): Form<AllowlistForm>,
) -> ApiResult<Response> {
    require_allowlist_admin(&ctx)?;
    let shops = shops_for(&state, ctx.tenant_id).await?;

    let key = sc_db::crypto::encryption_key_from_env()
        .map_err(|error| ApiError::internal("read the allow-list hashing key", error))?;
    let (shop_id, entry_kind, stored, label) = resolve_allowlist_entry(&key, &form)?;
    require_shop(&shops, shop_id)?;

    let entry_id = tq_repo::insert_allowlist_entry(
        &state.pool,
        ctx.tenant_id,
        shop_id,
        &entry_kind,
        &stored,
        &label,
        &ctx.role,
    )
    .await
    .map_err(|error| ApiError::internal("insert the allow-list entry", error))?;

    record_audit(
        &state,
        &ctx,
        Some(shop_id),
        "traffic_quality.allowlist_added",
        &json!({ "entry_id": entry_id, "entry_kind": entry_kind, "label": label }),
    )
    .await?;

    Ok(Redirect::to(&format!("/traffic-quality?shop_id={shop_id}")).into_response())
}

pub async fn delete_allowlist_entry(
    State(state): State<AppState>,
    ctx: AuthContext,
    Path(entry_id): Path<i64>,
) -> ApiResult<Response> {
    require_allowlist_admin(&ctx)?;
    let shops = shops_for(&state, ctx.tenant_id).await?;
    let shop_id = shops
        .first()
        .map(|shop| shop.id)
        .ok_or_else(|| ApiError::not_found("no shop yet"))?;

    let removed = tq_repo::delete_allowlist_entry(&state.pool, ctx.tenant_id, shop_id, entry_id)
        .await
        .map_err(|error| ApiError::internal("delete the allow-list entry", error))?;
    if !removed {
        return Err(ApiError::not_found("allow-list entry not found"));
    }

    record_audit(
        &state,
        &ctx,
        Some(shop_id),
        "traffic_quality.allowlist_removed",
        &json!({ "entry_id": entry_id }),
    )
    .await?;

    Ok(Redirect::to(&format!("/traffic-quality?shop_id={shop_id}")).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sc_core::TenantId;

    const KEY: [u8; 32] = [3u8; 32];

    fn form(kind: &str, entry: &str) -> AllowlistForm {
        AllowlistForm {
            shop_id: Some("7".to_string()),
            entry_kind: Some(kind.to_string()),
            entry: Some(entry.to_string()),
            label: Some("office".to_string()),
        }
    }

    #[test]
    fn a_submitted_address_becomes_a_64_character_digest_and_never_the_plaintext() {
        let (shop_id, kind, stored, label) =
            resolve_allowlist_entry(&KEY, &form("ip_hash", "203.0.113.42")).expect("entry");
        assert_eq!(shop_id, 7);
        assert_eq!(kind, "ip_hash");
        assert_eq!(label, "office");
        assert_eq!(stored.len(), 64);
        assert!(!stored.contains("203.0.113.42"));
        assert!(stored.chars().all(|ch| ch.is_ascii_hexdigit()));
    }

    #[test]
    fn an_asn_is_canonicalised_and_a_user_agent_is_kept_verbatim() {
        let (_, kind, stored, _) =
            resolve_allowlist_entry(&KEY, &form("asn", "24940")).expect("asn");
        assert_eq!(kind, "asn");
        assert_eq!(stored, "AS24940");

        let (_, _, stored, _) =
            resolve_allowlist_entry(&KEY, &form("ua_substring", "HeadlessChrome")).expect("ua");
        assert_eq!(stored, "HeadlessChrome");
    }

    #[test]
    fn bad_input_is_rejected_before_any_database_call() {
        assert_eq!(
            resolve_allowlist_entry(&KEY, &form("cidr", "10.0.0.0/8"))
                .expect_err("unknown kind")
                .status,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert!(resolve_allowlist_entry(&KEY, &form("", "")).is_err());

        let mut missing_shop = form("ip_hash", "203.0.113.42");
        missing_shop.shop_id = None;
        assert!(resolve_allowlist_entry(&KEY, &missing_shop).is_err());

        assert!(resolve_allowlist_entry(&KEY, &form("ip_hash", "   ")).is_err());
        assert!(resolve_allowlist_entry(&KEY, &form("asn", "not-a-number")).is_err());
    }

    #[test]
    fn a_sponsor_never_reads_the_traffic_quality_report() {
        let sponsor = AuthContext::new(0, TenantId(1), "sponsor", Some(1));
        assert_eq!(
            require_traffic_quality_read(&sponsor)
                .expect_err("sponsor denied")
                .status,
            StatusCode::FORBIDDEN
        );
    }

    #[test]
    fn every_merchant_role_reads_but_only_owner_and_admin_write_the_allow_list() {
        for role in ["owner", "admin", "editor", "viewer", "agency"] {
            let context = AuthContext::new(1, TenantId(1), role, None);
            assert!(
                require_traffic_quality_read(&context).is_ok(),
                "{role} reads"
            );
        }
        for role in ["owner", "admin"] {
            let context = AuthContext::new(1, TenantId(1), role, None);
            assert!(require_allowlist_admin(&context).is_ok(), "{role} writes");
        }
        for role in ["editor", "viewer", "agency", "sponsor"] {
            let context = AuthContext::new(1, TenantId(1), role, None);
            assert_eq!(
                require_allowlist_admin(&context)
                    .expect_err("denied")
                    .status,
                StatusCode::FORBIDDEN,
                "{role} must not change the allow-list"
            );
        }
    }

    #[test]
    fn the_window_defaults_to_a_week_and_is_bounded_by_raw_event_retention() {
        assert_eq!(window_days(None).expect("default"), DEFAULT_WINDOW_DAYS);
        assert_eq!(window_days(Some(60)).expect("max"), 60);
        assert_eq!(
            window_days(Some(0)).expect_err("zero").status,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            window_days(Some(61)).expect_err("too long").status,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }

    #[test]
    fn shares_render_as_percentages_without_floats() {
        let summary = TrafficQualitySummary {
            total_events: 1_000,
            valid_events: 900,
            givt_events: 40,
            suspect_events: 10,
            stale_events: 50,
            sivt_events: 0,
            total_clicks: 40,
            confirmed_clicks: 30,
            datacenter_events: 41,
            honeypot_hits: 2,
        };
        assert_eq!(share_display(&summary, 900), "90.00%");
        assert_eq!(share_display(&summary, 41), "4.10%");
        assert_eq!(
            share_bp_display(summary.confirmed_click_share_bp()),
            "75.00%"
        );
    }

    #[test]
    fn breakdown_rows_keep_documented_order_and_zero_fill_missing_counts() {
        let counts = vec![LabelCount {
            label: "fast_click".to_string(),
            events: 12,
        }];
        let rows = breakdown_rows(&counts, &SIVT_TITLES);
        assert_eq!(rows.len(), SIVT_TITLES.len());
        assert_eq!(rows[1].label, "Sub-300 ms click");
        assert_eq!(rows[1].events, "12");
        assert_eq!(rows[0].events, "0");
    }
}
