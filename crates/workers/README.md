# sc-workers

Background control-plane worker (`docs/ARCHITECTURE.md` §3): it publishes storefront setup
documents, paces guaranteed line items, attributes verified orders, closes billing days and drains
the transactional outbox.

## Loops

| Loop | Interval | What it does |
|---|---|---|
| Outbox dispatcher | `OUTBOX_INTERVAL_SECS` (default 1 s) | Claims `outbox` rows with `FOR UPDATE SKIP LOCKED`, publishes them to JetStream with `Nats-Msg-Id = idempotency_key`, marks them published only after the JetStream ack |
| Publish consumer | continuous | Durable pull consumer on `publishes.v1.requested`; each message drives `compile_and_publish` |
| Pacing | `PACING_INTERVAL_SECS` (default 60 s) | Reads delivered renders from ClickHouse `agg_hourly` for `Live` guaranteed (`tier = 2`) line items, recomputes the probability and requests a debounced publish (`PUBLISH_DEBOUNCE = 2s`) |
| Catalog drift | `CATALOG_DRIFT_INTERVAL_SECS` (default 60 s) | Asks `sc_due_catalog_feeds` for shops whose feed is unsynced or older than `NIGHTLY_FEED_SYNC_INTERVAL` (24 h), staggered by `shop_id % 240` minutes past 01:00 shop-local time, syncs through the platform `CatalogSource` outside any Postgres transaction and republishes only when an advertised SKU changed |
| Attribution | `ATTRIBUTION_INTERVAL_SECS` (default 60 s) | Claims verified orders that still need attribution through `sc_pending_orders_for_attribution`, writes `attributed_orders` rows for the `click_7d` / `view_1d` models before moving the order's state (never holding a Postgres transaction across a ClickHouse call), reverses an attributed order into a higher-`version` `reversed = 1` row, and expires an order once the 7-day window closes with no match |
| Billing close | `BILLING_INTERVAL_SECS` (default 3600 s) | Immutable daily `usage_snapshots` + `billing_ledger` close from ClickHouse `events FINAL`, billing strictly `traffic_class = 'valid'` (never `suspect`); a shop-day is due at `local midnight + BILLING_DAY_CLOSE_DELAY` (06:00 shop-local) and costs exactly one ClickHouse query, however many sponsors it has. Usage is split per campaign and priced at each campaign's own `unit_rate_minor` (`0008_`), discovered across tenants through `sc_billing_close_targets()` — never from configuration. Each campaign is capped at its own `budget_minor` less its own earlier `campaign_usage_snapshots` billed gross (`0024_`); the per-campaign rows and the sponsor-day rollup commit together in `freeze_sponsor_day_with_campaigns`, budgets are never pooled, and a day whose cap is spent keeps its delivery counters at `billed_gross_minor = 0`. Each billed campaign gets its own `billing_ledger` charge (`campaign_id`, `billing_day`) in the same transaction. Late SIVT credits are per campaign: a finding is priced at that campaign's rate and capped at its own `billed_gross_minor`, with a campaign-scoped reference written once. Legacy sponsor-day rows without campaign detail keep the sponsor-level credit capped at the frozen spend. After each close and each late-IVT credit pass, and on every billing tick over the last `SPEND_SYNC_LOOKBACK_DAYS` (14) days, the affected shops' campaign-day spend is re-synced into ClickHouse `billing_spend_daily` (brief `13c`); a failed sync is logged and retried on the next tick |

## Outbox coalescing (brief `04b`)

`dispatch_outbox_once` claims rows through `sc_claim_outbox_rows`, which evaluates both debounce
deadlines in Postgres (`FOR UPDATE SKIP LOCKED`), so a worker restart loses no timer:

| Topic | Due after | What happens |
|---|---|---|
| `publishes.v1.requested` | `PUBLISH_DEBOUNCE` (2 s) | Published to JetStream; any waiting `catalog.v1.dirty` row for the same `(tenant_id, shop_id)` is marked published, so a manual edit preempts a stock timer |
| `catalog.v1.dirty` | `CATALOG_BURST_DEBOUNCE` (30 s) | **Never** published to JetStream: one coalesced batch per shop becomes a `publishes::request_publish_in_tx` call inside the same claim transaction and every absorbed row is marked published |

`compile_setup_with_catalog` excludes `in_stock = FALSE` products, packs `n + PLACEMENT_BACKUP_PRODUCTS`
(`n + 2`) backups per product slot with integer minor-unit prices, and `compile_and_publish` syncs
`advertised_products` for every primary and backup SKU before the CDN push. A `product_list`
creative with an explicit `asset_urls.product_ids` list gets exactly those SKUs in the merchant's
order; only a `product_rule` without the list falls back to the ranked in-stock catalogue.

## Publish state machine

`compile_and_publish` follows `docs/RUNTIME-PROTOCOL.md` §5.3 exactly:

1. `requested → compiling` (optimistic lock on `state_version`).
2. Load the shop, active placements, `Live` campaigns, `Approved`/`InUse` creatives and sponsors
   inside `sc_db::begin_tenant_tx`.
3. Compile `schema: 3` setup JSON (`valid_until = now + 24h`).
4. Validate: safe `https:`/relative hrefs, sponsor `advertiser` + `paid_by`, live House fallback per
   placement, ≤ 256 KiB. Failure → `compiling → invalid` with the reason in `state_transitions`;
   **nothing is written to the CDN**.
5. `compiling → pushing`.
6. Write `/s/{shop}.json` atomically (`.tmp` → `sync_all` → `rename`), **verify it is readable and
   carries the expected version**, and only then write `/v/{shop}.json`.
7. `pushing → live` and supersede the previous `live` publish. Transient failures go
   `pushing → partially_live → pushing` with exponential backoff (3 attempts) and end in `failed`,
   leaving the previous live setup intact.

## Configuration

`DATABASE_URL`, `CLICKHOUSE_*`, `NATS_URL`, `CDN_DIR` (default `./data/cdn`),
`WORKER_EVENTS_STREAM` (default `WORKER_EVENTS_V1`), `PACING_INTERVAL_SECS`,
`OUTBOX_INTERVAL_SECS`, `COLLECTOR_PUBLIC_URL`. See `.env.example`.

## How to run

```sh
DATABASE_URL=postgres://merchant:merchant@127.0.0.1:5432/merchant \
CDN_DIR=./data/cdn \
cargo run -p sc-workers
```

The same daemon runs through the single `merchant` binary, with an identical startup path:

```sh
cargo run -p merchant -- serve --role workers
```

`replay-ivt` is not exposed by `merchant`; run it through `sc-workers replay-ivt --days <N>`.

## How to test

```sh
cargo test -p sc-workers
# live Postgres + ClickHouse + NATS (CI `integration` job)
DATABASE_URL=... NATS_URL=... CLICKHOUSE_URL=... cargo test -p sc-workers -- --ignored
```
