# Brief `06c` — Shopify Connector (GraphQL Admin API, GDPR Privacy, Billing API) & Theme App Extension

*Paste everything below the line into your implementing AI on a clean branch off `main` after `06b` is merged.*

---

## 1. Explicit Scope Boundary

* **Files to create or edit**
  * `crates/shopify/src/client.rs` (**GraphQL Admin API only** — never REST Admin API — with GraphQL cost-throttle awareness, `429` retry, explicit connect/request timeouts, and redacted token `Debug`)
  * `crates/shopify/src/oauth.rs` (OAuth install/callback + Shopify App Bridge HS256 JWT session-token verification using `hmac`/`sha2`/`subtle`)
  * `crates/shopify/src/privacy.rs` (mandatory GDPR webhooks: `customers/data_request`, `customers/redact`, `shop/redact` with constant-time base64 HMAC-SHA256 verification and `data_requests` / `uninstalled` handling)
  * `crates/shopify/src/orders.rs` (`OrderSource` impl for `orders/create` & `orders/cancelled` storing **minimal PII**: `external_id`, `revenue_minor`, `currency`, `items_json` only — zero customer names, emails, or addresses!)
  * `crates/shopify/src/billing.rs` (Shopify GraphQL Billing API `appSubscriptionCreate` / `appSubscriptionCancel` helpers with integer minor-unit pricing)
  * `crates/shopify/src/lib.rs` and `crates/shopify/README.md`
  * `crates/api/src/routes/shopify.rs`, `crates/api/src/routes/webhooks.rs`, and `crates/api/src/lib.rs` (mount `/connectors/shopify/install`, `/connectors/shopify/callback`, `/v1/webhooks/shopify/privacy`, and `orders/create` + `orders/cancelled` on `/v1/webhooks/shopify`)
  * `shopify-extension/` (Shopify Theme App Extension: `shopify.extension.toml`, `blocks/placement.liquid` server-rendering slide 1 from live Shopify product price/stock + metafield JSON for zero CLS, `blocks/app-embed.liquid` loading `sc.js`, and `extensions/thank-you/src/Checkout.jsx` stub for `thank_you_offer`)
  * `.env.example` (document `SHOPIFY_API_KEY`, `SHOPIFY_API_SECRET`, `SHOPIFY_API_VERSION`, `SHOPIFY_REDIRECT_URI`)
* **Explicitly out of scope**
  * New Postgres or ClickHouse migrations (`connector_installs`, `orders`, `data_requests`, `products`, `shops` already exist).
  * Deprecated Shopify REST Admin API endpoints (strictly forbidden by Shopify App Store policy).
  * Storing any shopper PII (names, emails, phones, shipping addresses).

## 2. Verbatim Contracts (Verified Against `main`)

### A. GraphQL-Only Client (`crates/shopify/src/client.rs`)

* Endpoint format: `https://{shop_domain}/admin/api/{SHOPIFY_API_VERSION}/graphql.json` (default `2026-01`, validated HTTPS-only outside loopback test constructor).
* Inspect `extensions.cost.throttleStatus.currentlyAvailable`; log `tracing::warn!` when `< 100` points and respect backoff on HTTP `429` / `THROTTLED` GraphQL error codes (max 3 retries, explicit `3s` connect / `10s` request timeouts).
* **Never** call `/admin/api/.../products.json` or any REST Admin endpoint.

### B. Minimal Protected Customer Data & Mandatory GDPR Webhooks (`crates/shopify/src/privacy.rs`, `orders.rs`)

| Webhook Topic | Action | Stored Data |
| :--- | :--- | :--- |
| `orders/create` | Verify HMAC-SHA256 → parse `id`, `current_total_price`, `currency`, `line_items[].product_id` → upsert into `orders` (`verified = true`) | **Zero customer PII** (`customer`, `email`, `billing_address`, `shipping_address` discarded immediately) |
| `orders/cancelled` | Verify HMAC-SHA256 → mark `orders.reversed_at = NOW()`, `attribution_pending = TRUE` | Order ID only |
| `customers/data_request` | Verify HMAC-SHA256 → insert row in `data_requests` (`request_type = 'access'`, `status = 'completed'`) noting we store zero customer PII → `200 OK` | Request audit row only |
| `customers/redact` | Verify HMAC-SHA256 → insert row in `data_requests` (`request_type = 'erasure'`, `status = 'completed'`) → `200 OK` | Request audit row only |
| `shop/redact` | Verify HMAC-SHA256 → wipe `connector_installs.encrypted_token`, raise `shops.kill_switch = TRUE`, transition install → `Uninstalled` / record `data_requests` (`erasure`) → `200 OK` | Audit row only |

### C. Theme App Extension (`shopify-extension/blocks/placement.liquid`)

* Reads setup JSON from `shop.metafields.merchant.setup.value`.
* **Server-renders slide 1 in Liquid** using live Shopify `all_products[handle]` price and `product.available` (zero CLS, never stale prices, never out-of-stock), then hydrates rotation & measurement via `sc.js` loaded by `blocks/app-embed.liquid`.
* Adds visible `"Sponsored"` badge + `rel="sponsored noopener"` on sponsor-paid candidates; omits `compare_at_price` unless explicitly marked compliant.

## 3. Critical Traps — Do NOT Do These

* **Do NOT call any Shopify REST Admin API endpoint** — GraphQL Admin API only.
* **Do NOT persist customer emails, names, addresses, or IPs from Shopify webhooks.**
* **Do NOT skip HMAC-SHA256 verification on GDPR privacy webhooks** — Shopify's automated app review explicitly tests invalid HMAC rejection (`401 Unauthorized`) on all three privacy endpoints!
* **Do NOT use `f32`/`f64` for subscription or order amounts** — use `sc_core::money::parse_decimal_to_minor`.
* **Do NOT hold a `sqlx::Transaction` across any `reqwest` call or use `sqlx::query!` / `.unwrap()` outside tests.**

## 4. Ordered Implementation Steps With Checkpoints

1. **GraphQL Client, OAuth/JWT & Billing (`crates/shopify/src/client.rs`, `oauth.rs`, `billing.rs`):** Implement GraphQL client with `THROTTLED` retry, App Bridge JWT verification (`subtle::ConstantTimeEq`), and Billing API mutation helpers + loopback tests.
   * *Checkpoint:* `cargo test -p sc-shopify`
2. **GDPR Privacy & Minimal-PII Orders (`crates/shopify/src/privacy.rs`, `orders.rs`, `crates/api/src/routes/shopify.rs`, `webhooks.rs`):** Wire all routes and add live Postgres tests proving `401` on bad HMAC and zero PII persistence.
   * *Checkpoint:* `cargo test -p sc-api`
3. **Theme App Extension (`shopify-extension/`):** Author `shopify.extension.toml`, `blocks/placement.liquid`, `blocks/app-embed.liquid`, and `extensions/thank-you/src/Checkout.jsx`.
   * *Checkpoint:* `cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace && cargo deny --all-features check`

## 5. Mandatory Test Matrix

| Test Case | Input | Expected Output / Side Effect |
| :--- | :--- | :--- |
| **GDPR invalid HMAC rejected** | `POST /v1/webhooks/shopify/privacy` with wrong `X-Shopify-Hmac-Sha256` | `401 Unauthorized`; zero DB writes |
| **GDPR `shop/redact` & `customers/redact`** | Valid HMAC payloads for all 3 GDPR topics | `200 OK`; `data_requests` rows inserted; `shop/redact` wipes token & sets `kill_switch = TRUE` |
| **Minimal-PII `orders/create`** | Payload containing `customer.email`, `shipping_address`, `current_total_price: "49.90"`, `currency: "EUR"` | `orders` row has `revenue_minor = 4990`, `verified = true`, and zero customer PII columns/values |
| **GraphQL `THROTTLED` retry** | Mock returns `{"errors":[{"extensions":{"code":"THROTTLED"}}]}` once then `200` data | Client backs off and succeeds on retry 2 |
| **App Bridge JWT verification** | Valid HS256 JWT vs. expired JWT vs. tampered signature | Valid extracts `dest` shop domain; expired/tampered returns `401` |

## 6. Orchestrator Review Checklist

- [ ] `git grep -ni "/admin/api/.*/products\.json" crates/shopify/` returns **0 matches** (GraphQL only).
- [ ] `git grep -ni shoptet\|shopify crates/core/` matches only the `Platform` enum variants.
- [ ] All 3 GDPR webhooks return `401` on invalid HMAC and `200` on valid HMAC.
- [ ] `shopify-extension/blocks/placement.liquid` server-renders slide 1 from live Shopify product price/availability.
- [ ] All four Rust checks (`fmt`, `clippy`, `test`, `deny`) and live `sc-api` tests pass.
