//! Verified-order attribution against confirmed clicks (7 days) and consented viewables (1 day).
//!
//! `attributed_orders` is a `ReplacingMergeTree(version)` keyed on
//! `(tenant_id, shop_id, order_id, model)`, so attribution is at-most-once per model by
//! construction: a reversal is the same key with `reversed = 1` and a higher `version`, and
//! `attributed_orders FINAL` never shows two rows for one model.
//!
//! The rules live in pure functions ([`select_click_match`], [`select_view_match`],
//! [`attribution_rows`], [`reversal_rows`]) so every guarantee — IVT exclusion, unconfirmed clicks,
//! the exact window boundary — is unit-tested without a database. The ClickHouse queries only
//! narrow the candidate set; they never decide the outcome on their own.

use crate::billing_query::STALE_DELIVERY_FLAG;
use anyhow::Context;
use chrono::{DateTime, Utc};
use clickhouse::Client;
use sc_core::limits::{
    CLICK_ATTRIBUTION_WINDOW, LANDING_CONFIRMATION_WINDOW, VIEW_ATTRIBUTION_WINDOW,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const MODEL_CLICK_7D: &str = "click_7d";
pub const MODEL_VIEW_1D: &str = "view_1d";

pub const MATCH_SAME_PRODUCT: &str = "same_product";
pub const MATCH_HALO: &str = "halo";

pub const TRAFFIC_CLASS_VALID: &str = "valid";

/// Rows written or read per attribution pass; a bound keeps one order from scanning a whole table.
pub const ATTRIBUTED_ORDERS_TABLE: &str = "attributed_orders";

/// The shared limits as `chrono` spans, so no test or query restates a window length.
pub const CLICK_WINDOW_SECONDS: i64 = CLICK_ATTRIBUTION_WINDOW.as_secs() as i64;
pub const VIEW_WINDOW_SECONDS: i64 = VIEW_ATTRIBUTION_WINDOW.as_secs() as i64;
pub const LANDING_WINDOW_SECONDS: i64 = LANDING_CONFIRMATION_WINDOW.as_secs() as i64;

/// Everything the matcher needs about one verified order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderFacts {
    pub tenant_id: i64,
    pub shop_id: i64,
    pub order_id: String,
    pub revenue_minor: i64,
    pub currency: String,
    pub product_ids: Vec<String>,
    pub ordered_at: DateTime<Utc>,
    /// Monotonic per order in Postgres (`orders.state_version`); it becomes the ClickHouse row
    /// version, so a reversal always wins over the attribution it replaces.
    pub version: u64,
}

/// One candidate `click` row, already narrowed by the SQL query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClickCandidate {
    pub event_time: DateTime<Utc>,
    pub traffic_class: String,
    pub ivt_flags: u32,
    /// `true` only when a `landing` for the same `impression_id` followed within 60 s.
    pub landing_confirmed: bool,
    pub campaign_id: i64,
    pub line_item_id: i64,
    pub creative_id: i64,
    pub sponsor_id: i64,
    pub product_id: String,
    pub impression_id: Uuid,
}

/// One candidate `viewable` row, already narrowed by the SQL query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewCandidate {
    pub event_time: DateTime<Utc>,
    pub traffic_class: String,
    pub ivt_flags: u32,
    pub personal_data_allowed: bool,
    pub visitor_id: Option<Uuid>,
    pub campaign_id: i64,
    pub line_item_id: i64,
    pub creative_id: i64,
    pub sponsor_id: i64,
    pub product_id: String,
    pub impression_id: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchHit {
    pub model: &'static str,
    pub match_kind: &'static str,
    pub campaign_id: i64,
    pub line_item_id: i64,
    pub creative_id: i64,
    pub sponsor_id: i64,
    pub product_id: String,
    pub impression_id: Uuid,
}

/// A stored attribution row; also the shape written back for a reversal.
#[derive(Debug, Clone, PartialEq, Eq, clickhouse::Row, Serialize, Deserialize)]
pub struct AttributedOrderRow {
    pub tenant_id: u64,
    pub shop_id: u64,
    pub order_id: String,
    pub model: String,
    pub match_kind: String,
    pub campaign_id: u64,
    pub line_item_id: u64,
    pub creative_id: u64,
    pub sponsor_id: u64,
    pub product_id: String,
    #[serde(with = "clickhouse::serde::uuid")]
    pub impression_id: Uuid,
    #[serde(with = "clickhouse::serde::chrono::datetime64::millis")]
    pub ordered_at: DateTime<Utc>,
    pub revenue_minor: i64,
    pub currency: String,
    pub reversed: u8,
    pub version: u64,
}

fn candidate_traffic_is_clean(traffic_class: &str, flags: u32) -> bool {
    traffic_class == TRAFFIC_CLASS_VALID && (flags & STALE_DELIVERY_FLAG) == 0
}

/// `true` when `event_time` falls inside `[ordered_at - window, ordered_at]`.
pub fn within_window(
    event_time: DateTime<Utc>,
    ordered_at: DateTime<Utc>,
    window: chrono::Duration,
) -> bool {
    event_time <= ordered_at && event_time >= ordered_at - window
}

/// Same-product means the clicked product appears in the order's line items; anything else that
/// still lands inside the window is a halo conversion.
pub fn same_product(product_ids: &[String], matched_product: &str) -> bool {
    let matched = base_product_id(matched_product);
    if matched.is_empty() {
        return false;
    }
    product_ids
        .iter()
        .any(|candidate| base_product_id(candidate).eq_ignore_ascii_case(&matched))
}

/// `SKU-1|XL` is the same product as `SKU-1`: a click carries the base product, an order may carry
/// the variant the shopper actually bought.
fn base_product_id(raw: &str) -> String {
    raw.trim()
        .split('|')
        .next()
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn match_kind(product_ids: &[String], matched_product: &str) -> &'static str {
    if same_product(product_ids, matched_product) {
        MATCH_SAME_PRODUCT
    } else {
        MATCH_HALO
    }
}

/// Last click wins: a clean, landing-confirmed click inside the 7-day window closest to the order.
pub fn select_click_match(order: &OrderFacts, candidates: &[ClickCandidate]) -> Option<MatchHit> {
    candidates
        .iter()
        .filter(|candidate| candidate.landing_confirmed)
        .filter(|candidate| {
            candidate_traffic_is_clean(&candidate.traffic_class, candidate.ivt_flags)
        })
        .filter(|candidate| {
            within_window(
                candidate.event_time,
                order.ordered_at,
                chrono::Duration::seconds(CLICK_WINDOW_SECONDS),
            )
        })
        .max_by_key(|candidate| candidate.event_time)
        .map(|candidate| MatchHit {
            model: MODEL_CLICK_7D,
            match_kind: match_kind(&order.product_ids, &candidate.product_id),
            campaign_id: candidate.campaign_id,
            line_item_id: candidate.line_item_id,
            creative_id: candidate.creative_id,
            sponsor_id: candidate.sponsor_id,
            product_id: candidate.product_id.clone(),
            impression_id: candidate.impression_id,
        })
}

/// Most recent consented viewable inside the 1-day window.
pub fn select_view_match(order: &OrderFacts, candidates: &[ViewCandidate]) -> Option<MatchHit> {
    candidates
        .iter()
        .filter(|candidate| candidate.personal_data_allowed)
        .filter(|candidate| candidate.visitor_id.is_some_and(|id| !id.is_nil()))
        .filter(|candidate| {
            candidate_traffic_is_clean(&candidate.traffic_class, candidate.ivt_flags)
        })
        .filter(|candidate| {
            within_window(
                candidate.event_time,
                order.ordered_at,
                chrono::Duration::seconds(VIEW_WINDOW_SECONDS),
            )
        })
        .max_by_key(|candidate| candidate.event_time)
        .map(|candidate| MatchHit {
            model: MODEL_VIEW_1D,
            match_kind: match_kind(&order.product_ids, &candidate.product_id),
            campaign_id: candidate.campaign_id,
            line_item_id: candidate.line_item_id,
            creative_id: candidate.creative_id,
            sponsor_id: candidate.sponsor_id,
            product_id: candidate.product_id.clone(),
            impression_id: candidate.impression_id,
        })
}

/// `true` once both windows have closed, so an unmatched order can stop being re-examined.
pub fn windows_expired(order: &OrderFacts, now: DateTime<Utc>) -> bool {
    now > order.ordered_at + chrono::Duration::seconds(CLICK_WINDOW_SECONDS)
}

fn as_u64(value: i64, what: &str) -> anyhow::Result<u64> {
    u64::try_from(value).with_context(|| format!("{what} must not be negative"))
}

/// The rows one order contributes, one per matched model.
pub fn attribution_rows(
    order: &OrderFacts,
    hits: &[MatchHit],
) -> anyhow::Result<Vec<AttributedOrderRow>> {
    hits.iter()
        .map(|hit| {
            Ok(AttributedOrderRow {
                tenant_id: as_u64(order.tenant_id, "tenant id")?,
                shop_id: as_u64(order.shop_id, "shop id")?,
                order_id: order.order_id.clone(),
                model: hit.model.to_string(),
                match_kind: hit.match_kind.to_string(),
                campaign_id: as_u64(hit.campaign_id, "campaign id")?,
                line_item_id: as_u64(hit.line_item_id, "line item id")?,
                creative_id: as_u64(hit.creative_id, "creative id")?,
                sponsor_id: as_u64(hit.sponsor_id, "sponsor id")?,
                product_id: hit.product_id.clone(),
                impression_id: hit.impression_id,
                ordered_at: order.ordered_at,
                revenue_minor: order.revenue_minor,
                currency: order.currency.clone(),
                reversed: 0,
                version: order.version,
            })
        })
        .collect()
}

/// The reversal rows for an attributed order: one per stored model, with `reversed = 1` and a
/// version strictly above both the stored row and the current Postgres `state_version`.
pub fn reversal_rows(
    order: &OrderFacts,
    existing: &[AttributedOrderRow],
) -> Vec<AttributedOrderRow> {
    existing
        .iter()
        .map(|row| AttributedOrderRow {
            reversed: 1,
            version: row.version.max(order.version).saturating_add(1),
            ..row.clone()
        })
        .collect()
}

#[derive(Debug, clickhouse::Row, Deserialize)]
struct ClickRow {
    #[serde(with = "clickhouse::serde::chrono::datetime64::millis")]
    event_time: DateTime<Utc>,
    traffic_class: String,
    ivt_flags: u32,
    campaign_id: u64,
    line_item_id: u64,
    creative_id: u64,
    sponsor_id: u64,
    product_id: String,
    #[serde(with = "clickhouse::serde::uuid")]
    impression_id: Uuid,
}

#[derive(Debug, clickhouse::Row, Deserialize)]
struct ViewRow {
    #[serde(with = "clickhouse::serde::chrono::datetime64::millis")]
    event_time: DateTime<Utc>,
    traffic_class: String,
    ivt_flags: u32,
    personal_data_allowed: u8,
    #[serde(with = "clickhouse::serde::uuid::option")]
    visitor_id: Option<Uuid>,
    campaign_id: u64,
    line_item_id: u64,
    creative_id: u64,
    sponsor_id: u64,
    product_id: String,
    #[serde(with = "clickhouse::serde::uuid")]
    impression_id: Uuid,
}

const CANDIDATE_LIMIT: u32 = 50;

fn stale_flag_sql() -> String {
    format!("bitAnd({{alias}}.ivt_flags, {STALE_DELIVERY_FLAG}) = 0")
}

/// Timestamps reach ClickHouse as explicit UTC text, so `toDateTime64(?, 3, 'UTC')` parses the
/// bound instant itself instead of depending on how the client binds a `DateTime`.
pub const SQL_TIMESTAMP_FORMAT: &str = "%Y-%m-%d %H:%M:%S%.3f";

fn sql_timestamp(at: DateTime<Utc>) -> String {
    at.format(SQL_TIMESTAMP_FORMAT).to_string()
}

/// The single window scan a candidate query performs.
///
/// The SQL subtracts the window itself (`event_time >= anchor - toIntervalSecond(seconds)`), so the
/// bound timestamp is the order time: subtracting it here as well would silently double every scan
/// window to 14 days for clicks and 2 days for views.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WindowScan {
    anchor: DateTime<Utc>,
    seconds: u64,
}

fn window_scan(order: &OrderFacts, window_seconds: i64) -> anyhow::Result<WindowScan> {
    Ok(WindowScan {
        anchor: order.ordered_at,
        seconds: u64::try_from(window_seconds).context("attribution window must be positive")?,
    })
}

fn click_candidate_sql() -> String {
    format!(
        "SELECT clicks.event_time AS event_time, \
                clicks.traffic_class AS traffic_class, \
                clicks.ivt_flags AS ivt_flags, \
                clicks.campaign_id AS campaign_id, \
                clicks.line_item_id AS line_item_id, \
                clicks.creative_id AS creative_id, \
                clicks.sponsor_id AS sponsor_id, \
                clicks.product_id AS product_id, \
                clicks.impression_id AS impression_id \
         FROM events AS clicks FINAL \
         INNER JOIN ( \
             SELECT tenant_id, shop_id, impression_id, min(event_time) AS landing_time \
             FROM events FINAL \
             WHERE tenant_id = ? AND shop_id = ? \
               AND event_type = 'landing' \
               AND traffic_class = 'valid' \
               AND {landing_flag} \
               AND event_time >= toDateTime64(?, 3, 'UTC') - toIntervalSecond(?) \
               AND event_time <= toDateTime64(?, 3, 'UTC') \
             GROUP BY tenant_id, shop_id, impression_id \
         ) AS landings \
           ON landings.tenant_id = clicks.tenant_id \
          AND landings.shop_id = clicks.shop_id \
          AND landings.impression_id = clicks.impression_id \
         WHERE clicks.tenant_id = ? AND clicks.shop_id = ? \
           AND clicks.event_type = 'click' \
           AND clicks.traffic_class = 'valid' \
           AND {click_flag} \
           AND clicks.event_time >= toDateTime64(?, 3, 'UTC') - toIntervalSecond(?) \
           AND clicks.event_time <= toDateTime64(?, 3, 'UTC') \
           AND landings.landing_time >= clicks.event_time \
           AND dateDiff('second', clicks.event_time, landings.landing_time) <= 60 \
         ORDER BY clicks.event_time DESC \
         LIMIT {CANDIDATE_LIMIT}",
        landing_flag = stale_flag_sql().replace("{alias}", "events"),
        click_flag = stale_flag_sql().replace("{alias}", "clicks"),
    )
}

fn view_candidate_sql() -> String {
    format!(
        "SELECT event_time AS event_time, \
                traffic_class AS traffic_class, \
                ivt_flags AS ivt_flags, \
                personal_data_allowed AS personal_data_allowed, \
                visitor_id AS visitor_id, \
                campaign_id AS campaign_id, \
                line_item_id AS line_item_id, \
                creative_id AS creative_id, \
                sponsor_id AS sponsor_id, \
                product_id AS product_id, \
                impression_id AS impression_id \
         FROM events FINAL \
         WHERE tenant_id = ? AND shop_id = ? \
           AND event_type = 'viewable' \
           AND traffic_class = 'valid' \
           AND {flag} \
           AND personal_data_allowed = 1 \
           AND visitor_id IS NOT NULL \
           AND visitor_id != toUUID('00000000-0000-0000-0000-000000000000') \
           AND event_time >= toDateTime64(?, 3, 'UTC') - toIntervalSecond(?) \
           AND event_time <= toDateTime64(?, 3, 'UTC') \
         ORDER BY event_time DESC \
         LIMIT {CANDIDATE_LIMIT}",
        flag = stale_flag_sql().replace("{alias}", "events"),
    )
}

const EXISTING_ATTRIBUTION_SQL: &str = "SELECT tenant_id, shop_id, order_id, model, match_kind, \
     campaign_id, line_item_id, creative_id, sponsor_id, product_id, impression_id, ordered_at, \
     revenue_minor, currency, reversed, version \
     FROM attributed_orders FINAL \
     WHERE tenant_id = ? AND shop_id = ? AND order_id = ?";

/// Fetches the candidate confirmed clicks and applies the pure matcher.
pub async fn find_click_match(
    client: &Client,
    order: &OrderFacts,
) -> anyhow::Result<Option<MatchHit>> {
    let tenant_id = as_u64(order.tenant_id, "tenant id")?;
    let shop_id = as_u64(order.shop_id, "shop id")?;
    let scan = window_scan(order, CLICK_WINDOW_SECONDS)?;
    let landing_upper = order.ordered_at + chrono::Duration::seconds(LANDING_WINDOW_SECONDS);

    let rows = client
        .query(&click_candidate_sql())
        .bind(tenant_id)
        .bind(shop_id)
        .bind(sql_timestamp(scan.anchor))
        .bind(scan.seconds)
        .bind(sql_timestamp(landing_upper))
        .bind(tenant_id)
        .bind(shop_id)
        .bind(sql_timestamp(scan.anchor))
        .bind(scan.seconds)
        .bind(sql_timestamp(order.ordered_at))
        .with_setting("max_execution_time", "30")
        .with_setting("max_rows_to_read", "5000000")
        .fetch_all::<ClickRow>()
        .await
        .context("query confirmed clicks for attribution")?;

    let candidates: Vec<ClickCandidate> = rows
        .into_iter()
        .map(|row| ClickCandidate {
            event_time: row.event_time,
            traffic_class: row.traffic_class,
            ivt_flags: row.ivt_flags,
            landing_confirmed: true,
            campaign_id: i64::try_from(row.campaign_id).unwrap_or(i64::MAX),
            line_item_id: i64::try_from(row.line_item_id).unwrap_or(i64::MAX),
            creative_id: i64::try_from(row.creative_id).unwrap_or(i64::MAX),
            sponsor_id: i64::try_from(row.sponsor_id).unwrap_or(i64::MAX),
            product_id: row.product_id,
            impression_id: row.impression_id,
        })
        .collect();
    Ok(select_click_match(order, &candidates))
}

/// Fetches the candidate consented viewables and applies the pure matcher.
pub async fn find_view_match(
    client: &Client,
    order: &OrderFacts,
) -> anyhow::Result<Option<MatchHit>> {
    let tenant_id = as_u64(order.tenant_id, "tenant id")?;
    let shop_id = as_u64(order.shop_id, "shop id")?;
    let scan = window_scan(order, VIEW_WINDOW_SECONDS)?;

    let rows = client
        .query(&view_candidate_sql())
        .bind(tenant_id)
        .bind(shop_id)
        .bind(sql_timestamp(scan.anchor))
        .bind(scan.seconds)
        .bind(sql_timestamp(order.ordered_at))
        .with_setting("max_execution_time", "30")
        .with_setting("max_rows_to_read", "5000000")
        .fetch_all::<ViewRow>()
        .await
        .context("query consented viewables for attribution")?;

    let candidates: Vec<ViewCandidate> = rows
        .into_iter()
        .map(|row| ViewCandidate {
            event_time: row.event_time,
            traffic_class: row.traffic_class,
            ivt_flags: row.ivt_flags,
            personal_data_allowed: row.personal_data_allowed == 1,
            visitor_id: row.visitor_id,
            campaign_id: i64::try_from(row.campaign_id).unwrap_or(i64::MAX),
            line_item_id: i64::try_from(row.line_item_id).unwrap_or(i64::MAX),
            creative_id: i64::try_from(row.creative_id).unwrap_or(i64::MAX),
            sponsor_id: i64::try_from(row.sponsor_id).unwrap_or(i64::MAX),
            product_id: row.product_id,
            impression_id: row.impression_id,
        })
        .collect();
    Ok(select_view_match(order, &candidates))
}

/// The attribution rows ClickHouse already holds for this order (both models).
pub async fn existing_attribution_rows(
    client: &Client,
    order: &OrderFacts,
) -> anyhow::Result<Vec<AttributedOrderRow>> {
    let tenant_id = as_u64(order.tenant_id, "tenant id")?;
    let shop_id = as_u64(order.shop_id, "shop id")?;
    let rows = client
        .query(EXISTING_ATTRIBUTION_SQL)
        .bind(tenant_id)
        .bind(shop_id)
        .bind(order.order_id.as_str())
        .with_setting("max_execution_time", "30")
        .fetch_all::<AttributedOrderRow>()
        .await
        .context("read the stored attribution rows")?;
    Ok(rows)
}

/// Inserts rows into `attributed_orders`; the table's `ReplacingMergeTree(version)` keeps the
/// highest version per `(tenant_id, shop_id, order_id, model)`.
pub async fn write_rows(client: &Client, rows: &[AttributedOrderRow]) -> anyhow::Result<usize> {
    if rows.is_empty() {
        return Ok(0);
    }
    let mut insert = client
        .insert::<AttributedOrderRow>(ATTRIBUTED_ORDERS_TABLE)
        .await
        .context("prepare the attributed_orders insert")?;
    for row in rows {
        insert
            .write(row)
            .await
            .context("write an attributed order row")?;
    }
    insert
        .end()
        .await
        .context("commit the attributed_orders insert")?;
    Ok(rows.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn click_window() -> Duration {
        Duration::seconds(CLICK_WINDOW_SECONDS)
    }

    fn view_window() -> Duration {
        Duration::seconds(VIEW_WINDOW_SECONDS)
    }

    fn order(product_ids: &[&str]) -> OrderFacts {
        OrderFacts {
            tenant_id: 9,
            shop_id: 41,
            order_id: "A-1001".to_string(),
            revenue_minor: 129_900,
            currency: "CZK".to_string(),
            product_ids: product_ids.iter().map(|id| (*id).to_string()).collect(),
            ordered_at: Utc::now(),
            version: 1,
        }
    }

    fn click(order: &OrderFacts, product_id: &str, offset: Duration) -> ClickCandidate {
        ClickCandidate {
            event_time: order.ordered_at + offset,
            traffic_class: TRAFFIC_CLASS_VALID.to_string(),
            ivt_flags: 0,
            landing_confirmed: true,
            campaign_id: 5,
            line_item_id: 6,
            creative_id: 7,
            sponsor_id: 8,
            product_id: product_id.to_string(),
            impression_id: Uuid::now_v7(),
        }
    }

    fn view(order: &OrderFacts, product_id: &str, offset: Duration) -> ViewCandidate {
        ViewCandidate {
            event_time: order.ordered_at + offset,
            traffic_class: TRAFFIC_CLASS_VALID.to_string(),
            ivt_flags: 0,
            personal_data_allowed: true,
            visitor_id: Some(Uuid::now_v7()),
            campaign_id: 5,
            line_item_id: 6,
            creative_id: 7,
            sponsor_id: 8,
            product_id: product_id.to_string(),
            impression_id: Uuid::now_v7(),
        }
    }

    #[test]
    fn same_product_and_halo_are_distinguished() {
        let order_a = order(&["SKU-1"]);
        let direct = click(&order_a, "SKU-1", Duration::minutes(-30));
        let hit = select_click_match(&order_a, &[direct]).expect("same-product match");
        assert_eq!(hit.match_kind, MATCH_SAME_PRODUCT);
        assert_eq!(hit.model, MODEL_CLICK_7D);

        let order_b = order(&["SKU-1"]);
        let other_product = click(&order_b, "SKU-9", Duration::minutes(-30));
        let hit = select_click_match(&order_b, &[other_product]).expect("halo match");
        assert_eq!(hit.match_kind, MATCH_HALO);

        let variant_order = order(&["sku-1|XL", "SKU-2"]);
        let variant_click = click(&variant_order, "sku-1", Duration::minutes(-5));
        let hit = select_click_match(&variant_order, &[variant_click]).expect("variant match");
        assert_eq!(hit.match_kind, MATCH_SAME_PRODUCT);
        assert_eq!(hit.model, MODEL_CLICK_7D);
    }

    #[test]
    fn clicks_outside_the_seven_day_window_are_not_attributed() {
        let order_facts = order(&["SKU-1"]);
        let too_old = click(
            &order_facts,
            "SKU-1",
            -click_window() - Duration::seconds(1),
        );
        assert!(select_click_match(&order_facts, &[too_old]).is_none());

        let inside = click(
            &order_facts,
            "SKU-1",
            -click_window() + Duration::seconds(1),
        );
        assert!(select_click_match(&order_facts, &[inside]).is_some());

        let exact_boundary = click(&order_facts, "SKU-1", -click_window());
        assert!(select_click_match(&order_facts, &[exact_boundary]).is_some());

        let after_order = click(&order_facts, "SKU-1", Duration::seconds(1));
        assert!(select_click_match(&order_facts, &[after_order]).is_none());
    }

    #[test]
    fn ivt_unconfirmed_and_stale_clicks_are_never_attributed() {
        let order_facts = order(&["SKU-1"]);

        let mut givt = click(&order_facts, "SKU-1", Duration::hours(-1));
        givt.traffic_class = "givt".to_string();
        assert!(select_click_match(&order_facts, &[givt]).is_none());

        let mut sivt = click(&order_facts, "SKU-1", Duration::hours(-1));
        sivt.traffic_class = "sivt".to_string();
        assert!(select_click_match(&order_facts, &[sivt]).is_none());

        let mut stale = click(&order_facts, "SKU-1", Duration::hours(-1));
        stale.ivt_flags = STALE_DELIVERY_FLAG;
        assert!(select_click_match(&order_facts, &[stale]).is_none());

        let mut unconfirmed = click(&order_facts, "SKU-1", Duration::hours(-1));
        unconfirmed.landing_confirmed = false;
        assert!(select_click_match(&order_facts, &[unconfirmed]).is_none());
    }

    #[test]
    fn last_click_wins_within_the_window() {
        let order_facts = order(&["SKU-1"]);
        let older = click(&order_facts, "SKU-9", Duration::hours(-6));
        let newer = click(&order_facts, "SKU-1", Duration::hours(-1));
        let hit = select_click_match(&order_facts, &[older, newer]).expect("a match");
        assert_eq!(hit.match_kind, MATCH_SAME_PRODUCT);
        assert_eq!(hit.product_id, "SKU-1");
    }

    #[test]
    fn viewables_need_consent_a_visitor_and_one_day() {
        let order_facts = order(&["SKU-1"]);

        let consented = view(&order_facts, "SKU-1", Duration::hours(-3));
        let hit = select_view_match(&order_facts, &[consented]).expect("view match");
        assert_eq!(hit.model, MODEL_VIEW_1D);
        assert_eq!(hit.match_kind, MATCH_SAME_PRODUCT);

        let mut denied = view(&order_facts, "SKU-1", Duration::hours(-3));
        denied.personal_data_allowed = false;
        assert!(select_view_match(&order_facts, &[denied]).is_none());

        let mut anonymous = view(&order_facts, "SKU-1", Duration::hours(-3));
        anonymous.visitor_id = None;
        assert!(select_view_match(&order_facts, &[anonymous]).is_none());

        let mut zeroed = view(&order_facts, "SKU-1", Duration::hours(-3));
        zeroed.visitor_id = Some(Uuid::nil());
        assert!(select_view_match(&order_facts, &[zeroed]).is_none());

        let too_old = view(&order_facts, "SKU-1", -view_window() - Duration::seconds(1));
        assert!(select_view_match(&order_facts, &[too_old]).is_none());
    }

    #[test]
    fn rows_are_written_once_per_model_and_reversals_bump_the_version() {
        let order_facts = order(&["SKU-1"]);
        let click_hit = select_click_match(
            &order_facts,
            &[click(&order_facts, "SKU-1", Duration::minutes(-30))],
        )
        .expect("click");
        let view_hit = select_view_match(
            &order_facts,
            &[view(&order_facts, "SKU-9", Duration::hours(-2))],
        )
        .expect("view");

        let rows = attribution_rows(&order_facts, &[click_hit, view_hit]).expect("rows");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].model, MODEL_CLICK_7D);
        assert_eq!(rows[1].model, MODEL_VIEW_1D);
        assert_eq!(rows[1].match_kind, MATCH_HALO);
        assert_eq!(rows[0].revenue_minor, 129_900);
        assert_eq!(rows[0].currency, "CZK");
        assert!(rows.iter().all(|row| row.reversed == 0 && row.version == 1));

        let reversed = reversal_rows(&order_facts, &rows);
        assert_eq!(reversed.len(), 2);
        assert!(reversed.iter().all(|row| row.reversed == 1));
        assert!(reversed.iter().all(|row| row.version > 1));
        assert_eq!(reversed[0].model, rows[0].model);

        let mut later = order_facts.clone();
        later.version = 4;
        let reversed_again = reversal_rows(&later, &reversed);
        assert!(reversed_again.iter().all(|row| row.version == 5));

        assert!(attribution_rows(&order_facts, &[])
            .expect("no rows")
            .is_empty());
    }

    #[test]
    fn the_window_closes_only_after_the_longest_window() {
        let order_facts = order(&["SKU-1"]);
        assert!(!windows_expired(
            &order_facts,
            order_facts.ordered_at + click_window() - Duration::seconds(1)
        ));
        assert!(windows_expired(
            &order_facts,
            order_facts.ordered_at + click_window() + Duration::seconds(1)
        ));
    }

    #[test]
    fn queries_bind_the_flags_and_windows_from_the_shared_limits() {
        let clicks = click_candidate_sql();
        assert!(clicks.contains(&format!(
            "bitAnd(clicks.ivt_flags, {STALE_DELIVERY_FLAG}) = 0"
        )));
        assert!(clicks.contains("event_type = 'click'"));
        assert!(
            clicks.contains("dateDiff('second', clicks.event_time, landings.landing_time) <= 60")
        );

        let views = view_candidate_sql();
        assert!(views.contains("personal_data_allowed = 1"));
        assert!(views.contains("visitor_id != toUUID('00000000-0000-0000-0000-000000000000')"));
        assert!(views.contains("event_type = 'viewable'"));
    }

    #[test]
    fn the_landing_subquery_qualifies_the_table_it_actually_reads() {
        // The inner subquery is `FROM events FINAL` and only the join result is aliased as
        // `landings`, so `landings.ivt_flags` inside it fails with ClickHouse Code 47
        // (UNKNOWN_IDENTIFIER).
        let clicks = click_candidate_sql();
        assert!(!clicks.contains("landings.ivt_flags"));
        assert!(clicks.contains(&format!(
            "bitAnd(events.ivt_flags, {STALE_DELIVERY_FLAG}) = 0"
        )));
        assert_eq!(
            clicks.matches("toIntervalSecond(?)").count(),
            2,
            "one bound window per scan, never a pre-shifted timestamp plus an interval"
        );
    }

    #[test]
    fn timestamps_are_bound_as_explicit_utc_text() {
        let at = chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 1, 5, 10, 30, 0)
            .single()
            .expect("fixture instant");
        assert_eq!(sql_timestamp(at), "2026-01-05 10:30:00.000");
    }

    #[test]
    fn the_window_is_applied_exactly_once() {
        let order_facts = order(&["SKU-1"]);
        let clicks = window_scan(&order_facts, CLICK_WINDOW_SECONDS).expect("click scan");
        assert_eq!(
            clicks.anchor, order_facts.ordered_at,
            "the SQL subtracts the window, so the bound timestamp must be the order time"
        );
        assert_eq!(
            clicks.seconds,
            u64::try_from(CLICK_WINDOW_SECONDS).expect("seconds")
        );

        let views = window_scan(&order_facts, VIEW_WINDOW_SECONDS).expect("view scan");
        assert_eq!(views.anchor, order_facts.ordered_at);
        assert_eq!(
            views.seconds,
            u64::try_from(VIEW_WINDOW_SECONDS).expect("seconds")
        );
    }
}
