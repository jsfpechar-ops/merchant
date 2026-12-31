-- Brief 13b1: immutable per-campaign daily usage and billed gross detail.
-- Additive-only migration: legacy `usage_snapshots` rows without campaign detail remain
-- sponsor-level history and are never backfilled or altered.
CREATE TABLE campaign_usage_snapshots (
    id                   BIGSERIAL PRIMARY KEY,
    tenant_id            BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id              BIGINT NOT NULL REFERENCES shops(id) ON DELETE CASCADE,
    sponsor_id           BIGINT NOT NULL REFERENCES sponsors(id) ON DELETE RESTRICT,
    campaign_id          BIGINT NOT NULL REFERENCES campaigns(id) ON DELETE RESTRICT,
    billing_day          DATE NOT NULL,
    valid_renders        BIGINT NOT NULL CHECK (valid_renders >= 0),
    valid_viewables      BIGINT NOT NULL CHECK (valid_viewables >= 0),
    confirmed_clicks     BIGINT NOT NULL CHECK (confirmed_clicks >= 0),
    verified_gross_minor BIGINT NOT NULL CHECK (verified_gross_minor >= 0),
    billed_gross_minor   BIGINT NOT NULL CHECK (billed_gross_minor >= 0),
    currency             CHAR(3) NOT NULL,
    frozen_at            TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (tenant_id, shop_id, campaign_id, billing_day)
);

CREATE INDEX campaign_usage_snapshots_campaign_lookup
    ON campaign_usage_snapshots (tenant_id, shop_id, campaign_id, billing_day);

CREATE INDEX campaign_usage_snapshots_sponsor_day
    ON campaign_usage_snapshots (tenant_id, shop_id, sponsor_id, billing_day);

ALTER TABLE campaign_usage_snapshots ENABLE ROW LEVEL SECURITY;
ALTER TABLE campaign_usage_snapshots FORCE ROW LEVEL SECURITY;
CREATE POLICY campaign_usage_snapshots_tenant_isolation ON campaign_usage_snapshots
    USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::BIGINT)
    WITH CHECK (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::BIGINT);

DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'sc_app') THEN
        GRANT SELECT, INSERT, UPDATE, DELETE ON TABLE campaign_usage_snapshots TO sc_app;
        GRANT USAGE, SELECT ON SEQUENCE campaign_usage_snapshots_id_seq TO sc_app;
    END IF;
END
$$;
