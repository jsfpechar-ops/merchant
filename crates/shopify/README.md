# `sc-shopify` — Shopify connector

GraphQL Admin API only. This crate cannot build a REST Admin URL: `ShopifyClientConfig::graphql_url`
is the only admin endpoint it produces, and the only other URL it knows is the documented OAuth token
exchange (`/admin/oauth/access_token`, deliberately outside `/admin/api/`).

## Client (`src/client.rs`)

* `https://{shop}/admin/api/{version}/graphql.json`, `2026-01` by default, `*.myshopify.com` only.
* Explicit `3s` connect / `10s` request timeouts, and a `reqwest` client that is built once.
* Reads `extensions.cost.throttleStatus.currentlyAvailable`, warns below `100` points, and retries
  HTTP `429` or a GraphQL `THROTTLED` error code up to three times with exponential backoff.
* The access token is redacted in every `Debug`, and no error string contains it.
* The transport is a trait, so the throttle/retry/decode paths are covered by scripted responses with
  no network and no sleeping.

## OAuth and App Bridge (`src/oauth.rs`)

* Install: `GET /connectors/shopify/install` → consent screen with scopes `read_products,read_orders`.
* Callback: the OAuth HMAC is verified over the sorted, percent-decoded query pairs before the
  database is read; the sealed `state` cookie is compared in constant time and opened against a
  ten-minute window; the token is encrypted before it is stored.
* App Bridge session tokens are HS256 JWTs: the algorithm is pinned, the signature is compared in
  constant time and `exp`/`nbf` are enforced, so an expired or tampered token is a hard failure.

## GDPR privacy (`src/privacy.rs`)

| Topic | Stored | Effect |
|---|---|---|
| `customers/data_request` | one `data_requests` row (`access`, `completed`) | we hold zero customer PII, so that is the whole answer |
| `customers/redact` | one `data_requests` row (`erasure`, `completed`) | nothing to erase |
| `shop/redact` | one `data_requests` row (`erasure`, `completed`) | token wiped, `kill_switch = TRUE`, install uninstalled |

Signed with the app client secret. A signature that is present but wrong is always `401`, before any
database work — which is exactly what Shopify's app review posts to each of the three endpoints.

## Orders (`src/orders.rs`)

`orders/create` and `orders/cancelled` are parsed into a struct that names only `id`, the total price,
the currency and `line_items[].product_id`. The `customer` object, `email`, `phone`,
`billing_address` and `shipping_address` are unknown fields and are dropped by serde, so **zero
shopper PII** can reach Postgres. Money is integer minor units via
`sc_core::money::parse_decimal_to_minor`.

## Billing (`src/billing.rs`)

`appSubscriptionCreate` / `appSubscriptionCancel`. The amount is rendered from integer minor units as
the decimal string `MoneyInput` expects; there is no float and a negative or zero price is refused.

## Tests

```bash
cargo test -p sc-shopify                                   # 48 unit tests, no network or database
cargo test -p sc-api --test shopify_privacy -- --ignored    # live Postgres: HMAC, redaction, PII
cargo test -p sc-api --test shopify_orders -- --ignored     # live Postgres: verified order flow
```
