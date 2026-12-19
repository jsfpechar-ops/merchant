-- Session resolution must never fall back to a tenant-less read.
--
-- `0002_auth_and_exports.sql` left a legacy `resolve_session(BYTEA)` that returned only the
-- session row: it could resolve a token whose `memberships` row was revoked, so a removed user
-- kept full access until the cookie expired. It is dropped here and `sc_resolve_session`
-- becomes the single resolver, now an INNER JOIN that also refuses an unbound sponsor.
DROP FUNCTION IF EXISTS resolve_session(BYTEA);

DROP FUNCTION IF EXISTS sc_resolve_session(BYTEA);
CREATE FUNCTION sc_resolve_session(token BYTEA)
RETURNS TABLE (
    id UUID,
    tenant_id BIGINT,
    user_id BIGINT,
    expires_at TIMESTAMPTZ,
    role TEXT,
    sponsor_id BIGINT
)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public, pg_temp AS $$
    SELECT s.id, s.tenant_id, s.user_id, s.expires_at, m.role, m.sponsor_id
    FROM sessions s
    INNER JOIN memberships m
        ON m.tenant_id = s.tenant_id AND m.user_id = s.user_id
    WHERE s.token_hash = token
      AND s.expires_at > NOW()
      AND (m.role <> 'sponsor' OR m.sponsor_id IS NOT NULL)
    LIMIT 1;
$$;
REVOKE ALL ON FUNCTION sc_resolve_session(BYTEA) FROM PUBLIC;

DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'sc_app') THEN
        GRANT EXECUTE ON FUNCTION sc_resolve_session(BYTEA) TO sc_app;
    END IF;
END
$$;
