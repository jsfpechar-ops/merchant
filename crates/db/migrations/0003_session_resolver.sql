-- Opaque session cookies must be resolvable to a tenant *before* the tenant is known.
--
-- The `sessions` table keeps FORCE ROW LEVEL SECURITY on app.tenant_id, so a plain SELECT
-- cannot see the row. A SECURITY DEFINER function owned by the table owner performs the
-- single lookup the login path needs, and nothing else: it takes a token hash and returns
-- the tenant, user and role. Callers never supply a tenant_id.
CREATE OR REPLACE FUNCTION sc_resolve_session(token BYTEA)
RETURNS TABLE (
    id         UUID,
    tenant_id  BIGINT,
    user_id    BIGINT,
    expires_at TIMESTAMPTZ,
    role       TEXT
)
LANGUAGE sql
SECURITY DEFINER
SET search_path = public, pg_temp
AS $$
    SELECT s.id, s.tenant_id, s.user_id, s.expires_at, COALESCE(m.role, 'viewer') AS role
    FROM sessions s
    LEFT JOIN memberships m
           ON m.tenant_id = s.tenant_id AND m.user_id = s.user_id
    WHERE s.token_hash = token
      AND s.expires_at > NOW()
    LIMIT 1;
$$;

REVOKE ALL ON FUNCTION sc_resolve_session(BYTEA) FROM PUBLIC;

-- Magic-link login starts from an email address, before any tenant is known. `memberships`
-- is FORCE RLS protected, so the login path resolves the membership through this
-- SECURITY DEFINER function instead of disabling RLS on direct reads.
CREATE OR REPLACE FUNCTION sc_lookup_login(user_email TEXT)
RETURNS TABLE (
    user_id   BIGINT,
    tenant_id BIGINT,
    role      TEXT
)
LANGUAGE sql
SECURITY DEFINER
SET search_path = public, pg_temp
AS $$
    SELECT u.id, m.tenant_id, m.role
    FROM users u
    JOIN memberships m ON m.user_id = u.id
    WHERE lower(u.email) = lower(user_email)
    ORDER BY m.tenant_id
    LIMIT 1;
$$;

REVOKE ALL ON FUNCTION sc_lookup_login(TEXT) FROM PUBLIC;
