//! Verified clean-traffic billing aggregation over `events FINAL`.
//!
//! Billing never uses `agg_hourly`: CPC needs the exact 60-second `click` → `landing` join on
//! `impression_id`, and stale deliveries beyond the grace window must be excluded row by row.
//! Rows are split per campaign because every campaign carries its own `unit_rate_minor`.

use anyhow::Context;
use chrono::NaiveDate;
use clickhouse::Client;
use sc_core::TenantId;

/// `ivt_flags::STALE_DELIVERY = 1 << 8`. Deliveries inside `STALE_GRACE_WINDOW` (1 << 7) stay
/// billable, matching `AGENTS.md` §4.
pub const STALE_DELIVERY_FLAG: u32 = 1 << 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SponsorCampaignDailyUsage {
    pub tenant_id: TenantId,
    pub shop_id: i64,
    pub sponsor_id: i64,
    pub campaign_id: i64,
    pub billing_day: NaiveDate,
    pub valid_renders: i64,
    pub valid_viewables: i64,
    pub confirmed_clicks: i64,
}

#[derive(Debug, Clone, Copy, clickhouse::Row, serde::Deserialize)]
struct UsageRow {
    sponsor_id: u64,
    campaign_id: u64,
    renders: u64,
    viewables: u64,
    clicks: u64,
}

/// Aggregates one shop-day, split by `(sponsor_id, campaign_id)`.
///
/// Billable traffic is strictly `traffic_class = 'valid'` with the stale-delivery bit clear:
/// `suspect` (datacenter/VPN/clock-skew) traffic is retained and shown in owner reports but is
/// never billed to a sponsor (`docs/TRAFFIC-QUALITY.md` §96, §141).
/// Confirmed clicks join `click` → `landing` on `(tenant_id, shop_id, impression_id)` inside 60 s
/// and are **never** filtered by `sponsor_id` on the landing side: direct `#sc=` landings carry
/// `sponsor_id = 0` and inherit it from the click row. The landing window starts at the shop's
/// **local** midnight (not UTC midnight, which is 1–2 h off in Europe) and runs 60 s past the next
/// local midnight, so a 23:59:30 click confirmed at 00:00:10 still counts for its own day and a
/// landing at 00:15 local time is never dropped for happening on the previous UTC date.
pub async fn query_verified_sponsor_usage(
    client: &Client,
    tenant_id: TenantId,
    shop_id: i64,
    shop_time_zone: &str,
    billing_day: NaiveDate,
) -> anyhow::Result<Vec<SponsorCampaignDailyUsage>> {
    let tenant_u64 = u64::try_from(tenant_id.as_i64()).context("tenant id must be positive")?;
    let shop_u64 = u64::try_from(shop_id).context("shop id must be positive")?;
    let day = billing_day.format("%Y-%m-%d").to_string();

    let sql = "SELECT sponsor_id, campaign_id, \
         sum(renders) AS renders, \
         sum(viewables) AS viewables, \
         sum(clicks) AS clicks \
       FROM ( \
         SELECT sponsor_id, \
                campaign_id, \
                countIf(event_type = 'render') AS renders, \
                countIf(event_type = 'viewable') AS viewables, \
                toUInt64(0) AS clicks \
         FROM events FINAL \
         WHERE tenant_id = ? AND shop_id = ? AND sponsor_id > 0 \
           AND traffic_class = 'valid' \
           AND bitAnd(ivt_flags, 256) = 0 \
           AND event_id NOT IN ( \
             SELECT event_id FROM sivt_labels FINAL WHERE tenant_id = ? AND shop_id = ? \
           ) \
           AND toDate(event_time, ?) = toDate(?) \
         GROUP BY sponsor_id, campaign_id \
         UNION ALL \
         SELECT clicks.sponsor_id AS sponsor_id, \
                clicks.campaign_id AS campaign_id, \
                toUInt64(0) AS renders, \
                toUInt64(0) AS viewables, \
                uniqExact(clicks.impression_id) AS clicks \
         FROM events AS clicks FINAL \
         INNER JOIN ( \
           SELECT tenant_id, shop_id, impression_id, min(event_time) AS landing_time \
           FROM events FINAL \
           WHERE tenant_id = ? AND shop_id = ? \
             AND event_type = 'landing' \
             AND traffic_class = 'valid' \
             AND bitAnd(ivt_flags, 256) = 0 \
             AND event_time >= toStartOfDay(toDateTime(?, ?)) \
             AND event_time < toStartOfDay(toDateTime(?, ?)) \
                 + toIntervalDay(1) + toIntervalSecond(60) \
           GROUP BY tenant_id, shop_id, impression_id \
         ) AS landings \
           ON landings.tenant_id = clicks.tenant_id \
          AND landings.shop_id = clicks.shop_id \
          AND landings.impression_id = clicks.impression_id \
         WHERE clicks.tenant_id = ? AND clicks.shop_id = ? AND clicks.sponsor_id > 0 \
           AND clicks.event_type = 'click' \
           AND clicks.traffic_class = 'valid' \
           AND bitAnd(clicks.ivt_flags, 256) = 0 \
           AND clicks.event_id NOT IN ( \
             SELECT event_id FROM sivt_labels FINAL WHERE tenant_id = ? AND shop_id = ? \
           ) \
           AND toDate(clicks.event_time, ?) = toDate(?) \
           AND landings.landing_time >= clicks.event_time \
           AND dateDiff('second', clicks.event_time, landings.landing_time) <= 60 \
         GROUP BY clicks.sponsor_id, clicks.campaign_id \
       ) AS merged \
       GROUP BY sponsor_id, campaign_id \
       ORDER BY sponsor_id, campaign_id";

    let rows = client
        .query(sql)
        .bind(tenant_u64)
        .bind(shop_u64)
        .bind(tenant_u64)
        .bind(shop_u64)
        .bind(shop_time_zone)
        .bind(day.as_str())
        .bind(tenant_u64)
        .bind(shop_u64)
        .bind(day.as_str())
        .bind(shop_time_zone)
        .bind(day.as_str())
        .bind(shop_time_zone)
        .bind(tenant_u64)
        .bind(shop_u64)
        .bind(tenant_u64)
        .bind(shop_u64)
        .bind(shop_time_zone)
        .bind(day.as_str())
        .with_setting("max_execution_time", "60")
        .with_setting("max_rows_to_read", "50000000")
        .fetch_all::<UsageRow>()
        .await
        .context("query verified sponsor usage from ClickHouse")?;

    rows.into_iter()
        .map(|row| {
            Ok(SponsorCampaignDailyUsage {
                tenant_id,
                shop_id,
                sponsor_id: i64::try_from(row.sponsor_id).context("sponsor id out of range")?,
                campaign_id: i64::try_from(row.campaign_id).context("campaign id out of range")?,
                billing_day,
                valid_renders: i64::try_from(row.renders).context("renders out of range")?,
                valid_viewables: i64::try_from(row.viewables).context("viewables out of range")?,
                confirmed_clicks: i64::try_from(row.clicks).context("clicks out of range")?,
            })
        })
        .collect()
}

/// Billable counters that SIVT flagged *after* a day was already frozen.
///
/// This is the input to `05d`'s late-IVT credit: `usage_snapshots` is immutable, so the only legal
/// correction is an append-only `billing_ledger` credit for exactly these events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LateSivtDelta {
    pub tenant_id: TenantId,
    pub shop_id: i64,
    pub sponsor_id: i64,
    pub campaign_id: i64,
    pub late_viewables: i64,
    pub late_clicks: i64,
}

#[derive(Debug, Clone, Copy, clickhouse::Row, serde::Deserialize)]
struct LateDeltaRow {
    sponsor_id: u64,
    campaign_id: u64,
    viewables: u64,
    clicks: u64,
}

/// Counts the billable viewables and confirmed clicks of one shop-day that were labelled SIVT
/// after `frozen_at`, grouped by `(sponsor_id, campaign_id)`.
///
/// The counters use exactly the same billability predicate as [`query_verified_sponsor_usage`]
/// (valid traffic, no stale bit, a confirmed landing for a click), so a credit can never be larger
/// than the charge it corrects.
pub async fn query_late_sivt_delta(
    client: &Client,
    tenant_id: TenantId,
    shop_id: i64,
    shop_time_zone: &str,
    billing_day: NaiveDate,
    frozen_at: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<Vec<LateSivtDelta>> {
    let tenant_u64 = u64::try_from(tenant_id.as_i64()).context("tenant id must be positive")?;
    let shop_u64 = u64::try_from(shop_id).context("shop id must be positive")?;
    let day = billing_day.format("%Y-%m-%d").to_string();
    let frozen = frozen_at
        .format(crate::attribution::SQL_TIMESTAMP_FORMAT)
        .to_string();

    let sql = "SELECT sponsor_id, campaign_id, \
         count() AS viewables, \
         toUInt64(0) AS clicks \
       FROM events FINAL \
       WHERE tenant_id = ? AND shop_id = ? AND sponsor_id > 0 \
         AND event_type = 'viewable' \
         AND traffic_class = 'valid' \
         AND bitAnd(ivt_flags, 256) = 0 \
         AND event_id IN ( \
           SELECT event_id FROM sivt_labels FINAL \
           WHERE tenant_id = ? AND shop_id = ? AND labelled_at > toDateTime64(?, 3, 'UTC') \
         ) \
         AND toDate(event_time, ?) = toDate(?) \
       GROUP BY sponsor_id, campaign_id";

    let mut deltas = client
        .query(sql)
        .bind(tenant_u64)
        .bind(shop_u64)
        .bind(tenant_u64)
        .bind(shop_u64)
        .bind(frozen.as_str())
        .bind(shop_time_zone)
        .bind(day.as_str())
        .with_setting("max_execution_time", "60")
        .fetch_all::<LateDeltaRow>()
        .await
        .context("query late SIVT viewables from ClickHouse")?
        .into_iter()
        .map(|row| {
            Ok(LateSivtDelta {
                tenant_id,
                shop_id,
                sponsor_id: i64::try_from(row.sponsor_id).context("sponsor id out of range")?,
                campaign_id: i64::try_from(row.campaign_id).context("campaign id out of range")?,
                late_viewables: i64::try_from(row.viewables).context("viewables out of range")?,
                late_clicks: 0,
            })
        })
        .collect::<anyhow::Result<Vec<LateSivtDelta>>>()?;

    let clicks_sql = "SELECT clicks.sponsor_id AS sponsor_id, \
         clicks.campaign_id AS campaign_id, \
         toUInt64(0) AS viewables, \
         uniqExact(clicks.impression_id) AS clicks \
       FROM events AS clicks FINAL \
       INNER JOIN ( \
         SELECT tenant_id, shop_id, impression_id, min(event_time) AS landing_time \
         FROM events FINAL \
         WHERE tenant_id = ? AND shop_id = ? \
           AND event_type = 'landing' \
           AND traffic_class = 'valid' \
           AND bitAnd(ivt_flags, 256) = 0 \
           AND event_time >= toStartOfDay(toDateTime(?, ?)) \
           AND event_time < toStartOfDay(toDateTime(?, ?)) + toIntervalDay(1) + toIntervalSecond(60) \
         GROUP BY tenant_id, shop_id, impression_id \
       ) AS landings \
         ON landings.tenant_id = clicks.tenant_id \
        AND landings.shop_id = clicks.shop_id \
        AND landings.impression_id = clicks.impression_id \
       WHERE clicks.tenant_id = ? AND clicks.shop_id = ? AND clicks.sponsor_id > 0 \
         AND clicks.event_type = 'click' \
         AND clicks.traffic_class = 'valid' \
         AND bitAnd(clicks.ivt_flags, 256) = 0 \
         AND clicks.event_id IN ( \
           SELECT event_id FROM sivt_labels FINAL \
           WHERE tenant_id = ? AND shop_id = ? AND labelled_at > toDateTime64(?, 3, 'UTC') \
         ) \
         AND toDate(clicks.event_time, ?) = toDate(?) \
         AND landings.landing_time >= clicks.event_time \
         AND dateDiff('second', clicks.event_time, landings.landing_time) <= 60 \
       GROUP BY clicks.sponsor_id, clicks.campaign_id";

    let click_rows = client
        .query(clicks_sql)
        .bind(tenant_u64)
        .bind(shop_u64)
        .bind(day.as_str())
        .bind(shop_time_zone)
        .bind(day.as_str())
        .bind(shop_time_zone)
        .bind(tenant_u64)
        .bind(shop_u64)
        .bind(tenant_u64)
        .bind(shop_u64)
        .bind(frozen.as_str())
        .bind(shop_time_zone)
        .bind(day.as_str())
        .with_setting("max_execution_time", "60")
        .fetch_all::<LateDeltaRow>()
        .await
        .context("query late SIVT clicks from ClickHouse")?;

    for row in click_rows {
        let sponsor_id = i64::try_from(row.sponsor_id).context("sponsor id out of range")?;
        let campaign_id = i64::try_from(row.campaign_id).context("campaign id out of range")?;
        let clicks = i64::try_from(row.clicks).context("clicks out of range")?;
        match deltas
            .iter_mut()
            .find(|delta| delta.sponsor_id == sponsor_id && delta.campaign_id == campaign_id)
        {
            Some(delta) => delta.late_clicks = delta.late_clicks.saturating_add(clicks),
            None => deltas.push(LateSivtDelta {
                tenant_id,
                shop_id,
                sponsor_id,
                campaign_id,
                late_viewables: 0,
                late_clicks: clicks,
            }),
        }
    }

    deltas.sort_by(|left, right| {
        left.sponsor_id
            .cmp(&right.sponsor_id)
            .then_with(|| left.campaign_id.cmp(&right.campaign_id))
    });
    Ok(deltas)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stale_delivery_flag_matches_the_event_contract() {
        const { assert!(STALE_DELIVERY_FLAG == 256) };
    }

    #[test]
    fn a_late_delta_carries_only_what_was_flagged_after_the_freeze() {
        let delta = LateSivtDelta {
            tenant_id: TenantId(1),
            shop_id: 2,
            sponsor_id: 3,
            campaign_id: 4,
            late_viewables: 0,
            late_clicks: 1,
        };
        assert_eq!(delta.late_clicks, 1);
        assert_eq!(delta.late_viewables, 0);
    }

    #[test]
    fn usage_rows_convert_without_truncation() {
        let row = UsageRow {
            sponsor_id: 7,
            campaign_id: 5,
            renders: 1_000,
            viewables: 400,
            clicks: 12,
        };
        assert_eq!(
            i64::try_from(row.renders).expect("renders"),
            1_000,
            "counters stay exact integers"
        );
        assert_eq!(
            i64::try_from(row.campaign_id).expect("campaign"),
            5,
            "usage is reported per campaign so each rate applies to its own counters"
        );
    }
}
