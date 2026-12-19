# Brief `04f` — Verified Shoptet Order Attribution (`order:create` / Cancel / Refund) & ClickHouse `attributed_orders`

*Paste everything below the line into your implementing AI on a clean branch off `main` after `04e` is merged.*

---

## 1. Explicit Scope Boundary

* **Files to create or edit**
  * `crates/core/src/state_machines.rs` (add `AttributionState` & `AttributionEvent` from `docs/RUNTIME-PROTOCOL.md` §5.5 + `proptest` invariants)
  * `crates/core/src/limits.rs` (add `CLICK_ATTRIBUTION_WINDOW` = 7 days, `VIEW_ATTRIBUTION_WINDOW` = 1 day)
  * `crates/db/migrations/0009_order_attribution_and_items.sql` (additive columns on `orders`: `items_json`, `state`, `state_version`, `state_changed_at`, `reversed_at` + `SECURITY DEFINER` `sc_pending_orders_for_attribution(p_limit INTEGER)` with `REVOKE ALL ... FROM PUBLIC`)
  * `crates/db/src/repos/orders.rs` and `crates/db/src/repos/mod.rs` (tenant-scoped verified order upsert, cancellation/reversal transition, and cross-tenant worker claim helper)
  * `crates/analytics/migrations/0003_attributed_orders_and_agg_ext.sql` and `crates/analytics/src/migrations.rs` (adds ClickHouse `attributed_orders` `ReplacingMergeTree` table + extends `agg_hourly` with `requests`, `sdk_errors`, `traffic_class` per ADR-0001)
  * `crates/analytics/src/attribution.rs` and `crates/analytics/src/lib.rs` (ClickHouse query joining verified orders to confirmed clicks within 7d and consented viewables within 1d, writing deduplicated `attributed_orders` rows + reversal rows)
  * `crates/shoptet/src/orders.rs`, `crates/shoptet/src/webhooks.rs`, and `crates/shoptet/src/lib.rs` (`OrderSource` implementation for `order:create`, `order:cancel`, `order:refund`)
  * `crates/api/src/routes/webhooks.rs` (dispatch verified `order:create` / `order:cancel` / `order:refund` webhooks into `sc_db::repos::orders`)
  * `crates/workers/src/attribution.rs`, `crates/workers/src/config.rs`, `crates/workers/src/lib.rs`, and `crates/workers/src/main.rs` (spawn attribution worker loop sharing `shutdown_rx`)
* **Explicitly out of scope**
  * Billing snapshots (`usage_snapshots`) or CPA invoicing (deferred to `05d`).
  * Playwright E2E matrix (`04g`).
  * Any Shoptet-specific types inside `crates/core`.

## 2. Verbatim Contracts (Verified Against `main`)

### A. `AttributionState` (`crates/core/src/state_machines.rs`, `RUNTIME-PROTOCOL.md` §5.5)

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttributionState {
    Open,
    Attributed,
    Expired,
    Reversed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttributionEvent {
    AttributeDirect,
    AttributeHalo,
    ExpireWindow,
    ReverseOrder,
}
```

* Legal transitions:
  * `Open` + `AttributeDirect` → `Attributed`
  * `Open` + `AttributeHalo` → `Attributed`
  * `Open` + `ExpireWindow` → `Expired`
  * `Attributed` + `ReverseOrder` → `Reversed`
  * `Expired` and `Reversed` are terminal (`is_terminal() == true`, never escape).

### B. Postgres Migration `crates/db/migrations/0009_order_attribution_and_items.sql`

```sql
-- Step 4f: verified order line items and attribution lifecycle on `orders`.
-- Additive-only migration (expand -> migrate -> contract).
ALTER TABLE orders
    ADD COLUMN IF NOT EXISTS items_json       JSONB NOT NULL DEFAULT '[]'::jsonb,
    ADD COLUMN IF NOT EXISTS state            TEXT NOT NULL DEFAULT 'open'
        CHECK (state IN ('open', 'attributed', 'expired', 'reversed')),
    ADD COLUMN IF NOT EXISTS state_version    BIGINT NOT NULL DEFAULT 1,
    ADD COLUMN IF NOT EXISTS state_changed_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    ADD COLUMN IF NOT EXISTS reversed_at      TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS attribution_pending BOOLEAN NOT NULL DEFAULT TRUE;

CREATE INDEX IF NOT EXISTS orders_attribution_pending_idx
    ON orders (ordered_at)
    WHERE verified = TRUE AND attribution_pending = TRUE;

-- Cross-tenant helper for `sc-workers` under FORCE ROW LEVEL SECURITY.
CREATE OR REPLACE FUNCTION sc_pending_orders_for_attribution(p_limit INTEGER)
RETURNS TABLE (
    id            BIGINT,
    tenant_id     BIGINT,
    shop_id       BIGINT,
    external_id   TEXT,
    revenue_minor BIGINT,
    currency      CHAR(3),
    items_json    JSONB,
    ordered_at    TIMESTAMPTZ,
    state         TEXT,
    state_version BIGINT,
    reversed_at   TIMESTAMPTZ
)
LANGUAGE sql
STABLE
SECURITY DEFINER
SET search_path = public, pg_temp
AS $$
    SELECT o.id, o.tenant_id, o.shop_id, o.external_id, o.revenue_minor, o.currency,
           o.items_json, o.ordered_at, o.state, o.state_version, o.reversed_at
    FROM orders o
    WHERE o.verified = TRUE
      AND o.attribution_pending = TRUE
    ORDER BY o.ordered_at ASC
    LIMIT GREATEST(LEAST(COALESCE(p_limit, 1), 500), 1);
$$;

REVOKE ALL ON FUNCTION sc_pending_orders_for_attribution(INTEGER) FROM PUBLIC;
```

### C. ClickHouse Migration `crates/analytics/migrations/0003_attributed_orders_and_agg_ext.sql`

```sql
CREATE TABLE IF NOT EXISTS attributed_orders (
    tenant_id        UInt64,
    shop_id          UInt64,
    order_id         String,
    model            LowCardinality(String), -- 'click_7d' | 'view_1d'
    match_kind       LowCardinality(String), -- 'same_product' | 'halo'
    campaign_id      UInt64,
    line_item_id     UInt64,
    creative_id      UInt64,
    sponsor_id       UInt64,
    product_id       String,
    impression_id    UUID,
    ordered_at       DateTime64(3, 'UTC'),
    revenue_minor    Int64,
    currency         LowCardinality(String),
    reversed         UInt8 DEFAULT 0,
    version          UInt64
) ENGINE = ReplacingMergeTree(version)
PARTITION BY toYYYYMM(ordered_at)
ORDER BY (tenant_id, shop_id, order_id, model);

ALTER TABLE agg_hourly
    ADD COLUMN IF NOT EXISTS requests UInt64 DEFAULT 0,
    ADD COLUMN IF NOT EXISTS sdk_errors UInt64 DEFAULT 0,
    ADD COLUMN IF NOT EXISTS traffic_class LowCardinality(String) DEFAULT 'valid';
```

* Register version `3` (`"0003_attributed_orders_and_agg_ext"`) in `crates/analytics/src/migrations.rs` and update the migration unit test.

### D. Attribution Matching Rules (`crates/workers/src/attribution.rs`)

1. **Models & Windows:**
   * `click_7d`: joins verified order to clean (`traffic_class = 'valid' AND bitAnd(ivt_flags, 256) = 0`) landing-confirmed `click` events for `(tenant_id, shop_id)` occurring in `[ordered_at - CLICK_ATTRIBUTION_WINDOW, ordered_at]`, picking the most recent matching click (last-click).
   * `view_1d`: joins verified order to clean `viewable` events where `personal_data_allowed = 1` and `visitor_id` is present (`visitor_id != toUUID('00000000-0000-0000-0000-000000000000')`), occurring in `[ordered_at - VIEW_ATTRIBUTION_WINDOW, ordered_at]`.
2. **Same-product vs. Halo:**
   * If `click.product_id` (non-empty) appears in `order.items_json` (`[{"product_id": "..."}]`) → `match_kind = "same_product"`, otherwise `match_kind = "halo"`.
3. **At-Most-Once & Reversals:**
   * ClickHouse `ORDER BY (tenant_id, shop_id, order_id, model)` with `ReplacingMergeTree(version)` guarantees each order is attributed at most once per model.
   * When `order:cancel` or `order:refund` arrives via webhook: mark `orders.reversed_at = NOW()`, `attribution_pending = TRUE` in Postgres; the attribution worker writes a higher-`version` row to `attributed_orders` with `reversed = 1` and transitions `AttributionState::Attributed` → `AttributionState::Reversed` (with optimistic locking + `state_transitions`).
4. **Money:** Parse Shoptet order totals using `sc_core::money::parse_minor_units` (pure integer `i64` minor units, **zero floats**).

## 3. Critical Traps — Do NOT Do These

* **Do NOT attribute unverified (`verified = FALSE`) orders or IVT/unconfirmed clicks.**
* **Do NOT parse order amounts through `f64`** — always use `sc_core::money::parse_minor_units`.
* **Do NOT hold a Postgres transaction open while querying or inserting into ClickHouse.**
* **Do NOT query `orders` directly across tenants in `sc-workers`** — always use `sc_pending_orders_for_attribution(p_limit)`.
* **Do NOT hardcode `7 * 86400` or `86400`** — import `CLICK_ATTRIBUTION_WINDOW` and `VIEW_ATTRIBUTION_WINDOW` from `sc_core::limits`.
* **Do NOT use `sqlx::query!` macros, `clickhouse::Client::with_option`, or `.unwrap()` outside tests.**

## 4. Ordered Implementation Steps With Checkpoints

1. **Core State Machine & Limits (`crates/core`):** Add `AttributionState` / `AttributionEvent` + `proptest` invariants and `CLICK_ATTRIBUTION_WINDOW` / `VIEW_ATTRIBUTION_WINDOW`.
   * *Checkpoint:* `cargo test -p sc-core`
2. **Postgres `0009_` + ClickHouse `0003_` + Order Repo (`crates/db`, `crates/analytics`):** Add migrations, `crates/db/src/repos/orders.rs`, `crates/analytics/src/attribution.rs`, and live-PG coverage in `crates/db/tests/repos_full_coverage.rs`.
   * *Checkpoint:* `cargo test -p sc-db -p sc-analytics`
3. **Shoptet `OrderSource`, Webhooks & Attribution Worker (`crates/shoptet`, `crates/api`, `crates/workers`):** Implement `ShoptetOrderSource` (`order:create`, `order:cancel`, `order:refund`), webhook routing, and `crates/workers/src/attribution.rs` wired into `crates/workers/src/main.rs` + live integration test.
   * *Checkpoint:* `cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace && cargo deny --all-features check`

## 5. Mandatory Test Matrix

| Test Case | Input | Expected Output / Side Effect |
| :--- | :--- | :--- |
| **`AttributionState` terminal invariants** | `proptest` random event sequences | `Expired` and `Reversed` never transition to another state |
| **Same-product vs. halo attribution** | Order containing `[SKU-1]` after confirmed click on `SKU-1` (Order A) and after click on `SKU-9` (Order B) | Order A → `match_kind = "same_product"`; Order B → `match_kind = "halo"` |
| **At-most-once deduplication** | Same `order:create` webhook delivered twice (`UNIQUE (shop_id, external_id)`) + worker runs twice | Exactly 1 row in Postgres `orders` and 1 row per model in ClickHouse `attributed_orders FINAL` |
| **Window boundary exclusion** | Confirmed click 8 days before `ordered_at` | Not attributed (`click_7d` ignores clicks older than `CLICK_ATTRIBUTION_WINDOW`) |
| **Cancellation reversal** | `order:cancel` webhook after Order A was `Attributed` | `orders.state = 'reversed'`; `attributed_orders FINAL` has `reversed = 1` for Order A; `state_transitions` logs `attributed → reversed` |
| **IVT click never attributed** | `givt` or unconfirmed click 1 hour before order | Order is **not** attributed to the IVT click |

## 6. Orchestrator Review Checklist

- [ ] `git grep -n "sqlx::query!" crates/` returns **0 matches**.
- [ ] `git grep -nE "f32|f64" crates/shoptet/src/orders.rs crates/workers/src/attribution.rs crates/db/src/repos/orders.rs` returns **0 matches**.
- [ ] `0009_order_attribution_and_items.sql` revokes `PUBLIC` on `sc_pending_orders_for_attribution(INTEGER)` and is strictly additive.
- [ ] `0003_attributed_orders_and_agg_ext.sql` uses `ReplacingMergeTree(version)` ordered by `(tenant_id, shop_id, order_id, model)`.
- [ ] `AttributionState` has `proptest` coverage in `crates/core/src/state_machines.rs`.
- [ ] All four checks (`fmt`, `clippy`, `test`, `deny`) and live `integration` tests pass.
