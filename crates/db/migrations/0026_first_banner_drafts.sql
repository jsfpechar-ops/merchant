-- Brief 13d1: a resumable guided draft for the merchant's first paid banner.
-- Additive-only migration (expand -> migrate -> contract). The draft row only remembers the ids of
-- the underlying placement, sponsor, campaign, line item and creative it created, so a resumed
-- session edits those records in place instead of duplicating them on every save.
CREATE TABLE first_banner_drafts (
    id                BIGSERIAL PRIMARY KEY,
    tenant_id         BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id           BIGINT NOT NULL REFERENCES shops(id) ON DELETE CASCADE,
    draft_key         TEXT NOT NULL DEFAULT 'first-banner' CHECK (btrim(draft_key) <> ''),
    placement_preset  TEXT NOT NULL DEFAULT 'hero_carousel',
    placement_id      BIGINT REFERENCES placements(id) ON DELETE SET NULL,
    sponsor_id        BIGINT REFERENCES sponsors(id) ON DELETE SET NULL,
    campaign_id       BIGINT REFERENCES campaigns(id) ON DELETE SET NULL,
    line_item_id      BIGINT REFERENCES line_items(id) ON DELETE SET NULL,
    creative_id       BIGINT REFERENCES creatives(id) ON DELETE SET NULL,
    campaign_name     TEXT NOT NULL DEFAULT '',
    sponsor_name      TEXT NOT NULL DEFAULT '',
    flight_start_local TEXT NOT NULL DEFAULT '',
    flight_end_local  TEXT NOT NULL DEFAULT '',
    starts_at         TIMESTAMPTZ,
    ends_at           TIMESTAMPTZ,
    cpm_minor         BIGINT CHECK (cpm_minor IS NULL OR cpm_minor >= 0),
    budget_minor      BIGINT CHECK (budget_minor IS NULL OR budget_minor >= 0),
    currency          CHAR(3) NOT NULL DEFAULT 'CZK',
    href              TEXT NOT NULL DEFAULT '',
    alt_text          TEXT NOT NULL DEFAULT '',
    focal_x           REAL NOT NULL DEFAULT 0.5 CHECK (focal_x BETWEEN 0 AND 1),
    focal_y           REAL NOT NULL DEFAULT 0.5 CHECK (focal_y BETWEEN 0 AND 1),
    advanced_override BOOLEAN NOT NULL DEFAULT FALSE,
    desktop_url       TEXT NOT NULL DEFAULT '',
    tablet_url        TEXT NOT NULL DEFAULT '',
    mobile_url        TEXT NOT NULL DEFAULT '',
    content_hash      TEXT NOT NULL DEFAULT '',
    status            TEXT NOT NULL DEFAULT 'draft'
                      CHECK (status IN ('draft', 'ready_to_publish')),
    created_at        TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at        TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (tenant_id, shop_id, draft_key)
);

CREATE INDEX first_banner_drafts_shop_updated
    ON first_banner_drafts (tenant_id, shop_id, updated_at DESC);

ALTER TABLE first_banner_drafts ENABLE ROW LEVEL SECURITY;
ALTER TABLE first_banner_drafts FORCE ROW LEVEL SECURITY;
CREATE POLICY first_banner_drafts_tenant_isolation ON first_banner_drafts
    USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::BIGINT)
    WITH CHECK (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::BIGINT);

DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'sc_app') THEN
        GRANT SELECT, INSERT, UPDATE, DELETE ON TABLE first_banner_drafts TO sc_app;
        GRANT USAGE, SELECT ON SEQUENCE first_banner_drafts_id_seq TO sc_app;
    END IF;
END
$$;
