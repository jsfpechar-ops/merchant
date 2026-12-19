//! Layer-4 SIVT (sophisticated invalid traffic) detection and the 30-day rule replay CLI (`05c`).
//!
//! Every rule is a pure function over facts the ClickHouse query already narrowed, so each
//! guarantee — the 300 ms click window, the duplicate-impression ordering, the robust `median + 3.5
//! * MAD` threshold, the 5-minute cluster — is unit-tested without a database.
//!
//! Findings are appended to the `sivt_labels` overlay; a raw `events` row is never updated or
//! deleted (`AGENTS.md` §4). One event carries at most one reason, chosen by [`SivtReason`]
//! precedence, because `sivt_labels` is keyed on `(tenant_id, shop_id, event_id)`.

use anyhow::Context;
use chrono::{DateTime, NaiveDate, Utc};
use clickhouse::Client;
use sc_analytics::traffic_quality::{
    count_sivt_labels, day_bounds, insert_sivt_labels, query_ivt_flag_breakdown,
    query_sivt_candidates, query_sivt_reason_breakdown, query_traffic_quality_summary, SivtEvent,
    SivtFindingRow, TrafficQualitySummary,
};
use sc_core::TenantId;
use sc_db::repos::traffic_quality as tq_repo;
use sqlx::PgPool;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;
use tokio::sync::watch;
use uuid::Uuid;

/// Version stamped on every label row so a later rule change is distinguishable from a re-run.
pub const RULE_VERSION: u32 = 1;

/// A click this soon after the render is faster than a human hand can react.
pub const FAST_CLICK_MS: i64 = 300;

/// `count() > 1` clicks on one impression; every click after the first is flagged.
pub const REPEAT_IMPRESSION_MIN_CLICKS: usize = 2;

/// A placement needs a real sample before its CTR is compared with its peers.
pub const CTR_OUTLIER_MIN_VIEWABLES: i64 = 100;

/// `3.5 * MAD`, expressed in tenths so the threshold stays integer arithmetic.
pub const CTR_OUTLIER_MAD_TENTHS: i64 = 35;

/// Fewer distinct peers than this and `median ± MAD` describes nothing.
pub const CTR_OUTLIER_MIN_PEERS: usize = 3;

pub const CLUSTER_MIN_CLICKS: usize = 50;
pub const CLUSTER_WINDOW_SECS: i64 = 300;
pub const CLUSTER_WINDOW: Duration = Duration::from_secs(CLUSTER_WINDOW_SECS as u64);

pub const HONEYPOT_FORMAT: &str = "honeypot";

/// Length of one streaming micro-batch; rules that need a longer history run nightly.
pub const STREAM_WINDOW: Duration = Duration::from_secs(300);

pub const REPLAY_DEFAULT_DAYS: i64 = 30;
pub const REPLAY_MAX_DAYS: i64 = 60;
pub const REPLAY_MIN_DAYS: i64 = 1;

/// The nightly pass starts this long after the shop's local midnight, leaving the 6-hour billing
/// close waiting on [`sc_db::repos::traffic_quality::is_sivt_complete_for_day`].
pub const NIGHTLY_DELAY: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SivtReason {
    /// Checked first: a honeypot is an unambiguous signal, whatever else co-occurs.
    Honeypot,
    FastClick,
    RepeatImpression,
    Cluster,
    CtrOutlier,
}

impl SivtReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Honeypot => "honeypot",
            Self::FastClick => "fast_click",
            Self::RepeatImpression => "repeat_impression",
            Self::Cluster => "cluster",
            Self::CtrOutlier => "ctr_outlier",
        }
    }

    /// Every reason a stored label may carry, in precedence order.
    pub fn all() -> [Self; 5] {
        [
            Self::Honeypot,
            Self::FastClick,
            Self::RepeatImpression,
            Self::Cluster,
            Self::CtrOutlier,
        ]
    }
}

impl std::fmt::Display for SivtReason {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub event_id: Uuid,
    pub event_time: DateTime<Utc>,
    pub reason: SivtReason,
}

/// Honeypot render/viewable/click events. A honeypot is invisible to a real shopper, so any
/// interaction with it is automated by definition.
pub fn honeypot_findings(events: &[SivtEvent]) -> Vec<Finding> {
    events
        .iter()
        .filter(|event| event.format == HONEYPOT_FORMAT)
        .map(|event| Finding {
            event_id: event.event_id,
            event_time: event.event_time,
            reason: SivtReason::Honeypot,
        })
        .collect()
}

/// Clicks arriving less than [`FAST_CLICK_MS`] after the impression's first render/viewable.
pub fn fast_click_findings(events: &[SivtEvent]) -> Vec<Finding> {
    let mut first_render: BTreeMap<Uuid, DateTime<Utc>> = BTreeMap::new();
    for event in events {
        if event.event_type != "render" && event.event_type != "viewable" {
            continue;
        }
        first_render
            .entry(event.impression_id)
            .and_modify(|existing| {
                if event.event_time < *existing {
                    *existing = event.event_time;
                }
            })
            .or_insert(event.event_time);
    }

    events
        .iter()
        .filter(|event| event.event_type == "click")
        .filter(|event| {
            first_render
                .get(&event.impression_id)
                .is_some_and(|rendered| elapsed_millis(*rendered, event.event_time) < FAST_CLICK_MS)
        })
        .map(|event| Finding {
            event_id: event.event_id,
            event_time: event.event_time,
            reason: SivtReason::FastClick,
        })
        .collect()
}

fn elapsed_millis(start: DateTime<Utc>, end: DateTime<Utc>) -> i64 {
    (end - start).num_milliseconds()
}

/// Every click after the first one on the same `impression_id`: one impression may be clicked once.
pub fn repeat_impression_findings(events: &[SivtEvent]) -> Vec<Finding> {
    let mut clicks: BTreeMap<Uuid, Vec<(DateTime<Utc>, Uuid)>> = BTreeMap::new();
    for event in events.iter().filter(|event| event.event_type == "click") {
        clicks
            .entry(event.impression_id)
            .or_default()
            .push((event.event_time, event.event_id));
    }

    let mut findings = Vec::new();
    for mut ordered in clicks.into_values() {
        if ordered.len() < REPEAT_IMPRESSION_MIN_CLICKS {
            continue;
        }
        ordered.sort_unstable();
        for (event_time, event_id) in ordered.into_iter().skip(1) {
            findings.push(Finding {
                event_id,
                event_time,
                reason: SivtReason::RepeatImpression,
            });
        }
    }
    findings
}

/// Median of an already sorted slice, in integers: an even count averages the two middle values.
pub fn median(sorted: &[i64]) -> Option<i64> {
    match sorted.len() {
        0 => None,
        len if len % 2 == 1 => Some(sorted[len / 2]),
        len => {
            let left = sorted[len / 2 - 1];
            let right = sorted[len / 2];
            Some(left + (right - left) / 2)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlacementCounters {
    pub placement_id: i64,
    pub viewables: i64,
    pub clicks: i64,
}

impl PlacementCounters {
    /// Click-through rate in basis points, or `None` when no one looked at the placement.
    pub fn ctr_bp(&self) -> Option<i64> {
        if self.viewables <= 0 {
            return None;
        }
        Some((i128::from(self.clicks) * 10_000 / i128::from(self.viewables)) as i64)
    }
}

/// Viewable and click counts per placement for the scored window.
pub fn placement_counters(events: &[SivtEvent]) -> Vec<PlacementCounters> {
    let mut counters: BTreeMap<i64, PlacementCounters> = BTreeMap::new();
    for event in events {
        let entry = counters
            .entry(event.placement_id)
            .or_insert(PlacementCounters {
                placement_id: event.placement_id,
                viewables: 0,
                clicks: 0,
            });
        match event.event_type.as_str() {
            "viewable" => entry.viewables += 1,
            "click" => entry.clicks += 1,
            _ => {}
        }
    }
    counters.into_values().collect()
}

/// The robust upper bound `median + 3.5 * MAD`, in basis points.
///
/// Returns `None` when fewer than [`CTR_OUTLIER_MIN_PEERS`] placements carry
/// [`CTR_OUTLIER_MIN_VIEWABLES`] viewables: a "distribution" of one or two points is noise.
pub fn ctr_outlier_threshold_bp(counters: &[PlacementCounters]) -> Option<i64> {
    let mut peers: Vec<i64> = counters
        .iter()
        .filter(|counter| counter.viewables >= CTR_OUTLIER_MIN_VIEWABLES)
        .filter_map(PlacementCounters::ctr_bp)
        .collect();
    if peers.len() < CTR_OUTLIER_MIN_PEERS {
        return None;
    }
    peers.sort_unstable();
    let centre = median(&peers)?;
    let mut deviations: Vec<i64> = peers.iter().map(|value| (value - centre).abs()).collect();
    deviations.sort_unstable();
    let mad = median(&deviations)?;
    Some(centre + (CTR_OUTLIER_MAD_TENTHS * mad) / 10)
}

/// Clicks of any placement-day whose CTR exceeds the robust threshold.
pub fn ctr_outlier_findings(events: &[SivtEvent]) -> Vec<Finding> {
    let threshold = match ctr_outlier_threshold_bp(&placement_counters(events)) {
        Some(threshold) => threshold,
        None => return Vec::new(),
    };
    let outliers: BTreeSet<i64> = placement_counters(events)
        .into_iter()
        .filter(|counter| counter.viewables >= CTR_OUTLIER_MIN_VIEWABLES)
        .filter(|counter| counter.ctr_bp().is_some_and(|ctr| ctr > threshold))
        .map(|counter| counter.placement_id)
        .collect();

    events
        .iter()
        .filter(|event| event.event_type == "click" && outliers.contains(&event.placement_id))
        .map(|event| Finding {
            event_id: event.event_id,
            event_time: event.event_time,
            reason: SivtReason::CtrOutlier,
        })
        .collect()
}

/// The attribute tuple a bot farm cannot help repeating.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ClusterKey {
    pub country: String,
    pub device_class: String,
    pub viewport_w: i64,
    pub page_path: String,
    pub bucket: i64,
}

impl ClusterKey {
    /// Buckets `event_time` into fixed [`CLUSTER_WINDOW_SECS`] windows so the grouping is
    /// deterministic across passes; uniqueness is per shop, which the query already guarantees.
    pub fn new(event: &SivtEvent) -> Self {
        Self {
            country: event.country.clone(),
            device_class: event.device_class.clone(),
            viewport_w: event.viewport_w,
            page_path: event.page_path.clone(),
            bucket: event.event_time.timestamp().div_euclid(CLUSTER_WINDOW_SECS),
        }
    }
}

/// Clicks of one attribute tuple inside one window, plus whether any of them landed.
#[derive(Debug, Default)]
struct ClusterBucket {
    clicks: Vec<(DateTime<Utc>, Uuid)>,
    any_landing: bool,
}

/// [`CLUSTER_MIN_CLICKS`] clicks inside one [`CLUSTER_WINDOW_SECS`] window sharing the same
/// country, device class, viewport width and page path, with **zero** confirmed landings.
pub fn cluster_findings(events: &[SivtEvent]) -> Vec<Finding> {
    let mut clusters: BTreeMap<ClusterKey, ClusterBucket> = BTreeMap::new();
    for event in events.iter().filter(|event| event.event_type == "click") {
        let entry = clusters.entry(ClusterKey::new(event)).or_default();
        entry.clicks.push((event.event_time, event.event_id));
        if event.landing_confirmed {
            entry.any_landing = true;
        }
    }

    let mut findings = Vec::new();
    for (_, bucket) in clusters {
        if bucket.any_landing || bucket.clicks.len() < CLUSTER_MIN_CLICKS {
            continue;
        }
        let mut clicks = bucket.clicks;
        clicks.sort_unstable();
        for (event_time, event_id) in clicks {
            findings.push(Finding {
                event_id,
                event_time,
                reason: SivtReason::Cluster,
            });
        }
    }
    findings
}

/// Applies every streaming rule (honeypot, fast click, duplicate impression) and keeps the
/// highest-precedence reason per event.
pub fn streaming_findings(events: &[SivtEvent]) -> Vec<Finding> {
    merge_findings([
        honeypot_findings(events),
        fast_click_findings(events),
        repeat_impression_findings(events),
    ])
}

/// Applies every rule including the two nightly ones (robust CTR outlier, attribute cluster).
pub fn nightly_findings(events: &[SivtEvent]) -> Vec<Finding> {
    merge_findings([
        honeypot_findings(events),
        fast_click_findings(events),
        repeat_impression_findings(events),
        ctr_outlier_findings(events),
        cluster_findings(events),
    ])
}

/// Collapses duplicate findings on one `event_id` to its highest-precedence reason, ordered by
/// event time then id so a re-run writes an identical batch.
pub fn merge_findings<I>(groups: I) -> Vec<Finding>
where
    I: IntoIterator<Item = Vec<Finding>>,
{
    let mut by_event: BTreeMap<Uuid, Finding> = BTreeMap::new();
    for finding in groups.into_iter().flatten() {
        by_event
            .entry(finding.event_id)
            .and_modify(|existing| {
                if finding.reason < existing.reason {
                    *existing = finding.clone();
                }
            })
            .or_insert(finding);
    }
    let mut merged: Vec<Finding> = by_event.into_values().collect();
    merged.sort_by(|left, right| {
        left.event_time
            .cmp(&right.event_time)
            .then_with(|| left.event_id.cmp(&right.event_id))
    });
    merged
}

/// A finding recognised by ClickHouse's own query, ready to append to `sivt_labels`.
pub fn label_rows(findings: &[Finding]) -> Vec<SivtFindingRow> {
    findings
        .iter()
        .map(|finding| SivtFindingRow {
            event_id: finding.event_id,
            event_time: finding.event_time,
            sivt_reason: finding.reason.as_str().to_string(),
        })
        .collect()
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SivtTick {
    pub shops_scored: usize,
    pub events_scored: i64,
    pub events_flagged: i64,
}

/// Scores one shop-day and records completion so `05d`'s billing close can gate on it.
///
/// The window is the UTC calendar day: this entry point stays backwards-compatible for callers that
/// only have a date. The nightly pass uses [`score_shop_day_in_zone`] so a shop's own time zone
/// decides where its day starts.
pub async fn score_shop_day(
    pool: &PgPool,
    client: &Client,
    tenant_id: TenantId,
    shop_id: i64,
    billing_day: NaiveDate,
) -> anyhow::Result<(i64, i64)> {
    let (from, to) = day_bounds(billing_day)?;
    score_shop_day_between(pool, client, tenant_id, shop_id, billing_day, from, to).await
}

/// Scores one shop-day inside the shop's own local midnight window.
///
/// Postgres resolves both midnights (`AT TIME ZONE`, DST included), so the first two local hours of a
/// `Europe/Prague` day are scored by the night that owns them instead of falling into the previous
/// UTC day.
pub async fn score_shop_day_in_zone(
    pool: &PgPool,
    client: &Client,
    tenant_id: TenantId,
    shop_id: i64,
    time_zone: &str,
    billing_day: NaiveDate,
) -> anyhow::Result<(i64, i64)> {
    let (from, to) = shop_day_bounds_for(pool, time_zone, billing_day).await?;
    score_shop_day_between(pool, client, tenant_id, shop_id, billing_day, from, to).await
}

/// The `[from_utc, to_utc)` bounds of one shop-day in the shop's IANA `time_zone`.
async fn shop_day_bounds_for(
    pool: &PgPool,
    time_zone: &str,
    billing_day: NaiveDate,
) -> anyhow::Result<(DateTime<Utc>, DateTime<Utc>)> {
    let row =
        sqlx::query_as::<_, ShopDayBounds>(sc_analytics::traffic_quality::SHOP_DAY_BOUNDS_SQL)
            .bind(billing_day)
            .bind(time_zone)
            .fetch_one(pool)
            .await
            .with_context(|| format!("resolve the local bounds of {billing_day} in {time_zone}"))?;
    sc_analytics::traffic_quality::shop_day_bounds(row.from_utc, row.to_utc)
}

async fn score_shop_day_between(
    pool: &PgPool,
    client: &Client,
    tenant_id: TenantId,
    shop_id: i64,
    billing_day: NaiveDate,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> anyhow::Result<(i64, i64)> {
    let events = query_sivt_candidates(client, tenant_id, shop_id, from, to).await?;
    let findings = nightly_findings(&events);
    insert_sivt_labels(
        client,
        tenant_id,
        shop_id,
        &label_rows(&findings),
        RULE_VERSION,
    )
    .await?;

    let events_scored = i64::try_from(events.len()).context("scored event count out of range")?;
    let events_flagged = i64::try_from(findings.len()).context("flagged count out of range")?;
    tq_repo::record_sivt_run_complete(
        pool,
        tenant_id,
        shop_id,
        billing_day,
        events_scored,
        events_flagged,
    )
    .await?;
    Ok((events_scored, events_flagged))
}

/// Scores the most recent [`STREAM_WINDOW`] for one shop without touching `sivt_runs`: the
/// streaming pass is a fast first line of defence, not the nightly completion record.
pub async fn stream_shop(
    client: &Client,
    tenant_id: TenantId,
    shop_id: i64,
    now_utc: DateTime<Utc>,
) -> anyhow::Result<(i64, i64)> {
    let from = now_utc - chrono::Duration::from_std(STREAM_WINDOW).unwrap_or_default();
    let events = query_sivt_candidates(client, tenant_id, shop_id, from, now_utc).await?;
    let findings = streaming_findings(&events);
    insert_sivt_labels(
        client,
        tenant_id,
        shop_id,
        &label_rows(&findings),
        RULE_VERSION,
    )
    .await?;
    Ok((
        i64::try_from(events.len()).context("streamed event count out of range")?,
        i64::try_from(findings.len()).context("streamed flagged count out of range")?,
    ))
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ShopScoringDay {
    pub billing_day: NaiveDate,
    pub due: bool,
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct ShopDayBounds {
    from_utc: DateTime<Utc>,
    to_utc: DateTime<Utc>,
}

/// How many completed local shop-days one nightly pass re-checks.
///
/// A worker that was down for a night, or a pass that found ClickHouse lagging, must catch up on its
/// own: the window is re-read every pass and already-completed days are skipped through `sivt_runs`.
pub const CATCH_UP_DAYS: i64 = 7;

/// The completed shop-days the nightly pass would score, newest first, with whether each is due.
///
/// Every value is evaluated in Postgres so the shop's IANA `time_zone` (DST included) decides local
/// midnight; [`NIGHTLY_DELAY`] then delays each day past it.
pub async fn scoring_days_due(
    pool: &PgPool,
    shop_id: i64,
    time_zone: &str,
    now_utc: DateTime<Utc>,
    delay: Duration,
) -> anyhow::Result<Vec<ShopScoringDay>> {
    let delay = format!("{} seconds", delay.as_secs());
    sqlx::query_as::<_, ShopScoringDay>(
        "SELECT ((( $1::timestamptz AT TIME ZONE $2)::date) - g)::date AS billing_day, \
         $1::timestamptz >= ((((( $1::timestamptz AT TIME ZONE $2)::date) - g)::timestamp \
                              + $3::interval) AT TIME ZONE $2) AS due \
         FROM generate_series(1, $4::int) AS g \
         ORDER BY billing_day DESC",
    )
    .bind(now_utc)
    .bind(time_zone)
    .bind(&delay)
    .bind(CATCH_UP_DAYS as i32)
    .fetch_all(pool)
    .await
    .with_context(|| format!("compute the SIVT scoring days for shop {shop_id}"))
}

/// The shop-days a nightly pass must score, ascending by billing day.
///
/// Ascending order is the invariant the billing close shares: a later day is never scored or closed
/// before an earlier one, so a late finding always lands on the day it belongs to.
pub fn due_scoring_days(days: Vec<ShopScoringDay>) -> Vec<ShopScoringDay> {
    let mut due: Vec<ShopScoringDay> = days.into_iter().filter(|day| day.due).collect();
    due.sort_by_key(|day| day.billing_day);
    due.dedup_by_key(|day| day.billing_day);
    due
}

/// One nightly pass over every shop, scoring each shop's completed local days once they are due.
pub async fn run_nightly_pass_at(
    pool: &PgPool,
    client: &Client,
    now_utc: DateTime<Utc>,
    delay: Duration,
) -> anyhow::Result<SivtTick> {
    let shops = tq_repo::load_sivt_shops(pool).await?;
    let mut tick = SivtTick::default();
    for shop in shops {
        let tenant_id = TenantId(shop.tenant_id);
        let days = scoring_days_due(pool, shop.shop_id, &shop.time_zone, now_utc, delay).await?;
        for day in due_scoring_days(days) {
            if tq_repo::is_sivt_complete_for_day(pool, tenant_id, shop.shop_id, day.billing_day)
                .await?
            {
                continue;
            }
            let (scored, flagged) = score_shop_day_in_zone(
                pool,
                client,
                tenant_id,
                shop.shop_id,
                &shop.time_zone,
                day.billing_day,
            )
            .await?;
            tick.shops_scored += 1;
            tick.events_scored += scored;
            tick.events_flagged += flagged;
        }
    }
    Ok(tick)
}

/// One streaming pass over every shop.
pub async fn run_streaming_pass(
    pool: &PgPool,
    client: &Client,
    now_utc: DateTime<Utc>,
) -> anyhow::Result<SivtTick> {
    let shops = tq_repo::load_sivt_shops(pool).await?;
    let mut tick = SivtTick::default();
    for shop in shops {
        let tenant_id = TenantId(shop.tenant_id);
        let (scored, flagged) = stream_shop(client, tenant_id, shop.shop_id, now_utc).await?;
        if scored == 0 {
            continue;
        }
        tick.shops_scored += 1;
        tick.events_scored += scored;
        tick.events_flagged += flagged;
    }
    Ok(tick)
}

pub async fn run_streaming_loop(
    pool: PgPool,
    client: Client,
    interval: Duration,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                match run_streaming_pass(&pool, &client, Utc::now()).await {
                    Ok(tick) => tracing::info!(
                        shops = tick.shops_scored,
                        scored = tick.events_scored,
                        flagged = tick.events_flagged,
                        "SIVT streaming pass complete"
                    ),
                    Err(error) => tracing::error!(%error, "SIVT streaming pass failed"),
                }
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
    }
    tracing::info!("SIVT streaming loop stopped");
}

pub async fn run_nightly_loop(
    pool: PgPool,
    client: Client,
    interval: Duration,
    delay: Duration,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                match run_nightly_pass_at(&pool, &client, Utc::now(), delay).await {
                    Ok(tick) => tracing::info!(
                        shops = tick.shops_scored,
                        scored = tick.events_scored,
                        flagged = tick.events_flagged,
                        "SIVT nightly pass complete"
                    ),
                    Err(error) => tracing::error!(%error, "SIVT nightly pass failed"),
                }
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
    }
    tracing::info!("SIVT nightly loop stopped");
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplayRow {
    pub tenant_id: i64,
    pub shop_id: i64,
    pub total_valid_events: i64,
    pub newly_flagged_sivt: i64,
    pub delta_bp: i64,
}

/// Clamps `--days` into the documented `1..=60` range, matching the raw `events` TTL.
pub fn clamp_replay_days(days: i64) -> i64 {
    days.clamp(REPLAY_MIN_DAYS, REPLAY_MAX_DAYS)
}

/// Share of a window's valid events that the rules would newly label, in basis points.
pub fn delta_bp(newly_flagged: i64, total_valid_events: i64) -> i64 {
    if total_valid_events <= 0 {
        return 0;
    }
    (i128::from(newly_flagged) * 10_000 / i128::from(total_valid_events)) as i64
}

/// The read-only 30-day rule replay: evaluates every SIVT rule over the last `days` of raw events
/// and reports the delta it *would* label.
///
/// Nothing is written — not to ClickHouse and not to Postgres — so an operator can size the effect
/// of a rule change before enabling it.
pub async fn replay_ivt(
    pool: &PgPool,
    client: &Client,
    days: i64,
    now_utc: DateTime<Utc>,
) -> anyhow::Result<Vec<ReplayRow>> {
    let days = clamp_replay_days(days);
    let from = now_utc - chrono::Duration::days(days);
    let shops = tq_repo::load_sivt_shops(pool).await?;
    let mut rows = Vec::with_capacity(shops.len());

    for shop in shops {
        let tenant_id = TenantId(shop.tenant_id);
        let events = query_sivt_candidates(client, tenant_id, shop.shop_id, from, now_utc).await?;
        let findings = nightly_findings(&events);
        let summary =
            query_traffic_quality_summary(client, tenant_id, shop.shop_id, from, now_utc).await?;
        let newly: i64 =
            i64::try_from(findings.len()).context("replay finding count out of range")?;
        rows.push(ReplayRow {
            tenant_id: shop.tenant_id,
            shop_id: shop.shop_id,
            total_valid_events: summary.valid_events,
            newly_flagged_sivt: newly,
            delta_bp: delta_bp(newly, summary.valid_events),
        });
    }
    Ok(rows)
}

/// The replay report as a fixed-width table for `sc-workers replay-ivt`.
pub fn render_replay_table(rows: &[ReplayRow]) -> String {
    let mut out =
        String::from("tenant_id\tshop_id\ttotal_valid_events\tnewly_flagged_sivt\tdelta_bp\n");
    for row in rows {
        out.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\n",
            row.tenant_id,
            row.shop_id,
            row.total_valid_events,
            row.newly_flagged_sivt,
            row.delta_bp
        ));
    }
    out
}

/// Read-only dashboards used by the Traffic Quality route, gathered in one place so the handler
/// stays a thin adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrafficQualityReport {
    pub summary: TrafficQualitySummary,
    pub ivt_breakdown: Vec<sc_analytics::traffic_quality::LabelCount>,
    pub sivt_breakdown: Vec<sc_analytics::traffic_quality::LabelCount>,
    pub labelled_events: i64,
}

pub async fn traffic_quality_report(
    client: &Client,
    tenant_id: TenantId,
    shop_id: i64,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> anyhow::Result<TrafficQualityReport> {
    Ok(TrafficQualityReport {
        summary: query_traffic_quality_summary(client, tenant_id, shop_id, from, to).await?,
        ivt_breakdown: query_ivt_flag_breakdown(client, tenant_id, shop_id, from, to).await?,
        sivt_breakdown: query_sivt_reason_breakdown(client, tenant_id, shop_id, from, to).await?,
        labelled_events: count_sivt_labels(client, tenant_id, shop_id).await?,
    })
}

/// What an `sc-workers` invocation asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// No subcommand: run the daemon loops, exactly as before.
    Daemon,
    /// `replay-ivt --days <N>`: strictly read-only rule replay.
    ReplayIvt { days: i64 },
}

/// Parses the process arguments (without the program name).
///
/// An unknown subcommand or flag is an error rather than a silent daemon start: an operator who
/// typo'd `replay-ivt` must not accidentally run a second worker fleet.
pub fn parse_command<I, S>(args: I) -> anyhow::Result<Command>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut args = args.into_iter();
    let Some(first) = args.next() else {
        return Ok(Command::Daemon);
    };
    let first = first.as_ref();
    if first != "replay-ivt" {
        anyhow::bail!("unknown subcommand `{first}`; expected `replay-ivt` or no subcommand");
    }

    let mut days = REPLAY_DEFAULT_DAYS;
    let mut remaining = args.peekable();
    while let Some(flag) = remaining.next() {
        let flag = flag.as_ref().trim();
        let value = match flag.strip_prefix("--days=") {
            Some(value) => value.to_string(),
            None if flag == "--days" => match remaining.next() {
                Some(value) => value.as_ref().trim().to_string(),
                None => anyhow::bail!("--days needs a whole number of days"),
            },
            None => anyhow::bail!("unknown flag `{flag}` for replay-ivt; expected --days"),
        };
        days = value
            .parse::<i64>()
            .with_context(|| format!("--days must be a whole number of days, not `{value}`"))?;
    }
    Ok(Command::ReplayIvt {
        days: clamp_replay_days(days),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(seconds: i64) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 14, 10, 0, 0)
            .single()
            .expect("instant")
            + chrono::Duration::milliseconds(seconds)
    }

    fn event(
        kind: &str,
        impression: Uuid,
        event_time: DateTime<Utc>,
        placement_id: i64,
    ) -> SivtEvent {
        SivtEvent {
            event_id: Uuid::from_u128(Uuid::new_v4().as_u128()),
            impression_id: impression,
            event_type: kind.to_string(),
            event_time,
            format: "strip".to_string(),
            placement_id,
            page_path: "/kategorie/obuv".to_string(),
            device_class: "desktop".to_string(),
            viewport_w: 1_440,
            country: "CZ".to_string(),
            landing_confirmed: false,
        }
    }

    #[test]
    fn no_subcommand_keeps_the_daemon_loops() {
        assert_eq!(
            parse_command(Vec::<String>::new()).expect("daemon"),
            Command::Daemon
        );
    }

    #[test]
    fn replay_ivt_defaults_to_thirty_days_and_clamps_the_rest() {
        assert_eq!(
            parse_command(["replay-ivt"]).expect("replay"),
            Command::ReplayIvt {
                days: REPLAY_DEFAULT_DAYS
            }
        );
        assert_eq!(
            parse_command(["replay-ivt", "--days", "7"]).expect("replay"),
            Command::ReplayIvt { days: 7 }
        );
        assert_eq!(
            parse_command(["replay-ivt", "--days=90"]).expect("replay"),
            Command::ReplayIvt {
                days: REPLAY_MAX_DAYS
            }
        );
        assert_eq!(
            parse_command(["replay-ivt", "--days=0"]).expect("replay"),
            Command::ReplayIvt { days: 1 }
        );
    }

    #[test]
    fn malformed_commands_are_refused_instead_of_starting_a_daemon() {
        assert!(parse_command(["replay"]).is_err());
        assert!(parse_command(["replay-ivt", "--days"]).is_err());
        assert!(parse_command(["replay-ivt", "--days=soon"]).is_err());
        assert!(parse_command(["replay-ivt", "--weeks=2"]).is_err());
    }

    #[test]
    fn a_click_120ms_after_the_render_is_flagged_and_the_events_are_untouched() {
        let impression = Uuid::new_v4();
        let render = event("render", impression, at(0), 1);
        let click = event("click", impression, at(120), 1);

        let findings = streaming_findings(&[render.clone(), click.clone()]);

        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].reason, SivtReason::FastClick);
        assert_eq!(findings[0].event_id, click.event_id);
        assert_eq!(click.event_type, "click", "the raw event is never mutated");
    }

    #[test]
    fn a_click_at_exactly_the_300ms_boundary_is_not_fast() {
        let impression = Uuid::new_v4();
        let render = event("render", impression, at(0), 1);
        let click = event("click", impression, at(FAST_CLICK_MS), 1);
        assert!(streaming_findings(&[render, click]).is_empty());
    }

    #[test]
    fn a_click_before_any_render_time_is_still_judged_on_its_own_impression() {
        let impression = Uuid::new_v4();
        let viewable = event("viewable", impression, at(10), 1);
        let click = event("click", impression, at(200), 1);
        let findings = streaming_findings(&[viewable, click]);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].reason, SivtReason::FastClick);
    }

    #[test]
    fn a_honeypot_event_is_flagged_before_any_other_reason() {
        let impression = Uuid::new_v4();
        let mut render = event("render", impression, at(0), 1);
        render.format = HONEYPOT_FORMAT.to_string();
        let click = event("click", impression, at(10), 1);

        let findings = streaming_findings(&[render, click]);

        let honeypot = findings
            .iter()
            .find(|finding| finding.reason == SivtReason::Honeypot)
            .expect("honeypot flagged");
        assert!(honeypot.event_id != Uuid::nil());
    }

    #[test]
    fn three_clicks_on_one_impression_flag_every_click_after_the_first() {
        let impression = Uuid::new_v4();
        let render = event("render", impression, at(0), 1);
        let first = event("click", impression, at(5_000), 1);
        let second = event("click", impression, at(6_000), 1);
        let third = event("click", impression, at(7_000), 1);

        let findings = streaming_findings(&[render, first.clone(), second.clone(), third.clone()]);

        let repeats: Vec<Uuid> = findings
            .iter()
            .filter(|finding| finding.reason == SivtReason::RepeatImpression)
            .map(|finding| finding.event_id)
            .collect();
        assert_eq!(repeats.len(), 2);
        assert!(
            !repeats.contains(&first.event_id),
            "the first click is the real one"
        );
        assert!(repeats.contains(&second.event_id));
        assert!(repeats.contains(&third.event_id));
    }

    #[test]
    fn one_event_carries_only_its_highest_precedence_reason() {
        let impression = Uuid::new_v4();
        let mut render = event("render", impression, at(0), 1);
        render.format = HONEYPOT_FORMAT.to_string();
        let click = event("click", impression, at(10), 1);
        let later = event("click", impression, at(900), 1);

        let findings = streaming_findings(&[render, click.clone(), later]);

        let click_finding = findings
            .iter()
            .find(|finding| finding.event_id == click.event_id)
            .expect("the fast click is flagged");
        assert_eq!(click_finding.reason, SivtReason::FastClick);
        let mut ids: Vec<Uuid> = findings.iter().map(|finding| finding.event_id).collect();
        let total = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), total, "one row per event");
    }

    #[test]
    fn the_median_of_an_even_sample_is_integer_and_deterministic() {
        assert_eq!(median(&[]), None);
        assert_eq!(median(&[5]), Some(5));
        assert_eq!(median(&[1, 3, 5]), Some(3));
        assert_eq!(median(&[1, 2, 4, 9]), Some(3));
        assert_eq!(median(&[0, 10]), Some(5));
    }

    fn counters(placement_id: i64, viewables: i64, clicks: i64) -> PlacementCounters {
        PlacementCounters {
            placement_id,
            viewables,
            clicks,
        }
    }

    #[test]
    fn a_placement_far_above_the_robust_median_is_an_outlier() {
        let peers = [
            counters(1, 1_000, 10),
            counters(2, 1_000, 20),
            counters(3, 1_000, 30),
            counters(4, 1_000, 900),
        ];
        let threshold = ctr_outlier_threshold_bp(&peers).expect("a threshold");
        assert_eq!(
            threshold, 600,
            "CTRs are 100/200/300/9000 bp, so median 250 bp and MAD 100 bp, and 250 + 3.5 * 100 = 600"
        );
    }

    #[test]
    fn too_few_peers_never_produce_an_outlier_threshold() {
        assert_eq!(
            ctr_outlier_threshold_bp(&[counters(1, 1_000, 10), counters(2, 1_000, 20)]),
            None
        );
        assert_eq!(
            ctr_outlier_threshold_bp(&[
                counters(1, 99, 99),
                counters(2, 99, 98),
                counters(3, 99, 97)
            ]),
            None,
            "a placement below 100 viewables is not a peer"
        );
    }

    #[test]
    fn the_outlier_rule_flags_only_clicks_of_the_outlying_placement() {
        let mut events = Vec::new();
        for placement in 1..=3 {
            for _ in 0..100 {
                events.push(event("viewable", Uuid::new_v4(), at(0), placement));
            }
            events.push(event("click", Uuid::new_v4(), at(1_000), placement));
        }
        for _ in 0..100 {
            events.push(event("viewable", Uuid::new_v4(), at(0), 9));
        }
        for _ in 0..80 {
            events.push(event("click", Uuid::new_v4(), at(2_000), 9));
        }

        let findings = ctr_outlier_findings(&events);

        assert!(!findings.is_empty(), "the 800 bp placement is an outlier");
        assert!(
            findings
                .iter()
                .all(|finding| finding.reason == SivtReason::CtrOutlier),
            "only the outlier reason is emitted"
        );
    }

    #[test]
    fn a_flat_distribution_has_no_outlier() {
        let mut events = Vec::new();
        for placement in 1..=4 {
            for _ in 0..100 {
                events.push(event("viewable", Uuid::new_v4(), at(0), placement));
            }
            for _ in 0..5 {
                events.push(event("click", Uuid::new_v4(), at(1_000), placement));
            }
        }
        assert!(ctr_outlier_findings(&events).is_empty());
    }

    fn cluster_events(clicks: usize, landing: bool) -> Vec<SivtEvent> {
        (0..clicks)
            .map(|index| {
                let mut click = event("click", Uuid::new_v4(), at(index as i64), 1);
                click.landing_confirmed = landing;
                click
            })
            .collect()
    }

    #[test]
    fn fifty_clicks_in_five_minutes_with_no_landing_form_a_cluster() {
        let findings = cluster_findings(&cluster_events(50, false));
        assert_eq!(findings.len(), 50);
        assert!(findings
            .iter()
            .all(|finding| finding.reason == SivtReason::Cluster));
    }

    #[test]
    fn a_cluster_with_one_confirmed_landing_is_not_flagged() {
        assert!(cluster_findings(&cluster_events(50, true)).is_empty());
    }

    #[test]
    fn forty_nine_clicks_are_below_the_cluster_threshold() {
        assert!(cluster_findings(&cluster_events(49, false)).is_empty());
    }

    #[test]
    fn clicks_spread_beyond_the_five_minute_window_are_not_one_cluster() {
        let mut events = Vec::new();
        for index in 0..25 {
            events.push(event("click", Uuid::new_v4(), at(index), 1));
        }
        for index in 0..25 {
            events.push(event(
                "click",
                Uuid::new_v4(),
                at(CLUSTER_WINDOW_SECS * 1_000 + index),
                1,
            ));
        }
        assert!(cluster_findings(&events).is_empty());
    }

    #[test]
    fn a_different_attribute_tuple_is_a_different_cluster() {
        let mut events = cluster_events(30, false);
        events.extend(cluster_events(30, false).into_iter().map(|mut event| {
            event.country = "DE".to_string();
            event
        }));
        assert!(
            cluster_findings(&events).is_empty(),
            "30 + 30 in two tuples is not 50 in one"
        );
    }

    #[test]
    fn the_cluster_key_uses_fixed_windows_so_passes_agree() {
        let a = event("click", Uuid::new_v4(), at(0), 1);
        let b = event("click", Uuid::new_v4(), at(1), 1);
        assert_eq!(ClusterKey::new(&a), ClusterKey::new(&b));
    }

    #[test]
    fn replay_days_are_clamped_to_the_raw_event_retention_window() {
        assert_eq!(clamp_replay_days(30), 30);
        assert_eq!(clamp_replay_days(0), 1);
        assert_eq!(clamp_replay_days(-5), 1);
        assert_eq!(clamp_replay_days(61), 60);
        assert_eq!(REPLAY_MAX_DAYS, 60);
    }

    #[test]
    fn delta_basis_points_never_divide_by_zero() {
        assert_eq!(delta_bp(5, 1_000), 50);
        assert_eq!(delta_bp(0, 1_000), 0);
        assert_eq!(delta_bp(1, 0), 0);
    }

    #[test]
    fn the_replay_table_lists_one_row_per_shop() {
        let text = render_replay_table(&[ReplayRow {
            tenant_id: 10,
            shop_id: 20,
            total_valid_events: 1_000,
            newly_flagged_sivt: 25,
            delta_bp: 250,
        }]);
        assert!(text.contains("tenant_id\tshop_id"));
        assert!(text.contains("10\t20\t1000\t25\t250"));
    }

    #[test]
    fn every_documented_reason_has_a_stable_slug() {
        let slugs: Vec<&str> = SivtReason::all().iter().map(|r| r.as_str()).collect();
        assert_eq!(
            slugs,
            vec![
                "honeypot",
                "fast_click",
                "repeat_impression",
                "cluster",
                "ctr_outlier"
            ]
        );
        assert_eq!(SivtReason::FastClick.to_string(), "fast_click");
    }

    #[test]
    fn label_rows_carry_the_rule_slug_and_the_event_identity() {
        let finding = Finding {
            event_id: Uuid::new_v4(),
            event_time: at(0),
            reason: SivtReason::Honeypot,
        };
        let rows = label_rows(std::slice::from_ref(&finding));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].event_id, finding.event_id);
        assert_eq!(rows[0].sivt_reason, "honeypot");
    }

    fn scoring_day(days_ago: i64, due: bool) -> ShopScoringDay {
        ShopScoringDay {
            billing_day: NaiveDate::from_ymd_opt(2026, 7, 10)
                .expect("date")
                .checked_sub_signed(chrono::Duration::days(days_ago))
                .expect("day in range"),
            due,
        }
    }

    #[test]
    fn the_catch_up_window_scores_unclosed_days_in_ascending_order() {
        let days = due_scoring_days(vec![scoring_day(1, true), scoring_day(3, true)]);
        assert_eq!(
            days.iter().map(|day| day.billing_day).collect::<Vec<_>>(),
            vec![
                NaiveDate::from_ymd_opt(2026, 7, 7).expect("date"),
                NaiveDate::from_ymd_opt(2026, 7, 9).expect("date"),
            ],
            "a day three days ago is scored before yesterday, never after it"
        );
    }

    #[test]
    fn the_catch_up_window_drops_days_that_are_not_due_and_repeats() {
        let days = due_scoring_days(vec![
            scoring_day(1, false),
            scoring_day(2, true),
            scoring_day(2, true),
        ]);
        assert_eq!(days.len(), 1, "one row per shop-day");
        assert_eq!(
            days[0].billing_day,
            NaiveDate::from_ymd_opt(2026, 7, 8).expect("date")
        );
        assert_eq!(CATCH_UP_DAYS, 7);
    }
}
