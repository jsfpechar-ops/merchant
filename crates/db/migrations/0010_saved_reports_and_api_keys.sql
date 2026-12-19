-- Step 5a: saved custom reports, scheduled deliveries, and scoped Reporting API keys.
--
-- `0002_auth_and_exports.sql` created unused placeholder `saved_reports` and `api_keys` tables
-- before Step 5a specified their final shape. Expand `saved_reports` in place and replace the
-- unused `api_keys` table with the Step 5a schema (BIGSERIAL id, `token_hash`, JSONB `scopes`,
-- `last_used_at`). Every table remains tenant-scoped with `FORCE ROW LEVEL SECURITY`.
ALTER TABLE saved_reports
    ADD COLUMN IF NOT EXISTS shop_id BIGINT REFERENCES shops(id) ON DELETE CASCADE,
    ADD COLUMN IF NOT EXISTS updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW();

ALTER TABLE saved_reports
    DROP CONSTRAINT IF EXISTS saved_reports_created_by_fkey;

ALTER TABLE saved_reports
    ALTER COLUMN created_by TYPE TEXT USING COALESCE(created_by::TEXT, ''),
    ALTER COLUMN created_by SET DEFAULT '',
    ALTER COLUMN created_by SET NOT NULL;

CREATE TABLE IF NOT EXISTS scheduled_reports (
    id               BIGSERIAL PRIMARY KEY,
    tenant_id        BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    saved_report_id  BIGINT NOT NULL REFERENCES saved_reports(id) ON DELETE CASCADE,
    cadence          TEXT NOT NULL CHECK (cadence IN ('daily', 'weekly', 'monthly')),
    format           TEXT NOT NULL CHECK (format IN ('csv', 'xlsx', 'parquet')),
    destination_kind TEXT NOT NULL CHECK (destination_kind IN ('email', 'bucket')),
    destination_cfg  JSONB NOT NULL DEFAULT '{}'::jsonb,
    next_run_at      TIMESTAMPTZ NOT NULL,
    last_run_at      TIMESTAMPTZ,
    active           BOOLEAN NOT NULL DEFAULT TRUE,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

DROP TABLE IF EXISTS api_keys;

CREATE TABLE api_keys (
    id           BIGSERIAL PRIMARY KEY,
    tenant_id    BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    name         TEXT NOT NULL,
    key_prefix   TEXT NOT NULL,
    token_hash   BYTEA NOT NULL UNIQUE, -- SHA-256 of raw bearer token; raw token never stored
    scopes       JSONB NOT NULL DEFAULT '["reports:read"]'::jsonb,
    revoked_at   TIMESTAMPTZ,
    last_used_at TIMESTAMPTZ,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS saved_reports_tenant_idx ON saved_reports (tenant_id, created_at DESC);
CREATE INDEX IF NOT EXISTS scheduled_reports_due_idx ON scheduled_reports (next_run_at) WHERE active;
CREATE INDEX IF NOT EXISTS api_keys_tenant_idx ON api_keys (tenant_id, created_at DESC);

-- Enable + FORCE RLS matching 0001_init.sql (idempotent across tables upgraded from 0002)
DO $$
DECLARE tbl TEXT;
BEGIN
    FOREACH tbl IN ARRAY ARRAY['saved_reports', 'scheduled_reports', 'api_keys'] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', tbl);
        EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', tbl);
        EXECUTE format('DROP POLICY IF EXISTS %I ON %I', tbl || '_tenant_isolation', tbl);
        EXECUTE format(
            'CREATE POLICY %I ON %I USING (tenant_id = NULLIF(current_setting(''app.tenant_id'', true), '''')::BIGINT) WITH CHECK (tenant_id = NULLIF(current_setting(''app.tenant_id'', true), '''')::BIGINT)',
            tbl || '_tenant_isolation', tbl
        );
    END LOOP;
END $$;

CREATE OR REPLACE FUNCTION sc_resolve_api_key(p_token_hash BYTEA)
RETURNS TABLE (id BIGINT, tenant_id BIGINT, scopes JSONB)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public, pg_temp
AS $$
    SELECT k.id, k.tenant_id, k.scopes
    FROM api_keys k
    WHERE k.token_hash = p_token_hash AND k.revoked_at IS NULL
    LIMIT 1;
$$;
REVOKE ALL ON FUNCTION sc_resolve_api_key(BYTEA) FROM PUBLIC;

CREATE OR REPLACE FUNCTION sc_due_scheduled_reports(p_limit INTEGER)
RETURNS TABLE (
    id BIGINT, tenant_id BIGINT, saved_report_id BIGINT,
    cadence TEXT, format TEXT, destination_kind TEXT, destination_cfg JSONB, spec_json JSONB
)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public, pg_temp
AS $$
    SELECT sr.id, sr.tenant_id, sr.saved_report_id, sr.cadence, sr.format,
           sr.destination_kind, sr.destination_cfg, r.spec_json
    FROM scheduled_reports sr
    JOIN saved_reports r ON r.id = sr.saved_report_id AND r.tenant_id = sr.tenant_id
    WHERE sr.active = TRUE AND sr.next_run_at <= NOW()
    ORDER BY sr.next_run_at ASC
    LIMIT GREATEST(LEAST(COALESCE(p_limit, 1), 100), 1);
$$;
REVOKE ALL ON FUNCTION sc_due_scheduled_reports(INTEGER) FROM PUBLIC;
