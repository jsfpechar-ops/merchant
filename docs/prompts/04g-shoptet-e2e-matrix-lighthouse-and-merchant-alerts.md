# Brief `04g` — Playwright E2E Matrix, Lighthouse Budget Gate, Weekly Merchant Email & Synthetic Slot Health

*Paste everything below the line into your implementing AI on a clean branch off `main` after `04f` is merged.*

---

## 1. Explicit Scope Boundary

* **Files to create or edit**
  * `e2e/package.json`, `e2e/playwright.config.mjs` (Playwright + Lighthouse runner pinned with lockfile)
  * `e2e/fixtures/*.html` (static HTML snapshots reproducing Shoptet 3rd-gen template DOM structure: `step-home.html`, `step-category.html`, `classic-product.html`, `techno-cart.html`, plus `checkout-payment.html` to verify zero injection on payment steps)
  * `e2e/tests/placements.spec.mjs` (desktop `1440×900` + mobile `390×844` tests for all 4 launch formats, CLS `0.00`, kill switch, `/v1/e` events, accessibility pause/keyboard controls, and zero rendering on checkout)
  * `e2e/tests/lighthouse.spec.mjs` (compares baseline fixture vs. fixture with `sc.js` + `<style>` + `#sc-setup`: asserts **performance drop ≤ 5 points** and **accessibility score ≥ 95**)
  * `crates/workers/src/weekly_report.rs` (weekly merchant summary builder + `Mailer` trait with Resend HTTP adapter and dev file/console mailer)
  * `crates/workers/src/slot_health.rs` (synthetic slot-health evaluator checking SDK `error`-rate and anchor-missing % from ClickHouse `events` per shop + alerting/fallback flagging)
  * `crates/workers/src/config.rs`, `crates/workers/src/lib.rs`, `crates/workers/src/main.rs` (wire weekly report and slot-health loops onto shared `shutdown_rx`)
  * `.github/workflows/ci.yml` (add `e2e` job using GitHub-owned `actions/*` only; keep existing `rust`, `integration`, `sdk` job IDs untouched)
  * `.env.example` (document `RESEND_API_KEY`, `MAIL_FROM`, `MAIL_DEV_OUTBOX_DIR`, `WEEKLY_REPORT_INTERVAL_SECS`, `SLOT_HEALTH_INTERVAL_SECS`)
* **Explicitly out of scope**
  * New Postgres or ClickHouse migrations.
  * Live calls to real Shoptet production storefronts (all E2E tests run against local fixture pages served on loopback HTTP).
  * Custom report builder / sponsor portal (`05a`–`05d`).

## 2. Verbatim Contracts (Verified Against `main`)

### A. Playwright E2E Matrix & Performance Gates (`e2e/`)

| Check | Viewports | Hard Assertion |
| :--- | :--- | :--- |
| **4 launch formats render at preset anchors** | Desktop `1440×900`, Mobile `390×844` | `hero_carousel`, `strip`, `in_grid_sponsored`, `basket_sponsored` render inside `<sc-placement>` Shadow DOM with valid `https:`/`/` links, non-empty `alt`, and `"Sponsored"` + `rel="sponsored"` on sponsor-paid tiles |
| **Cumulative Layout Shift (CLS)** | Desktop & Mobile | `PerformanceObserver` (`layout-shift`) reports **`CLS === 0`** (`0.00`) attributable to our elements |
| **Kill switch** | Desktop | Serving `/v/{shop}.json` with `"kill": true` collapses all `<sc-placement>` elements within one version check |
| **Event telemetry (`/v1/e`)** | Desktop | Local mock collector receives valid `text/plain` JSON batches containing `render`, `viewable`, `click`, and (after clicking internal link) `#sc=` `landing` events |
| **Payment step exclusion** | Desktop | `checkout-payment.html` renders **0** `<sc-placement>` elements (PCI DSS v4.0 §6.4.3) |
| **Accessibility controls** | Desktop & Mobile | Carousel exposes visible pause button, respects `prefers-reduced-motion: reduce`, and supports ArrowLeft/ArrowRight keyboard navigation |
| **Lighthouse gate** | Mobile (throttled) | `baselineScore - withSdkScore <= 5` AND component accessibility score `>= 95` |

### B. Weekly Merchant Email (`crates/workers/src/weekly_report.rs`)

```rust
use async_trait::async_trait;
use chrono::NaiveDate;
use sc_core::TenantId;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WeeklyShopSummary {
    pub tenant_id: TenantId,
    pub shop_id: i64,
    pub period_start: NaiveDate,
    pub period_end: NaiveDate,
    pub valid_viewables: i64,
    pub confirmed_clicks: i64,
    pub attributed_orders: i64,
    pub attributed_revenue_minor: i64,
    pub currency: String,
    pub out_of_stock_swaps: i64,
    pub broken_placements: Vec<i64>,
}

#[async_trait]
pub trait Mailer: Send + Sync {
    async fn send(&self, to: &str, subject: &str, text_body: &str, html_body: &str) -> anyhow::Result<()>;
}
```

* Implement `ResendMailer` (explicit `3s` connect / `5s` request timeouts, `https://api.resend.com/emails`, never logs `RESEND_API_KEY`) and `LocalDevMailer` (writes `.eml`/JSON files to `MAIL_DEV_OUTBOX_DIR`, used whenever `RESEND_API_KEY` is unset).
* Format all money in integer minor units via `sc_core::money` / integer formatting — **never floats**.
* Escape all shop/placement strings in HTML emails (no unescaped merchant text in HTML).

### C. Synthetic Slot Health (`crates/workers/src/slot_health.rs`)

```rust
#[derive(Debug, Clone, PartialEq)]
pub struct PlacementHealth {
    pub tenant_id: TenantId,
    pub shop_id: i64,
    pub placement_id: i64,
    pub renders: u64,
    pub anchor_missing_errors: u64,
    pub error_rate_bp: u32, // basis points (0..=10_000), integer arithmetic
    pub degraded: bool,     // true when renders + errors >= 20 && error_rate_bp >= 500 (>= 5%)
}
```

* Queries ClickHouse `events` over the last 15 minutes per shop (mandatory `tenant_id = ?` filter), emits structured `tracing::warn!` + OTel metric when `degraded == true`, and feeds `broken_placements` into `WeeklyShopSummary`.

### D. CI Job Constraints (`.github/workflows/ci.yml`)

* **MUST keep `GIT_DEFAULT_HASH: sha256`** and **GitHub-owned `actions/*` only** (`actions/checkout@v7`, `actions/setup-node@v4`, `actions/cache@v6`). Unverified third-party actions fail with `startup_failure`.
* **MUST keep existing job id `rust` unchanged** (required by `main` ruleset).
* Trigger `e2e` job on all PRs (or path-filtered safely while never blocking the required `rust` check).

## 3. Critical Traps — Do NOT Do These

* **Do NOT use any third-party GitHub Action** (e.g., `treosh/lighthouse-ci-action`, `microsoft/playwright-github-action`) — install Playwright/Lighthouse via `npm ci` + `npx playwright install --with-deps chromium` inside `actions/setup-node@v4`.
* **Do NOT weaken CLS (`0.00`) or Lighthouse (`<= 5` drop) thresholds to make a flaky test pass.**
* **Do NOT use floating-point math for `attributed_revenue_minor` or `error_rate_bp`.**
* **Do NOT hold a Postgres transaction open while sending email over HTTP.**
* **Do NOT use `sqlx::query!` macros or `.unwrap()` outside tests.**

## 4. Ordered Implementation Steps With Checkpoints

1. **Playwright Fixtures & Functional Matrix (`e2e/`):** Build `sdk/` (`npm run build`), serve fixture HTML + mock `/v1/e` + `/v/{shop}.json` on loopback HTTP, and implement `e2e/tests/placements.spec.mjs`.
   * *Checkpoint:* `cd e2e && npm ci && npx playwright test tests/placements.spec.mjs`
2. **Lighthouse Gate (`e2e/tests/lighthouse.spec.mjs` + `.github/workflows/ci.yml`):** Implement baseline vs. SDK Lighthouse comparison asserting drop ≤ 5 pts and accessibility ≥ 95, and add the `e2e` CI job.
   * *Checkpoint:* `cd e2e && npx playwright test`
3. **Weekly Mailer & Slot Health (`crates/workers/src/weekly_report.rs`, `slot_health.rs`, `main.rs`):** Implement `WeeklyShopSummary`, `Mailer` (`ResendMailer` + `LocalDevMailer`), `PlacementHealth`, wire into `sc-workers`, and update `.env.example`.
   * *Checkpoint:* `cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace && cargo deny --all-features check`

## 5. Mandatory Test Matrix

| Test Case | Input | Expected Output / Side Effect |
| :--- | :--- | :--- |
| **Desktop & mobile CLS = 0.00** | Load `step-home.html`, `step-category.html`, `classic-product.html`, `techno-cart.html` at `1440×900` & `390×844` | All placements render; measured CLS = `0.00` |
| **Kill switch hides live placements** | Flip mock `/v/{shop}.json` to `kill: true` and trigger check | All `<sc-placement>` elements collapse to `0` height |
| **Payment step off-limits** | Load `checkout-payment.html` with live setup JSON | Zero `<sc-placement>` elements rendered; zero ad events sent |
| **Lighthouse budget** | Run Lighthouse on baseline vs. SDK-enabled fixture | Performance drop `<= 5` points; accessibility `>= 95` |
| **Weekly summary formatting** | `WeeklyShopSummary` with `attributed_revenue_minor = 123_450`, `currency = "CZK"`, HTML-special shop name `<Shop & Co>` | Rendered email shows `1234,50 CZK` (integer math) and HTML-escaped `&lt;Shop &amp; Co&gt;`; `LocalDevMailer` writes file without network |
| **Slot health degradation** | 90 renders + 10 `error` events (`1000 bp`) vs. 99 renders + 1 `error` (`100 bp`) | First returns `degraded = true`; second returns `degraded = false` |

## 6. Orchestrator Review Checklist

- [ ] `.github/workflows/ci.yml` uses **only** `actions/*` (zero third-party actions), preserves `GIT_DEFAULT_HASH: sha256`, and preserves job id `rust`.
- [ ] `e2e/tests/placements.spec.mjs` asserts `CLS === 0`, kill switch, `/v1/e` events, and checkout exclusion across desktop & mobile.
- [ ] `e2e/tests/lighthouse.spec.mjs` enforces performance drop ≤ 5 points and accessibility ≥ 95.
- [ ] `git grep -nE "\.unwrap\(\)|\.expect\(|panic!\(|todo!\(" crates/workers/src` returns **0 matches** outside `#[cfg(test)]`.
- [ ] All four Rust checks (`fmt`, `clippy`, `test`, `deny`), `sdk` tests, and `e2e` job pass in CI.
