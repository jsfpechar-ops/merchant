# merchant storefront SDK

Plain, readable ES2020 JavaScript with **zero runtime dependencies**. The shop page never
waits for our servers: the setup is already in the page (or on the CDN), decisions happen in
the browser, and events leave through `sendBeacon`.

## Layout

| Path | Purpose |
|---|---|
| `src/constants.js` | Protocol limits and timeouts (`docs/RUNTIME-PROTOCOL.md` §6) |
| `src/machines/` | The five client reducers: lifecycle, placement, impression, outbox, consent |
| `src/decision.js` | Eligibility, tiering, pacing, weighting and propensity |
| `src/transport.js` | `/v1/e` wire format, UUIDv7, path sanitising, batch splitting, beacon |
| `src/consent.js` | Equativ consent waterfall and the first-party identifier store |
| `src/viewability.js` | MRC 50% / 30%-large, 1,000 ms continuous viewability |
| `src/ga-bridge.js` | GA4 `view_promotion`, `select_promotion`, `view_item_list`, `select_item` |
| `src/traffic.js` | Automation signals and `#sc=<impression_id>` landing confirmation |
| `src/version-check.js` | Non-blocking `/v/{shop}.json` check, clock offset, bfcache |
| `src/renderers/` | Shadow DOM `<sc-placement>`, the four launch formats, the honeypot, and the five chunk-only formats |
| `src/renderers/format-rules.js` | Which page type and viewport each remaining format may render on |
| `src/entry.js` | `window.__scBoot(config)` wiring, plus the inline `#sc-setup` and `#sc-boot` bootstraps |
| `src/loader.js` | The tiny `sc.js` async loader |
| `src/picker.js` | Merchant-only Smart Auto-Page Recognizer (`?sc_picker=1`); never in the shopper bundle |

## Commands

```sh
npm test     # node --test unit tests, no browser required
npm run build   # deterministic unminified bundle + size budget
```

`npm run build` writes `dist/sc.<sha256-8>.js` (base), `dist/sc.core.<sha256-8>.js` (GA4 and
viewability), `dist/sc.formats.<sha256-8>.js` (the on-demand format chunk), `dist/sc.picker.js`
(the merchant-only picker) and `dist/manifest.json`.
`dist/` is generated in CI and never committed.

## Bootstrap

The loader fetches the base and core chunks in parallel. The base boots once after the core chunk
loads or fails, in either execution order. A core failure preserves static rendering with no-op
GA4 and viewability measurement.

`#sc-setup` (an inline setup document) still boots with zero network calls, which is what the e2e
fixtures and local previews use. Shoptet's `/api/template-include` carries the compact `#sc-boot`
config instead — only URLs, never campaign data — so `autoBoot` performs one `fetch(setup_url)`
against the CDN, bounded by `BOOT_FETCH_TIMEOUT_MS = 1,500`. A timeout, a network error or a
malformed config boots nothing and leaves the page exactly as the merchant rendered it.

## Size budget

- `sc.js` (the loader): held to **1,536 bytes gzipped** (currently 749 B). It also publishes
  `window.__scFormatChunk` and `window.__scDecisionChunk`.
- `sc.<hash>.js` (readable, unminified base SDK: 5 state machines, 5 CMP adapters, 4 launch formats + honeypot, decisioning, version check, `/v1/e` wire serializer, SPA remounting, the PCI payment-step guard and the consented frequency-cap mirror): held to **22,528 bytes (22 KB) gzipped** (currently **21,099 B** gzipped, 82,276 B raw). See [`docs/adr/0004-sdk-base-guard-22kb.md`](../docs/adr/0004-sdk-base-guard-22kb.md), which supersedes ADR-0003's base guard.
- `sc.core.<hash>.js` (GA4 bridge, MRC viewability and their protocol constants, fetched in parallel with the base): held to **4,096 bytes (4 KB) gzipped** (currently **2,509 B** gzipped, 8,346 B raw).
- `sc.formats.<hash>.js` (the five remaining formats plus their two helpers, fetched only by pages whose setup carries one of them): held to **6,144 bytes (6 KB) gzipped** (currently **2,968 B** gzipped, 13,063 B raw).
- `sc.picker.js` (the merchant-only picker, fetched solely under `?sc_picker=1` / `#sc-picker=1`, so it never costs a shopper a byte): held to **4,096 bytes (4 KB) gzipped** (currently **4,050 B** gzipped). The shopper base bundle is byte-identical with or without it.

## Merchant picker — Smart Auto-Page Recognizer (`sc.picker.js`)

`src/picker.js` is a separate readable, unminified bundle that `sc.js` swaps in **only** when the
page URL carries `sc_picker=1` (query) or `#sc-picker=1` (fragment). It is never part of the
shopper bundle, so the storefront `sdkGzipBytes` is unchanged by it. A merchant opens their own
shop with the flag; nothing is sent anywhere.

- `detectPlatform(doc, win)` names the storefront CMS from safe read-only signals — `window.shoptet`
  or a `cdn.myshoptet.com` reference, `window.Shopify`, a `woocommerce` body class, a `wp-content`
  reference, `window.prestashop` — and falls back to `"web_embed"` for generic HTML. WooCommerce wins
  over WordPress because it runs on top of it.
- `scanRecommendedSlots(doc, win, limit)` scans the visible DOM and returns up to `limit` (default 5)
  ranked slot recommendations — `{ selector, insert_position, recommended_format, label, width,
  height, above_fold, score }` — using deterministic geometric + semantic scoring across four kinds:
  `hero_carousel` (wide block near the top of `<main>`/`#content`/`[role="main"]`), `in_grid_sponsored`
  (product grids such as `.products`/`ul.products`/`.product-grid`), `strip` (full-width section
  breaks) and `skyscraper` (narrow `<aside>`/`.sidebar` columns). It never returns `<header>`,
  `<nav>`, `<footer>`, `<form>`/`<input>`, hidden or zero-size elements, or anything on a
  checkout/payment step (`isPaymentStep`).
- Recommended selectors prefer stable identifying attributes (`id`, `data-*`, `role`) and semantic
  classes, and never lean on auto-generated CSS-module hashes.
- `insert_position` uses the four DOM positions (`beforebegin`/`afterbegin`/`beforeend`/`afterend`)
  that `entry.js` `findAnchor()` passes to `insertAdjacentElement`; legacy `before`/`after`/`inside`
  modes are normalized onto them.
- The overlay shows the detected platform + recommendation count next to the manual hover/click
  selector, with an insert-position mode and an Escape-to-exit. Every node is built with `el()` from
  `renderers/safe-dom.js`; the file uses no HTML-sink APIs.

## Guarantees enforced by tests

- No `innerHTML`, `outerHTML` or `insertAdjacentHTML` anywhere in `src/`.
- Built base/core chunks boot exactly once in either execution order; core load failure retains static rendering with no-op measurement fallbacks.
- No `localStorage`, `sessionStorage` or `document.cookie` outside `FirstPartyIdStore` and the
  `__sc_fc` frequency-cap mirror, and neither performs a storage call unless consent is granted;
  the mirror is deleted as soon as consent is denied or withdrawn.
- `visitor_id` and `session_id` are `null` unless `consent_state === "granted"` and
  `personal_data_allowed === true`.
- The emitted event carries exactly the 31 fields of `sc_core::event::IncomingEvent`
  (`crates/core/tests/sdk_contract.rs` replays a checked-in fixture through the server
  validator).
- No UTM parameters are ever appended; landing confirmation uses `#sc=<uuid>` only.
- A "was" price renders only when `was_price_compliant === true`.
- Payment steps short-circuit before anything renders, on the initial boot and on every SPA
  route change (`/checkout/step-2`, `/platba`, `/pokladna/krok-3`).
- Line-item `targeting.page_type` confines a candidate to that page type; a compiled
  `headline`/`cta` renders as an accessible text overlay, never as markup.
