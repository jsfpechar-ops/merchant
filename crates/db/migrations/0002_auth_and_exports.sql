-- Step 3 (Dashboard + Analytics v1): auth, saved reports and export jobs.
-- Backward-compatible: additive only (expand -> migrate -> contract).
-- Every tenant-scoped table gets ENABLE + FORCE ROW LEVEL SECURITY on app.tenant_id,
-- identical to 0001_init.sql, so the two-layer defence holds for new tables too.

CREATE TABLE IF NOT EXISTS sessions (
    id          UUID PRIMARY KEY,
    tenant_id   BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    user_id     BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    token_hash  BYTEA NOT NULL UNIQUE,
    expires_at  TIMESTAMPTZ NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
CREATE INDEX IF NOT EXISTS sessions_tenant_idx ON sessions (tenant_id, expires_at);

CREATE TABLE IF NOT EXISTS magic_links (
    id          UUID PRIMARY KEY,
    email       TEXT NOT NULL,
    token_hash  BYTEA NOT NULL UNIQUE,
    expires_at  TIMESTAMPTZ NOT NULL,
    used_at     TIMESTAMPTZ,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
CREATE INDEX IF NOT EXISTS magic_links_email_idx ON magic_links (email, expires_at);

CREATE TABLE IF NOT EXISTS api_keys (
    id          UUID PRIMARY KEY,
    tenant_id   BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    name        TEXT NOT NULL,
    key_prefix  TEXT NOT NULL,
    key_hash    BYTEA NOT NULL UNIQUE,
    scopes      TEXT[] NOT NULL,
    revoked_at  TIMESTAMPTZ,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE IF NOT EXISTS saved_reports (
    id          BIGSERIAL PRIMARY KEY,
    tenant_id   BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    name        TEXT NOT NULL,
    spec_json   JSONB NOT NULL,
    created_by  BIGINT REFERENCES users(id) ON DELETE SET NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE IF NOT EXISTS export_jobs (
    id            UUID PRIMARY KEY,
    tenant_id     BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    requested_by  BIGINT REFERENCES users(id) ON DELETE SET NULL,
    kind          TEXT NOT NULL,
    format        TEXT NOT NULL CHECK (format IN ('csv_rfc', 'csv_cz_sk', 'xlsx', 'parquet')),
    params_json   JSONB NOT NULL,
    status        TEXT NOT NULL DEFAULT 'queued' CHECK (status IN ('queued', 'running', 'ready', 'failed')),
    file_path     TEXT,
    row_count     BIGINT,
    error_message TEXT,
    expires_at    TIMESTAMPTZ,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
CREATE INDEX IF NOT EXISTS export_jobs_tenant_idx ON export_jobs (tenant_id, created_at DESC);

-- Row-Level Security. A tenant_id column always means tenant isolation, without exception.
ALTER TABLE sessions ENABLE ROW LEVEL SECURITY;
ALTER TABLE sessions FORCE ROW LEVEL SECURITY;
CREATE POLICY sessions_tenant_isolation ON sessions
    USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::BIGINT)
    WITH CHECK (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::BIGINT);

ALTER TABLE api_keys ENABLE ROW LEVEL SECURITY;
ALTER TABLE api_keys FORCE ROW LEVEL SECURITY;
CREATE POLICY api_keys_tenant_isolation ON api_keys
    USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::BIGINT)
    WITH CHECK (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::BIGINT);

ALTER TABLE saved_reports ENABLE ROW LEVEL SECURITY;
ALTER TABLE saved_reports FORCE ROW LEVEL SECURITY;
CREATE POLICY saved_reports_tenant_isolation ON saved_reports
    USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::BIGINT)
    WITH CHECK (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::BIGINT);

ALTER TABLE export_jobs ENABLE ROW LEVEL SECURITY;
ALTER TABLE export_jobs FORCE ROW LEVEL SECURITY;
CREATE POLICY export_jobs_tenant_isolation ON export_jobs
    USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::BIGINT)
    WITH CHECK (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::BIGINT);

-- Resolves an opaque session cookie hash to its active session before tenant_id is known.
-- SECURITY DEFINER allows sc_app (NOBYPASSRLS) to look up at most one exact token_hash match
-- without ever relaxing RLS on direct SELECTs against sessions.
CREATE OR REPLACE FUNCTION resolve_session(p_token_hash BYTEA)
RETURNS TABLE (
    id UUID,
    tenant_id BIGINT,
    user_id BIGINT,
    expires_at TIMESTAMPTZ
)
LANGUAGE sql
STABLE
SECURITY DEFINER
SET search_path = public, pg_temp
AS $$
    SELECT s.id, s.tenant_id, s.user_id, s.expires_at
    FROM sessions s
    WHERE s.token_hash = p_token_hash
      AND s.expires_at > NOW()
    LIMIT 1;
$$;
