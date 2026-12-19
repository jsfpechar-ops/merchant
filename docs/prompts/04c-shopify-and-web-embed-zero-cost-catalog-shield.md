# Brief `04c` — Shopify & Web-Embed Zero-Cost Catalog Shield

*Paste everything below the line into your implementing AI on a clean branch off `main` after `04a` and `04b` are merged.*

---

## 1. Explicit Scope Boundary

* **Files to create or edit**
  * `Cargo.toml` (add `base64` to `[workspace.dependencies]` if not already directly exposed for Shopify base64 HMAC-SHA256 verification)
  * `crates/shopify/Cargo.toml`, `crates/shopify/src/lib.rs`, `crates/shopify/src/webhooks.rs`, `crates/shopify/src/bulk_sync.rs`, `crates/shopify/src/publisher.rs`
  * `crates/web-embed/Cargo.toml`, `crates/web-embed/src/lib.rs`, `crates/web-embed/src/feed.rs`, `crates/web-embed/src/publisher.rs`
  * `crates/api/src/routes/webhooks.rs` and `crates/api/src/lib.rs` (mount `POST /v1/webhooks/shopify` on `build_router`)
  * `crates/workers/src/catalog_drift.rs` and `crates/workers/src/main.rs` (dispatch `Platform::Shopify` and `Platform::WebEmbed` alongside `Platform::Shoptet` using `sc_core::{CatalogSource, Publisher}`)
* **Explicitly out of scope**
  * `shopify-extension/` Liquid theme UI templates (`AGENTS.md` §3).
  * Modifying `crates/core` domain types (`crates/core` must remain 100% platform-neutral per `AGENTS.md` §4).

## 2. Verbatim Contracts (Verified Against `main`)

### A. Shopify Push Webhook Contract (`POST /v1/webhooks/shopify`)

Reuses `sc_resolve_shop_webhook_target('shopify', shop_domain)` and `apply_webhook_stock_delta` created in `04a` so non-advertised inventory updates short-circuit in `<1 ms` with **0 GraphQL cost points** and **0 CDN writes**:

* **Required Headers:**
  * `X-Shopify-Hmac-Sha256`: Base64-encoded HMAC-SHA256 over raw body bytes (verified in constant time via `subtle::ConstantTimeEq`). Missing/invalid base64 returns `401 Unauthorized` before DB lookup.
  * `X-Shopify-Shop-Domain`: Matches `shops.external_id` where `platform = 'shopify'` (e.g., `"brand-store.myshopify.com"`).
  * `X-Shopify-Topic`: `"products/update"` | `"products/delete"` (primary zero-lookup topics). Note: Shopify's `inventory_levels/update` carries only `inventory_item_id` (no `product_id`), so either return `200 OK {"status":"ignored"}` (relying on `products/update`, which Shopify fires on variant stock changes with full `id` + `variants[]`) or add an explicit `inventory_item_id -> ext_id` mapping table — **never** call Shopify GraphQL inside the webhook handler to resolve `inventory_item_id`.
* **Exact JSON Payloads:**
  * `products/update`:

```json
{
  "id": 8912345678901,
  "status": "active",
  "variants": [
    {
      "id": 45123456789012,
      "price": "1299.00",
      "compare_at_price": null,
      "inventory_quantity": 0,
      "inventory_policy": "deny"
    }
  ]
}
```

    Product `ext_id` is `id.to_string()`; `in_stock` is `status == "active" && variants.iter().any(|v| v.inventory_quantity > 0 || v.inventory_policy == "continue")`.
  * `products/delete`: `{"id": 8912345678901}` → `in_stock = false`.
* **Response Latency Budget:** Must respond within `WEBHOOK_RESPONSE_BUDGET` (`3 seconds`, below Shopify's 5-second timeout and 19-failure auto-delete threshold).
* **HTTP Status Codes:** `200 OK` (valid HMAC), `401 Unauthorized` (invalid/missing HMAC), `404 Not Found` (unknown shop domain), `400 Bad Request` (malformed JSON / body `> 256 KiB`).

### B. Shopify Nightly 10-Point JSONL Bulk Sync (`crates/shopify/src/bulk_sync.rs`)

Implements `sc_core::CatalogSource` for `ShopifyBulkCatalogSync`:

* Triggers 1 nightly GraphQL `bulkOperationRunQuery` (flat 10-point cost regardless of catalog size) and streams the resulting signed JSONL download URL line-by-line without loading the file into RAM.
* **EU Omnibus Guard on Shopify `compare_at_price`:** Because Shopify merchants frequently leave static, non-compliant `compare_at_price` values on variants permanently, `ShopifyBulkCatalogSync` **must** set `was_price_minor = None` by default unless `shops` / `catalog_feeds` explicitly enables Omnibus-verified compare-at metafield mapping (`AGENTS.md` §4: *"Never show a 'was' price unless the platform explicitly supplied a compliant one"*).

### C. Generic Website Conditional Feed Sync (`crates/web-embed/src/feed.rs`)

Implements `sc_core::CatalogSource` for `WebEmbedFeedSync`:

* Streams Google Merchant Center RSS 2.0 / Atom XML (`<g:id>`, `<title>`, `<link>`, `<g:image_link>`, `<g:price>`, `<g:availability>`) over `https://` using `If-None-Match` and `If-Modified-Since`.
* Maps `<g:availability>in_stock</g:availability>` (or `in stock`) → `in_stock = true`; all other values (`out_of_stock`, `preorder`, `backorder`) → `in_stock = false`.
* Always sets `was_price_minor = None` on unverified generic web feeds so non-Omnibus `<g:sale_price>` tags cannot trigger an EU Omnibus violation.

## 3. Critical Traps — Do NOT Do These

* **Do NOT put any Shopify or WebEmbed struct, header name, or enum variant inside `crates/core`** — `AGENTS.md` §4 mandates *"The core knows no platform"*.
* **Do NOT trust Shopify `compare_at_price` or Google Merchant `<g:price>` as an EU Omnibus `was_price_minor`** without explicit verified Omnibus provenance (`was_price_minor` defaults to `None`).
* **Do NOT perform outbound Shopify GraphQL calls inside the `POST /v1/webhooks/shopify` handler** — enqueue `catalog.v1.dirty` to `outbox` and return `200 OK` immediately so webhook responses stay `< 50 ms` (preventing Shopify's 5s timeout / 19-failure unsubscribe).
* **Do NOT use `f32`/`f64` for `"1299.00"` or `"1299.00 CZK"` price strings** — reuse the pure integer decimal parser.
* **Do NOT use `sqlx::query!` macros or `.unwrap()` / `.expect()` outside tests**.

## 4. Ordered Implementation Steps With Checkpoints

1. **Shopify Webhook & JSONL Streamer:** Implement `crates/shopify/src/webhooks.rs` (base64 HMAC-SHA256 + variant stock aggregation), `bulk_sync.rs` (`CatalogSource`), and `publisher.rs` (`Publisher`), and mount `POST /v1/webhooks/shopify` in `crates/api/src/routes/webhooks.rs` + `crates/api/src/lib.rs::build_router`.
   * *Checkpoint:* `cargo test -p sc-shopify -p sc-api`
2. **Web-Embed Conditional Feed & CDN Publisher:** Implement `crates/web-embed/src/feed.rs` (`CatalogSource` with `ETag`/`Last-Modified` `304` short-circuit) and `publisher.rs` (`Publisher` writing static `/s/{shop}.json` + `/v/{shop}.json`).
   * *Checkpoint:* `cargo test -p sc-web-embed`
3. **Platform-Neutral Worker Dispatch:** Register `Platform::Shopify` and `Platform::WebEmbed` trait implementations in `crates/workers/src/catalog_drift.rs` and `crates/workers/src/main.rs` behind `Arc<dyn CatalogSource>` and `Arc<dyn Publisher>`.
   * *Checkpoint:* `cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace && cargo deny --all-features check`

## 5. Mandatory Test Matrix

| Test Case | Input | Expected Output / Side Effect |
| :--- | :--- | :--- |
| **Shopify invalid base64 HMAC** | `POST /v1/webhooks/shopify` with invalid `X-Shopify-Hmac-Sha256` | HTTP `401 Unauthorized`; 0 DB writes |
| **Shopify unadvertised `products/update`** | Valid HMAC, non-advertised product `id: 999` | HTTP `200 OK` in `<5 ms`; `0` `outbox` rows |
| **Shopify advertised last-variant sold out** | Valid HMAC, advertised product `id: 891...`, all variants `inventory_quantity: 0, inventory_policy: "deny"` | HTTP `200 OK`; `products.in_stock = false`; `1` bucketed `catalog.v1.dirty` outbox row |
| **Shopify `compare_at_price` Omnibus block** | Variant JSONL carries `"price": "800.00", "compare_at_price": "1000.00"` without Omnibus proof | `price_minor = 80000`, `was_price_minor = None` |
| **WebEmbed Google XML `304` & availability** | Feed returns `304` on matching `ETag`; on `200`, `<g:availability>out_of_stock</g:availability>` | `304` yields `0` writes; `out_of_stock` sets `in_stock = false` and excludes SKU from next `SetupDocument` |

## 6. Orchestrator Review Checklist

- [ ] `git diff crates/core/` shows **0 platform-specific additions** (`crates/core` remains 100% platform-neutral).
- [ ] `git grep -n "sqlx::query!" crates/` returns **0 matches**.
- [ ] `git grep -nE "\.unwrap\(\)|\.expect\(|panic!\(|todo!\(" crates/shopify/src crates/web-embed/src crates/workers/src crates/api/src` returns **0 matches** outside `#[cfg(test)]`.
- [ ] `git grep -nE "f32|f64" crates/shopify/ crates/web-embed/` returns **0 matches**.
- [ ] All four CI checks (`cargo fmt`, `cargo clippy`, `cargo test`, `cargo deny`) pass.
