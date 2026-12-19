-- Postgres 17 initial schema (docs/ARCHITECTURE.md §8, docs/RUNTIME-PROTOCOL.md §5).
-- Money is stored as integer minor units (*_minor BIGINT) + 3-letter ISO currency code.
-- Timestamps are stored in UTC (TIMESTAMPTZ).
-- Every tenant-scoped table carries tenant_id with enforced Row-Level Security (app.tenant_id).

CREATE TABLE orgs (
    id          BIGSERIAL PRIMARY KEY,
    name        TEXT NOT NULL,
    slug        TEXT NOT NULL UNIQUE,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE users (
    id          BIGSERIAL PRIMARY KEY,
    email       TEXT NOT NULL UNIQUE,
    display_name TEXT NOT NULL DEFAULT '',
    created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE memberships (
    id          BIGSERIAL PRIMARY KEY,
    tenant_id   BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    user_id     BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    role        TEXT NOT NULL CHECK (role IN ('owner', 'admin', 'editor', 'viewer', 'agency', 'sponsor')),
    created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (tenant_id, user_id)
);

CREATE TABLE shops (
    id          BIGSERIAL PRIMARY KEY,
    tenant_id   BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    platform    TEXT NOT NULL CHECK (platform IN ('shoptet', 'shopify', 'web_embed')),
    external_id TEXT NOT NULL,
    template    TEXT,
    time_zone   TEXT NOT NULL DEFAULT 'Europe/Prague',
    currency    CHAR(3) NOT NULL DEFAULT 'CZK',
    plan        TEXT NOT NULL DEFAULT 'free',
    kill_switch BOOLEAN NOT NULL DEFAULT FALSE,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (platform, external_id)
);

CREATE TABLE shop_domains (
    id          BIGSERIAL PRIMARY KEY,
    tenant_id   BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id     BIGINT NOT NULL REFERENCES shops(id) ON DELETE CASCADE,
    domain      TEXT NOT NULL UNIQUE,
    lang        TEXT,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE connector_installs (
    id                BIGSERIAL PRIMARY KEY,
    tenant_id         BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id           BIGINT NOT NULL REFERENCES shops(id) ON DELETE CASCADE,
    platform          TEXT NOT NULL CHECK (platform IN ('shoptet', 'shopify', 'web_embed')),
    encrypted_token   BYTEA,
    token_expires_at  TIMESTAMPTZ,
    state             TEXT NOT NULL DEFAULT 'pending_auth'
                      CHECK (state IN ('pending_auth', 'abandoned', 'installed', 'syncing', 'active', 'degraded', 'uninstalled', 'purged')),
    state_version     BIGINT NOT NULL DEFAULT 1,
    state_changed_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    created_at        TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (shop_id, platform)
);

CREATE TABLE products (
    tenant_id       BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id         BIGINT NOT NULL REFERENCES shops(id) ON DELETE CASCADE,
    ext_id          TEXT NOT NULL,
    lang            TEXT NOT NULL,
    title           TEXT NOT NULL,
    url             TEXT NOT NULL,
    image_url       TEXT,
    price_minor     BIGINT NOT NULL,
    was_price_minor BIGINT,
    currency        CHAR(3) NOT NULL,
    in_stock        BOOLEAN NOT NULL DEFAULT TRUE,
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (shop_id, ext_id, lang)
);
CREATE INDEX products_tenant_stock_idx ON products (tenant_id, shop_id, in_stock);

CREATE TABLE placements (
    id          BIGSERIAL PRIMARY KEY,
    tenant_id   BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id     BIGINT NOT NULL REFERENCES shops(id) ON DELETE CASCADE,
    format      TEXT NOT NULL,
    page_types  JSONB NOT NULL DEFAULT '[]'::jsonb,
    anchor      JSONB NOT NULL DEFAULT '{}'::jsonb,
    rules       JSONB NOT NULL DEFAULT '{}'::jsonb,
    active      BOOLEAN NOT NULL DEFAULT TRUE,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE sponsors (
    id              BIGSERIAL PRIMARY KEY,
    tenant_id       BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id         BIGINT NOT NULL REFERENCES shops(id) ON DELETE CASCADE,
    name            TEXT NOT NULL,
    advertiser_name TEXT NOT NULL,
    payer_name      TEXT NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE campaigns (
    id               BIGSERIAL PRIMARY KEY,
    tenant_id        BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id          BIGINT NOT NULL REFERENCES shops(id) ON DELETE CASCADE,
    sponsor_id       BIGINT REFERENCES sponsors(id) ON DELETE SET NULL,
    name             TEXT NOT NULL,
    kind             TEXT NOT NULL CHECK (kind IN ('house', 'sponsor')),
    pricing_model    TEXT NOT NULL CHECK (pricing_model IN ('flat', 'cpm', 'cpc', 'cpa')),
    budget_minor     BIGINT NOT NULL DEFAULT 0,
    currency         CHAR(3) NOT NULL DEFAULT 'CZK',
    time_zone        TEXT NOT NULL DEFAULT 'Europe/Prague',
    starts_at        TIMESTAMPTZ,
    ends_at          TIMESTAMPTZ,
    state            TEXT NOT NULL DEFAULT 'draft',
    state_version    BIGINT NOT NULL DEFAULT 1,
    state_changed_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    created_at       TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE line_items (
    id                 BIGSERIAL PRIMARY KEY,
    tenant_id          BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    campaign_id        BIGINT NOT NULL REFERENCES campaigns(id) ON DELETE CASCADE,
    placement_id       BIGINT NOT NULL REFERENCES placements(id) ON DELETE CASCADE,
    tier               SMALLINT NOT NULL CHECK (tier BETWEEN 1 AND 4),
    weight             INTEGER NOT NULL DEFAULT 100,
    targeting          JSONB NOT NULL DEFAULT '{}'::jsonb,
    frequency_cap      JSONB,
    uses_visitor_data  BOOLEAN NOT NULL DEFAULT FALSE,
    pacing_probability REAL NOT NULL DEFAULT 1.0,
    state              TEXT NOT NULL DEFAULT 'draft',
    state_version      BIGINT NOT NULL DEFAULT 1,
    state_changed_at   TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    created_at         TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE creatives (
    id               BIGSERIAL PRIMARY KEY,
    tenant_id        BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    line_item_id     BIGINT NOT NULL REFERENCES line_items(id) ON DELETE CASCADE,
    kind             TEXT NOT NULL CHECK (kind IN ('banner_image', 'product_rule', 'product_list', 'template')),
    content_hash     TEXT NOT NULL,
    asset_urls       JSONB NOT NULL DEFAULT '{}'::jsonb,
    href             TEXT CHECK (href IS NULL OR href LIKE 'https://%' OR href LIKE '/%'),
    alt_text         TEXT NOT NULL DEFAULT '',
    state            TEXT NOT NULL DEFAULT 'uploaded',
    state_version    BIGINT NOT NULL DEFAULT 1,
    state_changed_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    created_at       TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE publishes (
    id               BIGSERIAL PRIMARY KEY,
    tenant_id        BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id          BIGINT NOT NULL REFERENCES shops(id) ON DELETE CASCADE,
    version          BIGINT NOT NULL,
    setup_json       JSONB NOT NULL,
    state            TEXT NOT NULL DEFAULT 'requested'
                     CHECK (state IN ('requested', 'compiling', 'invalid', 'pushing', 'partially_live', 'live', 'superseded', 'rolled_back', 'failed')),
    state_version    BIGINT NOT NULL DEFAULT 1,
    state_changed_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    created_at       TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (shop_id, version)
);

CREATE TABLE orders (
    id            BIGSERIAL PRIMARY KEY,
    tenant_id     BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id       BIGINT NOT NULL REFERENCES shops(id) ON DELETE CASCADE,
    external_id   TEXT NOT NULL,
    revenue_minor BIGINT NOT NULL,
    currency      CHAR(3) NOT NULL,
    verified      BOOLEAN NOT NULL DEFAULT FALSE,
    ordered_at    TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    created_at    TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (shop_id, external_id)
);

CREATE TABLE billing_ledger (
    id           BIGSERIAL PRIMARY KEY,
    tenant_id    BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id      BIGINT NOT NULL REFERENCES shops(id) ON DELETE CASCADE,
    sponsor_id   BIGINT REFERENCES sponsors(id) ON DELETE RESTRICT,
    entry_type   TEXT NOT NULL CHECK (entry_type IN ('charge', 'credit', 'payment', 'adjustment')),
    amount_minor BIGINT NOT NULL,
    currency     CHAR(3) NOT NULL,
    reference_id TEXT NOT NULL,
    note         TEXT NOT NULL DEFAULT '',
    created_at   TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE usage_snapshots (
    id               BIGSERIAL PRIMARY KEY,
    tenant_id        BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id          BIGINT NOT NULL REFERENCES shops(id) ON DELETE CASCADE,
    sponsor_id       BIGINT NOT NULL REFERENCES sponsors(id) ON DELETE RESTRICT,
    billing_day      DATE NOT NULL,
    valid_renders    BIGINT NOT NULL DEFAULT 0,
    valid_viewables  BIGINT NOT NULL DEFAULT 0,
    confirmed_clicks BIGINT NOT NULL DEFAULT 0,
    spend_minor      BIGINT NOT NULL DEFAULT 0,
    currency         CHAR(3) NOT NULL,
    frozen_at        TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (shop_id, sponsor_id, billing_day)
);

CREATE TABLE audit_log (
    id         BIGSERIAL PRIMARY KEY,
    tenant_id  BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id    BIGINT REFERENCES shops(id) ON DELETE SET NULL,
    actor      TEXT NOT NULL,
    action     TEXT NOT NULL,
    detail     JSONB NOT NULL DEFAULT '{}'::jsonb,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE consent_configs (
    id         BIGSERIAL PRIMARY KEY,
    tenant_id  BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id    BIGINT NOT NULL UNIQUE REFERENCES shops(id) ON DELETE CASCADE,
    mode       TEXT NOT NULL DEFAULT 'aggregate' CHECK (mode IN ('strict', 'aggregate', 'full')),
    adapters   JSONB NOT NULL DEFAULT '["shoptet","gpp","tcf","gcm"]'::jsonb,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE data_requests (
    id           BIGSERIAL PRIMARY KEY,
    tenant_id    BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id      BIGINT REFERENCES shops(id) ON DELETE SET NULL,
    request_type TEXT NOT NULL CHECK (request_type IN ('access', 'export', 'erasure', 'rectification')),
    status       TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'in_progress', 'completed', 'rejected')),
    due_at       TIMESTAMPTZ NOT NULL DEFAULT (NOW() + INTERVAL '30 days'),
    created_at   TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE state_transitions (
    id          BIGSERIAL PRIMARY KEY,
    tenant_id   BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    entity_type TEXT NOT NULL,
    entity_id   TEXT NOT NULL,
    from_state  TEXT NOT NULL,
    to_state    TEXT NOT NULL,
    event       TEXT NOT NULL,
    actor       TEXT NOT NULL,
    reason      TEXT,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
CREATE INDEX state_transitions_entity_idx ON state_transitions (tenant_id, entity_type, entity_id, created_at);

CREATE TABLE outbox (
    id              UUID PRIMARY KEY,
    tenant_id       BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    topic           TEXT NOT NULL,
    idempotency_key TEXT NOT NULL UNIQUE,
    payload         JSONB NOT NULL,
    published_at    TIMESTAMPTZ,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
CREATE INDEX outbox_unpublished_idx ON outbox (created_at) WHERE published_at IS NULL;

-- Enforce Row-Level Security on every tenant-scoped table using app.tenant_id.
DO $$
DECLARE
    tbl TEXT;
    tenant_tables TEXT[] := ARRAY[
        'memberships',
        'shops',
        'shop_domains',
        'connector_installs',
        'products',
        'placements',
        'sponsors',
        'campaigns',
        'line_items',
        'creatives',
        'publishes',
        'orders',
        'billing_ledger',
        'usage_snapshots',
        'audit_log',
        'consent_configs',
        'data_requests',
        'state_transitions',
        'outbox'
    ];
BEGIN
    FOREACH tbl IN ARRAY tenant_tables LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', tbl);
        EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', tbl);
        EXECUTE format(
            'CREATE POLICY %I ON %I USING (tenant_id = NULLIF(current_setting(''app.tenant_id'', true), '''')::BIGINT) WITH CHECK (tenant_id = NULLIF(current_setting(''app.tenant_id'', true), '''')::BIGINT)',
            tbl || '_tenant_isolation',
            tbl
        );
    END LOOP;
END $$;
