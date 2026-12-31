# Brief 12a · One Merchant executable with four role commands

## Copy-paste executor prompt

> Implement Brief 12a in `jsfpechar-ops/merchant`. The brief is
> `docs/prompts/12a-single-binary-role-entry-points.md` on
> `codex/single-binary-shoptet-launch` in draft PR #21. Read the brief and
> `AGENTS.md` before editing. Create a fresh implementation branch from
> `origin/main` after checking the base specified below.
>
> Ship one Rust executable named `merchant` that runs the existing API,
> collector, event sink, or workers through `merchant serve --role <role>`.
> Keep the four existing executables as compatibility wrappers. Reuse shared
> entry points and preserve each role’s behavior. Prove the existing
> 10,000-event deduplication and startup smoke checks through the new binary.
> Build the release executable and run all four repository checks before
> committing or pushing. Open one draft implementation PR against `main`
> with the commands and results. Link it to #21. Finish after this brief.

---

## 1. Scope and base

[ADR-0005](../adr/0005-single-binary-shoptet-launch.md) describes the product
and deployment goal. This brief is the first packaging slice. It puts the
four independently run application roles into one artifact. Combined mode,
the migration commands, release rollout, and the guided first paid campaign
are later slices.

The brief was checked against `main` at
`85d89962964d16f1684412529a3b458be65688f34402c403ca5b7db7bc1091ae`.
Compare that revision with `origin/main` at execution time. If `main` has
advanced, recheck the contracts and touched paths against its current head
before implementing. Use a new branch such as
`codex/12a-single-binary-role-entry-points`. Keep the design PR branch separate.

| Allowed path | Change |
|---|---|
| `Cargo.toml`, `Cargo.lock` | Add one workspace package and regenerate the lockfile with Cargo. |
| `crates/merchant/Cargo.toml`, `crates/merchant/src/main.rs`, `crates/merchant/tests/cli.rs`, `crates/merchant/README.md` | Add the launcher, CLI tests and operator instructions. |
| `crates/{api,collector,event-sink,workers}/src/{lib,main,service}.rs` | Extract each existing main into one reusable entry point and keep the old main. |
| `crates/{api,collector,event-sink,workers}/README.md`, `README.md` | Document building and running the equivalent role. |
| `.github/workflows/ci.yml` | Exercise all four roles through the new launcher in the existing integration job. |

Use the current Postgres, ClickHouse and NATS configuration, permissions,
schema and data paths. Leave deployment files, the SDK, migrations, ad
policy, routes, configuration defaults and the worker and sink algorithms
outside this PR. Use only existing third-party dependencies.

## 2. CLI and Rust contracts

The workspace package and executable are both named `merchant`. Use the
workspace edition, version and publish settings. Depend on the four role
crates by their local paths and use workspace versions of Tokio and
`anyhow`. Build with `cargo build --release --locked -p merchant`.

| Invocation | Contract |
|---|---|
| `merchant serve --role api` | Same service as `sc-api`. |
| `merchant serve --role collector` | Same service as `sc-collector`. |
| `merchant serve --role event-sink` | Same service as `sc-event-sink`. |
| `merchant serve --role workers` | Same daemon as `sc-workers` with no arguments. |
| `merchant --help` or `merchant -h` | Exit 0. Print `Usage: merchant serve --role <api\|collector\|event-sink\|workers>` to stdout, with ordinary pipe characters. |
| `merchant --version` | Exit 0. Print `merchant <CARGO_PKG_VERSION>` to stdout, using the package version. |
| Missing, unknown, repeated or extra arguments | Exit 2. Print the usage line to stderr. Start no role. A bare `merchant serve` is invalid in this slice. |
| Selected role fails at runtime or startup | Exit with a nonzero application error, preserving the existing error context. |

Parse arguments as OS strings so malformed non-UTF-8 input can be rejected
without panicking. Dispatch only after matching the complete argument list.
Help, version and usage must require no environment configuration or service
connections.

Expose the following functions through a `pub mod service` in the respective
role libraries. Keep the existing worker command parser at the legacy
`sc-workers` entry point.

```rust
// sc_api::service and sc_collector::service and sc_event_sink::service
pub async fn run() -> anyhow::Result<()>;

// sc_workers::service
pub async fn run(command: crate::sivt::Command) -> anyhow::Result<()>;
```

These are signatures. Each function contains the body extracted from that
role’s current binary. For the worker role the new launcher passes
`sc_workers::sivt::Command::Daemon`. The legacy entry point still parses
`replay-ivt --days <N>` with `sivt::parse_command` and passes the resulting
command unchanged. Each serving executable initializes telemetry exactly
once using its existing role name (`sc-api`, `sc-collector`,
`sc-event-sink` or `sc-workers`) and retains the guard until the role
returns. Keep telemetry ownership at the executable entry points to allow
one process-wide initialization in the later combined mode.

## 3. Preserve these entry-point behaviors

- **API.** Run `AppConfig::from_env` before binding `API_ADDR`. This preserves
  the production auth-bypass rejection. The same listener uses the same
  `AppState` and router. Migration credentials stay in the migration tools.
- **Collector.** Preserve `COLLECTOR_ADDR`, `SPOOL_DIR`, proxy trust rules,
  `SocketAddr` connect info, IVT list validation/reload, and the spool-drain
  task. `GET /readyz` stays 200 with
  `{"status":"spooling","nats_connected":false}` when NATS is unavailable.
- **Event sink.** Preserve `SINK_HEALTH_ADDR`, `ARCHIVE_DIR`, the existing
  stream/consumer, SIGINT and SIGTERM handling, and in-flight batch drain.
  Move health-probe helpers with their current tests. `/healthz` keeps 200
  with `{"status":"ok"}`. `/readyz` keeps 200 with `{"status":"ready"}`
  or 503 with `{"status":"unavailable"}`.
- **Workers.** Keep the current loops, startup logs, Postgres pool sizing,
  and graceful shutdown. The legacy replay command stays read-only and
  bypasses daemon setup.

Keep the `rust` CI job ID, SHA-256 Git configuration, and GitHub-owned
actions. Dispatch each role directly through its library entry point.

## 4. Implementation and checkpoints

1. Extract the four role entry points into their libraries and reduce the
   old executables to wrappers. Run
   `cargo check -p sc-api -p sc-collector -p sc-event-sink -p sc-workers --all-targets`.
2. Add `crates/merchant` with the explicit role dispatch. Use integration
   tests that invoke the built binary through `CARGO_BIN_EXE_merchant` for
   help, version and usage. Cover parsing and role mapping without relying
   on connections to external services. Run `cargo test -p merchant`.
3. Add `-p merchant` to the integration job’s pipeline build while retaining
   the existing package list. In the 10,000-event step replace the collector
   and sink launches with `merchant serve --role collector` and
   `merchant serve --role event-sink`. In the API and workers startup step
   use `merchant serve --role api` and `merchant serve --role workers`.
   Keep the same probes, logs, 5% duplicate input and distinct event checks.
   Preserve the legacy production auth-bypass guard check and repeat the
   assertion through the unified API command.
4. Update the run instructions and perform the release build and the four
   required checks. Exercise the integration matrix on the dev stack
   before opening a PR. Record the observed results and the exact revision.

## 5. Acceptance matrix

| Input or setup | Expected result |
|---|---|
| `--help`, `-h`, `--version` with application env unset | Exit 0 with the output above and no connection attempts. |
| No arguments, `serve`, `serve --role fake`, `serve --role api extra`, repeated `--role`, or non-UTF-8 input | Exit 2, usage on stderr, no listener or worker. |
| Valid role name for each of the four commands | Exactly the requested role starts, using the same listeners and settings as its corresponding legacy binary. |
| `APP_ENV=production DEV_AUTH_BYPASS=true merchant serve --role api` | Nonzero exit before listening, as with `sc-api`. |
| Dev stack, API and workers via `merchant` | API `/healthz` 200 and `/readyz` 200 with both stores up. Existing worker startup check passes. |
| Collector and sink via `merchant`, existing load generator | The same 10,000 distinct events land in ClickHouse with 5% duplicated input. Keep the existing archive and deduplication assertions. |
| Collector with unavailable NATS and writable spool | Readiness reports spooling. The existing spool recovery behavior is preserved. |
| Event sink receives SIGTERM with a batch in progress | Existing in-flight drain and archive behavior completes before exit. |
| `sc-workers replay-ivt --days 7` with the dev backends available | Prints the existing replay table and starts no daemon loop. |

Before committing or pushing:

```sh
cargo build --release --locked -p merchant
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo deny --all-features check
git diff --check
```

## 6. Review checklist

- [ ] `target/release/merchant` runs each service role without the legacy
      executable beside it.
- [ ] Every legacy binary and the launcher call the same library entry points.
- [ ] The worker replay command remains reachable through the old binary.
- [ ] The integration job exercises all four role commands. The required
      `rust` job remains intact.
- [ ] Changes to `Cargo.lock` reflect the workspace package and its existing
      dependencies. The diff stays within the paths and changes in §1.
