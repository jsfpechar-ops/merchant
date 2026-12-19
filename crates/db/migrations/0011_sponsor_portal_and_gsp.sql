-- Step 5b: sponsor RBAC binding, signed revocable share links, and integer GSP auction terms.
--
-- Additive-only where possible. `share_links` is a tenant table and therefore carries
-- `FORCE ROW LEVEL SECURITY`: a token resolves through a `SECURITY DEFINER` helper, never by widening
-- `app.tenant_id`. Tokens are stored as SHA-256 digests only, so a database leak cannot be replayed as
-- a working share URL. GSP terms are integer minor units and basis points; no float column exists.
ALTER TABLE memberships
    ADD COLUMN IF NOT EXISTS sponsor_id BIGINT REFERENCES sponsors(id) ON DELETE CASCADE;

ALTER TABLE memberships
    ADD CONSTRAINT memberships_sponsor_role_requires_sponsor_id
    CHECK (role <> 'sponsor' OR sponsor_id IS NOT NULL);

ALTER TABLE placements
    ADD COLUMN IF NOT EXISTS reserve_price_minor BIGINT NOT NULL DEFAULT 0
        CHECK (reserve_price_minor >= 0),
    ADD COLUMN IF NOT EXISTS relevance_floor_bp INTEGER NOT NULL DEFAULT 0
        CHECK (relevance_floor_bp BETWEEN 0 AND 10000);

ALTER TABLE line_items
    ADD COLUMN IF NOT EXISTS bid_minor BIGINT NOT NULL DEFAULT 0
        CHECK (bid_minor >= 0),
    ADD COLUMN IF NOT EXISTS relevance_score_bp INTEGER NOT NULL DEFAULT 10000
        CHECK (relevance_score_bp BETWEEN 0 AND 10000);

CREATE TABLE share_links (
    id          BIGSERIAL PRIMARY KEY,
    tenant_id   BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id     BIGINT NOT NULL REFERENCES shops(id) ON DELETE CASCADE,
    sponsor_id  BIGINT NOT NULL REFERENCES sponsors(id) ON DELETE CASCADE,
    campaign_id BIGINT REFERENCES campaigns(id) ON DELETE CASCADE,
    token_hash  BYTEA NOT NULL UNIQUE, -- SHA-256 of URL token
    date_from   DATE NOT NULL,
    date_to     DATE NOT NULL,
    expires_at  TIMESTAMPTZ NOT NULL,
    revoked_at  TIMESTAMPTZ,
    created_by  TEXT NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    CHECK (date_to >= date_from)
);

CREATE INDEX share_links_tenant_idx ON share_links (tenant_id, sponsor_id, created_at DESC);
CREATE INDEX share_links_shop_idx ON share_links (shop_id, sponsor_id);

ALTER TABLE share_links ENABLE ROW LEVEL SECURITY;
ALTER TABLE share_links FORCE ROW LEVEL SECURITY;
CREATE POLICY share_links_tenant_isolation ON share_links
    USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::BIGINT)
    WITH CHECK (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::BIGINT);

CREATE OR REPLACE FUNCTION sc_resolve_share_link(p_token_hash BYTEA)
RETURNS TABLE (
    id BIGINT, tenant_id BIGINT, shop_id BIGINT, sponsor_id BIGINT,
    campaign_id BIGINT, date_from DATE, date_to DATE
)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public, pg_temp
AS $$
    SELECT sl.id, sl.tenant_id, sl.shop_id, sl.sponsor_id, sl.campaign_id, sl.date_from, sl.date_to
    FROM share_links sl
    WHERE sl.token_hash = p_token_hash
      AND sl.revoked_at IS NULL
      AND sl.expires_at > NOW()
    LIMIT 1;
$$;
REVOKE ALL ON FUNCTION sc_resolve_share_link(BYTEA) FROM PUBLIC;

-- A `sponsor` session must be bound to exactly one sponsor, and the binding lives in `memberships`.
-- Adding `sponsor_id` changes the OUT row, and Postgres refuses `CREATE OR REPLACE` on a changed
-- return type, so the resolver is dropped and recreated. The name and signature stay identical, so
-- no Rust call site changes shape.
DROP FUNCTION IF EXISTS sc_resolve_session(BYTEA);

CREATE FUNCTION sc_resolve_session(token BYTEA)
RETURNS TABLE (
    id         UUID,
    tenant_id  BIGINT,
    user_id    BIGINT,
    expires_at TIMESTAMPTZ,
    role       TEXT,
    sponsor_id BIGINT
)
LANGUAGE sql
SECURITY DEFINER
SET search_path = public, pg_temp
AS $$
    SELECT s.id, s.tenant_id, s.user_id, s.expires_at,
           COALESCE(m.role, 'viewer') AS role,
           m.sponsor_id
    FROM sessions s
    LEFT JOIN memberships m
           ON m.tenant_id = s.tenant_id AND m.user_id = s.user_id
    WHERE s.token_hash = token
      AND s.expires_at > NOW()
    LIMIT 1;
$$;

REVOKE ALL ON FUNCTION sc_resolve_session(BYTEA) FROM PUBLIC;
