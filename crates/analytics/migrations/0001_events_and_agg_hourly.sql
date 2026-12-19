-- Raw events: source of truth for all analytics (docs/ARCHITECTURE.md §8, AD-SERVING.md §2, TRAFFIC-QUALITY.md).
CREATE TABLE IF NOT EXISTS events (
  event_id              UUID,
  event_time            DateTime64(3, 'UTC'),
  client_time           DateTime64(3, 'UTC'),
  tenant_id             UInt64,
  shop_id               UInt64,
  event_type            LowCardinality(String),
  placement_id          UInt64,
  format                LowCardinality(String),
  campaign_id           UInt64,
  line_item_id          UInt64,
  creative_id           UInt64,
  sponsor_id            UInt64,
  product_id            String,
  slot_index            UInt8,
  impression_id         UUID,
  page_type             LowCardinality(String),
  page_path             String,
  device_class          LowCardinality(String),
  viewport_w            UInt16,
  country               LowCardinality(FixedString(2)),
  traffic_source        LowCardinality(String),
  consent_state         LowCardinality(String),
  gdpr_applies          LowCardinality(String),
  consent_string_status LowCardinality(String),
  cmp_id                UInt16,
  personal_data_allowed UInt8,
  visitor_id            Nullable(UUID),
  session_id            Nullable(UUID),
  ivt_flags             UInt32,
  traffic_class         LowCardinality(String),
  decision_source       LowCardinality(String),
  order_id              String,
  revenue_minor         Int64,
  currency              LowCardinality(FixedString(3)),
  verified              UInt8,
  sdk_version           LowCardinality(String),
  setup_version         UInt64,
  creative_hash         String,
  propensity            Float32
)
ENGINE = ReplacingMergeTree
PARTITION BY toYYYYMM(event_time)
ORDER BY (tenant_id, shop_id, toDate(event_time), event_type, placement_id, event_id)
TTL toDateTime(event_time) + INTERVAL 13 MONTH DELETE
SETTINGS non_replicated_deduplication_window = 1000;

-- Hourly aggregates, kept for 5 years (materialized view from events).
CREATE TABLE IF NOT EXISTS agg_hourly (
  hour          DateTime,
  tenant_id     UInt64,
  shop_id       UInt64,
  placement_id  UInt64,
  format        LowCardinality(String),
  campaign_id   UInt64,
  creative_id   UInt64,
  sponsor_id    UInt64,
  product_id    String,
  page_type     LowCardinality(String),
  device_class  LowCardinality(String),
  country       LowCardinality(FixedString(2)),
  consent_state LowCardinality(String),
  ivt           UInt8,
  renders       SimpleAggregateFunction(sum, UInt64),
  viewables     SimpleAggregateFunction(sum, UInt64),
  clicks        SimpleAggregateFunction(sum, UInt64),
  add_to_carts  SimpleAggregateFunction(sum, UInt64),
  visitors      AggregateFunction(uniq, Nullable(UUID))
)
ENGINE = AggregatingMergeTree
PARTITION BY toYYYYMM(hour)
ORDER BY (tenant_id, shop_id, hour, placement_id, campaign_id, creative_id, product_id, page_type, device_class, country, consent_state, ivt)
TTL hour + INTERVAL 5 YEAR DELETE;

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
  toUInt8(traffic_class IN ('givt', 'sivt')) AS ivt,
  sum(toUInt64(event_type = 'render')) AS renders,
  sum(toUInt64(event_type = 'viewable')) AS viewables,
  sum(toUInt64(event_type = 'click')) AS clicks,
  sum(toUInt64(event_type = 'add_to_cart')) AS add_to_carts,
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
