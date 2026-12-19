# Shopify theme app extension

The storefront half of the Shopify connector. Two app blocks, no assets, and not one REST Admin
call: everything that needs Shopify data at render time reads it from Liquid.

## `blocks/placement.liquid`

Server-renders **slide one** from the live product:

| What | Source | Why |
|---|---|---|
| Price | `product.price \| money` | never a cached or stale price |
| Availability | `product.available` | an out-of-stock offer renders nothing at all |
| Was price | `product.compare_at_price`, only when `slide.was_price_compliant` | a stale `compare_at_price` is not an EU Omnibus 30-day low |
| Label | visible `Sponsored` badge | paid placement is always disclosed |
| Link | `rel="sponsored noopener"` + `target="_blank"` | every outbound placement is marked as paid |
| Layout | `min-height: {{ block.settings.height_px }}px` | the box occupies its final size immediately (CLS 0.00) |

Rotation, viewability measurement and slides 2..n are hydrated by `sc.js`, which finds the block by
its `data-sc-placement="…"` attribute.

The setup JSON is read from `shop.metafields.merchant.setup.value`, published by the connector to
`/s/{shop}.json` and `/v/{shop}.json` on our CDN. Nothing is rendered when the metafield is absent,
the placement id does not match, or the product has gone unavailable: an empty block costs zero
layout and zero CLS.

## `blocks/app-embed.liquid`

Loads `<cdn>/sc.js` once per page with `data-shop`. The loader appends the immutable content-hashed
SDK build; if the CDN is unreachable the script fails and the page keeps rendering.

## `extensions/thank-you/src/Checkout.jsx`

Stub for the `thank_you_offer` format on Shopify's checkout extension runtime. It reads no line
items, no customer and no address: the offer comes from the published setup, never from the order.

## Settings

Both blocks take a `cdn_base` setting that must match the CDN base configured on the API
(`CDN_PUBLIC_BASE_URL`). The placement block also takes `placement_id`, `height_px` and
`show_placeholder` (merchant preview only).
