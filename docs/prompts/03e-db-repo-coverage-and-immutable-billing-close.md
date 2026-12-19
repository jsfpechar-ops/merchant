# Brief `03e` — 100% Live-Postgres Repo SQL Coverage & Immutable Daily Billing Close (`usage_snapshots` + `billing_ledger`)

*Paste everything below the line into your implementing AI on a clean branch off `main` after `04b` (`0007_`) is merged.*

---

## 1. Explicit Scope Boundary

* **Files to create or edit**
  * `crates/db/migrations/0008_billing_rates_and_close_targets.sql` (additive-only migration adding `campaigns.unit_rate_minor` and the `SECURITY DEFINER` cross-tenant `sc_billing_close_targets()` helper — migrations `0001`–`0005` are on `main`, `0006` is `04a`, `0007` is `04b`)
  * `crates/db/src/repos/billing.rs` and `crates/db/src/repos/mod.rs` (immutable `usage_snapshots` + append-only `billing_ledger` repository functions against existing tables in `0001_init.sql`, plus `load_billing_close_targets` calling `sc_billing_close_targets()`)
  * `crates/db/tests/repos_full_coverage.rs` (live-Postgres `#[ignore]` integration test complementing `crates/db/tests/rls_isolation.rs` by exercising every runtime `sqlx::query` across all repository modules so the ban on `sqlx::query!` never hides SQL syntax/column bugs)
  * `crates/analytics/src/billing_query.rs` and `crates/analytics/src/lib.rs` (ClickHouse `events FINAL` verified `traffic_class = 'valid'` + 60s landing-confirmed CPC aggregator)
  * `crates/workers/src/billing.rs`, `crates/workers/src/lib.rs`, `crates/workers/src/config.rs`, and `crates/workers/src/main.rs` (spawn daily snapshot closer alongside existing `outbox`, `publish`, `pacing`, and `catalog_drift` loops, respecting `BILLING_DAY_CLOSE_DELAY = 6h` in shop local timezone)
* **Explicitly out of scope**
  * Modifying existing columns of `usage_snapshots` or `billing_ledger` in `0001_init.sql`.
  * Inferring billing unit rates from `budget_minor / overall_goal`.
  * External Stripe/invoicing HTTP integrations.

## 2. Verbatim Contracts (Verified Against `main`)

### A. Migration `crates/db/migrations/0008_billing_rates_and_close_targets.sql`

Matches `0004_campaign_goals.sql` (additive `campaigns` column) and `0005_pacing_targets.sql` (`SECURITY DEFINER` cross-tenant worker helper with `SET search_path = public, pg_temp` and `REVOKE ALL ... FROM PUBLIC` so `NOBYPASSRLS` workers never bypass `FORCE ROW LEVEL SECURITY` directly):

```sql
-- Step 3e: explicit integer billing unit rate on campaigns and cross-tenant billing close targets.
-- Additive-only migration (expand -> migrate -> contract).
-- `unit_rate_minor` is minor units per confirmed click (`cpc`) or per 1,000 viewables (`cpm`).
ALTER TABLE campaigns
    ADD COLUMN IF NOT EXISTS unit_rate_minor BIGINT NOT NULL DEFAULT 0;

ALTER TABLE campaigns
    ADD CONSTRAINT campaigns_unit_rate_minor_non_negative
    CHECK (unit_rate_minor >= 0);

-- `shops` and `campaigns` enforce FORCE ROW LEVEL SECURITY, so the background billing worker
-- enumerates active/recently-finished sponsor campaigns through this SECURITY DEFINER helper
-- before entering per-tenant `begin_tenant_tx` transactions.
CREATE OR REPLACE FUNCTION sc_billing_close_targets()
RETURNS TABLE (
    tenant_id       BIGINT,
    shop_id         BIGINT,
    time_zone       TEXT,
    sponsor_id      BIGINT,
    campaign_id     BIGINT,
    pricing_model   TEXT,
    unit_rate_minor BIGINT,
    currency        CHAR(3)
)
LANGUAGE sql
STABLE
SECURITY DEFINER
SET search_path = public, pg_temp
AS $$
    SELECT c.tenant_id,
           c.shop_id,
           s.time_zone,
           c.sponsor_id,
           c.id,
           c.pricing_model,
           c.unit_rate_minor,
           c.currency
    FROM campaigns c
    JOIN shops s ON s.id = c.shop_id AND s.tenant_id = c.tenant_id
    WHERE c.kind = 'sponsor'
      AND c.sponsor_id IS NOT NULL
      AND c.state IN ('live', 'paused', 'exhausted', 'completed')
    ORDER BY c.tenant_id, c.shop_id, c.sponsor_id, c.id;
$$;

REVOKE ALL ON FUNCTION sc_billing_close_targets() FROM PUBLIC;
```

### B. ClickHouse Verified Billing Aggregation (`crates/analytics/src/billing_query.rs`)

Queries `events FINAL` (never `agg_hourly`, because CPC billing requires exact 60-second `click` → `landing` join on `impression_id` and exclusion of `suspect`, `givt`, `sivt`, and `stale` deliveries beyond `STALE_GRACE_WINDOW = 10m`):

```rust
use chrono::NaiveDate;
use clickhouse::Client;
use sc_core::TenantId;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SponsorCampaignDailyUsage {
    pub tenant_id: TenantId,
    pub shop_id: i64,
    pub sponsor_id: i64,
    pub campaign_id: i64,
    pub billing_day: NaiveDate,
    pub valid_renders: i64,
    pub valid_viewables: i64,
    pub confirmed_clicks: i64,
}

pub async fn query_verified_sponsor_usage(
    client: &Client,
    tenant_id: TenantId,
    shop_id: i64,
    shop_time_zone: &str,
    billing_day: NaiveDate,
) -> anyhow::Result<Vec<SponsorCampaignDailyUsage>>;
```

* **Exact Clean-Traffic & 60s Landing Rules (`AGENTS.md` §4, `docs/TRAFFIC-QUALITY.md` lines 96 & 141, `crates/core/src/event.rs`):**
  1. Mandatory tenant & shop filter: `WHERE tenant_id = ? AND shop_id = ? AND sponsor_id > 0` on the `render`/`viewable`/`click` side (`tenant_id` is parameter #1), grouped by `(sponsor_id, campaign_id)`.
  2. **Strict Verified Clean-Traffic Filter:** `traffic_class = 'valid' AND bitAnd(ivt_flags, 256) = 0`. This strictly **excludes** `'suspect'` (datacenter IPs/ASNs, VPNs, clock skew — per `docs/TRAFFIC-QUALITY.md` lines 96 & 141, `suspect` is shown marked in owner reports and **never billed to sponsors**), `'givt'`, `'sivt'`, and `'stale'` (`ivt_flags::STALE_DELIVERY = 1 << 8 = 256`), while deliveries within the 10-minute `STALE_GRACE = 1 << 7` (`traffic_class = 'valid'`) remain eligible.
  3. **Landing-Confirmed Clicks (`confirmed_clicks`):** Count distinct `impression_id`s where a clean (`traffic_class = 'valid' AND bitAnd(ivt_flags, 256) = 0`) `event_type = 'click'` (`sponsor_id > 0`) occurred on `toDate(event_time, shop_time_zone) = billing_day` **and** a clean `event_type = 'landing'` with the **same `(tenant_id, shop_id, impression_id)`** occurred with `landing_time >= click_time` and `dateDiff('second', click_time, landing_time) <= 60` (`LANDING_CONFIRMATION_WINDOW`). **CRITICAL:** Do **not** filter `sponsor_id > 0` inside the `landing` subquery — direct `#sc=<impression_id>` landing events emitted by `sdk/src/entry.js` carry `sponsor_id = 0` and inherit `(sponsor_id, campaign_id)` from the joined `click` row. Include a `+ 60 second` lookahead buffer past midnight in the `landing` subquery so clicks at `23:59:30` confirmed at `00:00:10` are properly credited (`BILLING_DAY_CLOSE_DELAY = 6 hours` guarantees those landings have already arrived).

### C. Immutable Postgres Snapshot & Append-Only Ledger (`crates/db/src/repos/billing.rs`)

Matches exact columns in `crates/db/migrations/0001_init.sql` (`usage_snapshots` and `billing_ledger`) and `0008_billing_rates_and_close_targets.sql`:

```rust
use chrono::NaiveDate;
use sc_core::TenantId;
use sqlx::PgPool;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct BillingCloseTarget {
    pub tenant_id: i64,
    pub shop_id: i64,
    pub time_zone: String,
    pub sponsor_id: i64,
    pub campaign_id: i64,
    pub pricing_model: String,
    pub unit_rate_minor: i64,
    pub currency: String,
}

#[derive(Debug, Clone)]
pub struct CloseSponsorDayInput {
    pub shop_id: i64,
    pub sponsor_id: i64,
    pub billing_day: NaiveDate,
    pub valid_renders: i64,
    pub valid_viewables: i64,
    pub confirmed_clicks: i64,
    pub spend_minor: i64,
    pub currency: String,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct UsageSnapshotRow {
    pub id: i64,
    pub tenant_id: i64,
    pub shop_id: i64,
    pub sponsor_id: i64,
    pub billing_day: NaiveDate,
    pub valid_renders: i64,
    pub valid_viewables: i64,
    pub confirmed_clicks: i64,
    pub spend_minor: i64,
    pub currency: String,
}

/// Cross-tenant helper reading `sc_billing_close_targets()` under `NOBYPASSRLS`.
pub async fn load_billing_close_targets(pool: &PgPool) -> anyhow::Result<Vec<BillingCloseTarget>>;

/// Atomically freezes a daily `usage_snapshots` row (`ON CONFLICT DO NOTHING` — never overwrites!)
/// and appends the corresponding `charge` entry to `billing_ledger` when `spend_minor > 0`.
/// Returns `Ok(true)` if newly frozen, `Ok(false)` if already closed (idempotent).
pub async fn freeze_daily_usage_snapshot(
    pool: &PgPool,
    tenant_id: TenantId,
    input: &CloseSponsorDayInput,
) -> anyhow::Result<bool>;

/// Appends a post-invoice `credit` or `adjustment` entry to `billing_ledger` without mutating
/// `usage_snapshots` (`AGENTS.md` §4: frozen billing records are immutable).
pub async fn append_ledger_credit(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    sponsor_id: i64,
    amount_minor: i64,
    currency: &str,
    reference_id: &str,
    note: &str,
) -> anyhow::Result<i64>;
```

* **Integer Money Calculation (Zero Floats — Per Campaign, Summed Per `(shop_id, sponsor_id, billing_day)`):**
  * `cpc`: `campaign_spend_minor = confirmed_clicks.checked_mul(unit_rate_minor)`.
  * `cpm`: exact integer calculation in minor units `(valid_viewables as i128 * unit_rate_minor as i128) / 1000` converted via `i64::try_from` — **never** cast to `f64` and **never** infer `unit_rate_minor` from `budget_minor / overall_goal`.
  * `flat` / `cpa`: `campaign_spend_minor = 0` in daily usage snapshots (flat fees are invoiced on contract schedule; CPA awaits verified order attribution).
  * Sum `(valid_renders, valid_viewables, confirmed_clicks, campaign_spend_minor)` across campaigns belonging to the same `(shop_id, sponsor_id, billing_day)` using `checked_add` before calling `freeze_daily_usage_snapshot`.

## 3. Critical Traps — Do NOT Do These

* **Do NOT include `'suspect'` in sponsor billing queries** — `docs/TRAFFIC-QUALITY.md` lines 96 & 141 explicitly exclude datacenter/VPN/clock-skew (`suspect`) traffic from sponsor invoices; filter strictly on `traffic_class = 'valid' AND bitAnd(ivt_flags, 256) = 0`.
* **Do NOT infer rates from `budget_minor / overall_goal`** — always use explicit `campaigns.unit_rate_minor` from `0008_billing_rates_and_close_targets.sql`.
* **Do NOT query `shops` or `campaigns` directly across tenants in `sc-workers`** — `FORCE ROW LEVEL SECURITY` returns 0 rows under `NOBYPASSRLS`; always call `sc_billing_close_targets()`.
* **Do NOT issue `UPDATE` or `DELETE` against `usage_snapshots` or `billing_ledger`** — `AGENTS.md` §4 requires frozen `usage_snapshots` to be strictly immutable and `billing_ledger` to be strictly append-only.
* **Do NOT use floating-point math (`f32`/`f64`) to compute CPM or CPC `spend_minor`**.
* **Do NOT close a billing day in UTC midnight** — a reporting day and daily budget reset always use `shops.time_zone`, closed only after `local_day_end_utc + BILLING_DAY_CLOSE_DELAY` (6 hours).
* **Do NOT query `events` without `FINAL` in `query_verified_sponsor_usage`** — unmerged background parts in `ReplacingMergeTree` could otherwise overbill sponsors.
* **Do NOT use `sqlx::query!` macros or `.unwrap()` outside tests**.

## 4. Ordered Implementation Steps With Checkpoints

1. **Migration & Postgres Billing Repository:** Add `crates/db/migrations/0008_billing_rates_and_close_targets.sql` and implement `crates/db/src/repos/billing.rs` using `load_billing_close_targets`, `begin_tenant_tx`, `INSERT INTO usage_snapshots ... ON CONFLICT (shop_id, sponsor_id, billing_day) DO NOTHING RETURNING id`, and atomic `billing_ledger` `charge` / `credit` inserts.
   * *Checkpoint:* `cargo clippy -p sc-db --all-targets -- -D warnings && cargo test -p sc-db`
2. **100% Repo Live-PG Coverage Suite:** Write `crates/db/tests/repos_full_coverage.rs` covering every public function in `auth`, `audit`, `billing`, `campaigns`, `creatives`, `line_items`, `outbox`, `placements`, `products`, `publishes`, and `shops`, including RLS cross-tenant isolation under `sc_rls_tester`.
   * *Checkpoint:* `cargo test -p sc-db --tests` (and `cargo test -p sc-db -- --ignored` in CI `integration`)
3. **ClickHouse Verified Aggregator & Worker Job:** Implement `crates/analytics/src/billing_query.rs` (`traffic_class = 'valid' AND bitAnd(ivt_flags, 256) = 0`) and wire the hourly billing close loop into `crates/workers/src/billing.rs` and `crates/workers/src/main.rs` (sharing the single `shutdown_rx` channel alongside `outbox_task`, `publish_task`, `pacing_task`, and `drift_task`).
   * *Checkpoint:* `cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace && cargo deny --all-features check`

## 5. Mandatory Test Matrix

| Test Case | Input | Expected Output / Side Effect |
| :--- | :--- | :--- |
| **Unconfirmed click excluded from CPC** | `click` event for `imp-1` with no `landing` event (or `landing` at `+65s`) | `confirmed_clicks = 0`, `spend_minor = 0` |
| **Midnight-crossing confirmed click** | `click` at `23:59:40` `Europe/Prague`, `landing` at `00:00:15` (+35s) | Credited to `billing_day` (`confirmed_clicks = 1`) |
| **`suspect`, IVT & stale (>10m) excluded** | 10 `valid`, 4 `suspect` (`DATACENTER_ASN`), 5 `givt`, 3 `stale` (`STALE_DELIVERY`) clicks+landings | `confirmed_clicks = 10` (`suspect`, IVT, and stale excluded from billing; all raw events retained in ClickHouse) |
| **Integer CPM & CPC rate math** | Campaign A (`cpc`, `unit_rate_minor = 450`, `confirmed_clicks = 10`), Campaign B (`cpm`, `unit_rate_minor = 2500`, `valid_viewables = 1500`) for same sponsor | `spend_minor = 4500 + 3750 = 8250` (exact integer minor units, zero floats) |
| **Immutability on re-run** | Call `freeze_daily_usage_snapshot` twice for `(shop 1, sponsor 2, 2026-12-14)` | First call returns `Ok(true)` + writes 1 `billing_ledger` `charge`; second returns `Ok(false)` + writes `0` rows |
| **Post-invoice adjustment** | Call `append_ledger_credit(..., 5000, "CZK", "inv-99", "sponsor dispute credit")` | `usage_snapshots.spend_minor` unchanged; new `credit` row inserted into `billing_ledger` |
| **100% SQLx runtime query execution** | `cargo test -p sc-db --test repos_full_coverage -- --ignored` | Every repository function in `crates/db/src/repos/*` executes against Postgres 17 without runtime SQL/type error |

## 6. Orchestrator Review Checklist

- [ ] `git grep -niE "UPDATE\s+usage_snapshots|DELETE\s+FROM\s+usage_snapshots|UPDATE\s+billing_ledger|DELETE\s+FROM\s+billing_ledger" crates/` returns **0 matches**.
- [ ] `git grep -nE "f32|f64" crates/db/src/repos/billing.rs crates/workers/src/billing.rs` returns **0 matches**.
- [ ] `query_verified_sponsor_usage` queries `FROM events FINAL` with `tenant_id = ?` as parameter #1 and filters strictly on `traffic_class = 'valid'` (never `'suspect'`).
- [ ] `0008_billing_rates_and_close_targets.sql` adds `unit_rate_minor` with `CHECK (unit_rate_minor >= 0)` and revokes `PUBLIC` on `sc_billing_close_targets()`.
- [ ] `crates/db/tests/repos_full_coverage.rs` exercises all repository modules under `crates/db/src/repos/`.
- [ ] All four CI checks (`fmt`, `clippy`, `test`, `deny`) pass.
