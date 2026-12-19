# collector-load

Synthetic load generator and deduplication verifier for `sc-collector` (`POST /v1/e`).

Sends batched `text/plain` JSON event payloads concurrently, optionally injecting a configurable duplicate rate (e.g. `0.05` = 5% of events sent twice with identical `event_id`s), and prints sustained requests/s, events/s, and p50/p95/p99 latency.

## How to run

Start the local stack and pipeline first:

```sh
make up
make migrate
make run-all
```

Then run a 10,000-event load + 5% duplicate test:

```sh
cargo run --release -p collector-load -- \
  --url http://127.0.0.1:8081/v1/e \
  --events 10000 \
  --batch-size 20 \
  --concurrency 16 \
  --duplicate-rate 0.05
```

## How to test

```sh
cargo test -p collector-load
```
