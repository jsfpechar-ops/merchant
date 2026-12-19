-- Step 5c: privacy-safe shop allow-lists (hashed, never raw IPs) and nightly SIVT completion log.
CREATE TABLE ivt_allowlists (
    id          BIGSERIAL PRIMARY KEY,
    tenant_id   BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id     BIGINT NOT NULL REFERENCES shops(id) ON DELETE CASCADE,
    entry_kind  TEXT NOT NULL CHECK (entry_kind IN ('ip_hash', 'asn', 'ua_substring')),
    entry_hash  TEXT NOT NULL, -- hex SHA-256 for ip_hash, canonical string for asn/ua_substring
    label       TEXT NOT NULL DEFAULT '',
    created_by  TEXT NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (shop_id, entry_kind, entry_hash)
);

CREATE TABLE sivt_runs (
    id             BIGSERIAL PRIMARY KEY,
    tenant_id      BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id        BIGINT NOT NULL REFERENCES shops(id) ON DELETE CASCADE,
    billing_day    DATE NOT NULL,
    events_scored  BIGINT NOT NULL DEFAULT 0,
    events_flagged BIGINT NOT NULL DEFAULT 0,
    completed_at   TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (shop_id, billing_day)
);

DO $$
DECLARE tbl TEXT;
BEGIN
    FOREACH tbl IN ARRAY ARRAY['ivt_allowlists', 'sivt_runs'] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', tbl);
        EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', tbl);
        EXECUTE format(
            'CREATE POLICY %I ON %I USING (tenant_id = NULLIF(current_setting(''app.tenant_id'', true), '''')::BIGINT) WITH CHECK (tenant_id = NULLIF(current_setting(''app.tenant_id'', true), '''')::BIGINT)',
            tbl || '_tenant_isolation', tbl
        );
    END LOOP;
END $$;

-- `shops` enforces FORCE ROW LEVEL SECURITY, so the nightly SIVT worker enumerates the shop-days it
-- must score through this SECURITY DEFINER helper before entering per-tenant transactions.
CREATE OR REPLACE FUNCTION sc_sivt_shops()
RETURNS TABLE (
    tenant_id BIGINT,
    shop_id   BIGINT,
    time_zone TEXT
)
LANGUAGE sql
STABLE
SECURITY DEFINER
SET search_path = public, pg_temp
AS $$
    SELECT s.tenant_id, s.id, s.time_zone
    FROM shops s
    ORDER BY s.tenant_id, s.id;
$$;

REVOKE ALL ON FUNCTION sc_sivt_shops() FROM PUBLIC;
