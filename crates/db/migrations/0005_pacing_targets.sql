-- Step 3 (Dashboard + Analytics v1): the pacing worker runs across every tenant at once.
--
-- `line_items`, `campaigns`, `placements` and `shops` all keep FORCE ROW LEVEL SECURITY, so a
-- background worker with no tenant context would see nothing. This SECURITY DEFINER function
-- exposes only the exact columns the pacing loop needs for servable guaranteed line items, so
-- the worker never reads another tenant's raw rows.
CREATE OR REPLACE FUNCTION sc_pacing_targets()
RETURNS TABLE (
    tenant_id    BIGINT,
    line_item_id BIGINT,
    campaign_id  BIGINT,
    placement_id BIGINT,
    shop_id      BIGINT,
    current_p    REAL,
    overall_goal BIGINT,
    starts_at    TIMESTAMPTZ,
    ends_at      TIMESTAMPTZ
)
LANGUAGE sql
STABLE
SECURITY DEFINER
SET search_path = public, pg_temp
AS $$
    SELECT li.tenant_id,
           li.id,
           li.campaign_id,
           li.placement_id,
           p.shop_id,
           li.pacing_probability,
           c.overall_goal,
           c.starts_at,
           c.ends_at
    FROM line_items li
    JOIN campaigns c ON c.id = li.campaign_id AND c.tenant_id = li.tenant_id
    JOIN placements p ON p.id = li.placement_id AND p.tenant_id = li.tenant_id
    WHERE c.state = 'live'
      AND c.paced
      AND c.overall_goal IS NOT NULL
      AND c.overall_goal > 0
      AND li.tier = 2
      AND li.state NOT IN ('paused', 'exhausted', 'archived', 'retired')
    ORDER BY li.tenant_id, li.id;
$$;

REVOKE ALL ON FUNCTION sc_pacing_targets() FROM PUBLIC;
