-- Step 4f: verified order line items and attribution lifecycle on `orders`.
-- Additive-only migration (expand -> migrate -> contract).
ALTER TABLE orders
    ADD COLUMN IF NOT EXISTS items_json       JSONB NOT NULL DEFAULT '[]'::jsonb,
    ADD COLUMN IF NOT EXISTS state            TEXT NOT NULL DEFAULT 'open'
        CHECK (state IN ('open', 'attributed', 'expired', 'reversed')),
    ADD COLUMN IF NOT EXISTS state_version    BIGINT NOT NULL DEFAULT 1,
    ADD COLUMN IF NOT EXISTS state_changed_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    ADD COLUMN IF NOT EXISTS reversed_at      TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS attribution_pending BOOLEAN NOT NULL DEFAULT TRUE;

CREATE INDEX IF NOT EXISTS orders_attribution_pending_idx
    ON orders (ordered_at)
    WHERE verified = TRUE AND attribution_pending = TRUE;

-- Cross-tenant helper for `sc-workers` under FORCE ROW LEVEL SECURITY.
CREATE OR REPLACE FUNCTION sc_pending_orders_for_attribution(p_limit INTEGER)
RETURNS TABLE (
    id            BIGINT,
    tenant_id     BIGINT,
    shop_id       BIGINT,
    external_id   TEXT,
    revenue_minor BIGINT,
    currency      CHAR(3),
    items_json    JSONB,
    ordered_at    TIMESTAMPTZ,
    state         TEXT,
    state_version BIGINT,
    reversed_at   TIMESTAMPTZ
)
LANGUAGE sql
STABLE
SECURITY DEFINER
SET search_path = public, pg_temp
AS $$
    SELECT o.id, o.tenant_id, o.shop_id, o.external_id, o.revenue_minor, o.currency,
           o.items_json, o.ordered_at, o.state, o.state_version, o.reversed_at
    FROM orders o
    WHERE o.verified = TRUE
      AND o.attribution_pending = TRUE
    ORDER BY o.ordered_at ASC
    LIMIT GREATEST(LEAST(COALESCE(p_limit, 1), 500), 1);
$$;

REVOKE ALL ON FUNCTION sc_pending_orders_for_attribution(INTEGER) FROM PUBLIC;
