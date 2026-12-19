# Prompt for the coding AI — Step 6: More Formats, Shopify & Web-Embed Connectors

*Paste everything below the line into your implementing AI on a clean branch off `main` (after Steps 2, 3, and 4 are merged).*

---

You are the senior Rust + JS/Liquid engineer on **merchant**. Work in this repository only.

## Read first (source of truth, in order)

1. `AGENTS.md` — platform-neutral `crates/core`, EU Omnibus price rules, Shopify/storefront safety, SDK size budget.
2. `docs/ARCHITECTURE.md` — §4 (all ad formats & large-ad viewability rule), §9a (GTM Community Template), §15 Step 6, §16 (Shopify protected customer data minimization).
3. `docs/PLAN.md` — §2 (Shopify Liquid server-rendered first slide + metafields; Web-embed static CDN + XML feeds), §5 Phases 3 & 4.
4. `docs/RUNTIME-PROTOCOL.md` — §2 (B1–B6, S1–S4).
5. Existing `crates/shopify`, `crates/web-embed`, `shopify-extension/README.md`, and `sdk/`.

## Your task: build-order step 6, "More formats + Shopify + Web-embed"

### 1. Remaining 5 storefront formats (`sdk/`)

Add renderers and tests to `sdk/` while keeping total gzipped SDK size ≤ 12 KB (or lazy-loaded per-format chunks if needed, keeping core + loader well under budget):

1. `skyscraper` (`160×600`, `300×600`, desktop-only, optional sticky within sidebar column; applies IAB/MRC **large-ad rule ≥ 242,500 px² → 30% for 1 s**).
2. `pdp_sponsored` ("you may also like" product detail tiles, stock-verified).
3. `thank_you_offer` (order confirmation offer; 1-day click look-back).
4. `corner_card` (dismissible, frequency-capped, never covers checkout/payment steps).
5. `native_tile` (in-content native tile for blog/content pages).

### 2. Shopify Connector (`crates/shopify`) & Theme App Extension (`shopify-extension/`)

- Implement `crates/shopify` behind `sc_core::{CatalogSource, Publisher, OrderSource}`:
  - OAuth + expiring token handling + encrypted token storage + Shopify App Bridge session-token (JWT) verification for embedded admin routes.
  - **GraphQL Admin API only** (no deprecated REST Admin API) for product/variant/inventory sync and metafield/metaobject publishing.
  - Minimal protected-customer-data scope (`docs/ARCHITECTURE.md` §16): ingest only order ID, line items, and totals from `orders/create` & `orders/cancelled` webhooks (never store customer names, emails, or addresses).
  - Mandatory GDPR privacy webhooks (`customers/data_request`, `customers/redact`, `shop/redact`) with HMAC-SHA256 verification.
  - **Shopify Billing API** integration (plan subscribe, upgrade, downgrade without manual support).
- Build `shopify-extension/` (Shopify Theme App Extension):
  - **App block (Liquid):** renders the **first slide server-side** directly from live Shopify product prices/stock + metafield setup JSON (zero CLS, always-accurate live prices), then hydrates rotation & measurement via `sc.js`.
  - **App embed:** loads `sc.js` for tracking & consent integration.
  - **Checkout UI extension (Thank-You / Order Status page)** stub/component for `thank_you_offer`.
  - Dashboard deep-link helper into Shopify Theme Editor + block enabled status check.

### 3. Web-Embed Connector (`crates/web-embed`) & GTM Template

- Implement `crates/web-embed` behind `sc_core::{CatalogSource, Publisher, OrderSource}`:
  - **XML feed catalog sync** supporting **Heureka**, **Zboží**, and **Google Merchant** XML schemas (streaming XML parser — never loads huge feeds fully into RAM; refreshed every 1–4 h; **never sets `was_price_minor`** on custom sites because feeds can be hours old per `docs/PLAN.md` §5 Phase 4).
  - **Static CDN publisher (R2/S3 + Cloudflare purge):** publishes immutable hashed creatives (`/img/{hash}.webp`), `/s/{shop}.json` (`max-age=60, stale-while-revalidate=300, stale-if-error=86400`), and `/v/{shop}.json` (`max-age=30`) — only advancing `/v/{shop}.json` after `/s/{shop}.json` is confirmed readable.
  - Embed snippet generator: one async `<script>` tag + `<div data-sc="plc_...">` mount tags.
  - Thank-you order snippet & REST ingestion marking orders `verified = false` ("reported by site").
- Add a **Google Tag Manager Community Template** (`sdk/gtm/template.tpl`) with built-in consent-mode integration (`docs/ARCHITECTURE.md` §9a).

## Rules

- Keep `crates/core` 100% free of Shopify, Liquid, or XML-feed specifics.
- Respect Shopify's minimal PII rule: zero shopper PII stored from webhooks.
- Streaming XML parsing + bounded memory for large product feeds.
- All new crates/deps must pass `cargo deny --all-features check`.

## How to deliver

- Feature branch, logical commits explaining **why**, one PR titled `More formats, Shopify connector + theme extension, and Web-embed connector`.

## Done means

- `cargo fmt`, `clippy -D warnings`, `cargo test`, `cargo deny`, `sdk` tests + size budget, and mocked Shopify GraphQL + XML feed integration tests all pass in CI.

---

### Orchestrator Review Checklist (for reviewing the PR)

- [ ] **Large-ad MRC rule:** `300×600` (`180,000 px²`) uses 50%/1 s, while any creative ≥ `242,500 px²` uses 30%/1 s.
- [ ] **Shopify compliance:** GraphQL Admin API only, HMAC-verified privacy webhooks, zero shopper PII stored, Liquid renders slide 1 server-side.
- [ ] **Web-embed price safety:** `was_price_minor` is always `None` for XML feed products; site-reported orders always set `verified = false`.
- [ ] **Cache ordering:** `/v/{shop}.json` never updates before `/s/{shop}.json` is readable on R2/CDN.
- [ ] **SDK size:** Remains within gzipped budget with readable, unminified source.
