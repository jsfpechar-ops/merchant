# sc-telemetry

Shared observability initialization used by every binary in the workspace:
- Structured `tracing` logs (env-filterable via `RUST_LOG`)
- OpenTelemetry OTLP HTTP export (traces, metrics, logs) targeting `OTEL_EXPORTER_OTLP_ENDPOINT` (default `http://127.0.0.1:4318`, disabled when `OTEL_ENABLED=false`)
- Optional `sentry` error reporting, activated only when `SENTRY_DSN` is set
- Standard pipeline metrics (`PipelineMetrics`) matching the Grafana dashboard and SLO alerts in `deploy/grafana/`

## How to run

Call `sc_telemetry::init("sc-collector")` once at startup and hold the returned `TelemetryGuard` until shutdown.

## How to test

```sh
cargo test -p sc-telemetry
```
