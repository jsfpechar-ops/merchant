//! Worker-side outbox claim and catalog-feed scheduling.
//!
//! `outbox`, `shops` and `catalog_feeds` are all `FORCE ROW LEVEL SECURITY`, so this module only
//! ever talks to the `SECURITY DEFINER` helpers from migration `0007`: they evaluate the debounce
//! deadline and the nightly stagger inside Postgres, which keeps the coalescing window crash-safe
//! (a worker restart loses nothing because no timer ever lived in memory).

use anyhow::Context;
use sc_core::{Platform, Shop, TenantId};
use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};
use std::time::Duration;
use uuid::Uuid;

pub const PUBLISH_TOPIC: &str = "publishes.v1.requested";
pub const CATALOG_DIRTY_TOPIC: &str = "catalog.v1.dirty";
pub const OUTBOX_CLAIM_LIMIT: i64 = 100;
pub const DUE_FEED_LIMIT: i64 = 25;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ClaimedOutboxRow {
    pub id: Uuid,
    pub tenant_id: i64,
    pub topic: String,
    pub idempotency_key: String,
    pub payload: Value,
}

impl ClaimedOutboxRow {
    pub fn shop_id(&self) -> Option<i64> {
        self.payload.get("shop_id").and_then(Value::as_i64)
    }

    pub fn is_publish_request(&self) -> bool {
        self.topic == PUBLISH_TOPIC
    }

    pub fn is_catalog_dirty(&self) -> bool {
        self.topic == CATALOG_DIRTY_TOPIC
    }
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct DueCatalogFeed {
    pub tenant_id: i64,
    pub shop_id: i64,
    pub platform: String,
    pub time_zone: String,
    pub currency: String,
}

impl DueCatalogFeed {
    pub fn shop(&self) -> anyhow::Result<Shop> {
        Ok(Shop {
            id: self.shop_id,
            tenant_id: TenantId(self.tenant_id),
            platform: parse_platform(&self.platform)?,
            time_zone: self.time_zone.clone(),
            currency: self.currency.trim().to_string(),
        })
    }
}

/// Maps the stored `shops.platform` text onto the platform-neutral enum.
pub fn parse_platform(raw: &str) -> anyhow::Result<Platform> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "shoptet" => Ok(Platform::Shoptet),
        "shopify" => Ok(Platform::Shopify),
        "web-embed" | "web_embed" | "webembed" => Ok(Platform::WebEmbed),
        other => anyhow::bail!("unsupported shop platform {other}"),
    }
}

fn seconds_to_interval(seconds: Duration) -> String {
    format!("{} seconds", seconds.as_secs())
}

/// Claims due rows with `FOR UPDATE SKIP LOCKED`; the caller must hold the transaction until every
/// claimed row is durably handled, then mark the rows and commit.
pub async fn claim_due_rows(
    tx: &mut Transaction<'_, Postgres>,
    publish_debounce: Duration,
    catalog_debounce: Duration,
    limit: i64,
) -> anyhow::Result<Vec<ClaimedOutboxRow>> {
    sqlx::query_as::<_, ClaimedOutboxRow>(
        "SELECT id, tenant_id, topic, idempotency_key, payload \
         FROM sc_claim_outbox_rows($1::interval, $2::interval, $3::INTEGER)",
    )
    .bind(seconds_to_interval(publish_debounce))
    .bind(seconds_to_interval(catalog_debounce))
    .bind(limit)
    .fetch_all(&mut **tx)
    .await
    .context("claim due outbox rows")
}

pub async fn mark_published(
    tx: &mut Transaction<'_, Postgres>,
    row_id: Uuid,
) -> anyhow::Result<()> {
    sqlx::query_scalar::<_, i32>("SELECT sc_mark_outbox_published($1)")
        .bind(row_id)
        .fetch_one(&mut **tx)
        .await
        .context("mark outbox row published")?;
    Ok(())
}

/// Marks every waiting `catalog.v1.dirty` row for one shop published, so a manual edit or a
/// coerced batch absorbs the pending stock timer instead of publishing twice.
pub async fn absorb_catalog_dirty(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: TenantId,
    shop_id: i64,
) -> anyhow::Result<()> {
    sqlx::query_scalar::<_, i32>("SELECT sc_absorb_catalog_dirty($1, $2)")
        .bind(tenant_id.as_i64())
        .bind(shop_id)
        .fetch_one(&mut **tx)
        .await
        .context("absorb pending catalog dirty rows")?;
    Ok(())
}

/// Feed-bearing shops that are due for a nightly refresh, already staggered by shop id.
pub async fn due_catalog_feeds(
    pool: &PgPool,
    older_than: Duration,
    limit: i64,
) -> anyhow::Result<Vec<DueCatalogFeed>> {
    sqlx::query_as::<_, DueCatalogFeed>(
        "SELECT tenant_id, shop_id, platform, time_zone, currency \
         FROM sc_due_catalog_feeds($1::interval, $2::INTEGER)",
    )
    .bind(seconds_to_interval(older_than))
    .bind(limit)
    .fetch_all(pool)
    .await
    .context("list due catalog feeds")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topics_are_stable() {
        assert_eq!(PUBLISH_TOPIC, "publishes.v1.requested");
        assert_eq!(CATALOG_DIRTY_TOPIC, "catalog.v1.dirty");
        const { assert!(OUTBOX_CLAIM_LIMIT <= 100) };
    }

    #[test]
    fn platform_text_round_trips_and_rejects_unknown_values() {
        assert_eq!(parse_platform("shoptet").ok(), Some(Platform::Shoptet));
        assert_eq!(parse_platform(" Shopify ").ok(), Some(Platform::Shopify));
        assert_eq!(parse_platform("web-embed").ok(), Some(Platform::WebEmbed));
        assert_eq!(parse_platform("web_embed").ok(), Some(Platform::WebEmbed));
        assert!(parse_platform("magento").is_err());
    }

    #[test]
    fn claimed_rows_classify_by_topic() {
        let row = ClaimedOutboxRow {
            id: Uuid::now_v7(),
            tenant_id: 3,
            topic: CATALOG_DIRTY_TOPIC.to_string(),
            idempotency_key: "catalog_dirty:9:17".to_string(),
            payload: serde_json::json!({ "shop_id": 9 }),
        };
        assert!(row.is_catalog_dirty());
        assert!(!row.is_publish_request());
        assert_eq!(row.shop_id(), Some(9));
    }

    #[test]
    fn a_due_feed_becomes_a_platform_neutral_shop() {
        let feed = DueCatalogFeed {
            tenant_id: 4,
            shop_id: 77,
            platform: " shoptet ".to_string(),
            time_zone: "Europe/Prague".to_string(),
            currency: "CZK ".to_string(),
        };
        let shop = feed.shop().expect("shop");
        assert_eq!(shop.id, 77);
        assert_eq!(shop.tenant_id, TenantId(4));
        assert_eq!(shop.platform, Platform::Shoptet);
        assert_eq!(shop.currency, "CZK");
    }

    #[test]
    fn intervals_are_rendered_without_floats() {
        assert_eq!(
            seconds_to_interval(Duration::from_secs(30)),
            "30 seconds".to_string()
        );
    }
}
