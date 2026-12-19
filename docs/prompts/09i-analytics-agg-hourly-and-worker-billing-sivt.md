# Brief `09i` — ClickHouse `agg_hourly` Merge-Safe Rebuild, Honest `roas`, Tenant-Scoped `sc-replay-ips` & Worker Billing/SIVT/Pacing/Report Fixes

*Paste everything below the line into your implementing AI on a clean branch off `main` (after `09a` and `09g` are merged).*

---

## 1. Explicit Scope Boundary

* **Allowed files to edit or create:**
  * `crates/analytics/migrations/0005_agg_hourly_merge_safe.sql` *(new file)*
  * `crates/analytics/src/migrations.rs`
  * `crates/analytics/metrics.yaml`
  * `crates/analytics/src/registry.rs`
  * `crates/analytics/src/reports.rs`
  * `crates/analytics/src/traffic_quality.rs`
  * `crates/core/src/state_machines.rs` *(align `BillingDayState::transition` for late credit on `Frozen`)*
  * `crates/autopilot/src/bin/replay_ips.rs`
  * `crates/workers/src/sivt.rs`
  * `crates/workers/src/billing.rs`
  * `crates/workers/src/pacing.rs`
  * `crates/workers/src/slot_health.rs`
  * `crates/workers/src/weekly_report.rs`
  * `crates/workers/src/scheduled_reports.rs`
  * `crates/workers/src/config.rs`
  * `crates/workers/src/main.rs`
  * `.env.example`
* **Explicitly out of scope:** Modifying `usage_snapshots` or `billing_ledger` immutability invariants; `crates/core/src/event.rs`.

## 2. Verbatim Contracts (Verified Against `main`)

### A. Merge-Safe ClickHouse `0005_agg_hourly_merge_safe.sql` (`crates/analytics/`)

* **Why (GAP-46 — DO NOT skip this!):** Migration `0003` added `requests UInt64` and `sdk_errors UInt64` as **plain `UInt64`** on `agg_hourly` (`ENGINE = AggregatingMergeTree`), and `traffic_class` is **NOT in `agg_hourly`'s `ORDER BY` key**. On an `AggregatingMergeTree`, plain `UInt64` columns are **not summed** during background merges (ClickHouse keeps one arbitrary row's value), and all `ivt = 1` classes (`givt`, `sivt`, `suspect`, `stale`) collapse into one row with an arbitrary `traffic_class`!
* **Exact DDL in `crates/analytics/migrations/0005_agg_hourly_merge_safe.sql`:**
  1. `DROP VIEW IF EXISTS agg_hourly_mv;`
  2. Alter `requests` and `sdk_errors` on `agg_hourly` to `SimpleAggregateFunction(sum, UInt64)` so ClickHouse sums them across merges:
     ```sql
     ALTER TABLE agg_hourly
         MODIFY COLUMN requests SimpleAggregateFunction(sum, UInt64) DEFAULT 0,
         MODIFY COLUMN sdk_errors SimpleAggregateFunction(sum, UInt64) DEFAULT 0;
     ```
  3. Recreate `agg_hourly_mv` populating `requests` (`sum(toUInt64(event_type = 'request'))`), `sdk_errors` (`sum(toUInt64(event_type = 'error'))`), and `toUInt8(traffic_class != 'valid') AS ivt` (so `'suspect'` and `'stale'` are excluded when `exclude_ivt = true`!).
  4. **Keep `traffic_class` dimension on `events` (`agg_hourly_col: null` in `metrics.yaml`)** — OR create a separate `agg_hourly_quality` table with `traffic_class` in `ORDER BY` if >60-day `DataQuality` history is needed. For `09i`, **keep `traffic_class` with `agg_hourly_col: null`** so `DataQuality` never silently collapses `'givt'`/`'sivt'`/`'suspect'`/`'stale'` on merge, while setting `agg_hourly_expr: "sum(agg_hourly.requests)"` on `requests` and `agg_hourly_expr: "sum(agg_hourly.sdk_errors)"` on `sdk_errors` so `ByPlacement` resolves cleanly to `BackingTable::AggHourly`!
* Register migration version `5` (`"0005_agg_hourly_merge_safe"`) in `crates/analytics/src/migrations.rs` and update the two existing `assert_eq!(MIGRATIONS.len(), 4)` assertions (`migrations.rs:150` and `:166`) to `5`.

### B. Honest `roas` in `metrics.yaml` & Tenant-Scoped `sc-replay-ips`

* **`crates/analytics/metrics.yaml` (`roas`):** Currently `intDiv(100 * revenue, greatest(1, revenue))` — always `100%`! Replace the placeholder expression so it does NOT fabricate `100%` (either set `events_expr: "0"` with an explicit `"not available until ad spend is ingested"` description, or compute revenue / `greatest(1, spend)` only if a verified cost column exists — keep all existing `registry.rs`/`compiler.rs` tests passing and add a test proving `roas` never divides revenue by revenue).
* **`crates/autopilot/src/bin/replay_ips.rs`:**
  * Require `--tenant-id <i64>` (`> 0`), failing fast before opening DB/ClickHouse queries when omitted or invalid.
  * Query `bandit_snapshots` inside `sc_db::begin_tenant_tx(&pool, TenantId(tenant_id))` with `WHERE s.tenant_id = $1 AND s.captured_at >= $2`.
  * Bind `WHERE tenant_id = ? AND ivt = 0 AND hour >= toStartOfHour(?)` (same UTC `cutoff` instant as Postgres!) on ClickHouse `agg_hourly`.

### C. Shop-Local Timezone SIVT Bounds, 7-Day Catch-Up & `BillingDayState` Late-Credit Consistency (`state_machines.rs`, `traffic_quality.rs`, `sivt.rs`, `billing.rs`)

* **Fix `day_bounds` UTC mismatch (`crates/analytics/src/traffic_quality.rs`, `crates/workers/src/sivt.rs`):**
  * Compute `[from_utc, to_utc)` in `shop.time_zone` via Postgres:
    `SELECT (($1::date)::timestamp AT TIME ZONE $2) AS from_utc, ((($1::date + 1)::timestamp) AT TIME ZONE $2) AS to_utc`
    matching `query_verified_sponsor_usage` (`billing_query.rs`) so `00:00–02:00` local events in `Europe/Prague` are never missed by nightly SIVT. Keep existing `score_shop_day` signature backwards-compatible (or pass `from_utc`/`to_utc` via an internal helper while preserving test signatures).
* **7-Day Catch-Up Window (`sivt.rs`, `billing.rs`):**
  * Expand `due_shop_days` (`billing.rs`) and `run_nightly_pass_at` (`sivt.rs`) over `generate_series(1, 7)` completed local days (`ORDER BY billing_day ASC`), skipping days already present in `usage_snapshots` / `sivt_runs`.
* **Align `BillingDayState::transition` & Late-Credit Closure Audit (`crates/core/src/state_machines.rs`, `crates/workers/src/billing.rs`):**
  * In `crates/core/src/state_machines.rs`: allow `(Self::Frozen, BillingDayEvent::IssueLateCredit) => Self::Credited` alongside `(Self::Invoiced, BillingDayEvent::IssueLateCredit) => Self::Credited` (matching `accepts_late_credit()` on line 650!) and update `billing_day_tests::every_other_pair_is_rejected` to reflect the 5 valid transitions.
  * In `issue_late_ivt_credits_at` (`crates/workers/src/billing.rs`): after `append_ledger_credit` writes a new credit, record the audit row via `record_billing_day_closure(..., BillingDayState::Frozen.as_str(), BillingDayState::Credited.as_str(), BillingDayEvent::IssueLateCredit.as_str())`.

### D. Campaign-Wide Pacing, All-Shops Slot Health, Restart-Safe Weekly Report, Scheduled Reports & 25-Conn Pool (`pacing.rs`, `slot_health.rs`, `weekly_report.rs`, `scheduled_reports.rs`, `config.rs`, `main.rs`)

* **`pacing.rs`:** Sum campaign delivery across **all** placements of `target.campaign_id` (`WHERE tenant_id = ? AND shop_id = ? AND campaign_id = ? AND ivt = 0`) when comparing against `campaign.overall_goal`. Prune entries older than `60s` in `PublishDebounce::ready` when `self.last.len() > 4_096`.
* **`slot_health.rs`:** Load all shops via `sc_sivt_shops()` (not only sponsor-bearing shops from `sc_billing_close_targets()`), filter `events` on `event_time` (never `client_time`), and update the doc comment/display text so it accurately reflects total SDK errors (not solely `anchor_missing` until error reason is a dimension).
* **`weekly_report.rs`:**
  * Consume the immediate startup tick (`ticker.tick().await;`) in `run_weekly_report_loop` and check/write an idempotent `audit_log` marker (`action = 'weekly_report.sent'`, `detail->>'period_end' = ...`) per `(tenant_id, shop_id)` so worker restarts never re-email merchants.
  * Query `events FINAL` on `event_time`, read real `confirmed_clicks` from `confirmed_clicks FINAL`, and read `attributed_orders` + `attributed_revenue_minor` from `attributed_orders FINAL` (`model = 'click_7d' AND reversed = 0`).
* **`scheduled_reports.rs`:** Roll `query.from..query.to` relative to `now` by cadence (`daily` = 1d, `weekly` = 7d, `monthly` = 30d), remove `export_dir.display()` from merchant email text, and return `Err` if `mailer.send` fails so `next_run_at` never advances past an undelivered email.
* **`config.rs` & `main.rs`:** Add `pub db_max_connections: u32` (`WORKER_DB_MAX_CONNECTIONS`, default `25`, clamped `4..=100`) to `WorkerConfig` and pass it into `PgPoolOptions::new().max_connections(...)` in `crates/workers/src/main.rs`.

## 3. Critical Traps — Do NOT Do These

* **NEVER map `traffic_class` to `agg_hourly` while `traffic_class` is absent from `agg_hourly`'s `ORDER BY` key** — `AggregatingMergeTree` will silently collapse all `ivt = 1` classes together on merge!
* **Always table-qualify `agg_hourly.requests` and `agg_hourly.sdk_errors` in `metrics.yaml`** (prevents ClickHouse Code 184).
* **Use `clickhouse::Client::with_setting` (never deprecated `with_option`).**
* **Update `assert_eq!(MIGRATIONS.len(), 4)` to `5` in `crates/analytics/src/migrations.rs`.**
* **Keep `crates/workers/tests/{billing_close,sivt,end_to_end}.rs` green** (preserve backwards-compatible helper signatures).
* **No `sqlx::query!` macros and no `.unwrap()` / `.expect()` outside `#[cfg(test)]`.**

## 4. Ordered Implementation Steps with Checkpoints

1. Add `0005_agg_hourly_merge_safe.sql`, update `migrations.rs`, `metrics.yaml`, `registry.rs`, `reports.rs`, and `replay_ips.rs`.
   Checkpoint: `cargo test -p sc-analytics -p sc-autopilot`
2. Update `crates/core/src/state_machines.rs`, `crates/analytics/src/traffic_quality.rs`, `crates/workers/src/{sivt,billing}.rs`.
   Checkpoint: `cargo test -p sc-core -p sc-workers`
3. Update `crates/workers/src/{pacing,slot_health,weekly_report,scheduled_reports,config,main}.rs` and `.env.example`.
4. Run all four verification gates:
   ```sh
   cargo fmt --all --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   cargo deny --all-features check
   ```

## 5. Mandatory Test Matrix

| Test Case | Input / Setup | Expected Output / Status |
| :--- | :--- | :--- |
| Migration `0005` statements | `split_statements(MIGRATIONS[4].sql)` | Contains `DROP VIEW`, `MODIFY COLUMN requests SimpleAggregateFunction(sum, UInt64)`, and `CREATE MATERIALIZED VIEW` with `traffic_class != 'valid'` |
| `ByPlacement` vs `DataQuality` backing table | `compile_report` on `ByPlacement` and `DataQuality` | `ByPlacement` -> `AggHourly`; `DataQuality` -> `Events` (preserving exact `traffic_class` breakdown) |
| `roas` not hardcoded 100% | Inspect compiled SQL for `roas` | Does NOT divide `revenue_minor` by `revenue_minor` |
| `sc-replay-ips` tenant arg | Run without `--tenant-id` | Fails immediately with non-zero error |
| Prague SIVT local bounds | `Europe/Prague` on `2026-07-10` | `[2026-07-09 22:00:00Z, 2026-07-10 22:00:00Z)` |
| 7-day billing catch-up | Unclosed days 3d ago and 1d ago | Both scored and closed in ascending chronological order |
| Late credit state machine | `BillingDayState::Frozen.transition(BillingDayEvent::IssueLateCredit)` | `Ok(BillingDayState::Credited)` |
| Weekly report restart safety | Two `weekly_report_tick` calls for same period | Second call sends `0` duplicate emails |
| Scheduled report mail failure | `Mailer::send` returns `Err` | `next_run_at` is NOT advanced; email body contains no `export_dir` path |

## 6. Orchestrator Review Checklist

- [ ] `0005_agg_hourly_merge_safe.sql` modifies `requests` and `sdk_errors` to `SimpleAggregateFunction(sum, UInt64)` and computes `toUInt8(traffic_class != 'valid') AS ivt`.
- [ ] `traffic_class` in `metrics.yaml` remains `agg_hourly_col: null` (no silent `AggregatingMergeTree` collapse).
- [ ] `git grep -n "client_time" crates/workers/src/weekly_report.rs crates/workers/src/slot_health.rs` returns **0 matches**.
- [ ] `git grep -n "export_dir.display()" crates/workers/src/scheduled_reports.rs` returns **0 matches**.
- [ ] All four verification commands (`fmt`, `clippy`, `test`, `deny`) pass with exit code `0`.
