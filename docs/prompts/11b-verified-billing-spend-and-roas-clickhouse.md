# Brief `11b` — Verified Billing-Ledger Spend & Honest ROAS in ClickHouse (`0006_` + `metrics.yaml`)

*Paste everything below the line into your implementing AI on a clean branch off `main` (can run in parallel with `11a`, `11c`, `11d`, `11e`, `11f`).*

---

## 1. Explicit Scope Boundary

* **Goal:** Replace the temporary modelled-revenue placeholders in `crates/analytics/metrics.yaml` (`spend_minor`, `cpm_minor`, `cpc_minor`, `cpa_minor`) and the hardcoded `"0"` `roas` metric with **verified, billing-ledger-backed ad spend** synced daily from Postgres (`usage_snapshots` + `billing_ledger` credits) into a new ClickHouse table `billing_spend_daily` (`0006_billing_spend_daily.sql`).
* **Allowed files to edit:**
  * `crates/analytics/migrations/0006_billing_spend_daily.sql` *(new ClickHouse migration: `billing_spend_daily` `ReplacingMergeTree(version)` table + tenant row policy pattern matching `0001_`–`0005_`)*
  * `crates/analytics/src/migrations.rs` *(register `0006_billing_spend_daily` as `MIGRATIONS[5]` and update migration count/name unit tests)*
  * `crates/analytics/src/billing_spend.rs` *(new module: `BillingSpendDailyRow` struct + `upsert_billing_spend_daily(client, rows)` writer + `query_campaign_spend_minor` helper)*
  * `crates/analytics/src/lib.rs` *(export `pub mod billing_spend;`)*
  * `crates/analytics/metrics.yaml` *(update `spend_minor`, `cpm_minor`, `cpc_minor`, `cpa_minor`, and `roas` descriptions & expressions; add a `billing_spend` source or left-joined daily spend CTE in `compiler.rs` so spend is always real integer minor units and `roas` is `0.0` whenever spend is `0`)*
  * `crates/analytics/src/compiler.rs` *(compile queries requesting any spend/cost/ROAS metric by joining tenant-scoped `billing_spend_daily FINAL` aggregated by requested dimensions, while keeping all non-spend queries 100% unchanged)*
  * `crates/workers/src/billing.rs` *(after freezing each `usage_snapshots` day and after issuing any late-IVT `billing_ledger` credit, write the updated net campaign-day spend row into ClickHouse `billing_spend_daily` idempotently)*
  * `crates/analytics/tests/billing_spend.rs` *(unit + `#[ignore]` live ClickHouse integration tests)*
* **Explicitly OUT of scope:** Do **not** alter `usage_snapshots` immutability in Postgres (`AGENTS.md` §4: frozen daily snapshots never change; post-invoice adjustments are append-only `billing_ledger` credit rows). Do **not** expose raw SQL to customers. Do **not** use floating-point numbers for money (`spend_minor` stays `Int64` integer minor units).

## 2. Verbatim Contracts & Signatures

### A. ClickHouse Migration `crates/analytics/migrations/0006_billing_spend_daily.sql`

```sql
CREATE TABLE IF NOT EXISTS billing_spend_daily (
    tenant_id       UInt64,
    shop_id         UInt64,
    sponsor_id      UInt64,
    campaign_id     UInt64,
    billing_day     Date,
    currency        LowCardinality(FixedString(3)),
    gross_minor     Int64,
    credits_minor   Int64,
    net_spend_minor Int64,
    version         UInt64
)
ENGINE = ReplacingMergeTree(version)
PARTITION BY toYYYYMM(billing_day)
ORDER BY (tenant_id, shop_id, campaign_id, billing_day);
```

* `net_spend_minor = greatest(0, gross_minor - credits_minor)` (integer minor units, never float).
* `version` is a monotonically increasing Unix millisecond timestamp (`Utc::now().timestamp_millis() as u64`), so re-syncing after a late-IVT credit cleanly supersedes the previous row under `ReplacingMergeTree(version)` + `FINAL`.

### B. ClickHouse Spend Writer (`crates/analytics/src/billing_spend.rs`)

```rust
#[derive(Debug, Clone, PartialEq, Eq, clickhouse::Row, serde::Serialize, serde::Deserialize)]
pub struct BillingSpendDailyRow {
    pub tenant_id: u64,
    pub shop_id: u64,
    pub sponsor_id: u64,
    pub campaign_id: u64,
    pub billing_day: u16, // ClickHouse Date (days since 1970-01-01)
    pub currency: String,
    pub gross_minor: i64,
    pub credits_minor: i64,
    pub net_spend_minor: i64,
    pub version: u64,
}

pub async fn upsert_billing_spend_daily(
    client: &clickhouse::Client,
    rows: &[BillingSpendDailyRow],
) -> anyhow::Result<usize>
```

### C. Honest Semantic-Layer Definitions (`crates/analytics/metrics.yaml` + `compiler.rs`)

When a report spec includes any of `spend_minor`, `cpm_minor`, `cpc_minor`, `cpa_minor`, or `roas`:
- Query tenant-filtered `billing_spend_daily FINAL` scoped to `tenant_id = ?` and `billing_day BETWEEN toDate(?, {tz}) AND toDate(?, {tz})` (plus any `shop_id`, `sponsor_id`, `campaign_id` filters from the report spec!).
- Formulas (all integer minor units except `roas` ratio):
  - `spend_minor`: `toInt64(coalesce(spend.net_spend_minor, 0))` (verified, **not** modelled!)
  - `cpm_minor`: `if(spend.net_spend_minor <= 0 OR viewables = 0, toInt64(0), intDiv(1000 * spend.net_spend_minor, viewables))`
  - `cpc_minor`: `if(spend.net_spend_minor <= 0 OR confirmed_clicks = 0, toInt64(0), intDiv(spend.net_spend_minor, confirmed_clicks))`
  - `cpa_minor`: `if(spend.net_spend_minor <= 0 OR verified_orders = 0, toInt64(0), intDiv(spend.net_spend_minor, verified_orders))`
  - `roas`: `if(spend.net_spend_minor <= 0, 0.0, toFloat64(verified_revenue_minor) / toFloat64(spend.net_spend_minor))`
- When a report includes dimensions that `billing_spend_daily` does not have (e.g., `creative_id`, `placement_id`, `device_class`, `page_type`), return a typed `CompileError::UnsupportedDimensionForMetric` with a clear message instead of silently duplicating spend across rows!

## 3. Critical Traps — Do NOT Do These

* **Do NOT use `clickhouse::Client::with_option(...)`:** Always use `with_setting(...)` (`AGENTS.md` §5).
* **Do NOT double-count spend on joins:** Always aggregate `billing_spend_daily FINAL` to the exact grain of the join key (`tenant_id` + requested shared dimensions) in a CTE/subquery BEFORE joining with `events`, and reject incompatible finer dimensions (`creative_id`, `placement_id`, `product_id`, `device_class`, `page_type`, `country`, `consent_state`, `traffic_class`, `hour`) with a clear `CompileError`!
* **Do NOT skip tenant isolation on the spend CTE:** The `billing_spend_daily` subquery MUST carry its own mandatory `tenant_id = ?` predicate (`AGENTS.md` §4).
* **Do NOT break `billing.rs` if ClickHouse write transiently fails:** Log a warning with `tenant_id`, `shop_id`, and `billing_day` without rolling back the frozen Postgres `usage_snapshots` row; re-sync cleanly on the next billing tick.
* **Do NOT use `.unwrap()` or `.expect()` outside `#[cfg(test)]`.**

## 4. Ordered Implementation Steps with Checkpoints

1. Add `crates/analytics/migrations/0006_billing_spend_daily.sql` and register it in `crates/analytics/src/migrations.rs`.
   Checkpoint: `cargo test -p sc-analytics migrations`
2. Implement `crates/analytics/src/billing_spend.rs` (`BillingSpendDailyRow`, `days_since_epoch(NaiveDate)`, `upsert_billing_spend_daily`).
   Checkpoint: `cargo test -p sc-analytics billing_spend`
3. Update `crates/analytics/metrics.yaml` and `crates/analytics/src/compiler.rs` with the tenant-scoped `billing_spend_daily FINAL` CTE and incompatible-dimension guard.
   Checkpoint: `cargo test -p sc-analytics`
4. Wire `upsert_billing_spend_daily` into `crates/workers/src/billing.rs` after both daily snapshot close and late-IVT credit issuance.
   Checkpoint: `cargo test -p sc-workers`
5. Run all four mandatory gates:
   ```sh
   cargo fmt --all --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   cargo deny --all-features check
   ```

## 5. Mandatory Test Matrix

| Test Case | Input / Setup | Expected Output / Status |
| :--- | :--- | :--- |
| Migration registry | `MIGRATIONS` slice in `sc-analytics` | Length `6`; `MIGRATIONS[5].name == "0006_billing_spend_daily"` |
| Spend + ROAS SQL compilation | Report spec with `["revenue_minor", "spend_minor", "roas", "cpm_minor", "cpc_minor"]`, dimension `["campaign_id"]` | Generated SQL contains `billing_spend_daily FINAL`, binds `tenant_id` in **both** events and spend subqueries, computes `revenue / spend` guarded by `spend <= 0` |
| Incompatible dimension guard | Report spec with `["spend_minor"]` + dimension `["creative_id"]` | Returns `Err(CompileError::UnsupportedDimensionForMetric)` instead of duplicating spend |
| Late-IVT credit net spend | `gross_minor = 10_000`, `credits_minor = 2_500` → row written with newer `version` | `net_spend_minor == 7_500`; `credits_minor > gross_minor` clamps cleanly to `0` |
| Zero-spend ROAS honesty | Verified revenue `50_000`, spend `0` | `roas` evaluates to `0.0` (never `Inf`/`NaN`, never fabricated `1.0`) |
| Cross-tenant spend isolation (`#[ignore]` live CH) | Tenant 1 & Tenant 2 rows in `billing_spend_daily` | Query for Tenant 1 never sums Tenant 2 spend |

## 6. Orchestrator Review Checklist

- [ ] `crates/analytics/metrics.yaml` no longer computes `spend_minor`, `cpm_minor`, `cpc_minor`, or `cpa_minor` from `events.revenue_minor` and no longer hardcodes `roas` to `"0"`.
- [ ] Every generated SQL query referencing `billing_spend_daily` explicitly binds `tenant_id = ?` inside the spend subquery.
- [ ] `git grep -n "with_option" crates/analytics` returns `0` matches.
- [ ] `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, and `cargo deny --all-features check` all exit `0`.
