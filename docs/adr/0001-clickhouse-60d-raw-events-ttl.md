# ADR-0001: 60-Day Raw ClickHouse `events` TTL With 5-Year `agg_hourly` and Parquet Replay Archive

- **Status:** Accepted (December 2026)
- **Context:** Brief `01b` ([#30](https://github.com/jsfpechar-ops/merchant/pull/30)) applied ClickHouse migration `crates/analytics/migrations/0002_raw_events_60d_ttl.sql`, tightening `events` TTL from 13 months to 60 days.
- **Supersedes:** Raw `events` 13-month SSD retention in `docs/ARCHITECTURE.md` §1 and §8.

## Context

`AGENTS.md` §4 requires **labelling invalid traffic and never dropping it** so merchants and sponsors can audit GIVT/SIVT filtering and false positives. At Stage 1–2 volumes (hundreds of millions to ~2.4 billion events/month), retaining 13 months of raw unaggregated events (including high-volume bot/crawler traffic) on NVMe SSD inside ClickHouse `events` consumes ~1–2 TB of hot disk for data that is rarely queried row-by-row after 30–60 days.

Meanwhile, `sc-event-sink` already writes every raw event to hourly Zstd-compressed Parquet archives (`crates/event-sink/src/archive.rs`, backed up to Cloudflare R2), and ClickHouse maintains materialized hourly rollups in `agg_hourly` for **5 years**.

## Decision

1. **Keep the 60-day TTL on ClickHouse `events`** (`ALTER TABLE events MODIFY TTL toDateTime(event_time) + INTERVAL 60 DAY DELETE`, merged in `0002_raw_events_60d_ttl.sql`).
2. **Keep the 5-year TTL on ClickHouse `agg_hourly`** as the fast reporting backing table for long-horizon dashboards and custom reports (up to `MAX_SPAN_DAYS = 400` in `crates/analytics/src/compiler.rs`).
3. **Keep hourly Zstd Parquet archives** as the immutable raw event archive for disaster recovery, historical SIVT rule replay, and compliance audits beyond 60 days.
4. **Queue a follow-up additive ClickHouse migration (`0003_`)** extending `agg_hourly` and `agg_hourly_mv` with `requests` (`SimpleAggregateFunction(sum, UInt64)`), `sdk_errors` (`SimpleAggregateFunction(sum, UInt64)`), and `traffic_class` (`LowCardinality(String)`) so `StandardReport::ByPlacement` and `StandardReport::DataQuality` route to `agg_hourly` and remain complete across full 400-day spans without scanning raw `events`.

## Consequences

- **Positive:** Cuts Stage 1–2 ClickHouse NVMe SSD footprint by ~6.5× while preserving 100% of raw GIVT/SIVT events for 60 days hot (covering daily billing close, 30-day rule-replay checks in `docs/TRAFFIC-QUALITY.md`, and sponsor invoice disputes) plus indefinite Parquet replay in R2.
- **Trade-off / Temporary Limitation:** Until the queued `0003_` `agg_hourly` extension merges, `StandardReport::ByPlacement` (`requests`, `sdk_errors`) and `StandardReport::DataQuality` (`traffic_class`) query `events FINAL` and therefore only return data within the trailing 60 days.
- **No billing impact:** Daily `usage_snapshots` (`crates/workers/src/billing.rs`, Brief `03e`) close `billing_day` after `local_day_end + 6h`, well inside the 60-day hot window.
