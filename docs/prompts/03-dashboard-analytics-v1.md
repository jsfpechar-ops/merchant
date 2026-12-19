# Step 3 Overview: Dashboard + Analytics v1

Step 3 is split into **4 small, sequential, dumb-AI-proof sub-briefs** (one PR each). Run them in order — do not combine them into one giant prompt:

1. [`03a-db-auth-rls-and-domain-repos.md`](03a-db-auth-rls-and-domain-repos.md) — Postgres migration (`0002_auth_and_exports.sql`), `CampaignState` & `CreativeState` machines + Equativ guardrails in `sc-core`, tenant-scoped CRUD repos in `sc-db` (runtime SQLx only — no compile-time macros!), and cross-tenant RLS integration tests.
2. [`03b-analytics-semantic-layer-and-exports.md`](03b-analytics-semantic-layer-and-exports.md) — `crates/analytics/metrics.yaml`, parameterized ClickHouse SQL compiler (mandatory `tenant_id`, `agg_hourly` vs `events FINAL` routing), 6 standard report presets, streamed CSV (CZ/SK Excel + RFC 4180) and XLSX export formatters, and `docs/exports/v1.md`.
3. [`03c-dashboard-api-and-ui.md`](03c-dashboard-api-and-ui.md) — `sc-api` Axum routes, magic-link session auth (+ dev-only bypass safely blocked in prod), Askama + htmx dashboard UI, banner builder, 6 standard report screens with Export buttons, kill switch, publish/rollback controls, and audit log viewer.
4. [`03d-workers-setup-compiler-and-pacing.md`](03d-workers-setup-compiler-and-pacing.md) — `sc-workers` Setup JSON compiler (`/s/{shop}.json` + `/v/{shop}.json`), 1-minute pacing loop, transactional outbox → NATS JetStream dispatcher, and end-to-end CI verification.
