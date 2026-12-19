//! Synthetic slot health (`04g`).
//!
//! Every 15 minutes the worker looks at what real storefronts reported for one shop: renders versus
//! every `error` event the SDK sent, whatever the reason. A placement that renders plenty but errors
//! often is mis-mounted, mis-configured or behind a broken deployment, so the merchant is told before
//! a sponsor notices. `error_reason` is not a dimension yet, so the count is the *total* SDK error
//! count and the alert never claims a single cause. The arithmetic is integer basis points — a float
//! never decides whether a placement is healthy.

use anyhow::Context;
use chrono::{DateTime, Utc};
use clickhouse::Client;
use sc_core::TenantId;
use sc_db::repos::shops::{self, ShopRow};
use serde::Deserialize;
use sqlx::PgPool;
use std::time::Duration as StdDuration;
use tokio::sync::watch;

/// Health is judged over the trailing window, so a fixed page never stays "degraded" for long.
pub const SLOT_HEALTH_WINDOW_MINUTES: i64 = 15;

/// Below this many render+error events a placement is simply too quiet to judge.
pub const SLOT_HEALTH_MIN_SAMPLES: u64 = 20;

/// Degraded at 5% (500 basis points) errors.
pub const SLOT_HEALTH_DEGRADED_BP: u32 = 500;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlacementHealth {
    pub tenant_id: TenantId,
    pub shop_id: i64,
    pub placement_id: i64,
    pub renders: u64,
    pub sdk_errors: u64,
    pub error_rate_bp: u32,
    pub degraded: bool,
}

/// Integer basis points with a saturating multiply, so no denominator can overflow.
pub fn error_rate_bp(renders: u64, errors: u64) -> u32 {
    let total = renders.saturating_add(errors);
    if total == 0 {
        return 0;
    }
    let scaled = u128::from(errors) * 10_000 / u128::from(total);
    u32::try_from(scaled).unwrap_or(10_000)
}

pub fn evaluate(
    tenant_id: TenantId,
    shop_id: i64,
    placement_id: i64,
    renders: u64,
    sdk_errors: u64,
) -> PlacementHealth {
    let total = renders.saturating_add(sdk_errors);
    let rate = error_rate_bp(renders, sdk_errors);
    PlacementHealth {
        tenant_id,
        shop_id,
        placement_id,
        renders,
        sdk_errors,
        error_rate_bp: rate,
        degraded: total >= SLOT_HEALTH_MIN_SAMPLES && rate >= SLOT_HEALTH_DEGRADED_BP,
    }
}

#[derive(Debug, Clone, Deserialize, clickhouse::Row)]
pub struct PlacementCounts {
    pub placement_id: u64,
    pub renders: u64,
    pub errors: u64,
}

/// One row per placement that reported anything in the window. `tenant_id` is binding #1.
pub async fn placement_counts(
    client: &Client,
    tenant_id: TenantId,
    shop_id: i64,
    since: DateTime<Utc>,
) -> anyhow::Result<Vec<PlacementCounts>> {
    let tenant = u64::try_from(tenant_id.as_i64()).context("tenant id must be positive")?;
    let shop = u64::try_from(shop_id).context("shop id must be positive")?;
    let since_text = since.format("%Y-%m-%d %H:%M:%S").to_string();
    let rows = client
        .query(
            "SELECT placement_id, \
               countIf(event_type = 'render') AS renders, \
               countIf(event_type = 'error') AS errors \
             FROM events FINAL \
             WHERE tenant_id = ? AND shop_id = ? AND placement_id > 0 \
               AND event_time >= toDateTime(?) \
             GROUP BY placement_id ORDER BY placement_id",
        )
        .bind(tenant)
        .bind(shop)
        .bind(since_text.as_str())
        .with_setting("max_execution_time", "10")
        .with_setting("max_rows_to_read", "10000000")
        .fetch_all::<PlacementCounts>()
        .await
        .context("query ClickHouse for slot health")?;
    Ok(rows)
}

/// Tenants that own at least one shop, read through `sc_sivt_shops()`: `shops` itself keeps
/// `FORCE ROW LEVEL SECURITY`, so a background worker cannot enumerate tenants without a
/// `SECURITY DEFINER` helper. Slot health is not a sponsor feature — every shop with a placement
/// deserves the alert, not only the shops that already sell sponsored placements.
pub async fn active_tenants(pool: &PgPool) -> anyhow::Result<Vec<TenantId>> {
    let rows: Vec<(i64,)> =
        sqlx::query_as("SELECT DISTINCT tenant_id FROM sc_sivt_shops() ORDER BY tenant_id")
            .fetch_all(pool)
            .await
            .context("load tenants that own a shop")?;
    Ok(rows.into_iter().map(|row| TenantId(row.0)).collect())
}

/// Every shop of every tenant, because a broken placement hurts a merchant who does not (yet) sell
/// sponsored placements just as much.
pub async fn active_shops(pool: &PgPool) -> anyhow::Result<Vec<ShopRow>> {
    let mut all = Vec::new();
    for tenant_id in active_tenants(pool).await? {
        all.extend(shops::list_shops(pool, tenant_id).await?);
    }
    Ok(all)
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct HealthTick {
    pub shops: usize,
    pub placements: usize,
    pub degraded: Vec<PlacementHealth>,
}

impl HealthTick {
    pub fn broken_placement_ids(&self, shop_id: i64) -> Vec<i64> {
        self.degraded
            .iter()
            .filter(|health| health.shop_id == shop_id)
            .map(|health| health.placement_id)
            .collect()
    }
}

/// Evaluates every active shop once and alerts on each degraded placement.
pub async fn slot_health_tick(
    pool: &PgPool,
    client: &Client,
    now: DateTime<Utc>,
) -> anyhow::Result<HealthTick> {
    let since = now - chrono::Duration::minutes(SLOT_HEALTH_WINDOW_MINUTES);
    let shops = active_shops(pool).await?;
    let mut tick = HealthTick::default();

    for shop in shops {
        tick.shops += 1;
        let tenant_id = TenantId(shop.tenant_id);
        let counts = match placement_counts(client, tenant_id, shop.id, since).await {
            Ok(counts) => counts,
            Err(error) => {
                tracing::warn!(shop_id = shop.id, %error, "slot health query failed");
                continue;
            }
        };
        for row in counts {
            let placement_id = match i64::try_from(row.placement_id) {
                Ok(id) => id,
                Err(_) => continue,
            };
            let health = evaluate(tenant_id, shop.id, placement_id, row.renders, row.errors);
            tick.placements += 1;
            if health.degraded {
                tracing::warn!(
                    tenant_id = tenant_id.as_i64(),
                    shop_id = health.shop_id,
                    placement_id = health.placement_id,
                    renders = health.renders,
                    sdk_errors = health.sdk_errors,
                    error_rate_bp = health.error_rate_bp,
                    "slot health degraded: too many SDK errors for this placement"
                );
                sc_telemetry::metrics::slot_health_degraded(
                    tenant_id.as_i64(),
                    health.shop_id,
                    health.placement_id,
                    health.error_rate_bp,
                );
                tick.degraded.push(health);
            }
        }
    }
    Ok(tick)
}

/// The last completed run, so the weekly email can list broken placements without a second scan.
#[derive(Debug, Clone, Default)]
pub struct SlotHealthSnapshot {
    degraded: Vec<PlacementHealth>,
}

impl SlotHealthSnapshot {
    pub fn publish(&mut self, tick: &HealthTick) {
        self.degraded = tick.degraded.clone();
    }

    pub fn broken_placement_ids(&self, shop_id: i64) -> Vec<i64> {
        self.degraded
            .iter()
            .filter(|health| health.shop_id == shop_id)
            .map(|health| health.placement_id)
            .collect()
    }
}

pub async fn run_slot_health_loop(
    pool: PgPool,
    client: Client,
    snapshot: std::sync::Arc<tokio::sync::RwLock<SlotHealthSnapshot>>,
    interval: StdDuration,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                match slot_health_tick(&pool, &client, Utc::now()).await {
                    Ok(tick) => {
                        tracing::info!(
                            shops = tick.shops,
                            placements = tick.placements,
                            degraded = tick.degraded.len(),
                            "slot health run complete"
                        );
                        snapshot.write().await.publish(&tick);
                    }
                    Err(error) => tracing::warn!(%error, "slot health run failed"),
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

    #[test]
    fn ninety_renders_and_ten_errors_is_degraded() {
        let health = evaluate(TenantId(1), 2, 3, 90, 10);
        assert_eq!(health.error_rate_bp, 1_000);
        assert!(health.degraded);
    }

    #[test]
    fn ninety_nine_renders_and_one_error_is_healthy() {
        let health = evaluate(TenantId(1), 2, 3, 99, 1);
        assert_eq!(health.error_rate_bp, 100);
        assert!(!health.degraded);
    }

    #[test]
    fn a_quiet_placement_is_never_judged() {
        let health = evaluate(TenantId(1), 2, 3, 5, 5);
        assert_eq!(health.error_rate_bp, 5_000);
        assert!(
            !health.degraded,
            "five events are below the twenty-event sample floor"
        );
    }

    #[test]
    fn a_placement_at_the_sample_and_rate_boundary_is_degraded() {
        let health = evaluate(TenantId(1), 2, 3, 19, 1);
        assert_eq!(health.error_rate_bp, 500);
        assert!(health.degraded, "20 events at exactly 500 bp is degraded");
    }

    #[test]
    fn an_empty_window_has_no_error_rate() {
        assert_eq!(error_rate_bp(0, 0), 0);
        assert!(!evaluate(TenantId(1), 2, 3, 0, 0).degraded);
    }

    #[test]
    fn the_window_and_thresholds_match_the_documented_contract() {
        assert_eq!(SLOT_HEALTH_WINDOW_MINUTES, 15);
        assert_eq!(SLOT_HEALTH_MIN_SAMPLES, 20);
        assert_eq!(SLOT_HEALTH_DEGRADED_BP, 500);
    }

    #[test]
    fn the_snapshot_reports_only_its_own_shop() {
        let mut snapshot = SlotHealthSnapshot::default();
        let mut tick = HealthTick::default();
        tick.degraded.push(evaluate(TenantId(1), 2, 30, 90, 10));
        tick.degraded.push(evaluate(TenantId(1), 3, 40, 90, 10));
        snapshot.publish(&tick);
        assert_eq!(snapshot.broken_placement_ids(2), vec![30]);
        assert!(snapshot.broken_placement_ids(9).is_empty());
        assert_eq!(tick.broken_placement_ids(3), vec![40]);
    }
}
