# Brief `09k` — Shopify GraphQL `X-Shopify-Access-Token` Fix, Raw-Query OAuth HMAC & JWT/GDPR Hardening

*Paste everything below the line into your implementing AI on a clean branch off `main` (Phase 2 — after `09c` is merged; does not block Shoptet + Web-Embed v1 launch).*

---

## 1. Explicit Scope Boundary

* **Allowed files to edit:**
  * `crates/shopify/src/client.rs`
  * `crates/shopify/src/oauth.rs`
  * `crates/shopify/src/orders.rs`
  * `crates/shopify/src/billing.rs` *(currency decimals only; active subscription query is in `09l`)*
  * `crates/shopify/src/privacy.rs`
  * `crates/shopify/src/webhooks.rs`
  * `crates/api/src/config.rs` *(block `SHOPIFY_ALLOW_LOOPBACK` outside `dev`)*
  * `crates/api/src/routes/shopify.rs` *(use raw-query OAuth HMAC verification)*
  * `crates/api/src/routes/webhooks.rs` *(handle renamed `ShopifyEvent` variants & misrouted GDPR topics)*
* **Explicitly out of scope:** `crates/shopify/src/{bulk_sync,publisher}.rs` (covered in `09l`); `crates/shoptet`; `sdk/`.

## 2. Verbatim Contracts (Verified Against `main`)

### A. Fix `X-Shopify-Access-Token` Header & Loopback Guard (`crates/shopify/src/client.rs`, `crates/api/src/config.rs`)

* Add `pub const ACCESS_TOKEN_HEADER: &str = "X-Shopify-Access-Token";` in `crates/shopify/src/client.rs`.
* Rename `bearer: Option<String>` on `TransportRequest` to `access_token: Option<String>` and send `.header(ACCESS_TOKEN_HEADER, token)` in `ReqwestTransport::send` (**never** `.bearer_auth(...)` — Shopify Admin GraphQL returns `401` on `Authorization: Bearer`).
* In `crates/api/src/config.rs` (`validate_loopback_config` / `AppConfig::from_env`): also reject `sc_shopify::client::loopback_enabled()` whenever `!app_env.eq_ignore_ascii_case("dev")`.

### B. Raw-Query OAuth Callback HMAC & Timestamp Replay Window (`crates/shopify/src/oauth.rs`, `crates/api/src/routes/shopify.rs`)

* Add `pub const CALLBACK_MAX_AGE_SECONDS: i64 = 600;` (`10` minutes).
* Add:
  * `pub fn callback_hmac_message_raw(raw_query: &str) -> String`: splits `raw_query.trim_start_matches('?')` on `&`, drops segments whose key (before `=`) is `"hmac"` or `"signature"`, sorts the remaining raw `key=value` slices lexicographically **without** percent-decoding `%3D` or `+`, and joins with `&`.
  * `pub fn verify_callback_hmac_raw(secret: &[u8], raw_query: &str, provided_hmac: &str, now: DateTime<Utc>) -> bool`: verifies the HMAC-SHA256 in constant time (`sc_core::hmac`) **and** parses the `timestamp` query parameter as `i64` Unix seconds, requiring `(now.timestamp() - ts).abs() <= CALLBACK_MAX_AGE_SECONDS`.
* In `crates/api/src/routes/shopify.rs` (`shopify_callback`): extract `axum::extract::RawQuery(raw_query)` and verify via `oauth::verify_callback_hmac_raw(app.secret(), raw_query.as_deref().unwrap_or_default(), &callback.hmac, Utc::now())`.

### C. Harden App Bridge JWT Verification (`verify_session_token` in `crates/shopify/src/oauth.rs`)

* Reject empty `expected_aud`:
  `if expected_aud.trim().is_empty() || !claims.aud.contains(expected_aud.trim()) { return Err(SessionTokenError::WrongAudience); }`.
* Add `pub const JWT_CLOCK_SKEW_SECONDS: i64 = 10;`: expire when `claims.exp + JWT_CLOCK_SKEW_SECONDS <= now`, reject not-yet-valid when `claims.nbf - JWT_CLOCK_SKEW_SECONDS > now`.
* Require `claims.iss` (`https://{shop}.myshopify.com/admin`) to be present and its host to equal `claims.shop_domain()` (case-insensitive), returning `Err(SessionTokenError::Malformed)` otherwise.

### D. GID Normalization, Dynamic Currency Decimals & Webhook/GDPR Safety (`orders.rs`, `billing.rs`, `webhooks.rs`, `privacy.rs`, `api/src/routes/webhooks.rs`)

* In `ShopifyOrder::parse` (`crates/shopify/src/orders.rs`): normalize `line_items[].product_id` via `crate::bulk_sync::normalize_product_id(&pid).unwrap_or(pid)` so `"gid://shopify/Product/3"` matches `"3"` in `products.ext_id`.
* Replace hardcoded 2-decimal math with `sc_core::money::currency_decimals(&currency)` in `orders.rs`, `webhooks.rs` (`price_minor(&self, currency: &str)`), and `billing.rs` (`amount_decimal(minor: i64, currency: &str)`).
* In `crates/shopify/src/webhooks.rs`: replace `ShopifyEvent::SetStock(bool)` with `ShopifyEvent::ProductUpdate` and `ShopifyEvent::ProductDelete`. Update `crates/api/src/routes/webhooks.rs`:
  * `ProductUpdate` evaluates `product.in_stock()` (instead of unconditionally setting `in_stock = true`),
  * `ProductDelete` sets `in_stock = false`,
  * `ShopifyEvent::Privacy` on the non-privacy webhook endpoint returns `400 Bad Request` (refusing to silently ack `shop/redact` without executing GDPR erasure).
* In `crates/shopify/src/privacy.rs`: validate domains via `crate::client::validate_shop_domain` and return `None` from `resolved_domain` whenever the `X-Shopify-Shop-Domain` header is non-empty and differs from `self.shop_domain`.

## 3. Critical Traps — Do NOT Do These

* **Never log `access_token`, `api_secret`, or any shopper PII** (`customer`, `email`, `phone`, `address`).
* **Never build a Shopify REST Admin URL** (`products.json`); only `/admin/api/{version}/graphql.json` and `/admin/oauth/access_token` are permitted.
* **No `.unwrap()` / `.expect()` outside `#[cfg(test)]`.**

## 4. Ordered Implementation Steps with Checkpoints

1. Fix `X-Shopify-Access-Token` in `crates/shopify/src/client.rs` and `SHOPIFY_ALLOW_LOOPBACK` in `crates/api/src/config.rs`.
   Checkpoint: `cargo test -p sc-shopify -p sc-api`
2. Add `verify_callback_hmac_raw` + JWT `iss`/`aud`/skew hardening in `crates/shopify/src/oauth.rs` and wire `crates/api/src/routes/shopify.rs`.
   Checkpoint: `cargo test -p sc-shopify -p sc-api`
3. Update `orders.rs`, `billing.rs`, `webhooks.rs`, `privacy.rs`, and `crates/api/src/routes/webhooks.rs`.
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
| GraphQL auth header | `ShopifyClient::execute_value` against mock transport | Sends `X-Shopify-Access-Token`, zero `Authorization: Bearer` |
| Raw OAuth HMAC + replay check | `host=YnJhbmQ%3D&shop=brand.myshopify.com&state=s1&timestamp=<now>&code=c1` | `verify_callback_hmac_raw` -> `true`; expired or missing `timestamp` -> `false` |
| App Bridge JWT `iss`/`aud`/skew | Empty `expected_aud` or `iss` host != `dest` host; `nbf = now + 5s` | Empty `aud` -> `WrongAudience`; bad `iss` -> `Malformed`; `+5s` skew -> `Ok` |
| Order GID normalization | `line_items: [{"product_id": "gid://shopify/Product/3"}]` | `order.product_ids() == ["3"]` |
| `products/update` out-of-stock | `ShopifyEvent::ProductUpdate` with 0-inventory variants | `in_stock = false` (not forced `true`) |
| GDPR domain mismatch | Header `a.myshopify.com` vs body `b.myshopify.com` | `resolved_domain` -> `None` |

## 6. Orchestrator Review Checklist

- [ ] `git grep -n "bearer_auth" crates/shopify/` returns **0 matches**.
- [ ] `git grep -n "X-Shopify-Access-Token" crates/shopify/src/client.rs` returns >= 1 match.
- [ ] `SHOPIFY_ALLOW_LOOPBACK` is rejected outside `APP_ENV=dev` in `crates/api/src/config.rs`.
- [ ] All four verification commands (`fmt`, `clippy`, `test`, `deny`) pass with exit code `0`.
