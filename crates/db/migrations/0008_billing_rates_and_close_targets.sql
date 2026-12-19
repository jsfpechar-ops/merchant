-- Step 3e: explicit integer billing unit rate on campaigns and cross-tenant billing close targets.
-- Additive-only migration (expand -> migrate -> contract).
-- `unit_rate_minor` is minor units per confirmed click (`cpc`) or per 1,000 viewables (`cpm`).
ALTER TABLE campaigns
    ADD COLUMN IF NOT EXISTS unit_rate_minor BIGINT NOT NULL DEFAULT 0;

ALTER TABLE campaigns
    ADD CONSTRAINT campaigns_unit_rate_minor_non_negative
    CHECK (unit_rate_minor >= 0);

-- `shops` and `campaigns` enforce FORCE ROW LEVEL SECURITY, so the background billing worker
-- enumerates active/recently-finished sponsor campaigns through this SECURITY DEFINER helper
-- before entering per-tenant `begin_tenant_tx` transactions.
CREATE OR REPLACE FUNCTION sc_billing_close_targets()
RETURNS TABLE (
    tenant_id       BIGINT,
    shop_id         BIGINT,
    time_zone       TEXT,
    sponsor_id      BIGINT,
    campaign_id     BIGINT,
    pricing_model   TEXT,
    unit_rate_minor BIGINT,
    currency        CHAR(3)
)
LANGUAGE sql
STABLE
SECURITY DEFINER
SET search_path = public, pg_temp
AS $$
    SELECT c.tenant_id,
           c.shop_id,
           s.time_zone,
           c.sponsor_id,
           c.id,
           c.pricing_model,
           c.unit_rate_minor,
           c.currency
    FROM campaigns c
    JOIN shops s ON s.id = c.shop_id AND s.tenant_id = c.tenant_id
    WHERE c.kind = 'sponsor'
      AND c.sponsor_id IS NOT NULL
      AND c.state IN ('live', 'paused', 'exhausted', 'completed')
    ORDER BY c.tenant_id, c.shop_id, c.sponsor_id, c.id;
$$;

REVOKE ALL ON FUNCTION sc_billing_close_targets() FROM PUBLIC;
