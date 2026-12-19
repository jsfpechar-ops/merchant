# Brief `04b` — Debounced Outbox Coalescer, `n + 2` Backup Setup Compiler & Nightly `304` Drift Sweep

*Paste everything below the line into your implementing AI on a clean branch off `main` after `04a` is merged.*

---

## 1. Explicit Scope Boundary

* **Files to create or edit**
  * `crates/db/migrations/0007_worker_outbox_claim.sql` (controlled `SECURITY DEFINER` worker helpers with `REVOKE ALL ... FROM PUBLIC` so `NOBYPASSRLS` workers can poll due `outbox` rows and due nightly `catalog_feeds` safely before entering `begin_tenant_tx` — also closes the direct `SELECT FROM outbox` RLS gap in `crates/workers/src/outbox.rs`)
  * `crates/db/src/repos/outbox.rs` and `crates/db/src/repos/mod.rs`
  * `crates/shoptet/src/publisher.rs` and `crates/shoptet/src/lib.rs` (`Publisher` trait implementation for static R2/CDN JSON + Shoptet `/template-include`)
  * `crates/workers/Cargo.toml`, `crates/workers/src/outbox.rs`, `crates/workers/src/publisher.rs`, `crates/workers/src/catalog_drift.rs`, `crates/workers/src/lib.rs`, `crates/workers/src/main.rs` (extend existing `publisher.rs` and `outbox.rs` — do **not** create duplicate `compiler.rs` / `dispatcher.rs` modules)
* **Explicitly out of scope**
  * ClickHouse attribution/pacing jobs, billing day close (`usage_snapshots`), and Shopify/WebEmbed connectors (`04c`).

## 2. Verbatim Contracts (Verified Against `main`)

### A. Crash-Safe Postgres Coalescing & Debounce Rules (`crates/workers/src/outbox.rs`)

`WORKER_EVENTS_V1` in `crates/workers/src/outbox.rs` currently subscribes only to `"publishes.v1.requested"`, and `dispatch_outbox_once` currently queries `outbox` directly (which returns `0` rows under a `NOBYPASSRLS` Postgres role because `outbox` has `FORCE ROW LEVEL SECURITY`). Fix both cleanly in `0007_worker_outbox_claim.sql` + `crates/workers/src/outbox.rs`:

1. **Claim via `SECURITY DEFINER` (`sc_claim_outbox_rows`):** Replace direct `SELECT ... FROM outbox` with a `SECURITY DEFINER` helper (`REVOKE ALL ... FROM PUBLIC`) that uses `FOR UPDATE SKIP LOCKED` and evaluates debounce deadlines directly in Postgres (crash-safe across worker restarts — zero lost in-memory timers!).
2. **Per-`(tenant_id, shop_id)` Debounce & Preemption:**
   * Topic `"publishes.v1.requested"` (merchant UI edit / kill switch toggle from `sc_db::repos::publishes::request_publish`) → due once `created_at <= NOW() - PUBLISH_DEBOUNCE` (**2 seconds**). Dispatched to JetStream subject `"publishes.v1.requested"` as today; simultaneously marks any pending `"catalog.v1.dirty"` rows for the same `(tenant_id, shop_id)` as `published_at = NOW()` so a manual edit preempts and absorbs a waiting 30s stock timer.
   * Topic `"catalog.v1.dirty"` (stock/price webhook from `04a`) → due once `created_at <= NOW() - CATALOG_BURST_DEBOUNCE` (**30 seconds**). Instead of publishing `"catalog.v1.dirty"` to JetStream (which would fail on an existing stream whose subjects list only `"publishes.v1.requested"`), convert the coalesced batch for `(tenant_id, shop_id)` into a single `sc_db::repos::publishes::request_publish(...)` call (or run `compile_and_publish` directly) and mark all absorbed `"catalog.v1.dirty"` rows `published_at = NOW()`.

### B. Setup Compiler Extensions (`crates/workers/src/publisher.rs`)

Extend the existing pure `Bundle` compiler (`compile_setup` and `compile_and_publish`) in `crates/workers/src/publisher.rs` with these catalog-shield invariants on every build:

1. **Out-of-Stock Hard Exclusion:** Every `product_list` or `product_rule` creative joins against `products` where `tenant_id = $1 AND shop_id = $2 AND in_stock = TRUE`. Any product with `in_stock = FALSE` is excluded.
2. **`n + 2` Self-Healing Backups (Shared Contract With `02d`):** For each product candidate requesting `n` items, emit `"primary_count": n` and `"items": [...]` on the compiled candidate JSON containing up to `n + sc_core::limits::PLACEMENT_BACKUP_PRODUCTS` (`n + 2`) ranked in-stock products with fields `{ product_id, title, href, image, price_formatted, was_price_compliant, was_price_formatted, in_stock }` (formatting integer `price_minor` without floats!) so `sc.js` (`02d`) can swap instantly on the client without an API call.
3. **Sync `advertised_products` on Compile:** Inside `compile_and_publish`, after compiling the `SetupDocument` (and before pushing), call `sc_db::repos::products::sync_advertised_products` with every `(ext_id, line_item_id)` present in the compiled primary **and** `n + 2` backup slots. This guarantees `04a`'s O(1) webhook filter never misses a live or backup advertised SKU.
4. **Ad-Safety & Fallback Re-Verification:** Continue enforcing `sc_core::ad_rules::validate_safe_href`, `validate_sponsor_transparency`, and `validate_placement_fallback`. If a placement lost all paid items because every sponsored SKU sold out, fall back cleanly to its live House creative; if no live House fallback exists, transition `PublishState` via `PublishEvent::ValidationFailed` → `PublishState::Invalid` and leave the previous `Live` setup untouched.
5. **State Machine Transitions (`crates/db/src/repos/publishes.rs`):** Drive `Requested` → `StartCompile` (`Compiling`) → `Compiled` (`Pushing`) → `Publisher::publish(&shop, &setup)` / `CdnTarget` → `AllTargetsAcked` (`Live`), and transition any prior `Live` publish row for that `shop_id` via `PublishEvent::Supersede` → `Superseded`.

### C. Nightly Zero-Bucket Drift Scheduler (`crates/workers/src/catalog_drift.rs`)

* Every 60 seconds, query shops whose `catalog_feeds.last_synced_at IS NULL` or `< NOW() - INTERVAL '24 hours'` (via a `SECURITY DEFINER` helper in `0007_worker_outbox_claim.sql`, staggered by `(shop_id % 240)` minutes past 01:00 shop local time so 1,000 shops never spike memory simultaneously).
* Run `ShoptetCatalogSync::sync(&shop)`. Only if `report.upserted > 0 || report.removed > 0` **and** at least one changed `ext_id` exists in `advertised_products` does the worker call `publishes::request_publish`.

## 3. Critical Traps — Do NOT Do These

* **Do NOT bypass `PublishState::transition`** — never write raw `UPDATE publishes SET state = 'live'`; always go through `sc_db::repos::publishes::transition_publish_state` so `state_version` optimistic locking and `state_transitions` audit rows stay intact.
* **Do NOT mark `outbox.published_at` before the trigger is durably accepted/published** — if `sc-workers` crashes mid-compile, leaving `published_at IS NULL` (or leaving the JetStream message unacked) guarantees automatic recovery on restart.
* **Do NOT hold a Postgres transaction open across external HTTP calls** (`ShoptetCatalogSync::sync` or CDN/Shoptet `Publisher::publish`) — read DB state inside `begin_tenant_tx`, commit, perform network I/O with explicit `reqwest` timeouts, then open a fresh `begin_tenant_tx` to record state transitions.
* **Do NOT hardcode `2`, `30`, or `86400` in worker loops or tests** — import `PUBLISH_DEBOUNCE`, `CATALOG_BURST_DEBOUNCE`, and `NIGHTLY_FEED_SYNC_INTERVAL` from `sc_core::limits`.
* **Do NOT use `sqlx::query!` macros or `.unwrap()` outside tests**.

## 4. Ordered Implementation Steps With Checkpoints

1. **Outbox Claim Migration & Repo:** Add `crates/db/migrations/0007_worker_outbox_claim.sql` (`sc_claim_outbox_rows` + `sc_due_catalog_feeds`, both `SECURITY DEFINER` with `REVOKE ALL ... FROM PUBLIC`) and `crates/db/src/repos/outbox.rs`.
   * *Checkpoint:* `cargo test -p sc-db`
2. **Setup Compiler In-Stock + `n + 2` Extensions:** Extend `crates/workers/src/publisher.rs` enforcing `in_stock = TRUE`, `n + 2` backup packing, `SetupDocument::is_within_schedule`, and `sc_core::ad_rules::*`.
   * *Checkpoint:* `cargo test -p sc-workers`
3. **Shoptet Publisher, Coalescing Loop & Nightly Drift Loop:** Implement `ShoptetPublisher` in `crates/shoptet/src/publisher.rs` (writing `/s/{shop}.json` + `/v/{shop}.json` artifacts) and wire the 2s/30s coalescing logic into `crates/workers/src/outbox.rs` + nightly drift loop in `crates/workers/src/catalog_drift.rs` + `crates/workers/src/main.rs` sharing `shutdown_rx`.
   * *Checkpoint:* `cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace && cargo deny --all-features check`

## 5. Mandatory Test Matrix

| Test Case | Input | Expected Output / Side Effect |
| :--- | :--- | :--- |
| **Sold-out SKU excluded from compiled JSON** | Creative lists `[sku-A (in_stock=false), sku-B (in_stock=true), sku-C (in_stock=true)]` | Compiled `SetupDocument` contains only `[sku-B, sku-C]`; `sku-A` absent |
| **`n + 2` backup packing** | Placement requests `2` products; 5 active in-stock SKUs match | Placement JSON packs `4` items (`primary_count: 2`, plus 2 backups) |
| **Missing House fallback blocks bad publish** | Placement has 0 live House creatives | Publish transitions `Requested → Compiling → Invalid`; prior `Live` setup remains untouched |
| **30s burst coalescing** | `catalog.v1.dirty` outbox row created at `t = 0`; worker ticks at `t = 10s`, `t = 25s`, `t = 31s` | `0` publishes at `10s` and `25s`; **1** publish compiled & pushed at `31s`; prior `Live` row marked `Superseded` |
| **Manual edit preempts 30s stock timer** | `catalog.v1.dirty` queued at `t = 0`; `publishes.v1.requested` queued at `t = 4s` | Worker compiles & publishes at `t = 6s` (`PUBLISH_DEBOUNCE = 2s`) and marks both outbox rows `published_at` |

## 6. Orchestrator Review Checklist

- [ ] `git grep -n "sqlx::query!" crates/` returns **0 matches**.
- [ ] `git grep -nE "\.unwrap\(\)|\.expect\(|panic!\(|todo!\(" crates/workers/src crates/shoptet/src crates/db/src` returns **0 matches** outside `#[cfg(test)]`.
- [ ] Every state change on `publishes` invokes `sc_db::repos::publishes::transition_publish_state` (zero raw `UPDATE publishes SET state` queries outside `publishes.rs`).
- [ ] External `reqwest` calls in `crates/shoptet` set explicit connect/request timeouts and never execute while holding a `sqlx::Transaction`.
- [ ] All four verification checks (`fmt`, `clippy`, `test`, `deny`) pass.
