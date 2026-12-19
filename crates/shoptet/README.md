# sc-shoptet

Shoptet platform connector implementing `sc-core` traits (`CatalogSource`, `Publisher`, `OrderSource`).

## Zero-cost catalog shield (briefs `04a`–`04b`)

| Module | What it does |
|---|---|
| `webhooks` | `POST /v1/webhooks/shoptet`: Shoptet's 40-character hex HMAC-SHA1 signature verified in constant time **before** any database lookup, `eshopId` accepted as a JSON integer or string, `guid\|variant` normalized to the base product. |
| `feed` | `ShoptetCatalogSync` (`CatalogSource`): streaming `quick-xml` feed sync with `If-None-Match` / `If-Modified-Since`, a `304` short-circuit, `MAX_CATALOG_FEED_BYTES`, https-only URLs and pure integer minor-unit price parsing (`sc_core::money`). `ext_id` is the item's `<GUID>` (falling back to `<CODE>`), because that is the `<productGuid>` a stock webhook carries. The EU Omnibus guard ignores Shoptet's merchant-editable `<STANDARD_PRICE>`/`<ORIGINAL_PRICE>` RRP and sets `was_price_minor` only from an audited 30-day-low tag (`<OMNIBUS_PRICE>`/`<LOWEST_PRICE_30D>`) that is strictly higher than the price. |
| `publisher` | `ShoptetPublisher` (`Publisher`): writes `/s/{shop}.json`, reads it back and requires the same `version`, refuses a version regression, then writes `/v/{shop}.json` atomically, pushes the `/template-include` snippets and purges the CDN. The snippets (`common-header` reservations + `common-footer` `#sc-boot` config) are pushed only when the SHA-256 of `(head_html, body_html)` changes — a process-local per-shop memo, so a restart re-pushes once as an install would — and a killed setup `DELETE`s `common-header` instead of replacing it, so zero height stays reserved. Every HTTP call carries explicit connect/request timeouts (3s/5s) and a failing notification or purge never un-publishes the artifacts. |

## REST client & OAuth install (brief `04d`)

| Module | What it does |
|---|---|
| `client` | `ShoptetClient`: `authorize_url`, `exchange_code`, `fetch_shop_info`, `register_webhooks`, `upsert_template_includes` (`POST /api/template-include` with `{"data":{"snippets":[{"location","html"}]}}`) and `delete_template_include` (`DELETE /api/template-include/{common-header\|common-footer\|order-confirmed}`), both authenticated with `Shoptet-Access-Token` and refusing any snippet above 8,192 characters before the call. Every route is plain `https` (only loopback when `SHOPTET_ALLOW_LOOPBACK=1`, refused by `sc-api` under `APP_ENV=production`), the connect/request timeouts are always set (3s/10s), `429`/`503` honour `Retry-After` (capped at 30s) or back off `250/500/1000 ms` for `SHOPTET_MAX_RETRIES`, `X-RateLimit-Remaining < 5` raises a warning, and `OAuthToken`'s `Debug` prints `[REDACTED]`. |
| `oauth` | Sealed CSRF state bound to `(tenant_id, shop_id)` (AES-256-GCM through `sc_db::crypto`, constant-time cookie comparison), the install cookie, `webhook_callback_url` derived from the redirect URI origin, `WEBHOOK_SPECS` (the eleven official events, `job:finished` first) and `refresh_access_token`. |
| `webhooks` | `ShoptetEvent::AddonUninstall` drives the full connector teardown (`token = NULL`, `shops.kill_switch = TRUE`, immediate publish). |

## Template presets, `/template-include` payload & CDN purge (brief `04e`)

| Module | What it does |
|---|---|
| `presets` | `presets/templates.json` (compiled with `include_str!`) covers all 11 Shoptet 3rd-generation templates × `home`/`category`/`product`/`cart` × `hero_carousel`/`strip`/`in_grid_sponsored`/`basket_sponsored` plus the zero-height `honeypot`. `resolve_preset(template, page_type, format)` returns a `&'static AnchorRule` (safe selector, insert position, desktop/mobile minimum height) and `None` for every checkout/payment page. `validate_presets` fails the build on a missing template/page/format, an empty or unsafe selector (no `<`, `>`, `{`, `}`, `;`, quotes, `expression(`, `url(`), a payment anchor or a zero height on a visible format. |
| `template_include` | `render_boot_include(setup, template_name, cdn_base_url, loader_url)` is the production split (brief `09q`): `common-header` carries `<style id="sc-cls">` reserving the preset heights (desktop `≥ 768 px`, mobile `≤ 767 px`, `::before`/`::after` per insert position) and `common-footer` carries a `< 600`-character `<script type="application/json" id="sc-boot">` config (`schema`, `shop_id`, `tenant_id`, `cdn`, `setup_url`, `version_url`, `collector`, `#PROJECT_ID#`, `#LANGUAGE#`, `#TEMPLATE#`) plus, only when `loader_url` is supplied, the async loader tag. Every location is enforced at `MAX_LOCATION_CHARS = 8_192` characters *and* the head keeps its 8 KiB byte budget, `<`, `>`, `&`, `U+2028`, `U+2029` are escaped, a configured loader must be `https://cdn.myshoptet.com/…` outside `SHOPTET_ALLOW_LOOPBACK` (a live shop loads add-on JS through the Addon Repository, never our origin), and `setup.kill == true` empties `common-header` so a killed shop reserves no space. `render_template_include(setup, template_name, loader_url)` still renders the inline `<script type="application/json" id="sc-setup">` document the SDK keeps supporting for previews and tests. |
| `purge` | `CloudflarePurger`: `POST https://api.cloudflare.com/client/v4/zones/{zone}/purge_cache` with Bearer auth, purging `{CDN_PUBLIC_BASE_URL}/s/{shop}.json`, `{CDN_PUBLIC_BASE_URL}/v/{shop}.json` and the `shop-{id}` cache tag under 3s connect / 5s request timeouts. `Debug` redacts the token; unset `CLOUDFLARE_ZONE_ID`/`CLOUDFLARE_API_TOKEN` log at `debug!` and succeed as a no-op. |

## Native API protocol, signed webhooks & snapshot sync (brief `09r`)

| Module | What it does |
|---|---|
| `client` | `api.myshoptet.com` calls carry `Shoptet-Access-Token` only — `Authorization: Bearer` is reserved for the shop's own `/action/OAuthServer/getAccessToken` (`exchange_addon_token`, 30-minute `API_ACCESS_TOKEN_TTL_SECONDS`). Every token gets its own `MAX_CONCURRENT_PER_TOKEN = 3` semaphore (Shoptet's nginx per-token `limit_conn`), shared process-wide so separately constructed clients cannot exceed it, and `429`, `423 Locked` and `503` are retried with `Retry-After` capped at 30 s. `renew_webhook_signature_key` (`POST /api/webhooks/renew-signature-key`), `register_webhooks` (`{"data":[{event,url,sendPayload}]}`, `job:finished` validated first), `request_products_snapshot` and `fetch_job` complete the native surface. |
| `oauth` | `ShoptetTokenManager` (audit P0-04) owns the two-credential lifecycle: the durable add-on token stays encrypted in `connector_installs.encrypted_token` and is sent as a Bearer credential to exactly one origin — the shop's OAuth server URL stored in `connector_installs.oauth_server_url` (validated as a bare `https` origin, never the API host). The 30-minute API token it mints is cached encrypted in `encrypted_api_token`/`api_token_expires_at` (migration `0020`) and reused until near expiry; renewal is single-flight per install (process-wide lock plus the shared database cache), a `401` triggers exactly one renewal, and a missing or rejected durable credential fails with an explicit reconnect error. Metadata, signature-key renewal, webhook registration, snapshot jobs, the order fallback and the publishing `/template-include` push all authenticate through this manager. |
| `webhooks` | `verify_shoptet_signature` accepts Shoptet's 40-character hex HMAC-SHA1 digest (and a 64-character HMAC-SHA256 one from local harnesses) in constant time, tested against Shoptet's published vector. `ShoptetWebhook` parses a `sendPayload: "full"` entity inline, `stock_movements()` yields `productCode`/`actualAmount` rows, and `stock:soldOut`/`stock:inStock` survive only as *inbound* classification for deliveries queued by an older install — `WEBHOOK_SPECS` never registers them. |
| `snapshot` | `ShoptetSnapshotSync` (`CatalogSource`) asks for a snapshot job; `job:finished` then drives `apply_finished_job`, which validates the `resultUrl`, pins the resolved address (no redirects), and streams the JSONL through a `LineSplitter` bounded by `MAX_LINE_BYTES`/`MAX_CATALOG_FEED_BYTES`. Rows fill `ext_id` (`guid`), `sku_code` (`code`), `price_minor`, `in_stock` and `was_price_minor` (`None` unless an audited 30-day low is present and above the price). `store_sku_codes` / `apply_sku_stock_deltas` are what turn a `stock:movement` `productCode` into an O(1) `in_stock` update. |

`docs/shoptet-review.md` lists every Shoptet API endpoint, method, trigger and frequency for the add-on
review, together with the CLS/unminified-JS/EU-Omnibus guarantees.

## Verified orders & attribution source (brief `04f`)

| Module | What it does |
|---|---|
| `orders` | `ShoptetOrderSource` (`sc_core::OrderSource`) and `parse_order`: `order:create` becomes a `verified = true` order with `items_json`, an ISO-4217 currency and integer minor-unit totals parsed by `sc_core::money::parse_decimal_to_minor` (never a float, so `"1 299,50"` is `129_950`). Line-item ids are normalized to the base product (`SKU-1\|XL` → `SKU-1`), which is what a click event carries. `order:cancel` / `order:refund` are classified as reversals. |
| `webhooks` | `ShoptetEvent::OrderCreate` / `OrderReversed` route `POST /v1/webhooks/shoptet` into `sc_db::repos::orders` after the HMAC check, so only platform-verified orders are ingested. |

## How to run

Library crate consumed by `sc-api` and `sc-workers`.

## How to test

```sh
cargo test -p sc-shoptet
cargo test -p sc-shoptet --test feed_sync -- --ignored   # live Postgres + loopback HTTP
cargo test -p sc-shoptet -- --ignored                    # also covers the snapshot SKU mapping
```

The publish, template-include and purge paths are covered by scripted loopback servers
(`CloudflarePurger::for_loopback`, `ShoptetPublisher::for_loopback_targets`), so no Cloudflare or
Shoptet credentials are needed.

`catalog_feeds.feed_url` is `CHECK (feed_url LIKE 'https://%')`, so the live test seeds an `https://`
URL and reaches its loopback fixture through `ShoptetCatalogSync::fetching`.
