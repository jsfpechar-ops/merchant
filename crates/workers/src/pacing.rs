//! The 1-minute pacing loop (`docs/AD-SERVING.md` §1).
//!
//! Guaranteed (`tier = 2`) line items with an overall goal get a published `pacing`
//! probability. The loop only ever moves it; the browser still decides locally.

use anyhow::Context;
use chrono::{DateTime, Utc};
use clickhouse::Client;
use redis::aio::ConnectionManager;
use sc_core::state_machines::CampaignEvent;
use sc_core::TenantId;
use sc_db::repos::billing::campaign_spend_minor;
use serde_json::json;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// A change smaller than this is not worth a new setup version.
pub const PACING_THRESHOLD: f32 = 0.05;
pub const GUARANTEED_TIER: i16 = 2;
pub const VALKEY_SPEND_TTL_SECS: u64 = 86_400;
pub const VALKEY_SPEND_WRITE_TIMEOUT: Duration = Duration::from_millis(100);

/// Pacing probability for one guaranteed line item.
///
/// `elapsed_secs`/`total_flight_secs` shape the expected delivery curve; `delivered` is what the
/// storefront actually rendered. Reaching the goal always stops delivery dead at `0.0`.
pub fn compute_pacing_probability(
    elapsed_secs: f64,
    total_flight_secs: f64,
    delivered: u64,
    goal: u64,
    current_p: f32,
) -> f32 {
    if goal > 0 && delivered >= goal {
        return 0.0;
    }
    if goal == 0 {
        return 1.0;
    }
    // A missing or unparseable flight window cannot be paced, so deliver at full rate.
    if total_flight_secs <= 0.0 || elapsed_secs <= 0.0 {
        return 1.0;
    }

    let progress = (elapsed_secs / total_flight_secs).clamp(0.0, 1.0);
    let expected = goal as f64 * progress;

    let next = if (delivered as f64) <= expected {
        (current_p * 1.25).clamp(0.1, 1.0)
    } else {
        ((expected / delivered as f64) as f32 * current_p).clamp(0.01, 1.0)
    };

    if next.is_finite() {
        next.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct PacingTarget {
    pub tenant_id: i64,
    pub line_item_id: i64,
    pub campaign_id: i64,
    pub placement_id: i64,
    pub shop_id: i64,
    pub current_p: f32,
    pub overall_goal: i64,
    pub starts_at: Option<DateTime<Utc>>,
    pub ends_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct CampaignSpendTarget {
    pub tenant_id: i64,
    pub shop_id: i64,
    pub campaign_id: i64,
    pub pricing_model: String,
    pub unit_rate_minor: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CampaignSpend {
    pub tenant_id: u64,
    pub campaign_id: u64,
    pub spend_minor: i64,
}

#[derive(Debug, Default, Clone, Copy, clickhouse::Row, serde::Deserialize)]
struct CampaignUsageRow {
    viewables: u64,
    clicks: u64,
}

#[derive(Debug, Clone, Copy, clickhouse::Row, serde::Deserialize)]
pub struct DeliveredRow {
    pub delivered: u64,
}

/// Delivery to date for one campaign across **every** placement it serves.
///
/// `agg_hourly` aggregates by campaign and placement (it carries no `line_item_id`), so a campaign
/// with several placements must sum them: comparing one placement against `campaign.overall_goal`
/// would pace the campaign at `0.0` only after a single placement had served the whole goal.
/// Invalid traffic is excluded because paced goals count verified clean renders only.
pub async fn delivered_count(
    client: &Client,
    target: &PacingTarget,
    since: DateTime<Utc>,
) -> anyhow::Result<u64> {
    let tenant_id = u64::try_from(target.tenant_id).context("tenant id must be positive")?;
    let shop_id = u64::try_from(target.shop_id).context("shop id must be positive")?;
    let campaign_id = u64::try_from(target.campaign_id).context("campaign id must be positive")?;

    let since_utc = since.format("%Y-%m-%d %H:%M:%S").to_string();
    let row = client
        .query(
            "SELECT sum(agg_hourly.renders) AS delivered FROM agg_hourly \
             WHERE tenant_id = ? AND shop_id = ? AND campaign_id = ? \
             AND ivt = 0 AND hour >= toDateTime(?)",
        )
        .bind(tenant_id)
        .bind(shop_id)
        .bind(campaign_id)
        .bind(since_utc.as_str())
        .with_setting("max_execution_time", "10")
        .with_setting("max_rows_to_read", "10000000")
        .fetch_one::<DeliveredRow>()
        .await
        .context("query ClickHouse for paced delivery")?;

    Ok(row.delivered)
}

/// Loads every paced, `Live`, guaranteed line item across all tenants.
///
/// Cross-tenant reading goes through `sc_pacing_targets()`, a `SECURITY DEFINER` function:
/// `line_items`, `campaigns`, `placements` and `shops` all keep `FORCE ROW LEVEL SECURITY`, so a
/// background worker cannot read them without a tenant (and must not pick one arbitrarily).
pub async fn load_targets(pool: &PgPool) -> anyhow::Result<Vec<PacingTarget>> {
    sqlx::query_as::<_, PacingTarget>(
        "SELECT tenant_id, line_item_id, campaign_id, placement_id, shop_id, current_p, \
         overall_goal, starts_at, ends_at FROM sc_pacing_targets()",
    )
    .fetch_all(pool)
    .await
    .context("load paced line items")
}

pub fn spend_key(tenant_id: u64, campaign_id: u64) -> String {
    format!("sc:spent:{tenant_id}:{campaign_id}")
}

async fn load_live_campaign_spend_targets(
    pool: &PgPool,
) -> anyhow::Result<Vec<CampaignSpendTarget>> {
    let mut targets = Vec::new();
    for tenant_id in crate::slot_health::active_tenants(pool).await? {
        let mut tx = sc_db::begin_tenant_tx(pool, tenant_id).await?;
        let mut tenant_targets = sqlx::query_as::<_, CampaignSpendTarget>(
            "SELECT tenant_id, shop_id, id AS campaign_id, pricing_model, unit_rate_minor \
             FROM campaigns WHERE tenant_id = $1 AND state = 'live' ORDER BY id",
        )
        .bind(tenant_id.as_i64())
        .fetch_all(&mut *tx)
        .await
        .context("load live campaign spend targets")?;
        tx.commit()
            .await
            .context("commit live campaign spend read")?;
        targets.append(&mut tenant_targets);
    }
    Ok(targets)
}

async fn query_campaign_usage(
    client: &Client,
    target: &CampaignSpendTarget,
) -> anyhow::Result<CampaignUsageRow> {
    let tenant_id = u64::try_from(target.tenant_id).context("tenant id must be positive")?;
    let shop_id = u64::try_from(target.shop_id).context("shop id must be positive")?;
    let campaign_id = u64::try_from(target.campaign_id).context("campaign id must be positive")?;
    let row = client
        .query(
            "SELECT sum(viewables) AS viewables, sum(clicks) AS clicks FROM ( \
               SELECT count() AS viewables, toUInt64(0) AS clicks \
               FROM events FINAL \
               WHERE tenant_id = ? AND shop_id = ? AND campaign_id = ? \
                 AND event_type = 'viewable' AND traffic_class = 'valid' \
                 AND bitAnd(ivt_flags, 256) = 0 \
                 AND event_id NOT IN ( \
                   SELECT event_id FROM sivt_labels FINAL \
                   WHERE tenant_id = ? AND shop_id = ? \
                 ) \
               UNION ALL \
               SELECT toUInt64(0) AS viewables, uniqExact(clicks.impression_id) AS clicks \
               FROM events AS clicks FINAL \
               INNER JOIN ( \
                 SELECT tenant_id, shop_id, impression_id, min(event_time) AS landing_time \
                 FROM events FINAL \
                 WHERE tenant_id = ? AND shop_id = ? AND event_type = 'landing' \
                   AND traffic_class = 'valid' AND bitAnd(ivt_flags, 256) = 0 \
                 GROUP BY tenant_id, shop_id, impression_id \
               ) AS landings \
                 ON landings.tenant_id = clicks.tenant_id \
                AND landings.shop_id = clicks.shop_id \
                AND landings.impression_id = clicks.impression_id \
               WHERE clicks.tenant_id = ? AND clicks.shop_id = ? AND clicks.campaign_id = ? \
                 AND clicks.event_type = 'click' AND clicks.traffic_class = 'valid' \
                 AND bitAnd(clicks.ivt_flags, 256) = 0 \
                 AND clicks.event_id NOT IN ( \
                   SELECT event_id FROM sivt_labels FINAL \
                   WHERE tenant_id = ? AND shop_id = ? \
                 ) \
                 AND landings.landing_time >= clicks.event_time \
                 AND dateDiff('second', clicks.event_time, landings.landing_time) <= 60 \
             ) AS merged",
        )
        .bind(tenant_id)
        .bind(shop_id)
        .bind(campaign_id)
        .bind(tenant_id)
        .bind(shop_id)
        .bind(tenant_id)
        .bind(shop_id)
        .bind(tenant_id)
        .bind(shop_id)
        .bind(campaign_id)
        .bind(tenant_id)
        .bind(shop_id)
        .with_setting("max_execution_time", "10")
        .with_setting("max_rows_to_read", "50000000")
        .fetch_one::<CampaignUsageRow>()
        .await
        .context("query verified all-time campaign usage")?;
    Ok(row)
}

fn price_campaign_usage(
    target: &CampaignSpendTarget,
    usage: CampaignUsageRow,
) -> anyhow::Result<CampaignSpend> {
    let viewables = i64::try_from(usage.viewables).context("viewables out of range")?;
    let clicks = i64::try_from(usage.clicks).context("clicks out of range")?;
    let spend_minor = campaign_spend_minor(
        &target.pricing_model,
        viewables,
        clicks,
        target.unit_rate_minor,
    )?;
    Ok(CampaignSpend {
        tenant_id: u64::try_from(target.tenant_id).context("tenant id must be positive")?,
        campaign_id: u64::try_from(target.campaign_id).context("campaign id must be positive")?,
        spend_minor,
    })
}

async fn campaign_spend(
    client: &Client,
    target: &CampaignSpendTarget,
) -> anyhow::Result<CampaignSpend> {
    let usage = query_campaign_usage(client, target).await?;
    price_campaign_usage(target, usage)
}

async fn load_campaign_spend(pool: &PgPool, client: &Client) -> anyhow::Result<Vec<CampaignSpend>> {
    let targets = load_live_campaign_spend_targets(pool).await?;
    let mut rows = Vec::with_capacity(targets.len());
    for target in &targets {
        match campaign_spend(client, target).await {
            Ok(spend) => rows.push(spend),
            Err(error) => tracing::warn!(
                tenant_id = target.tenant_id,
                campaign_id = target.campaign_id,
                %error,
                "campaign spend query failed; skipping this campaign"
            ),
        }
    }
    Ok(rows)
}

fn valkey_error_label(error: &redis::RedisError) -> &'static str {
    if error.is_connection_dropped() || error.is_connection_refusal() {
        "connection"
    } else if error.is_timeout() {
        "timeout"
    } else {
        "command"
    }
}

async fn connect_valkey(url: &str) -> Option<ConnectionManager> {
    let client = match redis::Client::open(url) {
        Ok(client) => client,
        Err(_) => {
            tracing::warn!("invalid Valkey URL; campaign spend sync skipped");
            return None;
        }
    };
    match tokio::time::timeout(VALKEY_SPEND_WRITE_TIMEOUT, ConnectionManager::new(client)).await {
        Ok(Ok(connection)) => Some(connection),
        Ok(Err(error)) => {
            tracing::warn!(
                error = valkey_error_label(&error),
                "Valkey spend sync connection failed; pacing continues"
            );
            None
        }
        Err(_) => {
            tracing::warn!("Valkey spend sync connection timed out; pacing continues");
            None
        }
    }
}

fn campaign_spend_command(row: &CampaignSpend) -> redis::Cmd {
    let mut command = redis::cmd("SET");
    command
        .arg(spend_key(row.tenant_id, row.campaign_id))
        .arg(row.spend_minor)
        .arg("EX")
        .arg(VALKEY_SPEND_TTL_SECS);
    command
}

async fn write_campaign_spend(connection: &mut ConnectionManager, rows: &[CampaignSpend]) {
    for row in rows {
        let command = campaign_spend_command(row);
        match tokio::time::timeout(
            VALKEY_SPEND_WRITE_TIMEOUT,
            command.query_async::<String>(&mut *connection),
        )
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                tracing::warn!(
                    tenant_id = row.tenant_id,
                    campaign_id = row.campaign_id,
                    error = valkey_error_label(&error),
                    "Valkey spend write failed; pacing continues"
                );
                break;
            }
            Err(_) => {
                tracing::warn!(
                    tenant_id = row.tenant_id,
                    campaign_id = row.campaign_id,
                    "Valkey spend write timed out; pacing continues"
                );
                break;
            }
        }
    }
}

async fn sync_live_campaign_spend(pool: &PgPool, client: &Client, valkey_url: Option<&str>) {
    let Some(url) = valkey_url else {
        return;
    };
    let Some(mut connection) = connect_valkey(url).await else {
        return;
    };
    let rows = match load_campaign_spend(pool, client).await {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "campaign spend load failed; pacing continues");
            return;
        }
    };
    write_campaign_spend(&mut connection, &rows).await;
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PacingTick {
    pub evaluated: usize,
    pub updated: usize,
    pub exhausted: usize,
}

/// Remembers when each shop was last asked to publish, so a burst of pacing changes never
/// produces a publish storm (`PUBLISH_DEBOUNCE = 2s`).
///
/// Entries older than [`PRUNE_AFTER`] are dropped as soon as the map grows past
/// [`PRUNE_THRESHOLD`], so a fleet of shops can never turn the debounce into an unbounded leak.
#[derive(Debug, Default)]
pub struct PublishDebounce {
    last: HashMap<i64, Instant>,
}

/// A publish request older than this can never suppress a new one (the debounce is seconds).
pub const PRUNE_AFTER: std::time::Duration = std::time::Duration::from_secs(60);

/// The map size that triggers a prune; below it the scan would cost more than the leak.
pub const PRUNE_THRESHOLD: usize = 4_096;

impl PublishDebounce {
    pub fn ready(&mut self, shop_id: i64, now: Instant, debounce: std::time::Duration) -> bool {
        if self.last.len() > PRUNE_THRESHOLD {
            self.last
                .retain(|_, previous| now.duration_since(*previous) <= PRUNE_AFTER);
        }
        match self.last.get(&shop_id) {
            Some(previous) if now.duration_since(*previous) < debounce => false,
            _ => {
                self.last.insert(shop_id, now);
                true
            }
        }
    }

    /// Shops currently remembered; exposed so a test can prove the map stays bounded.
    pub fn tracked(&self) -> usize {
        self.last.len()
    }
}

fn flight_bounds(target: &PacingTarget) -> (f64, f64) {
    match (target.starts_at, target.ends_at) {
        (Some(start), Some(end)) => (
            (Utc::now() - start).num_seconds() as f64,
            (end - start).num_seconds() as f64,
        ),
        _ => (0.0, 0.0),
    }
}

async fn request_shop_publish(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
) -> anyhow::Result<()> {
    sc_db::repos::publishes::request_publish(
        pool,
        tenant_id,
        shop_id,
        &json!({ "schema": 3, "reason": "pacing" }),
        "sc-workers",
    )
    .await
    .context("request publish after pacing change")?;
    Ok(())
}

pub async fn pacing_tick(
    pool: &PgPool,
    client: &Client,
    debounce: &mut PublishDebounce,
) -> anyhow::Result<PacingTick> {
    let targets = load_targets(pool).await?;
    let debounce_window = sc_core::limits::PUBLISH_DEBOUNCE;
    let mut tick = PacingTick {
        evaluated: targets.len(),
        ..PacingTick::default()
    };

    for target in targets.iter().filter(|target| target.overall_goal > 0) {
        let tenant_id = TenantId(target.tenant_id);
        let since = target
            .starts_at
            .or_else(|| target.ends_at.map(|end| end - chrono::Duration::days(30)))
            .unwrap_or_else(|| Utc::now() - chrono::Duration::days(30));

        let delivered = match delivered_count(client, target, since).await {
            Ok(delivered) => delivered,
            Err(error) => {
                tracing::warn!(
                    line_item_id = target.line_item_id,
                    %error,
                    "pacing delivery query failed; skipping this line item"
                );
                continue;
            }
        };

        let (elapsed, flight) = flight_bounds(target);
        let goal = u64::try_from(target.overall_goal).unwrap_or(0);
        let next = compute_pacing_probability(elapsed, flight, delivered, goal, target.current_p);

        if goal > 0 && delivered >= goal {
            if let Err(error) = sc_db::repos::line_items::update_pacing_probability(
                pool,
                tenant_id,
                target.line_item_id,
                0.0,
            )
            .await
            {
                tracing::warn!(line_item_id = target.line_item_id, %error, "pacing update failed");
                continue;
            }
            match sc_db::repos::campaigns::transition_campaign_state(
                pool,
                tenant_id,
                target.campaign_id,
                CampaignEvent::BudgetExhausted,
                "sc-workers",
            )
            .await
            {
                Ok(_) => tick.exhausted += 1,
                Err(error) => tracing::warn!(
                    campaign_id = target.campaign_id,
                    %error,
                    "could not mark a goal-reached campaign exhausted"
                ),
            }
            if debounce.ready(target.shop_id, Instant::now(), debounce_window) {
                request_shop_publish(pool, tenant_id, target.shop_id).await?;
            }
            continue;
        }

        if (next - target.current_p).abs() < PACING_THRESHOLD {
            continue;
        }

        if let Err(error) = sc_db::repos::line_items::update_pacing_probability(
            pool,
            tenant_id,
            target.line_item_id,
            next,
        )
        .await
        {
            tracing::warn!(line_item_id = target.line_item_id, %error, "pacing update failed");
            continue;
        }
        tick.updated += 1;

        if debounce.ready(target.shop_id, Instant::now(), debounce_window) {
            request_shop_publish(pool, tenant_id, target.shop_id).await?;
        }
    }

    Ok(tick)
}

pub async fn run_pacing_loop(
    pool: PgPool,
    client: Client,
    interval: std::time::Duration,
    mut shutdown: watch::Receiver<bool>,
    valkey_url: Option<String>,
) {
    let mut debounce = PublishDebounce::default();
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                let result = pacing_tick(&pool, &client, &mut debounce).await;
                sync_live_campaign_spend(&pool, &client, valkey_url.as_deref()).await;
                match result {
                    Ok(tick) => tracing::info!(
                        evaluated = tick.evaluated,
                        updated = tick.updated,
                        exhausted = tick.exhausted,
                        "pacing tick complete"
                    ),
                    Err(error) => tracing::error!(%error, "pacing tick failed"),
                }
            }
            result = shutdown.changed() => {
                if result.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
    }
    tracing::info!("pacing loop stopped");
}

/// Shared state for a background worker that owns one long-lived task.
pub type SharedCdn = Arc<dyn crate::publisher::CdnTarget>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ahead_of_schedule_throttles_down() {
        let current = 0.5;
        let next = compute_pacing_probability(40_000.0, 100_000.0, 800, 1_000, current);
        assert!(next < current, "expected {next} to be below {current}");
        assert!(next > 0.0);
    }

    #[test]
    fn behind_schedule_ramps_up() {
        let current = 0.5;
        let next = compute_pacing_probability(50_000.0, 100_000.0, 200, 1_000, current);
        assert!(next > current, "expected {next} to be above {current}");
        assert!(next <= 1.0);
    }

    #[test]
    fn a_goal_reached_never_delivers_more() {
        assert_eq!(
            compute_pacing_probability(86_400.0, 86_400.0, 1_000, 1_000, 0.5),
            0.0
        );
        assert_eq!(
            compute_pacing_probability(86_400.0, 86_400.0, 5_000, 1_000, 0.9),
            0.0
        );
    }

    #[test]
    fn output_is_always_finite_and_bounded() {
        let cases = [
            (0.0_f64, 0.0, 0_u64, 100_u64, 1.0_f32),
            (f64::NAN, 100.0, 5, 100, 0.5),
            (100.0, f64::INFINITY, 5, 100, 0.5),
            (100.0, 100.0, 0, 0, 0.5),
            (100.0, 100.0, u64::MAX, 1, 0.5),
            (100.0, 100.0, 1, 1, f32::NAN),
            (-5.0, 100.0, 10, 100, 0.5),
            (1e12, 1.0, 1, 1_000_000, 0.9),
        ];
        for (elapsed, flight, delivered, goal, current) in cases {
            let next = compute_pacing_probability(elapsed, flight, delivered, goal, current);
            assert!(next.is_finite(), "probability must be finite");
            assert!(
                (0.0..=1.0).contains(&next),
                "probability {next} must stay in [0, 1]"
            );
        }
    }

    #[test]
    fn no_goal_means_full_delivery() {
        assert_eq!(compute_pacing_probability(10.0, 100.0, 5, 0, 0.5), 1.0);
    }

    #[test]
    fn publish_debounce_allows_one_request_per_window() {
        let mut debounce = PublishDebounce::default();
        let now = Instant::now();
        assert!(debounce.ready(7, now, std::time::Duration::from_secs(2)));
        assert!(!debounce.ready(7, now, std::time::Duration::from_secs(2)));
        assert!(debounce.ready(
            7,
            now + std::time::Duration::from_secs(3),
            std::time::Duration::from_secs(2)
        ));
        assert!(debounce.ready(8, now, std::time::Duration::from_secs(2)));
    }

    #[test]
    fn a_long_running_worker_prunes_stale_publish_entries() {
        let mut debounce = PublishDebounce::default();
        let base = Instant::now();
        for shop_id in 0..=PRUNE_THRESHOLD as i64 {
            assert!(debounce.ready(shop_id, base, std::time::Duration::from_secs(2)));
        }
        assert_eq!(debounce.tracked(), PRUNE_THRESHOLD + 1);

        let now = base + PRUNE_AFTER + std::time::Duration::from_secs(60);
        assert!(debounce.ready(1_000_000, now, std::time::Duration::from_secs(2)));
        assert_eq!(
            debounce.tracked(),
            1,
            "every entry older than sixty seconds is dropped once the map grows past its bound"
        );
    }

    #[test]
    fn spend_sync_uses_the_decision_key_value_and_ttl() {
        let command = campaign_spend_command(&CampaignSpend {
            tenant_id: 10,
            campaign_id: 200,
            spend_minor: 1_250,
        });
        assert_eq!(spend_key(10, 200), "sc:spent:10:200");
        assert_eq!(VALKEY_SPEND_TTL_SECS, 86_400);
        assert!(VALKEY_SPEND_WRITE_TIMEOUT >= Duration::from_millis(40));
        assert!(VALKEY_SPEND_WRITE_TIMEOUT <= Duration::from_millis(200));
        assert_eq!(
            command.get_packed_command(),
            b"*5\r\n$3\r\nSET\r\n$15\r\nsc:spent:10:200\r\n$4\r\n1250\r\n$2\r\nEX\r\n$5\r\n86400\r\n"
        );
    }

    #[test]
    fn verified_usage_is_priced_in_integer_minor_units() {
        let target = |pricing_model: &str, unit_rate_minor| CampaignSpendTarget {
            tenant_id: 10,
            shop_id: 20,
            campaign_id: 200,
            pricing_model: pricing_model.to_string(),
            unit_rate_minor,
        };
        let usage = CampaignUsageRow {
            viewables: 2_500,
            clicks: 3,
        };
        assert_eq!(
            price_campaign_usage(&target("cpm", 1_000), usage)
                .expect("CPM spend")
                .spend_minor,
            2_500
        );
        assert_eq!(
            price_campaign_usage(&target("cpc", 450), usage)
                .expect("CPC spend")
                .spend_minor,
            1_350
        );
        assert_eq!(
            price_campaign_usage(&target("flat", 900), usage)
                .expect("flat spend")
                .spend_minor,
            0
        );
    }

    fn lazy_pool() -> PgPool {
        PgPool::connect_lazy("postgres://sc:sc@127.0.0.1:1/sc").expect("lazy Postgres pool")
    }

    fn lazy_clickhouse() -> Client {
        sc_analytics::ClickHouseConfig {
            url: "http://127.0.0.1:1".into(),
            database: "merchant".into(),
            user: "merchant".into(),
            password: "test".into(),
        }
        .client()
    }

    #[tokio::test]
    async fn disabled_valkey_spend_sync_makes_no_connection_attempts() {
        tokio::time::timeout(
            Duration::from_millis(250),
            sync_live_campaign_spend(&lazy_pool(), &lazy_clickhouse(), None),
        )
        .await
        .expect("disabled sync returns before connecting to any service");
    }

    #[tokio::test]
    async fn unreachable_valkey_spend_sync_fails_open_within_the_time_budget() {
        tokio::time::timeout(
            Duration::from_secs(1),
            sync_live_campaign_spend(
                &lazy_pool(),
                &lazy_clickhouse(),
                Some("redis://127.0.0.1:1"),
            ),
        )
        .await
        .expect("an unreachable Valkey cannot stall the pacing tick");
    }
}
