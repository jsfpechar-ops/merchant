COMPOSE := docker compose -f deploy/dev/docker-compose.yml

export DATABASE_URL ?= postgres://merchant:merchant@127.0.0.1:5432/merchant
export CLICKHOUSE_URL ?= http://127.0.0.1:8123
export CLICKHOUSE_DATABASE ?= merchant
export CLICKHOUSE_USER ?= merchant
export CLICKHOUSE_PASSWORD ?= merchant
export NATS_URL ?= nats://127.0.0.1:4222
export OTEL_EXPORTER_OTLP_ENDPOINT ?= http://127.0.0.1:4318
export COLLECTOR_ADDR ?= 127.0.0.1:8081
export API_ADDR ?= 127.0.0.1:8080
export SPOOL_DIR ?= ./data/spool
export ARCHIVE_DIR ?= ./data/archive

.PHONY: up down migrate test fmt lint deny run-all serve load-test preflight smoke-live

up:
	$(COMPOSE) up -d --wait

down:
	$(COMPOSE) down -v

migrate:
	cargo run -p sc-db --bin sc-migrate-pg
	cargo run -p sc-analytics --bin sc-migrate-ch

# Static deployment checks (no cloud credentials). Also run by CI's deploy-lint job.
preflight:
	deploy/scripts/preflight.sh --static-only

# Non-polluting post-deploy checks against the live URLs in the environment (see docs/launch-checklist.md).
smoke-live:
	deploy/scripts/smoke-live.sh

# Playwright matrix + Lighthouse budget gate (04g). Needs `cd sdk && npm run build` first.
e2e:
	cd e2e && npm ci && npx playwright test

test:
	cargo test --workspace

fmt:
	cargo fmt --all --check

lint:
	cargo clippy --workspace --all-targets -- -D warnings

deny:
	cargo deny --all-features check

run-all:
	@set -eu; \
	trap 'kill 0' INT TERM EXIT; \
	cargo run -p sc-collector & \
	cargo run -p sc-event-sink & \
	cargo run -p sc-api & \
	cargo run -p sc-workers & \
	wait

# Single-binary control plane: every role in one process (the combined production topology).
serve:
	cargo run -p merchant -- serve

load-test:
	cargo run --release -p collector-load -- --url http://$(COLLECTOR_ADDR)/v1/e --events 10000 --batch-size 20 --concurrency 16 --duplicate-rate 0.05
