# sc-analytics

ClickHouse client, typed event row mapping, versioned schema migrations (`events`, `agg_hourly`, `agg_hourly_mv`, and `billing_spend_daily`), and query helpers for `merchant`.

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

## Verified billing spend (brief `11b`)

Migration `0006_` adds `billing_spend_daily`, a `ReplacingMergeTree(version)` table at campaign-day
grain. The billing worker writes frozen gross and append-only credit totals as integer minor units;
because Postgres stores sponsor-day totals, deterministic pro-rata rate weights allocate those exact
totals across campaign rows. `net_spend_minor` is always `greatest(0, gross_minor - credits_minor)`, and a newer version replaces
the earlier row under `FINAL`. Spend, CPM, CPC, CPA and ROAS reports pre-aggregate this table before
joining activity, with an independent mandatory `tenant_id = ?` predicate in each subquery. Only
`day`, `shop_id`, `sponsor_id` and `campaign_id` are compatible spend dimensions; finer dimensions
and filters return `CompileError::UnsupportedDimensionForMetric` rather than duplicating spend.
Zero spend produces zero cost metrics and `roas = 0.0`.

The ignored tests in `tests/billing_spend.rs` verify replacement, late credits, cross-tenant
isolation, zero-spend honesty and nonzero cost formulas against a migrated live ClickHouse:

```sh
cargo test -p sc-analytics --test billing_spend -- --ignored --test-threads=1
```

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
