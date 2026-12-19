# Brief 03a — Dashboard + Analytics v1 (Part 1/4): Domain Guardrails, State Machines, Auth Migration & RLS Repos

*Paste everything below the line into your implementing AI on a fresh branch off `main`.*

---

You are implementing **PR 1 of 4** for Step 3 (`Dashboard + Analytics v1`): adding Campaign & Creative state machines, Equativ ad-serving guardrails, Postgres auth/export tables, and tenant-scoped CRUD repositories in `crates/core` and `crates/db`.

Do **not** touch `crates/api`, `crates/analytics`, or `crates/workers` in this PR (those are `03b`, `03c`, and `03d`).

## Read first

1. `AGENTS.md` (especially §4 Tenancy/Money/Safety and §5 Rust standards).
2. `crates/core/src/state_machines.rs` (existing style & `proptest` pattern to copy).
3. `crates/db/migrations/0001_init.sql` and `crates/db/src/lib.rs` (existing tables, RLS policy pattern, and `begin_tenant_tx`).
4. `docs/AD-SERVING.md` §1 (Equativ guardrails) and `docs/RUNTIME-PROTOCOL.md` §5.1 & §5.2.

## CRITICAL TRAPS — DO NOT DO THESE

- **NEVER use `sqlx::query!` or `sqlx::query_as!` compile-time macros.** The `rust` CI job runs `cargo clippy` without a live Postgres database! Always use runtime `sqlx::query(...)`, `sqlx::query_scalar::<_, T>(...)`, and `sqlx::query_as::<_, MyRow>(...)` (with `#[derive(sqlx::FromRow)]`).
- **NEVER omit `TenantId` or `begin_tenant_tx`.** Every tenant-scoped function in `crates/db/src/repos/` MUST accept `tenant_id: TenantId` as its second parameter (after `pool: &PgPool`), execute inside `sc_db::begin_tenant_tx(pool, tenant_id).await?`, AND include `WHERE tenant_id = $1` in SQL (two-layer defense!).
- **NEVER use `.unwrap()`, `.expect()`, `panic!()`, or `todo!()` outside `#[cfg(test)]`.**
- **NEVER use `f32`/`f64` for money.** Budgets, prices, and ledger entries are `i64` (`*_minor`) + 3-letter ISO currency code.
- **NEVER add crates that fail `cargo deny --all-features check`** (check `deny.toml` allowed licenses).

---

## Exact Deliverables (implement in this exact order)

### Step 1: Campaign & Creative state machines (`crates/core/src/state_machines.rs`)

Add two new state machines matching `docs/RUNTIME-PROTOCOL.md` §5.1 and §5.2 (same style as `PublishState`):

1. **`CampaignState`** (`Draft`, `InReview`, `Scheduled`, `Live`, `Paused`, `Exhausted`, `Completed`, `Cancelled`, `Archived`) + **`CampaignEvent`** (`Submit`, `ChecksFailed`, `ChecksPassedFuture`, `ChecksPassedNow`, `StartTimeReached`, `Pause`, `Resume`, `BudgetExhausted`, `BudgetIncreased`, `EndTimeReached`, `Cancel`, `ArchiveAfter180Days`):
   - `Draft` + `Submit` → `InReview`
   - `Draft` + `Cancel` → `Cancelled`
   - `InReview` + `ChecksFailed` → `Draft`
   - `InReview` + `ChecksPassedFuture` → `Scheduled`
   - `InReview` + `ChecksPassedNow` → `Live`
   - `Scheduled` + `StartTimeReached` → `Live`
   - `Scheduled` + `Cancel` → `Cancelled`
   - `Live` + `Pause` → `Paused`
   - `Live` + `BudgetExhausted` → `Exhausted`
   - `Live` + `EndTimeReached` → `Completed`
   - `Paused` + `Resume` → `Live`
   - `Paused` + `EndTimeReached` → `Completed`
   - `Exhausted` + `BudgetIncreased` → `Live`
   - `Completed` / `Cancelled` + `ArchiveAfter180Days` → `Archived` (terminal)
   - Helper `pub fn is_publishable(self) -> bool { self == Self::Live }`.

2. **`CreativeState`** (`Uploaded`, `Processing`, `NeedsAttention`, `Ready`, `Approved`, `InUse`, `Retired`) + **`CreativeEvent`** (`StartProcessing`, `CheckFailed`, `OwnerFixed`, `ChecksPassed`, `Approve`, `AttachToLive`, `Detach`, `Retire`):
   - `Uploaded` + `StartProcessing` → `Processing`
   - `Processing` + `CheckFailed` → `NeedsAttention`
   - `Processing` + `ChecksPassed` → `Ready`
   - `NeedsAttention` + `OwnerFixed` → `Processing`
   - `Ready` + `Approve` → `Approved`
   - `Approved` + `AttachToLive` → `InUse`
   - `InUse` + `Detach` → `Approved`
   - `Approved` / `InUse` + `Retire` → `Retired` (terminal)
   - Helper `pub fn is_publishable(self) -> bool { matches!(self, Self::Approved | Self::InUse) }`.

Add `proptest!` tests proving terminal states (`Archived`, `Retired`) never escape.

### Step 2: Equativ & Ad-Safety Validation (`crates/core/src/ad_rules.rs`, exported from `crates/core/src/lib.rs`)

Define `AdRuleError` (`#[derive(Debug, Error, PartialEq, Eq)]`) and pure validation functions:
- `validate_safe_href(href: &str) -> Result<(), AdRuleError>`: accepts ONLY `href.starts_with("https://")` or `(href.starts_with('/') && !href.starts_with("//"))`. Rejects `http://`, `javascript:`, `data:`, empty strings.
- `validate_goal_pacing(overall_goal: Option<u64>, daily_goal: Option<u64>, paced: bool) -> Result<Vec<AdRuleWarning>, AdRuleError>`:
  - If `overall_goal.is_none() && daily_goal.is_some() && paced` → return `Err(AdRuleError::DailyGoalCannotUsePacing)` (`docs/AD-SERVING.md` §1).
  - If `overall_goal.is_some() && daily_goal.is_some()` → return `Ok(vec![AdRuleWarning::CombinedOverallAndDailyGoals])`.
  - Otherwise `Ok(vec![])`.
- `validate_sponsor_transparency(is_sponsor: bool, advertiser_name: &str, payer_name: &str) -> Result<(), AdRuleError>`:
  - If `is_sponsor && (advertiser_name.trim().is_empty() || payer_name.trim().is_empty())` → `Err(AdRuleError::MissingSponsorTransparency)`.
- `validate_placement_fallback(has_live_house_fallback: bool) -> Result<(), AdRuleError>`:
  - If `!has_live_house_fallback` → `Err(AdRuleError::MissingHouseFallback)`.

### Step 3: Postgres migration `crates/db/migrations/0002_auth_and_exports.sql`

Create a backward-compatible SQLx migration adding:
- `sessions (id UUID PRIMARY KEY, tenant_id BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE, user_id BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE, token_hash BYTEA NOT NULL UNIQUE, expires_at TIMESTAMPTZ NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT NOW())`
- `magic_links (id UUID PRIMARY KEY, email TEXT NOT NULL, token_hash BYTEA NOT NULL UNIQUE, expires_at TIMESTAMPTZ NOT NULL, used_at TIMESTAMPTZ, created_at TIMESTAMPTZ NOT NULL DEFAULT NOW())`
- `api_keys (id UUID PRIMARY KEY, tenant_id BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE, name TEXT NOT NULL, key_prefix TEXT NOT NULL, key_hash BYTEA NOT NULL UNIQUE, scopes TEXT[] NOT NULL, revoked_at TIMESTAMPTZ, created_at TIMESTAMPTZ NOT NULL DEFAULT NOW())`
- `saved_reports (id BIGSERIAL PRIMARY KEY, tenant_id BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE, name TEXT NOT NULL, spec_json JSONB NOT NULL, created_by BIGINT REFERENCES users(id) ON DELETE SET NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT NOW())`
- `export_jobs (id UUID PRIMARY KEY, tenant_id BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE, requested_by BIGINT REFERENCES users(id) ON DELETE SET NULL, kind TEXT NOT NULL, format TEXT NOT NULL CHECK (format IN ('csv_rfc', 'csv_cz_sk', 'xlsx', 'parquet')), params_json JSONB NOT NULL, status TEXT NOT NULL DEFAULT 'queued' CHECK (status IN ('queued', 'running', 'ready', 'failed')), file_path TEXT, row_count BIGINT, error_message TEXT, expires_at TIMESTAMPTZ, created_at TIMESTAMPTZ NOT NULL DEFAULT NOW())`
- Enable & force RLS (`ENABLE ROW LEVEL SECURITY`, `FORCE ROW LEVEL SECURITY`, `CREATE POLICY ...`) on `sessions`, `api_keys`, `saved_reports`, and `export_jobs` keyed on `current_setting('app.tenant_id', true)` — identical to `0001_init.sql`!

### Step 4: Tenant-scoped CRUD repositories (`crates/db/src/repos/`)

Expose `pub mod repos;` from `crates/db/src/lib.rs` with small, clean modules:
- `repos/shops.rs`: `create_shop`, `get_shop`, `list_shops`, `set_kill_switch`, `add_shop_domain`
- `repos/placements.rs`: `create_placement`, `list_placements`, `get_placement`
- `repos/campaigns.rs`: `create_campaign`, `list_campaigns`, `get_campaign`, `transition_campaign_state` (uses optimistic lock `WHERE id = $1 AND tenant_id = $2 AND state_version = $3` and writes a `state_transitions` row in the SAME transaction!)
- `repos/line_items.rs`: `create_line_item`, `list_line_items_for_shop`, `update_pacing_probability`
- `repos/creatives.rs`: `create_creative`, `list_creatives_for_line_item`, `transition_creative_state`
- `repos/publishes.rs`: `request_publish` (allocates `COALESCE(MAX(version), 0) + 1` per shop, inserts into `publishes`, writes `state_transitions` + `outbox` row with topic `"publishes.v1.requested"` atomically in one transaction), `list_publishes`, `transition_publish_state`
- `repos/audit.rs`: `record_audit_event(tx, tenant_id, shop_id, actor, action, detail)` and `list_audit_events(pool, tenant_id, limit)`
- `repos/auth.rs`: `create_magic_link`, `consume_magic_link`, `create_session`, `lookup_session` (validates `expires_at > NOW()`).

**Important helper:** Add a transaction-scoped helper `write_state_transition(tx, tenant_id, record)` and `enqueue_outbox(tx, tenant_id, entry)` so state changes + audit + outbox are always atomic.

---

## Mandatory Test Matrix

1. `crates/core`:
   - `CampaignState` & `CreativeState` `proptest!` terminal invariants + happy paths.
   - `validate_safe_href`: accepts `https://a.cz`, `/cat/1`; rejects `http://a.cz`, `javascript:alert(1)`, `//evil.com`, `""`.
   - `validate_goal_pacing`: rejects `(None, Some(1000), true)`; warns on `(Some(5000), Some(1000), true)`; allows `(None, Some(1000), false)`.
   - `validate_sponsor_transparency`: rejects sponsor with empty `payer_name`; allows house campaign with empty names.
2. `crates/db` (live Postgres `#[ignore]` integration tests, run by CI `integration` job):
   - Create two tenants A and B; insert shop + placement + campaign + publish + audit event under Tenant A; prove Tenant B's `list_shops`, `list_campaigns`, `list_publishes`, and `list_audit_events` all return `0` rows even via `sc_rls_tester` non-superuser role.
   - Prove `transition_campaign_state` rejects a stale `state_version` (optimistic lock conflict) and writes an entry in `state_transitions` on success.
   - Prove `request_publish` increments `version` monotonically (`1`, `2`, `3`) and inserts matching `outbox` rows.

## Verification commands (ALL must pass)

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo deny --all-features check
```

Open one PR titled `Dashboard v1 (part 1/4): state machines, Equativ guardrails, auth migration, and RLS repos`.

---

### Orchestrator Review Checklist

- [ ] `rg "query!|query_as!|query_scalar!" crates/` returns **zero** matches.
- [ ] `rg "\.unwrap\(|\.expect\(|todo!\(|panic!\(" crates/core/src crates/db/src` only matches inside `#[cfg(test)]`.
- [ ] Every table in `0002_auth_and_exports.sql` with `tenant_id` has both `ENABLE` and `FORCE ROW LEVEL SECURITY`.
- [ ] Every repo function takes `tenant_id: TenantId` and uses `begin_tenant_tx`.
- [ ] CI `rust` and `integration` jobs both pass (including the new RLS tests).
