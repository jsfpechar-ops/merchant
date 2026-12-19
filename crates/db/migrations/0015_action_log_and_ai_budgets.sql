-- Step 8a: shop autonomy configs, append-only action change log, AI token budgets, and MCP tokens.
-- Every table is tenant-scoped and protected by ENABLE + FORCE ROW LEVEL SECURITY (`app.tenant_id`).
-- `action_executions` is append-only: undo writes a new row, it never updates a previous one.

CREATE TABLE shop_autonomy_configs (
    id                      BIGSERIAL PRIMARY KEY,
    tenant_id               BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id                 BIGINT NOT NULL UNIQUE REFERENCES shops(id) ON DELETE CASCADE,
    autonomy_level          TEXT NOT NULL DEFAULT 'copilot'
                            CHECK (autonomy_level IN ('advisor', 'copilot', 'autopilot')),
    max_daily_medium_changes INTEGER NOT NULL DEFAULT 5 CHECK (max_daily_medium_changes BETWEEN 0 AND 50),
    monthly_ai_budget_minor  BIGINT NOT NULL DEFAULT 0 CHECK (monthly_ai_budget_minor >= 0),
    currency                CHAR(3) NOT NULL DEFAULT 'EUR',
    updated_at              TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE action_executions (
    id              BIGSERIAL PRIMARY KEY,
    tenant_id       BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id         BIGINT NOT NULL REFERENCES shops(id) ON DELETE CASCADE,
    action_name     TEXT NOT NULL,
    risk_class      TEXT NOT NULL CHECK (risk_class IN ('observe', 'low', 'medium', 'high')),
    actor           TEXT NOT NULL, -- 'human:<id>' | 'autopilot' | 'advisor' | 'mcp:<client>'
    state           TEXT NOT NULL DEFAULT 'proposed',
    state_version   BIGINT NOT NULL DEFAULT 1,
    input_json      JSONB NOT NULL,
    diff_json       JSONB NOT NULL DEFAULT '{}'::jsonb,
    evidence_json   JSONB NOT NULL DEFAULT '{}'::jsonb,
    reason          TEXT NOT NULL DEFAULT '',
    undo_payload    JSONB,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX action_executions_shop_recent_idx
    ON action_executions (tenant_id, shop_id, risk_class, created_at DESC);

CREATE INDEX action_executions_undo_idx
    ON action_executions (tenant_id, shop_id, action_name)
    WHERE undo_payload IS NOT NULL;

CREATE TABLE ai_usage_ledger (
    id              BIGSERIAL PRIMARY KEY,
    tenant_id       BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id         BIGINT NOT NULL REFERENCES shops(id) ON DELETE CASCADE,
    model           TEXT NOT NULL,
    input_tokens    BIGINT NOT NULL DEFAULT 0 CHECK (input_tokens >= 0),
    output_tokens   BIGINT NOT NULL DEFAULT 0 CHECK (output_tokens >= 0),
    cost_minor      BIGINT NOT NULL DEFAULT 0 CHECK (cost_minor >= 0),
    currency        CHAR(3) NOT NULL DEFAULT 'EUR',
    created_at      TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX ai_usage_ledger_shop_month_idx
    ON ai_usage_ledger (tenant_id, shop_id, created_at DESC);

CREATE TABLE mcp_confirmation_tokens (
    id              BIGSERIAL PRIMARY KEY,
    tenant_id       BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id         BIGINT NOT NULL REFERENCES shops(id) ON DELETE CASCADE,
    token_hash      BYTEA NOT NULL UNIQUE,
    diff_sha256     BYTEA NOT NULL,
    action_name     TEXT NOT NULL,
    expires_at      TIMESTAMPTZ NOT NULL,
    consumed_at     TIMESTAMPTZ,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX mcp_confirmation_tokens_pending_idx
    ON mcp_confirmation_tokens (tenant_id, shop_id, action_name)
    WHERE consumed_at IS NULL;

DO $$
DECLARE tbl TEXT;
BEGIN
    FOREACH tbl IN ARRAY ARRAY[
        'shop_autonomy_configs', 'action_executions', 'ai_usage_ledger', 'mcp_confirmation_tokens'
    ] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', tbl);
        EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', tbl);
        EXECUTE format(
            'CREATE POLICY %I ON %I USING (tenant_id = NULLIF(current_setting(''app.tenant_id'', true), '''')::BIGINT) WITH CHECK (tenant_id = NULLIF(current_setting(''app.tenant_id'', true), '''')::BIGINT)',
            tbl || '_tenant_isolation', tbl
        );
    END LOOP;
END $$;
