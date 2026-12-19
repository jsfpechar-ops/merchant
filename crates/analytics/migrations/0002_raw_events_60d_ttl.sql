-- Tighten raw events SSD retention to 60 days while preserving agg_hourly for 5 years.
-- Long-term raw event replay uses the hourly Zstd Parquet archives.
ALTER TABLE events
    MODIFY TTL toDateTime(event_time) + INTERVAL 60 DAY DELETE;
