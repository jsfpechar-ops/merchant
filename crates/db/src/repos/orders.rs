//! Verified order ingestion and the attribution lifecycle (`docs/RUNTIME-PROTOCOL.md` §5.5).
//!
//! Three invariants shape these functions:
//!
//! 1. **At most once per order.** `UNIQUE (shop_id, external_id)` makes a duplicate
//!    `order:create` delivery a no-op for attribution: the conflicting row keeps its `state`,
//!    `state_version` and `attribution_pending`, so a replayed webhook can never re-bill an order.
//! 2. **Optimistic locking.** Every state change goes through `state_version` and appends a
//!    `state_transitions` row in the same transaction, so history and state commit together.
//! 3. **No worker-wide reads.** `sc-workers` runs under `FORCE ROW LEVEL SECURITY` across tenants
//!    and therefore only ever reads through `sc_pending_orders_for_attribution(p_limit)`.

use crate::begin_tenant_tx;
use crate::repos::write_state_transition;
use anyhow::Context;
use chrono::{DateTime, Utc};
use sc_core::state_machines::{
    AttributionEvent, AttributionState, StateTransitionRecord, TransitionError,
};
use sc_core::TenantId;
use serde_json::Value;
use sqlx::{PgPool, Row};

/// Actor recorded on every attribution transition.
pub const ATTRIBUTION_ACTOR: &str = "worker:attribution";
pub const WEBHOOK_ACTOR: &str = "webhook:shoptet";
pub const ORDERS_ENTITY_TYPE: &str = "order";

/// The helper clamps to this ceiling; asking for more is never honoured.
pub const MAX_PENDING_ORDERS: i32 = 500;

#[derive(Debug, Clone)]
pub struct VerifiedOrderInput {
    pub shop_id: i64,
    pub external_id: String,
    pub revenue_minor: i64,
    pub currency: String,
    pub items_json: Value,
    pub ordered_at: DateTime<Utc>,
}

impl VerifiedOrderInput {
    pub fn new(
        shop_id: i64,
        external_id: impl Into<String>,
        revenue_minor: i64,
        currency: impl Into<String>,
        items_json: Value,
        ordered_at: DateTime<Utc>,
    ) -> Self {
        Self {
            shop_id,
            external_id: external_id.into(),
            revenue_minor,
            currency: currency.into(),
            items_json,
            ordered_at,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PendingOrder {
    pub id: i64,
    pub tenant_id: TenantId,
    pub shop_id: i64,
    pub external_id: String,
    pub revenue_minor: i64,
    pub currency: String,
    pub items_json: Value,
    pub ordered_at: DateTime<Utc>,
    pub state: AttributionState,
    pub state_version: i64,
    pub reversed_at: Option<DateTime<Utc>>,
}

impl PendingOrder {
    /// Ordered product ids from `items_json` (`[{"product_id": "…"}]`).
    ///
    /// Product ids are compared as strings: a variant-level id falls back to its base product the
    /// same way the stock webhook does, so `SKU-1|XL` still matches a click on `SKU-1`.
    pub fn product_ids(&self) -> Vec<String> {
        product_ids_from_items(&self.items_json)
    }
}

pub fn product_ids_from_items(items: &Value) -> Vec<String> {
    let Some(rows) = items.as_array() else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    for row in rows {
        let raw = row
            .get("product_id")
            .or_else(|| row.get("productId"))
            .or_else(|| row.get("code"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        if raw.is_empty() {
            continue;
        }
        let base = raw.split('|').next().unwrap_or(raw).trim().to_string();
        if !base.is_empty() && !ids.contains(&base) {
            ids.push(base);
        }
    }
    ids
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderReversal {
    pub order_id: i64,
    pub previous: AttributionState,
    pub current: AttributionState,
    pub state_version: i64,
    /// `true` when ClickHouse still needs a `reversed = 1` row for the attribution it holds.
    pub attribution_pending: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrderRow {
    pub id: i64,
    pub shop_id: i64,
    pub external_id: String,
    pub revenue_minor: i64,
    pub currency: String,
    pub verified: bool,
    pub items_json: Value,
    pub state: AttributionState,
    pub state_version: i64,
    pub attribution_pending: bool,
    pub reversed_at: Option<DateTime<Utc>>,
}

fn parse_state(raw: &str) -> anyhow::Result<AttributionState> {
    match raw {
        "open" => Ok(AttributionState::Open),
        "attributed" => Ok(AttributionState::Attributed),
        "expired" => Ok(AttributionState::Expired),
        "reversed" => Ok(AttributionState::Reversed),
        other => anyhow::bail!("unknown order attribution state {other:?}"),
    }
}

/// Inserts or refreshes a verified order, returning its id.
///
/// The conflict branch deliberately leaves `state`, `state_version`, `attribution_pending` and
/// `reversed_at` untouched: a duplicate delivery may correct the amount or the line items, but it
/// must never reopen an order for a second attribution or un-reverse a refund.
pub async fn upsert_verified_order(
    pool: &PgPool,
    tenant_id: TenantId,
    input: &VerifiedOrderInput,
) -> anyhow::Result<i64> {
    if input.external_id.trim().is_empty() {
        anyhow::bail!("an order external id is required");
    }
    if input.currency.trim().len() != 3 {
        anyhow::bail!("an order needs a 3-letter ISO-4217 currency");
    }
    let mut tx = begin_tenant_tx(pool, tenant_id).await?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO orders \
         (tenant_id, shop_id, external_id, revenue_minor, currency, verified, items_json, ordered_at) \
         VALUES ($1, $2, $3, $4, $5, TRUE, $6, $7) \
         ON CONFLICT (shop_id, external_id) DO UPDATE \
         SET revenue_minor = EXCLUDED.revenue_minor, \
             currency = EXCLUDED.currency, \
             items_json = EXCLUDED.items_json, \
             ordered_at = EXCLUDED.ordered_at, \
             verified = TRUE \
         RETURNING id",
    )
    .bind(tenant_id.as_i64())
    .bind(input.shop_id)
    .bind(input.external_id.trim())
    .bind(input.revenue_minor)
    .bind(input.currency.trim().to_ascii_uppercase())
    .bind(&input.items_json)
    .bind(input.ordered_at)
    .fetch_one(&mut *tx)
    .await
    .context("upsert the verified order")?;
    tx.commit().await.context("commit the verified order")?;
    Ok(id)
}

/// Records a cancellation or refund for one order.
///
/// An already attributed order moves `attributed -> reversed` through [`AttributionState`] and is
/// re-queued so the worker can write the ClickHouse reversal row. An order that was never
/// attributed, or that already expired, simply stops being attributable: there is no legal
/// `open + ReverseOrder` transition, and inventing one would let a cancelled order claim a click.
pub async fn reverse_verified_order(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    external_id: &str,
    reversed_at: Option<DateTime<Utc>>,
) -> anyhow::Result<Option<OrderReversal>> {
    let external_id = external_id.trim();
    if external_id.is_empty() {
        anyhow::bail!("an order external id is required");
    }
    let at = reversed_at.unwrap_or_else(Utc::now);
    let mut tx = begin_tenant_tx(pool, tenant_id).await?;

    let row = sqlx::query(
        "SELECT id, state, state_version FROM orders \
         WHERE tenant_id = $1 AND shop_id = $2 AND external_id = $3 FOR UPDATE",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(external_id)
    .fetch_optional(&mut *tx)
    .await
    .context("lock the order for reversal")?;

    let Some(row) = row else {
        tx.rollback().await.ok();
        return Ok(None);
    };
    let order_id: i64 = row.try_get("id").context("order id")?;
    let state_version: i64 = row.try_get("state_version").context("state_version")?;
    let previous = parse_state(
        row.try_get::<String, _>("state")
            .context("order state")?
            .as_str(),
    )?;

    let (current, pending, version, event) = match previous {
        AttributionState::Attributed => {
            let next = previous
                .transition(AttributionEvent::ReverseOrder)
                .context("reverse an attributed order")?;
            (
                next,
                true,
                state_version + 1,
                Some(AttributionEvent::ReverseOrder),
            )
        }
        AttributionState::Reversed => (previous, false, state_version, None),
        AttributionState::Open | AttributionState::Expired => {
            (previous, false, state_version, None)
        }
    };

    if event.is_some() {
        sqlx::query(
            "UPDATE orders \
             SET state = $4, state_version = $5, state_changed_at = NOW(), \
                 reversed_at = COALESCE(reversed_at, $6), attribution_pending = TRUE \
             WHERE tenant_id = $1 AND id = $2 AND state_version = $3",
        )
        .bind(tenant_id.as_i64())
        .bind(order_id)
        .bind(state_version)
        .bind(current.as_str())
        .bind(version)
        .bind(at)
        .execute(&mut *tx)
        .await
        .context("move the order to reversed")?;
        let event = event.ok_or_else(|| anyhow::anyhow!("a reversal transition needs an event"))?;
        write_state_transition(
            &mut tx,
            tenant_id,
            &StateTransitionRecord {
                entity_type: ORDERS_ENTITY_TYPE.to_string(),
                entity_id: order_id.to_string(),
                from_state: previous.as_str().to_string(),
                to_state: current.as_str().to_string(),
                event: event.as_str().to_string(),
                actor: WEBHOOK_ACTOR.to_string(),
                reason: Some("order cancelled or refunded".to_string()),
                at,
            },
        )
        .await?;
    } else {
        sqlx::query(
            "UPDATE orders \
             SET reversed_at = COALESCE(reversed_at, $3), attribution_pending = FALSE, \
                 state_changed_at = NOW() \
             WHERE tenant_id = $1 AND id = $2",
        )
        .bind(tenant_id.as_i64())
        .bind(order_id)
        .bind(at)
        .execute(&mut *tx)
        .await
        .context("withdraw the order from attribution")?;
    }

    tx.commit().await.context("commit the order reversal")?;
    Ok(Some(OrderReversal {
        order_id,
        previous,
        current,
        state_version: version,
        attribution_pending: pending,
    }))
}

/// The worker's cross-tenant claim; `orders` is under `FORCE ROW LEVEL SECURITY`.
pub async fn pending_orders_for_attribution(
    pool: &PgPool,
    limit: i32,
) -> anyhow::Result<Vec<PendingOrder>> {
    let limit = limit.clamp(1, MAX_PENDING_ORDERS);
    let rows = sqlx::query(
        "SELECT id, tenant_id, shop_id, external_id, revenue_minor, currency, items_json, \
                ordered_at, state, state_version, reversed_at \
         FROM sc_pending_orders_for_attribution($1)",
    )
    .bind(limit)
    .fetch_all(pool)
    .await
    .context("claim pending orders for attribution")?;

    rows.into_iter()
        .map(|row| -> anyhow::Result<PendingOrder> {
            Ok(PendingOrder {
                id: row.try_get("id")?,
                tenant_id: TenantId(row.try_get::<i64, _>("tenant_id")?),
                shop_id: row.try_get("shop_id")?,
                external_id: row.try_get("external_id")?,
                revenue_minor: row.try_get("revenue_minor")?,
                currency: row.try_get::<String, _>("currency")?.trim().to_string(),
                items_json: row.try_get("items_json")?,
                ordered_at: row.try_get("ordered_at")?,
                state: parse_state(row.try_get::<String, _>("state")?.as_str())?,
                state_version: row.try_get("state_version")?,
                reversed_at: row.try_get("reversed_at")?,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()
        .context("decode pending orders")
}

/// Moves `open -> attributed` (direct or halo) under optimistic locking.
pub async fn mark_attributed(
    pool: &PgPool,
    tenant_id: TenantId,
    order_id: i64,
    expected_version: i64,
    event: AttributionEvent,
    at: DateTime<Utc>,
) -> anyhow::Result<bool> {
    transition_order(
        pool,
        tenant_id,
        order_id,
        expected_version,
        AttributionState::Open,
        event,
        at,
    )
    .await
}

/// Moves `open -> expired` once both attribution windows have closed with no match.
pub async fn mark_expired(
    pool: &PgPool,
    tenant_id: TenantId,
    order_id: i64,
    expected_version: i64,
    at: DateTime<Utc>,
) -> anyhow::Result<bool> {
    transition_order(
        pool,
        tenant_id,
        order_id,
        expected_version,
        AttributionState::Open,
        AttributionEvent::ExpireWindow,
        at,
    )
    .await
}

async fn transition_order(
    pool: &PgPool,
    tenant_id: TenantId,
    order_id: i64,
    expected_version: i64,
    expected_state: AttributionState,
    event: AttributionEvent,
    at: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let next = expected_state
        .transition(event)
        .map_err(|error: TransitionError| {
            anyhow::anyhow!("illegal order transition {} + {}", error.from, error.event)
        })?;
    let mut tx = begin_tenant_tx(pool, tenant_id).await?;
    let updated = sqlx::query(
        "UPDATE orders \
         SET state = $5, state_version = state_version + 1, state_changed_at = NOW(), \
             attribution_pending = FALSE \
         WHERE tenant_id = $1 AND id = $2 AND state = $3 AND state_version = $4",
    )
    .bind(tenant_id.as_i64())
    .bind(order_id)
    .bind(expected_state.as_str())
    .bind(expected_version)
    .bind(next.as_str())
    .execute(&mut *tx)
    .await
    .context("apply the order attribution transition")?;

    if updated.rows_affected() == 0 {
        tx.rollback().await.ok();
        return Ok(false);
    }

    write_state_transition(
        &mut tx,
        tenant_id,
        &StateTransitionRecord {
            entity_type: ORDERS_ENTITY_TYPE.to_string(),
            entity_id: order_id.to_string(),
            from_state: expected_state.as_str().to_string(),
            to_state: next.as_str().to_string(),
            event: event.as_str().to_string(),
            actor: ATTRIBUTION_ACTOR.to_string(),
            reason: None,
            at,
        },
    )
    .await?;
    tx.commit().await.context("commit the order transition")?;
    Ok(true)
}

/// Clears the pending flag without changing state, for orders that need no further ClickHouse
/// work (an already expired or reversed order that kept the flag set).
pub async fn clear_attribution_pending(
    pool: &PgPool,
    tenant_id: TenantId,
    order_id: i64,
) -> anyhow::Result<()> {
    let mut tx = begin_tenant_tx(pool, tenant_id).await?;
    sqlx::query("UPDATE orders SET attribution_pending = FALSE WHERE tenant_id = $1 AND id = $2")
        .bind(tenant_id.as_i64())
        .bind(order_id)
        .execute(&mut *tx)
        .await
        .context("clear the order attribution flag")?;
    tx.commit().await.context("commit the cleared flag")?;
    Ok(())
}

/// Tenant-scoped read used by the API and the live repo coverage test.
impl OrderRow {
    /// Ordered product ids from `items_json`, normalized to the base product.
    pub fn product_ids(&self) -> Vec<String> {
        product_ids_from_items(&self.items_json)
    }
}

pub async fn get_order(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    external_id: &str,
) -> anyhow::Result<Option<OrderRow>> {
    let mut tx = begin_tenant_tx(pool, tenant_id).await?;
    let row = sqlx::query(
        "SELECT id, shop_id, external_id, revenue_minor, currency, verified, items_json, state, \
                state_version, attribution_pending, reversed_at \
         FROM orders WHERE tenant_id = $1 AND shop_id = $2 AND external_id = $3",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(external_id.trim())
    .fetch_optional(&mut *tx)
    .await
    .context("read the order")?;
    tx.commit().await.ok();

    let Some(row) = row else {
        return Ok(None);
    };
    Ok(Some(OrderRow {
        id: row.try_get("id")?,
        shop_id: row.try_get("shop_id")?,
        external_id: row.try_get("external_id")?,
        revenue_minor: row.try_get("revenue_minor")?,
        currency: row.try_get::<String, _>("currency")?.trim().to_string(),
        verified: row.try_get("verified")?,
        items_json: row.try_get("items_json")?,
        state: parse_state(row.try_get::<String, _>("state")?.as_str())?,
        state_version: row.try_get("state_version")?,
        attribution_pending: row.try_get("attribution_pending")?,
        reversed_at: row.try_get("reversed_at")?,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn item_product_ids_normalize_variants_and_skip_junk() {
        let items = json!([
            { "product_id": "SKU-1|XL" },
            { "productId": " SKU-2 " },
            { "code": "SKU-1" },
            { "product_id": "" },
            { "sku": "ignored-without-a-known-field" },
            "not-an-object",
        ]);
        assert_eq!(
            product_ids_from_items(&items),
            vec!["SKU-1".to_string(), "SKU-2".to_string()]
        );
        assert!(product_ids_from_items(&json!({})).is_empty());
        assert!(product_ids_from_items(&json!(null)).is_empty());
    }

    #[test]
    fn order_states_round_trip_through_their_database_spelling() {
        for state in [
            AttributionState::Open,
            AttributionState::Attributed,
            AttributionState::Expired,
            AttributionState::Reversed,
        ] {
            assert_eq!(parse_state(state.as_str()).expect("known state"), state);
        }
        assert!(parse_state("refunded").is_err());
    }
}

/// A `POST /v1/orders` target: the tenant behind a public shop id, plus the feed's optional HMAC key.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct WebEmbedOrderTarget {
    pub tenant_id: i64,
    pub shop_id: i64,
    pub currency: String,
    pub encrypted_hmac_key: Option<Vec<u8>>,
}

/// Resolves a web-embed shop before RLS can apply (`SECURITY DEFINER`).
///
/// Only `web_embed` shops resolve: a Shoptet or Shopify order must arrive through that platform's
/// own webhook, never through the generic endpoint.
pub async fn resolve_web_embed_order_target(
    pool: &PgPool,
    shop_id: i64,
) -> anyhow::Result<Option<WebEmbedOrderTarget>> {
    let row = sqlx::query_as::<_, WebEmbedOrderTarget>(
        "SELECT tenant_id, shop_id, currency, encrypted_hmac_key \
         FROM sc_resolve_web_embed_order_target($1)",
    )
    .bind(shop_id)
    .fetch_optional(pool)
    .await
    .context("resolve the web-embed order target")?;
    Ok(row)
}

/// True when `origin` (a serialized `scheme://host[:port]`) belongs to a registered
/// `shop_domains` entry of this shop. Comparison is exact on the host, so
/// `https://shop.example.cz.evil.test` never matches `shop.example.cz`.
pub async fn shop_domain_matches(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    origin: &str,
) -> anyhow::Result<bool> {
    let Some(host) = host_of(origin) else {
        return Ok(false);
    };
    let (primary, alternate) = domain_variants(&host);
    let mut tx = begin_tenant_tx(pool, tenant_id).await?;
    let found: Option<i64> = sqlx::query_scalar(
        "SELECT 1::BIGINT FROM shop_domains \
         WHERE tenant_id = $1 AND shop_id = $2 \
           AND (LOWER(domain) = $3 OR LOWER(domain) = $4) LIMIT 1",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(&primary)
    .bind(&alternate)
    .fetch_optional(&mut *tx)
    .await
    .context("match a registered shop domain")?;
    tx.commit().await.context("commit shop domain match")?;
    Ok(found.is_some())
}

/// Returns `(host, alternate)` so `www.example.cz` and `example.cz` match symmetrically without
/// ever matching arbitrary subdomains or suffix-spoofed hosts.
fn domain_variants(host: &str) -> (String, String) {
    let alternate = match host.strip_prefix("www.") {
        Some(apex) if !apex.is_empty() && apex.contains('.') => apex.to_string(),
        _ => format!("www.{host}"),
    };
    (host.to_string(), alternate)
}

/// The bare lower-cased host of a serialized origin, or `None` when it is not a plain
/// `http(s)://host[:port]` value.
pub fn host_of(origin: &str) -> Option<String> {
    let rest = origin
        .strip_prefix("https://")
        .or_else(|| origin.strip_prefix("http://"))?;
    let host = rest.split('/').next()?;
    let host = match host.rsplit_once(':') {
        Some((name, port)) if port.chars().all(|c| c.is_ascii_digit()) && !port.is_empty() => name,
        _ => host,
    };
    let host = host.trim().to_ascii_lowercase();
    if host.is_empty() || host.contains('@') || !host.contains('.') {
        return None;
    }
    Some(host)
}

/// Stores an order that the site reported itself (`verified = FALSE`).
///
/// It is never billed as a verified CPA: `attribution_pending` stays `FALSE` and the attribution
/// sweep only ever reads verified orders. A duplicate delivery refreshes the amount but never
/// upgrades an order a signature later proves.
pub async fn upsert_reported_order(
    pool: &PgPool,
    tenant_id: TenantId,
    input: &VerifiedOrderInput,
) -> anyhow::Result<i64> {
    if input.external_id.trim().is_empty() {
        anyhow::bail!("an order external id is required");
    }
    if input.currency.trim().len() != 3 {
        anyhow::bail!("an order needs a 3-letter ISO-4217 currency");
    }
    let mut tx = begin_tenant_tx(pool, tenant_id).await?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO orders \
         (tenant_id, shop_id, external_id, revenue_minor, currency, verified, items_json, ordered_at) \
         VALUES ($1, $2, $3, $4, $5, FALSE, $6, $7) \
         ON CONFLICT (shop_id, external_id) DO UPDATE \
         SET revenue_minor = EXCLUDED.revenue_minor, \
             items_json = EXCLUDED.items_json \
         WHERE orders.verified = FALSE \
         RETURNING id",
    )
    .bind(tenant_id.as_i64())
    .bind(input.shop_id)
    .bind(input.external_id.trim())
    .bind(input.revenue_minor)
    .bind(input.currency.trim().to_ascii_uppercase())
    .bind(&input.items_json)
    .bind(input.ordered_at)
    .fetch_one(&mut *tx)
    .await
    .context("upsert the site-reported order")?;
    tx.commit().await.context("commit the reported order")?;
    Ok(id)
}

#[cfg(test)]
mod reported_order_tests {
    use super::*;

    #[test]
    fn origins_map_to_their_bare_host() {
        assert_eq!(
            host_of("https://shop.example.cz").as_deref(),
            Some("shop.example.cz")
        );
        assert_eq!(
            host_of("https://Shop.Example.CZ:8443/x").as_deref(),
            Some("shop.example.cz")
        );
        assert_eq!(host_of("http://localhost:3000").as_deref(), None);
        assert_eq!(host_of("https://user@shop.example.cz").as_deref(), None);
        assert_eq!(host_of("ftp://shop.example.cz").as_deref(), None);
        assert_eq!(host_of("null").as_deref(), None);
        assert_eq!(host_of("").as_deref(), None);
    }

    #[test]
    fn domain_variants_handle_www_symmetrically_without_broadening_match() {
        assert_eq!(
            domain_variants("shop.example.cz"),
            (
                "shop.example.cz".to_string(),
                "www.shop.example.cz".to_string()
            )
        );
        assert_eq!(
            domain_variants("www.shop.example.cz"),
            (
                "www.shop.example.cz".to_string(),
                "shop.example.cz".to_string()
            )
        );
        assert_eq!(
            domain_variants("shop.example.cz.evil.test"),
            (
                "shop.example.cz.evil.test".to_string(),
                "www.shop.example.cz.evil.test".to_string()
            )
        );
    }

    #[test]
    fn an_origin_suffix_cannot_impersonate_a_registered_domain() {
        // The host is compared exactly, so these never match `shop.example.cz`.
        for hostile in [
            "https://shop.example.cz.evil.test",
            "https://evil.test/shop.example.cz",
            "https://shop.example.cz@evil.test",
        ] {
            let host = host_of(hostile);
            assert_ne!(host.as_deref(), Some("shop.example.cz"), "{hostile}");
        }
    }
}
