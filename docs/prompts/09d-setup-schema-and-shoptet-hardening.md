# Brief `09d` — Full `SetupDocument` Schema Retention, Shared DNS-Pinning SSRF Guard & Shoptet Connector Hardening

*Paste everything below the line into your implementing AI on a clean branch off `main` (after `09c` is merged, and **before** `09e`).*

> **Note (2026-12-17):** Shoptet's live OpenAPI `/api/template-include` snippet contract (`#sc-boot` split + `{"data":{"snippets":[...]}}`) is finalized in **Brief `09q`**, and Shoptet's native `Shoptet-Access-Token` auth, `renew-signature-key` + 40-char HMAC-SHA1 verification, real 11-event `{"data":[...]}` webhook batch (`job:finished`, `stock:movement`, `stock:massMovement`), and async `/api/products/snapshot` JSONL sync are finalized in **Brief `09r`**. Keep `09d` focused on the 13-key `SetupDocument`, shared DNS-pinning SSRF guard, secret redaction, CZ/SK XML feed fallback hardening, non-Enterprise Cloudflare purge, and GUID-first order persistence; do **not** register non-existent `stock:soldOut`/`stock:inStock` webhook names.

---

## 1. Explicit Scope Boundary

* **Allowed files to edit or create:**
  * `crates/core/src/setup.rs`
  * `crates/core/src/net.rs` *(new module: shared SSRF IP validator — `is_forbidden_feed_ip`)*
  * `crates/core/src/lib.rs` *(export `pub mod net;`)*
  * `crates/shoptet/src/client.rs`
  * `crates/shoptet/src/oauth.rs`
  * `crates/shoptet/src/orders.rs`
  * `crates/shoptet/src/webhooks.rs`
  * `crates/shoptet/src/feed.rs`
  * `crates/shoptet/src/presets.rs`
  * `crates/shoptet/src/template_include.rs`
  * `crates/shoptet/src/publisher.rs`
  * `crates/shoptet/src/purge.rs`
  * `crates/api/src/routes/webhooks.rs` *(thin Shoptet `order:create` hydration if payload omits items/revenue)*
  * `crates/workers/src/catalog_drift.rs` *(pass `pool.clone()` to `ShoptetPublisher::with_pool`)*
  * `.env.example`
* **Explicitly out of scope:** `crates/shopify`, `crates/web-embed`, `crates/workers/src/{publisher,outbox,main}.rs` (covered in `09e`), `sdk/`.

## 2. Verbatim Contracts (Verified Against `main`)

### A. Full 13-Key `SetupDocument` (`crates/core/src/setup.rs`)

Extend `SetupDocument` so deserializing/re-serializing a compiled setup through `ShoptetPublisher`, `WebEmbedPublisher`, or `ShopifyPublisher` never strips SDK-required keys:

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetupDocument {
    pub schema: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shop: Option<String>,
    pub shop_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<i64>,
    pub version: u64,
    pub published_at: DateTime<Utc>,
    pub valid_until: DateTime<Utc>,
    pub server_time: DateTime<Utc>,
    pub kill: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consent: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collector: Option<String>,
    pub placements: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sponsored_products: Option<serde_json::Value>,
}
```

* Initialize the 5 new `Option` fields to `None` in `SetupDocument::new`.

### B. Shared SSRF IP Guard (`crates/core/src/net.rs`)

* Export `pub fn is_forbidden_feed_ip(ip: std::net::IpAddr) -> bool` returning `true` for:
  * IPv4: loopback (`127/8`), private (`10/8`, `172.16/12`, `192.168/16`), link-local / cloud metadata (`169.254/16`), CGNAT (`100.64/10`), unspecified (`0.0.0.0`), broadcast, multicast, documentation/reserved.
  * IPv6: loopback (`::1`), unspecified (`::`), multicast, unique-local (`fc00::/7`), link-local (`fe80::/10`), and IPv4-mapped addresses (`::ffff:a.b.c.d`) whose mapped IPv4 is forbidden.
* **DNS-Rebinding Prevention Pattern (mandatory in `shoptet/src/feed.rs` and later `web-embed/src/feed.rs`):**
  * Do **NOT** resolve with `lookup_host` and then let `reqwest` resolve the hostname a second time (TOCTOU DNS rebinding).
  * Instead, resolve `host:port` once via `tokio::net::lookup_host`, verify **every** returned IP fails `is_forbidden_feed_ip` (unless `allow_loopback` is `true` in dev/tests), pick the validated `SocketAddr`, and build the per-fetch `reqwest::Client` with `.redirect(reqwest::redirect::Policy::none()).resolve(host, pinned_addr)` so TCP connects **only** to the validated IP!

### C. Shoptet Client Redaction, `refresh_token`, Envelope Unwrap & `fetch_order` (`crates/shoptet/src/client.rs`)

* Replace `#[derive(Debug, Clone)]` on `ShoptetClientConfig` with `#[derive(Clone)]` + manual `fmt::Debug` redacting `client_secret` as `"[REDACTED]"`.
* Add `#[serde(default)] pub refresh_token: Option<String>` to `TokenResponse` and `pub refresh_token: Option<String>` to `OAuthToken` (redacted as `"[REDACTED]"` in `OAuthToken`'s `Debug` impl).
* In `fetch_shop_info`: decode `serde_json::Value` first and unwrap `value.get("data").cloned().unwrap_or(value)` before deserializing `ShopInfo` so both Shoptet's `{"data": {"eshopId": ...}}` envelope and flat test mocks succeed.
* In `register_webhooks`: include `"sendPayload": "full"` in `WebhookRegistration` (confirmed by Shoptet support on 2026-12-17 as available for all API addons including product/stock events).
* Add `pub async fn fetch_order(&self, access_token: &str, code: &str) -> anyhow::Result<serde_json::Value>` calling `GET /api/orders/{encode_query_value(code)}` (unwrapping `/data/order` or `/data`) as fallback when an `order:create` webhook omits items/revenue.

### D. Aligned Webhooks, Deduplicated HMAC & GUID-First Order Persistence (`oauth.rs`, `webhooks.rs`, `orders.rs`, `api/src/routes/webhooks.rs`)

* Update `WEBHOOK_EVENTS` in `crates/shoptet/src/oauth.rs` to use real Shoptet events (no invented `stock:soldOut`/`stock:inStock` names — full 11-event `{"data":[...]}` `sendPayload: "full"` batch + `job:finished` + `stock:massMovement` + HMAC-SHA1 land in **Brief `09r`**):
  `["stock:movement", "product:update", "product:delete", "order:create", "order:update", "addon:uninstall"]`.
* In `crates/shoptet/src/webhooks.rs`: map `"stock:movement" | "stock:massMovement" | "product:create" | "product:update" | "product:massUpdate" | "stock:update" => ShoptetEvent::PriceUpdate` and `"product:delete" | "product:massDelete" => ShoptetEvent::SoldOut` in `ShoptetWebhook::classify` (enqueuing the coalesced product/stock refresh), and delegate existing SHA-256 helpers to `sc_core::hmac` until `09r` switches production verification to Shoptet's 40-char HMAC-SHA1.
* In `crates/shoptet/src/orders.rs`:
  * Reorder `parse_items` key priority to `&["productGuid", "guid", "product_id", "productCode", "code", "sku"]` so GUID-keyed catalog rows from `feed.rs` match first.
  * Replace hardcoded `ORDER_PRICE_DECIMALS = 2` with `sc_core::money::currency_decimals(&currency)`.
  * Add `pool: Option<sqlx::PgPool>` (`pub fn new(pool: sqlx::PgPool) -> Self`, keeping `Default` with `pool: None`) to `ShoptetOrderSource` and persist via `sc_db::repos::orders::upsert_verified_order` when `pool` is `Some`.
* In `crates/api/src/routes/webhooks.rs` (`ShoptetEvent::OrderCreate`): if `parse_order(&payload, &shop.currency)` fails because Shoptet sent a thin webhook (`eventInstance` order code without items/price) and `ShoptetClientConfig::from_env()` + a stored `connector_installs` token are available, hydrate via `client.fetch_order(&token, &code).await` before `parse_order` (never storing shopper PII: `email`, `phone`, `customer`, `billingAddress`, `deliveryAddress`).

### E. Czech/Slovak Feed Stock Detection, Bounded `ItemSplitter`, Non-Enterprise Purge & Authenticated `/template-include` (`feed.rs`, `presets.rs`, `purge.rs`, `publisher.rs`, `catalog_drift.rs`)

* **`crates/shoptet/src/feed.rs`:**
  * Update `availability_is_in_stock`:
    * Out-of-stock (`false`): `"out"`, `"preorder"`, `"backorder"`, `"vyprod"`, `"nedostup"`, `"není skladem"`, `"nie je skladom"`, `"na dotaz"`, `"na objedn"`, `"0"`, `"false"`, `"no"`.
    * In-stock (`true`): `"stock"`, `"skladem"`, `"skladom"`, `"ihned"`, `"ihneď"`, `"1"`, `"yes"`, `"true"`, `"ano"`, `"áno"`.
  * In `parse_item`: capture `<DELIVERY_DATE>` and `<AMOUNT>` (including `<STOCK><AMOUNT>` at `depth == 3` when parent tag is `"stock"`). Precedence: parsed numeric `amount` -> `amount > 0`; else non-empty `delivery_date` -> `delivery_date.trim() == "0"`; else `availability_is_in_stock(&availability)`.
  * Use `sc_core::money::currency_decimals(currency)` and validate `image_url` (`https://` or `/` via `validate_safe_href`; downgrade plain `http://` image URLs to `None`).
  * Enforce `pub const MAX_ITEM_FRAGMENT_BYTES: usize = 256 * 1024;` and tag-boundary checks (`>`, whitespace, `/`) after `<shopitem` and `<item` in `ItemSplitter` (so `<items>` never false-matches).
  * In `ShoptetCatalogSync::sync`: use the DNS-pinning SSRF fetch (`redirect::Policy::none()`, `sc_core::net::is_forbidden_feed_ip`), refuse non-`https://` `feed_url_override` when `!crate::client::loopback_enabled()`, and skip individual invalid `<SHOPITEM>` entries with `tracing::warn!` instead of aborting the whole shop sync.
* **`crates/shoptet/src/purge.rs`:**
  * Add `pub const PURGE_TAGS_ENV: &str = "CLOUDFLARE_PURGE_TAGS";` (`purge_tags: bool`, defaulting to `false` when `cdn_base_url.is_some()` and env is unset; `true` in `for_loopback`, when `CLOUDFLARE_PURGE_TAGS=true`, or when `cdn_base_url.is_none()`).
  * Add `#[serde(skip_serializing_if = "Vec::is_empty")]` to `PurgeRequest` fields so Free/Pro/Business Cloudflare plans receive `{"files": [...]}` without Enterprise-only `"tags"`.
* **`crates/shoptet/src/template_include.rs`, `publisher.rs` & `presets.rs`:**
  * Enforce Shoptet's confirmed **8,192-character** hard limit per `/template-include` location (`pub const MAX_TEMPLATE_INCLUDE_CHARS: usize = 8_192;`, counted via `.chars().count()`, not just bytes) on **both** `head_html` (`common-header`) and `body_html` (`common-footer`).
  * In `render_template_include`: if the full inline `SetupDocument` makes `body_html.chars().count() > MAX_TEMPLATE_INCLUDE_CHARS`, fall back to a compact bootstrap JSON config (`{"schema":setup.schema,"shop_id":setup.shop_id,"version":setup.version,"kill":setup.kill,"setup_url":"<cdn>/s/<shop_id>.json","version_url":"<cdn>/v/<shop_id>.json"}` when `CDN_PUBLIC_BASE_URL` is configured, or fail with a clear error if even the compact bootstrap exceeds `MAX_TEMPLATE_INCLUDE_CHARS`), matching Shoptet's guidance to keep `/template-include` payloads small and load the script from Addon Repository.
  * Add byte-for-byte read-back verification for `/v/{shop_id}.json` in addition to `/s/{shop_id}.json`, and log `tracing::warn!` if an existing `/v/{shop_id}.json` fails to parse.
  * Add `pool: Option<sqlx::PgPool>` (`pub fn with_pool(mut self, pool: sqlx::PgPool) -> Self`) and `pub const TEMPLATE_INCLUDE_AUTH_HEADER_ENV: &str = "SHOPTET_TEMPLATE_INCLUDE_AUTH_HEADER";` (default `"Shoptet-Access-Token"`; when set to `"Authorization"`, send `Bearer <token>`). When `pool` is `Some`, load `shops.template` and decrypt `connector_installs.encrypted_token` via `sc_db::crypto::decrypt_with_env_key` (if present), pass `shop_template.as_deref()` into `render_template_include`, and attach the auth header on `POST`.
  * Wire `.with_pool(pool.clone())` in `crates/workers/src/catalog_drift.rs`.
  * In `crates/shoptet/src/presets.rs`: add Czech/Slovak checkout terms (`"objednavka"`, `"platba"`, `"kosik-krok"`, `"pokladna"`) to `PAYMENT_PAGE_TYPES` / `PAYMENT_PAGE_TYPE_PREFIXES`.

## 3. Critical Traps — Do NOT Do These

* **Never promote `<STANDARD_PRICE>` or `<ORIGINAL_PRICE>` to `was_price_minor`** (EU Omnibus rule: only `<OMNIBUS_PRICE>` / `<LOWEST_PRICE_30D>`).
* **Never perform unpinned double-DNS lookups for SSRF protection:** always pin the validated IP via `reqwest::ClientBuilder::resolve`.
* **Keep `CloudflarePurger::for_loopback` setting `purge_tags = true`** so existing loopback tests expecting both `files` and `tags` pass unchanged; add a new unit test for default file-only production serialization.
* **No `sqlx::query!` macros and no `.unwrap()` / `.expect()` outside `#[cfg(test)]`.**

## 4. Ordered Implementation Steps with Checkpoints

1. Extend `SetupDocument` in `crates/core/src/setup.rs` and add `crates/core/src/net.rs` (`is_forbidden_feed_ip`).
   Checkpoint: `cargo test -p sc-core`
2. Update `crates/shoptet/src/{client,oauth,webhooks,orders}.rs` and `crates/api/src/routes/webhooks.rs`.
   Checkpoint: `cargo test -p sc-shoptet -p sc-api`
3. Update `crates/shoptet/src/{feed,presets,purge,publisher}.rs`, `crates/workers/src/catalog_drift.rs`, and `.env.example`.
4. Run all four verification gates:
   ```sh
   cargo fmt --all --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   cargo deny --all-features check
   ```

## 5. Mandatory Test Matrix

| Test Case | Input / Setup | Expected Output / Status |
| :--- | :--- | :--- |
| 13-key `SetupDocument` round-trip | Compiled JSON with `shop`, `tenant_id`, `collector`, `consent`, `sponsored_products` | All 13 keys survive deserialize + serialize |
| Secret redaction | `format!("{config:?}")` and `format!("{token:?}")` | Contains `"[REDACTED]"`, never `client_secret` or `refresh_token` |
| Wrapped `ShopInfo` | `{"data": {"eshopId": "42", ...}}` | Decodes `eshop_id == "42"` |
| Webhook alignment | Every item in `oauth::WEBHOOK_EVENTS` (including `stock:movement`) + `register_webhooks` body | `ShoptetWebhook::classify` never returns `Ignored`; registration payload includes `"sendPayload": "full"` |
| `/template-include` 8,192-char cap | Large `SetupDocument` (> 8,192 chars serialized) rendered via `render_template_include` | `head_html.chars().count() <= 8_192` and `body_html.chars().count() <= 8_192` (falls back to compact bootstrap JSON with `setup_url`/`version_url`) |
| GUID priority | Order item with `"code": "SKU-1"` and `"productGuid": "guid-9"` | `items[0].product_id == "guid-9"` |
| CZ/SK stock + `<STOCK><AMOUNT>` | `<AVAILABILITY>Skladem</AVAILABILITY>` (and `"Skladom"`, `"Vyprodáno"`, plus `<STOCK><AMOUNT>0</AMOUNT></STOCK>`) | `"Skladem"`/`"Skladom"` -> `true`; `"Vyprodáno"` -> `false`; `<AMOUNT>0</AMOUNT>` overrides `"Skladem"` -> `false` |
| `<items>` boundary & 256 KiB cap | `<items><item>...</item></items>` and 300 KiB unclosed `<SHOPITEM>` | Wrapper ignored; 300 KiB returns `Err` |
| Standard Cloudflare purge | `CloudflarePurger::new(Some("z"), Some("t"), Some("https://cdn.example.eu"))` | Serialized JSON contains `"files"` and omits `"tags"` |
| SSRF IP guard | `is_forbidden_feed_ip` on `169.254.169.254`, `127.0.0.1`, `10.0.0.1`, `::ffff:127.0.0.1`, `fe80::1` vs `93.184.216.34` | Private/metadata return `true`; public returns `false` |

## 6. Orchestrator Review Checklist

- [ ] `SetupDocument` preserves all 13 compiled keys (`shop`, `tenant_id`, `collector`, `consent`, `sponsored_products`).
- [ ] `ShoptetClientConfig` and `OAuthToken` redact all secrets in `Debug`.
- [ ] `crates/shoptet/src/feed.rs` pins validated IPs via `.resolve(...)` and `.redirect(Policy::none())`, recognizes `"skladem"`/`"skladom"`, and enforces `MAX_ITEM_FRAGMENT_BYTES`.
- [ ] `git grep -n "CLOUDFLARE_PURGE_TAGS" crates/shoptet/src/purge.rs` returns >= 1 match.
- [ ] `git grep -n "stock:movement" crates/shoptet/src/` and `git grep -n "MAX_TEMPLATE_INCLUDE_CHARS" crates/shoptet/src/template_include.rs` each return >= 1 match.
- [ ] All four verification commands (`fmt`, `clippy`, `test`, `deny`) pass with exit code `0`.
