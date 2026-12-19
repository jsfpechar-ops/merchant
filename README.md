# merchant

Self-serve on-site ad and merchandising platform for e-shops. Shoptet first, Shopify second, then any website.

We are the **control plane**: we decide what shows and when. The platform (or a CDN) delivers it, so our server is never in the path of a shopper's visit.

The rules for writing code are in [`AGENTS.md`](AGENTS.md).

## Documents

| Doc | What it decides |
|---|---|
| [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) | Architecture v2: services, Postgres + ClickHouse + NATS, analytics, GA4, CSV, observability, security, infrastructure, build order |
| [`docs/AD-SERVING.md`](docs/AD-SERVING.md) | Ad selection, pacing, frequency caps, consent, sponsored products (Equativ and CitrusAd practices) |
| [`docs/TRAFFIC-QUALITY.md`](docs/TRAFFIC-QUALITY.md) | Stale (cached) ads and layered GIVT/SIVT bot defense |
| [`docs/RUNTIME-PROTOCOL.md`](docs/RUNTIME-PROTOCOL.md) | How the shop page, CDN and our servers talk; every state machine and timeout |
| [`docs/AGENTIC.md`](docs/AGENTIC.md) | Autopilot, Advisor, MCP server, creative pipeline |
| [`docs/PLAN.md`](docs/PLAN.md) | Business plan, gaps, phases, Shoptet/Shopify requirements |
| [`docs/prompts/`](docs/prompts/README.md) | Ready copy-paste implementation briefs for every build phase (`00` through `08`) |
| [`docs/outreach/MESSAGES.md`](docs/outreach/MESSAGES.md) | Drafts for Shoptet and Shopify |

## Layout (Architecture v2 Foundation)

| Path | What |
|---|---|
| `crates/core` | Platform-neutral domain, versioned `Event` schema, state machines, timeouts/limits, connector traits |
| `crates/collector` | Axum `POST /v1/e` intake: validation, GIVT labelling, NATS JetStream publish + local disk spool |
| `crates/event-sink` | Durable JetStream consumer: 10k/2s batching → ClickHouse (`ReplacingMergeTree`) + hourly Parquet archive |
| `crates/db` | Postgres 17 SQLx migrations with enforced Row-Level Security (`app.tenant_id`) + tenant query helpers |
| `crates/analytics` | ClickHouse client, versioned schema migrations (`events`, `agg_hourly`, `agg_hourly_mv`) |
| `crates/telemetry` | Unified `tracing` + OpenTelemetry OTLP (traces/metrics/logs) + optional Sentry + pipeline metrics |
| `crates/api`, `crates/workers` | Control-plane API and background worker service scaffolding (Steps 3–5) |
| `crates/shoptet`, `crates/shopify`, `crates/web-embed` | Platform connector crates behind `sc-core` traits |
| `crates/actions` | Typed action registry, policy engine with non-overridable hard limits, append-only change log, undo |
| `crates/ai` | Provider-agnostic EU AI interface, model routing, per-shop budget guard, graceful degradation |
| `crates/creative` | Offline creative pipeline: validation, local saliency smart crops, Omnibus claims check, Art. 50 metadata |
| `crates/advisor` | Grounded Advisor: read-only tool loop, untrusted-data boundary, Deterministic Number Validator |
| `crates/autopilot` | Bandits, anomaly/fatigue detection, holdout auto-rollback and offline IPS replay (`sc-replay-ips`) |
| `crates/mcp` | MCP server (`rmcp` Streamable HTTP, MCP 2026-07-28, OAuth 2.1 scopes), read tools plus confirmed writes |
| `crates/storage` | R2 / local object storage for banners (`m/`) and published setups (`s/`, `v/`), pure-Rust SigV4 signing |
| `deploy/dev/`, `deploy/grafana/` | Docker Compose dev stack (Postgres 17, ClickHouse, NATS JetStream, Grafana LGTM) + pipeline dashboard & SLO alerts |
| `bench/collector-load/` | Synthetic load generator and deduplication verifier (`bench/legacy-sqlite/` archives v1 SQLite benchmarks) |

## Run locally

```sh
cp .env.example .env
make up          # starts Postgres 17, ClickHouse, NATS JetStream, Grafana LGTM (:3000)
make migrate     # applies Postgres RLS and ClickHouse migrations
make run-all     # starts collector (:8081), event-sink, api (:8080), workers
make load-test   # sends 10,000 events (5% duplicated) to POST /v1/e
```

## Status

Build-order milestones `01`–`08` and the Wave `09` launch-hardening briefs are merged; see [`docs/prompts/README.md`](docs/prompts/README.md) for the per-brief status table.

- [x] Step 1 — Foundation v2: multi-crate workspace, Postgres RLS & ClickHouse schemas, `collector` → NATS → `event-sink` → ClickHouse + Parquet archive, OTel + Grafana dashboards/alerts, CI integration test, load generator
- [x] Step 2 — Storefront SDK v1 (`sc.js`, viewability, consent waterfall, GA4 bridge, kill switch)
- [x] Step 3 — Dashboard + analytics v1 + CSV/XLSX export
- [x] Step 4 — Shoptet connector (OAuth install, template include, orders attribution, E2E matrix)
- [x] Step 5 — Custom reports, sponsors, SIVT pipeline, billing close & invoices
- [x] Step 6 — More formats, Shopify connector, web-embed
- [x] Step 7 — Stage 2 IaC, containers, release pipeline, runbooks; `sc-decision` + Valkey (deferred from v1 default deploy)
- [x] Step 8 — Agentic layer: action layer, policy engine, Autopilot, Advisor, MCP server
- [x] Wave 09 — Launch hardening & lean v1 cut (`09a`–`09j`: auth/RBAC/CSRF, collector & event-sink hardening, analytics/billing, Ansible env allowlists, lean deploy)

## Production topology (lean v1)

The default v1 production deploy runs **four services** — `api`, `collector`, `event-sink`, `workers` — plus Postgres 17, ClickHouse, and NATS JetStream. **Shoptet + Web-Embed are the first platforms**; Shopify and MCP are gated by their env vars.

- **Deferred to Phase 2:** `sc-decision` and Valkey. Set `sc_enable_live_decision: true` in `deploy/ansible/group_vars/all/app.yml` to include them in the Ansible deploy, or run `docker compose --profile phase2 up` locally to add Valkey to the dev stack. The storefront SDK always falls back to the static setup, so their absence never blocks a shopper's visit.
- **Ansible env allowlists:** each service's env file (`/etc/sc/<service>.env`) is rendered from an explicit key allowlist in `deploy/ansible/group_vars/all/app.yml`. Optional keys that are unset or empty are omitted entirely (never emitted as blank `KEY=` lines). Secret values come from the SOPS-encrypted secrets file via `sc_env_secret` (see `deploy/secrets/example.yaml` for placeholders).
- **GIVT data lists:** the collector reads datacenter CIDR/ASN and bot-UA lists from `/var/lib/sc/ivt/` (created by the Ansible app role). Drop or cron-refresh production list files there and set `DATACENTER_CIDR_LIST_PATH`, `DATACENTER_ASN_LIST_PATH`, `BOT_UA_LIST_PATH` accordingly.
