CREATE TABLE merchant_subscriptions (
    id                      BIGSERIAL PRIMARY KEY,
    tenant_id               BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    provider                TEXT NOT NULL CHECK (provider IN ('stripe', 'shoptet', 'shopify')),
    external_customer_id    TEXT,
    external_subscription_id TEXT,
    plan_code               TEXT NOT NULL,
    status                  TEXT NOT NULL CHECK (status IN ('trialing', 'active', 'past_due', 'canceled')),
    current_period_end      TIMESTAMPTZ,
    updated_at              TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (tenant_id, provider)
);

CREATE INDEX merchant_subscriptions_customer_lookup
    ON merchant_subscriptions (provider, external_customer_id)
    WHERE external_customer_id IS NOT NULL;
CREATE INDEX merchant_subscriptions_subscription_lookup
    ON merchant_subscriptions (provider, external_subscription_id)
    WHERE external_subscription_id IS NOT NULL;

ALTER TABLE merchant_subscriptions ENABLE ROW LEVEL SECURITY;
ALTER TABLE merchant_subscriptions FORCE ROW LEVEL SECURITY;
CREATE POLICY merchant_subscriptions_tenant_isolation ON merchant_subscriptions
    USING (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::BIGINT)
    WITH CHECK (tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::BIGINT);

CREATE OR REPLACE FUNCTION sc_resolve_stripe_subscription(
    p_external_customer_id TEXT,
    p_external_subscription_id TEXT
)
RETURNS TABLE (
    id                      BIGINT,
    tenant_id               BIGINT,
    provider                TEXT,
    external_customer_id    TEXT,
    external_subscription_id TEXT,
    plan_code               TEXT,
    status                  TEXT,
    current_period_end      TIMESTAMPTZ,
    updated_at              TIMESTAMPTZ
)
LANGUAGE sql
STABLE
SECURITY DEFINER
SET search_path = public, pg_temp
AS $$
    SELECT ms.id,
           ms.tenant_id,
           ms.provider,
           ms.external_customer_id,
           ms.external_subscription_id,
           ms.plan_code,
           ms.status,
           ms.current_period_end,
           ms.updated_at
    FROM merchant_subscriptions ms
    WHERE ms.provider = 'stripe'
      AND (p_external_customer_id IS NOT NULL OR p_external_subscription_id IS NOT NULL)
      AND (p_external_customer_id IS NULL OR ms.external_customer_id = p_external_customer_id)
      AND (p_external_subscription_id IS NULL OR ms.external_subscription_id = p_external_subscription_id);
$$;

REVOKE ALL ON FUNCTION sc_resolve_stripe_subscription(TEXT, TEXT) FROM PUBLIC;

DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'sc_app') THEN
        GRANT EXECUTE ON FUNCTION sc_resolve_stripe_subscription(TEXT, TEXT) TO sc_app;
    END IF;
END
$$;
