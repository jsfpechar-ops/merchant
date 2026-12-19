-- Step 6b: configurable 1-24 h feed refresh intervals, per-feed format, and the generic
-- web-embed order target resolver. Additive only: every existing feed keeps its 24 h default and
-- `auto` format detection.

ALTER TABLE catalog_feeds
    ADD COLUMN IF NOT EXISTS refresh_interval_secs INTEGER NOT NULL DEFAULT 86400
        CHECK (refresh_interval_secs BETWEEN 3600 AND 86400),
    ADD COLUMN IF NOT EXISTS feed_format TEXT NOT NULL DEFAULT 'auto'
        CHECK (feed_format IN ('auto', 'shoptet', 'google_merchant', 'heureka', 'zbozi'));

-- A shop that opted into a 1-4 h refresh must actually be picked up that often, while every other
-- shop keeps the nightly sweep. `LEAST` makes the per-feed interval authoritative only when it is
-- shorter than the caller's default, so a 24 h feed is never fetched more often than the sweep.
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
      AND (
            cf.last_synced_at IS NULL
            OR cf.last_synced_at < NOW() - LEAST(p_older_than, make_interval(secs => cf.refresh_interval_secs))
          )
      AND (
            cf.refresh_interval_secs < 86400
            OR (NOW() AT TIME ZONE s.time_zone)
               >= date_trunc('day', NOW() AT TIME ZONE s.time_zone)
                  + INTERVAL '1 hour'
                  + make_interval(mins => (s.id % 240)::INTEGER)
          )
    ORDER BY cf.last_synced_at ASC NULLS FIRST, s.id ASC
    LIMIT GREATEST(LEAST(COALESCE(p_limit, 1), 500), 1);
$$;
REVOKE ALL ON FUNCTION sc_due_catalog_feeds(INTERVAL, INTEGER) FROM PUBLIC;

-- Resolves a public `POST /v1/orders` body to its tenant before RLS can apply, and hands back the
-- feed's HMAC key so the route can verify an optional signature. Only `web_embed` shops are
-- eligible: a Shoptet or Shopify order must arrive through that platform's own webhook.
CREATE OR REPLACE FUNCTION sc_resolve_web_embed_order_target(p_shop_id BIGINT)
RETURNS TABLE (
    tenant_id          BIGINT,
    shop_id            BIGINT,
    currency           CHAR(3),
    encrypted_hmac_key BYTEA
)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public, pg_temp
AS $$
    SELECT s.tenant_id, s.id, s.currency, cf.encrypted_hmac_key
    FROM shops s
    LEFT JOIN catalog_feeds cf ON cf.shop_id = s.id AND cf.tenant_id = s.tenant_id
    WHERE s.id = p_shop_id AND s.platform = 'web_embed'
    LIMIT 1;
$$;
REVOKE ALL ON FUNCTION sc_resolve_web_embed_order_target(BIGINT) FROM PUBLIC;
