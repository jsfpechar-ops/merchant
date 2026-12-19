-- Step 4f: verified-order attribution rows (one per order per model) and the ADR-0001 aggregate
-- extension. `ReplacingMergeTree(version)` keyed on `(tenant_id, shop_id, order_id, model)` makes
-- attribution at-most-once per model: a reversal is the same key with a higher `version` and
-- `reversed = 1`, so `attributed_orders FINAL` never shows two rows for one model.
CREATE TABLE IF NOT EXISTS attributed_orders (
    tenant_id        UInt64,
    shop_id          UInt64,
    order_id         String,
    model            LowCardinality(String), -- 'click_7d' | 'view_1d'
    match_kind       LowCardinality(String), -- 'same_product' | 'halo'
    campaign_id      UInt64,
    line_item_id     UInt64,
    creative_id      UInt64,
    sponsor_id       UInt64,
    product_id       String,
    impression_id    UUID,
    ordered_at       DateTime64(3, 'UTC'),
    revenue_minor    Int64,
    currency         LowCardinality(String),
    reversed         UInt8 DEFAULT 0,
    version          UInt64
) ENGINE = ReplacingMergeTree(version)
PARTITION BY toYYYYMM(ordered_at)
ORDER BY (tenant_id, shop_id, order_id, model);

ALTER TABLE agg_hourly
    ADD COLUMN IF NOT EXISTS requests UInt64 DEFAULT 0,
    ADD COLUMN IF NOT EXISTS sdk_errors UInt64 DEFAULT 0,
    ADD COLUMN IF NOT EXISTS traffic_class LowCardinality(String) DEFAULT 'valid';
