# Prompt for the coding AI — Step 1: Foundation

*Paste everything below the line into Cursor / Claude Code / Codex, opened on the `merchant` repository.*

---

You are the senior Rust engineer on **merchant**, an on-site ad and merchandising platform for small e-shops (Shoptet first, then Shopify, then any website). Work in this repository only.

## Read first (they are the source of truth, in this order)

1. `AGENTS.md`: coding rules. Follow them strictly.
2. `docs/ARCHITECTURE.md`: architecture v2. Especially §0 (decisions), §2–3 (components), §5 (event schema), §8 (ClickHouse and Postgres schemas), §10 (observability), §14 (repo layout) and §15 (build order).
3. `docs/AD-SERVING.md`: ad-serving and consent rules. You only need the parts that affect the event schema for now.
4. `docs/PLAN.md`: business context. Skim it.

If the docs contradict each other, `ARCHITECTURE.md` wins. If something is unclear or seems wrong, **stop and write the question in the PR description** instead of guessing.

## Your task: build-order step 1, "Foundation"

The current code is a v1 scaffold (SQLite, a single `sc-server` binary with a `/e` counter endpoint). Migrate it to the v2 foundation:

1. **Workspace layout** as in `ARCHITECTURE.md` §14:
   - Create the crates `core`, `api`, `collector`, `event-sink`, `workers`, `db`, `analytics`, `telemetry`, `shoptet`, `shopify`, `web-embed`.
   - Leave `decision` out for now.
   - Remove `crates/server` and the SQLite code once their replacements exist. Keep `bench/`, but move the SQLite benchmarks to `bench/legacy-sqlite/` with a note that they informed v1 only.
2. **Local development stack:** `deploy/dev/docker-compose.yml` with Postgres 17, ClickHouse (current stable), NATS with JetStream, and `grafana/otel-lgtm` (Grafana + Loki + Tempo + Prometheus in one container). Add a `Makefile` or `justfile` with `up`, `down`, `migrate`, `test`, `run-all`.
3. **Event schema** in `crates/core`:
   - A versioned `Event` type covering every field in `ARCHITECTURE.md` §5 and §8, with Rust enums for `event_type`, `format`, `consent_state`, `device_class`, `page_type` and `decision_source`.
   - Consent reporting fields from `AD-SERVING.md` §2: `gdpr_applies`, `consent_string_status`, `cmp_id`, `personal_data_allowed`.
   - `serde` with `#[serde(deny_unknown_fields)]` on the incoming batch type.
   - Unit tests for validation: size limits, unknown fields, missing IDs, the visitor ID only allowed when consent permits.
4. **`collector`** (Axum):
   - `POST /v1/e` accepts a `text/plain` JSON batch (max 16 KB, max 100 events).
   - Validates, sets server time, derives `device_class` and `country` (country from Cloudflare's `CF-IPCountry` header; **never store the IP**).
   - Applies basic general-IVT labels (a known-bot user-agent list as data, plus a data-centre ASN list as data). It **labels and never drops**.
   - Publishes to the NATS JetStream subject `events.v1.<shop_id>`. If NATS is unavailable, it spools to local disk and drains on recovery.
   - Returns `204`, `400` (never retry) or `413`.
   - Has `/healthz` and `/readyz`.
5. **`event-sink`**:
   - A durable JetStream consumer that batches by 10,000 events or 2 seconds, whichever comes first.
   - Inserts into ClickHouse with the official `clickhouse` crate.
   - De-duplicates on `event_id` through `ReplacingMergeTree`, plus an insert de-duplication token.
   - Writes hourly Parquet files to `./data/archive/` locally; an R2/S3 target comes through config later.
   - Acks only after a successful insert.
6. **Schemas and migrations:**
   - ClickHouse: create `events` and `agg_hourly` (plus the materialized view feeding it) **exactly as in `ARCHITECTURE.md` §8**, as versioned migration files under `crates/analytics/migrations/` with a small migration runner.
   - Postgres: SQLx migrations under `crates/db/migrations/` for the tables listed in §8 (orgs, users, memberships, shops, shop_domains, connector_installs, products, placements, campaigns, line_items, creatives, sponsors, publishes, orders, billing_ledger, usage_snapshots, audit_log, consent_configs, data_requests).
   - Every tenant-scoped Postgres table has `tenant_id` and **row-level security** keyed on `current_setting('app.tenant_id')`.
   - Money is stored as integer minor units plus a currency code.
7. **`telemetry` crate:** one `init()` used by every binary.
   - `tracing` plus OpenTelemetry OTLP export (traces, metrics, logs) to the LGTM container.
   - The `sentry` crate, enabled only when `SENTRY_DSN` is set.
   - Standard metrics: request count and latency histogram per route, NATS publish errors, consumer lag, ClickHouse insert latency and batch size, spool size.
8. **Grafana as code:** `deploy/grafana/dashboards/pipeline.json` (requests/s, p99 latency, rejected events by reason, consumer lag, insert latency, spool size) and `deploy/grafana/alerts/pipeline.yaml` (burn-rate alerts for the collector availability and freshness SLOs in §10), auto-provisioned in the dev stack.
9. **CI** (`.github/workflows/ci.yml`):
   - `cargo fmt --check`, `clippy -D warnings`, `cargo test`, and `cargo deny check`.
   - An integration job that starts the compose stack, runs migrations, sends 10,000 synthetic events to the collector, and asserts that 10,000 distinct rows appear in ClickHouse within 30 s, even when 5% of the events are sent twice.
10. **Load test:** `bench/collector-load/` (`oha`, `k6` or a small Rust load generator) with a README. Report sustained requests/s and p99 on a laptop in the PR description.

## Rules

- Rust stable, edition 2021, `tokio`, `axum` 0.8, `sqlx` (Postgres), `clickhouse`, `async-nats`, `opentelemetry`/`tracing-opentelemetry`, `parquet`/`arrow`. **No other runtime, no ORMs, no `unwrap()` outside tests.**
- Configuration only through environment variables, with documented defaults in `.env.example`. **No secrets in the repo.**
- Keep SQL plain. Tenant filters are mandatory in every query function signature (take `TenantId` as a parameter).
- Every crate has a short `README.md`: purpose, how to run, how to test.
- Small, readable modules. Comments explain *why*, not *what*.

## How to deliver

- Work on the branch `feat/foundation-v2`, in logical commits whose messages explain **why**.
- Open **one PR** into `main` titled "Foundation v2: event pipeline, schemas, telemetry". In the description:
  - what was built
  - how to run it locally (3–5 commands)
  - load test results
  - every deviation from the docs and why
  - open questions
- **Don't** implement the dashboard UI, the SDK, the connectors, the decision service or billing logic. Those are later steps. Leave `todo!()`-free stubs with doc comments where the layout requires a crate.

## Done means

- `make up && make migrate && make test` passes on a clean machine.
- An event sent to `POST /v1/e` appears in ClickHouse `events` within 2 seconds, is visible in `agg_hourly`, and its trace is visible in Grafana.
- Stopping ClickHouse for 60 seconds while sending events loses **zero** events after it comes back.
- Stopping NATS for 30 seconds loses zero events (they're spooled by the collector).
- CI is green.
