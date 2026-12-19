# merchant — Architecture v2

*Status: proposed, December 2026. This document replaces the "Recommended stack" and "Capacity" sections of `PLAN.md` wherever they conflict. Ad-selection, pacing, frequency-capping, consent and sponsored-product rules follow [`AD-SERVING.md`](AD-SERVING.md), which adopts Equativ's (formerly Smart AdServer) and Epsilon Retail Media's (formerly CitrusAd) practices. Stale-ad handling and bot defense follow [`TRAFFIC-QUALITY.md`](TRAFFIC-QUALITY.md). Autopilot, Advisor and the MCP server follow [`AGENTIC.md`](AGENTIC.md). Every page↔server call and state machine is defined in [`RUNTIME-PROTOCOL.md`](RUNTIME-PROTOCOL.md).*

---

## 0. What changed, and why

The product is no longer "carousels with simple stats". It is **an on-site ad and merchandising platform**: every reasonable ad spot (hero, strips, skyscrapers, in-grid and in-basket sponsored products, thank-you offers), with **detailed, customizable, billing-grade analytics**. That changes four earlier decisions:

| Earlier decision | New decision | Why it changed |
|---|---|---|
| SQLite on one server | **Postgres** for the application data | Several services now write (API, workers, billing ledger). We need high availability, point-in-time recovery and row-level security. SQLite's one-machine, one-writer model is now the wrong fit. |
| Daily counters only | **Raw event pipeline → ClickHouse**, with aggregates computed from the raw events | Customizable reports, sponsor billing, fraud checks and attribution all need individual events. Counters can't be re-sliced after the fact. |
| Cookie-free | **Consent-aware** (section 6) | Cookie-free caps data quality. It also isn't automatically consent-free under EU law. |
| One binary | **A few Rust services in one workspace** | Event collection must scale and fail on its own, separately from the dashboard |

What did **not** change:

- Rust.
- The control-plane principle: **the storefront never waits on our servers** to show content.
- Connectors.
- Shoptet first.

---

## 1. Requirements (quality targets)

| Area | Target |
|---|---|
| Storefront impact | Zero dependency on our uptime for showing content. Readable, unminified SDK at ≤ 20 KB gzipped (loader under 1.5 KB gzipped; see [ADR-0002](adr/0002-sdk-bundle-gzip-budget.md)); no layout shift (CLS 0.00 from us); Lighthouse drop ≤ 5 points |
| Event collection | 99.95% availability; p99 latency under 50 ms at the edge; **under 0.1% event loss end to end** |
| Data freshness | Events visible in dashboards within 60 s (p95) |
| Dashboard queries | p95 under 500 ms for standard reports, under 3 s for custom reports over 13 months (served from 5-year `agg_hourly`; raw `events` hot on SSD for 60 days + Parquet archive for replay — see [ADR-0001](adr/0001-clickhouse-60d-raw-events-ttl.md)) |
| Measurement | Viewability follows IAB/MRC rules (section 5). Invalid traffic is labelled, never silently dropped. Every number can be traced back to raw events. |
| Recovery | Postgres: RPO ≤ 1 min, RTO ≤ 1 h. Events: RPO ≤ 5 min (buffered at collection), replay possible from the archive |
| Privacy | EU-only processing; data minimization; consent-aware; configurable retention; data-subject requests handled within 30 days |
| Security | Tenant isolation enforced in 2 layers; audit log; 2FA; secrets never in the repo; least privilege |

---

## 2. System overview

```mermaid
flowchart LR
  subgraph Storefront["Shopper's browser (shop domain)"]
    SDK["sc.js SDK<br/>placements + measurement"]
  end

  subgraph Edge["Cloudflare"]
    CDN["CDN + R2 public<br/>sc.js, setup JSON, creatives"]
    WAF["WAF / DDoS / rate limits"]
  end

  subgraph Core["EU region — private network"]
    COL["collector (Rust)<br/>validate, enrich, IVT label"]
    NATS[("NATS JetStream<br/>events + jobs")]
    SINK["event-sink (Rust)<br/>batch → ClickHouse, Parquet → R2"]
    CH[("ClickHouse<br/>events + aggregates")]
    API["api (Rust/Axum)<br/>dashboard, reports, connectors, webhooks"]
    WRK["workers (Rust)<br/>sync, publish, attribution, billing, emails"]
    DEC["decision (Rust, phase 2)<br/>pacing, freq caps, sponsor auctions"]
    PG[("Postgres<br/>app data + billing ledger")]
  end

  subgraph Obs["Observability"]
    OTEL["Grafana Alloy (OTel collector)"]
    GRAF["Grafana + Mimir/Prometheus + Loki + Tempo"]
  end

  Platforms["Shoptet / Shopify / websites"] -- webhooks --> API
  API -- publish setup --> Platforms
  API -- publish static files --> CDN
  SDK -- loads --> CDN
  SDK -- events (batched) --> WAF --> COL --> NATS --> SINK --> CH
  SINK -- raw archive --> R2[("R2: archive + backups")]
  SDK -. optional, 150 ms budget .-> DEC
  API --> PG
  API --> CH
  WRK --> PG
  WRK --> CH
  WRK -- jobs --> NATS
  COL & SINK & API & WRK & DEC --> OTEL --> GRAF
```

**Two paths, never mixed:**

- **Delivery path** (what shoppers see): the platform, or Cloudflare CDN + R2 static files. Works when everything we run is down.
- **Measurement path** (what we count): SDK → collector → NATS → ClickHouse. It is buffered at every hop, so a ClickHouse outage delays data but doesn't lose it.

---

## 3. Components

| Component | Tech | Responsibility | Scales by |
|---|---|---|---|
| `sc.js` SDK | Plain JavaScript, readable source | Renders every format; measures loads, viewability and clicks; reads consent; batches events | n/a (runs in browser) |
| `collector` | Rust (Axum, Tokio) | Accept event batches. Check schema, payload size, Origin against shop domains and per-IP rate limits. Enrich with server time, coarse geo (country), device class, IVT labels. Publish to NATS. | Stateless; add instances |
| NATS JetStream | NATS server (3-node cluster in production) | Durable event stream (retention 72 h, so we can replay); job queues with retries and dead-letter queues | Add nodes / streams |
| `event-sink` | Rust | Consume events, de-duplicate, insert into ClickHouse in large batches, write hourly Parquet archives to R2 | Consumer group |
| ClickHouse | ClickHouse (1 node → 2 replicas + Keeper) | Raw events, materialized aggregates, custom reports | Vertical first, then shards |
| `api` | Rust (Axum, SQLx, Askama + htmx) | Merchant/sponsor/agency dashboard, report API, the semantic layer (section 7), connectors' webhooks and OAuth, admin | Stateless; add instances |
| `workers` | Rust | Catalog sync, publishing, attribution joins, roll-ups, scheduled reports, billing usage, weekly emails | Add consumers per queue |
| Pacing publisher (in `workers`, v1) | Rust | Every minute: compute each line item's serve probability and the ranked sponsored products per context, and publish them into the CDN setup file (`AD-SERVING.md` §1, §3). No live ad call. | One job per shop shard |
| `decision` (phase 2) | Rust | Only where pre-computed setup can't decide: sponsor budget pacing, frequency caps (consented visitors only), A/B and holdout assignment. **Always optional:** the SDK falls back to static setup after 150 ms. | Stateless + Redis/Valkey for counters |
| Postgres | Postgres 17 (primary + replica; Patroni, or managed) | Tenants, users, roles, shops, placements, campaigns, creatives, catalog, orders, **billing ledger**, audit log | Vertical; read replica |
| Valkey (phase 2) | Valkey (Redis-compatible) | Pacing and frequency-cap counters, rate-limit state, sessions | Single node + replica |
| R2 | Cloudflare R2 | Creatives, published setup files, Parquet archive, backups | Unlimited |
| Observability | OpenTelemetry → Grafana Alloy → Mimir (or Prometheus), Loki, Tempo, Grafana; Sentry for errors | Metrics, logs, traces, dashboards, alerting | Grafana Cloud or self-hosted |

**Rust crates:**

- `axum`, `tokio`
- `sqlx` (Postgres)
- `clickhouse` (the official ClickHouse Rust client)
- `async-nats`
- `opentelemetry` + `tracing-opentelemetry`
- `sentry`
- `parquet` / `arrow`
- `serde`, `askama`

---

## 4. Ad formats and the placement model

Everything is a **Placement** (a spot on a page) showing **Creatives** from **Campaigns**. The engine and analytics don't care which format a placement is.

```
Tenant (org: merchant, agency or brand)
 └─ Shop
     ├─ Placement   (where: page type + position preset or anchor; format; size rules; device rules)
     ├─ Campaign    (who pays: house | sponsor; schedule; budget; pricing model: flat / CPM / CPC / CPA)
     │   └─ Line item (targeting: page, category, cart contents, device, audience; frequency cap; priority)
     │       └─ Creative (banner image | product rule | product list | HTML-free template)
     └─ Sponsor     (brand or supplier that pays; gets a sponsor login + reports)
```

| Format | Where | Desktop / mobile | Measurement rule |
|---|---|---|---|
| Hero carousel / banner | Home, category tops | Both | Display: 50% of pixels for 1 s |
| Strip / leaderboard | Under header, above listings | Both | Display |
| Skyscraper (160×600, 300×600), optionally sticky within its column | Category and search sidebars | Desktop only | Display. Large-ad rule (≥ 242,500 px²): 30% for 1 s |
| In-grid sponsored product | Category listings, search results (page 1, default sort only) | Both | Display, per product tile |
| PDP sponsored products ("you may also like") | Product detail | Both | Display, per tile |
| **Basket sponsored products** | Cart page, cart drawer / mini-cart | Both | Display, per tile; add-to-cart from tile tracked |
| Thank-you page offer | Order confirmation | Both | Display. On Shopify it's a checkout UI extension (available beyond Plus for thank-you / order status; checking against current plan rules) |
| Corner card | Any page, dismissible, frequency-capped | Both | Display |
| Native in-content tile | Blog / content pages | Both | Display |

**Never offered:** pop-up interstitials, auto-playing sound, anything inside the payment steps (PCI DSS v4.0 requirements 6.4.3 / 11.6.1), and HTML or JavaScript creatives from sponsors. Creatives are images or our templates only, which is a security boundary.

**Sponsored-product integrity rules** (enforced in the engine, not left to the UI):

- The product must be in stock and match the listing's filter.
- Sponsored tiles are labelled "Sponsored" automatically when a sponsor pays.
- Prices come from the platform. A "was" price only appears if the platform supplies a compliant one.
- At most N sponsored tiles per listing page (a shop setting).

---

## 5. The storefront SDK and measurement

**Event types** (one schema, versioned):

| Event | Fired when |
|---|---|
| `page` | A page with at least one placement loads (gives denominators: fill rate, eligible traffic) |
| `request` | A placement was eligible and asked for content |
| `render` | A creative was put on the page (an "impression" in the delivery sense) |
| `viewable` | The MRC rule was met for that creative |
| `click` | A creative was clicked |
| `add_to_cart` | An add-to-cart from a sponsored tile, or for a product clicked within the attribution window |
| `purchase` | The order, from a platform webhook (server side) or the thank-you snippet (marked unverified) |
| `dismiss`, `pause`, `slide_change` | Interaction details for carousels and corner cards |
| `error` | Placement anchor missing, render failure (feeds the slot health checks) |

**Every event carries:**

- `event_id` (UUIDv7), `impression_id` (links render → viewable → click → order), `sdk_version`
- `shop_id`, `placement_id`, `format`, `campaign_id`, `line_item_id`, `creative_id`, `sponsor_id`, `product_id`, `slot_index`
- `page_type`, `page_path` (no query string), `device_class`, `viewport_w`, `consent_state`
- `visitor_id` and `session_id`: **only when consent allows** (section 6)
- client time; the collector adds server time, country, IVT flags and the decision source (static / decision / fallback)
- `setup_version`, the creative content hash, and the propensity of the automated choice (`AGENTIC.md` §3); the collector adds `traffic_class` (`TRAFFIC-QUALITY.md`)

**Measurement details:**

- Viewability uses IntersectionObserver plus `visibilitychange`. It counts once per impression, with no counting while the tab is hidden and the large-ad rule applied.
- Events are batched with `sendBeacon` as `text/plain`, flushed on `pagehide` and every 10 s while the page is visible. A small retry queue lives in memory only, never in storage.
- Single-page-app navigation is handled. Placements are cleaned up and re-rendered without duplicates.

---

## 6. Cookies, consent and data quality

### The short answer

**Don't be cookie-free; be consent-aware.** Cookie-free caps your data quality, and it doesn't make you consent-free either.

EU law (ePrivacy Article 5(3)) covers **storing or reading anything on the shopper's device**, not just cookies. The EDPB's Guidelines 2/2023 (final version adopted October 2024) say it can also cover tracking pixels and links, and information a script sends from the device. Ad measurement isn't "strictly necessary" for the shopper. So even our cookie-free counting needs a legal view per country. **Get a privacy lawyer to sign off on the three modes below before launch.**

### What identifiers would give us

| Capability | Without an ID (no consent) | With a consented first-party ID |
|---|---|---|
| Impressions, viewability, clicks, click rate | ✅ Exact | ✅ Exact |
| Unique reach, frequency | ❌ | ✅ |
| Frequency caps | ❌ (per pageview only) | ✅ |
| Click → order across pages and days | ⚠️ Only if the order can be tied to the click server-side (e.g. a click ID stored with the cart by the platform) | ✅ |
| View-through attribution | ❌ | ✅ |
| New vs returning visitor | ❌ | ✅ |
| Stable A/B and holdout groups | ⚠️ Per pageview randomization only | ✅ Per visitor |
| Bot detection quality | Good (server signals) | Better (behaviour over time) |

### The three SDK modes (chosen per shop, with legal guidance per country)

1. **Strict:** nothing is sent until consent is given. Content still renders, because delivery doesn't depend on measurement.
2. **Aggregate (default where legal advice allows):** anonymous events with no identifiers and nothing stored on the device. IP addresses are used only in memory at the collector (for rate limits and country) and never stored.
3. **Full (after marketing consent):** a first-party ID stored on the **shop's own domain**, our SDK runs in the shop's page. This gives visitor and session IDs, the attribution windows, frequency caps and audiences. Safari limits storage written by scripts to 7 days, so plan for 7-day attribution windows as the reliable default.

**Consent handling** follows Equativ's order (`AD-SERVING.md` §2): IAB GPP → standalone TCF v2.2 → Google Consent Mode v2 → CMP adapters (Shoptet's own cookie bar, Cookiebot, CookieYes, OneTrust, Didomi). No CMP or no answer = negative. React to changes during the session. Delete our storage when consent is withdrawn.

**Modelled numbers:** for traffic without consent we can estimate attributed sales from the consented share. Any modelled number is **always labelled as modelled** and kept separate from measured numbers.

**Never:** fingerprinting, cross-shop visitor IDs, or third-party cookies. **We are the shop's processor.** The moment we combine visitor data across shops, we become a controller with far bigger obligations. Cross-shop benchmarks use aggregates only.

---

## 7. Analytics product

### Metrics catalogue (defined once, in code)

- **Delivery:** requests, renders, fill rate, viewable impressions, viewability %, average time in view
- **Engagement:** clicks, click rate (on viewable impressions), add-to-carts, add-to-cart rate, dismisses, carousel slide reach (slides 1, 2, 3…)
- **Commerce:** attributed orders, attributed revenue (same product / halo), conversion rate, revenue per thousand viewable impressions, average order value
- **Sponsor:** spend, CPM, CPC, CPA, ROAS, pacing vs budget, share of voice
- **Quality:** IVT rate (by reason), consent rate, measured vs modelled share, SDK error rate, placement health (anchor missing %)
- **Incrementality:** lift vs holdout, with confidence intervals and minimum-sample warnings

### Dimensions

Time (hour, day, week, month, shop time zone), shop, placement, format, page type, campaign, line item, creative, sponsor, product, category, brand, slot position, device class, viewport bucket, country, traffic source (UTM / referrer class), consent state, IVT status, verified vs reported orders. With consent, also new vs returning and visit number.

### How "customizable" works

1. **A semantic layer in Rust.** Metrics and dimensions are declared in a versioned registry (`metrics.yaml`): SQL expression, allowed dimensions, format, description.
2. **The report builder** lets users pick metrics, dimensions, filters, a date range, a comparison period and a chart type. It produces a report spec (JSON).
3. **The API compiles the spec into parameterized ClickHouse SQL.** It always injects the tenant filter, limits the cost (rows scanned, timeout), and chooses the cheapest table (an hourly or daily aggregate if it covers the request, otherwise raw events).
4. **Saved reports, scheduled email/CSV exports and shareable read-only sponsor links**, plus a **Reporting API** (REST and CSV) and **a daily Parquet export to the customer's own bucket** for enterprise and agencies.

No customer ever writes SQL against ClickHouse directly.

### Attribution

- **Defaults:** last click within 7 days, with view-through within 1 day shown as a separate line and only with consent. Same-product and halo (any product) are reported separately.
- **Configurable per shop:** windows, models (last click, first click, linear), and what counts as a conversion.
- **Order sources:** platform webhooks (verified) or site-reported orders (marked unverified). Revenue is only counted once per order (de-duplication by shop + order ID).
- **Incrementality:** randomized holdouts per campaign (per visitor with consent, per pageview without). Power calculations are shown in the UI, so owners don't trust tests that are too small.

### Invalid traffic (IVT)

- **General IVT** (known bots and crawlers, data centre traffic, headless browsers, unrealistic timing) is labelled at the collector.
- **Sophisticated IVT** (click bursts per IP or impression, a click within 300 ms of render, repeated impression IDs, abnormal click rates by placement) is labelled by a stream job and a nightly job.
- **Billing and sponsor reports exclude IVT. Owners can see it** ("Bot Shield": filtered events with reasons).

---

## 8. Data stores and schemas

### ClickHouse

```sql
-- Raw events: source of truth for all analytics
CREATE TABLE events (
  event_id        UUID,
  event_time      DateTime64(3, 'UTC'),
  client_time     DateTime64(3, 'UTC'),
  tenant_id       UInt64,
  shop_id         UInt64,
  event_type      LowCardinality(String),
  placement_id    UInt64,
  format          LowCardinality(String),
  campaign_id     UInt64,
  line_item_id    UInt64,
  creative_id     UInt64,
  sponsor_id      UInt64,
  product_id      String,
  slot_index      UInt8,
  impression_id   UUID,
  page_type       LowCardinality(String),
  page_path       String,
  device_class    LowCardinality(String),
  viewport_w      UInt16,
  country         LowCardinality(FixedString(2)),
  traffic_source  LowCardinality(String),
  consent_state   LowCardinality(String),
  visitor_id      Nullable(UUID),      -- only with consent
  session_id      Nullable(UUID),      -- only with consent
  ivt_flags       UInt32,              -- bitmask of reasons; 0 = valid
  decision_source LowCardinality(String),
  order_id        String,
  revenue_minor   Int64,
  currency        LowCardinality(FixedString(3)),
  verified        UInt8,
  sdk_version     LowCardinality(String)
)
ENGINE = ReplacingMergeTree           -- de-duplicate on event_id
PARTITION BY toYYYYMM(event_time)
ORDER BY (tenant_id, shop_id, toDate(event_time), event_type, placement_id, event_id)
TTL toDateTime(event_time) + INTERVAL 60 DAY DELETE;    -- raw hot retention (see docs/adr/0001-clickhouse-60d-raw-events-ttl.md; older replay from Parquet archive)

-- Hourly aggregates, kept for 5 years (materialized view from events)
CREATE TABLE agg_hourly (
  hour DateTime, tenant_id UInt64, shop_id UInt64, placement_id UInt64, format LowCardinality(String),
  campaign_id UInt64, creative_id UInt64, sponsor_id UInt64, product_id String,
  page_type LowCardinality(String), device_class LowCardinality(String), country LowCardinality(FixedString(2)),
  consent_state LowCardinality(String), ivt UInt8,
  renders SimpleAggregateFunction(sum, UInt64),
  viewables SimpleAggregateFunction(sum, UInt64),
  clicks SimpleAggregateFunction(sum, UInt64),
  add_to_carts SimpleAggregateFunction(sum, UInt64),
  visitors AggregateFunction(uniq, Nullable(UUID))   -- consented reach
) ENGINE = AggregatingMergeTree
PARTITION BY toYYYYMM(hour)
ORDER BY (tenant_id, shop_id, hour, placement_id, campaign_id, creative_id, product_id, page_type, device_class, country, consent_state, ivt);
```

Attributed orders are computed by a worker job (orders joined to clicks within each shop's window) into `attributed_orders`, so dashboards never run heavy joins live.

**Tenant isolation layer 2:** ClickHouse row policies on `tenant_id` for the reporting user, on top of the API's mandatory filter.

### Postgres

- **Organizations:** `orgs`, `users`, `memberships` (roles: owner, admin, editor, viewer, agency, sponsor), `invitations`, `sessions`, `api_keys`
- **Shops:** `shops`, `shop_domains`, `connector_installs` (encrypted tokens)
- **Catalog:** `products`, `product_variants`, `categories`
- **Ads:** `placements`, `campaigns`, `line_items`, `creatives`, `sponsors`, `publishes` (versioned, so they can be rolled back)
- **Commerce:** `orders` (unique on shop + external ID)
- **Billing:**
  - `billing_ledger` (append-only, double-entry style)
  - `invoices`
  - `usage_snapshots`, frozen daily from ClickHouse after IVT filtering, so invoices never change when late data arrives
- **Operations:** `jobs` (if not on NATS), `audit_log` (append-only), `consent_configs`, `data_requests`

Row-level security is on for every tenant-scoped table, with `app.tenant_id` set per request. Migrations are SQLx, applied by CI, and must be backward compatible (expand → migrate → contract).

---

## 9. Sending data to third parties?

**Own the data; don't make a third-party analytics tool the core.**

- **It's the product.** Reports for owners and billing-grade numbers for sponsors must be ours, auditable and neutral. A sponsor paying per click won't accept "Google Analytics says so".
- **Cost.** Per-event SaaS pricing (Mixpanel, Amplitude, Segment, PostHog Cloud) becomes the biggest line item at hundreds of millions of events a month. ClickHouse on our own hardware is a fraction of that.
- **Privacy.** EU-only processing, our retention rules, one processor relationship with each shop. Every extra tool is another sub-processor in every shop's DPA.
- **Lock-in.** Our event schema and history stay portable.

**Integrations we do offer:**

- An optional push of events to the **shop's own GA4** (Measurement Protocol) and to Google Ads / Meta conversion APIs, if the owner switches it on and consent allows. This adds value without giving away the core.
- Reporting API, CSV, and a daily Parquet export to the customer's own bucket.
- **Outgoing webhooks** (campaign ended, budget reached, placement broken).

**The only third parties in the data path:** Cloudflare (edge, R2), the EU hosting provider, Sentry (errors only, no event data), email provider. All listed as sub-processors.

### 9a. Google Analytics: friendly by default

Most shops live in GA4, so **our data must show up there in GA's own language**, without breaking their existing setup.

**1. GA bridge in the SDK (client side, on by default when GA4 is detected):**

- The SDK detects `gtag`, `dataLayer` and Google Tag Manager. It never redefines them, only pushes to them.
- It sends GA4's **standard e-commerce promotion and list events**, so reports appear in GA's built-in "Promotions" and "Item list" views:

| Our event | GA4 event | Key parameters |
|---|---|---|
| Banner / carousel slide viewable | `view_promotion` | `promotion_id` (campaign), `promotion_name`, `creative_name`, `creative_slot` (placement + slot) |
| Banner / slide click | `select_promotion` | same |
| Product carousel / sponsored tiles viewable | `view_item_list` | `item_list_id` (placement), `item_list_name`, `items[]` with `index`, `item_id`, `promotion_id` |
| Product tile click | `select_item` | same + the clicked item |
| Add to cart from our tile | (left to the shop's own `add_to_cart`) | we add `item_list_id` / `promotion_id` to the item when the theme allows, so GA links it |

- **Consent:** GA's own Consent Mode decides what GA stores. We only push to `dataLayer`, and we respect the same consent signals for our own measurement.
- **Owner controls:** GA bridge on or off, which events, custom event-name prefix, and a "send to this GA4 property only" setting for shops with several GA tags.
- **De-duplication:** at most one `view_promotion` per impression, batched per pageview, so we don't flood their GA quotas or reports.

**2. Never use UTM tags on our internal links.** UTM parameters on links within the same site overwrite the visit's real traffic source in GA (e.g. Google Ads → "merchant"), which damages the shop's marketing reports. Promotion and list events are the correct mechanism. This is a common mistake, so the dashboard warns about it.

**3. Server side (phase 2, optional):** the GA4 **Measurement Protocol** for server-verified events (for example a sponsor-paid impression report into the shop's GA). It needs the shop's API secret, and GA's `client_id` read from the `_ga` cookie, only with consent.

**4. Reading from GA (phase 2, optional):** connect the shop's GA4 property (OAuth, read-only, Google Analytics Data API) to show context in our dashboard: e.g. "carousels drove 4.2% of all GA-attributed revenue", or total sessions as a denominator.

**5. GTM template (custom sites):** publish an official **Google Tag Manager Community Template** for our SDK, so agencies install it in GTM with a few clicks and consent settings built in.

**6. BigQuery:** many GA4 users export to BigQuery. Our daily export (section 9b) can also land in the shop's BigQuery dataset, so they can join our data with their GA export.

**"Why don't the numbers match GA?"** They never will exactly: different consent handling, bot filtering, attribution windows and models, ad blockers blocking GA but not us (or the reverse). The dashboard has a short explainer and a side-by-side view when GA is connected. That prevents support tickets and builds trust.

### 9b. CSV export of everything

**Rule: if you can see it, you can export it.** Every table, chart, report and list has an **Export** button, with the current filters, columns and date range applied.

| What | Formats | How |
|---|---|---|
| Any report or chart (standard or custom) | CSV, XLSX | Instant download up to 100k rows; larger exports run as a background job |
| **Raw events** (row-level) | CSV.gz, Parquet | Background job, by date range and filters; plan-dependent limits |
| Campaigns, placements, creatives, schedules (configuration) | CSV | Also **CSV import** for bulk create and edit (agencies love this) |
| Products as synced, with stock and price history | CSV | |
| Orders and attribution (order → click → campaign) | CSV | Verified vs reported column |
| Sponsor reports, invoices, billing ledger | CSV, PDF (invoices) | |
| Audit log, users and roles | CSV | |
| IVT ("Bot Shield") filtered events with reasons | CSV | |

**Implementation:**

- Exports are streamed straight from ClickHouse (`FORMAT CSVWithNames`) or Postgres (`COPY … TO STDOUT`) through the API. Nothing is buffered in memory, so a 10M-row export doesn't threaten the server.
- **Large exports:** a job writes a gzip file to R2, then the user gets an email and an in-app link (signed, expires in 7 days). Progress is shown in the UI.
- **Scheduled exports:** daily, weekly or monthly, by email or to the customer's bucket (S3, R2, GCS), SFTP or BigQuery. Google Sheets sync comes later.
- **Excel-friendly for CZ/SK:** UTF-8 with BOM, and a choice of separator. Czech and Slovak Excel expects `;` and decimal commas, so a "Excel (CZ/SK)" preset is the default for those locales. Plain RFC 4180 CSV (comma, dot decimals) is available for tools and agencies.
- **Stable, documented columns:** every export type has a versioned column schema in `docs/exports/`. We add columns at the end, never rename or remove within a version, so customers' spreadsheets and scripts don't break.
- **Safety:** exports respect tenant isolation and roles (a sponsor only exports their own campaigns). Every export is written to the audit log. Raw-event exports never include visitor IDs unless the owner explicitly enables it and consent covered it.
- **Same data as the screen:** exports go through the same semantic layer as the dashboard, so the CSV always matches what the user saw.

---

## 10. Observability (Grafana stack)

**Instrumentation:**

- Every Rust service uses `tracing` with OpenTelemetry export (traces, metrics, logs) through **Grafana Alloy**.
- Trace IDs pass from the API into jobs and connector calls, so you can follow one publish or one webhook end to end.

**Stack:**

- **Start:** Grafana Cloud's free tier (check its current limits). No servers to run.
- **Grow:** move to self-hosted Grafana + Mimir (or Prometheus) + Loki + Tempo on the ops server when the free tier no longer fits.
- **Sentry** for application and SDK errors (sampled), with releases linked to Git commits.

**Grafana is for us, not for customers.** Grafana is AGPL-licensed and isn't built for multi-tenant customer-facing reporting. Customers get our own report builder (section 7). Grafana connects to ClickHouse and Postgres (read replica) for internal business dashboards.

**Service level objectives, with burn-rate alerts:**

| SLO | Target |
|---|---|
| Collector availability (2xx/4xx vs 5xx/timeouts) | 99.95% / 30 days |
| Collector p99 latency | < 50 ms |
| Pipeline freshness (event time → queryable in ClickHouse) | p95 < 60 s |
| Event loss (SDK sent vs ClickHouse rows, sampled canary shops) | < 0.1% |
| Report API p95 | < 500 ms |
| Publish success (per connector) | 99.9% |
| Webhook processing lag | p95 < 30 s |

**Dashboards from day one:**

1. Pipeline: requests/s, NATS consumer lag, sink batch size, ClickHouse insert latency, rejected events by reason
2. Connectors: API calls, errors and rate-limit hits per platform; webhook lag; publish failures
3. SDK health: error rate by SDK version, placement anchor-missing rate per shop, viewability distribution
4. Data quality: IVT rate, consent rate, verified vs reported orders, late events
5. Business: active shops, events/day, MRR, sponsor spend
6. Infrastructure: CPU, memory, disk, Postgres replication lag, ClickHouse merges and parts, backup freshness

**Alerting** goes to email/Slack (and PagerDuty or Grafana OnCall later). Every alert has a runbook link in `docs/runbooks/`.

**Synthetic checks:** every 15 minutes, a headless check loads key pages of canary shops (and of every shop daily) and confirms each placement renders and its events arrive. That's the "slot health" feature.

---

## 11. Security and tenancy

- **Tenant isolation:**
  - Postgres row-level security + ClickHouse row policies + the API's mandatory tenant filter.
  - Tests that try to read across tenants run in CI.
- **Authentication:**
  - Magic link + passkeys for owners. Platform OAuth for Shoptet and Shopify installs.
  - SSO (SAML/OIDC) for agencies and enterprise later, through an identity provider such as Zitadel or Keycloak, self-hosted in the EU.
- **Authorization:** role-based per org and shop. Sponsors see only their own campaigns.
- **Secrets:** SOPS + age in the repo (encrypted), or Infisical. Platform tokens encrypted at the column level in Postgres.
- **Network:**
  - Only Cloudflare reaches the collector and API (an authenticated origin pull or Cloudflare Tunnel).
  - Databases live only on the private network. Admin access over WireGuard/Tailscale.
- **Supply chain:**
  - `cargo-deny` (licences, advisories), Dependabot, signed container images, an SBOM per release.
  - The SDK is built in CI from source and published with a hash, so Shoptet reviewers can verify it.
- **Storefront safety:**
  - Creatives are images or our templates only. Links are `https:` only.
  - A global and per-shop kill switch. The SDK is versioned with a staged rollout (canary shops → 10% → 100%).
- **Audit:** an append-only audit log of every config change, publish, role change and billing event.

---

## 12. Infrastructure and deployment

**Providers:**

- **Cloudflare:** DNS, WAF, CDN, R2, Tunnel.
- **An EU VPS/dedicated provider** (e.g. Hetzner), with all servers on its private network.
- Everything defined in **OpenTofu (Terraform)** and configured with **Ansible**, or a small k3s cluster from stage 2.

**Environments:** `dev` (local: Docker Compose with Postgres, ClickHouse, NATS and Grafana LGTM in one container), `staging` and `prod`, with the same layout but smaller sizes.

**CI/CD (GitHub Actions):**

- Lint, test, `cargo-deny`, migration check, SDK size and Lighthouse budget.
- Build container images → GHCR → deploy to staging automatically → deploy to prod on approval.
- Rolling restarts. Postgres migrations follow expand → migrate → contract.

### Sizing and cost by stage (rough; check current prices)

| Stage | Shops | Setup | Est. monthly cost |
|---|---|---|---|
| **1. Launch** | 0–300 | 3 servers: **app** (api + workers + collector + sink + NATS), **data** (Postgres + ClickHouse), **ops** (backups, synthetics; or Grafana Cloud free tier) | **≈ €60–120** |
| **2. Growth** | 300–3,000 | 2× collector/api behind Cloudflare load balancing; 3-node NATS; Postgres primary + replica; ClickHouse on its own large-disk server; self-hosted Grafana stack | **≈ €300–700** |
| **3. Scale** | 3,000+ / enterprise uptime contracts | k3s; ClickHouse 2 replicas + Keeper (sharding later); Postgres HA (Patroni) or managed; Valkey; decision service; second availability zone | **≈ €1,500+** |

Event volume to plan around: 2,000 shops × 150k pageviews × about 8 events ≈ **2.4 billion events a month**. Compressed in ClickHouse, that's roughly 30–60 bytes per event, so about 70–150 GB a month of raw data. With 60 days of hot raw data on SSD ([ADR-0001](adr/0001-clickhouse-60d-raw-events-ttl.md)) plus 5 years of `agg_hourly` (and Parquet archives in R2 for older replay), hot storage stays around 150–300 GB at stage 2. **Re-measure with real data in the stage 1 pilot.**

---

## 13. Reliability and disaster recovery

- **Postgres:** continuous WAL archiving with pgBackRest to R2 (point-in-time recovery), nightly full backups, a monthly restore drill.
- **ClickHouse:** nightly `BACKUP` to R2. If it's lost entirely, rebuild by replaying the Parquet archive (that's why the archive exists).
- **NATS:** 72 h retention, so the sink can be stopped for maintenance without losing events.
- **Collector:** if NATS is unreachable, the collector spools to local disk and drains on recovery. If the collector is unreachable, the SDK drops events after a short in-memory retry (no device storage). That's an accepted loss, measured by the event-loss SLO.
- **Delivery:** independent of all of the above, by design.
- **Runbooks** in `docs/runbooks/`: collector overload, NATS lag, ClickHouse disk full, Postgres failover, a bad SDK release (kill switch + rollback), a connector API outage, a data-subject request.

---

## 14. Repository layout (Cargo workspace)

```
merchant/
├─ crates/
│  ├─ core/          domain: tenants, placements, campaigns, rules, connector traits, event schema
│  ├─ api/           Axum: dashboard (Askama + htmx), report API + semantic layer, OAuth, webhooks
│  ├─ collector/     event intake, validation, enrichment, IVT labels → NATS
│  ├─ event-sink/    NATS → ClickHouse batches + Parquet archive → R2
│  ├─ workers/       sync, publish, attribution, roll-ups, billing usage, emails
│  ├─ decision/      (phase 2) pacing, frequency caps, holdouts
│  ├─ db/            SQLx (Postgres) queries + migrations
│  ├─ analytics/     ClickHouse client, schema migrations, metrics registry, query compiler
│  ├─ telemetry/     shared tracing/OpenTelemetry/Sentry setup
│  ├─ shoptet/  shopify/  web-embed/   connectors
├─ sdk/              sc.js (plain JS) + format renderers + consent adapters + tests
├─ shopify-extension/
├─ deploy/           OpenTofu, Ansible, Docker Compose (dev), Grafana dashboards as code, alert rules
├─ bench/            load tests (collector), SQL benchmarks
├─ e2e/              Playwright: formats × Shoptet templates × devices; Lighthouse budget
└─ docs/             PLAN.md, ARCHITECTURE.md, ADRs (decision records), runbooks
```

The current scaffold (SQLite, a single server binary) is migrated to this layout as step 1 of the build order.

---

## 15. Build order: enterprise design, lean start

The architecture is built to stage 3, but you **don't build all of it before the first paying shop**. The order:

1. **Foundation (weeks 1–3):**
   - workspace re-layout
   - Postgres + ClickHouse + NATS in Docker Compose
   - the event schema
   - collector → NATS → sink → ClickHouse
   - telemetry crate, Grafana Cloud, Sentry
   - CI with tests and budgets
2. **SDK v1 (weeks 3–7):**
   - hero carousel, strip, in-grid sponsored products and basket sponsored products
   - MRC viewability, consent adapters (Shoptet bar, Cookiebot, Google Consent Mode), the three modes
   - **GA bridge** (`view_promotion` / `select_promotion` / `view_item_list` / `select_item`)
   - kill switch
3. **Dashboard + analytics v1 (weeks 5–10):**
   - placements, campaigns, creatives, banner builder, scheduling
   - the metrics registry plus 6 standard reports
   - IVT labels
   - **CSV/XLSX export on every table and report from day one** (streamed), plus large exports as background jobs
4. **Shoptet connector (after the contract):** install, catalog, `order:create` webhook → attribution, publish via `/template-include`; then review.
5. **Custom reports + sponsors:** report builder, saved/scheduled reports, sponsor logins and share links, billing ledger.
6. **More formats + Shopify:** skyscraper, PDP, thank-you offer, corner card; the Shopify connector.
7. **Stage 2 infrastructure** once usage requires it: HA, the decision service (pacing, frequency caps, holdouts).

**Decision records:** write a short ADR in `docs/adr/` for each choice in section 0. Future team members (and investors' technical due diligence) will ask why.

---

## 16. Open risks

| Risk | Mitigation |
|---|---|
| **Legal view on aggregate mode** (EDPB 2/2023) | Privacy lawyer before launch; strict mode available everywhere |
| **Shoptet approval** of an "ads" addon (more sensitive than "carousels") | Pitch merchandising + sponsored products; ask Shoptet early |
| **Scope**: many formats × many templates × QA | Placement abstraction + Playwright matrix; launch with 4 formats |
| **Billing-grade accuracy** for sponsors | Frozen daily usage snapshots, IVT exclusion, event-loss SLO, reconciliation reports |
| **Running ClickHouse + NATS + Postgres** as a small team | Managed options exist for each (ClickHouse Cloud, Synadia, managed Postgres) if ops time becomes the bottleneck |
| **Shopify protected customer data**: reading orders (needed for attribution) requires requesting protected customer data access and meeting Shopify's data-protection requirements | Request only the order fields we need (order ID, line items, totals); no names/addresses; document it in the app submission |

---

*Sources: EDPB Guidelines 2/2023 on the technical scope of Art. 5(3) ePrivacy Directive (v2.0, Oct 2024); IAB/MRC viewability guidelines; Shopify checkout UI extension docs; Shoptet developer docs. Verify before relying on them.*
