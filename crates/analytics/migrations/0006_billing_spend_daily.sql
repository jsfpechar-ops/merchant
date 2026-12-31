-- Verified campaign-day spend synced from immutable Postgres campaign_usage_snapshots
-- and append-only campaign-level billing_ledger credits.
CREATE TABLE IF NOT EXISTS billing_spend_daily (
    tenant_id       UInt64,
    shop_id         UInt64,
    sponsor_id      UInt64,
    campaign_id     UInt64,
    billing_day     Date,
    currency        LowCardinality(FixedString(3)),
    gross_minor     Int64,
    credits_minor   Int64,
    net_spend_minor Int64,
    version         UInt64
)
ENGINE = ReplacingMergeTree(version)
PARTITION BY toYYYYMM(billing_day)
ORDER BY (tenant_id, shop_id, campaign_id, billing_day);
