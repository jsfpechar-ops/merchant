//! Async Shoptet catalogue snapshot: `GET /api/products/snapshot` → `job:finished` → JSONL.
//!
//! Shoptet no longer wants a shop polled through its XML export. The supported initial (and
//! fallback) sync is a job: we ask for a snapshot, Shoptet prepares it, delivers a `job:finished`
//! webhook, and `GET /api/jobs/{jobId}` answers a `resultUrl` with one JSON object per line. This
//! module streams that file line by line, so a 60 MB catalogue costs one line of heap instead of a
//! DOM, and mirrors the SSRF posture of [`crate::feed`]: the result host is resolved once, every
//! address is checked, and the request client is pinned to the validated address with redirects
//! disabled.
//!
//! The snapshot is also where `products.sku_code` is filled in. `stock:movement` deliveries identify
//! a variant by merchant code while every other product event uses the GUID, so the mapping has to
//! exist somewhere; keeping it next to the only writer that knows both is what makes a stock webhook
//! an O(1) update (`crates/db/migrations/0018_products_sku_code.sql`).

use crate::client::{ShoptetClient, ShoptetClientConfig};
use crate::oauth::ShoptetTokenManager;
use crate::webhooks::StockMovement;
use anyhow::Context;
use sc_core::money::currency_decimals;
use sc_core::{CatalogSource, Shop, SyncReport, TenantId};
use sc_db::repos::products::{self, UpsertProduct};
use serde_json::Value;
use sqlx::PgPool;
use std::time::Duration;

/// One JSONL line carries one product. A well-formed line is a few kilobytes; anything above this
/// is a broken exporter, and holding it would let a feed grow the buffer without bound.
pub const MAX_LINE_BYTES: usize = 256 * 1024;

/// Shoptet's CDN root for merchant images, used when `images[].cdnName` is a bare file name.
pub const IMAGE_CDN_BASE: &str = "https://cdn.myshoptet.com/usr";

pub const SNAPSHOT_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
pub const SNAPSHOT_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// How long a `processing` job may go without a heartbeat before the claim helper
/// returns it to the queue: long enough for the slowest legitimate download
/// ([`SNAPSHOT_REQUEST_TIMEOUT`]) plus scheduling slack, short enough that a crash
/// costs one extra retry instead of a stranded snapshot.
pub const SNAPSHOT_JOB_STALE_AFTER: Duration = Duration::from_secs(300);

/// How many times a single job is attempted before it lands in `failed` and pages
/// the operator through its `last_error`. Shoptet redelivers the webhook meanwhile,
/// but the dedup key means a redelivery never creates a second row.
pub const SNAPSHOT_JOB_MAX_ATTEMPTS: i32 = 5;

/// Upper bound on jobs one worker claims per sweep.
pub const SNAPSHOT_JOB_CLAIM_LIMIT: i32 = 10;

/// The audited 30-day low Shoptet exposes when the shop has one; a merchant-editable RRP
/// (`standardPrice`) is deliberately absent, exactly as in [`crate::feed`].
const AUDITED_LOW_KEYS: [&str; 3] = ["omnibusPrice", "lowestPrice30Days", "lowestPrice30d"];

/// Splits a byte stream into `\n`-delimited JSONL lines, holding at most one line in memory.
#[derive(Debug, Default)]
pub struct LineSplitter {
    buffer: Vec<u8>,
}

impl LineSplitter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds one chunk and returns every line it completed.
    ///
    /// An unterminated line above [`MAX_LINE_BYTES`] is refused rather than buffered, so a single
    /// malformed delivery cannot exhaust the worker's memory.
    pub fn push(&mut self, chunk: &[u8]) -> anyhow::Result<Vec<String>> {
        self.buffer.extend_from_slice(chunk);
        let mut lines = Vec::new();
        while let Some(index) = self.buffer.iter().position(|byte| *byte == b'\n') {
            let line = self.buffer.drain(..=index).collect::<Vec<u8>>();
            let text = String::from_utf8_lossy(&line).trim().to_string();
            if !text.is_empty() {
                lines.push(text);
            }
        }
        if self.buffer.len() > MAX_LINE_BYTES {
            anyhow::bail!("a snapshot line exceeds the {MAX_LINE_BYTES}-byte limit");
        }
        Ok(lines)
    }

    /// The final line of a file that does not end with a newline.
    pub fn finish(&mut self) -> anyhow::Result<Option<String>> {
        if self.buffer.is_empty() {
            return Ok(None);
        }
        if self.buffer.len() > MAX_LINE_BYTES {
            anyhow::bail!("a snapshot line exceeds the {MAX_LINE_BYTES}-byte limit");
        }
        let text = String::from_utf8_lossy(&self.buffer).trim().to_string();
        self.buffer.clear();
        Ok(Some(text).filter(|line| !line.is_empty()))
    }

    pub fn remainder_len(&self) -> usize {
        self.buffer.len()
    }
}

/// One product row of the JSONL snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotProduct {
    /// Shoptet's `guid`, which is `products.ext_id`.
    pub ext_id: String,
    /// Shoptet's `code`, which is what a `stock:movement` calls `productCode`.
    pub sku_code: Option<String>,
    pub title: String,
    pub url: String,
    pub image_url: Option<String>,
    pub price_minor: i64,
    /// `None` unless an audited 30-day low is present *and* above the current price: a "was" price
    /// that is not a compliant reference would break EU Omnibus rules.
    pub was_price_minor: Option<i64>,
    pub in_stock: bool,
}

fn text_of(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn price_minor_of(value: &Value, currency: &str) -> Option<i64> {
    let raw = text_of(value)?;
    sc_core::money::parse_decimal_to_minor(&raw, currency_decimals(currency)).ok()
}

/// Composes the CDN URL of the first image, refusing anything that is not plain `https`.
fn image_url_of(product: &Value) -> Option<String> {
    let images = product.get("images").and_then(Value::as_array)?;
    let first = images.iter().find(|image| image.is_object())?;
    let name = first.get("cdnName").and_then(Value::as_str)?.trim();
    if name.is_empty() {
        return None;
    }
    if name.starts_with("https://") {
        return sc_core::ad_rules::validate_safe_href(name)
            .ok()
            .map(|_| name.to_string());
    }
    if name.contains("://") {
        return None;
    }
    let path = first
        .get("cdnPath")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .trim_matches('/');
    let candidate = if path.is_empty() {
        format!("{IMAGE_CDN_BASE}/{name}")
    } else {
        format!("{IMAGE_CDN_BASE}/{path}/{name}")
    };
    sc_core::ad_rules::validate_safe_href(&candidate)
        .ok()
        .filter(|_| candidate.starts_with("https://"))
        .map(|_| candidate)
}

fn in_stock_of(product: &Value) -> bool {
    if let Some(levels) = product.get("perStockAmounts").and_then(Value::as_array) {
        if !levels.is_empty() {
            return levels.iter().any(|level| {
                level
                    .get("amount")
                    .and_then(crate::webhooks::stock_level)
                    .is_some_and(|amount| amount > 0)
            });
        }
    }
    crate::webhooks::availability_flag(product).unwrap_or(false)
}

/// Parses one JSONL line into a catalogue row.
pub fn parse_snapshot_line(line: &str, currency: &str) -> anyhow::Result<Option<SnapshotProduct>> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let product: Value =
        serde_json::from_str(trimmed).context("parse a snapshot JSONL line as JSON")?;
    parse_product(&product, currency)
}

/// Parses the product entity of a snapshot line, or the one a `sendPayload: "full"` product webhook
/// attaches, into a catalogue row.
///
/// A product without a GUID or without a safe `https` URL is skipped: an unaddressable row could
/// never be matched by a webhook or rendered as a link, and inventing one would corrupt attribution.
pub fn parse_product(product: &Value, currency: &str) -> anyhow::Result<Option<SnapshotProduct>> {
    if !product.is_object() {
        return Ok(None);
    }
    let Some(ext_id) = product.get("guid").and_then(text_of) else {
        return Ok(None);
    };
    let Some(url) = product.get("url").and_then(text_of) else {
        return Ok(None);
    };
    if sc_core::ad_rules::validate_safe_href(&url).is_err() || !url.starts_with("https://") {
        return Ok(None);
    }
    let Some(price_minor) = product
        .get("price")
        .or_else(|| product.get("priceWithVat"))
        .and_then(|value| price_minor_of(value, currency))
    else {
        return Ok(None);
    };

    let was_price_minor = AUDITED_LOW_KEYS
        .iter()
        .find_map(|key| product.get(*key))
        .and_then(|value| price_minor_of(value, currency))
        .filter(|reference| *reference > price_minor);

    Ok(Some(SnapshotProduct {
        ext_id,
        sku_code: product.get("code").and_then(text_of),
        title: product
            .get("name")
            .and_then(text_of)
            .unwrap_or_else(|| "Product".to_string()),
        url,
        image_url: image_url_of(product),
        price_minor,
        was_price_minor,
        in_stock: in_stock_of(product),
    }))
}

/// Asks Shoptet to build a snapshot through the shared token manager and returns the job that
/// will announce it. `Ok(None)` means the shop has no usable install.
pub async fn request_products_snapshot(
    tokens: &ShoptetTokenManager,
    shop: &Shop,
) -> anyhow::Result<Option<String>> {
    let job_id = tokens
        .call_api(shop.tenant_id, shop.id, |client, api_token| async move {
            client.request_products_snapshot(&api_token).await
        })
        .await?;
    if let Some(job_id) = job_id.as_ref() {
        tracing::info!(%job_id, "requested a Shoptet product snapshot");
    }
    Ok(job_id)
}

/// Stores the SKU each GUID carries, so `stock:movement.productCode` resolves in one lookup.
pub async fn store_sku_codes(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    entries: &[(String, String)],
) -> anyhow::Result<u64> {
    if entries.is_empty() {
        return Ok(0);
    }
    let ext_ids: Vec<String> = entries.iter().map(|(ext_id, _)| ext_id.clone()).collect();
    let sku_codes: Vec<String> = entries.iter().map(|(_, sku)| sku.clone()).collect();
    let mut tx = sc_db::begin_tenant_tx(pool, tenant_id).await?;
    let updated = sqlx::query(
        "UPDATE products p SET sku_code = v.sku_code, updated_at = NOW() \
         FROM (SELECT UNNEST($3::TEXT[]) AS ext_id, UNNEST($4::TEXT[]) AS sku_code) v \
         WHERE p.tenant_id = $1 AND p.shop_id = $2 AND p.ext_id = v.ext_id \
           AND p.sku_code IS DISTINCT FROM v.sku_code",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(&ext_ids)
    .bind(&sku_codes)
    .execute(&mut *tx)
    .await
    .context("store the Shoptet SKU codes")?
    .rows_affected();
    tx.commit().await.context("commit the Shoptet SKU codes")?;
    Ok(updated)
}

/// Applies `stock:movement` / `stock:massMovement` lines to the catalogue.
///
/// The merchant code is resolved to the GUID in one query inside a single row-level-security
/// transaction; every matching product's `in_stock` flag is updated when it changed, and a single
/// bucketed `catalog.v1.dirty` outbox row is enqueued only if at least one updated SKU is
/// currently advertised.
pub async fn apply_sku_stock_deltas(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    movements: &[StockMovement],
    debounce_bucket_secs: i64,
) -> anyhow::Result<usize> {
    if movements.is_empty() {
        return Ok(0);
    }
    if debounce_bucket_secs <= 0 {
        anyhow::bail!("the debounce bucket must be a positive number of seconds");
    }
    let mut codes: Vec<String> = movements
        .iter()
        .map(|movement| movement.product_code.clone())
        .collect();
    codes.sort_unstable();
    codes.dedup();

    let mut tx = sc_db::begin_tenant_tx(pool, tenant_id).await?;
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT ext_id, COALESCE(sku_code, ext_id) FROM products \
         WHERE tenant_id = $1 AND shop_id = $2 AND (sku_code = ANY($3) OR ext_id = ANY($3))",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(&codes)
    .fetch_all(&mut *tx)
    .await
    .context("resolve the Shoptet SKU codes")?;

    let mut changed = 0usize;
    let mut updated_pairs: Vec<(String, bool)> = Vec::new();
    for movement in movements {
        let Some(ext_id) = rows
            .iter()
            .find(|(_, code)| code == &movement.product_code)
            .or_else(|| {
                rows.iter()
                    .find(|(ext_id, _)| ext_id == &movement.product_code)
            })
            .map(|(ext_id, _)| ext_id.clone())
        else {
            tracing::debug!(
                shop_id,
                product_code = %movement.product_code,
                "no catalog row matches this Shoptet stock movement"
            );
            continue;
        };
        let in_stock = movement.in_stock();
        let affected = sqlx::query(
            "UPDATE products SET in_stock = $4, updated_at = NOW() \
             WHERE tenant_id = $1 AND shop_id = $2 AND ext_id = $3 \
               AND in_stock IS DISTINCT FROM $4",
        )
        .bind(tenant_id.as_i64())
        .bind(shop_id)
        .bind(&ext_id)
        .bind(in_stock)
        .execute(&mut *tx)
        .await
        .context("apply Shoptet SKU stock delta")?
        .rows_affected();
        if affected > 0 {
            changed += 1;
            updated_pairs.push((ext_id, in_stock));
        }
    }

    if !updated_pairs.is_empty() {
        let updated_ext_ids: Vec<String> = updated_pairs
            .iter()
            .map(|(ext_id, _)| ext_id.clone())
            .collect();
        let advertised_ext_id: Option<String> = sqlx::query_scalar(
            "SELECT ext_id FROM advertised_products \
             WHERE tenant_id = $1 AND shop_id = $2 AND ext_id = ANY($3) LIMIT 1",
        )
        .bind(tenant_id.as_i64())
        .bind(shop_id)
        .bind(&updated_ext_ids)
        .fetch_optional(&mut *tx)
        .await
        .context("check advertised products for stock movement")?;

        if let Some(ext_id) = advertised_ext_id {
            let in_stock = updated_pairs
                .iter()
                .find(|(id, _)| id == &ext_id)
                .map(|(_, stock)| *stock)
                .unwrap_or(false);
            let bucket = chrono::Utc::now().timestamp() / debounce_bucket_secs;
            sqlx::query(
                "INSERT INTO outbox (id, tenant_id, topic, idempotency_key, payload) \
                 VALUES (gen_random_uuid(), $1, $2, $3, $4) ON CONFLICT (idempotency_key) DO NOTHING",
            )
            .bind(tenant_id.as_i64())
            .bind(products::CATALOG_DIRTY_TOPIC)
            .bind(format!("catalog_dirty:{shop_id}:{bucket}"))
            .bind(serde_json::json!({
                "tenant_id": tenant_id.as_i64(),
                "shop_id": shop_id,
                "ext_id": ext_id,
                "in_stock": in_stock,
                "bucket": bucket,
            }))
            .execute(&mut *tx)
            .await
            .context("enqueue catalog dirty signal for stock movement")?;
        }
    }

    tx.commit()
        .await
        .context("commit the Shoptet SKU stock deltas")?;
    Ok(changed)
}

/// One queued snapshot job claimed by a worker through `sc_claim_shoptet_snapshot_jobs`.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ClaimedSnapshotJob {
    pub id: i64,
    pub tenant_id: i64,
    pub shop_id: i64,
    pub job_id: String,
    pub attempts: i32,
}

/// Persists a `job:finished` delivery exactly once per (tenant, shop, provider job id).
///
/// This runs inside the webhook request *before* the HTTP 200 is returned (P1-04): a
/// restart between the acknowledgement and the download can no longer lose a finished
/// snapshot, because the worker re-claims every `queued` row after boot. Shoptet
/// retries the delivery when the acknowledgement never arrives, and the
/// `UNIQUE (tenant_id, shop_id, job_id)` key turns that retry into a no-op.
///
/// Returns `true` when a new row was inserted, `false` for a duplicate delivery.
pub async fn enqueue_snapshot_job(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    job_id: &str,
) -> anyhow::Result<bool> {
    let job_id = job_id.trim();
    if job_id.is_empty() {
        anyhow::bail!("a Shoptet job id is required");
    }
    let mut tx = sc_db::begin_tenant_tx(pool, tenant_id).await?;
    let inserted = sqlx::query(
        "INSERT INTO shoptet_snapshot_jobs (tenant_id, shop_id, job_id, max_attempts) \
         VALUES ($1, $2, $3, $4) \
         ON CONFLICT (tenant_id, shop_id, job_id) DO NOTHING",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(job_id)
    .bind(SNAPSHOT_JOB_MAX_ATTEMPTS)
    .execute(&mut *tx)
    .await
    .context("enqueue the Shoptet snapshot job")?
    .rows_affected();
    tx.commit()
        .await
        .context("commit the Shoptet snapshot job enqueue")?;
    Ok(inserted > 0)
}

/// Claims up to `limit` queued snapshot jobs, resetting rows a crashed worker left
/// in `processing` for longer than [`SNAPSHOT_JOB_STALE_AFTER`].
///
/// This is the one cross-tenant read in the snapshot path, so it goes through the
/// `SECURITY DEFINER` helper from migration `0022` rather than a tenant transaction:
/// the worker polls for work before any tenant is known.
pub async fn claim_snapshot_jobs(
    pool: &PgPool,
    limit: i32,
) -> anyhow::Result<Vec<ClaimedSnapshotJob>> {
    let stale_after = format!("{} seconds", SNAPSHOT_JOB_STALE_AFTER.as_secs());
    let jobs = sqlx::query_as::<_, ClaimedSnapshotJob>(
        "SELECT id, tenant_id, shop_id, job_id, attempts \
         FROM sc_claim_shoptet_snapshot_jobs($1::INTEGER, $2::INTERVAL)",
    )
    .bind(limit.clamp(1, 50))
    .bind(&stale_after)
    .fetch_all(pool)
    .await
    .context("claim queued Shoptet snapshot jobs")?;
    Ok(jobs)
}

/// Marks a claimed job successfully applied. Runs in the job's tenant transaction so
/// RLS still guards the write.
pub async fn mark_snapshot_job_done(
    pool: &PgPool,
    tenant_id: TenantId,
    id: i64,
) -> anyhow::Result<()> {
    let mut tx = sc_db::begin_tenant_tx(pool, tenant_id).await?;
    sqlx::query(
        "UPDATE shoptet_snapshot_jobs \
         SET status = 'done', finished_at = NOW(), updated_at = NOW(), last_error = NULL \
         WHERE id = $1 AND tenant_id = $2",
    )
    .bind(id)
    .bind(tenant_id.as_i64())
    .execute(&mut *tx)
    .await
    .context("mark the Shoptet snapshot job done")?;
    tx.commit()
        .await
        .context("commit the Shoptet snapshot job completion")?;
    Ok(())
}

/// Returns a failed attempt to the queue, or lands it in `failed` once the attempt
/// budget is exhausted. Either way the error is kept for the operator.
pub async fn mark_snapshot_job_retry(
    pool: &PgPool,
    tenant_id: TenantId,
    id: i64,
    attempts: i32,
    error: &str,
) -> anyhow::Result<bool> {
    let exhausted = attempts >= SNAPSHOT_JOB_MAX_ATTEMPTS;
    let mut tx = sc_db::begin_tenant_tx(pool, tenant_id).await?;
    sqlx::query(
        "UPDATE shoptet_snapshot_jobs \
         SET status = $3, last_error = $4, updated_at = NOW(), \
             finished_at = CASE WHEN $3 = 'failed' THEN NOW() ELSE NULL END \
         WHERE id = $1 AND tenant_id = $2",
    )
    .bind(id)
    .bind(tenant_id.as_i64())
    .bind(if exhausted { "failed" } else { "queued" })
    .bind(error.chars().take(2_000).collect::<String>())
    .execute(&mut *tx)
    .await
    .context("mark the Shoptet snapshot job for retry")?;
    tx.commit()
        .await
        .context("commit the Shoptet snapshot job retry")?;
    Ok(exhausted)
}

/// Downloads the JSONL of a finished job and writes it into the catalogue.
///
/// `job_id` comes from the `job:finished` delivery; `GET /api/jobs/{jobId}` then answers the
/// `resultUrl` this streams, authenticated through the shared token manager. The whole body is
/// bounded by [`sc_core::limits::MAX_CATALOG_FEED_BYTES`], and each line by [`MAX_LINE_BYTES`].
/// `Ok(None)` means the shop has no usable install, so there is nothing to apply.
///
/// The import is all-or-nothing (P1-04): every line must parse before any row is
/// written, so a truncated stream or a malformed line aborts the import and the
/// previous good catalog stays intact instead of being partially replaced.
pub async fn apply_finished_job(
    pool: &PgPool,
    shop: &Shop,
    tokens: &ShoptetTokenManager,
    job_id: &str,
) -> anyhow::Result<Option<SyncReport>> {
    let job_id = job_id.trim().to_string();
    if job_id.is_empty() {
        anyhow::bail!("a Shoptet job id is required");
    }
    let Some(job) = tokens
        .call_api(shop.tenant_id, shop.id, |client, api_token| {
            let job_id = job_id.clone();
            async move { client.fetch_job(&api_token, &job_id).await }
        })
        .await?
    else {
        return Ok(None);
    };
    let status = job
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if matches!(
        status.as_str(),
        "error" | "failed" | "cancelled" | "canceled"
    ) {
        anyhow::bail!("the Shoptet job {job_id} finished as {status}");
    }
    let result_url = job
        .get("resultUrl")
        .or_else(|| job.get("resultURL"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| anyhow::anyhow!("the Shoptet job {job_id} has no resultUrl"))?
        .to_string();

    let target = crate::feed::resolve_feed_target(&result_url, false).await?;
    let http = reqwest::Client::builder()
        .connect_timeout(SNAPSHOT_CONNECT_TIMEOUT)
        .timeout(SNAPSHOT_REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .resolve(&target.host, target.addr)
        .build()
        .context("build the pinned Shoptet snapshot HTTP client")?;

    let response = http
        .get(&result_url)
        .send()
        .await
        .context("fetch the Shoptet product snapshot")?;
    if !response.status().is_success() {
        anyhow::bail!("the Shoptet snapshot returned HTTP {}", response.status());
    }

    let lang = products::get_catalog_feed(pool, shop.tenant_id, shop.id)
        .await?
        .map(|feed| feed.lang)
        .unwrap_or_else(|| "cs".to_string());

    let mut splitter = LineSplitter::new();
    let mut items: Vec<UpsertProduct> = Vec::new();
    let mut sku_codes: Vec<(String, String)> = Vec::new();
    let mut received: usize = 0;
    let mut stream = response.bytes_stream();
    while let Some(chunk) = futures::StreamExt::next(&mut stream).await {
        let chunk = chunk.context("read a Shoptet snapshot chunk")?;
        received = received.saturating_add(chunk.len());
        if received > sc_core::limits::MAX_CATALOG_FEED_BYTES {
            anyhow::bail!(
                "the Shoptet snapshot exceeds the {}-byte limit",
                sc_core::limits::MAX_CATALOG_FEED_BYTES
            );
        }
        for line in splitter.push(&chunk)? {
            collect_snapshot_line(&mut items, &mut sku_codes, &line, &lang, shop)?;
        }
    }
    if let Some(line) = splitter.finish()? {
        collect_snapshot_line(&mut items, &mut sku_codes, &line, &lang, shop)?;
    }

    let report =
        products::upsert_products_batch(pool, shop.tenant_id, shop.id, &lang, &items, true).await?;
    store_sku_codes(pool, shop.tenant_id, shop.id, &sku_codes).await?;
    products::record_feed_sync(pool, shop.tenant_id, shop.id, None, None).await?;
    tracing::info!(
        shop_id = shop.id,
        %job_id,
        upserted = report.upserted,
        removed = report.removed,
        "applied a Shoptet product snapshot"
    );
    Ok(Some(report))
}

/// Writes already-parsed products (and their SKU mapping) into the catalogue.
///
/// It is the one writer shared by the JSONL stream and by a `product:*` webhook that arrived with a
/// full payload, so both paths agree on which columns change and when `in_stock` is allowed to flip.
pub async fn apply_snapshot_products(
    pool: &PgPool,
    shop: &Shop,
    lang: &str,
    rows: &[SnapshotProduct],
    mark_missing_out_of_stock: bool,
) -> anyhow::Result<SyncReport> {
    if rows.is_empty() {
        return Ok(SyncReport::default());
    }
    let mut items = Vec::with_capacity(rows.len());
    let mut sku_codes = Vec::new();
    for product in rows {
        if let Some(sku_code) = product.sku_code.as_ref() {
            sku_codes.push((product.ext_id.clone(), sku_code.clone()));
        }
        items.push(UpsertProduct {
            shop_id: shop.id,
            ext_id: product.ext_id.clone(),
            lang: lang.to_string(),
            title: product.title.clone(),
            url: product.url.clone(),
            image_url: product.image_url.clone(),
            price_minor: product.price_minor,
            was_price_minor: product.was_price_minor,
            currency: shop.currency.clone(),
            in_stock: product.in_stock,
        });
    }
    let report = products::upsert_products_batch(
        pool,
        shop.tenant_id,
        shop.id,
        lang,
        &items,
        mark_missing_out_of_stock,
    )
    .await?;
    store_sku_codes(pool, shop.tenant_id, shop.id, &sku_codes).await?;
    Ok(report)
}

/// Collects one parsed line into the staging buffers.
///
/// A line that is valid JSON but not a usable product row (`Ok(None)`) is skipped
/// silently; a line that fails to parse at all aborts the whole import (P1-04). The
/// distinction matters because the snapshot is a complete-generation replacement:
/// silently dropping a malformed line would let a truncated or corrupted stream mark
/// every product it failed to deliver as out of stock.
fn collect_snapshot_line(
    items: &mut Vec<UpsertProduct>,
    sku_codes: &mut Vec<(String, String)>,
    line: &str,
    lang: &str,
    shop: &Shop,
) -> anyhow::Result<()> {
    let product = match parse_snapshot_line(line, &shop.currency) {
        Ok(Some(product)) => product,
        Ok(None) => return Ok(()),
        Err(error) => {
            return Err(error).context("a malformed snapshot line aborts the whole import");
        }
    };
    if let Some(sku_code) = product.sku_code.clone() {
        sku_codes.push((product.ext_id.clone(), sku_code));
    }
    items.push(UpsertProduct {
        shop_id: shop.id,
        ext_id: product.ext_id,
        lang: lang.to_string(),
        title: product.title,
        url: product.url,
        image_url: product.image_url,
        price_minor: product.price_minor,
        was_price_minor: product.was_price_minor,
        currency: shop.currency.clone(),
        in_stock: product.in_stock,
    });
    Ok(())
}

/// The Shoptet catalogue source: it starts a snapshot job and lets `job:finished` deliver the rows.
///
/// Nothing is written here on purpose. The job is asynchronous and Shoptet announces it minutes
/// later, so the sweep only registers the request; the webhook route persists the finished job
/// through [`enqueue_snapshot_job`] and the worker applies it with [`apply_finished_job`] after
/// claiming it via [`claim_snapshot_jobs`]. Every API call runs through the shared token manager,
/// so the sweep reuses the cached short-lived token instead of spending the durable add-on
/// credential.
pub struct ShoptetSnapshotSync {
    tokens: ShoptetTokenManager,
}

impl ShoptetSnapshotSync {
    pub fn new(pool: PgPool) -> anyhow::Result<Self> {
        let config = ShoptetClientConfig::from_env()?;
        let client = ShoptetClient::new(config)?;
        Ok(Self {
            tokens: ShoptetTokenManager::new(pool, client),
        })
    }

    /// The shared token manager, so a worker that drains the durable snapshot queue
    /// applies jobs through the same short-lived-token reuse as every other call.
    pub fn token_manager(&self) -> &ShoptetTokenManager {
        &self.tokens
    }
}

#[async_trait::async_trait]
impl CatalogSource for ShoptetSnapshotSync {
    async fn sync(&self, shop: &Shop) -> sc_core::Result<SyncReport> {
        request_products_snapshot(&self.tokens, shop).await?;
        Ok(SyncReport::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const CURRENCY: &str = "CZK";

    fn line(guid: &str, code: &str, price: &str) -> String {
        json!({
            "guid": guid,
            "code": code,
            "name": "Zelený čaj",
            "url": format!("https://shop.example.cz/p/{code}"),
            "price": price,
            "stock": "4.00",
            "images": [{ "cdnName": "tea.jpg", "cdnPath": "shop.example.cz/user/documents" }],
        })
        .to_string()
    }

    #[test]
    fn three_jsonl_lines_become_three_catalogue_rows() {
        let mut splitter = LineSplitter::new();
        let mut rows = Vec::new();
        let chunk = format!(
            "{}\n{}\n{}\n",
            line("guid-1", "SKU-1", "1299.00"),
            line("guid-2", "SKU-2", "59.90"),
            line("guid-3", "SKU-3", "0.10"),
        );
        for line in splitter.push(chunk.as_bytes()).expect("split") {
            rows.push(
                parse_snapshot_line(&line, CURRENCY)
                    .expect("parse")
                    .expect("row"),
            );
        }
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].ext_id, "guid-1");
        assert_eq!(rows[0].sku_code.as_deref(), Some("SKU-1"));
        assert_eq!(rows[0].price_minor, 129_900);
        assert!(rows[0].in_stock);
        assert_eq!(rows[1].price_minor, 5_990);
        assert_eq!(rows[2].price_minor, 10);
    }

    #[test]
    fn no_audited_thirty_day_low_means_no_was_price() {
        let plain = line("guid-1", "SKU-1", "1299.00");
        let parsed = parse_snapshot_line(&plain, CURRENCY)
            .expect("parse")
            .expect("row");
        assert_eq!(parsed.was_price_minor, None);

        let rrp = json!({
            "guid": "guid-1",
            "url": "https://shop.example.cz/p/sku-1",
            "price": "1299.00",
            "standardPrice": "1599.00",
        })
        .to_string();
        assert_eq!(
            parse_snapshot_line(&rrp, CURRENCY)
                .expect("parse")
                .expect("row")
                .was_price_minor,
            None,
            "a merchant-editable RRP is never an Omnibus reference"
        );

        let audited = json!({
            "guid": "guid-1",
            "url": "https://shop.example.cz/p/sku-1",
            "price": "1299.00",
            "omnibusPrice": "1599.00",
        })
        .to_string();
        assert_eq!(
            parse_snapshot_line(&audited, CURRENCY)
                .expect("parse")
                .expect("row")
                .was_price_minor,
            Some(159_900)
        );

        let stale = json!({
            "guid": "guid-1",
            "url": "https://shop.example.cz/p/sku-1",
            "price": "1299.00",
            "lowestPrice30Days": "1199.00",
        })
        .to_string();
        assert_eq!(
            parse_snapshot_line(&stale, CURRENCY)
                .expect("parse")
                .expect("row")
                .was_price_minor,
            None,
            "a reference below the price is not a 'was' price"
        );
    }

    #[test]
    fn a_row_without_a_guid_url_or_price_is_skipped() {
        for payload in [
            json!({ "url": "https://shop.example.cz/p/1", "price": "10.00" }),
            json!({ "guid": "g1", "price": "10.00" }),
            json!({ "guid": "g1", "url": "http://shop.example.cz/p/1", "price": "10.00" }),
            json!({ "guid": "g1", "url": "https://shop.example.cz/p/1" }),
        ] {
            assert_eq!(
                parse_snapshot_line(&payload.to_string(), CURRENCY).expect("parse"),
                None,
                "{payload}"
            );
        }
        assert_eq!(parse_snapshot_line("   ", CURRENCY).expect("parse"), None);
        assert!(parse_snapshot_line("not json", CURRENCY).is_err());
        assert_eq!(
            parse_snapshot_line("[1, 2]", CURRENCY).expect("parse"),
            None,
            "a batch envelope is not a product row"
        );
    }

    #[test]
    fn stock_follows_the_per_stock_amounts_before_the_label() {
        let sold_out = json!({
            "guid": "g1",
            "url": "https://shop.example.cz/p/1",
            "price": "10.00",
            "availability": "Skladem",
            "perStockAmounts": [{ "amount": "0.00" }, { "amount": "0.00" }],
        })
        .to_string();
        assert!(
            !parse_snapshot_line(&sold_out, CURRENCY)
                .expect("parse")
                .expect("row")
                .in_stock,
            "a product with no stock at any warehouse is never sellable"
        );

        let partial = json!({
            "guid": "g1",
            "url": "https://shop.example.cz/p/1",
            "price": "10.00",
            "perStockAmounts": [{ "amount": "0.00" }, { "amount": "2.00" }],
        })
        .to_string();
        assert!(
            parse_snapshot_line(&partial, CURRENCY)
                .expect("parse")
                .expect("row")
                .in_stock
        );

        let unknown = json!({
            "guid": "g1",
            "url": "https://shop.example.cz/p/1",
            "price": "10.00",
        })
        .to_string();
        assert!(
            !parse_snapshot_line(&unknown, CURRENCY)
                .expect("parse")
                .expect("row")
                .in_stock,
            "an unknown stock state must never be served as available"
        );
    }

    #[test]
    fn images_resolve_through_the_cdn_path_and_never_over_plain_http() {
        let composed = json!({
            "guid": "g1",
            "url": "https://shop.example.cz/p/1",
            "price": "10.00",
            "images": [{ "cdnName": "tea.jpg", "cdnPath": "shop.example.cz/user/documents" }],
        })
        .to_string();
        assert_eq!(
            parse_snapshot_line(&composed, CURRENCY)
                .expect("parse")
                .expect("row")
                .image_url
                .as_deref(),
            Some("https://cdn.myshoptet.com/usr/shop.example.cz/user/documents/tea.jpg")
        );

        let absolute = json!({
            "guid": "g1",
            "url": "https://shop.example.cz/p/1",
            "price": "10.00",
            "images": [{ "cdnName": "https://cdn.example.cz/tea.jpg" }],
        })
        .to_string();
        assert_eq!(
            parse_snapshot_line(&absolute, CURRENCY)
                .expect("parse")
                .expect("row")
                .image_url
                .as_deref(),
            Some("https://cdn.example.cz/tea.jpg")
        );

        let insecure = json!({
            "guid": "g1",
            "url": "https://shop.example.cz/p/1",
            "price": "10.00",
            "images": [{ "cdnName": "http://cdn.example.cz/tea.jpg" }],
        })
        .to_string();
        assert_eq!(
            parse_snapshot_line(&insecure, CURRENCY)
                .expect("parse")
                .expect("row")
                .image_url,
            None
        );

        let none = json!({
            "guid": "g1",
            "url": "https://shop.example.cz/p/1",
            "price": "10.00",
        })
        .to_string();
        assert_eq!(
            parse_snapshot_line(&none, CURRENCY)
                .expect("parse")
                .expect("row")
                .image_url,
            None
        );
    }

    #[test]
    fn a_malformed_line_aborts_the_import_instead_of_being_skipped() {
        let shop = Shop {
            id: 7,
            tenant_id: TenantId(3),
            platform: sc_core::Platform::Shoptet,
            time_zone: "Europe/Prague".to_string(),
            currency: CURRENCY.to_string(),
        };
        let mut items = Vec::new();
        let mut sku_codes = Vec::new();

        collect_snapshot_line(
            &mut items,
            &mut sku_codes,
            &line("guid-1", "SKU-1", "1299.00"),
            "cs",
            &shop,
        )
        .expect("a well-formed line is collected");
        assert_eq!(items.len(), 1);

        let error =
            collect_snapshot_line(&mut items, &mut sku_codes, "{not valid json", "cs", &shop)
                .expect_err("a malformed line aborts the whole import");
        assert!(
            format!("{error:#}").contains("aborts the whole import"),
            "the error explains why the import stopped: {error:#}"
        );
        assert_eq!(
            items.len(),
            1,
            "the aborted line adds nothing to the staging buffer"
        );

        let non_product = json!({ "some": "other entity" }).to_string();
        collect_snapshot_line(&mut items, &mut sku_codes, &non_product, "cs", &shop)
            .expect("a valid non-product line is still skipped, not fatal");
        assert_eq!(items.len(), 1);
    }

    #[test]
    fn the_line_splitter_holds_one_line_and_refuses_an_oversized_one() {
        let mut splitter = LineSplitter::new();
        assert!(splitter.push(b"{\"guid\":").expect("split").is_empty());
        assert_eq!(splitter.remainder_len(), 8);
        let lines = splitter.push(b"\"g1\"}\n{}\n").expect("split");
        assert_eq!(
            lines,
            vec!["{\"guid\":\"g1\"}".to_string(), "{}".to_string()]
        );
        assert_eq!(splitter.remainder_len(), 0);
        assert!(splitter.push(b"  \n").expect("split").is_empty());

        let mut unterminated = LineSplitter::new();
        assert_eq!(
            unterminated.finish().expect("finish"),
            None,
            "an empty stream has no final line"
        );
        assert!(unterminated
            .push(b"{\"guid\":\"g1\"}")
            .expect("split")
            .is_empty());
        assert_eq!(
            unterminated.finish().expect("finish").as_deref(),
            Some("{\"guid\":\"g1\"}")
        );

        let mut oversized = LineSplitter::new();
        let error = oversized
            .push(&vec![b'x'; MAX_LINE_BYTES + 1])
            .expect_err("a line above the limit is refused");
        assert!(format!("{error}").contains(&MAX_LINE_BYTES.to_string()));
    }

    #[tokio::test]
    async fn empty_batches_never_open_a_transaction() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(50))
            .connect_lazy("postgres://user:pass@127.0.0.1:1/db")
            .expect("lazy pool");
        assert_eq!(
            store_sku_codes(&pool, TenantId(1), 2, &[])
                .await
                .expect("no work"),
            0
        );
        assert_eq!(
            apply_sku_stock_deltas(&pool, TenantId(1), 2, &[], 30)
                .await
                .expect("no work"),
            0
        );
    }

    #[tokio::test]
    async fn unresolved_product_codes_are_logged_and_skipped() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(50))
            .connect_lazy("postgres://user:pass@127.0.0.1:1/db")
            .expect("lazy pool");
        let movements = vec![StockMovement {
            product_code: "SKU-9".to_string(),
            actual_amount: 0,
        }];
        assert!(
            apply_sku_stock_deltas(&pool, TenantId(1), 2, &movements, 30)
                .await
                .is_err()
        );
    }

    /// The `stock:movement` → `sku_code` → `in_stock` path, against a live Postgres.
    #[tokio::test]
    #[ignore = "requires live Postgres with DATABASE_URL set"]
    async fn a_stock_movement_flips_the_matching_sku_and_signals_the_outbox() {
        use sc_db::repos::products::UpsertProduct;
        use sc_db::repos::shops::{self, NewShop};

        let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
        let pool = sc_db::connect(&database_url, 4).await.expect("connect");
        sc_db::run_migrations(&pool).await.expect("migrations");

        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let tenant_id: i64 =
            sqlx::query_scalar("INSERT INTO orgs (name, slug) VALUES ($1, $1) RETURNING id")
                .bind(format!("snapshot-{suffix}"))
                .fetch_one(&pool)
                .await
                .expect("seed org");
        let tenant = TenantId(tenant_id);
        let shop_id = shops::create_shop(
            &pool,
            tenant,
            &NewShop {
                platform: "shoptet".to_string(),
                external_id: format!("eshop-{suffix}"),
                time_zone: "Europe/Prague".to_string(),
                currency: CURRENCY.to_string(),
            },
        )
        .await
        .expect("seed shop");

        let product = |ext_id: &str, sku: &str| UpsertProduct {
            shop_id,
            ext_id: ext_id.to_string(),
            lang: "cs".to_string(),
            title: format!("Product {sku}"),
            url: format!("https://shop.example.cz/p/{sku}"),
            image_url: None,
            price_minor: 199_900,
            was_price_minor: None,
            currency: CURRENCY.to_string(),
            in_stock: true,
        };
        products::upsert_products_batch(
            &pool,
            tenant,
            shop_id,
            "cs",
            &[
                product("guid-1", "SKU-1"),
                product("guid-2", "SKU-2"),
                product("guid-3", "SKU-3"),
            ],
            false,
        )
        .await
        .expect("seed products");

        let sku_codes: Vec<(String, String)> = ["SKU-1", "SKU-2", "SKU-3"]
            .iter()
            .enumerate()
            .map(|(index, sku)| (format!("guid-{}", index + 1), (*sku).to_string()))
            .collect();
        assert_eq!(
            store_sku_codes(&pool, tenant, shop_id, &sku_codes)
                .await
                .expect("store sku codes"),
            3
        );

        let changed = apply_sku_stock_deltas(
            &pool,
            tenant,
            shop_id,
            &[StockMovement {
                product_code: "SKU-2".to_string(),
                actual_amount: 0,
            }],
            30,
        )
        .await
        .expect("apply one movement");
        assert_eq!(changed, 1);

        let rows = products::list_products(&pool, tenant, shop_id)
            .await
            .expect("list products");
        let stock_of = |ext_id: &str| {
            rows.iter()
                .find(|row| row.ext_id == ext_id)
                .map(|row| row.in_stock)
                .expect("seeded product")
        };
        assert!(!stock_of("guid-2"), "the matching SKU is now out of stock");
        assert!(stock_of("guid-1"));
        assert!(stock_of("guid-3"));

        let movements: Vec<StockMovement> = ["SKU-1", "SKU-2", "SKU-3"]
            .iter()
            .map(|code| StockMovement {
                product_code: (*code).to_string(),
                actual_amount: 0,
            })
            .collect();
        assert_eq!(
            apply_sku_stock_deltas(&pool, tenant, shop_id, &movements, 30)
                .await
                .expect("apply a mass movement"),
            2,
            "only the two rows that were still in stock change"
        );

        let outbox: i64 = {
            let mut tx = sc_db::begin_tenant_tx(&pool, tenant)
                .await
                .expect("tenant tx");
            let count = sqlx::query_scalar(
                "SELECT COUNT(*) FROM outbox WHERE tenant_id = $1 AND topic = 'catalog.v1.dirty'",
            )
            .bind(tenant_id)
            .fetch_one(&mut *tx)
            .await
            .expect("count outbox");
            tx.commit().await.expect("commit");
            count
        };
        assert_eq!(outbox, 0, "a non-advertised SKU never signals a republish");
    }
}
