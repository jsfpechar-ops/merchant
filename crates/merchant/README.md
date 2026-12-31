# merchant

Single launcher for the control-plane roles. `merchant serve --role <role>` runs the same startup
path as the dedicated `sc-*` binary for that role, so one image or artifact can serve every role.

```text
Usage: merchant serve --role <api|collector|event-sink|workers>
```

| Role | Runs | Telemetry service name |
|---|---|---|
| `api` | `sc_api::service::run` (dashboard and JSON API) | `sc-api` |
| `collector` | `sc_collector::service::run` (`POST /v1/e` intake) | `sc-collector` |
| `event-sink` | `sc_event_sink::service::run` (JetStream to ClickHouse and Parquet) | `sc-event-sink` |
| `workers` | `sc_workers::service::run(Daemon)` (background loops) | `sc-workers` |

## Operator notes

- `merchant --help` / `merchant -h` and `merchant --version` print to stdout and exit `0`. They read
  no environment and open no connections.
- Any other argument shape (missing, unknown, repeated, extra, or non-UTF-8) prints the usage line to
  stderr and exits `2` without starting a role.
- A role that fails at startup or at runtime prints its full error chain to stderr and exits `1`.
  Telemetry is flushed before the process exits.
- Each role reads its own environment variables exactly as the dedicated binary does. See the README
  of the matching crate (`crates/api`, `crates/collector`, `crates/event-sink`, `crates/workers`).
- Combined mode (`merchant serve` with no `--role`), `merchant migrate`, and the workers'
  `replay-ivt` subcommand are not exposed here. Run `replay-ivt` through the `sc-workers` binary.

## How to run

```sh
cargo build --release --locked -p merchant
DATABASE_URL=postgres://merchant:merchant@127.0.0.1:5432/merchant \
APP_ENV=dev \
API_ADDR=127.0.0.1:8080 \
./target/release/merchant serve --role api
```

## How to test

```sh
cargo test -p merchant
```

The unit tests cover argument parsing and role mapping. `tests/cli.rs` runs the built binary with a
cleared environment to check exit codes, stream contents, and that `serve --role api` reaches the
`DEV_AUTH_BYPASS` guard before it binds a listener.
