# Brief `08b` — Agentic Phases B & C: Autopilot Bandits, Anomaly/Fatigue Jobs, MCP Propose-Confirm Writes & Offline IPS Replay

*Paste everything below the line into your implementing AI on a clean branch off `main` after `08a` (`0015_`) is merged.*

---

## 1. Explicit Scope Boundary

* **Files to create or edit**
  * `Cargo.toml` (add `"crates/autopilot"` to workspace `members`)
  * `crates/db/migrations/0016_autopilot_experiments_and_priors.sql` (RLS-enforced `experiments` + `bandit_snapshots` tables)
  * `crates/autopilot/` (`Cargo.toml`, `README.md`, `src/lib.rs`, `src/bandit.rs`, `src/contextual.rs`, `src/anomaly.rs`, `src/fatigue.rs`, `src/experiments.rs`, `src/ips.rs`, `src/guardrails.rs`, `src/bin/replay_ips.rs`):
    * Deterministic seeded **Beta-Bernoulli Thompson sampling** for creative rotation (logging exact `propensity ∈ (0.0, 1.0]`).
    * Constrained **product ranking** & contextual bandit (`LinUCB` / contextual Thompson sampling: in-stock only, relevance floor, variant diversity).
    * Hourly anomaly detection, daily creative fatigue detection, weekly seasonal campaign proposals + digest.
    * Full `Autopilot` guardrails: daily medium-change cap (`max_daily_medium_changes`), 48-hour sponsor-guarantee freeze window, and automatic rollback when a holdout experiment regresses.
    * **Offline IPS Replay CLI** (`sc-replay-ips --days 30`) comparing candidate bandit policies on historical ClickHouse logged propensities before rollout.
  * `crates/mcp/` (add write tools strictly routed through `crates/actions::PolicyEngine`):
    * Low-risk drafts: `create_campaign_draft`, `update_campaign_draft`, `upload_creative`, `pause`, `undo_change`.
    * Two-step **propose → confirm**: `propose_publish` (returns diff + preview + single-use 5-minute `confirmation_token` bound to exact SHA-256 diff hash stored in `mcp_confirmation_tokens`) and `publish` (requires valid, unexpired, unconsumed `confirmation_token` matching the exact diff hash). `high`-risk actions (money/sponsors) always require out-of-band human approval and can **never** self-approve via MCP.
  * `crates/workers/src/main.rs` (wire Autopilot anomaly/fatigue/bandit loops onto shared `shutdown_rx`)
* **Explicitly out of scope**
  * Any external ML platform / Python runtime (all optimizers are deterministic plain Rust).
  * Allowing MCP or Autopilot to self-approve `high`-risk actions or bypass `crates/actions::PolicyEngine`.

## 2. Verbatim Contracts (Verified Against `main`)

### A. Postgres Migration `crates/db/migrations/0016_autopilot_experiments_and_priors.sql`

```sql
-- Step 8b: Autopilot holdout experiments and deterministic bandit posterior snapshots.
CREATE TABLE experiments (
    id                 BIGSERIAL PRIMARY KEY,
    tenant_id          BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id            BIGINT NOT NULL REFERENCES shops(id) ON DELETE CASCADE,
    name               TEXT NOT NULL,
    holdout_bp         INTEGER NOT NULL DEFAULT 1000 CHECK (holdout_bp BETWEEN 100 AND 5000),
    min_sample_size    BIGINT NOT NULL DEFAULT 1000 CHECK (min_sample_size >= 100),
    state              TEXT NOT NULL DEFAULT 'running'
                       CHECK (state IN ('running', 'kept', 'rolled_back', 'stopped')),
    action_execution_id BIGINT REFERENCES action_executions(id) ON DELETE SET NULL,
    started_at         TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    ended_at           TIMESTAMPTZ
);

CREATE TABLE bandit_snapshots (
    id           BIGSERIAL PRIMARY KEY,
    tenant_id    BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id      BIGINT NOT NULL REFERENCES shops(id) ON DELETE CASCADE,
    placement_id BIGINT NOT NULL REFERENCES placements(id) ON DELETE CASCADE,
    arm_id       BIGINT NOT NULL,
    alpha        BIGINT NOT NULL CHECK (alpha >= 1),
    beta         BIGINT NOT NULL CHECK (beta >= 1),
    propensity   REAL NOT NULL CHECK (propensity > 0.0 AND propensity <= 1.0),
    captured_at  TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

DO $$
DECLARE tbl TEXT;
BEGIN
    FOREACH tbl IN ARRAY ARRAY['experiments', 'bandit_snapshots'] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', tbl);
        EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', tbl);
        EXECUTE format(
            'CREATE POLICY %I ON %I USING (tenant_id = NULLIF(current_setting(''app.tenant_id'', true), '''')::BIGINT) WITH CHECK (tenant_id = NULLIF(current_setting(''app.tenant_id'', true), '''')::BIGINT)',
            tbl || '_tenant_isolation', tbl
        );
    END LOOP;
END $$;
```

### B. Deterministic Seeded Bandits & Offline IPS (`crates/autopilot`)

```rust
#[derive(Debug, Clone, PartialEq)]
pub struct ArmStats {
    pub arm_id: i64,
    pub successes: u64,
    pub trials: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ArmSelection {
    pub arm_id: i64,
    /// Strictly bounded in `(0.0, 1.0]` with an exploration floor (e.g. `>= 0.05`) so IPS stays unbiased.
    pub propensity: f32,
}

pub fn select_thompson_arm(arms: &[ArmStats], seed: u64, exploration_floor: f32) -> anyhow::Result<ArmSelection>;

/// Inverse Propensity Scoring estimator with clipping (`max_weight = 10.0`) to evaluate a
/// candidate policy on logged `(arm_id, reward, logged_propensity)` observations.
pub fn evaluate_ips(logged: &[LoggedDecision], candidate_prob: impl Fn(&LoggedDecision) -> f64) -> IpsReport;
```

### C. Full `Autopilot` Guardrails (`crates/autopilot/src/guardrails.rs`)

1. **Daily storefront-change cap:** Count `action_executions` for `(tenant_id, shop_id)` with `risk_class = 'medium'` and `created_at >= NOW() - INTERVAL '24 hours'`; if `>= shop_autonomy_configs.max_daily_medium_changes`, downgrade `Auto` → `Ask`.
2. **48-hour sponsor-guarantee freeze:** If any live guaranteed (`tier = 2`) sponsor campaign on `shop_id` has `ends_at <= NOW() + INTERVAL '48 hours'`, block automated medium changes on that placement (`Auto` → `Ask`).
3. **Holdout auto-rollback:** If a running experiment reaches `min_sample_size` and treatment underperforms control beyond the significance threshold, transition `AutopilotActionState::Verifying` → `RolledBack`, invoke the action's `undo()`, and mark `experiments.state = 'rolled_back'`.

### D. MCP Two-Step Propose → Confirm (`crates/mcp`)

1. `propose_publish(shop_id)` computes the exact diff JSON + SHA-256 digest `diff_sha256`, inserts a single-use row in `mcp_confirmation_tokens` (`expires_at = NOW() + INTERVAL '5 minutes'`, storing `sha256(token)`), and returns `{ diff, preview_url, confirmation_token, expires_at }`.
2. `publish(shop_id, confirmation_token)` atomically verifies `token_hash = sha256(confirmation_token) AND consumed_at IS NULL AND expires_at > NOW() AND diff_sha256 == current_diff_sha256`, marks `consumed_at = NOW()`, and executes via `crates/actions::PolicyEngine`. Any mismatch, expiry, or replay returns `403 Forbidden`.
3. `high`-risk actions (sponsor budgets, reserve prices, billing) return `AwaitingApproval` and can **never** be self-approved through an MCP token.

## 3. Critical Traps — Do NOT Do These

* **Do NOT use unseeded system randomness inside bandit unit tests** — pass explicit `seed: u64` so decisions are 100% reproducible.
* **Do NOT allow `propensity == 0.0` or `> 1.0`** — enforce an exploration floor (`>= 0.05`) so offline IPS never divides by zero.
* **Do NOT allow an MCP `confirmation_token` to be reused or applied after the diff changed.**
* **Do NOT let Autopilot run when the AI provider is down fail** — bandits, anomaly detection, fatigue detection, and IPS replay have zero LLM dependency.
* **Do NOT use `sqlx::query!` macros or `.unwrap()` outside tests.**

## 4. Ordered Implementation Steps With Checkpoints

1. **Migration `0016_` & Bandit / IPS Core (`crates/db`, `crates/autopilot`):** Add migration, `select_thompson_arm`, contextual bandit, constrained product ranker, and `evaluate_ips` + `sc-replay-ips` CLI.
   * *Checkpoint:* `cargo test -p sc-db -p sc-autopilot`
2. **Anomaly, Fatigue & Autopilot Guardrails (`crates/autopilot`, `crates/workers`):** Implement anomaly/fatigue detectors, daily cap, 48h sponsor-guarantee freeze, holdout auto-rollback, and wire loops into `sc-workers`.
   * *Checkpoint:* `cargo test -p sc-autopilot -p sc-workers`
3. **MCP Write Tools (`crates/mcp`):** Add low-risk draft tools and two-step `propose_publish` → `publish` confirmation token verification with replay/expiry/diff-tamper tests.
   * *Checkpoint:* `cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace && cargo deny --all-features check`

## 5. Mandatory Test Matrix

| Test Case | Input | Expected Output / Side Effect |
| :--- | :--- | :--- |
| **Deterministic Thompson sampling & propensity bounds** | Same `arms` + `seed = 42` called twice | Identical `ArmSelection` with `0.05 <= propensity <= 1.0` |
| **Offline IPS replay** | Synthetic logged decisions where Policy B picks higher-CTR arm | `evaluate_ips` ranks Policy B strictly above baseline; clipping prevents extreme variance |
| **Autopilot daily cap & 48h sponsor freeze** | Shop hits `max_daily_medium_changes` or has live guaranteed sponsor ending in 24h | Policy downgrades `medium` action from `Auto` to `Ask` |
| **Holdout regression auto-rollback** | Experiment reaches `min_sample_size` with treatment CTR significantly below control | Action transitions `Verifying → RolledBack`; `undo()` executed; `experiments.state = 'rolled_back'` |
| **MCP `confirmation_token` security** | Missing token, expired token, replayed token, or modified draft after `propose_publish` | All four rejected (`403`); valid matching token executes once and marks `consumed_at` |
| **MCP cannot self-approve `high`-risk action** | MCP client calls `adjust_sponsor_budget` | Moves to `AwaitingApproval`; never executes directly via MCP |

## 6. Orchestrator Review Checklist

- [ ] Every bandit selection logs valid `propensity` in `(0.0, 1.0]` and is deterministic given a seed.
- [ ] `0016_autopilot_experiments_and_priors.sql` enables `FORCE ROW LEVEL SECURITY` on `experiments` and `bandit_snapshots`.
- [ ] `mcp_confirmation_tokens` binds single-use `token_hash` to `diff_sha256` with short TTL, and `high`-risk actions cannot self-approve via MCP.
- [ ] `crates/autopilot` passes all tests with zero AI provider calls.
- [ ] All four Rust checks (`fmt`, `clippy`, `test`, `deny`) and live `integration` tests pass.
