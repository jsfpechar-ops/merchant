# Brief `06b` — Web-Embed Self-Serve Launch: Heureka/Zboží XML Feeds, GTM Template, Visual Anchor Picker & Generic Orders

*Paste everything below the line into your implementing AI on a clean branch off `main` after `04f` (`0009_`) and `06a` are merged (or after `05d` (`0013_`) if running strictly sequentially; migration claims `0014_`).*

---

## 1. Explicit Scope Boundary

* **Files to create or edit**
  * `crates/db/migrations/0014_web_embed_refresh_and_orders.sql` (additive `catalog_feeds.refresh_interval_secs INTEGER NOT NULL DEFAULT 86400 CHECK (refresh_interval_secs BETWEEN 3600 AND 86400)` + `catalog_feeds.feed_format TEXT NOT NULL DEFAULT 'auto' CHECK (feed_format IN ('auto', 'shoptet', 'google_merchant', 'heureka', 'zbozi'))` + `SECURITY DEFINER` `sc_resolve_web_embed_order_target(BIGINT)` with `REVOKE ALL ... FROM PUBLIC`)
  * `crates/web-embed/src/feed.rs` (extend streaming `quick-xml` parser with **Heureka** `<SHOP><SHOPITEM>` and **Zboží** `<SHOP><SHOPITEM>` alongside existing Google Merchant RSS/Atom; `was_price_minor` is **always `None`**; zero floats)
  * `crates/web-embed/src/orders.rs` and `crates/web-embed/src/lib.rs` (`OrderSource` impl handling both HMAC-signed server-to-server orders `verified = true` and site-reported thank-you orders `verified = false`)
  * `crates/web-embed/src/publisher.rs` (add `/s/{shop}.json` read-back verification + version non-regression check + Cloudflare purge matching `04e`)
  * `crates/workers/src/catalog_drift.rs` (honor per-feed `refresh_interval_secs` so `web_embed` shops can refresh every 1–4 h instead of fixed 24 h)
  * `crates/api/src/routes/embed.rs`, `crates/api/src/routes/orders.rs`, `crates/api/src/lib.rs`, and `crates/api/templates/embed.html` (dashboard **Embed & GTM Setup** page with copy-paste `<script>` + `<div data-sc-placement>`, plus `POST /v1/orders` ingestion)
  * `sdk/gtm/template.tpl` (Google Tag Manager Community Template with Google Consent Mode v2 integration per `docs/ARCHITECTURE.md` §9a)
  * `sdk/src/picker.js` (lightweight visual anchor-selector overlay activated **only** when loaded with an explicit merchant preview flag `#sc-picker=1`, outputting a safe CSS selector + insert position for pasting into the dashboard — never loaded for normal shoppers)
* **Explicitly out of scope**
  * Shopify GraphQL / Liquid (`06c`).
  * Any `web_embed` or XML-feed logic inside `crates/core`.

## 2. Verbatim Contracts (Verified Against `main`)

### A. Postgres Migration `crates/db/migrations/0014_web_embed_refresh_and_orders.sql`

```sql
-- Step 6b: configurable 1-24 h feed refresh intervals and generic web-embed feed format & orders.
ALTER TABLE catalog_feeds
    ADD COLUMN IF NOT EXISTS refresh_interval_secs INTEGER NOT NULL DEFAULT 86400
        CHECK (refresh_interval_secs BETWEEN 3600 AND 86400),
    ADD COLUMN IF NOT EXISTS feed_format TEXT NOT NULL DEFAULT 'auto'
        CHECK (feed_format IN ('auto', 'shoptet', 'google_merchant', 'heureka', 'zbozi'));

CREATE OR REPLACE FUNCTION sc_resolve_web_embed_order_target(p_shop_id BIGINT)
RETURNS TABLE (
    tenant_id          BIGINT,
    shop_id            BIGINT,
    currency           CHAR(3),
    encrypted_hmac_key BYTEA
)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public, pg_temp
AS $$
    SELECT s.tenant_id, s.id, s.currency, cf.encrypted_hmac_key
    FROM shops s
    LEFT JOIN catalog_feeds cf ON cf.shop_id = s.id AND cf.tenant_id = s.tenant_id
    WHERE s.id = p_shop_id AND s.platform = 'web_embed'
    LIMIT 1;
$$;
REVOKE ALL ON FUNCTION sc_resolve_web_embed_order_target(BIGINT) FROM PUBLIC;
```

### B. Streaming Heureka & Zboží XML Parsing (`crates/web-embed/src/feed.rs`)

| Format | Item Element | `ext_id` | Title | URL | Image | Price (`i64` minor) | `in_stock` | `was_price_minor` |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **Heureka** | `<SHOPITEM>` | `<ITEM_ID>` | `<PRODUCTNAME>` or `<PRODUCT>` | `<URL>` (`https:` only) | `<IMGURL>` | `<PRICE_VAT>` via `sc_core::money::parse_decimal_to_minor` | `<DELIVERY_DATE>` == `"0"` → `true`, else `false` | **Always `None`** |
| **Zboží** | `<SHOPITEM>` | `<ITEM_ID>` | `<PRODUCTNAME>` | `<URL>` (`https:` only) | `<IMGURL>` | `<PRICE_VAT>` via `sc_core::money::parse_decimal_to_minor` | `<DELIVERY_DATE>` == `"0"` → `true`, else `false` | **Always `None`** |
| **Google Merchant** | `<item>` / `<entry>` | `<g:id>` | `<g:title>` / `<title>` | `<g:link>` / `<link>` | `<g:image_link>` | `<g:price>` | `<g:availability>` == `"in_stock"` | **Always `None`** |

* Stream item by item using `quick_xml::Reader`, capped at `MAX_CATALOG_FEED_BYTES` (64 MiB), with `If-None-Match` / `If-Modified-Since` and `304 Not Modified` short-circuit.

### C. Generic Order Ingestion (`POST /v1/orders`)

* Body limit: `32 KiB`, `#[serde(deny_unknown_fields)]`:
  `{ "shop_id": i64, "external_id": String, "revenue_minor": i64, "currency": String, "items": [{ "product_id": String }] }`.
* **Verification rule:**
  * When `X-SC-Signature` (hex HMAC-SHA256) is present and verifies in constant time against `encrypted_hmac_key` → store order with **`verified = true`** (eligible for verified attribution).
  * When `X-SC-Signature` is absent and `Origin` matches a registered `shop_domains` entry for `shop_id` → store order with **`verified = false`** ("reported by site"; never billed as verified CPA!).
  * If `X-SC-Signature` is present but invalid → **`401 Unauthorized`**.
  * Idempotent on `UNIQUE (shop_id, external_id)`.

### D. Dashboard Embed Page & GTM Template

* `GET /shops/{shop_id}/embed` renders:
  1. Copy-paste `<script async src="{CDN_BASE}/sc.js" data-shop="{shop_id}"></script>`.
  2. Per-placement `<div data-sc-placement="{id}" style="min-height:{h}px"></div>` mount snippets (CLS `0.00`).
  3. One-click GTM setup instructions referencing `sdk/gtm/template.tpl` + visual anchor picker URL (`?sc_picker=1`).

## 3. Critical Traps — Do NOT Do These

* **Do NOT set `was_price_minor` from any XML feed in `crates/web-embed`** — generic feeds can be hours stale and do not prove EU Omnibus 30-day-low pricing.
* **Do NOT parse XML feeds into a DOM or `String` in memory** — stream item-by-item via `quick_xml::Reader`.
* **Do NOT mark unsigned thank-you orders as `verified = true`.**
* **Do NOT use `f32`/`f64` for prices or order revenue.**
* **Do NOT use `sqlx::query!` macros or `.unwrap()` outside tests.**

## 4. Ordered Implementation Steps With Checkpoints

1. **Migration `0014_` & Streaming Heureka/Zboží Parsers (`crates/db`, `crates/web-embed/src/feed.rs`):** Add migration, extend `feed.rs` with auto-detection (`google_merchant` / `heureka` / `zbozi`), update `catalog_drift.rs` to respect `refresh_interval_secs`, and add streaming unit + loopback tests.
   * *Checkpoint:* `cargo test -p sc-db -p sc-web-embed -p sc-workers`
2. **Publisher Read-Back Gate, Generic Orders & Embed UI (`crates/web-embed`, `crates/api`):** Add read-back gate + purge to `WebEmbedPublisher`, implement `POST /v1/orders` and `GET /shops/{shop_id}/embed`.
   * *Checkpoint:* `cargo test -p sc-api`
3. **GTM Community Template & Visual Anchor Picker (`sdk/gtm/template.tpl`, `sdk/src/picker.js`):** Add GTM template with Google Consent Mode v2 integration and standalone preview picker + SDK unit tests.
   * *Checkpoint:* `cd sdk && npm test && npm run build && cd .. && cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace && cargo deny --all-features check`

## 5. Mandatory Test Matrix

| Test Case | Input | Expected Output / Side Effect |
| :--- | :--- | :--- |
| **Heureka XML streaming sync** | `<SHOP><SHOPITEM><ITEM_ID>H-1</ITEM_ID><PRICE_VAT>1 299,50</PRICE_VAT><DELIVERY_DATE>0</DELIVERY_DATE>...` + second item `<DELIVERY_DATE>3</DELIVERY_DATE>` | `H-1` stored with `price_minor = 129_950`, `in_stock = true`, `was_price_minor = None`; second item `in_stock = false` |
| **Zboží XML streaming sync** | `<SHOP>` feed with valid `https://` URL and an `http://` item | `https://` item stored; `http://` item skipped |
| **Signed vs. unsigned `POST /v1/orders`** | Valid HMAC header vs. registered `Origin` without header vs. bad HMAC header | Valid HMAC → `200` (`verified = true`); valid `Origin` unsigned → `200` (`verified = false`); bad HMAC → `401` |
| **Per-feed 1–4 h refresh interval** | `refresh_interval_secs = 3600`, `last_synced_at = 2h ago` | `catalog_drift` marks shop due; `refresh_interval_secs = 60` rejected by DB `CHECK` constraint |
| **Version file never regresses** | Publish v5 then attempt v4 via `WebEmbedPublisher` | v4 rejected; `/s/{shop}.json` and `/v/{shop}.json` remain v5 |

## 6. Orchestrator Review Checklist

- [ ] `git grep -n "was_price_minor" crates/web-embed/src/` sets `None` only.
- [ ] `git grep -nE "f32|f64" crates/web-embed/src/` returns **0 matches**.
- [ ] `0014_web_embed_refresh_and_orders.sql` revokes `PUBLIC` on `sc_resolve_web_embed_order_target(BIGINT)`.
- [ ] `sdk/gtm/template.tpl` exists and checks Google Consent Mode v2 before enabling personal IDs.
- [ ] All four Rust checks (`fmt`, `clippy`, `test`, `deny`) and `sdk` tests pass.
