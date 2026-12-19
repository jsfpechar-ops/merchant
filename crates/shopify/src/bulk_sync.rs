//! Nightly Shopify catalog sync over `bulkOperationRunQuery` JSONL.
//!
//! One GraphQL mutation costs a flat 10 points regardless of catalogue size; the signed JSONL
//! download is then streamed line by line, never buffered whole. Shopify `compareAtPrice` is
//! parsed for completeness but never promoted to `was_price_minor`: EU Omnibus needs explicit
//! verified provenance (`AGENTS.md` §4).
//!
//! Shopify emits one parent `Product` line followed by child `ProductVariant` lines carrying
//! `{"__parentId": "gid://shopify/Product/{id}"}`. [`BulkStreamAssembler`] folds those children
//! into the active parent while holding only that one parent in memory (O(1) heap), flushing each
//! completed product as soon as the next parent arrives.

use anyhow::Context;
use reqwest::header::{ETAG, IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED};
use sc_core::limits::MAX_CATALOG_FEED_BYTES;
use sc_core::{CatalogSource, Platform, Shop, SyncReport};
use sc_db::repos::products::{self, UpsertProduct};
use sc_db::repos::{connectors, shops};
use serde_json::Value;
use sqlx::PgPool;
use std::net::SocketAddr;
use std::time::Duration;

use crate::client::{ShopifyClient, ShopifyClientConfig};

pub const GRAPHQL_API_VERSION: &str = crate::client::DEFAULT_API_VERSION;
/// A bulk query is a flat cost, no matter how many products it returns.
pub const BULK_OPERATION_COST_POINTS: u32 = 10;
/// Valid Admin GraphQL: connection-style `variants`/`featuredMedia` with camelCase fields, so the
/// JSONL export carries `inventoryQuantity`/`inventoryPolicy`/`compareAtPrice` and child variant
/// lines keyed by `__parentId`.
pub const BULK_OPERATION_QUERY: &str = r#"
mutation {
  bulkOperationRunQuery(
    query: """
    {
      products {
        edges {
          node {
            id
            title
            handle
            status
            onlineStoreUrl
            featuredMedia { preview { image { url } } }
            variants {
              edges {
                node { id price compareAtPrice inventoryQuantity inventoryPolicy }
              }
            }
          }
        }
      }
    }
    """
  ) {
    bulkOperation { id status }
    userErrors { field message }
  }
}
"#;
/// Polls the one running bulk operation for this shop until it finishes.
pub const BULK_OPERATION_POLL_QUERY: &str = r#"
query {
  currentBulkOperation { id status errorCode url }
}
"#;
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);
/// One JSONL line may not exceed this, so an unterminated line cannot grow the buffer without
/// bound. A well-formed product row is a few kilobytes; 256 KiB is already pathological.
pub const MAX_BULK_LINE_BYTES: usize = 256 * 1024;
/// Polling is strictly bounded: 15 attempts with a 2 s backoff caps the wait near 30 s, after
/// which a retryable error is returned rather than stalling the drift loop indefinitely.
pub const MAX_BULK_POLL_ATTEMPTS: u32 = 15;
pub const BULK_POLL_BACKOFF: Duration = Duration::from_secs(2);
/// Completed products are upserted in chunks of this size, never all at once.
pub const UPSERT_BATCH_SIZE: usize = 500;

/// One parsed JSONL row of the bulk export (self-contained parent with an inline `variants`
/// array). Multi-line parent+child exports are assembled by [`BulkStreamAssembler`] instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BulkProduct {
    pub ext_id: String,
    pub title: String,
    pub url: String,
    pub image_url: Option<String>,
    pub price_minor: Option<i64>,
    pub in_stock: bool,
}

/// `gid://shopify/Product/8912345678901` and `8912345678901` both normalize to the digits.
pub fn normalize_product_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let candidate = trimmed.rsplit('/').next().unwrap_or(trimmed);
    if candidate.is_empty() || !candidate.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    Some(candidate.to_string())
}

/// Reads a variant field that Shopify emits in camelCase (`inventoryQuantity`) while legacy
/// single-line fixtures used snake_case (`inventory_quantity`).
fn variant_field<'a>(variant: &'a Value, camel: &str, snake: &str) -> Option<&'a Value> {
    variant.get(camel).or_else(|| variant.get(snake))
}

/// Folds one variant object (inline array entry or `__parentId` child line) into the running
/// cheapest price and stock flag. `compareAtPrice` is never read into a was-price.
fn fold_variant(
    variant: &Value,
    decimals: u8,
    price_minor: &mut Option<i64>,
    variant_in_stock: &mut bool,
) -> anyhow::Result<()> {
    if let Some(price) = variant.get("price").and_then(Value::as_str) {
        if !price.trim().is_empty() {
            let minor = sc_core::money::parse_decimal_to_minor(price, decimals)?;
            *price_minor = Some(price_minor.map_or(minor, |current| current.min(minor)));
        }
    }
    let quantity = variant_field(variant, "inventoryQuantity", "inventory_quantity")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let policy = variant_field(variant, "inventoryPolicy", "inventory_policy")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if quantity > 0 || policy == "continue" {
        *variant_in_stock = true;
    }
    Ok(())
}

/// Extracts `featuredMedia.preview.image.url`, downgrading an unsafe URL to `None` rather than
/// failing the whole product (the image is decorative; the product link is the audited field).
fn extract_image_url(value: &Value) -> Option<String> {
    let raw = value
        .pointer("/featuredMedia/preview/image/url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| !url.is_empty())?;
    match sc_core::ad_rules::validate_safe_href(raw) {
        Ok(()) => Some(raw.to_string()),
        Err(_) => None,
    }
}

/// Parses one self-contained JSONL row (a parent `Product` with an inline `variants` array).
/// Rows without an id are skipped; child rows carrying `__parentId` are returned as `None` here
/// and folded in by [`BulkStreamAssembler`] instead.
pub fn parse_bulk_line(line: &str, decimals: u8) -> anyhow::Result<Option<BulkProduct>> {
    let text = line.trim();
    if text.is_empty() || text == "{" || text == "}" {
        return Ok(None);
    }
    let value: Value = serde_json::from_str(text).context("parse a Shopify bulk JSONL row")?;
    let raw_id = match value.get("id") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        _ => return Ok(None),
    };
    let Some(ext_id) = normalize_product_id(&raw_id) else {
        return Ok(None);
    };
    if value.get("__parentId").is_some() {
        return Ok(None);
    }

    let status = value
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let variants = value
        .get("variants")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();

    let mut price_minor: Option<i64> = None;
    let mut in_stock = false;
    for variant in variants {
        fold_variant(variant, decimals, &mut price_minor, &mut in_stock)?;
    }
    if status != "active" {
        in_stock = false;
    }

    let url = value
        .get("onlineStoreUrl")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_string);
    let Some(url) = url else {
        return Ok(None);
    };
    sc_core::ad_rules::validate_safe_href(&url)
        .map_err(|error| anyhow::anyhow!("bulk product {ext_id} has an unsafe url: {error}"))?;

    Ok(Some(BulkProduct {
        ext_id,
        title: value
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string(),
        url,
        image_url: extract_image_url(&value),
        price_minor,
        in_stock,
    }))
}

/// The parent `Product` currently being assembled; only this one struct is held in memory.
#[derive(Debug, Default)]
struct ParentAccumulator {
    ext_id: String,
    gid: String,
    title: String,
    handle: String,
    url: Option<String>,
    image_url: Option<String>,
    status_active: bool,
    price_minor: Option<i64>,
    variant_in_stock: bool,
    saw_variant: bool,
}

/// O(1)-heap assembler for Shopify's multi-line bulk JSONL export.
///
/// A parent `Product` line opens an accumulator; subsequent child `ProductVariant` lines carrying
/// `"__parentId": "gid://shopify/Product/{id}"` fold their price and stock into it. The completed
/// parent is flushed as soon as the next parent line arrives, and [`BulkStreamAssembler::finish`]
/// flushes the last one at EOF — so the entire export is never buffered in RAM. Inline `variants`
/// arrays on the parent line are still folded in, keeping single-line fixtures valid.
pub struct BulkStreamAssembler {
    shop_id: i64,
    lang: String,
    currency: String,
    decimals: u8,
    shop_domain: String,
    current: Option<ParentAccumulator>,
}

impl BulkStreamAssembler {
    pub fn new(shop_id: i64, lang: &str, currency: &str, shop_domain: &str) -> Self {
        Self {
            shop_id,
            lang: lang.to_string(),
            currency: currency.trim().to_ascii_uppercase(),
            decimals: sc_core::money::currency_decimals(currency),
            shop_domain: shop_domain.trim().to_string(),
            current: None,
        }
    }

    /// Folds one JSONL line into the assembler. Returns the previously completed parent as an
    /// [`UpsertProduct`] when this line opens a new parent (or `None` for child/skipped lines).
    pub fn push(&mut self, line: &str) -> anyhow::Result<Option<UpsertProduct>> {
        let text = line.trim();
        if text.is_empty() || text == "{" || text == "}" {
            return Ok(None);
        }
        let value: Value = serde_json::from_str(text).context("parse a Shopify bulk JSONL row")?;

        if let Some(parent_gid) = value.get("__parentId").and_then(Value::as_str) {
            self.fold_child(&value, parent_gid)?;
            return Ok(None);
        }

        let flushed = self.flush_current()?;
        self.start_parent(&value)?;
        Ok(flushed)
    }

    /// Flushes the final parent at EOF.
    pub fn finish(&mut self) -> anyhow::Result<Option<UpsertProduct>> {
        self.flush_current()
    }

    fn start_parent(&mut self, value: &Value) -> anyhow::Result<()> {
        let raw_id = match value.get("id") {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Number(number)) => number.to_string(),
            _ => return Ok(()),
        };
        let Some(ext_id) = normalize_product_id(&raw_id) else {
            return Ok(());
        };
        // Only Product rows open an accumulator; other top-level nodes are ignored.
        if !raw_id.contains("/Product/") && value.get("title").is_none() {
            return Ok(());
        }

        let mut parent = ParentAccumulator {
            ext_id,
            gid: raw_id.clone(),
            title: value
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string(),
            handle: value
                .get("handle")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string(),
            url: value
                .get("onlineStoreUrl")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .map(str::to_string),
            image_url: extract_image_url(value),
            status_active: value
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .eq_ignore_ascii_case("active"),
            ..Default::default()
        };

        // Inline `variants` arrays keep single-line fixtures working; connection-style exports
        // deliver the same variants as `__parentId` child lines instead.
        if let Some(variants) = value.get("variants").and_then(Value::as_array) {
            for variant in variants {
                parent.saw_variant = true;
                fold_variant(
                    variant,
                    self.decimals,
                    &mut parent.price_minor,
                    &mut parent.variant_in_stock,
                )?;
            }
        }
        // Connection-style inline form: `variants { edges { node { ... } } }` on one line.
        if let Some(edges) = value.pointer("/variants/edges").and_then(Value::as_array) {
            for edge in edges {
                if let Some(node) = edge.get("node") {
                    parent.saw_variant = true;
                    fold_variant(
                        node,
                        self.decimals,
                        &mut parent.price_minor,
                        &mut parent.variant_in_stock,
                    )?;
                }
            }
        }

        self.current = Some(parent);
        Ok(())
    }

    fn fold_child(&mut self, value: &Value, parent_gid: &str) -> anyhow::Result<()> {
        let Some(parent) = self.current.as_mut() else {
            return Ok(());
        };
        if parent.gid != parent_gid {
            return Ok(());
        }
        // Only variant children carry a price or inventory fields; image/other children are
        // ignored (the image comes from the parent's `featuredMedia`).
        let is_variant = value
            .get("id")
            .and_then(Value::as_str)
            .map(|id| id.contains("/ProductVariant/"))
            .unwrap_or(false)
            || value.get("price").is_some()
            || value.get("inventoryQuantity").is_some()
            || value.get("inventory_quantity").is_some();
        if !is_variant {
            return Ok(());
        }
        parent.saw_variant = true;
        fold_variant(
            value,
            self.decimals,
            &mut parent.price_minor,
            &mut parent.variant_in_stock,
        )
    }

    fn flush_current(&mut self) -> anyhow::Result<Option<UpsertProduct>> {
        let Some(parent) = self.current.take() else {
            return Ok(None);
        };
        let Some(price_minor) = parent.price_minor else {
            return Ok(None);
        };

        // Fall back to the canonical storefront path when `onlineStoreUrl` is null.
        let url = parent
            .url
            .unwrap_or_else(|| format!("https://{}/products/{}", self.shop_domain, parent.handle));
        sc_core::ad_rules::validate_safe_href(&url).map_err(|error| {
            anyhow::anyhow!("bulk product {} has an unsafe url: {error}", parent.ext_id)
        })?;

        Ok(Some(UpsertProduct {
            shop_id: self.shop_id,
            ext_id: parent.ext_id,
            lang: self.lang.clone(),
            title: parent.title,
            url,
            image_url: parent.image_url,
            price_minor,
            // Shopify `compareAtPrice` is never an Omnibus-verified reference.
            was_price_minor: None,
            currency: self.currency.clone(),
            in_stock: parent.status_active && parent.variant_in_stock,
        }))
    }
}

/// Splits a byte stream into `\n`-delimited JSONL lines, holding at most one line in memory.
#[derive(Debug, Default)]
pub struct LineSplitter {
    buffer: Vec<u8>,
    scanned: usize,
}

impl LineSplitter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        self.try_push(chunk).unwrap_or_default()
    }

    /// [`LineSplitter::push`] with the line-size cap enforced: a line that grows past
    /// [`MAX_BULK_LINE_BYTES`] without a `\n` is refused with `Err` instead of buffering without
    /// bound. Byte offsets are scanned once per chunk, from where the previous scan stopped.
    pub fn try_push(&mut self, chunk: &[u8]) -> anyhow::Result<Vec<String>> {
        self.buffer.extend_from_slice(chunk);
        let mut lines = Vec::new();
        while let Some(relative) = self.buffer[self.scanned..].iter().position(|b| *b == b'\n') {
            let index = self.scanned + relative;
            let line = self.buffer.drain(..=index).collect::<Vec<u8>>();
            self.scanned = 0;
            let text = String::from_utf8_lossy(&line).trim().to_string();
            if !text.is_empty() {
                lines.push(text);
            }
        }
        self.scanned = self.buffer.len();
        if self.buffer.len() > MAX_BULK_LINE_BYTES {
            anyhow::bail!(
                "a Shopify bulk JSONL line exceeds the {MAX_BULK_LINE_BYTES}-byte limit; the \
                 export is malformed or unterminated"
            );
        }
        Ok(lines)
    }

    pub fn finish(&mut self) -> Option<String> {
        if self.buffer.is_empty() {
            return None;
        }
        let text = String::from_utf8_lossy(&self.buffer).trim().to_string();
        self.buffer.clear();
        self.scanned = 0;
        Some(text).filter(|line| !line.is_empty())
    }

    pub fn remainder_len(&self) -> usize {
        self.buffer.len()
    }
}

/// Resolves a fallback feed URL once and refuses it when any address is private, loopback or a
/// metadata endpoint. The validated address is pinned into the request client, so a second lookup
/// (and with it a DNS-rebinding TOCTOU window) never happens. `SHOPIFY_ALLOW_LOOPBACK=1` relaxes
/// the guard for local fixtures.
async fn resolve_feed_target(raw_url: &str) -> anyhow::Result<(String, SocketAddr)> {
    let url = reqwest::Url::parse(raw_url.trim()).context("parse the Shopify feed URL")?;
    if !url.username().is_empty() || url.password().is_some() {
        anyhow::bail!("a catalog feed URL must not carry credentials");
    }
    let allow_loopback = crate::client::loopback_enabled();
    if url.scheme() != "https" && !(allow_loopback && url.scheme() == "http") {
        anyhow::bail!("a catalog feed URL must be https");
    }
    let host = url
        .host_str()
        .filter(|host| !host.is_empty())
        .context("the catalog feed URL has no host")?
        .to_string();
    let port = url
        .port_or_known_default()
        .context("the catalog feed URL has no port")?;
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
        .await
        .with_context(|| format!("resolve the catalog feed host {host}"))?
        .collect();
    let Some(addr) = addrs.first().copied() else {
        anyhow::bail!("the catalog feed host {host} resolved to no address");
    };
    if !allow_loopback {
        if let Some(forbidden) = addrs
            .iter()
            .find(|addr| sc_core::net::is_forbidden_feed_ip(addr.ip()))
        {
            anyhow::bail!(
                "refusing to fetch a catalog feed from the forbidden address {}",
                forbidden.ip()
            );
        }
    }
    Ok((host, addr))
}

pub struct ShopifyBulkCatalogSync {
    client: reqwest::Client,
    pool: PgPool,
}

impl ShopifyBulkCatalogSync {
    pub fn new(pool: PgPool) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .build()
            .context("build the Shopify bulk sync HTTP client")?;
        Ok(Self { client, pool })
    }

    pub fn from_client(pool: PgPool, client: reqwest::Client) -> Self {
        Self { client, pool }
    }

    /// Starts one nightly bulk operation and returns its id (flat 10-point cost).
    pub async fn start_bulk_operation(
        &self,
        shop_domain: &str,
        admin_token: &str,
    ) -> anyhow::Result<String> {
        if !shop_domain.ends_with(".myshopify.com") {
            anyhow::bail!("a Shopify shop domain must end in .myshopify.com");
        }
        let url = format!("https://{shop_domain}/admin/api/{GRAPHQL_API_VERSION}/graphql.json");
        let response = self
            .client
            .post(&url)
            .header("X-Shopify-Access-Token", admin_token)
            .json(&serde_json::json!({ "query": BULK_OPERATION_QUERY }))
            .send()
            .await
            .context("start the Shopify bulk operation")?;
        if !response.status().is_success() {
            anyhow::bail!("Shopify bulk operation returned HTTP {}", response.status());
        }
        let body: Value = response
            .json()
            .await
            .context("parse the Shopify bulk operation response")?;
        body.pointer("/data/bulkOperationRunQuery/bulkOperation/id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| anyhow::anyhow!("Shopify bulk operation returned no id"))
    }

    /// Runs the authenticated bulk-operation path: trigger `bulkOperationRunQuery`, poll
    /// `currentBulkOperation` within a strictly bounded budget, then stream the signed JSONL URL.
    async fn sync_via_bulk_operation(
        &self,
        shop: &Shop,
        shop_domain: &str,
        admin_token: &str,
        feed: &products::CatalogFeedRow,
    ) -> sc_core::Result<SyncReport> {
        let client = ShopifyClient::new(ShopifyClientConfig::new(shop_domain, admin_token))
            .context("build the Shopify GraphQL client")?;

        let started = client
            .execute_value(BULK_OPERATION_QUERY, serde_json::json!({}))
            .await
            .context("trigger the Shopify bulk operation")?;
        let errors: Vec<String> = started
            .pointer("/bulkOperationRunQuery/userErrors")
            .and_then(Value::as_array)
            .map(|errors| {
                errors
                    .iter()
                    .filter_map(|error| error.get("message"))
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if !errors.is_empty() {
            anyhow::bail!("Shopify rejected the bulk operation: {}", errors.join("; "));
        }

        let mut download_url: Option<String> = None;
        for attempt in 0..MAX_BULK_POLL_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(BULK_POLL_BACKOFF).await;
            }
            let poll = client
                .execute_value(BULK_OPERATION_POLL_QUERY, serde_json::json!({}))
                .await
                .context("poll the Shopify bulk operation")?;
            let operation = poll
                .get("currentBulkOperation")
                .cloned()
                .unwrap_or(Value::Null);
            let status = operation
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or_default();
            match status {
                "COMPLETED" => {
                    download_url = operation
                        .get("url")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    break;
                }
                "FAILED" | "CANCELED" | "EXPIRED" => {
                    let code = operation
                        .get("errorCode")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    anyhow::bail!("the Shopify bulk operation ended {status}: {code}");
                }
                _ => {}
            }
        }
        let Some(download_url) = download_url else {
            // Still RUNNING after the bounded budget: a retryable error, never an indefinite
            // stall of the drift loop.
            anyhow::bail!(
                "the Shopify bulk operation is still running after \
                 {MAX_BULK_POLL_ATTEMPTS} polls; retry on the next sweep"
            );
        };
        if !download_url.starts_with("https://") {
            anyhow::bail!("the Shopify bulk operation returned a non-https download url");
        }

        let response = self
            .client
            .get(&download_url)
            .send()
            .await
            .context("download the Shopify bulk JSONL")?;
        if !response.status().is_success() {
            anyhow::bail!(
                "the Shopify bulk JSONL download returned HTTP {}",
                response.status()
            );
        }
        let report = self
            .stream_jsonl(shop, shop_domain, &feed.lang, response)
            .await?;
        products::record_feed_sync(&self.pool, shop.tenant_id, shop.id, None, None).await?;
        Ok(report)
    }

    /// Fallback for local test harnesses with a pre-seeded `catalog_feeds.feed_url` and no
    /// connector token: stream the URL directly, guarded by the SSRF address policy.
    async fn sync_via_feed_url(
        &self,
        shop: &Shop,
        feed: &products::CatalogFeedRow,
    ) -> sc_core::Result<SyncReport> {
        let (host, addr) = resolve_feed_target(&feed.feed_url).await?;
        let client = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .resolve(&host, addr)
            .build()
            .context("build the pinned Shopify feed HTTP client")?;

        let mut request = client.get(feed.feed_url.trim());
        if let Some(etag) = feed.etag.as_deref() {
            request = request.header(IF_NONE_MATCH, etag);
        }
        if let Some(last_modified) = feed.last_modified.as_deref() {
            request = request.header(IF_MODIFIED_SINCE, last_modified);
        }

        let response = request
            .send()
            .await
            .context("fetch the Shopify bulk JSONL")?;
        if response.status() == reqwest::StatusCode::NOT_MODIFIED {
            products::record_feed_sync(&self.pool, shop.tenant_id, shop.id, None, None).await?;
            return Ok(SyncReport::default());
        }
        if !response.status().is_success() {
            anyhow::bail!("Shopify bulk JSONL returned HTTP {}", response.status());
        }

        let header = |name: reqwest::header::HeaderName| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
        };
        let etag = header(ETAG);
        let last_modified = header(LAST_MODIFIED);

        let shop_domain = shops::get_shop(&self.pool, shop.tenant_id, shop.id)
            .await?
            .map(|row| row.external_id)
            .unwrap_or_default();
        let report = self
            .stream_jsonl(shop, &shop_domain, &feed.lang, response)
            .await?;
        products::record_feed_sync(
            &self.pool,
            shop.tenant_id,
            shop.id,
            etag.as_deref(),
            last_modified.as_deref(),
        )
        .await?;
        Ok(report)
    }

    /// Streams a JSONL response body through [`LineSplitter`] + [`BulkStreamAssembler`], upserting
    /// completed products in [`UPSERT_BATCH_SIZE`] chunks so the whole export is never in RAM.
    async fn stream_jsonl(
        &self,
        shop: &Shop,
        shop_domain: &str,
        lang: &str,
        response: reqwest::Response,
    ) -> sc_core::Result<SyncReport> {
        let mut splitter = LineSplitter::new();
        let mut assembler = BulkStreamAssembler::new(shop.id, lang, &shop.currency, shop_domain);
        let mut batch: Vec<UpsertProduct> = Vec::new();
        let mut report = SyncReport::default();
        let mut received: usize = 0;
        let mut stream = response.bytes_stream();

        while let Some(chunk) = futures::StreamExt::next(&mut stream).await {
            let chunk = chunk.context("read a Shopify bulk JSONL chunk")?;
            received = received.saturating_add(chunk.len());
            if received > MAX_CATALOG_FEED_BYTES {
                anyhow::bail!(
                    "the Shopify bulk export exceeds the {MAX_CATALOG_FEED_BYTES}-byte limit"
                );
            }
            for line in splitter.try_push(&chunk)? {
                if let Some(product) = assembler.push(&line)? {
                    batch.push(product);
                    if batch.len() >= UPSERT_BATCH_SIZE {
                        report = self.flush_batch(shop, lang, &mut batch, report).await?;
                    }
                }
            }
        }
        if let Some(line) = splitter.finish() {
            if let Some(product) = assembler.push(&line)? {
                batch.push(product);
            }
        }
        if let Some(product) = assembler.finish()? {
            batch.push(product);
        }
        if !batch.is_empty() {
            report = self.flush_batch(shop, lang, &mut batch, report).await?;
        }
        Ok(report)
    }

    async fn flush_batch(
        &self,
        shop: &Shop,
        lang: &str,
        batch: &mut Vec<UpsertProduct>,
        mut report: SyncReport,
    ) -> sc_core::Result<SyncReport> {
        let items = std::mem::take(batch);
        let partial = products::upsert_products_batch(
            &self.pool,
            shop.tenant_id,
            shop.id,
            lang,
            &items,
            false,
        )
        .await?;
        report.upserted += partial.upserted;
        report.removed += partial.removed;
        Ok(report)
    }
}

#[async_trait::async_trait]
impl CatalogSource for ShopifyBulkCatalogSync {
    async fn sync(&self, shop: &Shop) -> sc_core::Result<SyncReport> {
        let feed = products::get_catalog_feed(&self.pool, shop.tenant_id, shop.id).await?;
        let Some(feed) = feed else {
            return Ok(SyncReport::default());
        };

        // Authenticated path: a stored connector token plus a configured TOKEN_ENCRYPTION_KEY
        // means the nightly sync runs a real bulk operation. Anything else (local test harnesses
        // with a pre-seeded feed URL) falls back to streaming feed.feed_url directly.
        let install =
            connectors::get_install(&self.pool, shop.tenant_id, shop.id, Platform::Shopify).await?;
        let token = match install.and_then(|row| row.encrypted_token) {
            Some(encrypted) if std::env::var(sc_db::crypto::ENV_KEY).is_ok() => {
                let bytes = sc_db::crypto::decrypt_with_env_key(&encrypted)
                    .context("decrypt the Shopify connector token")?;
                Some(
                    String::from_utf8(bytes)
                        .context("the decrypted Shopify token is not valid UTF-8")?,
                )
            }
            _ => None,
        };

        match token {
            Some(token) => {
                let shop_domain = shops::get_shop(&self.pool, shop.tenant_id, shop.id)
                    .await?
                    .map(|row| row.external_id)
                    .context("the Shopify shop row is missing its external_id")?;
                self.sync_via_bulk_operation(shop, &shop_domain, &token, &feed)
                    .await
            }
            None => self.sync_via_feed_url(shop, &feed).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CZK_DECIMALS: u8 = 2;

    #[test]
    fn gids_normalize_to_plain_ids() {
        assert_eq!(
            normalize_product_id("gid://shopify/Product/8912345678901").as_deref(),
            Some("8912345678901")
        );
        assert_eq!(normalize_product_id(" 42 ").as_deref(), Some("42"));
        assert!(normalize_product_id("gid://shopify/Product/abc").is_none());
        assert!(normalize_product_id("").is_none());
    }

    #[test]
    fn a_compare_at_price_never_becomes_a_was_price() {
        let line = r#"{"id":"gid://shopify/Product/7","title":"Boots","status":"active",
            "onlineStoreUrl":"https://brand.myshopify.com/products/boots",
            "variants":[{"price":"800.00","compare_at_price":"1000.00","inventory_quantity":3,
                         "inventory_policy":"deny"}]}"#;
        let product = parse_bulk_line(line, CZK_DECIMALS)
            .expect("parse")
            .expect("product");
        assert_eq!(product.price_minor, Some(80_000));
        assert!(product.in_stock);
        assert_eq!(product.ext_id, "7");
    }

    #[test]
    fn a_fully_sold_out_product_is_out_of_stock() {
        let line = r#"{"id": 8912345678901, "title":"Leash", "status":"active",
            "onlineStoreUrl":"https://brand.myshopify.com/products/leash",
            "variants":[{"price":"1299.00","inventory_quantity":0,"inventory_policy":"deny"}]}"#;
        let product = parse_bulk_line(line, CZK_DECIMALS)
            .expect("parse")
            .expect("product");
        assert!(!product.in_stock);
        assert_eq!(product.price_minor, Some(129_900));
    }

    #[test]
    fn camel_case_variant_fields_are_folded() {
        let line = r#"{"id":"gid://shopify/Product/11","title":"Boots","status":"active",
            "onlineStoreUrl":"https://brand.myshopify.com/products/boots",
            "variants":[{"price":"800.00","compareAtPrice":"1000.00","inventoryQuantity":0,
                         "inventoryPolicy":"CONTINUE"}]}"#;
        let product = parse_bulk_line(line, CZK_DECIMALS)
            .expect("parse")
            .expect("product");
        assert_eq!(product.price_minor, Some(80_000));
        assert!(product.in_stock, "CONTINUE means sellable at zero stock");
    }

    #[test]
    fn rows_without_a_url_or_a_price_are_skipped() {
        assert!(parse_bulk_line(
            r#"{"id":"gid://shopify/Product/8","status":"active"}"#,
            CZK_DECIMALS
        )
        .expect("parse")
        .is_none());
        let unsafe_url = r#"{"id":"gid://shopify/Product/9","status":"active",
            "onlineStoreUrl":"javascript:alert(1)","variants":[{"price":"1.00"}]}"#;
        assert!(parse_bulk_line(unsafe_url, CZK_DECIMALS).is_err());
        assert!(
            parse_bulk_line("{\"__parentId\":\"1\",\"id\":\"2\"}", CZK_DECIMALS)
                .expect("parse")
                .is_none()
        );
        assert!(parse_bulk_line("{", CZK_DECIMALS).expect("skip").is_none());
        assert!(parse_bulk_line("", CZK_DECIMALS).expect("skip").is_none());
    }

    #[test]
    fn the_line_splitter_holds_one_line_at_a_time() {
        let mut splitter = LineSplitter::new();
        assert!(splitter.push(br#"{"id":"1""#).is_empty());
        let lines = splitter.push(b",\"title\":\"a\"}\n{\"id\":\"2\"}\n");
        assert_eq!(lines.len(), 2);
        assert_eq!(splitter.remainder_len(), 0);

        assert!(splitter.push(br#"{"id":"3"}"#).is_empty());
        assert_eq!(splitter.finish().as_deref(), Some("{\"id\":\"3\"}"));
        assert!(splitter.finish().is_none());
    }

    #[test]
    fn an_unterminated_line_is_refused_at_the_byte_cap() {
        let mut splitter = LineSplitter::new();
        let mut oversized = b"{\"id\":\"1\"}".to_vec();
        oversized.resize(MAX_BULK_LINE_BYTES + 4096, b'x');
        let error = splitter
            .try_push(&oversized)
            .expect_err("a 300 KiB line without a newline must be refused");
        assert!(
            format!("{error}").contains(&MAX_BULK_LINE_BYTES.to_string()),
            "the error names the cap: {error}"
        );

        // A line exactly at the cap is still accepted.
        let mut splitter = LineSplitter::new();
        let mut chunk = b"{\"id\":\"1\"}".to_vec();
        chunk.resize(MAX_BULK_LINE_BYTES, b'x');
        assert!(splitter.try_push(&chunk).is_ok());
    }

    #[test]
    fn the_bulk_query_is_a_single_flat_cost_operation() {
        assert!(BULK_OPERATION_QUERY.contains("bulkOperationRunQuery"));
        const { assert!(BULK_OPERATION_COST_POINTS == 10) };
        assert!(BULK_OPERATION_QUERY.contains("compareAtPrice"));
        assert!(BULK_OPERATION_QUERY.contains("inventoryQuantity"));
        assert!(BULK_OPERATION_QUERY.contains("featuredMedia"));
        assert_eq!(GRAPHQL_API_VERSION, crate::client::DEFAULT_API_VERSION);
    }

    #[test]
    fn multi_line_parent_child_jsonl_assembles_one_product() {
        // Mandatory Test Matrix: 1 Product line + 2 child ProductVariant lines on a CZK shop
        // emits 1 UpsertProduct with the min variant price, in_stock, dynamic currency, no
        // was-price and the featuredMedia image.
        let mut assembler = BulkStreamAssembler::new(77, "en", "CZK", "brand.myshopify.com");

        let parent = r#"{"id":"gid://shopify/Product/7","title":"Boots","handle":"boots",
            "status":"active","onlineStoreUrl":null,
            "featuredMedia":{"preview":{"image":{"url":"https://cdn.myshopify.com/boots.jpg"}}}}"#;
        assert!(assembler.push(parent).expect("parent").is_none());

        let child_a = r#"{"__parentId":"gid://shopify/Product/7",
            "id":"gid://shopify/ProductVariant/70","price":"800.00",
            "inventoryQuantity":3,"inventoryPolicy":"DENY"}"#;
        assert!(assembler.push(child_a).expect("child a").is_none());

        let child_b = r#"{"__parentId":"gid://shopify/Product/7",
            "id":"gid://shopify/ProductVariant/71","price":"600.00",
            "inventoryQuantity":0,"inventoryPolicy":"DENY"}"#;
        assert!(assembler.push(child_b).expect("child b").is_none());

        let product = assembler.finish().expect("finish").expect("one product");
        assert_eq!(product.ext_id, "7");
        assert_eq!(product.price_minor, 60_000, "the cheapest variant wins");
        assert!(product.in_stock, "one variant has inventoryQuantity > 0");
        assert_eq!(product.currency, "CZK");
        assert_eq!(product.was_price_minor, None);
        assert_eq!(
            product.image_url.as_deref(),
            Some("https://cdn.myshopify.com/boots.jpg")
        );
        assert_eq!(
            product.url, "https://brand.myshopify.com/products/boots",
            "onlineStoreUrl null falls back to the canonical storefront path"
        );
        assert_eq!(product.shop_id, 77);
        assert_eq!(product.lang, "en");
    }

    #[test]
    fn the_assembler_flushes_the_previous_parent_when_the_next_arrives() {
        let mut assembler = BulkStreamAssembler::new(1, "en", "EUR", "shop.myshopify.com");
        let first = r#"{"id":"gid://shopify/Product/1","title":"A","handle":"a",
            "status":"active","onlineStoreUrl":"https://shop.myshopify.com/products/a",
            "variants":[{"price":"10.00","inventoryQuantity":1}]}"#;
        let second = r#"{"id":"gid://shopify/Product/2","title":"B","handle":"b",
            "status":"active","onlineStoreUrl":"https://shop.myshopify.com/products/b",
            "variants":[{"price":"20.00","inventoryQuantity":1}]}"#;
        assert!(assembler.push(first).expect("first").is_none());
        let flushed = assembler
            .push(second)
            .expect("second")
            .expect("first flushed");
        assert_eq!(flushed.ext_id, "1");
        let last = assembler.finish().expect("finish").expect("second flushed");
        assert_eq!(last.ext_id, "2");
        assert!(assembler.finish().expect("empty").is_none());
    }

    #[test]
    fn an_unsafe_image_url_is_downgraded_to_none() {
        let mut assembler = BulkStreamAssembler::new(1, "en", "EUR", "shop.myshopify.com");
        let parent = r#"{"id":"gid://shopify/Product/5","title":"X","handle":"x",
            "status":"active","onlineStoreUrl":"https://shop.myshopify.com/products/x",
            "featuredMedia":{"preview":{"image":{"url":"javascript:alert(1)"}}},
            "variants":[{"price":"10.00","inventoryQuantity":1}]}"#;
        assembler.push(parent).expect("parent");
        let product = assembler.finish().expect("finish").expect("product");
        assert_eq!(product.image_url, None);
    }

    #[test]
    fn a_non_active_product_is_out_of_stock() {
        let mut assembler = BulkStreamAssembler::new(1, "en", "EUR", "shop.myshopify.com");
        let parent = r#"{"id":"gid://shopify/Product/6","title":"X","handle":"x",
            "status":"draft","onlineStoreUrl":"https://shop.myshopify.com/products/x",
            "variants":[{"price":"10.00","inventoryQuantity":5}]}"#;
        assembler.push(parent).expect("parent");
        let product = assembler.finish().expect("finish").expect("product");
        assert!(!product.in_stock);
    }

    #[tokio::test]
    async fn a_non_myshopify_domain_is_rejected_before_any_call() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://user:pass@127.0.0.1:1/db")
            .expect("lazy pool");
        let sync = ShopifyBulkCatalogSync::new(pool).expect("client");
        let error = sync
            .start_bulk_operation("brand.example.com", "token")
            .await
            .expect_err("domain rejected");
        assert!(error.to_string().contains("myshopify.com"));
    }
}
