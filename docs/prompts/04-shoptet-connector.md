# Prompt for the coding AI — Step 4: Shoptet Connector + E2E Matrix

*Paste everything below the line into your implementing AI on a clean branch off `main` (after Steps 2 and 3 are merged, and Shoptet API answers from `docs/outreach/MESSAGES.md` are confirmed).*

---

You are the senior Rust + QA engineer on **merchant**. Work in this repository only.

## Read first (source of truth, in order)

1. `AGENTS.md` — especially platform-neutral `crates/core`, EU Omnibus price rules, unminified JS, and security invariants.
2. `docs/PLAN.md` — §2 (how carousel reaches Shoptet), §4 (price accuracy, template coverage, API limits, review materials), §5 Phase 2, §7 (Shoptet questions).
3. `docs/ARCHITECTURE.md` — §3 (connectors & webhooks), §4 (sponsored-product integrity), §7 (verified order attribution), §10 (synthetic slot health checks).
4. `docs/RUNTIME-PROTOCOL.md` — §2 (S1–S4), §5.5 (Attribution state machine), §5.7 (Connector install state machine).
5. `docs/TRAFFIC-QUALITY.md` — Part 1 (CDN purge, `/v/{shop}.json`, setup expiry).
6. Existing `crates/shoptet`, `crates/core`, `crates/db`, `crates/api`, `crates/workers`, and `e2e/README.md`.

## Your task: build-order step 4, "Shoptet connector"

### 1. Shoptet REST client & token encryption (`crates/shoptet`)

- Implement a typed, rate-limit-aware Shoptet REST API client using `reqwest` (respecting `X-RateLimit-*` / `429 Retry-After` with exponential backoff and OpenTelemetry spans).
- Column-level AEAD encryption (`aes-256-gcm` or `chacha20poly1305` keyed via env `TOKEN_ENCRYPTION_KEY`) for `connector_installs.encrypted_token` (never log tokens).
- Implement OAuth / addon installation flow (`GET /connectors/shoptet/install`, callback, token exchange & refresh), driving `ConnectorInstallState` (`PendingAuth` → `Installed` → `Syncing` → `Active` / `Degraded` → `Uninstalled`).
- Save shop metadata on install: `#TEMPLATE#` name, languages, currency, timezone, domains (`shop_domains`).

### 2. Catalog sync & webhooks (`CatalogSource`, `OrderSource`)

- Implement `sc_core::CatalogSource` for Shoptet:
  - Initial paginated batch catalog import (`products`, prices in integer `*_minor`, stock, images, URLs per language).
  - **EU Omnibus rule:** populate `was_price_minor` **only** when Shoptet explicitly provides a legally compliant prior/reference price; otherwise leave `NULL`.
  - Register webhooks for product/stock changes, `order:create`, `order:cancel`/`order:refund`, and `addon:uninstall`.
- Implement webhook receiver in `crates/api` (`POST /webhooks/shoptet`) delegating verification & parsing to `crates/shoptet`:
  - Verify webhook signature (HMAC) and deduplicate by delivery ID.
  - Enqueue stock/price updates → trigger immediate out-of-stock swap & debounced re-publish.
  - Ingest `order:create` (`OrderSource`) with `verified = true` into Postgres `orders` (`UNIQUE (shop_id, external_id)`).
- Implement **Attribution worker** (`crates/workers/src/attribution.rs`, state machine §5.5):
  - Joins verified `orders` to confirmed `click` (7-day default window) and consented `viewable` (1-day default window) events into ClickHouse `attributed_orders`.
  - Separates **same-product** vs. **halo** conversions; handles `order:cancel` / refund reversals (`Attributed` → `Reversed`); guarantees each order is attributed at most once per model.

### 3. `/template-include` Publisher & Template Presets (`Publisher`)

- Implement `sc_core::Publisher` for Shoptet:
  - Publishes to Shoptet `/template-include`:
    1. Minimal `<style>` in `<head>` reserving exact placement height/aspect ratio (CLS `0.00`).
    2. Inline `<script type="application/json" id="sc-setup">` carrying the compiled setup document (`version`, `published_at`, `valid_until`, `kill`, placements).
    3. Async `<script src=".../sc.js">` loader tag (pointing to Shoptet CDN URL per Shoptet review rules).
  - Also uploads `/s/{shop}.json` and `/v/{shop}.json` to R2/S3 (or local CDN dir in dev) and triggers Cloudflare cache purge by exact URL / tag (`TRAFFIC-QUALITY.md` Part 1).
  - Honours `PublishState` invariants: versions strictly increase; `/v/{shop}.json` only advances after the new setup file is verified readable.
- Maintain a versioned JSON/TOML preset table (`crates/shoptet/presets/`) mapping every current Shoptet 3rd-generation template (Step, Classic, Techno, Waltz, Tango, Samba, Disco, Soul, Rock, Pop, Echo) × page type (`home`, `category`, `product`, `cart`) × desktop/mobile to safe CSS anchor selectors.

### 4. Weekly email report & Synthetic slot health

- Add a weekly merchant email job in `crates/workers` (Resend / SES HTTP adapter with a local console/file mailer in dev): views, clicks, verified attributed orders/revenue, sold-out items auto-swapped, and any broken placements.
- Add a synthetic slot-health checker job (or Playwright script) verifying placements render and emit events on canary pages.

### 5. Playwright E2E Matrix + Lighthouse Budget (`e2e/`)

- Populate `e2e/` with Playwright tests across fixture HTML snapshots representing Shoptet 3rd-gen templates × desktop (`1440×900`) & mobile (`390×844`):
  - Verifies all 4 launch formats render at preset anchors with **CLS = `0.00`** from our elements.
  - Verifies kill switch hides everything within one version check.
  - Verifies `POST /v1/e` receives `render`, `viewable`, `click`, and `landing` events.
  - Runs a Lighthouse performance & accessibility assertion (**performance drop ≤ 5 points**, accessibility score ≥ 95 on our component).
- Wire `e2e` into `.github/workflows/ci.yml` (can run on PRs touching `sdk/`, `e2e/`, or `crates/shoptet/`).

## Rules

- **Zero Shoptet types or HTTP logic inside `crates/core`.**
- Never store plaintext OAuth/API tokens in Postgres or logs.
- Every webhook endpoint must verify signatures before parsing untrusted payloads and be idempotent on duplicate deliveries.
- Keep `cargo fmt`, `cargo clippy -- -D warnings`, `cargo test`, `cargo deny --all-features check`, and Playwright tests green.

## How to deliver

- Feature branch, logical commits explaining **why**, one PR titled `Shoptet connector: install, catalog sync, webhooks, /template-include publisher, E2E matrix`.
- Include Shoptet review readiness notes (list of API endpoints called + frequency) in `docs/shoptet-review.md`.

## Done means

- Full Shoptet install → catalog sync → publish → `order:create` webhook → ClickHouse `attributed_orders` flow passes with mocked Shoptet HTTP API (`wiremock`).
- Playwright matrix passes with CLS `0.00` and Lighthouse drop ≤ 5 points.
- All CI jobs are green.

---

### Orchestrator Review Checklist (for reviewing the PR)

- [ ] **Platform boundary:** `crates/core` has zero Shoptet references (`rg -i shoptet crates/core` returns only the `Platform::Shoptet` enum variant).
- [ ] **Token & webhook security:** Tokens encrypted at rest; HMAC signature checked with constant-time comparison; duplicate webhook deliveries are idempotent.
- [ ] **Omnibus & stock safety:** `was_price_minor` never fabricated; out-of-stock webhook triggers removal/re-publish; payment pages excluded.
- [ ] **Attribution integrity:** Same-product vs. halo separated; one order attributed at most once per model; cancellations reverse attribution.
- [ ] **Storefront budgets:** Playwright confirms CLS `0.00` and Lighthouse drop ≤ 5 points across desktop & mobile templates.
