//! Attribution loop: verified orders -> confirmed clicks (7d) / consented viewables (1d).
//!
//! The loop is a pure orchestration layer. Matching lives in `sc_analytics::attribution`, state
//! transitions in `sc_db::repos::orders`, and the ordering rule is the important one:
//!
//! 1. claim pending orders through the cross-tenant `sc_pending_orders_for_attribution` helper
//!    (`orders` is under `FORCE ROW LEVEL SECURITY`, so a direct read returns nothing);
//! 2. write the ClickHouse rows first (they are the record of what was attributed and are
//!    idempotent through `ReplacingMergeTree(version)`), then move the order's state in Postgres;
//! 3. never hold a Postgres transaction across a ClickHouse call — every repository function owns
//!    its own short transaction.

use anyhow::Context;
use chrono::{DateTime, Utc};
use clickhouse::Client;
use sc_analytics::attribution::{self, OrderFacts};
use sc_core::state_machines::{AttributionEvent, AttributionState};
use sc_db::repos::orders::{self, PendingOrder};
use sqlx::PgPool;
use std::time::Duration;
use tokio::sync::watch;

/// Orders claimed per pass; small enough to keep one pass inside a minute.
pub const ATTRIBUTION_BATCH: i32 = 200;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AttributionReport {
    pub claimed: usize,
    pub attributed: usize,
    pub reversed: usize,
    pub expired: usize,
    pub skipped: usize,
}

impl AttributionReport {
    pub fn skipped(&self) -> usize {
        self.skipped
    }
}

/// The matcher's view of one pending order.
pub fn facts_for(order: &PendingOrder) -> anyhow::Result<OrderFacts> {
    Ok(OrderFacts {
        tenant_id: order.tenant_id.as_i64(),
        shop_id: order.shop_id,
        order_id: order.external_id.clone(),
        revenue_minor: order.revenue_minor,
        currency: order.currency.clone(),
        product_ids: order.product_ids(),
        ordered_at: order.ordered_at,
        version: u64::try_from(order.state_version)
            .context("state_version must be non-negative")?,
    })
}

/// One attribution pass over the shop's pending orders.
pub async fn attribute_once(
    pool: &PgPool,
    client: &Client,
    now: DateTime<Utc>,
) -> anyhow::Result<AttributionReport> {
    let pending = orders::pending_orders_for_attribution(pool, ATTRIBUTION_BATCH).await?;
    let mut report = AttributionReport {
        claimed: pending.len(),
        ..AttributionReport::default()
    };

    for order in &pending {
        let facts = facts_for(order)?;
        match order.state {
            AttributionState::Reversed => {
                if reverse_attribution(pool, client, order, &facts).await? {
                    report.reversed += 1;
                } else {
                    report.skipped += 1;
                }
            }
            AttributionState::Open => {
                if attribute_open_order(pool, client, order, &facts, now).await? {
                    report.attributed += 1;
                } else if attribution::windows_expired(&facts, now) {
                    if orders::mark_expired(
                        pool,
                        order.tenant_id,
                        order.id,
                        order.state_version,
                        now,
                    )
                    .await?
                    {
                        report.expired += 1;
                    } else {
                        report.skipped += 1;
                    }
                } else {
                    report.skipped += 1;
                }
            }
            AttributionState::Attributed | AttributionState::Expired => {
                orders::clear_attribution_pending(pool, order.tenant_id, order.id).await?;
                report.skipped += 1;
            }
        }
    }

    Ok(report)
}

async fn attribute_open_order(
    pool: &PgPool,
    client: &Client,
    order: &PendingOrder,
    facts: &OrderFacts,
    now: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let click = attribution::find_click_match(client, facts).await?;
    let view = attribution::find_view_match(client, facts).await?;
    if click.is_none() && view.is_none() {
        return Ok(false);
    }
    let mut hits = Vec::new();
    let same_product = click
        .as_ref()
        .map(|hit| hit.match_kind == attribution::MATCH_SAME_PRODUCT)
        .or_else(|| {
            view.as_ref()
                .map(|hit| hit.match_kind == attribution::MATCH_SAME_PRODUCT)
        })
        .unwrap_or(false);
    hits.extend(click);
    hits.extend(view);

    let rows = attribution::attribution_rows(facts, &hits)?;
    attribution::write_rows(client, &rows).await?;

    let moved = orders::mark_attributed(
        pool,
        order.tenant_id,
        order.id,
        order.state_version,
        AttributionEvent::for_match(same_product),
        now,
    )
    .await?;
    if !moved {
        tracing::warn!(
            order = %order.external_id,
            expected_version = order.state_version,
            "the order moved while it was being attributed; the ClickHouse rows stay idempotent"
        );
    }
    Ok(true)
}

async fn reverse_attribution(
    pool: &PgPool,
    client: &Client,
    order: &PendingOrder,
    facts: &OrderFacts,
) -> anyhow::Result<bool> {
    let existing = attribution::existing_attribution_rows(client, facts).await?;
    if existing.is_empty() {
        // Nothing was attributed (the order was cancelled before a match): nothing to reverse.
        orders::clear_attribution_pending(pool, order.tenant_id, order.id).await?;
        return Ok(false);
    }
    let rows = attribution::reversal_rows(facts, &existing);
    attribution::write_rows(client, &rows).await?;
    orders::clear_attribution_pending(pool, order.tenant_id, order.id).await?;
    let models: Vec<&str> = rows.iter().map(|row| row.model.as_str()).collect();
    tracing::info!(order = %order.external_id, models = ?models, "order attribution reversed");
    Ok(true)
}

/// Attribution tick used by the long-running loop, so tests can drive one pass at a time.
pub async fn attribution_tick(pool: &PgPool, client: &Client) -> anyhow::Result<AttributionReport> {
    attribute_once(pool, client, Utc::now()).await
}

pub async fn run_attribution_loop(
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
                match attribution_tick(&pool, &client).await {
                    Ok(report) => {
                        if report.claimed > 0 {
                            tracing::info!(
                                claimed = report.claimed,
                                attributed = report.attributed,
                                reversed = report.reversed,
                                expired = report.expired,
                                skipped = report.skipped(),
                                "attribution tick complete"
                            );
                        }
                    }
                    Err(error) => tracing::error!(%error, "attribution tick failed"),
                }
            }
            result = shutdown.changed() => {
                if result.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
    }
    tracing::info!("attribution loop stopped");
}

#[cfg(test)]
mod tests {
    use super::*;
    use sc_analytics::attribution::{CLICK_WINDOW_SECONDS, MODEL_CLICK_7D, MODEL_VIEW_1D};
    use sc_core::TenantId;
    use serde_json::json;

    fn pending(state: AttributionState) -> PendingOrder {
        PendingOrder {
            id: 7,
            tenant_id: TenantId(9),
            shop_id: 41,
            external_id: "2026001234".to_string(),
            revenue_minor: 129_950,
            currency: "CZK".to_string(),
            items_json: json!([
                { "product_id": "SKU-1|XL", "quantity": 2, "price_minor": 59_975 },
            ]),
            ordered_at: Utc::now(),
            state,
            state_version: 3,
            reversed_at: None,
        }
    }

    #[test]
    fn facts_carry_base_product_ids_and_the_postgres_version() {
        let facts = facts_for(&pending(AttributionState::Open)).expect("facts");
        assert_eq!(facts.tenant_id, 9);
        assert_eq!(facts.shop_id, 41);
        assert_eq!(facts.order_id, "2026001234");
        assert_eq!(facts.product_ids, vec!["SKU-1".to_string()]);
        assert_eq!(facts.version, 3);
        assert_eq!(facts.revenue_minor, 129_950);
    }

    #[test]
    fn model_and_window_constants_stay_aligned_with_the_protocol() {
        assert_eq!(MODEL_CLICK_7D, "click_7d");
        assert_eq!(MODEL_VIEW_1D, "view_1d");
        assert_eq!(CLICK_WINDOW_SECONDS, 7 * 24 * 60 * 60);
        assert_eq!(ATTRIBUTION_BATCH, 200);
    }
}
