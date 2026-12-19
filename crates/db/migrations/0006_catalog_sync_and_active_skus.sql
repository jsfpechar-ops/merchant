-- Step 4a: Zero-cost catalog feed state, active advertised-SKU lookup, and pre-RLS webhook resolver.
-- Additive-only migration (expand -> migrate -> contract).

CREATE TABLE IF NOT EXISTS catalog_feeds (
    shop_id              BIGINT PRIMARY KEY REFERENCES shops(id) ON DELETE CASCADE,
    tenant_id            BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    -- https only: a merchant feed is fetched by our worker, so a plaintext `http://` URL is never
    -- accepted (`sc_db::repos::products::upsert_catalog_feed` rejects it as well).
    feed_url             TEXT NOT NULL CHECK (feed_url LIKE 'https://%'),
    lang                 TEXT NOT NULL DEFAULT 'cs',
    etag                 TEXT,
    last_modified        TEXT,
    webhook_secret_hash  BYTEA,
    encrypted_hmac_key   BYTEA,
    last_synced_at       TIMESTAMPTZ,
    updated_at           TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- O(1) filter so stock webhooks for non-advertised SKUs short-circuit in <1 ms.
CREATE TABLE IF NOT EXISTS advertised_products (
    tenant_id     BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id       BIGINT NOT NULL REFERENCES shops(id) ON DELETE CASCADE,
    ext_id        TEXT NOT NULL,
    line_item_id  BIGINT NOT NULL REFERENCES line_items(id) ON DELETE CASCADE,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (shop_id, ext_id, line_item_id)
);
CREATE INDEX IF NOT EXISTS advertised_products_lookup_idx
    ON advertised_products (tenant_id, shop_id, ext_id);

ALTER TABLE catalog_feeds ENABLE ROW LEVEL SECURITY;
ALTER TABLE catalog_feeds FORCE ROW LEVEL SECURITY;
CREATE POLICY catalog_feeds_tenant_isolation ON catalog_feeds
    USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::BIGINT)
    WITH CHECK (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::BIGINT);

ALTER TABLE advertised_products ENABLE ROW LEVEL SECURITY;
ALTER TABLE advertised_products FORCE ROW LEVEL SECURITY;
CREATE POLICY advertised_products_tenant_isolation ON advertised_products
    USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::BIGINT)
    WITH CHECK (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::BIGINT);

-- Resolves incoming webhook (platform, external_id) to (tenant_id, shop_id, encrypted_hmac_key)
-- before app.tenant_id is known, matching sc_resolve_session() in 0003_session_resolver.sql.
CREATE OR REPLACE FUNCTION sc_resolve_shop_webhook_target(
    p_platform TEXT,
    p_external_id TEXT
)
RETURNS TABLE (
    tenant_id BIGINT,
    shop_id BIGINT,
    currency CHAR(3),
    time_zone TEXT,
    encrypted_hmac_key BYTEA
)
LANGUAGE sql
STABLE
SECURITY DEFINER
SET search_path = public, pg_temp
AS $$
    SELECT s.tenant_id, s.id, s.currency, s.time_zone, cf.encrypted_hmac_key
    FROM shops s
    LEFT JOIN catalog_feeds cf ON cf.shop_id = s.id AND cf.tenant_id = s.tenant_id
    WHERE s.platform = p_platform
      AND s.external_id = p_external_id
    LIMIT 1;
$$;

REVOKE ALL ON FUNCTION sc_resolve_shop_webhook_target(TEXT, TEXT) FROM PUBLIC;
