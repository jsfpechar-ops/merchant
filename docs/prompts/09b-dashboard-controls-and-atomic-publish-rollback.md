# Brief `09b` — Dashboard Row Action Controls, Dead-JS Cleanup & Atomic Publish/Rollback

*Paste everything below the line into your implementing AI on a clean branch off `main` (after `09a` is merged).*

---

## 1. Explicit Scope Boundary

* **Allowed files to edit or remove:**
  * `crates/api/static/htmx.min.js` *(delete unused 55-line stub; zero templates use `hx-*`)*
  * `crates/api/src/lib.rs` *(remove `/static/htmx.min.js` route if mounted)*
  * `crates/api/templates/base.html` *(remove `<script src="/static/htmx.min.js">`)*
  * `crates/db/src/repos/publishes.rs`
  * `crates/api/src/actions.rs`
  * `crates/api/src/templates.rs`
  * `crates/api/templates/campaigns.html`
  * `crates/api/templates/publishes.html`
  * `crates/api/templates/placements.html`
  * `crates/api/src/routes/dashboard.rs`
  * `crates/api/src/routes/publishes.rs`
* **Explicitly out of scope:** External JS CDNs; `crates/workers` (covered in `09e`); `sdk/`.

## 2. Verbatim Contracts (Verified Against `main`)

### A. Race-Free Publish Version Lock, `save_compiled_setup` & Single-Tx `rollback_and_republish` (`crates/db/src/repos/publishes.rs`)

* In `request_publish_in_tx`: lock the owning shop row before computing the next version so two concurrent publish requests cannot race under `READ COMMITTED`:
  ```rust
  let shop_exists: Option<i64> = sqlx::query_scalar(
      "SELECT id FROM shops WHERE tenant_id = $1 AND id = $2 FOR UPDATE",
  )
  .bind(tenant_id.as_i64())
  .bind(shop_id)
  .fetch_optional(&mut **tx)
  .await
  .context("lock shop for publish version allocation")?;
  if shop_exists.is_none() {
      anyhow::bail!("shop {shop_id} not found for tenant {tenant_id}");
  }
  ```
* Add `pub async fn save_compiled_setup(pool: &PgPool, tenant_id: TenantId, publish_id: i64, setup_json: &Value) -> anyhow::Result<()>` executing `UPDATE publishes SET setup_json = $3 WHERE tenant_id = $1 AND id = $2` inside `begin_tenant_tx` (bailing if `rows_affected() == 0`).
* Add `pub async fn rollback_and_republish(pool: &PgPool, tenant_id: TenantId, publish_id: i64, actor: &str) -> anyhow::Result<(i64, i64, i64)>` returning `(shop_id, new_publish_id, new_version)` inside **one** `begin_tenant_tx`:
  1. Lock the target publish row `SELECT shop_id, version, state, state_version FROM publishes WHERE tenant_id = $1 AND id = $2 FOR UPDATE`.
  2. Parse state via `parse_publish_state(&state)?` and transition `from.transition(PublishEvent::Rollback)?`.
  3. `UPDATE publishes SET state = $3, state_version = state_version + 1, state_changed_at = NOW() WHERE id = $1 AND tenant_id = $2 AND state_version = $4` and write the `StateTransitionRecord`.
  4. Fetch the prior compiled `setup_json`:
     `SELECT setup_json FROM publishes WHERE tenant_id = $1 AND shop_id = $2 AND version < $3 AND state IN ('live', 'superseded') ORDER BY version DESC LIMIT 1`.
     If none exists, fall back to a minimal rollback request payload `json!({ "schema": 3, "reason": "rollback", "shop_id": shop_id })`.
  5. Call `request_publish_in_tx(&mut tx, tenant_id, shop_id, &restored_setup, actor).await?` and commit once.

### B. Kill-Switch Emergency Bypass & Action Mapping (`crates/api/src/actions.rs`, `routes/dashboard.rs`)

* In `crates/api/src/actions.rs`:
  * Keep `DashboardAction::ToggleKillSwitch` mapped to `"set_placement_enabled"` (registered action name in `ActionRegistry`), and inside `actions::gate` treat `ActionOutcome::AwaitingApproval` as `Ok(())` whenever `action == DashboardAction::ToggleKillSwitch` and `input.get("kill_switch").and_then(Value::as_bool) == Some(true)` so turning ON the emergency kill switch is **never** blocked by a `409 Conflict` approval hold.
  * In `crates/api/src/routes/dashboard.rs` (`apply_kill_switch`), call `crate::actions::gate(&state, ctx, DashboardAction::ToggleKillSwitch, Some(shop_id), json!({ "shop_id": shop_id, "kill_switch": next })).await?;`.

### C. Remove Unused `htmx.min.js` Stub (`base.html`, `lib.rs`, `static/htmx.min.js`)

* Delete `crates/api/static/htmx.min.js`, remove its `<script>` include from `crates/api/templates/base.html`, and remove its static route from `crates/api/src/lib.rs` (check `crates/api/tests/*` for any assertion referencing `/static/htmx.min.js` and update it if present).

### D. Typed Row Action Controls & Template Bug Fixes (`templates.rs`, `campaigns.html`, `publishes.html`, `placements.html`, `routes/dashboard.rs`, `routes/publishes.rs`)

* **`campaigns.html` & `CampaignsTemplate`:**
  * Replace raw `Vec<Vec<String>>` rows with a typed `CampaignTableRow` struct (`id`, `shop_id`, `name`, `kind`, `pricing_model`, `budget`, `state`, `can_write`, plus exact allowed `CampaignEvent` transitions for the current state, e.g.: `draft` -> `submit`, `live` -> `pause`, `paused` -> `resume`).
  * Render a `"Line items"` link (`/campaigns/{{ row.id }}/line-items`) and plain `<form method="post" action="/campaigns/{{ row.id }}/transition"><input type="hidden" name="event" value="..."><button type="submit">...</button></form>` buttons when `can_write` is `true` (matching `parse_campaign_event` in `dashboard.rs:510-524` and `TransitionForm { event: Option<String> }`).
* **`publishes.html` & `PublishesTemplate`:**
  * Replace raw `Vec<Vec<String>>` rows with a typed `PublishTableRow` struct (`id`, `version`, `state`, `state_version`, `can_rollback: bool` where `can_rollback = row.state == "live" && ctx.can_write()`).
  * Render a `<form method="post" action="/publishes/{{ row.id }}/rollback"><button type="submit">Rollback</button></form>` when `row.can_rollback` is `true`.
  * Wire `routes::publishes::rollback` to call `publishes::rollback_and_republish(&state.pool, ctx.tenant_id, publish_id, &ctx.audit_actor()).await`.
  * Guard the publish-now form in `publishes.html` with `{% if !selected_shop.is_empty() %}` so a tenant with zero shops never renders a broken `/shops//publish` action URL.
* **`placements.html`:**
  * Include all 10 `PLACEMENT_FORMATS` from `crates/api/src/routes/dashboard.rs:25-36` (`hero_carousel`, `strip`, `in_grid_sponsored`, `basket_sponsored`, `honeypot`, `skyscraper`, `pdp_sponsored`, `thank_you_offer`, `corner_card`, `native_tile`) in the format `<select>` instead of only 5.

## 3. Critical Traps — Do NOT Do These

* **Verify exact `CampaignEvent` string names in `dashboard.rs:510-524` (`parse_campaign_event`)** before writing hidden `<input name="event">` values in `campaigns.html`.
* **Never open a second pooled connection inside `rollback_and_republish`:** pass `&mut tx` directly to `request_publish_in_tx`.
* **No `sqlx::query!` macros and no `.unwrap()` / `.expect()` outside `#[cfg(test)]`.**

## 4. Ordered Implementation Steps with Checkpoints

1. Update `crates/db/src/repos/publishes.rs` (`FOR UPDATE` shop lock, `save_compiled_setup`, `rollback_and_republish`).
   Checkpoint: `cargo test -p sc-db`
2. Remove `crates/api/static/htmx.min.js` + `<script>` tag + route; update `actions.rs`, `templates.rs`, `campaigns.html`, `publishes.html`, `placements.html`, `routes/dashboard.rs`, and `routes/publishes.rs`.
   Checkpoint: `cargo test -p sc-api`
3. Run all four verification gates:
   ```sh
   cargo fmt --all --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   cargo deny --all-features check
   ```

## 5. Mandatory Test Matrix

| Test Case | Input / Setup | Expected Output / Status |
| :--- | :--- | :--- |
| Concurrent publish version lock | Two concurrent `request_publish` calls on the same shop | Monotonic versions `1` and `2`, zero unique-constraint errors |
| Single-tx atomic rollback | v1 (`live` with compiled `setup_json`), v2 (`live`) -> `POST /publishes/{v2}/rollback` | v2 -> `rolled_back`; v3 enqueued in the same tx carrying v1's `setup_json` |
| Emergency kill switch bypass | `apply_kill_switch(..., next = true)` under approval-gated policy | Succeeds (`303`), never blocked by `409 Conflict` |
| Campaign row controls | `GET /campaigns` with a `draft` campaign as `owner` vs `viewer` | `owner` HTML includes `/campaigns/{id}/line-items` and `/campaigns/{id}/transition`; `viewer` omits write forms |
| Zero-shop publishes page | Tenant with 0 shops calls `GET /publishes` | `200 OK`, HTML does NOT contain `/shops//publish` |
| All 10 placement formats | `GET /placements` | `<select>` contains all 10 `PLACEMENT_FORMATS` |

## 6. Orchestrator Review Checklist

- [ ] `FOR UPDATE` locks `shops` in `request_publish_in_tx` and `publishes` in `rollback_and_republish`.
- [ ] `crates/api/static/htmx.min.js` is removed and zero templates reference `htmx.min.js`.
- [ ] `campaigns.html` renders line-items links + transition forms; `publishes.html` renders rollback forms and guards empty `selected_shop`; `placements.html` lists all 10 formats.
- [ ] All four verification commands (`fmt`, `clippy`, `test`, `deny`) pass with exit code `0`.
