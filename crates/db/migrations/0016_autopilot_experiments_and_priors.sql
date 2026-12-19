-- Step 8b: Autopilot holdout experiments and deterministic bandit posterior snapshots.
-- Both tables are tenant-scoped with ENABLE + FORCE ROW LEVEL SECURITY (`app.tenant_id`).
-- `bandit_snapshots.propensity` is the probability the arm was chosen with, which is what makes
-- offline inverse-propensity evaluation valid (`docs/AGENTIC.md` §3).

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

CREATE INDEX experiments_shop_state_idx ON experiments (tenant_id, shop_id, state);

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

CREATE INDEX bandit_snapshots_shop_recent_idx
    ON bandit_snapshots (tenant_id, shop_id, captured_at DESC);

-- An MCP `confirmation_token` must bind to the exact request that produced the diff, so `publish`
-- can recompute the diff from the same input and refuse a tampered or stale draft (`08b` §D).
-- The token table itself keeps FORCE ROW LEVEL SECURITY from `0015_`.
ALTER TABLE mcp_confirmation_tokens
    ADD COLUMN IF NOT EXISTS request_input JSONB NOT NULL DEFAULT '{}'::jsonb,
    ADD COLUMN IF NOT EXISTS client_id TEXT NOT NULL DEFAULT '';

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

-- Autopilot jobs run without a tenant context, and `shop_autonomy_configs` keeps FORCE ROW LEVEL
-- SECURITY, so a background worker cannot read it directly. This SECURITY DEFINER function exposes
-- only the guardrail inputs the jobs need (`docs/AGENTIC.md` §2 "Autopilot's medium limits") and
-- nothing else: no settings, no secrets, no shop identity beyond its ids.
CREATE OR REPLACE FUNCTION sc_autopilot_targets()
RETURNS TABLE (
    tenant_id                    BIGINT,
    shop_id                      BIGINT,
    autonomy_level               TEXT,
    max_daily_medium_changes     INTEGER,
    medium_changes_last_24h      BIGINT,
    sponsor_guarantee_ends_in_hours BIGINT
)
SECURITY DEFINER
SET search_path = public, pg_temp
AS $$
    SELECT s.tenant_id,
           s.id,
           COALESCE(c.autonomy_level, 'copilot'),
           COALESCE(c.max_daily_medium_changes, 5),
           (SELECT COUNT(*)
              FROM action_executions a
             WHERE a.tenant_id = s.tenant_id
               AND a.shop_id = s.id
               AND a.risk_class = 'medium'
               AND a.state IN ('applied', 'verifying', 'kept')
               AND a.created_at >= NOW() - INTERVAL '24 hours'),
           (SELECT CEIL(EXTRACT(EPOCH FROM (MIN(ca.ends_at) - NOW())) / 3600.0)
              FROM campaigns ca
              JOIN line_items li ON li.campaign_id = ca.id AND li.tenant_id = ca.tenant_id
             WHERE ca.tenant_id = s.tenant_id
               AND ca.shop_id = s.id
               AND ca.kind = 'sponsor'
               AND li.tier = 2
               AND ca.state = 'live'
               AND ca.ends_at > NOW())
      FROM shops s
      LEFT JOIN shop_autonomy_configs c ON c.tenant_id = s.tenant_id AND c.shop_id = s.id
     WHERE s.kill_switch = FALSE
     ORDER BY s.tenant_id, s.id
$$ LANGUAGE sql STABLE;

REVOKE ALL ON FUNCTION sc_autopilot_targets() FROM PUBLIC;
