# sc-event-sink

Durable NATS JetStream consumer that batches enriched events (up to 10,000 events or 2 seconds, whichever comes first), filters intra-batch and cross-batch duplicate `event_id`s through a bounded FIFO dedup ring (`SINK_DEDUP_RING_CAPACITY`), writes surviving events to ClickHouse (`events`) with insert deduplication, archives hourly Zstd-compressed Parquet files to `ARCHIVE_DIR` (with optional age-based pruning via `ARCHIVE_PRUNE_ENABLED=1`), commits seen `event_id`s, and acks JetStream messages only after persistence succeeds.

## How to run

```sh
NATS_URL=nats://127.0.0.1:4222 \
CLICKHOUSE_URL=http://127.0.0.1:8123 \
CLICKHOUSE_DATABASE=merchant \
ARCHIVE_DIR=./data/archive \
  cargo run -p sc-event-sink
```

The same role runs through the single `merchant` binary, with an identical startup path:

```sh
cargo run -p merchant -- serve --role event-sink
```

## How to test

```sh
cargo test -p sc-event-sink
```
