# Storefront Carousels — Build Plan v1

> **Update (December 2026):** the product scope grew to a full on-site ad platform with detailed analytics. [`ARCHITECTURE.md`](ARCHITECTURE.md) (architecture v2: Postgres + ClickHouse + NATS, consent-aware measurement, Grafana) **replaces the stack, SQLite and capacity sections below** wherever they conflict. The business plan, gaps, phases and Shoptet/Shopify requirements still apply.

*Working title. Repository: `jsfpechar-ops/merchant`. Language: **Rust** (decided). Shoptet first, Shopify second, then any website. Owners set it up themselves; we decide what shows and when, and the platform does as much of the showing as possible.*

---

## 1. What we're building

**For:** small and mid-sized e-shops (about 15k–500k visits a month), starting in CZ/SK on Shoptet.

**What owners get:**

1. **Product carousels that fill themselves** (the main feature): bestsellers in stock, new arrivals, on sale, last pieces, or a chosen category or brand. Sold-out items drop out automatically.
2. **Banner carousels**: hero banners and strips, with a simple banner builder (photo + headline + button, auto crops for desktop and mobile).
3. **Scheduling and a seasonal calendar** for CZ/SK, in Prague time.
4. **A weekly email report**: views, clicks, sales checked against real orders, sold-out problems avoided.

**Principles:**

- No code, no IT, and no picking positions on a screen.
- Fast pages: no jumping layout, the first slide loads immediately.
- Honest numbers.
- Safe to switch off instantly.

---

## 2. Architecture: control plane, not ad server

The original design (an edge Worker deciding on every pageview, KV, ClickHouse) was built for an ad server. With the control-plane approach, most of that disappears:

| Concern | Original plan | New plan |
|---|---|---|
| Delivering the setup to the storefront | A POST to a Worker on every pageview, reading KV | **Shoptet:** written into the page through `/template-include` when the owner publishes. **Shopify:** stored in Shopify's custom data fields (metafields) and rendered by the app block. **Any other website:** we publish static files (script, setup JSON, images) to R2, and Cloudflare's CDN delivers them. In every case there's no request to our server per pageview. |
| Where the carousel script lives | Our CDN | **Shoptet:** Shoptet CDN (required by Shoptet). **Shopify:** theme app extension files (served by Shopify). |
| Images | Cloudflare R2 | R2 as the master copy. On Shopify, also uploaded to Shopify Files (Shopify CDN). On Shoptet, served from our own EU CDN (confirmed by `api@shoptet.cz` on 2026-12-17, subject to final code review; never use partner e-shop FTP; addon JS/CSS/static files remain on Shoptet CDN via Addon Repository). |
| Analytics | Analytics Engine + ClickHouse + Postgres | **Our own Rust app** receives views and clicks, keeps counters in memory and saves them to SQLite every minute (per shop, slide and day). We keep totals only, not every event. **No ClickHouse, no Analytics Engine, no extra Worker.** |
| Orders and sales | Read from the browser's dataLayer | **Platform webhooks** (`order:create` on Shoptet, `orders/create` on Shopify), checked against the platform's API. |

### Recommended stack (small team, few vendors, EU data)

| Layer | Choice | Why |
|---|---|---|
| Language | **Rust for everything we run.** Small, unavoidable non-Rust pieces only where the platforms require them (see below). | One backend language, one binary to deploy |
| Server | **One small EU VPS** (e.g. Hetzner, about €5–10 a month), with **Cloudflare's free plan** in front for DNS, TLS and DDoS protection | The cheapest reliable option. The storefront never depends on this server, because the carousel setup lives in the shop's own pages. If it's down, we only lose some stats. |
| App (dashboard, API, webhooks, Shopify embedded admin) | **One Rust binary (Axum + Tokio)**, run by systemd or a single Docker container. Server-rendered pages with **Askama templates + htmx**, and Shopify's Polaris web components inside the Shopify admin. | No single-page app to build. We write Shopify OAuth, session-token checks, webhook signature checks and billing calls ourselves, because there's no official Rust SDK. |
| Database | **SQLite on the same server** (WAL mode), with **SQLx** (queries checked at compile time, built-in migrations). **Litestream** copies it continuously to R2 as backup. | Free, fast, nothing extra to run. Fits a single server easily. |
| Background jobs | **The same binary runs a worker loop** over a jobs table in SQLite, plus scheduled tasks | Catalog sync, publishing to platforms, weekly emails. No extra service. |
| Storefront events | **An `/e` endpoint in the same Rust app.** Events are batched in the browser (one request per pageview, sent on leave), with in-memory counters saved to SQLite every minute. | No Worker or Analytics Engine bill |
| Static publishing (custom sites) | **R2 bucket behind Cloudflare's CDN**: `/v1/sc.js` (versioned), `/s/{shop}.json` (setup, short cache, cleared on publish) | Our server is never in the path of a shopper's visit, on any platform |
| Images | **Cloudflare R2** (free tier covers the start) through `aws-sdk-s3`; crops and resizing at upload with the `image` crate | No fees for downloads |
| Platform APIs | `reqwest`; `graphql_client` for Shopify's GraphQL Admin API; our own small Shoptet REST client | Shoptet has no Rust SDK (its official one is PHP), but it's plain REST + JSON |
| Logging and errors | `tracing` + the `sentry` crate | |
| Email | Resend or Amazon SES (free or near-free at this volume) | Weekly report and alerts |
| Errors and uptime | **Sentry free tier** (app + carousel, sampled) + a free uptime monitor | Find out before owners do |
| Auth (Shoptet owners) | The Shoptet addon install hands us the shop identity; add magic-link login for the standalone dashboard | No passwords to manage |
| Billing | **Shopify Billing API** on Shopify. On Shoptet, two options confirmed by `api@shoptet.cz` (2026-12-16): Shoptet-billed alongside the merchant's tariff (monthly/annual/one-time, 30-day trial, Shoptet pays us commission) or self-billed at 0 Kč on Shoptet Doplňky (we bill via Stripe and pay Shoptet commission, trial up to us). Commission rates are set after approval. | |

Rough running cost at the start: **about €10–15 a month** (VPS + domain; everything else on free tiers). Check current pricing before committing.

**Why SQLite rather than Postgres:** one server, mostly reads, small writes (settings, products, counters). SQLite handles this easily at hundreds of shops and costs nothing.

**The trade-offs, and how we handle them:**

- **One writer at a time:** fine at this scale. Writes are batched.
- **One server only:** a deploy means a few seconds of restart. Acceptable, because shops don't depend on us to show carousels.
- **Backups are essential:** Litestream to R2, plus a weekly restore test.
- **Move to Postgres later if we ever need several servers:** keep the SQL simple and standard so the switch is a migration, not a rewrite.
- **Two database files:** `app.db` (shops, campaigns, products; critical) and `stats.db` (counters). Stats writes never slow the dashboard.

### Capacity: how many shops fit on one server

**Measured (December 2026):** a Rust + SQLite benchmark on a 4-core, 4 GB sandbox (WAL mode, `synchronous=NORMAL`). The sandbox disk is probably faster than a VPS disk, so all conclusions below assume real hardware is **5–10× slower**.

| Test | Result |
|---|---|
| Saving one minute of counters for 2,000 shops (40k upserts, 1 transaction) | **86 ms** |
| Dashboard query: one shop, 90 days, by slide (3.6M rows in the table) | **0.07 ms** |
| Insert 1M products | 1.3 s |
| Bulk update of 50k products (50 transactions) | 0.08 s (≈ 600k rows/s) |
| One commit per change (worst case) | ≈ 100k commits/s |
| Choosing 12 in-stock products for a carousel (1M products) | 0.29 ms |
| Size: 1M products / 3.6M daily stat rows | 193 MB / 65 MB |

**What that means per shop** (assuming 50k visits and 5k products per shop):

| Resource | Per 2,000 shops | Limit on a single €10–20 VPS | Rough ceiling |
|---|---|---|---|
| SQLite writes (counters + product changes) | Under 1% of one core, even at 10× slower | One writer | **50,000+ shops**; not the limit |
| Disk | Products ≈ 2 GB; stats with full detail ≈ 15 GB a year (measured: ≈ 7.7 MB per shop per year) | 80–160 GB | **≈ 5,000 shops** with full detail forever, **20,000+** with the roll-up rule below |
| Stats requests (one per pageview) | ≈ 115/s average, ≈ 1,000/s at the Black Friday peak | A Rust server on 2–4 cores handles well over 10k small requests/s (estimate; to be benchmarked) | **≈ 20,000 shops** at peak |
| Background work (feeds, syncs, images, publishing) | The real unknown: XML feeds and image resizing are CPU-heavy | 2–4 cores | **≈ 3,000–10,000 shops**, depending on feed sizes |

**Plan for:** about **3,000–5,000 shops on one €10–20 server**, and over 10,000 on a larger dedicated server (8–16 cores, about €40–60 a month). SQLite itself won't be what breaks first.

**What forces a second server**, in order of likelihood:

1. **An uptime guarantee for a large customer.** SQLite means one machine.
2. **Background work outgrowing one machine.** Extra worker machines can't write to the same SQLite file, so they would send results back to the main server over HTTP. At that point, switching to Postgres is usually the cleaner move.
3. **Detailed reporting across many months** (we keep daily totals, so this is far away).

### Analytics for owners: what SQLite can and can't do

**Measured:** a year of detailed stats for 200 shops (19.3M rows: per day × carousel × slide × product × device × page type, 1.5 GB). Each query reads only one shop's data, so speed stays the same at 20,000 shops.

| Owner report | Query time |
|---|---|
| Overview: last 30 days, per carousel | 1.1 ms |
| Trend chart: 90 days, per day | 1.3 ms |
| Mobile vs desktop, per carousel | 1.5 ms |
| Top 10 products by clicks, 90 days | 2.3 ms |
| This 30 days vs previous 30 days | 1.6 ms |
| Full year, per month, per carousel | 15.6 ms |

**Fully supported** (all from daily totals):

- views, clicks and click rate per carousel, slide and product
- mobile vs desktop, and by page type
- trends and period comparisons
- top and bottom slides and products
- revenue and orders from clicks, split into verified and site-reported, and "bought the clicked product" vs "bought something else"
- sold-out hours avoided, promos that went live on time
- the weekly email report

**Not possible from daily totals:**

- unique visitors (cookie-free by design, so not planned anyway)
- free-form filtering of individual events, funnels, visitor paths
- breakdowns we didn't decide on in advance (adding a new dimension means it's only collected from that day on)

If we ever need those: also write raw events as daily compressed files (Parquet) to R2 and query them with DuckDB, which runs embedded and free. No ClickHouse server needed. Not in v1.

**Roll-up rule to keep disk small:** keep full daily detail for 13 months (year-over-year comparisons). After that, merge into monthly totals per carousel and slide. That cuts long-term stats storage by about 30×.

**Before launch:** re-run the benchmark on the real VPS (it's kept in the repo under `bench/`), including a load test of the `/e` stats endpoint.

### What can't be Rust (the platforms require it)

| Piece | Language | Why |
|---|---|---|
| Storefront carousel | **Plain JavaScript (about 8 KB)** | It runs in shoppers' browsers. Shoptet requires readable, unminified source, which rules out WebAssembly (a compiled binary file, and much larger). |
| Shopify theme app extension | **Liquid + the same JavaScript** | It's Shopify's format |
| Admin page behaviour | **htmx + a few lines of JavaScript** | Pages are rendered by Rust; only interactions run in the browser |

All of this stays small: about 1–2k lines of JavaScript in total, against everything else in Rust.

### The carousel component (shared by both platforms)

- A single **Web Component** (`<sc-carousel>`) in plain JavaScript with no framework, **under about 8 KB gzipped**, written as **readable, unminified source** (a Shoptet requirement) and built automatically.
- It renders **its own product cards** and never copies the theme's cards. That removes the wrong-product and false-discount risks completely.
- **Styling:** it runs in Shadow DOM, with CSS variables (font, accent colour, corner radius, spacing) filled from the theme preset or the theme's settings, so it looks native.
- **Fixed proportions** so the page never jumps. The first slide loads immediately, the rest later.
- **Accessibility:** a visible pause button, no motion for users who've turned off animations, swipe, keyboard support, alt text required.
- **Modes:** carousel, or one banner per visit, rotating.
- **Honest view counting:** a slide counts as seen only when it was actually shown, at least 50% on screen, in an active tab, for at least 1 second. Each slide is counted once per pageview.
- **Kill switch:** a flag in the published setup hides everything immediately.

### How it reaches the page on each platform

**Shoptet**

- On install we save the shop's template (`#TEMPLATE#`) and language.
- On publish we write, through `/template-include`:
  - a small CSS block in the head that **reserves space** at the chosen preset position
  - the carousel setup as inline JSON (including future scheduled campaigns, so they switch on by themselves)
  - the script tag pointing to Shoptet's CDN
- The script places the carousel into the preset position for that template.
- Product data (price, image, stock) is synced from the Shoptet API. See the price risk in section 4.

**Shopify**

- The theme app extension provides an **app block** (owners drag it in the theme editor) and an **app embed** (for tracking).
- **Liquid renders the first slide on the server**, using live product prices and stock straight from Shopify. That gives the best page speed and prices that are always correct.
- Campaigns are stored in metafields or metaobjects. JavaScript then adds rotation and tracking.

---

## 3. Code layout (one GitHub repository)

```
storefront-carousels/            (Cargo workspace)
├─ crates/
│  ├─ server/              Axum binary: dashboard (Askama + htmx), API, webhooks, /e events, job worker
│  ├─ core/                campaigns, scheduling, product-selection rules, connector traits
│  ├─ db/                  SQLx queries + migrations (SQLite; app.db + stats.db)
│  ├─ shoptet/             connector: API client, webhooks, template-include publisher, template presets
│  ├─ shopify/             connector: OAuth, session tokens, GraphQL client, metafields, billing
│  └─ web-embed/           connector: XML feeds (Heureka / Zboží / Google), static CDN publisher, thank-you snippet
├─ carousel/               <sc-carousel> plain JavaScript Web Component (readable source + build)
├─ shopify-extension/      Shopify theme app extension (Liquid app block + app embed)
├─ bench/                 SQLite capacity + analytics benchmarks (re-run on real hardware)
├─ e2e/                    Playwright: every Shoptet template × desktop/mobile, Lighthouse checks
├─ deploy/                 systemd unit / Dockerfile, Litestream config, Caddy or Cloudflare setup
└─ docs/                   decisions, runbooks, Shoptet/Shopify review materials
```

**Connectors (the core never knows which platform it's talking to):**

```rust
#[async_trait]
pub trait CatalogSource { async fn sync(&self, shop: &Shop) -> Result<SyncReport>; }   // Shoptet API, Shopify API, XML feed, manual
#[async_trait]
pub trait Publisher     { async fn publish(&self, shop: &Shop, setup: &Setup) -> Result<PublishId>; } // template-include, metafields, CDN files
#[async_trait]
pub trait OrderSource   { async fn ingest(&self, shop: &Shop, raw: OrderEvent) -> Result<Option<Order>>; } // webhooks, thank-you snippet, REST API
```

Each order carries `verified: bool`: true when checked against a platform API, false when reported by a custom site.

**Core data model (first cut):**

- shops: platform, template, time zone, currency, languages, plan
- shop_domains
- users, memberships
- products: synced; price, stock, image, URL, per language
- carousels: type, position preset, style, mode
- slides or rules: banner slides, or product rules like "bestsellers in category X, in stock"
- schedules
- publishes: versioned, so any publish can be rolled back
- orders_attributed: unique per shop and order
- daily_stats
- jobs
- audit_log

---

## 4. Gaps to close

### Business and legal (before the Shoptet contract)

2. **Legal entity.** The Shoptet partner contract and invoicing need a company or trade licence (IČO) and VAT status.
3. **Name, domain and trademark check.** Shopify requires a unique app name.
4. **Terms, DPA and privacy policy.** The VPS provider, Cloudflare, Sentry and the email provider are sub-processors. Set a data retention period.
5. **Pricing on Shoptet.** Two billing models confirmed by `api@shoptet.cz` (2026-12-16): Shoptet-billed with tariff (monthly/annual/one-time, 30-day trial) or self-billed at 0 Kč on Shoptet Doplňky (we bill clients and remit commission, trial up to us). Specific commission rates and contract terms are set after addon approval.

### Product and compliance

6. **Price accuracy (most important on Shoptet).** Prices shown in our product carousels must match the shop. A stale price, or a "was" price that breaks the EU Omnibus rules, is a legal risk.
   - Sync on every product change.
   - Never show a "was" price unless the platform supplies a compliant one.
   - If Shoptet allows it, read prices from cached shop pages instead of our copy.
7. **Consent.** Views and clicks without consent are anonymous only (no storage). Matching clicks to orders needs consent, so get legal advice. Support Shoptet's own cookie bar first.
8. **Payment pages.** Auto-off on cart, checkout and payment pages.
9. **Accessibility** (European Accessibility Act). Covered by the carousel rules above.

### Technical

10. **Template coverage on Shoptet.** A preset position list for every current Shoptet template, plus automated tests (Playwright) on each one, desktop and mobile.
11. **A performance budget in CI.** A Lighthouse check on every change: page speed may drop by at most 5 points (Shopify allows 10, so stay well under).
12. **Catalog size and API limits.** Initial import in batches, then changes only through webhooks. Shoptet reviews actual API usage.
13. **Shops with several languages or currencies** (.cz plus .sk): handled in the data model from day one.
14. **Security.**
    - 2FA everywhere.
    - Secrets in environment files on the server (or a secrets manager), never in the repo.
    - Separate staging and production.
    - Continuous SQLite backup with Litestream to R2, plus a weekly restore test.
    - Dependabot and secret scanning.
    - Image uploads only, with links limited to https.
15. **Safe releases.** Versioned carousel builds, rollout to a few shops first, a global kill switch, and rollback of any single publish.
16. **Support.** A help page in CZ and SK, a 2-minute setup video, a support email, and a "send us your shop link" button inside the dashboard.

---

## 5. Phases

### Phase 0 — This week

- [ ] Submit the Shoptet addon proposal when intake reopens on **1 February 2027**, pitched as "self-filling product carousels + scheduled promos"
- [x] Email api@shoptet.cz the open questions (answered 2026-12-16 / 2026-12-17; see section 7 and `docs/outreach/MESSAGES.md`)
- [ ] Create a personal GitHub organization and the private repository (section 6)
- [ ] Register a Shopify Partner account and a development store
- [ ] Line up 5–10 friendly Shoptet shop owners for interviews and testing

### Phase 1 — Weeks 1–6: core and carousel (no Shoptet approval needed)

- [ ] Cargo workspace, SQLite schema + migrations, CI, Sentry, VPS + Litestream
- [ ] `<sc-carousel>`: banner and product modes, accessibility, view and click events, kill switch
- [ ] Dashboard: goal-first setup ("What do you want to do?"), simple banner builder, scheduling, desktop/mobile preview
- [ ] `/e` events endpoint + per-minute counters + daily summaries
- [ ] Test on a friendly shop by pasting the script into Shoptet's Editor → HTML code

### Phase 2 — After the Shoptet contract (about weeks 6–12)

- [ ] Addon install, shop identity, product import + webhooks, `order:create` order checks
- [ ] Publishing through `/template-include`, presets for every template
- [ ] Weekly email report
- [ ] Watch 5 owners set it up alone, then fix every place they get stuck
- [ ] Review materials: setup guide, demo video, list of API calls with purpose and frequency → submit (Shoptet review takes up to 4 weeks)

### Phase 3 — Shopify (about 6–8 weeks after the Shoptet launch)

- [ ] Shopify connector in Rust: OAuth, session-token checks, App Bridge, GraphQL only, expiring tokens, minimal access, webhook signature checks
- [ ] Theme app extension: app block with server-rendered first slide, app embed, deep link into the theme editor, block status shown on the app's home page
- [ ] Shopify Billing (upgrade and downgrade without contacting support), privacy webhooks
- [ ] Listing: unique name, demo video, test login → submit

### Phase 4 — Any website (after Shopify)

- [ ] Embed: one script line + one `<div data-sc="…">` tag per carousel; setup delivered as static files from the CDN
- [ ] Catalog from the shop's existing XML feed (Heureka, Zboží, Google Merchant), refreshed every 1–4 hours; JSON-LD fallback
- [ ] Orders through a thank-you-page snippet, GA4 purchase events or a REST API, marked "reported by the site"
- [ ] Our own login (magic link) and Stripe billing
- [ ] Product carousels never show "was" prices on custom sites (feeds can be hours old)
- [ ] Then small plugins: WordPress/WooCommerce, Wix, Webflow; a visual picker last

### Later

- Pinned products inside category listings
- Simple audiences (device, new or returning visitor, campaign source)
- Supplier-paid placements with proof links

---

## 6. GitHub setup (yes, do it now)

- **A personal GitHub organization**, kept completely separate from any work account.
- **2FA** on your account and required for the organization.
- **A private monorepo** with the layout in section 3.
- **The `main` branch is protected:** changes go through a pull request that has passed CI (`cargo fmt`, `clippy`, tests, Playwright, Lighthouse).
- **Dependabot, secret scanning and push protection** switched on.
- **Separate staging and production environments** (staging can be a second small process on the same VPS), with secrets in GitHub Environments.
- **Deployments:**
  - GitHub Actions builds the Rust binary and deploys it to the VPS over SSH on merge to `main`.
  - The Shopify CLI deploys the theme extension.
- **Planning:** GitHub Issues and a simple Project board.

---

## 7. Questions sent to Shoptet (`api@shoptet.cz`) & answers (Dec 2026)

1. **Banner images on own EU CDN vs Shoptet CDN:** **Answered (2026-12-17, Jakub Lokaj):** Frontend guidelines apply to addon code (JS, CSS, static addon files must be on Shoptet CDN via Addon Repository). Shoptet does not host addon data, so merchant-uploaded banner images may be served from our own EU CDN. Do **not** use a partner e-shop's FTP as central storage. Final confirmation happens at code review.
2. **Built-in banner positions API:** Not needed — we inject via `/template-include` and DOM presets.
3. **Stock/price webhooks & rate limits:** **Answered (2026-12-17, Jakub Lokaj):** Production webhooks are permitted and recommended over periodic polling. `sendPayload: "full"` is available for all API addons including product events; stock changes use `stock:movement`. Use async snapshot for initial catalog load, keeping occasional snapshot or entity detail checks as fallback. `order:create` and `order-confirmed` are standard. (Rate limits from docs: 50 concurrent/IP, 3/token, leaky bucket 117k drops / 130 drops/s.)
4. **`/template-include` locations, size limit & cache propagation:** **Answered (2026-12-17, Jakub Lokaj):** 1 code per location (`common-header`, `common-footer`, `order-confirmed`), re-inserting overwrites the existing code. **Hard limit: 8,192 characters.** Recommended: insert only small config (e.g., JSON) and load the script from Addon Repository. No guaranteed cache propagation time — test on a partner e-shop.
5. **Anonymous storefront events to our collector:** Standard for API addons; keep storefront rendering independent of collector availability.
6. **Reading prices/stock from cached shop pages (`/cache/`):** Documented as the expected XHR pattern (`/cache/` prefix, trailing slash).
7. **Shoptet cookie bar JS consent API:** Supported via our consent waterfall (GPP → TCF v2.2 → Google Consent Mode v2 → CMP adapters).
8. **Billing, commission, free tier / trials:** **Answered (2026-12-16, Kateřina Pacáková):** Two billing models: (a) Shoptet-billed with tariff (monthly, annual with discount, or one-time; 30-day standard trial; Shoptet pays us commission), or (b) self-billed (0 Kč on Shoptet Doplňky; we bill clients and remit commission to Shoptet; trial up to us). Commission rates and contract terms are set after approval. New addon intake reopens **1 February 2027**.

---

*Sources: Shoptet developer docs (addon lifecycle, frontend guidelines, /template-include, webhooks); Shopify App Store requirements, Built for Shopify requirements, revenue share. Verified December 2026; re-check before each submission.*
