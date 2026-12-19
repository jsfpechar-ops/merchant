# Brief `09r` — Shoptet Native API Protocol Fix: `Shoptet-Access-Token`, HMAC-SHA1 Webhook Key Renewal, `sendPayload: "full"` (`stock:movement` + Mass Webhooks), and `/api/products/snapshot`

*Paste everything below the line into your implementing AI on a clean branch off `main` (right after Brief `09q`; supersedes earlier `09d` Shoptet auth, webhook, and catalog-sync assumptions wherever Shoptet's official reply and OpenAPI contract differ).*

---

## 1. Explicit Scope Boundary

* **Goal:** Align `crates/shoptet` with Shoptet support's webhook/snapshot guidance (2026-12-17) and Shoptet's live API specification:
  * Two-tier addon token exchange (`Authorization: Bearer <oauth_token>` against the shop's OAuth server → 30-min `Shoptet-Access-Token` header on `api.myshoptet.com`, max 3 concurrent requests per token, plus retry on `423 Locked`).
  * Automatic `POST /api/webhooks/renew-signature-key` on install + constant-time 40-char hex **HMAC-SHA1** signature verification on `POST /v1/webhooks/shoptet`.
  * Real `POST /api/webhooks` batch registration schema (`{"data": [{"event": ..., "url": ..., "sendPayload": "full"}]}`) using real Shoptet events (`job:finished`, `product:create`, `product:update`, `product:massUpdate`, `product:delete`, `product:massDelete`, `stock:movement`, `stock:massMovement`, `order:create`, `order:update`, `addon:uninstall`).
  * Async `GET /api/products/snapshot` JSONL initial & fallback catalog sync (`job:finished` → `GET /api/jobs/{jobId}` → stream `resultUrl` JSONL), replacing regular XML feed polling for Shoptet shops.
* **Allowed files to edit or create:**
  * `Cargo.toml` and `crates/shoptet/Cargo.toml` *(add `sha1 = "0.10"`, matching `sha2 = "0.10"` / `hmac = "0.12"` from RustCrypto)*
  * `crates/db/migrations/0018_products_sku_code.sql` *(new additive migration)*
  * `crates/shoptet/src/client.rs`
  * `crates/shoptet/src/oauth.rs`
  * `crates/shoptet/src/webhooks.rs`
  * `crates/shoptet/src/orders.rs`
  * `crates/shoptet/src/snapshot.rs` *(new)* and `crates/shoptet/src/lib.rs`
  * `crates/api/src/routes/{connectors,webhooks}.rs` and `crates/workers/src/catalog_drift.rs` *(wire snapshot sync, new webhook variants, and fast `< 3 s` webhook ack)*
* **Explicitly OUT of scope:** Keep `crates/shoptet/src/feed.rs` intact as an offline/XML fallback helper so existing XML unit tests continue compiling and passing.

## 2. Verbatim Contracts & Signatures

### A. `Shoptet-Access-Token` Header, Concurrency Limit & `423 Locked` (`crates/shoptet/src/client.rs`)

* Shoptet API calls to `https://api.myshoptet.com/api/*` must send header `Shoptet-Access-Token: <api_access_token>` (or `Shoptet-Private-API-Token` when configured for a Premium pilot shop), **not** `Authorization: Bearer`.
* `Authorization: Bearer <oauth_access_token>` is used only against the shop's OAuth server endpoint (`https://{eshop_domain}/action/OAuthServer/getAccessToken`) to mint a 30-minute (`1800 s`) `api_access_token`:

```rust
pub const API_TOKEN_HEADER: &str = "Shoptet-Access-Token";
pub const MAX_CONCURRENT_PER_TOKEN: usize = 3; // Shoptet nginx limit_conn per_token 3 -> 429
```

* Enforce `MAX_CONCURRENT_PER_TOKEN` via a per-token `tokio::sync::Semaphore` and treat HTTP `423 Locked` as retryable alongside `429` and `503`.

### B. Webhook Registration & `renew-signature-key` (`crates/shoptet/src/client.rs`, `oauth.rs`)

* `POST https://api.myshoptet.com/api/webhooks/renew-signature-key` returns `{"data": {"signatureKey": "..."}}`. Call this during OAuth install (`shoptet_callback`), encrypt `signatureKey` via `sc_db::crypto::encrypt_with_env_key`, and store it in `catalog_feeds.encrypted_hmac_key` (or the connector install secret column).
* `POST https://api.myshoptet.com/api/webhooks` request body:

```rust
#[derive(Debug, Clone, serde::Serialize)]
pub struct WebhookRegistrationItem<'a> {
    pub event: &'a str,
    pub url: &'a str,
    #[serde(rename = "sendPayload", skip_serializing_if = "Option::is_none")]
    pub send_payload: Option<&'a str>, // Some("full") where supported
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct WebhookRegistrationBatch<'a> {
    pub data: Vec<WebhookRegistrationItem<'a>>,
}
```

* Exact `WEBHOOK_SPECS` to register on install (`crates/shoptet/src/oauth.rs`) — **`job:finished` MUST be registered first** so `GET /api/products/snapshot` does not fail with `403`:

| Event | `sendPayload` | Purpose |
| :--- | :--- | :--- |
| `"job:finished"` | `None` | Required by Shoptet before calling async `/api/products/snapshot` |
| `"product:create"` | `Some("full")` | Real-time new SKU insert without extra `GET` |
| `"product:update"` | `Some("full")` | Real-time price/title/visibility/Omnibus update (fallback to `GET /api/products/{guid}` if payload omitted) |
| `"product:massUpdate"` | `None` | Bulk product edits (parallel single webhooks end Q1 2027) |
| `"product:delete"` | `None` | Mark SKU removed / out of stock |
| `"product:massDelete"` | `None` | Bulk product deletions |
| `"stock:movement"` | `Some("full")` | Real-time stock delta (`actualAmount > 0` → in stock, `<= 0` → out of stock) |
| `"stock:massMovement"` | `Some("full")` | Bulk stock movements (`id`, `productCode`, `actualAmount`, `amountChange` list; mandatory before end of Q1 2027) |
| `"order:create"` | `Some("full")` | Platform-verified order attribution with zero extra API call |
| `"order:update"` | `Some("full")` | Reverses attribution when order status transitions to cancelled/storno |
| `"addon:uninstall"` | `None` | Immediate token wipe + `shops.kill_switch = true` |

### C. HMAC-SHA1 Webhook Signature Verification (`crates/shoptet/src/webhooks.rs`)

* Shoptet calculates `Shoptet-Webhook-Signature` as lowercase 40-char hex `HMAC-SHA1(raw_body, signatureKey)`:

```rust
/// Verifies Shoptet's documented 40-char hex HMAC-SHA1 signature in constant time
/// (also accepts 64-char hex HMAC-SHA256 if configured in local test harnesses).
pub fn verify_shoptet_signature(secret: &[u8], body: &[u8], header: &str) -> bool
```

* Test directly against Shoptet's official documentation vector:
  * `body`: `r#"{"eshopId":315185,"event":"addon:uninstall","eventCreated":"2019-09-23T22:01:36+0200","eventInstance":"315185"}"#`
  * `secret`: `b"61d1175f54c47dd67df14c17002a17b2"`
  * `expected`: `"a0e0a3e7689bd4c80e4d6ffcccb05235b864e1d0"`
* Extend `ShoptetWebhook` with `#[serde(default)] pub payload: Option<serde_json::Value>` (or `data`) so full-payload notifications (`product:update`, `stock:movement`, `stock:massMovement`, `order:create`) parse inline in `< 5 ms` without blocking Shoptet's 4-second webhook timeout. Always enqueue heavy work (fetching missing detail or downloading a `job:finished` snapshot) to the outbox / background worker and return `200 OK` immediately.

### D. Async Product Snapshot Sync (`crates/shoptet/src/snapshot.rs`)

* `request_products_snapshot(client, api_token)` calls `GET https://api.myshoptet.com/api/products/snapshot?include=images,perStockAmounts,flags` → records `jobId`.
* When `job:finished` arrives for `jobId`, the worker calls `GET https://api.myshoptet.com/api/jobs/{jobId}` → validates `resultUrl` (`https://` + DNS-pinning SSRF guard) → streams the JSONL file line-by-line using a bounded `LineSplitter` (`MAX_CATALOG_FEED_BYTES = 64 MiB`, `MAX_LINE_BYTES = 256 KiB`), mapping each product's `guid` (`ext_id`), `code` (`sku_code`, so `stock:movement.productCode` resolves cleanly to `guid`), `name`, `url`, `images[0].cdnName` (via `cdnPath`), integer `price_minor`, EU-Omnibus-compliant `was_price_minor` (`None` unless audited 30-day low is explicitly present and `> price`), and `in_stock`.
* Reduce Shoptet drift sweep cadence from frequent polling to a weekly/low-frequency reconciliation fallback (e.g., 7 days), relying on `product:*` and `stock:*` webhooks as primary real-time sync.

## 3. Critical Traps — Do NOT Do These

* **Do NOT block inside `/v1/webhooks/shoptet` for network calls:** Shoptet retries webhooks if you do not respond `200` within 4 seconds; enqueue snapshot downloads or fallback `GET /api/products/{guid}` fetches to background tasks.
* **Do NOT call `GET /api/products/snapshot` before registering `job:finished`:** Shoptet returns `403 Forbidden` if `job:finished` is not active for that shop.
* **Do NOT forget `productCode <-> guid` mapping:** `stock:movement` and `stock:massMovement` payloads identify variants by `productCode`, whereas `product:update` and `product:delete` `eventInstance` use `guid`. Add `sku_code TEXT` (`0018_products_sku_code.sql` with index on `(tenant_id, shop_id, sku_code)`) so `stock:movement` updates `in_stock` in O(1).
* **Do NOT store customer PII from `order:create` full payloads:** When `sendPayload: "full"` delivers the complete Shoptet order entity, drop `email`, `phone`, `billingAddress`, `deliveryAddress`, and `customerGuid` during deserialization — persist only `code`, `price.withVat` (`revenue_minor`), `price.currencyCode`, `creationTime`, and `items[].productGuid`/`code`.
* **Do NOT use `sqlx::query!` macros or `.unwrap()` / `.expect()` outside `#[cfg(test)]`.**

## 4. Ordered Implementation Steps with Checkpoints

1. Add `sha1 = "0.10"` to workspace `Cargo.toml` and `crates/shoptet/Cargo.toml`; verify `cargo deny --all-features check` passes immediately.
2. Implement `verify_shoptet_signature` (HMAC-SHA1 + Shoptet's official test vector), full-payload `ShoptetWebhook` struct, and the 11 official Shoptet event classifications in `crates/shoptet/src/webhooks.rs` & `oauth.rs`.
   Checkpoint: `cargo test -p sc-shoptet`
3. Update `crates/shoptet/src/client.rs` to use `Shoptet-Access-Token`, 3-connection per-token `Semaphore`, `423 Locked` backoff, `POST /api/webhooks/renew-signature-key`, and `{"data": [...]}` webhook batch registration.
   Checkpoint: `cargo test -p sc-shoptet`
4. Add additive migration `crates/db/migrations/0018_products_sku_code.sql` (`ALTER TABLE products ADD COLUMN IF NOT EXISTS sku_code TEXT; CREATE INDEX IF NOT EXISTS products_sku_code_idx ON products (tenant_id, shop_id, sku_code);`) and implement `crates/shoptet/src/snapshot.rs` JSONL streaming sync + `job:finished` worker handler.
   Checkpoint: `cargo test -p sc-db -p sc-shoptet -p sc-workers -p sc-api`
5. Run all four mandatory gates:
   ```sh
   cargo fmt --all --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   cargo deny --all-features check
   ```

## 5. Mandatory Test Matrix

| Test Case | Input / Setup | Expected Output / Status |
| :--- | :--- | :--- |
| Official Shoptet HMAC-SHA1 vector (`webhooks.rs`) | `verify_shoptet_signature(b"61d1175f54c47dd67df14c17002a17b2", br#"{"eshopId":315185,"event":"addon:uninstall","eventCreated":"2019-09-23T22:01:36+0200","eventInstance":"315185"}"#, "a0e0a3e7689bd4c80e4d6ffcccb05235b864e1d0")` | `true`; tampered body or key returns `false` |
| Webhook registration schema (`client.rs`) | `register_webhooks` | Sends `Shoptet-Access-Token` header and body `{"data":[{"event":"job:finished","url":"..."},{"event":"product:update","url":"...","sendPayload":"full"}, ...]}` with `job:finished` present |
| `stock:movement` & `stock:massMovement` (`webhooks.rs`) | Single `stock:movement` (`actualAmount: "0.00"`); `stock:massMovement` with 3 items | Single marks matching `sku_code` out of stock and enqueues `catalog.v1.dirty` if advertised; mass updates all 3 SKUs in one batch |
| `order:create` full-payload PII stripping (`orders.rs`) | `order:create` payload containing `email`, `billingAddress.fullName`, `phone`, `deliveryAddress` | Persists verified order with zero customer PII in `orders.items_json` |
| Snapshot JSONL streaming (`snapshot.rs`) | Stream 3 JSONL product lines | Populates `ext_id` (`guid`), `sku_code` (`code`), `price_minor`, `in_stock`, and `was_price_minor: None` when no audited 30-day low exists |

## 6. Orchestrator Review Checklist

- [ ] `git grep "Shoptet-Access-Token" crates/shoptet/src/client.rs` returns `>= 1` match, and `api.myshoptet.com` calls no longer send `Authorization: Bearer`.
- [ ] `git grep "stock:soldOut\|stock:inStock" crates/shoptet/` returns `0` matches in `WEBHOOK_SPECS` registration (replaced by `stock:movement` and `stock:massMovement`).
- [ ] `git grep "sendPayload" crates/shoptet/src/` confirms `"full"` payload registration on product, stock, and order webhooks.
- [ ] `POST /api/webhooks/renew-signature-key` is called during Shoptet OAuth callback and verified via constant-time HMAC-SHA1.
- [ ] `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, and `cargo deny --all-features check` all pass with 0 warnings.
