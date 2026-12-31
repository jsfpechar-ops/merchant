# sc-collector

Stateless HTTP event intake service (`POST /v1/e`, `/healthz`, `/readyz`).

- Accepts `text/plain` JSON batches (max 16 KiB, max 100 events) with strict `deny_unknown_fields` validation
- Enriches events with server UTC time, `device_class`, coarse country (`CF-IPCountry`), and General-IVT labels from hot-reloaded data files (`IVT_LIST_RELOAD_INTERVAL`; never stores IP addresses; labels and never drops)
- Publishes to NATS JetStream subject `events.v1.<shop_id>`
- Spools batches atomically to `SPOOL_DIR` (bounded by `MAX_SPOOL_BYTES`, shedding oldest files first) when NATS is unavailable and drains automatically upon recovery

## How to run

```sh
NATS_URL=nats://127.0.0.1:4222 COLLECTOR_ADDR=127.0.0.1:8081 SPOOL_DIR=./data/spool \
  cargo run -p sc-collector
```

The same role runs through the single `merchant` binary, with an identical startup path:

```sh
cargo run -p merchant -- serve --role collector
```

## How to test

```sh
cargo test -p sc-collector
```
