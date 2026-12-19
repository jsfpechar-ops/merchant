//! The 1-minute pacing loop (`docs/AD-SERVING.md` §1).
//!
//! Guaranteed (`tier = 2`) line items with an overall goal get a published `pacing`
//! probability. The loop only ever moves it; the browser still decides locally.

use anyhow::Context;
use chrono::{DateTime, Utc};
use clickhouse::Client;
use sc_core::state_machines::CampaignEvent;
use sc_core::TenantId;
use serde_json::json;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::watch;

/// A change smaller than this is not worth a new setup version.
pub const PACING_THRESHOLD: f32 = 0.05;
pub const GUARANTEED_TIER: i16 = 2;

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
) {
    let mut debounce = PublishDebounce::default();
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                match pacing_tick(&pool, &client, &mut debounce).await {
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
}
