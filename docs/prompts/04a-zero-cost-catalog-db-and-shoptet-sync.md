# Brief `04a` — Zero-Cost Catalog DB, O(1) Shoptet Webhook Filter & Streaming XML Feed Sync

*Paste everything below the line into your implementing AI on a clean branch off `main`.*

---

## 1. Explicit Scope Boundary

* **Files to create or edit**
  * `Cargo.toml` (add `aes-gcm`, `hmac`, `subtle`, `quick-xml` to `[workspace.dependencies]`; `sha2 = "0.10"` is already present on `main` — do not duplicate it; all MIT/Apache-2.0/BSD-3-Clause compatible with `deny.toml`)
  * `.env.example` (document `TOKEN_ENCRYPTION_KEY` — 64 hex chars / 32 bytes for AES-256-GCM)
  * `crates/core/src/limits.rs` (add catalog/webhook timing constants)
  * `crates/db/migrations/0006_catalog_sync_and_active_skus.sql` (new additive migration with enforced RLS — migrations `0001`–`0005` are already applied on `main`)
  * `crates/db/src/crypto.rs` (shared AES-256-GCM `encrypt_secret` / `decrypt_secret` helper keyed by `TOKEN_ENCRYPTION_KEY`, storing `12-byte random nonce || ciphertext+tag` so `catalog_feeds.encrypted_hmac_key` and `connector_installs.encrypted_token` share one format)
  * `crates/db/src/repos/mod.rs` and `crates/db/src/repos/products.rs` (new tenant-scoped product & active-SKU repository, including `sync_advertised_products`)
  * `crates/shoptet/Cargo.toml`, `crates/shoptet/src/lib.rs`, `crates/shoptet/src/feed.rs`, `crates/shoptet/src/webhooks.rs`
  * `crates/api/Cargo.toml`, `crates/api/src/routes/mod.rs`, `crates/api/src/routes/webhooks.rs`, and `crates/api/src/lib.rs` (mount `POST /v1/webhooks/shoptet` on `build_router`)
* **Explicitly out of scope**
  * Background outbox polling, debounce timers, and CDN/template publishing (`crates/workers` is untouched until `04b`).
  * `crates/shopify`, `crates/web-embed`, and `sdk/` (`sc.js`).

## 2. Verbatim Contracts (Verified Against `main`)

### A. Constants in `crates/core/src/limits.rs`

Append to existing `crates/core/src/limits.rs` (alongside `PUBLISH_DEBOUNCE = 2s` and `STALE_GRACE_WINDOW = 10m`):

```rust
/// Coalescing window for catalog/stock webhook bursts (30 seconds).
pub const CATALOG_BURST_DEBOUNCE: Duration = Duration::from_secs(30);

/// Hard response timeout budget for incoming platform webhooks (3 seconds; Shopify/Shoptet max is 5s).
pub const WEBHOOK_RESPONSE_BUDGET: Duration = Duration::from_secs(3);

/// Nightly XML/bulk catalog drift-reconciliation interval (24 hours).
pub const NIGHTLY_FEED_SYNC_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// Maximum compressed/uncompressed XML feed body accepted in streaming sync (64 MiB).
pub const MAX_CATALOG_FEED_BYTES: usize = 64 * 1024 * 1024;

/// Number of extra in-stock backup products packed per product placement for client self-healing.
pub const PLACEMENT_BACKUP_PRODUCTS: usize = 2;
```

### B. Migration `crates/db/migrations/0006_catalog_sync_and_active_skus.sql`

Matches `0001_init.sql` (`products`, `shops`, `outbox`) and `0003_session_resolver.sql` / `0005_pacing_targets.sql` (`sc_*` `SECURITY DEFINER` pre-tenant helpers with `REVOKE ALL ... FROM PUBLIC` under `NOBYPASSRLS`):

```sql
-- Step 4a: Zero-cost catalog feed state, active advertised-SKU lookup, and pre-RLS webhook resolver.
-- Additive-only migration (expand -> migrate -> contract).

CREATE TABLE IF NOT EXISTS catalog_feeds (
    shop_id              BIGINT PRIMARY KEY REFERENCES shops(id) ON DELETE CASCADE,
    tenant_id            BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    feed_url             TEXT NOT NULL CHECK (feed_url LIKE 'https://%'),
    lang                 TEXT NOT NULL DEFAULT 'cs',
    etag                 TEXT,
    last_modified        TEXT,
    webhook_secret_hash  BYTEA,
    encrypted_hmac_key   BYTEA,
    last_synced_at       TIMESTAMPTZ,
    updated_at           TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- O(1) filter so stock webhooks for non-advertised SKUs short-circuit in <1 ms.
CREATE TABLE IF NOT EXISTS advertised_products (
    tenant_id     BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id       BIGINT NOT NULL REFERENCES shops(id) ON DELETE CASCADE,
    ext_id        TEXT NOT NULL,
    line_item_id  BIGINT NOT NULL REFERENCES line_items(id) ON DELETE CASCADE,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (shop_id, ext_id, line_item_id)
);
CREATE INDEX IF NOT EXISTS advertised_products_lookup_idx
    ON advertised_products (tenant_id, shop_id, ext_id);

ALTER TABLE catalog_feeds ENABLE ROW LEVEL SECURITY;
ALTER TABLE catalog_feeds FORCE ROW LEVEL SECURITY;
CREATE POLICY catalog_feeds_tenant_isolation ON catalog_feeds
    USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::BIGINT)
    WITH CHECK (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::BIGINT);

ALTER TABLE advertised_products ENABLE ROW LEVEL SECURITY;
ALTER TABLE advertised_products FORCE ROW LEVEL SECURITY;
CREATE POLICY advertised_products_tenant_isolation ON advertised_products
    USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::BIGINT)
    WITH CHECK (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::BIGINT);

-- Resolves incoming webhook (platform, external_id) to (tenant_id, shop_id, encrypted_hmac_key)
-- before app.tenant_id is known, matching sc_resolve_session() in 0003_session_resolver.sql.
CREATE OR REPLACE FUNCTION sc_resolve_shop_webhook_target(
    p_platform TEXT,
    p_external_id TEXT
)
RETURNS TABLE (
    tenant_id BIGINT,
    shop_id BIGINT,
    currency CHAR(3),
    time_zone TEXT,
    encrypted_hmac_key BYTEA
)
LANGUAGE sql
STABLE
SECURITY DEFINER
SET search_path = public, pg_temp
AS $$
    SELECT s.tenant_id, s.id, s.currency, s.time_zone, cf.encrypted_hmac_key
    FROM shops s
    LEFT JOIN catalog_feeds cf ON cf.shop_id = s.id AND cf.tenant_id = s.tenant_id
    WHERE s.platform = p_platform
      AND s.external_id = p_external_id
    LIMIT 1;
$$;

REVOKE ALL ON FUNCTION sc_resolve_shop_webhook_target(TEXT, TEXT) FROM PUBLIC;
```

### C. Repository Signatures (`crates/db/src/repos/products.rs`)

```rust
use sc_core::TenantId;
use sqlx::PgPool;

#[derive(Debug, Clone)]
pub struct UpsertProduct {
    pub shop_id: i64,
    pub ext_id: String,
    pub lang: String,
    pub title: String,
    pub url: String,
    pub image_url: Option<String>,
    pub price_minor: i64,
    /// Must be `None` unless the platform explicitly supplied an EU Omnibus-compliant reference price
    /// strictly greater than `price_minor`.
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

pub async fn resolve_webhook_target(
    pool: &PgPool,
    platform: &str,
    external_id: &str,
) -> anyhow::Result<Option<WebhookTarget>>;

/// Checks `advertised_products`, updates `products.in_stock` if present, and enqueues a
/// bucketed `catalog.v1.dirty` outbox row ONLY when `ext_id` is actively advertised and state changed.
/// Returns `Ok(true)` if an outbox dirty signal was enqueued, `Ok(false)` if ignored.
pub async fn apply_webhook_stock_delta(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    ext_id: &str,
    in_stock: bool,
    debounce_bucket_secs: i64,
) -> anyhow::Result<bool>;

pub async fn upsert_products_batch(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    lang: &str,
    items: &[UpsertProduct],
    mark_missing_out_of_stock: bool,
) -> anyhow::Result<sc_core::SyncReport>;

/// Atomically replaces the active `advertised_products` rows for `shop_id` inside one tenant
/// transaction (`DELETE ... WHERE tenant_id = $1 AND shop_id = $2` followed by bulk `INSERT`).
/// Called by `04b` whenever a shop's `SetupDocument` compiles (covering primary + `n + 2` backup
/// SKUs) so `apply_webhook_stock_delta` always matches the exact live storefront SKU set.
pub async fn sync_advertised_products(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    entries: &[(String, i64)],
) -> anyhow::Result<usize>;
```

### D. Shoptet Webhook HTTP Contract (`POST /v1/webhooks/shoptet`)

Mount in `crates/api/src/routes/webhooks.rs` and wire into `crates/api/src/lib.rs::build_router` with `.layer(axum::extract::DefaultBodyLimit::max(64 * 1024))` (bypassing session-cookie auth since Shoptet authenticates via HMAC):

* **Headers:** `Shoptet-Webhook-Signature` (hex-encoded HMAC-SHA256 over raw request body bytes using the decrypted `encrypted_hmac_key`). Decode the hex header into `[u8; 32]` (case-insensitive) before comparing with `subtle::ConstantTimeEq`; if the header is missing or malformed hex, return `401 Unauthorized` immediately before querying the database.
* **Exact JSON Payload:**

```json
{
  "eshopId": 519812,
  "event": "stock:soldOut",
  "eventCreated": "2026-12-15T10:15:30+0100",
  "eventInstance": "7f9c2d10-1b4e-4f8a-9c2a-0193c8a4b211|variant-XL"
}
```

* **`eshopId` Deserialization:** Shoptet sends `eshopId` as a JSON integer (`519812`), while `shops.external_id` is `TEXT` (`"519812"`). Accept either JSON `u64` or string and normalize via `.to_string()`.
* **Variant Normalization Rule:** Shoptet sends `eventInstance` either as `"<productGuid>"` or `"<productGuid>|<variantCode>"`. Extract `product_ext_id = event_instance.split('|').next()` (and check both the full string and base `productGuid` against `advertised_products` so variant-level and product-level campaigns both match).
* **Supported Events:**
  * `"stock:soldOut"` | `"product:delete"` → `in_stock = false`
  * `"stock:inStock"` → `in_stock = true`
  * `"productVariantPrice:update"` → if advertised, enqueue `catalog.v1.dirty` with `"needs_price_refresh": true` (triggers single feed/item refresh in `04b`, never blindly trusts stale `was_price_minor`).
  * Any other event → return `200 OK` immediately (`{"status":"ignored"}`).
* **Outbox Idempotency Key (Prevents Outbox Bloat During Bursts):**
  Use `idempotency_key = format!("catalog_dirty:{shop_id}:{}", now_unix / debounce_bucket_secs)` with `INSERT INTO outbox ... ON CONFLICT (idempotency_key) DO NOTHING`. Five hundred webhooks within a 30-second bucket produce **exactly 1** `outbox` row.
* **Status Codes (Exact Check Order):**
  * `401 Unauthorized` — missing/non-hex `Shoptet-Webhook-Signature` header (checked before DB lookup) or invalid HMAC digest.
  * `400 Bad Request` — malformed JSON or body `> 64 KiB`.
  * `404 Not Found` — unknown `eshopId` (no matching `shops` row for `platform = 'shoptet'`).
  * `200 OK` — valid HMAC (whether SKU is advertised, non-advertised, or unknown event).

### E. Streaming XML Feed Parser & Money Parsing (`crates/shoptet/src/feed.rs`)

* Implement `sc_core::CatalogSource` for `ShoptetCatalogSync`.
* Send `If-None-Match` (when `etag` exists) and `If-Modified-Since` (when `last_modified` exists). On HTTP `304 Not Modified`, update `last_synced_at` and return `Ok(SyncReport { upserted: 0, removed: 0 })`.
* **Integer-Only Decimal Parser (Zero Floats):** Parse `<PRICE_VAT>` (e.g., `"1299,90"` or `"1299.90"`) with pure integer string splitting (`parse_decimal_to_minor(raw: &str, decimals: u8) -> Result<i64>`). Never parse through `f32`/`f64`.
* **EU Omnibus Guard (Czech Act No. 634/1992 Coll. § 12a / EU Directive 2019/2161):** **Ignore `<STANDARD_PRICE>` completely** — in Shoptet XML feeds `<STANDARD_PRICE>` is a merchant-editable RRP/reference price, not a legally audited 30-day lowest prior price. Set `was_price_minor = Some(prior_minor)` **only** when the XML item explicitly contains a verified EU Omnibus 30-day lowest-price field (e.g., `<OMNIBUS_PRICE>` / `<LOWEST_PRICE_30D>`) **and** `prior_minor > price_minor`; otherwise **always** store `was_price_minor = None`.

## 3. Critical Traps — Do NOT Do These

* **Do NOT use `sqlx::query!` or `sqlx::query_as!` compile-time macros** — the `rust` CI job runs `cargo clippy` without a live Postgres instance; use runtime `sqlx::query` / `sqlx::query_as` / `sqlx::query_scalar`.
* **Do NOT use `f32` or `f64` anywhere in XML price parsing** — `"19.99".parse::<f64>() * 100.0` violates `AGENTS.md` §4 money invariants.
* **Do NOT populate `was_price_minor` from Shoptet `<STANDARD_PRICE>`** — `<STANDARD_PRICE>` is an unverified RRP and exposing it as a crossed-out "was" price violates `AGENTS.md` §4 and EU Omnibus law.
* **Do NOT call `reqwest::Response::bytes_stream()`** — `Cargo.toml` enables `reqwest` with `features = ["json", "rustls"]` (no `stream` feature); stream chunks with `while let Some(chunk) = response.chunk().await?` into `quick_xml::Reader`.
* **Do NOT query `shops` directly before `begin_tenant_tx`** — `FORCE ROW LEVEL SECURITY` blocks direct `SELECT`s when `app.tenant_id` is unset; always call `SELECT * FROM sc_resolve_shop_webhook_target($1, $2)` first, then enter `sc_db::begin_tenant_tx(pool, TenantId(target.tenant_id))`.
* **Do NOT load the entire XML feed into a DOM tree or `String`** — stream tags with `quick_xml::Reader` over chunked bytes while enforcing `MAX_CATALOG_FEED_BYTES` so a 50 MB feed uses `< 4 MB` of heap.
* **Do NOT use `.unwrap()`, `.expect()`, `panic!()`, or `todo!()`** outside `#[cfg(test)]`.
* **Do NOT accept `http://` product or feed URLs** — validate every ingested product URL via `sc_core::ad_rules::validate_safe_href`.

## 4. Ordered Implementation Steps With Checkpoints

1. **Dependencies & Limits:** Add `aes-gcm`, `hmac`, `subtle`, and `quick-xml` to `[workspace.dependencies]` in `Cargo.toml` (`sha2` is already present), document `TOKEN_ENCRYPTION_KEY` in `.env.example`, and add constants to `crates/core/src/limits.rs`.
   * *Checkpoint:* `cargo deny --all-features check && cargo test -p sc-core`
2. **Database Migration, Crypto & Repository:** Write `crates/db/migrations/0006_catalog_sync_and_active_skus.sql`, `crates/db/src/crypto.rs`, and `crates/db/src/repos/products.rs` (including `ON CONFLICT (idempotency_key) DO NOTHING` outbox helper and `sync_advertised_products`).
   * *Checkpoint:* `cargo clippy -p sc-db --all-targets -- -D warnings && cargo test -p sc-db`
3. **Shoptet Streaming XML Parser & Webhook Verifier:** Implement `crates/shoptet/src/feed.rs` (integer minor-unit parser, strict EU Omnibus `<STANDARD_PRICE>` ignore, `response.chunk().await` streaming, `304 Not Modified` handling) and `crates/shoptet/src/webhooks.rs` (HMAC-SHA256 + variant splitting).
   * *Checkpoint:* `cargo test -p sc-shoptet`
4. **API Route Integration:** Wire `POST /v1/webhooks/shoptet` with `DefaultBodyLimit::max(64 * 1024)` in `crates/api/src/routes/webhooks.rs` and `crates/api/src/lib.rs::build_router`.
   * *Checkpoint:* `cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace && cargo deny --all-features check`

## 5. Mandatory Test Matrix

| Test Case | Input | Expected Output / Side Effect |
| :--- | :--- | :--- |
| **Invalid HMAC signature** | `POST /v1/webhooks/shoptet` with wrong `Shoptet-Webhook-Signature` | HTTP `401 Unauthorized`; 0 DB writes |
| **Unadvertised SKU `stock:soldOut`** | Valid HMAC, `eshopId: 519812`, `eventInstance: "sku-unadvertised"` | HTTP `200 OK`; 0 `outbox` rows created |
| **Advertised variant `stock:soldOut`** | Valid HMAC, `eventInstance: "guid-123\|var-XL"`, `guid-123` in `advertised_products` | HTTP `200 OK`; `products.in_stock = false`; 1 `outbox` row (`topic = "catalog.v1.dirty"`) |
| **Burst of 50 advertised webhooks in 5s** | 50 valid `stock:soldOut` calls within same 30s bucket | HTTP `200 OK` x50; all 50 SKUs marked `in_stock = false`; **exactly 1** `outbox` row stored |
| **Cross-tenant RLS isolation (`#[ignore]` live PG)** | Tenant B queries `catalog_feeds` and `advertised_products` inserted by Tenant A | `0` rows visible to Tenant B (`sc_rls_tester` role) |
| **XML feed `304 Not Modified`** | Mock HTTP server returns `304` when `If-None-Match: "v1"` matches | `SyncReport { upserted: 0, removed: 0 }`; 0 product upserts |
| **EU Omnibus ignores `<STANDARD_PRICE>`** | `<PRICE_VAT>1 299,50</PRICE_VAT>` with `<STANDARD_PRICE>1 599,00</STANDARD_PRICE>` (higher RRP, no Omnibus field) | `price_minor = 129950`, `was_price_minor = None` |

## 6. Orchestrator Review Checklist

- [ ] `git grep -n "sqlx::query!" crates/` returns **0 matches**.
- [ ] `git grep -nE "\.unwrap\(\)|\.expect\(|panic!\(|todo!\(" crates/shoptet/src crates/db/src crates/api/src` returns **0 matches** outside `#[cfg(test)]`.
- [ ] `git grep -nE "f32|f64" crates/shoptet/` returns **0 matches** (strict integer minor-unit parsing).
- [ ] `git grep -n "STANDARD_PRICE" crates/shoptet/src` never populates `was_price_minor` (EU Omnibus compliance).
- [ ] Both new tables in `0006_catalog_sync_and_active_skus.sql` include `ENABLE ROW LEVEL SECURITY` and `FORCE ROW LEVEL SECURITY`, and `sc_resolve_shop_webhook_target` revokes `PUBLIC`.
- [ ] All four CI checks (`cargo fmt`, `cargo clippy`, `cargo test`, `cargo deny`) pass green.
