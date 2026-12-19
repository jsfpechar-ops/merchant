-- GAP-46: on an `AggregatingMergeTree`, a plain `UInt64` column is never summed during a
-- background merge (ClickHouse keeps one arbitrary row's value), and `traffic_class` is not part of
-- `agg_hourly`'s `ORDER BY` key, so every `ivt = 1` class collapsed into one arbitrary row.
-- `requests` and `sdk_errors` become `SimpleAggregateFunction(sum, UInt64)` so merges sum them, and
-- `ivt` is derived from `traffic_class != 'valid'` so `suspect` and `stale` are excluded too.
-- `traffic_class` deliberately stays a raw-`events` dimension: it is absent from this table's key.
DROP VIEW IF EXISTS agg_hourly_mv;

ALTER TABLE agg_hourly
    MODIFY COLUMN requests SimpleAggregateFunction(sum, UInt64) DEFAULT 0,
    MODIFY COLUMN sdk_errors SimpleAggregateFunction(sum, UInt64) DEFAULT 0;

CREATE MATERIALIZED VIEW IF NOT EXISTS agg_hourly_mv TO agg_hourly AS
SELECT
  toStartOfHour(event_time) AS hour,
  tenant_id,
  shop_id,
  placement_id,
  format,
  campaign_id,
  creative_id,
  sponsor_id,
  product_id,
  page_type,
  device_class,
  country,
  consent_state,
  toUInt8(traffic_class != 'valid') AS ivt,
  sum(toUInt64(event_type = 'render')) AS renders,
  sum(toUInt64(event_type = 'viewable')) AS viewables,
  sum(toUInt64(event_type = 'click')) AS clicks,
  sum(toUInt64(event_type = 'add_to_cart')) AS add_to_carts,
  sum(toUInt64(event_type = 'request')) AS requests,
  sum(toUInt64(event_type = 'error')) AS sdk_errors,
  uniqState(visitor_id) AS visitors
FROM events
GROUP BY
  hour,
  tenant_id,
  shop_id,
  placement_id,
  format,
  campaign_id,
  creative_id,
  sponsor_id,
  product_id,
  page_type,
  device_class,
  country,
  consent_state,
  ivt;
