# Brief `05d` — `BillingDayState`, Campaign Budget-Cap Enforcement, Late-IVT Credits & Invoices

*Paste everything below the line into your implementing AI on a clean branch off `main` after `05c` (`0012_`) is merged.*

---

## 1. Explicit Scope Boundary

* **Files to create or edit**
  * `crates/core/src/state_machines.rs` (add `BillingDayState` & `BillingDayEvent` from `docs/RUNTIME-PROTOCOL.md` §5.6 + `proptest` invariants)
  * `crates/db/migrations/0013_invoices_and_billing_day_state.sql` (RLS-enforced `invoices` + `invoice_lines` tables + `billing_day_closures` status log — **never** `UPDATE`/`DELETE` on `usage_snapshots` or `billing_ledger`!)
  * `crates/db/src/repos/billing.rs` and `crates/db/src/repos/invoices.rs` / `mod.rs` (cumulative campaign billed-spend query for budget capping, late-IVT credit issuance, immutable invoice creation & listing)
  * `crates/analytics/src/billing_query.rs` (exclude `event_id`s present in `sivt_labels FINAL` from verified billable counts + query late-discovered SIVT delta for already-frozen days)
  * `crates/workers/src/billing.rs` (gate close on `sivt_runs` completion, enforce **campaign `budget_minor` cap** so over-delivery is always free per `docs/AD-SERVING.md` §1, emit append-only `billing_ledger` `credit` rows for late SIVT findings without touching `usage_snapshots`)
  * `crates/api/src/routes/invoices.rs`, `crates/api/src/lib.rs`, and `crates/api/templates/invoice.html` (invoice list, printable HTML invoice view, CSV download, enforcing sponsor RBAC from `05b`)
* **Explicitly out of scope**
  * External Stripe / payment-gateway HTTP calls (invoices are generated internally in Postgres + printable HTML/CSV).
  * Mutating `usage_snapshots` or `billing_ledger` rows (`AGENTS.md` §4 hard invariant).
  * Floating-point math for money, budgets, or credits.

## 2. Verbatim Contracts (Verified Against `main`)

### A. `BillingDayState` (`crates/core/src/state_machines.rs`, `RUNTIME-PROTOCOL.md` §5.6)

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingDayState {
    Open,
    Closing,
    Frozen,
    Invoiced,
    Credited,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingDayEvent {
    BeginClose,
    FreezeSnapshot,
    CloseInvoicePeriod,
    IssueLateCredit,
}
```

* Legal transitions:
  * `Open` + `BeginClose` → `Closing`
  * `Closing` + `FreezeSnapshot` → `Frozen`
  * `Frozen` + `CloseInvoicePeriod` → `Invoiced`
  * `Invoiced` + `IssueLateCredit` → `Credited`
  * `Credited` is terminal (`is_terminal() == true`); `Frozen` never reverts to `Open` or `Closing`.

### B. Postgres Migration `crates/db/migrations/0013_invoices_and_billing_day_state.sql`

```sql
-- Step 5d: immutable sponsor invoices and append-only billing-day lifecycle tracking.
-- `usage_snapshots` and `billing_ledger` remain strictly immutable / append-only.
CREATE TABLE invoices (
    id              BIGSERIAL PRIMARY KEY,
    tenant_id       BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id         BIGINT NOT NULL REFERENCES shops(id) ON DELETE CASCADE,
    sponsor_id      BIGINT NOT NULL REFERENCES sponsors(id) ON DELETE RESTRICT,
    invoice_number  TEXT NOT NULL,
    period_start    DATE NOT NULL,
    period_end      DATE NOT NULL,
    subtotal_minor  BIGINT NOT NULL CHECK (subtotal_minor >= 0),
    credits_minor   BIGINT NOT NULL DEFAULT 0 CHECK (credits_minor >= 0),
    total_minor     BIGINT NOT NULL CHECK (total_minor >= 0),
    currency        CHAR(3) NOT NULL,
    issued_at       TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (shop_id, sponsor_id, period_start, period_end),
    UNIQUE (tenant_id, invoice_number),
    CHECK (period_end >= period_start)
);

CREATE TABLE invoice_lines (
    id              BIGSERIAL PRIMARY KEY,
    tenant_id       BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    invoice_id      BIGINT NOT NULL REFERENCES invoices(id) ON DELETE CASCADE,
    line_kind       TEXT NOT NULL CHECK (line_kind IN ('usage_charge', 'credit', 'adjustment')),
    reference_id    TEXT NOT NULL,
    description     TEXT NOT NULL,
    amount_minor    BIGINT NOT NULL,
    currency        CHAR(3) NOT NULL
);

DO $$
DECLARE tbl TEXT;
BEGIN
    FOREACH tbl IN ARRAY ARRAY['invoices', 'invoice_lines'] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', tbl);
        EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', tbl);
        EXECUTE format(
            'CREATE POLICY %I ON %I USING (tenant_id = NULLIF(current_setting(''app.tenant_id'', true), '''')::BIGINT) WITH CHECK (tenant_id = NULLIF(current_setting(''app.tenant_id'', true), '''')::BIGINT)',
            tbl || '_tenant_isolation', tbl
        );
    END LOOP;
END $$;
```

### C. Budget-Cap & SIVT Exclusion Rules (`crates/workers/src/billing.rs` & `crates/analytics/src/billing_query.rs`)

1. **SIVT Exclusion:** `query_verified_sponsor_usage` adds `AND event_id NOT IN (SELECT event_id FROM sivt_labels FINAL WHERE tenant_id = ? AND shop_id = ?)` on both renders/viewables and clicks, so SIVT events never bill.
2. **Nightly SIVT Gate:** `close_due_days_at` checks `is_sivt_complete_for_day(pool, tenant_id, shop_id, billing_day)` before freezing a shop-day (a configurable override or completed `sivt_runs` row guarantees nightly SIVT ran first).
3. **Campaign Budget Cap (Over-Delivery Is Free — `docs/AD-SERVING.md` §1):**
   * Extend `sc_billing_close_targets()` (or read `campaigns.budget_minor` inside the per-tenant transaction) so each campaign knows its `budget_minor: i64`.
   * For any campaign with `budget_minor > 0`, compute `remaining_minor = (budget_minor - prior_billed_minor).max(0)` and clamp `billable_spend_minor = raw_spend_minor.min(remaining_minor)` using pure integer arithmetic (`i64`).
   * **Hard guarantee:** Total billed `spend_minor` across all frozen days for a campaign never exceeds `campaigns.budget_minor`, even under 1–2% CDN pacing over-delivery.
4. **Late-IVT Credits (Never Mutate Frozen Snapshots):**
   * When SIVT flags events belonging to an **already-frozen** `(shop_id, sponsor_id, billing_day)`:
     * Compute the integer `credit_minor` delta for those newly-flagged events.
     * Call `sc_db::repos::billing::append_ledger_credit` with deterministic `reference_id = "late-ivt:{shop_id}-{sponsor_id}-{billing_day}-v{rule_version}"` (idempotent: check existing `reference_id` before inserting so re-runs never double-credit).
     * `usage_snapshots` remains untouched (`0` `UPDATE`/`DELETE` statements).

### D. Invoice Generation & HTTP Routes (`crates/api/src/routes/invoices.rs`)

| Method | Path | Auth | Behavior | Status |
| :--- | :--- | :--- | :--- | :--- |
| `POST` | `/invoices/generate` | `owner`/`admin` | Sums `billing_ledger` `charge` (`subtotal_minor`) and `credit` (`credits_minor`) for `(shop_id, sponsor_id, period_start..period_end)`, computes `total_minor = (subtotal_minor - credits_minor).max(0)`, inserts immutable `invoices` + `invoice_lines` inside `begin_tenant_tx` (`ON CONFLICT DO NOTHING`) | `303`, `403`, `422` |
| `GET` | `/invoices` | Session cookie | Lists invoices (filtered strictly by `AuthContext.sponsor_id` when `role == "sponsor"`) | `200` |
| `GET` | `/invoices/{id}` | Session cookie | Printable HTML invoice view (enforcing `tenant_id` + sponsor RBAC) | `200`, `404` |
| `GET` | `/invoices/{id}/export.csv` | Session cookie | Streams invoice line items as CSV (`sc_analytics::export`) | `200`, `404` |

## 3. Critical Traps — Do NOT Do These

* **Do NOT issue `UPDATE` or `DELETE` against `usage_snapshots`, `billing_ledger`, `invoices`, or `invoice_lines`.**
* **Do NOT use `f32` or `f64` anywhere in `crates/db/src/repos/billing.rs`, `crates/db/src/repos/invoices.rs`, or `crates/workers/src/billing.rs`.**
* **Do NOT double-credit a late SIVT finding on worker restart** — deduplicate by deterministic `reference_id` inside `begin_tenant_tx`.
* **Do NOT let Sponsor A read or export Sponsor B's invoice** (`/invoices/{id}` must check `sponsor_id` when `role == "sponsor"`).
* **Do NOT use `sqlx::query!` macros or `.unwrap()` outside tests.**

## 4. Ordered Implementation Steps With Checkpoints

1. **`BillingDayState` + Migration `0013_` + Invoice Repo (`crates/core`, `crates/db`):** Add state machine + `proptest`, migration `0013_`, `crates/db/src/repos/invoices.rs`, and live-PG + RLS tests.
   * *Checkpoint:* `cargo test -p sc-core -p sc-db`
2. **SIVT Exclusion, Budget Cap & Late-IVT Credit Worker (`crates/analytics`, `crates/workers`):** Update `query_verified_sponsor_usage` to exclude `sivt_labels`, enforce `budget_minor` capping in `crates/workers/src/billing.rs`, and add idempotent late-IVT credit job + live integration tests.
   * *Checkpoint:* `cargo test -p sc-analytics -p sc-workers`
3. **Invoice UI & CSV Export (`crates/api`):** Add `/invoices`, `/invoices/generate`, `/invoices/{id}`, `/invoices/{id}/export.csv`, and cross-sponsor isolation integration tests.
   * *Checkpoint:* `cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace && cargo deny --all-features check`

## 5. Mandatory Test Matrix

| Test Case | Input | Expected Output / Side Effect |
| :--- | :--- | :--- |
| **`BillingDayState` invariants** | `proptest` random event sequences | `Frozen` never returns to `Open`/`Closing`; `Credited` never escapes |
| **Budget cap prevents over-billing** | Campaign with `budget_minor = 1_000`, `cpc` rate `450`, 5 confirmed clicks (`raw = 2_250`) | `usage_snapshots.spend_minor == 1_000` (capped at `budget_minor`; over-delivery is free) |
| **Late SIVT emits credit without mutating snapshot** | Day frozen at `spend_minor = 900` (2 clicks); 1 click later flagged in `sivt_labels` | `usage_snapshots.spend_minor` stays `900`; 1 `credit` row of `450` appended to `billing_ledger`; re-run writes `0` duplicate credits |
| **Invoice nets charges and credits** | Period with `charge = 900` and `credit = 450` | `invoices.subtotal_minor = 900`, `credits_minor = 450`, `total_minor = 450`; re-generating same period is idempotent |
| **Cross-sponsor invoice isolation** | Sponsor A requests `GET /invoices/{sponsor_b_invoice_id}` and `/export.csv` | `404 Not Found` |

## 6. Orchestrator Review Checklist

- [ ] `git grep -niE "(UPDATE|DELETE)\s+(FROM\s+)?(usage_snapshots|billing_ledger|invoices|invoice_lines)" crates/` returns **0 matches**.
- [ ] `git grep -nE "f32|f64" crates/db/src/repos/billing.rs crates/db/src/repos/invoices.rs crates/workers/src/billing.rs` returns **0 matches**.
- [ ] `0013_invoices_and_billing_day_state.sql` enforces `FORCE ROW LEVEL SECURITY` on `invoices` and `invoice_lines`.
- [ ] End-to-end test proves budget-cap clamping, SIVT exclusion, and idempotent late-IVT credit without mutating `usage_snapshots`.
- [ ] All four checks (`fmt`, `clippy`, `test`, `deny`) and live `integration` tests pass.
