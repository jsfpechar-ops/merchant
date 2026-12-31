# merchant

Single binary for the control plane. It runs every role, the combined `serve` mode, and the
schema migrations. Each role runs the same library entry point as its dedicated `sc-*` binary, so
startup behaviour is identical.

```text
Usage: merchant <serve [--role <api|collector|event-sink|workers>] | migrate <pg|ch>>
```

| Invocation | Runs | Telemetry service name |
|---|---|---|
| `merchant serve` | All four roles in one process with one shutdown signal | `merchant` |
| `merchant serve --role api` | `sc_api::service::run` (dashboard and JSON API) | `sc-api` |
| `merchant serve --role collector` | `sc_collector::service::run` (`POST /v1/e` intake) | `sc-collector` |
| `merchant serve --role event-sink` | `sc_event_sink::service::run` (JetStream to ClickHouse and Parquet) | `sc-event-sink` |
| `merchant serve --role workers` | `sc_workers::service::run(Daemon)` (background loops) | `sc-workers` |
| `merchant migrate pg` | `sc_db::run_migrations_from_env` (Postgres, owner role) | `sc-migrate-pg` |
| `merchant migrate ch` | `sc_analytics::run_migrations_from_env` (ClickHouse) | `sc-migrate-ch` |

## Operator notes

- `merchant --help` / `merchant -h` and `merchant --version` print to stdout and exit `0`. They read
  no environment and open no connections.
- Any other argument shape (missing, unknown, repeated, extra, or non-UTF-8) prints the usage line to
  stderr and exits `2` without starting a role or migration.
- A startup, runtime, or migration failure prints its full error chain to stderr as
  `merchant: <error>` and exits `1`. Telemetry is flushed before the process exits.
- `replay-ivt` is not exposed here. Run it through the `sc-workers` binary, which is read-only.

### Combined mode (`merchant serve`)

- Telemetry is initialised once as `merchant`. The roles' own log lines carry a `role` span
  (`sc-api`, `sc-collector`, `sc-event-sink`, `sc-workers`).
- All four roles are prepared before any of them starts serving. Preparation validates
  configuration, connects Postgres, NATS, and ClickHouse where the role needs them, and binds every
  listener. Since `api` is prepared first, an unsafe configuration such as `DEV_AUTH_BYPASS=true`
  in production fails before any listener binds.
- On `SIGINT` or `SIGTERM` the process shuts down in this order: intake (`api`, `collector`,
  `workers`) stops first, then `collector` finishes in-flight `POST /v1/e` publishes, then
  `event-sink` settles its in-flight batch (Parquet, ClickHouse, JetStream acks), then the
  remaining roles finish. A clean shutdown exits `0`.
- Fail-fast: if any role fails, panics, or exits on its own, even with success, the others shut down
  in the same order and the process exits `1` with the failing role named in the error.
- The event-sink health probe (`SINK_HEALTH_ADDR`) is bound during preparation and stopped on shutdown.

## Environment

Each role reads its own environment variables exactly as its dedicated binary does. See the README
of the matching crate (`crates/api`, `crates/collector`, `crates/event-sink`, `crates/workers`).
Migrations read:

| Command | Variables |
|---|---|
| `merchant migrate pg` | `MIGRATION_DATABASE_URL` (owner role). Falls back to `DATABASE_URL` for local dev. |
| `merchant migrate ch` | `CLICKHOUSE_URL`, `CLICKHOUSE_DATABASE`, `CLICKHOUSE_USER`, `CLICKHOUSE_PASSWORD` |

## How to run

Run migrations as a deploy step before starting the roles. The runtime role never migrates.

```sh
cargo build --release --locked -p merchant

MIGRATION_DATABASE_URL=postgres://sc_owner:sc_owner@127.0.0.1:5432/merchant \
./target/release/merchant migrate pg

CLICKHOUSE_URL=http://127.0.0.1:8123 \
./target/release/merchant migrate ch

DATABASE_URL=postgres://merchant:merchant@127.0.0.1:5432/merchant \
APP_ENV=dev \
API_ADDR=127.0.0.1:8080 \
./target/release/merchant serve
```

To run a single role instead, use `merchant serve --role <role>`.

## How to test

```sh
cargo test -p merchant
```

- Unit tests in `src/main.rs` cover argument parsing, role and service-name mapping, and every
  malformed shape.
- Unit tests in `src/supervisor.rs` drive the combined-mode supervisor with fake roles. They check the
  graceful order, unexpected `Err`, `Ok`, and panic exits, and that no role is left unawaited.
- `tests/cli.rs` runs the built binary with a cleared environment to check exit codes and stream
  contents. It also checks that startup guards run before any listener binds, that
  `migrate pg` and `migrate ch` report their configuration errors, and that a collector exits `0`
  on `SIGTERM`.
- Combined mode against live NATS, Postgres, and ClickHouse (startup probes, NATS outage with spool
  recovery, `SIGTERM` during ingestion, and restart with the same spool and archive) is exercised by
  the `integration` job in `.github/workflows/ci.yml`.
