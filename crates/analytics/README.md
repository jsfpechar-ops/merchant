# sc-analytics

ClickHouse client, typed event row mapping, versioned schema migrations (`events`, `agg_hourly`, and `agg_hourly_mv`), and query helpers for `merchant`.

## Attribution (`0003_`, brief `04f`)

`attribution.rs` joins verified orders to **confirmed** clicks inside `CLICK_ATTRIBUTION_WINDOW`
(7 days) and consented viewables inside `VIEW_ATTRIBUTION_WINDOW` (1 day), and writes
`attributed_orders` — `ReplacingMergeTree(version)` ordered by
`(tenant_id, shop_id, order_id, model)` — so each order is attributed at most once per model and a
reversal is the same key with `reversed = 1` and a higher `version`. Clicks must be
`traffic_class = 'valid'` with the stale-delivery bit clear **and** landing-confirmed within 60 s;
viewables need `personal_data_allowed = 1` and a non-nil `visitor_id`. The matching rules
(`select_click_match`, `select_view_match`, `attribution_rows`, `reversal_rows`) are pure functions
with unit tests, so IVT exclusion, the window boundary and same-product vs. halo are verified
without a database. Migration `0003_` also extends `agg_hourly` with `requests`, `sdk_errors` and
`traffic_class` per ADR-0001.

## Billed spend (brief `13c`)

Migration `0006_billing_spend_daily.sql` adds `billing_spend_daily`, a `ReplacingMergeTree(version)` keyed on `(tenant_id, shop_id, campaign_id, billing_day)`. The workers write one row per frozen campaign-day from Postgres: `gross_minor` is the exact `campaign_usage_snapshots.billed_gross_minor`, `credits_minor` is the campaign's late-IVT credits, and `net_spend_minor = max(gross - credits, 0)`. The version is the Postgres `updated_at_ms`, so a late credit supersedes the earlier row. No pro-rata allocation is used anywhere. The `spend_minor`, `cpm_minor`, `cpc_minor`, `cpa_minor` and `roas` metrics read this table through a `LEFT JOIN` against `events FINAL`, so a day that has not closed yet reports `NULL`, never zero. The denominators (viewables, confirmed clicks, orders, revenue) still come from `events`.

## Parquet disaster-recovery replay (brief `07a`)

`replay.rs` reads the hourly Parquet archive written by `sc-event-sink` and rebuilds ClickHouse `events`. Columns are decoded by name into `sc_core::event::Event`, and the enum columns use the same snake_case names as the `as_str()` helpers. Inserts go in chunks of `--batch-size` rows (default 10,000) with a deduplication token derived from the file's path relative to the archive root, the chunk index and the batch size. `events` is a `ReplacingMergeTree` keyed on `event_id`, so a second replay of the same archive leaves `uniqExact(event_id)` unchanged.

```sh
cargo run -p sc-analytics --bin sc-replay-parquet -- --archive-dir ./data/archive --batch-size 10000
```

The round-trip test (archive → Parquet → decoded `Event`s, field for field) lives in `crates/event-sink/src/archive.rs`, next to the writer, because `sc-event-sink` depends on this crate. Its ignored live test runs the replay twice against ClickHouse.

## How to run migrations

```sh
CLICKHOUSE_URL=http://127.0.0.1:8123 \
CLICKHOUSE_DATABASE=merchant \
CLICKHOUSE_USER=merchant \
CLICKHOUSE_PASSWORD=merchant \
  cargo run -p merchant -- migrate ch
```

`sc-migrate-ch` runs the same `run_migrations_from_env` function and stays available for existing
deploy jobs.

## How to test

```sh
cargo test -p sc-analytics
```
