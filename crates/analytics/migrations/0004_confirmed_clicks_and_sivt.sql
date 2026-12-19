CREATE TABLE IF NOT EXISTS confirmed_clicks (
    tenant_id        UInt64,
    shop_id          UInt64,
    sponsor_id       UInt64,
    campaign_id      UInt64,
    impression_id    UUID,
    click_event_id   UUID,
    click_time       DateTime64(3, 'UTC'),
    landing_time     DateTime64(3, 'UTC'),
    confirm_delay_ms UInt32
) ENGINE = ReplacingMergeTree
PARTITION BY toYYYYMM(click_time)
ORDER BY (tenant_id, shop_id, impression_id);

-- Append-only SIVT overlay: raw `events` are never mutated. Billing and reporting join against
-- `sivt_labels FINAL` on `(tenant_id, shop_id, event_id)`.
CREATE TABLE IF NOT EXISTS sivt_labels (
    tenant_id     UInt64,
    shop_id       UInt64,
    event_id      UUID,
    event_time    DateTime64(3, 'UTC'),
    sivt_reason   LowCardinality(String), -- 'fast_click' | 'repeat_impression' | 'honeypot' | 'ctr_outlier' | 'cluster' | 'stale_verified'
    rule_version  UInt32,
    labelled_at   DateTime64(3, 'UTC') DEFAULT now64(3)
) ENGINE = ReplacingMergeTree(labelled_at)
PARTITION BY toYYYYMM(event_time)
ORDER BY (tenant_id, shop_id, event_id);
