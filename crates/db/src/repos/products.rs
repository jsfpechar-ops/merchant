//! Tenant-scoped catalog products, the O(1) advertised-SKU filter and feed state.
//!
//! Everything here repeats `tenant_id = $1` and runs inside [`crate::begin_tenant_tx`], except
//! [`resolve_webhook_target`] which must resolve a shop from an external id *before* any tenant
//! is known and therefore goes through the `SECURITY DEFINER` helper from migration `0006`.

use anyhow::Context;
use sc_core::TenantId;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

pub const CATALOG_DIRTY_TOPIC: &str = "catalog.v1.dirty";

#[derive(Debug, Clone)]
pub struct UpsertProduct {
    pub shop_id: i64,
    pub ext_id: String,
    pub lang: String,
    pub title: String,
    pub url: String,
    pub image_url: Option<String>,
    pub price_minor: i64,
    /// Must be `None` unless the platform explicitly supplied an EU Omnibus-compliant reference
    /// price strictly greater than `price_minor`.
    pub was_price_minor: Option<i64>,
    pub currency: String,
    pub in_stock: bool,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct WebhookTarget {
    pub tenant_id: i64,
    pub shop_id: i64,
    pub currency: String,
    pub time_zone: String,
    pub encrypted_hmac_key: Option<Vec<u8>>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ProductRow {
    pub tenant_id: i64,
    pub shop_id: i64,
    pub ext_id: String,
    pub lang: String,
    pub title: String,
    pub url: String,
    pub image_url: Option<String>,
    pub price_minor: i64,
    pub was_price_minor: Option<i64>,
    pub currency: String,
    pub in_stock: bool,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct AdvertisedProductRow {
    pub tenant_id: i64,
    pub shop_id: i64,
    pub ext_id: String,
    pub line_item_id: i64,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct CatalogFeedRow {
    pub shop_id: i64,
    pub tenant_id: i64,
    pub feed_url: String,
    pub lang: String,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub encrypted_hmac_key: Option<Vec<u8>>,
    pub last_synced_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Per-feed refresh cadence in seconds (3600..=86400); the sweep honours it via
    /// `sc_due_catalog_feeds`.
    pub refresh_interval_secs: i32,
    /// `auto` | `shoptet` | `google_merchant` | `heureka` | `zbozi`.
    pub feed_format: String,
}

/// Splits `"<guid>|<variant>"` into the base product id; plain ids pass through unchanged.
pub fn base_ext_id(ext_id: &str) -> &str {
    ext_id.split('|').next().unwrap_or(ext_id)
}

/// Resolves a platform webhook to its tenant before RLS can apply.
pub async fn resolve_webhook_target(
    pool: &PgPool,
    platform: &str,
    external_id: &str,
) -> anyhow::Result<Option<WebhookTarget>> {
    let row = sqlx::query_as::<_, WebhookTarget>(
        "SELECT tenant_id, shop_id, currency, time_zone, encrypted_hmac_key \
         FROM sc_resolve_shop_webhook_target($1, $2)",
    )
    .bind(platform)
    .bind(external_id)
    .fetch_optional(pool)
    .await
    .context("resolve shop webhook target")?;
    Ok(row)
}

/// Checks `advertised_products`, updates `products.in_stock` when it changed and enqueues one
/// bucketed `catalog.v1.dirty` row. Returns `true` only when a dirty signal was enqueued.
pub async fn apply_webhook_stock_delta(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    ext_id: &str,
    in_stock: bool,
    debounce_bucket_secs: i64,
) -> anyhow::Result<bool> {
    if debounce_bucket_secs <= 0 {
        anyhow::bail!("the debounce bucket must be a positive number of seconds");
    }
    let base = base_ext_id(ext_id).to_string();
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;

    let advertised: Option<i64> = sqlx::query_scalar(
        "SELECT 1::BIGINT FROM advertised_products \
         WHERE tenant_id = $1 AND shop_id = $2 AND ext_id IN ($3, $4) LIMIT 1",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(ext_id)
    .bind(&base)
    .fetch_optional(&mut *tx)
    .await
    .context("check advertised product")?;

    if advertised.is_none() {
        tx.commit().await.context("commit ignored webhook")?;
        return Ok(false);
    }

    let changed = sqlx::query(
        "UPDATE products SET in_stock = $4, updated_at = NOW() \
         WHERE tenant_id = $1 AND shop_id = $2 AND ext_id IN ($3, $5) \
         AND in_stock IS DISTINCT FROM $4",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(ext_id)
    .bind(in_stock)
    .bind(&base)
    .execute(&mut *tx)
    .await
    .context("apply stock delta")?
    .rows_affected();

    if changed == 0 {
        tx.commit().await.context("commit unchanged webhook")?;
        return Ok(false);
    }

    let bucket = chrono::Utc::now().timestamp() / debounce_bucket_secs;
    let inserted = sqlx::query(
        "INSERT INTO outbox (id, tenant_id, topic, idempotency_key, payload) \
         VALUES ($1, $2, $3, $4, $5) ON CONFLICT (idempotency_key) DO NOTHING",
    )
    .bind(Uuid::now_v7())
    .bind(tenant_id.as_i64())
    .bind(CATALOG_DIRTY_TOPIC)
    .bind(format!("catalog_dirty:{shop_id}:{bucket}"))
    .bind(json!({
        "tenant_id": tenant_id.as_i64(),
        "shop_id": shop_id,
        "ext_id": ext_id,
        "in_stock": in_stock,
        "bucket": bucket,
    }))
    .execute(&mut *tx)
    .await
    .context("enqueue catalog dirty signal")?
    .rows_affected();

    tx.commit().await.context("commit webhook stock delta")?;
    Ok(inserted > 0 || changed > 0)
}

/// Enqueues one bucketed `catalog.v1.dirty` row with `needs_price_refresh` for a price webhook.
///
/// The `was_price_minor` of a variant price change is never trusted: `04b` re-reads the single
/// feed item instead of copying a possibly stale reference price into the storefront payload.
pub async fn enqueue_price_refresh(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    ext_id: &str,
    debounce_bucket_secs: i64,
) -> anyhow::Result<bool> {
    if debounce_bucket_secs <= 0 {
        anyhow::bail!("the debounce bucket must be a positive number of seconds");
    }
    let base = base_ext_id(ext_id).to_string();
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;

    let advertised: Option<i64> = sqlx::query_scalar(
        "SELECT 1::BIGINT FROM advertised_products \
         WHERE tenant_id = $1 AND shop_id = $2 AND ext_id IN ($3, $4) LIMIT 1",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(ext_id)
    .bind(&base)
    .fetch_optional(&mut *tx)
    .await
    .context("check advertised product for a price refresh")?;

    if advertised.is_none() {
        tx.commit().await.context("commit ignored price webhook")?;
        return Ok(false);
    }

    let bucket = chrono::Utc::now().timestamp() / debounce_bucket_secs;
    // Upgrade an existing stock-only dirty row in the same 30s bucket so a coalesced price
    // webhook is never silently dropped.
    let updated = sqlx::query(
        "INSERT INTO outbox (id, tenant_id, topic, idempotency_key, payload) \
         VALUES ($1, $2, $3, $4, $5) \
         ON CONFLICT (idempotency_key) DO UPDATE \
         SET payload = jsonb_set(outbox.payload, '{needs_price_refresh}', 'true'::jsonb, true) \
         WHERE COALESCE((outbox.payload ->> 'needs_price_refresh')::BOOLEAN, FALSE) = FALSE",
    )
    .bind(Uuid::now_v7())
    .bind(tenant_id.as_i64())
    .bind(CATALOG_DIRTY_TOPIC)
    .bind(format!("catalog_dirty:{shop_id}:{bucket}"))
    .bind(json!({
        "tenant_id": tenant_id.as_i64(),
        "shop_id": shop_id,
        "ext_id": ext_id,
        "needs_price_refresh": true,
        "bucket": bucket,
    }))
    .execute(&mut *tx)
    .await
    .context("enqueue catalog price refresh")?
    .rows_affected();

    tx.commit().await.context("commit price refresh signal")?;
    Ok(updated > 0)
}

/// Upserts parsed feed items in batches and reports how many changed.
pub async fn upsert_products_batch(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    lang: &str,
    items: &[UpsertProduct],
    mark_missing_out_of_stock: bool,
) -> anyhow::Result<sc_core::SyncReport> {
    let mut report = sc_core::SyncReport::default();
    if items.is_empty() {
        return Ok(report);
    }

    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    for item in items {
        if item.shop_id != shop_id {
            anyhow::bail!("every product in a batch must belong to shop {shop_id}");
        }
        if item.price_minor < 0 {
            anyhow::bail!("price cannot be negative");
        }
        let was_price = item
            .was_price_minor
            .filter(|reference| *reference > item.price_minor);

        let affected = sqlx::query(
            "INSERT INTO products \
             (tenant_id, shop_id, ext_id, lang, title, url, image_url, price_minor, \
              was_price_minor, currency, in_stock, updated_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, NOW()) \
             ON CONFLICT (shop_id, ext_id, lang) DO UPDATE SET \
               title = EXCLUDED.title, url = EXCLUDED.url, image_url = EXCLUDED.image_url, \
               price_minor = EXCLUDED.price_minor, was_price_minor = EXCLUDED.was_price_minor, \
               currency = EXCLUDED.currency, in_stock = EXCLUDED.in_stock, updated_at = NOW() \
             WHERE products.title IS DISTINCT FROM EXCLUDED.title \
                OR products.price_minor IS DISTINCT FROM EXCLUDED.price_minor \
                OR products.in_stock IS DISTINCT FROM EXCLUDED.in_stock \
                OR products.was_price_minor IS DISTINCT FROM EXCLUDED.was_price_minor",
        )
        .bind(tenant_id.as_i64())
        .bind(shop_id)
        .bind(&item.ext_id)
        .bind(&item.lang)
        .bind(&item.title)
        .bind(&item.url)
        .bind(item.image_url.as_deref())
        .bind(item.price_minor)
        .bind(was_price)
        .bind(item.currency.trim().to_uppercase())
        .bind(item.in_stock)
        .execute(&mut *tx)
        .await
        .context("upsert catalog product")?
        .rows_affected();
        report.upserted += affected as u64;
    }

    if mark_missing_out_of_stock {
        let present: Vec<String> = items.iter().map(|item| item.ext_id.clone()).collect();
        report.removed = sqlx::query(
            "UPDATE products SET in_stock = FALSE, updated_at = NOW() \
             WHERE tenant_id = $1 AND shop_id = $2 AND lang = $3 AND in_stock \
             AND NOT (ext_id = ANY($4))",
        )
        .bind(tenant_id.as_i64())
        .bind(shop_id)
        .bind(lang)
        .bind(&present)
        .execute(&mut *tx)
        .await
        .context("mark missing products out of stock")?
        .rows_affected();
    }

    tx.commit().await.context("commit catalog batch")?;
    Ok(report)
}

/// Atomically replaces the advertised SKU set for a shop (primary and `n + 2` backup slots), so
/// the O(1) webhook filter always matches the live storefront catalogue.
pub async fn sync_advertised_products(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    entries: &[(String, i64)],
) -> anyhow::Result<usize> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    sqlx::query("DELETE FROM advertised_products WHERE tenant_id = $1 AND shop_id = $2")
        .bind(tenant_id.as_i64())
        .bind(shop_id)
        .execute(&mut *tx)
        .await
        .context("clear advertised products")?;

    let mut inserted = 0usize;
    for (ext_id, line_item_id) in entries {
        let affected = sqlx::query(
            "INSERT INTO advertised_products (tenant_id, shop_id, ext_id, line_item_id) \
             VALUES ($1, $2, $3, $4) \
             ON CONFLICT (shop_id, ext_id, line_item_id) DO NOTHING",
        )
        .bind(tenant_id.as_i64())
        .bind(shop_id)
        .bind(ext_id)
        .bind(line_item_id)
        .execute(&mut *tx)
        .await
        .context("insert advertised product")?
        .rows_affected();
        inserted += affected as usize;
    }

    tx.commit().await.context("commit advertised products")?;
    Ok(inserted)
}

pub async fn list_products(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
) -> anyhow::Result<Vec<ProductRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let rows = sqlx::query_as::<_, ProductRow>(
        "SELECT tenant_id, shop_id, ext_id, lang, title, url, image_url, price_minor, \
         was_price_minor, currency, in_stock FROM products \
         WHERE tenant_id = $1 AND shop_id = $2 ORDER BY ext_id, lang",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .fetch_all(&mut *tx)
    .await
    .context("list products")?;
    tx.commit().await.context("commit list products")?;
    Ok(rows)
}

/// In-stock products for a shop, cheapest rotation order by ext_id, capped by `limit`.
pub async fn in_stock_products(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    limit: i64,
) -> anyhow::Result<Vec<ProductRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let rows = sqlx::query_as::<_, ProductRow>(
        "SELECT tenant_id, shop_id, ext_id, lang, title, url, image_url, price_minor, \
         was_price_minor, currency, in_stock FROM products \
         WHERE tenant_id = $1 AND shop_id = $2 AND in_stock \
         ORDER BY ext_id, lang LIMIT $3",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(limit.clamp(1, 10_000))
    .fetch_all(&mut *tx)
    .await
    .context("list in-stock products")?;
    tx.commit().await.context("commit in-stock products")?;
    Ok(rows)
}

pub async fn list_advertised_products(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
) -> anyhow::Result<Vec<AdvertisedProductRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let rows = sqlx::query_as::<_, AdvertisedProductRow>(
        "SELECT tenant_id, shop_id, ext_id, line_item_id FROM advertised_products \
         WHERE tenant_id = $1 AND shop_id = $2 ORDER BY line_item_id, ext_id",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .fetch_all(&mut *tx)
    .await
    .context("list advertised products")?;
    tx.commit().await.context("commit advertised lookup")?;
    Ok(rows)
}

pub async fn upsert_catalog_feed(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    feed_url: &str,
    lang: &str,
    encrypted_hmac_key: Option<&[u8]>,
) -> anyhow::Result<()> {
    sc_core::ad_rules::validate_safe_href(feed_url)?;
    if !feed_url.starts_with("https://") {
        anyhow::bail!("catalog feeds must be served over https");
    }
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    sqlx::query(
        "INSERT INTO catalog_feeds (shop_id, tenant_id, feed_url, lang, encrypted_hmac_key) \
         VALUES ($1, $2, $3, $4, $5) \
         ON CONFLICT (shop_id) DO UPDATE SET feed_url = EXCLUDED.feed_url, lang = EXCLUDED.lang, \
         encrypted_hmac_key = COALESCE(EXCLUDED.encrypted_hmac_key, catalog_feeds.encrypted_hmac_key), \
         updated_at = NOW()",
    )
    .bind(shop_id)
    .bind(tenant_id.as_i64())
    .bind(feed_url)
    .bind(lang)
    .bind(encrypted_hmac_key)
    .execute(&mut *tx)
    .await
    .context("upsert catalog feed")?;
    tx.commit().await.context("commit catalog feed")?;
    Ok(())
}

pub async fn get_catalog_feed(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
) -> anyhow::Result<Option<CatalogFeedRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let row = sqlx::query_as::<_, CatalogFeedRow>(
        "SELECT shop_id, tenant_id, feed_url, lang, etag, last_modified, encrypted_hmac_key, \
         last_synced_at, refresh_interval_secs, feed_format \
         FROM catalog_feeds WHERE tenant_id = $1 AND shop_id = $2",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .fetch_optional(&mut *tx)
    .await
    .context("get catalog feed")?;
    tx.commit().await.context("commit get catalog feed")?;
    Ok(row)
}

/// Records the conditional-GET validators and sync timestamp after a `200` or `304`.
pub async fn record_feed_sync(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    etag: Option<&str>,
    last_modified: Option<&str>,
) -> anyhow::Result<()> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    sqlx::query(
        "UPDATE catalog_feeds SET etag = COALESCE($3, etag), \
         last_modified = COALESCE($4, last_modified), last_synced_at = NOW(), updated_at = NOW() \
         WHERE tenant_id = $1 AND shop_id = $2",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(etag)
    .bind(last_modified)
    .execute(&mut *tx)
    .await
    .context("record feed sync")?;
    tx.commit().await.context("commit feed sync")?;
    Ok(())
}

/// True when this shop's sync touched at least one currently advertised SKU, so a drift sweep
/// only republishes the shops whose storefront payload actually changed.
pub async fn any_advertised_updated_since(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    since: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<bool> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let found: Option<i64> = sqlx::query_scalar(
        "SELECT 1::BIGINT FROM advertised_products ap \
         JOIN products p ON p.tenant_id = ap.tenant_id AND p.shop_id = ap.shop_id \
                        AND p.ext_id = ap.ext_id \
         WHERE ap.tenant_id = $1 AND ap.shop_id = $2 AND p.updated_at >= $3 LIMIT 1",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(since)
    .fetch_optional(&mut *tx)
    .await
    .context("check advertised products updated since the sync")?;
    tx.commit()
        .await
        .context("commit advertised freshness check")?;
    Ok(found.is_some())
}

/// Builds the shared product-candidate JSON for the setup compiler (`n + 2` contract with 02d).
pub fn product_candidate_json(
    primary_count: usize,
    products: &[ProductRow],
    price_formatter: impl Fn(i64, &str) -> String,
) -> Value {
    let items: Vec<Value> = products
        .iter()
        .filter(|product| product.in_stock)
        .map(|product| {
            json!({
                "product_id": product.ext_id,
                "title": product.title,
                "href": product.url,
                "image": product.image_url,
                "price_formatted": price_formatter(product.price_minor, &product.currency),
                "was_price_compliant": product.was_price_minor.is_some(),
                "was_price_formatted": product
                    .was_price_minor
                    .map(|minor| price_formatter(minor, &product.currency)),
                "in_stock": product.in_stock,
            })
        })
        .collect();
    json!({ "primary_count": primary_count, "items": items })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variant_ids_normalize_to_the_base_product() {
        assert_eq!(base_ext_id("guid-123|var-XL"), "guid-123");
        assert_eq!(base_ext_id("guid-123"), "guid-123");
        assert_eq!(base_ext_id(""), "");
    }

    #[test]
    fn the_candidate_payload_matches_the_02d_contract() {
        let products = vec![
            ProductRow {
                tenant_id: 1,
                shop_id: 2,
                ext_id: "sku-A".to_string(),
                lang: "cs".to_string(),
                title: "Boots".to_string(),
                url: "https://shop.cz/p/a".to_string(),
                image_url: Some("https://cdn.shop.cz/a.jpg".to_string()),
                price_minor: 129_900,
                was_price_minor: Some(149_900),
                currency: "CZK".to_string(),
                in_stock: true,
            },
            ProductRow {
                tenant_id: 1,
                shop_id: 2,
                ext_id: "sku-B".to_string(),
                lang: "cs".to_string(),
                title: "Sold out".to_string(),
                url: "/p/b".to_string(),
                image_url: None,
                price_minor: 100,
                was_price_minor: None,
                currency: "CZK".to_string(),
                in_stock: false,
            },
        ];
        let payload = product_candidate_json(2, &products, |minor, currency| {
            format!("{minor} {currency}")
        });

        assert_eq!(payload["primary_count"], 2);
        let items = payload["items"].as_array().expect("items");
        assert_eq!(items.len(), 1, "an out-of-stock product is never packed");
        assert_eq!(items[0]["product_id"], "sku-A");
        assert_eq!(items[0]["was_price_compliant"], true);
        assert_eq!(items[0]["in_stock"], true);
        for key in [
            "product_id",
            "title",
            "href",
            "image",
            "price_formatted",
            "was_price_compliant",
            "was_price_formatted",
            "in_stock",
        ] {
            assert!(items[0].get(key).is_some(), "missing {key}");
        }
    }

    #[test]
    fn the_dirty_topic_is_stable() {
        assert_eq!(CATALOG_DIRTY_TOPIC, "catalog.v1.dirty");
    }
}
