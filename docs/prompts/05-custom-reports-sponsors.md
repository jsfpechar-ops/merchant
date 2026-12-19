# Prompt for the coding AI — Step 5: Custom Reports, Sponsors, SIVT & Billing

*Paste everything below the line into your implementing AI on a clean branch off `main` (after Step 3 is merged).*

---

You are the senior Rust engineer on **merchant**. Work in this repository only.

## Read first (source of truth, in order)

1. `AGENTS.md` — especially billing integrity, frozen `usage_snapshots`, IVT labelling, money in `*_minor`, and two-layer tenant isolation.
2. `docs/ARCHITECTURE.md` — §7 (custom report builder, saved/scheduled reports, Reporting API, daily Parquet export, attribution & holdouts, IVT), §8 (`billing_ledger`, `usage_snapshots`, `invoices`), §9b (CSV/XLSX/Parquet export).
3. `docs/TRAFFIC-QUALITY.md` — Part 2 Layers 3–5 (landing confirmation, SIVT streaming + nightly re-scoring, traffic quality dashboard, false-positive replay & allow-lists).
4. `docs/AD-SERVING.md` — §3 (GSP sponsored-product ranking & reserve price, DSA transparency).
5. `docs/RUNTIME-PROTOCOL.md` — §4.6 (Click → landing confirmation), §5.6 (Billing day state machine).

## Your task: build-order step 5, "Custom reports + sponsors + billing"

### 1. Custom Report Builder, Saved/Scheduled Reports & Reporting API (`crates/api`, `crates/analytics`)

- Extend the semantic layer (`crates/analytics/metrics.yaml` + `compiler.rs`) with sponsor metrics (`spend_minor`, `cpm_minor`, `cpc_minor`, `cpa_minor`, `roas`, `pacing_pct`, `share_of_voice`, `confirmed_clicks`, `stale_delivery_rate`) and comparison periods (previous period / year-over-year).
- Implement **Custom Report Builder** UI (Askama + htmx): pick metrics, dimensions, filters, date range, comparison period, chart type → produces a validated JSON `ReportSpec` compiled via `compiler.rs`.
- Persist `saved_reports` and `scheduled_reports` (daily/weekly/monthly email or customer S3/R2/GCS bucket delivery; hourly/daily background runner in `crates/workers`).
- Expose a versioned **Reporting REST API** (`/api/v1/reports/run`, `/api/v1/reports/export.csv`, scoped API keys) + OpenAPI 3.1 spec + daily Parquet export job to customer-configured buckets.
- Add **Traffic Quality ("Bot Shield") dashboard** showing IVT rate by reason, landing-confirmed vs. total clicks, datacenter share, honeypot hits, stale delivery rate, and per-shop office/agency IP allow-list management.

### 2. Sponsor Portal, RBAC & Shareable Proof Links (`crates/api`, `crates/db`)

- Enforce strict **RBAC** across `owner`, `admin`, `editor`, `viewer`, `agency`, and `sponsor` roles:
  - A `sponsor` user can see and export **only their own `sponsor_id` campaigns, reports, and invoices** — enforced in both Postgres queries and ClickHouse compiler filter injection.
- Implement signed, revocable **read-only sponsor share links** (scoped to a single campaign or sponsor + date range, with CSV export of billed vs. filtered impressions/clicks and plain-language filtering reasons).
- Implement **sponsored-product GSP auction ranking** in `crates/workers` (`rank = bid × relevance`, generalized second price + minimum step capped at bid, per-placement reserve price, relevance floor, max N tiles per listing).

### 3. SIVT Pipeline & Landing Confirmation (`crates/workers`, `crates/analytics`)

- Implement **Click → Landing Confirmation** (`RUNTIME-PROTOCOL.md` §4.6): joins `click` and `landing` events sharing `(shop_id, impression_id)` within 60 s into a ClickHouse `confirmed_clicks` table/view. Only confirmed clicks are billable for CPC.
- Implement **SIVT detection** (`TRAFFIC-QUALITY.md` Layer 4):
  - Streaming/micro-batch checks: click bursts per IP/subnet/UA family per shop, clicks within 300 ms of render, repeated `impression_id` clicks, honeypot hits.
  - Nightly re-scoring job: robust z-score CTR outliers by placement/peer group, identical-attribute cluster detection, stale-delivery verification against published history (10-minute grace window vs. `stale_delivery`).
- **Rule replay harness:** CLI command (`sc-workers replay-ivt --days 30`) that replays candidate IVT rules over the last 30 days and prints impact delta per shop before rollout.

### 4. Frozen Billing Day & Append-Only Billing Ledger (`crates/workers`, `crates/db`)

- Implement `BillingDayState` (`Open` → `Closing` [day end in shop TZ + 6 h] → `Frozen` → `Invoiced` → `Credited`, §5.6) in `crates/core/src/state_machines.rs` with `proptest` invariants.
- Implement the **nightly billing freeze job**:
  - Runs after nightly SIVT re-scoring completes (day end in shop TZ + 6 h).
  - Computes billable `valid_renders`, `valid_viewables`, `confirmed_clicks`, and `spend_minor` (strictly excluding `givt`, `sivt`, `suspect`, and `stale`, and capping spend at the sponsor's budget — over-delivery is free per `AD-SERVING.md` §1).
  - Writes immutable `usage_snapshots` + double-entry `billing_ledger` `charge` rows.
  - Late IVT/stale discoveries never mutate frozen snapshots — they emit new `credit` rows in `billing_ledger` applied to the next invoice.
- Add invoice generation (`invoices` table, CSV + printable HTML/PDF view).

## Rules

- **Zero raw SQL from customer report specs.**
- **Money is `*_minor: i64` + ISO-4217 currency everywhere** (including CPM/CPC/CPA/reserve/bid calculations — use integer arithmetic with documented rounding).
- Write automated cross-sponsor isolation tests proving Sponsor A cannot read or export Sponsor B's data via API, dashboard, or share links.

## How to deliver

- Feature branch, logical commits explaining **why**, one PR titled `Custom reports, sponsor portal, SIVT pipeline, and frozen billing ledger`.

## Done means

- All unit tests, `proptest` state-machine tests, cross-tenant & cross-sponsor isolation tests, `cargo fmt`, `clippy -D warnings`, `cargo deny`, and live CI integration tests pass.
- An end-to-end test proves: duplicate/bot/unconfirmed clicks are excluded from `usage_snapshots`, sponsor budget caps are never exceeded, and a late IVT finding creates a `billing_ledger` credit without mutating the frozen snapshot.

---

### Orchestrator Review Checklist (for reviewing the PR)

- [ ] **Sponsor isolation:** Sponsor queries automatically bind both `tenant_id` and `sponsor_id` in Postgres and ClickHouse.
- [ ] **Billing immutability:** No `UPDATE` or `DELETE` SQL exists against `usage_snapshots` or `billing_ledger`.
- [ ] **Budget cap guarantee:** Sponsor spend never exceeds campaign `budget_minor` even under 1–2% CDN pacing over-delivery.
- [ ] **CPC integrity:** Only landing-confirmed, `traffic_class = 'valid'` clicks bill CPC.
- [ ] **No float money:** All bids, reserve prices, spend, and ledger entries are integer minor units.
