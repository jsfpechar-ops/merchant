-- P0-01: separate migration/owner and runtime roles.
--
-- Migrations run as `sc_owner` (BYPASSRLS), which owns every table and SECURITY DEFINER
-- function. Because the owner holds BYPASSRLS, definer functions such as
-- `sc_resolve_session` and `sc_claim_outbox_rows` resolve rows even though every
-- tenant-scoped table keeps FORCE ROW LEVEL SECURITY. The runtime role `sc_app`
-- (NOBYPASSRLS) receives only the DML and EXECUTE grants it needs: it can never bypass
-- tenant isolation on direct reads, and it owns no table or function it could alter.
--
-- All grants are conditional on the role existing so local dev (single superuser) and
-- CI (roles created by the integration job) both apply the full migration sequence.

-- Runtime role: schema usage, DML on every table, sequence access for BIGSERIAL inserts.
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'sc_app') THEN
        GRANT USAGE ON SCHEMA public TO sc_app;
        GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO sc_app;
        GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA public TO sc_app;
    END IF;
END
$$;

-- Future tables and sequences created by the owner role automatically extend the same
-- DML grants to the runtime role. Functions are deliberately excluded: EXECUTE on
-- SECURITY DEFINER helpers is granted per function below, never by default.
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'sc_owner')
       AND EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'sc_app') THEN
        ALTER DEFAULT PRIVILEGES FOR ROLE sc_owner IN SCHEMA public
            GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO sc_app;
        ALTER DEFAULT PRIVILEGES FOR ROLE sc_owner IN SCHEMA public
            GRANT USAGE, SELECT ON SEQUENCES TO sc_app;
    END IF;
END
$$;

-- EXECUTE on each cross-tenant SECURITY DEFINER bootstrap/worker function. These are the
-- only functions that resolve rows before app.tenant_id is known; every one keeps an
-- explicit search_path and has PUBLIC revoked by its defining migration.
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'sc_app') THEN
        -- Auth: session cookie and magic-link resolution before tenant is known.
        GRANT EXECUTE ON FUNCTION sc_resolve_session(BYTEA) TO sc_app;
        GRANT EXECUTE ON FUNCTION sc_lookup_login(TEXT) TO sc_app;
        -- API key and share-link resolution (opaque token, no tenant context).
        GRANT EXECUTE ON FUNCTION sc_resolve_api_key(BYTEA) TO sc_app;
        GRANT EXECUTE ON FUNCTION sc_resolve_share_link(BYTEA) TO sc_app;
        GRANT EXECUTE ON FUNCTION sc_resolve_stripe_subscription(TEXT, TEXT) TO sc_app;
        -- Webhook and order ingress: resolve (platform, external_id) to a tenant.
        GRANT EXECUTE ON FUNCTION sc_resolve_shop_webhook_target(TEXT, TEXT) TO sc_app;
        GRANT EXECUTE ON FUNCTION sc_resolve_web_embed_order_target(BIGINT) TO sc_app;
        -- Worker polling: outbox claim, catalog feeds, pacing, billing, attribution.
        GRANT EXECUTE ON FUNCTION sc_claim_outbox_rows(INTERVAL, INTERVAL, INTEGER) TO sc_app;
        GRANT EXECUTE ON FUNCTION sc_mark_outbox_published(UUID) TO sc_app;
        GRANT EXECUTE ON FUNCTION sc_absorb_catalog_dirty(BIGINT, BIGINT) TO sc_app;
        GRANT EXECUTE ON FUNCTION sc_due_catalog_feeds(INTERVAL, INTEGER) TO sc_app;
        GRANT EXECUTE ON FUNCTION sc_pacing_targets() TO sc_app;
        GRANT EXECUTE ON FUNCTION sc_billing_close_targets() TO sc_app;
        GRANT EXECUTE ON FUNCTION sc_pending_orders_for_attribution(INTEGER) TO sc_app;
        GRANT EXECUTE ON FUNCTION sc_due_scheduled_reports(INTEGER) TO sc_app;
        GRANT EXECUTE ON FUNCTION sc_sivt_shops() TO sc_app;
        GRANT EXECUTE ON FUNCTION sc_autopilot_targets() TO sc_app;
    END IF;
END
$$;

-- The runtime role must not create or alter schema objects. REVOKE CREATE on the schema
-- prevents new tables/functions; the role owns nothing, so ALTER/DROP is impossible.
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'sc_app') THEN
        REVOKE CREATE ON SCHEMA public FROM sc_app;
    END IF;
END
$$;
