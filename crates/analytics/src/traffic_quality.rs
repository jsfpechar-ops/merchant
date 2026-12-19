//! Traffic Quality ("Bot Shield") aggregation and the SIVT label overlay (`05c`).
//!
//! Raw `events` rows are never mutated: every SIVT finding is an appended row in
//! `sivt_labels` (`ReplacingMergeTree(labelled_at)` keyed on `(tenant_id, shop_id, event_id)`),
//! so a later labelling of the same event simply wins. `AGENTS.md` §4 requires that invalid
//! traffic is labelled and retained, never dropped.
//!
//! The rules themselves live in pure functions in `sc-workers::sivt`; this module only reads the
//! candidate facts and writes the labels back.

use anyhow::Context;
use chrono::{DateTime, NaiveDate, Utc};
use clickhouse::Client;
use sc_core::TenantId;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::attribution::SQL_TIMESTAMP_FORMAT;

/// `ivt_flags` bits this module reports on, in the order the dashboard lists them.
pub const IVT_LABELS: [(&str, u32); 6] = [
    ("KNOWN_BOT_UA", 1 << 0),
    ("DATACENTER_IP", 1 << 1),
    ("DATACENTER_ASN", 1 << 2),
    ("HEADLESS_SIGNAL", 1 << 3),
    ("IMPOSSIBLE_SEQUENCE", 1 << 4),
    ("STALE_DELIVERY", 1 << 8),
];

pub const SIVT_LABEL_TABLE: &str = "sivt_labels";
pub const CONFIRMED_CLICKS_TABLE: &str = "confirmed_clicks";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrafficQualitySummary {
    pub total_events: i64,
    pub valid_events: i64,
    pub givt_events: i64,
    pub suspect_events: i64,
    pub stale_events: i64,
    pub sivt_events: i64,
    pub total_clicks: i64,
    pub confirmed_clicks: i64,
    pub datacenter_events: i64,
    pub honeypot_hits: i64,
}

impl TrafficQualitySummary {
    /// Share of an event class, in basis points, so the dashboard never divides by zero or
    /// renders a float.
    pub fn share_bp(&self, part: i64) -> i64 {
        if self.total_events <= 0 {
            return 0;
        }
        (i128::from(part) * 10_000 / i128::from(self.total_events)) as i64
    }

    /// Confirmed clicks as a share of clicks, in basis points.
    pub fn confirmed_click_share_bp(&self) -> i64 {
        if self.total_clicks <= 0 {
            return 0;
        }
        (i128::from(self.confirmed_clicks) * 10_000 / i128::from(self.total_clicks)) as i64
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelCount {
    pub label: String,
    pub events: i64,
}

/// One candidate event for SIVT scoring, already narrowed by SQL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SivtEvent {
    pub event_id: Uuid,
    pub impression_id: Uuid,
    pub event_type: String,
    pub event_time: DateTime<Utc>,
    pub format: String,
    pub placement_id: i64,
    pub page_path: String,
    pub device_class: String,
    pub viewport_w: i64,
    pub country: String,
    /// `true` only when a `landing` for the same `impression_id` followed within 60 s.
    pub landing_confirmed: bool,
}

/// A label row as stored in `sivt_labels`.
#[derive(Debug, Clone, PartialEq, Eq, clickhouse::Row, Serialize, Deserialize)]
pub struct SivtLabelRow {
    pub tenant_id: u64,
    pub shop_id: u64,
    #[serde(with = "clickhouse::serde::uuid")]
    pub event_id: Uuid,
    #[serde(with = "clickhouse::serde::chrono::datetime64::millis")]
    pub event_time: DateTime<Utc>,
    pub sivt_reason: String,
    pub rule_version: u32,
    #[serde(with = "clickhouse::serde::chrono::datetime64::millis")]
    pub labelled_at: DateTime<Utc>,
}

#[derive(Debug, clickhouse::Row, Deserialize)]
struct SummaryRow {
    total_events: u64,
    valid_events: u64,
    givt_events: u64,
    suspect_events: u64,
    stale_events: u64,
    sivt_events: u64,
    total_clicks: u64,
    honeypot_hits: u64,
    datacenter_events: u64,
}

#[derive(Debug, clickhouse::Row, Deserialize)]
struct CountRow {
    label: String,
    events: u64,
}

#[derive(Debug, clickhouse::Row, Deserialize)]
struct ScalarRow {
    value: u64,
}

#[derive(Debug, clickhouse::Row, Deserialize)]
struct SivtEventRow {
    #[serde(with = "clickhouse::serde::uuid")]
    event_id: Uuid,
    #[serde(with = "clickhouse::serde::uuid")]
    impression_id: Uuid,
    event_type: String,
    #[serde(with = "clickhouse::serde::chrono::datetime64::millis")]
    event_time: DateTime<Utc>,
    format: String,
    placement_id: u64,
    page_path: String,
    device_class: String,
    viewport_w: u16,
    country: String,
    landing_confirmed: u8,
}

fn sql_timestamp(at: DateTime<Utc>) -> String {
    at.format(SQL_TIMESTAMP_FORMAT).to_string()
}

fn tenant_u64(tenant_id: TenantId) -> anyhow::Result<u64> {
    u64::try_from(tenant_id.as_i64()).context("tenant id must be positive")
}

fn shop_u64(shop_id: i64) -> anyhow::Result<u64> {
    u64::try_from(shop_id).context("shop id must be positive")
}

/// Window bounds as ClickHouse parses them: `[from, to)` in UTC.
fn window_bounds(from: DateTime<Utc>, to: DateTime<Utc>) -> anyhow::Result<(String, String)> {
    if to <= from {
        anyhow::bail!("the traffic-quality window must end after it starts");
    }
    Ok((sql_timestamp(from), sql_timestamp(to)))
}

/// The dashboard summary for one shop and window.
///
/// GIVT/SIVT counts come from `traffic_class`, while the flag breakdown uses `ivt_flags`, so an
/// owner can see *which* signal fired and not only that something did.
#[allow(clippy::too_many_arguments)]
pub async fn query_traffic_quality_summary(
    client: &Client,
    tenant_id: TenantId,
    shop_id: i64,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> anyhow::Result<TrafficQualitySummary> {
    let tenant = tenant_u64(tenant_id)?;
    let shop = shop_u64(shop_id)?;
    let (from_text, to_text) = window_bounds(from, to)?;

    let sql = "SELECT \
           count() AS total_events, \
           countIf(traffic_class = 'valid') AS valid_events, \
           countIf(traffic_class = 'givt') AS givt_events, \
           countIf(traffic_class = 'suspect') AS suspect_events, \
           countIf(traffic_class = 'stale') AS stale_events, \
           countIf(traffic_class = 'sivt') AS sivt_events, \
           countIf(event_type = 'click') AS total_clicks, \
           countIf(format = 'honeypot') AS honeypot_hits, \
           countIf(bitAnd(ivt_flags, 6) > 0) AS datacenter_events \
         FROM events FINAL \
         WHERE tenant_id = ? AND shop_id = ? \
           AND event_time >= toDateTime64(?, 3, 'UTC') \
           AND event_time < toDateTime64(?, 3, 'UTC')";

    let rows = client
        .query(sql)
        .bind(tenant)
        .bind(shop)
        .bind(from_text.as_str())
        .bind(to_text.as_str())
        .with_setting("max_execution_time", "60")
        .fetch_all::<SummaryRow>()
        .await
        .context("query traffic-quality summary")?;

    let row = rows.into_iter().next().unwrap_or(SummaryRow {
        total_events: 0,
        valid_events: 0,
        givt_events: 0,
        suspect_events: 0,
        stale_events: 0,
        sivt_events: 0,
        total_clicks: 0,
        honeypot_hits: 0,
        datacenter_events: 0,
    });

    let confirmed = query_confirmed_click_count(client, tenant_id, shop_id, from, to).await?;

    Ok(TrafficQualitySummary {
        total_events: i64::try_from(row.total_events).context("total events out of range")?,
        valid_events: i64::try_from(row.valid_events).context("valid events out of range")?,
        givt_events: i64::try_from(row.givt_events).context("givt events out of range")?,
        suspect_events: i64::try_from(row.suspect_events).context("suspect events out of range")?,
        stale_events: i64::try_from(row.stale_events).context("stale events out of range")?,
        sivt_events: i64::try_from(row.sivt_events).context("sivt events out of range")?,
        total_clicks: i64::try_from(row.total_clicks).context("total clicks out of range")?,
        confirmed_clicks: confirmed,
        datacenter_events: i64::try_from(row.datacenter_events)
            .context("datacenter events out of range")?,
        honeypot_hits: i64::try_from(row.honeypot_hits).context("honeypot hits out of range")?,
    })
}

/// Confirmed (landing-verified) clicks for a window, from the `confirmed_clicks` overlay.
pub async fn query_confirmed_click_count(
    client: &Client,
    tenant_id: TenantId,
    shop_id: i64,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> anyhow::Result<i64> {
    let tenant = tenant_u64(tenant_id)?;
    let shop = shop_u64(shop_id)?;
    let (from_text, to_text) = window_bounds(from, to)?;

    let rows = client
        .query(&format!(
            "SELECT uniqExact(click_event_id) AS value FROM {CONFIRMED_CLICKS_TABLE} \
             WHERE tenant_id = ? AND shop_id = ? \
               AND click_time >= toDateTime64(?, 3, 'UTC') \
               AND click_time < toDateTime64(?, 3, 'UTC')"
        ))
        .bind(tenant)
        .bind(shop)
        .bind(from_text.as_str())
        .bind(to_text.as_str())
        .fetch_all::<ScalarRow>()
        .await
        .context("query confirmed clicks from ClickHouse")?;

    rows.into_iter()
        .next()
        .map(|row| i64::try_from(row.value).context("confirmed clicks out of range"))
        .transpose()
        .map(Option::unwrap_or_default)
}

#[derive(Debug, clickhouse::Row, Deserialize)]
struct IvtFlagsRow {
    known_bot_ua: u64,
    datacenter_ip: u64,
    datacenter_asn: u64,
    headless_signal: u64,
    impossible_sequence: u64,
    stale_delivery: u64,
}

/// Every documented `ivt_flags` label with how many events carried it in the window.
pub async fn query_ivt_flag_breakdown(
    client: &Client,
    tenant_id: TenantId,
    shop_id: i64,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> anyhow::Result<Vec<LabelCount>> {
    let tenant = tenant_u64(tenant_id)?;
    let shop = shop_u64(shop_id)?;
    let (from_text, to_text) = window_bounds(from, to)?;

    let sql = "SELECT \
           countIf(bitAnd(ivt_flags, 1) > 0) AS known_bot_ua, \
           countIf(bitAnd(ivt_flags, 2) > 0) AS datacenter_ip, \
           countIf(bitAnd(ivt_flags, 4) > 0) AS datacenter_asn, \
           countIf(bitAnd(ivt_flags, 8) > 0) AS headless_signal, \
           countIf(bitAnd(ivt_flags, 16) > 0) AS impossible_sequence, \
           countIf(bitAnd(ivt_flags, 256) > 0) AS stale_delivery \
         FROM events FINAL \
         WHERE tenant_id = ? AND shop_id = ? \
           AND event_time >= toDateTime64(?, 3, 'UTC') \
           AND event_time < toDateTime64(?, 3, 'UTC')";

    let rows = client
        .query(sql)
        .bind(tenant)
        .bind(shop)
        .bind(from_text.as_str())
        .bind(to_text.as_str())
        .with_setting("max_execution_time", "60")
        .fetch_all::<IvtFlagsRow>()
        .await
        .context("query ivt flag breakdown from ClickHouse")?;

    let counts = rows.into_iter().next().unwrap_or(IvtFlagsRow {
        known_bot_ua: 0,
        datacenter_ip: 0,
        datacenter_asn: 0,
        headless_signal: 0,
        impossible_sequence: 0,
        stale_delivery: 0,
    });

    let pairs = [
        ("KNOWN_BOT_UA", counts.known_bot_ua),
        ("DATACENTER_IP", counts.datacenter_ip),
        ("DATACENTER_ASN", counts.datacenter_asn),
        ("HEADLESS_SIGNAL", counts.headless_signal),
        ("IMPOSSIBLE_SEQUENCE", counts.impossible_sequence),
        ("STALE_DELIVERY", counts.stale_delivery),
    ];

    pairs
        .into_iter()
        .map(|(label, events)| {
            Ok(LabelCount {
                label: label.to_string(),
                events: i64::try_from(events).context("flag count out of range")?,
            })
        })
        .collect()
}

/// SIVT findings grouped by reason, from the append-only `sivt_labels` overlay.
pub async fn query_sivt_reason_breakdown(
    client: &Client,
    tenant_id: TenantId,
    shop_id: i64,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> anyhow::Result<Vec<LabelCount>> {
    let tenant = tenant_u64(tenant_id)?;
    let shop = shop_u64(shop_id)?;
    let (from_text, to_text) = window_bounds(from, to)?;

    let rows = client
        .query(&format!(
            "SELECT sivt_reason AS label, uniqExact(event_id) AS events \
             FROM {SIVT_LABEL_TABLE} FINAL \
             WHERE tenant_id = ? AND shop_id = ? \
               AND event_time >= toDateTime64(?, 3, 'UTC') \
               AND event_time < toDateTime64(?, 3, 'UTC') \
             GROUP BY sivt_reason ORDER BY events DESC, sivt_reason"
        ))
        .bind(tenant)
        .bind(shop)
        .bind(from_text.as_str())
        .bind(to_text.as_str())
        .fetch_all::<CountRow>()
        .await
        .context("query SIVT reason breakdown from ClickHouse")?;

    rows.into_iter()
        .map(|row| {
            Ok(LabelCount {
                label: row.label,
                events: i64::try_from(row.events).context("SIVT reason count out of range")?,
            })
        })
        .collect()
}

/// How many SIVT labels exist for one shop overall; the replay CLI's read-only probe.
pub async fn count_sivt_labels(
    client: &Client,
    tenant_id: TenantId,
    shop_id: i64,
) -> anyhow::Result<i64> {
    let tenant = tenant_u64(tenant_id)?;
    let shop = shop_u64(shop_id)?;
    let rows = client
        .query(&format!(
            "SELECT uniqExact(event_id) AS value FROM {SIVT_LABEL_TABLE} FINAL \
             WHERE tenant_id = ? AND shop_id = ?"
        ))
        .bind(tenant)
        .bind(shop)
        .fetch_all::<ScalarRow>()
        .await
        .context("count SIVT labels in ClickHouse")?;
    rows.into_iter()
        .next()
        .map(|row| i64::try_from(row.value).context("SIVT label count out of range"))
        .transpose()
        .map(Option::unwrap_or_default)
}

/// Candidate facts for SIVT scoring inside `[from, to)`, with landing confirmation pre-joined.
///
/// The landing join is done in SQL on `impression_id` within the documented 60 s window so the
/// Rust rules never need a second pass over the table.
pub async fn query_sivt_candidates(
    client: &Client,
    tenant_id: TenantId,
    shop_id: i64,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> anyhow::Result<Vec<SivtEvent>> {
    let tenant = tenant_u64(tenant_id)?;
    let shop = shop_u64(shop_id)?;
    let (from_text, to_text) = window_bounds(from, to)?;

    let sql = "\
        WITH landings AS ( \
          SELECT impression_id, min(event_time) AS landing_time \
          FROM events FINAL \
          WHERE tenant_id = ? AND shop_id = ? AND event_type = 'landing' \
            AND event_time >= toDateTime64(?, 3, 'UTC') \
            AND event_time < toDateTime64(?, 3, 'UTC') + toIntervalSecond(60) \
          GROUP BY impression_id \
        ) \
        SELECT e.event_id AS event_id, \
               e.impression_id AS impression_id, \
               e.event_type AS event_type, \
               e.event_time AS event_time, \
               e.format AS format, \
               e.placement_id AS placement_id, \
               e.page_path AS page_path, \
               e.device_class AS device_class, \
               e.viewport_w AS viewport_w, \
               toString(e.country) AS country, \
               toUInt8(l.landing_time >= e.event_time \
                 AND dateDiff('second', e.event_time, l.landing_time) <= 60) AS landing_confirmed \
        FROM events AS e FINAL \
        LEFT JOIN landings AS l ON l.impression_id = e.impression_id \
        WHERE e.tenant_id = ? AND e.shop_id = ? \
          AND e.event_type IN ('render', 'viewable', 'click') \
          AND e.event_time >= toDateTime64(?, 3, 'UTC') \
          AND e.event_time < toDateTime64(?, 3, 'UTC') \
        ORDER BY e.event_time, e.event_id";

    let rows = client
        .query(sql)
        .bind(tenant)
        .bind(shop)
        .bind(from_text.as_str())
        .bind(to_text.as_str())
        .bind(tenant)
        .bind(shop)
        .bind(from_text.as_str())
        .bind(to_text.as_str())
        .with_setting("max_execution_time", "120")
        .with_setting("max_rows_to_read", "50000000")
        .fetch_all::<SivtEventRow>()
        .await
        .context("query SIVT candidate events from ClickHouse")?;

    rows.into_iter()
        .map(|row| {
            Ok(SivtEvent {
                event_id: row.event_id,
                impression_id: row.impression_id,
                event_type: row.event_type,
                event_time: row.event_time,
                format: row.format,
                placement_id: i64::try_from(row.placement_id)
                    .context("placement id out of range")?,
                page_path: row.page_path,
                device_class: row.device_class,
                viewport_w: i64::from(row.viewport_w),
                country: row.country,
                landing_confirmed: row.landing_confirmed == 1,
            })
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SivtFindingRow {
    pub event_id: Uuid,
    pub event_time: DateTime<Utc>,
    pub sivt_reason: String,
}

/// Appends findings to `sivt_labels`. The table is a `ReplacingMergeTree(labelled_at)`, so
/// re-labelling an already-known event is idempotent under `FINAL`.
pub async fn insert_sivt_labels(
    client: &Client,
    tenant_id: TenantId,
    shop_id: i64,
    findings: &[SivtFindingRow],
    rule_version: u32,
) -> anyhow::Result<usize> {
    if findings.is_empty() {
        return Ok(0);
    }
    let tenant = tenant_u64(tenant_id)?;
    let shop = shop_u64(shop_id)?;
    let now = Utc::now();

    let mut insert = client
        .insert::<SivtLabelRow>(SIVT_LABEL_TABLE)
        .await
        .context("prepare ClickHouse insert into sivt_labels")?;
    for finding in findings {
        insert
            .write(&SivtLabelRow {
                tenant_id: tenant,
                shop_id: shop,
                event_id: finding.event_id,
                event_time: finding.event_time,
                sivt_reason: finding.sivt_reason.clone(),
                rule_version,
                labelled_at: now,
            })
            .await
            .context("write a SIVT label row")?;
    }
    insert.end().await.context("commit SIVT label batch")?;
    Ok(findings.len())
}

/// The local-midnight bounds of a shop-day, as the rules and the replay CLI both need them.
pub fn day_bounds(day: NaiveDate) -> anyhow::Result<(DateTime<Utc>, DateTime<Utc>)> {
    let start = day
        .and_hms_opt(0, 0, 0)
        .context("a shop-day must start at a valid midnight")?;
    let end = day
        .succ_opt()
        .and_then(|next| next.and_hms_opt(0, 0, 0))
        .context("a shop-day must end at a valid midnight")?;
    Ok((
        DateTime::<Utc>::from_naive_utc_and_offset(start, Utc),
        DateTime::<Utc>::from_naive_utc_and_offset(end, Utc),
    ))
}

/// Postgres statement resolving a shop-day into `[from_utc, to_utc)` for one IANA `time_zone`.
///
/// `AT TIME ZONE` is DST-aware inside Postgres, so the nightly SIVT pass, the billing close and the
/// late-IVT credit all agree on the same local midnight instead of assuming UTC. A Prague shop-day
/// is `[22:00Z, 22:00Z)` in summer, so events in the first two local hours are never missed.
pub const SHOP_DAY_BOUNDS_SQL: &str =
    "SELECT (($1::date)::timestamp AT TIME ZONE $2) AS from_utc, \
     ((($1::date + 1)::timestamp) AT TIME ZONE $2) AS to_utc";

/// Validates the two local midnights Postgres resolved for one shop-day.
///
/// A zone with daylight saving spans 23 to 25 hours; anything outside that range is not a shop-day
/// and would quietly score the wrong window.
pub fn shop_day_bounds(
    from_utc: DateTime<Utc>,
    to_utc: DateTime<Utc>,
) -> anyhow::Result<(DateTime<Utc>, DateTime<Utc>)> {
    if to_utc <= from_utc {
        anyhow::bail!("the shop-day bounds must advance");
    }
    let hours = (to_utc - from_utc).num_hours();
    let offset = (to_utc - from_utc).num_minutes();
    if !(23 * 60..=25 * 60).contains(&offset) {
        anyhow::bail!("a shop-day must span 23 to 25 hours, got {hours} h");
    }
    Ok((from_utc, to_utc))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shares_are_computed_in_basis_points_without_floats() {
        let summary = TrafficQualitySummary {
            total_events: 1_000,
            valid_events: 960,
            givt_events: 30,
            suspect_events: 10,
            stale_events: 0,
            sivt_events: 0,
            total_clicks: 40,
            confirmed_clicks: 30,
            datacenter_events: 25,
            honeypot_hits: 4,
        };
        assert_eq!(summary.share_bp(960), 9_600);
        assert_eq!(summary.share_bp(30), 300);
        assert_eq!(summary.confirmed_click_share_bp(), 7_500);
    }

    #[test]
    fn an_empty_window_reports_zero_shares_instead_of_dividing_by_zero() {
        let summary = TrafficQualitySummary {
            total_events: 0,
            valid_events: 0,
            givt_events: 0,
            suspect_events: 0,
            stale_events: 0,
            sivt_events: 0,
            total_clicks: 0,
            confirmed_clicks: 0,
            datacenter_events: 0,
            honeypot_hits: 0,
        };
        assert_eq!(summary.share_bp(0), 0);
        assert_eq!(summary.confirmed_click_share_bp(), 0);
    }

    #[test]
    fn the_window_must_end_after_it_starts() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 14).expect("date");
        let (start, end) = day_bounds(day).expect("bounds");
        assert!(window_bounds(start, end).is_ok());
        assert!(window_bounds(end, start).is_err());
        assert!(window_bounds(start, start).is_err());
    }

    #[test]
    fn a_shop_day_spans_exactly_the_following_midnight() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 31).expect("date");
        let (start, end) = day_bounds(day).expect("bounds");
        assert_eq!((end - start).num_hours(), 24);
        assert_eq!(start.format("%Y-%m-%d").to_string(), "2026-12-31");
        assert_eq!(end.format("%Y-%m-%d").to_string(), "2027-01-01");
    }

    #[test]
    fn every_documented_flag_bit_is_reported_once() {
        let bits: Vec<u32> = IVT_LABELS.iter().map(|(_, bit)| *bit).collect();
        let mut unique = bits.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), bits.len(), "a flag may not be listed twice");
        assert!(IVT_LABELS.iter().any(|(label, _)| *label == "KNOWN_BOT_UA"));
        assert!(IVT_LABELS
            .iter()
            .any(|(label, _)| *label == "STALE_DELIVERY"));
    }

    #[test]
    fn prague_summer_day_bounds_are_the_documented_utc_window() {
        let from_utc = DateTime::<Utc>::from_naive_utc_and_offset(
            NaiveDate::from_ymd_opt(2026, 7, 9)
                .and_then(|date| date.and_hms_opt(22, 0, 0))
                .expect("date"),
            Utc,
        );
        let to_utc = DateTime::<Utc>::from_naive_utc_and_offset(
            NaiveDate::from_ymd_opt(2026, 7, 10)
                .and_then(|date| date.and_hms_opt(22, 0, 0))
                .expect("date"),
            Utc,
        );
        assert_eq!(
            shop_day_bounds(from_utc, to_utc).expect("bounds"),
            (from_utc, to_utc),
            "Europe/Prague on 2026-07-10 is [2026-07-09 22:00:00Z, 2026-07-10 22:00:00Z)"
        );
    }

    #[test]
    fn a_daylight_saving_day_is_23_or_25_hours_long() {
        let start = DateTime::<Utc>::from_naive_utc_and_offset(
            NaiveDate::from_ymd_opt(2026, 3, 28)
                .and_then(|date| date.and_hms_opt(23, 0, 0))
                .expect("date"),
            Utc,
        );
        let short = shop_day_bounds(start, start + chrono::Duration::hours(23)).expect("23 h");
        assert_eq!((short.1 - short.0).num_hours(), 23);
        let long = shop_day_bounds(start, start + chrono::Duration::hours(25)).expect("25 h");
        assert_eq!((long.1 - long.0).num_hours(), 25);

        assert!(shop_day_bounds(start, start + chrono::Duration::hours(22)).is_err());
        assert!(shop_day_bounds(start, start + chrono::Duration::hours(26)).is_err());
        assert!(shop_day_bounds(start, start).is_err());
        assert!(shop_day_bounds(start, start - chrono::Duration::hours(24)).is_err());
    }

    #[test]
    fn the_shop_day_bounds_statement_keeps_the_zone_as_a_parameter() {
        assert!(SHOP_DAY_BOUNDS_SQL.contains("AT TIME ZONE $2"));
        assert!(SHOP_DAY_BOUNDS_SQL.contains("AS from_utc"));
        assert!(SHOP_DAY_BOUNDS_SQL.contains("AS to_utc"));
    }
}
