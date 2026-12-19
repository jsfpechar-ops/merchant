-- Step 4b: controlled worker claim helpers.
--
-- `outbox`, `catalog_feeds` and `shops` are all FORCE ROW LEVEL SECURITY, so a multi-tenant
-- worker polling loop cannot read them before a tenant is known. These SECURITY DEFINER helpers
-- give the worker exactly two capabilities — claim due outbox rows and list due catalog feeds —
-- and nothing else. Debounce deadlines are evaluated in Postgres so the coalescing window
-- survives a worker crash (no in-memory timers to lose).

CREATE OR REPLACE FUNCTION sc_claim_outbox_rows(
    p_publish_debounce INTERVAL,
    p_catalog_debounce INTERVAL,
    p_limit INTEGER
)
RETURNS TABLE (
    id UUID,
    tenant_id BIGINT,
    topic TEXT,
    idempotency_key TEXT,
    payload JSONB
)
LANGUAGE sql
VOLATILE
SECURITY DEFINER
SET search_path = public, pg_temp
AS $$
    SELECT o.id, o.tenant_id, o.topic, o.idempotency_key, o.payload
    FROM outbox o
    WHERE o.published_at IS NULL
      AND (
            (o.topic = 'publishes.v1.requested'
             AND o.created_at <= NOW() - p_publish_debounce)
         OR (o.topic = 'catalog.v1.dirty'
             AND o.created_at <= NOW() - p_catalog_debounce)
      )
    ORDER BY o.created_at ASC
    LIMIT GREATEST(LEAST(COALESCE(p_limit, 1), 100), 1)
    FOR UPDATE SKIP LOCKED;
$$;

REVOKE ALL ON FUNCTION sc_claim_outbox_rows(INTERVAL, INTERVAL, INTEGER) FROM PUBLIC;

-- Marks one claimed row published; only used by the worker that holds the claim lock.
CREATE OR REPLACE FUNCTION sc_mark_outbox_published(p_id UUID)
RETURNS INTEGER
LANGUAGE sql
VOLATILE
SECURITY DEFINER
SET search_path = public, pg_temp
AS $$
    WITH published AS (
        UPDATE outbox SET published_at = NOW()
        WHERE id = p_id AND published_at IS NULL
        RETURNING 1
    )
    SELECT COUNT(*)::INTEGER FROM published;
$$;

REVOKE ALL ON FUNCTION sc_mark_outbox_published(UUID) FROM PUBLIC;

-- Absorbs every waiting `catalog.v1.dirty` row for one shop: a manual publish request or a
-- coalesced webhook batch preempts the pending 30-second stock timer.
CREATE OR REPLACE FUNCTION sc_absorb_catalog_dirty(p_tenant_id BIGINT, p_shop_id BIGINT)
RETURNS INTEGER
LANGUAGE sql
VOLATILE
SECURITY DEFINER
SET search_path = public, pg_temp
AS $$
    WITH absorbed AS (
        UPDATE outbox SET published_at = NOW()
        WHERE tenant_id = p_tenant_id
          AND topic = 'catalog.v1.dirty'
          AND published_at IS NULL
          AND (payload ->> 'shop_id')::BIGINT = p_shop_id
        RETURNING 1
    )
    SELECT COUNT(*)::INTEGER FROM absorbed;
$$;

REVOKE ALL ON FUNCTION sc_absorb_catalog_dirty(BIGINT, BIGINT) FROM PUBLIC;

-- Shops whose catalog feed was never synced or is older than one refresh interval, staggered by
-- `shop_id % 240` minutes past 01:00 shop-local time so a thousand shops never sync in one tick.
CREATE OR REPLACE FUNCTION sc_due_catalog_feeds(
    p_older_than INTERVAL,
    p_limit INTEGER
)
RETURNS TABLE (
    tenant_id BIGINT,
    shop_id BIGINT,
    platform TEXT,
    time_zone TEXT,
    currency CHAR(3)
)
LANGUAGE sql
STABLE
SECURITY DEFINER
SET search_path = public, pg_temp
AS $$
    SELECT s.tenant_id, s.id, s.platform, s.time_zone, s.currency
    FROM shops s
    JOIN catalog_feeds cf ON cf.shop_id = s.id AND cf.tenant_id = s.tenant_id
    WHERE NOT s.kill_switch
      AND (cf.last_synced_at IS NULL OR cf.last_synced_at < NOW() - p_older_than)
      AND (NOW() AT TIME ZONE s.time_zone)
          >= date_trunc('day', NOW() AT TIME ZONE s.time_zone)
             + INTERVAL '1 hour'
             + make_interval(mins => (s.id % 240)::INTEGER)
    ORDER BY cf.last_synced_at ASC NULLS FIRST, s.id ASC
    LIMIT GREATEST(LEAST(COALESCE(p_limit, 1), 500), 1);
$$;

REVOKE ALL ON FUNCTION sc_due_catalog_feeds(INTERVAL, INTEGER) FROM PUBLIC;
