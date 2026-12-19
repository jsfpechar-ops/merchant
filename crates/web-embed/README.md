# `sc-web-embed` — any-website connector

The zero-integration path: a merchant with any e-shop (or no platform at all) points us at a product
feed and pastes one `<script>` tag. Nothing here is specific to Shoptet or Shopify; the crate
implements the platform-neutral `sc_core::{CatalogSource, OrderSource, Publisher}` traits.

## Feeds (`src/feed.rs`)

Streamed item by item with `quick_xml`, capped at `MAX_CATALOG_FEED_BYTES` (64 MiB), with
`If-None-Match` / `If-Modified-Since` and a `304` short-circuit:

| Dialect | Item | id | title | url | image | price | stock |
|---|---|---|---|---|---|---|---|
| Heureka | `<SHOPITEM>` | `ITEM_ID` | `PRODUCTNAME` / `PRODUCT` | `URL` | `IMGURL` | `PRICE_VAT` | `DELIVERY_DATE == "0"` |
| Zbozi | `<SHOPITEM>` | `ITEM_ID` | `PRODUCTNAME` | `URL` | `IMGURL` | `PRICE_VAT` | `DELIVERY_DATE == "0"` |
| Google Merchant | `<item>` / `<entry>` | `g:id` | `title` | `link` | `g:image_link` | `g:price` | `g:availability` |

`catalog_feeds.feed_format` selects the dialect (`auto` sniffs `<SHOPITEM>` vs `<rss>`/`<feed>`), and
`catalog_feeds.refresh_interval_secs` sets a 1–24 h cadence that `sc_due_catalog_feeds` honours.

**`was_price_minor` is always `None`.** A generic feed can be hours stale and its `SALE_PRICE` proves
nothing about the EU Omnibus 30-day low, so the SDK's "was" price is never filled from here. Prices are
integers in minor units; there is no float anywhere in this crate.

## Orders (`src/orders.rs`)

`POST /v1/orders`, 32 KiB body limit, `deny_unknown_fields`:

```json
{ "shop_id": 7, "external_id": "ORD-1", "revenue_minor": 249900, "currency": "CZK",
  "items": [{ "product_id": "SKU-1" }] }
```

* `X-SC-Signature` present and valid (hex HMAC-SHA256 of the raw body, constant time) → stored
  `verified = TRUE`, eligible for verified CPA billing.
* No signature, `Origin` on a registered `shop_domains` entry → stored `verified = FALSE`. Reported
  orders are never billed as verified CPA and never enter the attribution sweep.
* Signature present but wrong → `401`. Never a silent downgrade.

## Publisher (`src/publisher.rs`)

Writes `/s/{shop}.json` + `/v/{shop}.json` and then applies three gates, all failing closed:

1. **Version non-regression** — a lower version never overwrites a higher one already on the CDN.
2. **Read-back** — both files are compared byte for byte with what was meant to be written.
3. **Purge** — only after the read-back passes, through the `CdnPurge` seam that `crates/workers`
   adapts over the Cloudflare client (this crate never learns about a CDN).

## Tests

```bash
cargo test -p sc-web-embed                 # 20 unit tests, no network or database
cargo test -p sc-web-embed -- --ignored     # loopback feed/publish flows where configured
```
