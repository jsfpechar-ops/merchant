# decision-load

Latency load generator for `sc-decision` (`POST /v1/decide`). Every request carries a fresh consented visitor, so frequency caps and holdout bucketing run their full Valkey path. The output reports throughput, status counts and p50/p95/p99 latency in milliseconds.

## How to run

Start the decision service with Valkey running (`make up`, then `cargo run -p sc-decision`), then:

```sh
cargo run --release -p decision-load -- \
  --url http://127.0.0.1:8082/v1/decide \
  --requests 10000 \
  --concurrency 16 \
  --tenant-id 10 --shop-id 20 --placement-id 1
```

Flags: `--url`, `--requests` (default `10000`), `--concurrency` (default `16`), `--tenant-id`, `--shop-id`, `--placement-id`. The placement must exist in the catalog loaded by `DECISION_CATALOG_PATH`, otherwise every request reports `404`.

## How to test

```sh
cargo test -p decision-load
```
