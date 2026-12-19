# Brief `09l` — Shopify Multi-Line Bulk JSONL Assembler, Bounded Bulk Sync, Active Billing & 3-Gate Publisher Parity

*Paste everything below the line into your implementing AI on a clean branch off `main` (Phase 2 — after `09k` is merged; does not block Shoptet + Web-Embed v1 launch).*

---

## 1. Explicit Scope Boundary

* **Allowed files to edit:**
  * `crates/shopify/src/bulk_sync.rs`
  * `crates/shopify/src/billing.rs`
  * `crates/shopify/src/publisher.rs`
  * `crates/api/src/routes/shopify.rs` *(bootstrap `catalog_feeds` row on Shopify OAuth install so nightly drift picks up the shop)*
  * `crates/workers/src/catalog_drift.rs` *(wire `CloudflarePurger` into `ShopifyPublisher` and pass `PgPool` / config into `ShopifyBulkCatalogSync`)*
* **Explicitly out of scope:** `crates/shoptet`, `crates/web-embed`, `sdk/`, `shopify-extension/`.

## 2. Verbatim Contracts (Verified Against `main`)

### A. Valid `2026-01` GraphQL Bulk Query, `O(1)` Parent+Child JSONL Assembler & Dynamic `shop.currency` (`crates/shopify/src/bulk_sync.rs`)

* Set `pub const GRAPHQL_API_VERSION: &str = crate::client::DEFAULT_API_VERSION;` (`"2026-01"`).
* Rewrite `BULK_OPERATION_QUERY` with valid Shopify Admin GraphQL connections and camelCase fields:
  * `featuredMedia { preview { image { url } } }`
  * `variants { edges { node { id price compareAtPrice inventoryQuantity inventoryPolicy } } }`
* Implement `BulkStreamAssembler` holding **only the current parent `Product` in memory** (`O(1)` heap):
  * Folds subsequent child `ProductVariant` JSONL lines carrying `"__parentId": "gid://shopify/Product/{id}"` into the active parent's cheapest `price_minor` (parsed with `sc_core::money::currency_decimals(&shop.currency)`) and `in_stock` flag (`status == "active"` AND any variant has `inventoryQuantity > 0 || inventoryPolicy == "CONTINUE"`), while still supporting inline `variants` arrays so existing single-line fixtures keep passing.
  * Extracts `featuredMedia.preview.image.url` (validated via `validate_safe_href`; downgrade unsafe URLs to `None`) and falls back to `https://{shop_domain}/products/{handle}` when `onlineStoreUrl` is `null`.
  * Flushes each completed `UpsertProduct` with **`currency: shop.currency.trim().to_ascii_uppercase()`** (never hardcoded `"USD"`) and **`was_price_minor: None`** (EU Omnibus compliance).
* Optimize `LineSplitter` to scan byte offsets once per chunk and enforce `pub const MAX_BULK_LINE_BYTES: usize = 256 * 1024;`.
* **Bounded Bulk Operation Orchestration (`bulk_sync.rs`, `api/src/routes/shopify.rs`, `workers/src/catalog_drift.rs`):**
  * In `crates/api/src/routes/shopify.rs` (`shopify_callback`): after storing the encrypted OAuth token, ensure a `catalog_feeds` row exists for the shop (`feed_format = "shopify_bulk"`, `feed_url = format!("https://{shop_domain}/admin/api/{}/graphql.json", DEFAULT_API_VERSION)`) so nightly drift sweeps discover newly installed Shopify shops.
  * In `ShopifyBulkCatalogSync::sync`:
    * Look up `connector_installs.encrypted_token` for `(shop.tenant_id, shop.id, Platform::Shopify)`.
    * When a stored encrypted token exists and `TOKEN_ENCRYPTION_KEY` is configured: decrypt via `sc_db::crypto::decrypt_with_env_key`, construct a `ShopifyClient` for `shop.external_id`, trigger `bulkOperationRunQuery`, and poll `currentBulkOperation { id status errorCode url }` with a **bounded** budget (`MAX_BULK_POLL_ATTEMPTS = 15`, `2s` backoff = 30s cap; return a retryable error rather than stalling the drift loop indefinitely if still `RUNNING`), then stream the signed `https://` `url` through `LineSplitter` + `BulkStreamAssembler` upserting in batches of 500.
    * When no connector token is present (local test harnesses using a pre-seeded `catalog_feeds.feed_url`), fall back cleanly to streaming `feed.feed_url` (guarded by `sc_core::net::is_forbidden_feed_ip` unless loopback is enabled).

### B. Active Subscription Verification (`crates/shopify/src/billing.rs`)

* Add `ACTIVE_SUBSCRIPTIONS_QUERY` (`currentAppInstallation { activeSubscriptions { id name status test } }`).
* Add `pub async fn verify_active_subscription(client: &ShopifyClient, expected_id: Option<&str>, allow_test: bool) -> anyhow::Result<Option<ActiveSubscription>>` returning `Some(sub)` only when `sub.status.eq_ignore_ascii_case("ACTIVE")`, `(!sub.test || allow_test)`, and `expected_id.is_none_or(|id| sub.id == id)`.

### C. 3-Gate `ShopifyPublisher` Parity (`crates/shopify/src/publisher.rs`, `crates/workers/src/catalog_drift.rs`)

* Upgrade `ShopifyPublisher` to match `WebEmbedPublisher`'s 3 fail-closed gates:
  1. Version non-regression (`setup.version >= existing_version` read from `/v/{shop}.json`),
  2. Byte-for-byte read-back verification of both `/s/{shop}.json` and `/v/{shop}.json`,
  3. `CdnPurge` hook wired to `CloudflarePurger::from_env()?` inside `PlatformPublishers::new` (`crates/workers/src/catalog_drift.rs`).

## 3. Critical Traps — Do NOT Do These

* **Never promote Shopify `compareAtPrice` to `was_price_minor`** (`AGENTS.md` §4 EU Omnibus rule).
* **Never buffer an entire bulk JSONL file in RAM:** flush each completed parent `Product` as soon as the next parent arrives (plus `finish()` at EOF) and upsert in 500-item chunks.
* **Never block the drift worker indefinitely polling Shopify:** keep polling strictly bounded and retryable.
* **No `.unwrap()` / `.expect()` outside `#[cfg(test)]`.**

## 4. Ordered Implementation Steps with Checkpoints

1. Rewrite `BULK_OPERATION_QUERY`, `BulkStreamAssembler`, bounded `LineSplitter`, and bounded bulk orchestration in `crates/shopify/src/bulk_sync.rs`.
   Checkpoint: `cargo test -p sc-shopify bulk_sync::tests`
2. Add `verify_active_subscription` in `crates/shopify/src/billing.rs`.
   Checkpoint: `cargo test -p sc-shopify billing::tests`
3. Upgrade `ShopifyPublisher`, bootstrap `catalog_feeds` in `crates/api/src/routes/shopify.rs`, and wire `CloudflarePurger` in `crates/workers/src/catalog_drift.rs`.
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
| Multi-line `__parentId` JSONL | 1 `Product` line + 2 child `ProductVariant` lines (`__parentId`) on a `CZK` shop | Emits 1 `UpsertProduct` with min variant price, `in_stock == true`, `currency == "CZK"`, `was_price_minor == None`, `image_url == Some(...)` |
| Unbounded JSONL line cap | `300 KiB` chunk without `\n` | Rejected at `MAX_BULK_LINE_BYTES` (`256 KiB`) |
| Test subscription in prod | `verify_active_subscription` with `test: true, allow_test: false` | Returns `Ok(None)` |
| `ShopifyPublisher` version regression | Publish v4, then attempt v3 | v3 rejected; `CdnPurge` is NOT called |

## 6. Orchestrator Review Checklist

- [ ] `git grep -n '"USD"' crates/shopify/src/bulk_sync.rs` returns **0 matches** outside `#[cfg(test)]`.
- [ ] `git grep -n "2025-01" crates/shopify/` returns **0 matches**.
- [ ] `ShopifyPublisher` enforces version non-regression and byte-for-byte read-back of `/s/` and `/v/` before purging.
- [ ] All four verification commands (`fmt`, `clippy`, `test`, `deny`) pass with exit code `0`.
