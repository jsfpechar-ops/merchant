# Brief `11a` — Grounded Advisor & Autopilot Control Center UI (`/advisor`, `/autopilot`)

*Paste everything below the line into your implementing AI on a clean branch off `main` (can run in parallel with `11b`, `11c`, `11d`, `11f`; run before `11e` so `base.html` and `crates/api/src/lib.rs` merge cleanly).*

---

## 1. Explicit Scope Boundary

* **Goal:** Expose the already-built `sc-advisor` and `sc-actions` / `sc-autopilot` backends (`08a`–`08b`) in the merchant dashboard so shop owners can actually ask the Grounded Advisor questions, configure per-shop autonomy settings & AI monthly budgets, and inspect, approve, or undo Autopilot actions without calling raw JSON APIs.
* **Allowed files to edit:**
  * `crates/actions/src/store.rs` *(add `upsert_autonomy_config(&self, tenant: TenantId, config: &AutonomyConfig) -> anyhow::Result<()>` to `ActionStore`, `PostgresActionStore`, and `MemoryActionStore`)*
  * `crates/api/src/routes/autopilot.rs` *(new route module: `GET /advisor`, `POST /advisor/ask`, `GET /autopilot`, `POST /autopilot/config`, `POST /autopilot/executions/{execution_id}/approve`, `POST /autopilot/executions/{execution_id}/undo`)*
  * `crates/api/src/routes/mod.rs` *(export `pub mod autopilot;`)*
  * `crates/api/src/lib.rs` *(mount the 6 routes above on `build_router`)*
  * `crates/api/src/templates.rs` *(add `AdvisorTemplate`, `AutopilotTemplate`, `ExecutionViewRow`)*
  * `crates/api/templates/base.html` *(add `Advisor` and `Autopilot` links in `<nav>`)*
  * `crates/api/templates/advisor.html` *(new Askama template: shop selector, question form, grounded answer card showing `grounded`, `degraded`, `blocked_numbers`, `disclosures`, and tool calls)*
  * `crates/api/templates/autopilot.html` *(new Askama template: shop selector, autonomy config form, monthly AI spend vs budget badge, recent `action_executions` table with Approve / Undo form buttons)*
  * `crates/api/tests/autopilot_ui.rs` *(new integration/router tests)*
* **Explicitly OUT of scope:** Do **not** add any Postgres migration (`0015_action_log_and_ai_budgets.sql` already defines `shop_autonomy_configs`, `action_executions`, and `ai_usage_ledger`). Do **not** touch `crates/advisor/` prompts or number-validator rules. Do **not** weaken CSP (`script-src` must remain free of `'unsafe-inline'`; both pages work with plain server-rendered HTML forms and zero JS!).

## 2. Verbatim Contracts & Signatures

### A. `ActionStore::upsert_autonomy_config` (`crates/actions/src/store.rs`)

Table `shop_autonomy_configs` (`crates/db/migrations/0015_action_log_and_ai_budgets.sql`):
- Columns: `(tenant_id, shop_id, autonomy_level, max_daily_medium_changes, monthly_ai_budget_minor, currency, updated_at)`
- `CHECK (autonomy_level IN ('advisor', 'copilot', 'autopilot'))`
- `CHECK (max_daily_medium_changes BETWEEN 0 AND 50)`
- `CHECK (monthly_ai_budget_minor >= 0)`
- `UNIQUE (shop_id)`

Add to `trait ActionStore`:
```rust
async fn upsert_autonomy_config(
    &self,
    tenant: TenantId,
    config: &AutonomyConfig,
) -> anyhow::Result<()>;
```

* In `PostgresActionStore`: open `sc_db::begin_tenant_tx(&self.pool, tenant).await?`, execute runtime `sqlx::query` (`INSERT INTO shop_autonomy_configs ... ON CONFLICT (shop_id) DO UPDATE SET autonomy_level = EXCLUDED.autonomy_level, max_daily_medium_changes = EXCLUDED.max_daily_medium_changes, monthly_ai_budget_minor = EXCLUDED.monthly_ai_budget_minor, currency = EXCLUDED.currency, updated_at = NOW() WHERE shop_autonomy_configs.tenant_id = $1`), and `tx.commit().await?`.
* In `MemoryActionStore`: store `config.clone()` under `(tenant.as_i64(), config.shop_id)`.

### B. HTTP Routes & RBAC (`crates/api/src/routes/autopilot.rs`)

| Method & Path | Role Gate | Behavior |
|---|---|---|
| `GET /advisor` | `require_merchant(&ctx)` | Renders `advisor.html` for selected `?shop_id=` (default first shop of tenant). Shows AI enabled vs degraded banner based on `state.ai.is_some()`. |
| `POST /advisor/ask` | `require_merchant(&ctx)` | Form fields: `shop_id: i64`, `question: String`. Validates `require_shop(&shops, shop_id)` and non-empty question (`400` if empty). Invokes the same `sc_advisor::Advisor` helper as `POST /api/v1/advisor/ask` (extract shared helper or call `routes::llms::run_advisor`), renders `advisor.html` with `answer`, `grounded`, `degraded`, `blocked_numbers`, `disclosures`, and `tool_calls`. |
| `GET /autopilot` | `require_merchant(&ctx)` | Renders `autopilot.html` for selected `?shop_id=`: current `AutonomyConfig`, `ai_spend_minor_this_month` formatted with `format_money`, and `state.actions.activity(ctx.tenant_id, shop_id, 50)`. |
| `POST /autopilot/config` | `require_merchant(&ctx)` + `require_write(&ctx)` | Form fields: `shop_id: i64`, `autonomy_level: String` (`advisor` \| `copilot` \| `autopilot`), `max_daily_medium_changes: u32` (`0..=50`), `monthly_ai_budget_minor: i64` (`>= 0`), `currency: String` (3-letter ISO-4217). Validates `require_shop`, persists via `state.actions.store().upsert_autonomy_config`, calls `record_audit`, redirects `303` to `/autopilot?shop_id={shop_id}`. |
| `POST /autopilot/executions/{execution_id}/approve` | `require_merchant(&ctx)` + `require_write(&ctx)` | Form field: `shop_id: i64`. Validates `require_shop`, calls `state.actions.approve(ctx.tenant_id, shop_id, execution_id)`. Maps `ActionError::NotAwaitingApproval` to `409 Conflict`. Records audit event and redirects `303` to `/autopilot?shop_id={shop_id}`. |
| `POST /autopilot/executions/{execution_id}/undo` | `require_merchant(&ctx)` + `require_write(&ctx)` | Form field: `shop_id: i64`. Validates `require_shop`, calls `state.actions.undo(ctx.tenant_id, &sc_actions::Actor::Human(ctx.user_id), shop_id, execution_id)`. Maps `UndoNotAvailable` / `NotUndoable` to `409 Conflict`. Records audit event and redirects `303` to `/autopilot?shop_id={shop_id}`. |

### C. Existing `ActionLayer` Signatures (`crates/actions/src/layer.rs`, verified on `main`)

```rust
pub async fn approve(&self, tenant: TenantId, shop_id: i64, execution_id: i64) -> Result<ActionOutcome, ActionError>
pub async fn undo(&self, tenant: TenantId, actor: &Actor, shop_id: i64, execution_id: i64) -> Result<ActionOutcome, ActionError>
pub async fn activity(&self, tenant: TenantId, shop_id: i64, limit: u32) -> anyhow::Result<Vec<ExecutionRecord>>
```

## 3. Critical Traps — Do NOT Do These

* **Do NOT allow `'off'` as `autonomy_level`:** Postgres `0015_` has `CHECK (autonomy_level IN ('advisor', 'copilot', 'autopilot'))`. Validate strictly against those three values (`400 Bad Request` on anything else).
* **Do NOT use `sqlx::query!` macros:** Use runtime `sqlx::query` / `sqlx::query_as` only (`AGENTS.md` §5).
* **Do NOT use `|safe` in Askama templates:** Advisor answers, tool outputs, diffs, and reasons contain untrusted shop/product text and MUST be HTML-escaped by Askama.
* **Do NOT add inline `<script>` tags:** Plain HTML `<form method="post">` satisfies existing strict CSP (`auth::security_headers`) and CSRF checks automatically without touching `CSP` hashes.
* **Do NOT use `.unwrap()` or `.expect()` outside `#[cfg(test)]`.**
* **Money is integer minor units (`i64`):** Never accept float currency amounts for `monthly_ai_budget_minor`; use `sc_core::money::parse_decimal_to_minor` (or integer minor input clearly labelled) and `format_money`.

## 4. Ordered Implementation Steps with Checkpoints

1. Add `upsert_autonomy_config` to `ActionStore`, `PostgresActionStore`, and `MemoryActionStore` in `crates/actions/src/store.rs`, with unit tests on `MemoryActionStore`.
   Checkpoint: `cargo test -p sc-actions`
2. Extract or reuse the Advisor execution helper in `crates/api/src/routes/llms.rs`, create `crates/api/src/routes/autopilot.rs`, wire `templates.rs`, `base.html`, `advisor.html`, `autopilot.html`, and mount routes in `crates/api/src/lib.rs`.
   Checkpoint: `cargo test -p sc-api`
3. Add route & RBAC tests in `crates/api/tests/autopilot_ui.rs` (including sponsor `403`, viewer `403` on writes, invalid `autonomy_level` `400`, cross-tenant shop `404`, approve/undo state handling, and zero-shop graceful rendering).
4. Run all four mandatory gates:
   ```sh
   cargo fmt --all --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   cargo deny --all-features check
   ```

## 5. Mandatory Test Matrix

| Test Case | Input / Setup | Expected Output / Status |
| :--- | :--- | :--- |
| `MemoryActionStore::upsert_autonomy_config` | Upsert `AutonomyLevel::Autopilot`, `max_daily_medium_changes: 10`, `monthly_ai_budget_minor: 5000` | `autonomy_config()` returns updated struct; other tenants stay unaffected |
| Sponsor RBAC block | Sponsor session hits `GET /advisor`, `GET /autopilot`, `POST /autopilot/config` | `403 Forbidden` |
| Viewer write block | Viewer session hits `GET /autopilot` vs `POST /autopilot/config` / `approve` / `undo` | `200 OK` on GET; `403 Forbidden` on all POST write routes |
| Invalid autonomy level | `POST /autopilot/config` with `autonomy_level=off` or `max_daily_medium_changes=99` | `400 Bad Request` |
| Degraded Advisor page | `GET /advisor` and `POST /advisor/ask` with `state.ai == None` | `200 OK`, renders degraded disclosure cleanly without panicking |
| Zero-shop tenant | `GET /advisor` and `GET /autopilot` for tenant with 0 shops | `200 OK`, renders helpful empty state pointing to `/shops` |
| Approve / Undo wrong state | `POST .../approve` on already-applied execution; `POST .../undo` on `proposed` execution | `409 Conflict` |

## 6. Orchestrator Review Checklist

- [ ] `git grep -n "|safe" crates/api/templates/advisor.html crates/api/templates/autopilot.html` returns `0` matches.
- [ ] `git grep -n "<script" crates/api/templates/advisor.html crates/api/templates/autopilot.html` returns `0` matches.
- [ ] `crates/actions/src/store.rs` enforces `begin_tenant_tx` + `tenant_id` filter in `upsert_autonomy_config`.
- [ ] `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, and `cargo deny --all-features check` all exit `0`.
