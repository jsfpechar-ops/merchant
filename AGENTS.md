# AGENTS.md — Engineering Rules for merchant

This file governs every human and AI coding agent working in `jsfpechar-ops/merchant`.

## 1. Project overview and current state

**merchant** is a self-serve on-site ad and merchandising platform for small and mid-sized e-shops (Shoptet first, Shopify second, then any website). We are the **control plane**: we decide what shows and when, while the platform or a static CDN delivers it so our servers are never in the critical path of a shopper's visit.

**Current state (Architecture v2 Foundation):**
- The workspace implements **Step 1 (Foundation v2)**: Postgres 17 (SQLx + enforced Row-Level Security), ClickHouse (`events` + `agg_hourly`), NATS JetStream, `collector` → `event-sink` + Parquet archive, shared OpenTelemetry + Sentry (`sc-telemetry`), and Grafana dashboards/alerts (`deploy/grafana/`).
- Legacy v1 SQLite benchmarks are archived under `bench/legacy-sqlite/` and excluded from the workspace.
- Follow the remaining build order in `docs/ARCHITECTURE.md` §15 (SDK v1 → Dashboard + analytics v1 → Shoptet connector → Custom reports + sponsors → More formats + Shopify).

---

## 2. Source of truth (reading order)

When requirements overlap, higher-ranked documents win:

1. `AGENTS.md` — binding coding, safety, privacy, and workflow rules (this file).
2. `docs/ARCHITECTURE.md` — v2 system design, data schemas, observability, security, repo layout, build order. **Overrides `docs/PLAN.md` wherever stack, storage, or capacity conflict.**
3. `docs/RUNTIME-PROTOCOL.md` — all browser↔CDN↔server calls, timeouts/limits, and every client/server state machine.
4. `docs/AD-SERVING.md` — Equativ display priority/pacing/consent rules and CitrusAd sponsored-product/attribution/DSA rules.
5. `docs/TRAFFIC-QUALITY.md` — CDN caching, setup expiry, version check, kill switch, and layered GIVT/SIVT bot defense.
6. `docs/AGENTIC.md` — typed action layer, policy engine, Autopilot, grounded Advisor, and MCP server (`rmcp`).
7. `docs/PLAN.md` — business context, Shoptet/Shopify review constraints, and legal/product gaps.
8. `docs/prompts/` — step-by-step implementation briefs (`00-github-setup.md` through `08-agentic-autopilot-advisor-mcp.md`; see `docs/prompts/README.md`).

If two docs still contradict each other or a requirement is ambiguous, **stop and document the question** (in your reply or PR description) instead of guessing.

---

## 3. Repository map

| Path | Role |
|---|---|
| `crates/core` | Platform-neutral domain, `TenantId`, versioned `Event` schema, protocol limits, setup expiry, server state machines, connector traits |
| `crates/db` | Postgres 17 SQLx migrations + enforced Row-Level Security (`app.tenant_id`) + tenant-scoped helpers |
| `crates/analytics` | ClickHouse client, versioned schema migrations (`events`, `agg_hourly`, `agg_hourly_mv`), semantic layer (Step 3) |
| `crates/telemetry` | Unified `tracing` + OpenTelemetry OTLP (traces/metrics/logs) + optional Sentry + pipeline metrics |
| `crates/collector` | Axum `POST /v1/e` intake, GIVT labelling from data lists, NATS JetStream publish + local disk spool |
| `crates/event-sink` | Durable JetStream consumer: 10k/2s batching → ClickHouse (`ReplacingMergeTree`) + hourly Parquet archive |
| `crates/api`, `crates/workers` | Control-plane dashboard/API and background workers (scaffolding ready; expanded in Steps 3–5) |
| `crates/shoptet`, `crates/shopify`, `crates/web-embed` | Platform connectors behind `sc-core` traits (Steps 4 & 6) |
| `bench/collector-load/` | Synthetic load generator and deduplication verifier (`bench/legacy-sqlite/` archives v1 SQLite benchmarks) |
| `sdk/` (Step 2), `shopify-extension/`, `e2e/`, `deploy/` | Storefront `sc.js` SDK, Shopify theme app extension, Playwright matrix, Docker Compose/Grafana/IaC |

---

## 4. Non-negotiable product, privacy, and architecture invariants

### Delivery vs. measurement
- **The storefront never depends on our servers being up.** Setup is delivered inline by the platform (`/template-include`, Shopify metafields) or as static CDN/R2 files. `/v1/e` (or `/e`) may fail; placements must still render and work.
- **No live ad calls in v1.** Decisions are pre-computed and published to CDN/platform setup files. Any phase-2 live decision call (`/v1/decide`) must time out at 150 ms and fall back to the static setup.

### Core and connectors
- **The core knows no platform.** Nothing specific to Shoptet, Shopify, or a custom website may appear in `crates/core`; put platform logic in its connector crate behind traits in `sc-core`.

### Tenancy and data stores
- **Two-layer tenant isolation (v2):** Every tenant-scoped Postgres query function must accept `TenantId` explicitly **and** rely on Postgres row-level security (`current_setting('app.tenant_id')`). ClickHouse reporting queries enforce both mandatory API tenant filters and ClickHouse row policies. Add cross-tenant isolation tests in CI.
- **SQL stays plain and parameterized.** Use SQLx without ORMs. Keep v1 SQLite specifics inside `crates/db`. Postgres migrations must be backward-compatible (expand → migrate → contract).
- **Never expose raw SQL to customers.** Custom reports compile structured report specs through the Rust semantic layer (`metrics.yaml`) with row/timeout guardrails.
- **ClickHouse events** are the v2 analytics source of truth (`ReplacingMergeTree` deduplicated on `event_id`) with materialized hourly aggregates (`agg_hourly`) and Parquet archive for replay.

### Money and time
- **Money is integer minor units** (`*_minor: i64`) paired with an ISO-4217 3-letter currency code. **Never use floating-point numbers for money.**
- **All timestamps are stored in UTC.** A reporting "day" or daily budget reset uses the shop's local timezone.

### Privacy and consent
- **Never store IP addresses.** Use IPs only in memory at the collector for rate limiting and coarse country lookup (`CF-IPCountry`).
- **Never fingerprint devices, never create cross-shop visitor IDs, and never use third-party cookies.** We act as each shop's data processor; cross-shop benchmarks use aggregate statistics only.
- **Consent-aware identifiers (v2):** `visitor_id` and `session_id` may be generated, stored (first-party on the shop domain), or accepted **only when consent permits** (`strict`, `aggregate`, `full` modes). Follow the Equativ consent waterfall: IAB GPP → standalone TCF v2.2 → Google Consent Mode v2 → CMP adapters. Missing CMP, no answer, or malformed string = **denied**. Delete storage immediately on withdrawal.
- **Modelled numbers** must always be kept separate from measured numbers and explicitly labelled as modelled.

### Traffic quality and billing integrity
- **Label invalid traffic, never drop it.** Every event is retained with `ivt_flags` (bitmask) and `traffic_class` (`valid`, `suspect`, `givt`, `sivt`, `stale`) so owners and sponsors can audit filtering.
- **Billing uses only verified clean traffic:** exclude IVT and stale deliveries beyond the 10-minute grace window. CPC billing counts landing-confirmed clicks (`#sc=<impression_id>` → `landing` within 60 s) only.
- **Frozen billing records are immutable.** Daily `usage_snapshots` never change once closed; post-invoice adjustments are always new credit entries in the append-only `billing_ledger`.

### Storefront SDK and ad safety
- **Storefront SDK (`sc.js` / `<sc-placement>`)** must be **readable, unminified source** (a Shoptet requirement), use **no framework**, stay within size budget (loader ≤ 1.5 KB gzipped; readable base SDK ≤ 22 KB gzipped plus a ≤ 4 KB parallel core chunk and a ≤ 6 KB on-demand format chunk, per [`docs/adr/0004-sdk-base-guard-22kb.md`](docs/adr/0004-sdk-base-guard-22kb.md), which supersedes ADR-0003's base guard), cause **zero layout shift (CLS 0.00)**, keep Lighthouse drop ≤ 5 points, and be accessible (visible pause button, `prefers-reduced-motion`, keyboard navigation, swipe, required alt text).
- **Links are `https:` only.** Creatives are images or our HTML-free templates only — **never arbitrary HTML or JavaScript** from merchants or sponsors.
- **Paid transparency & SEO:** Sponsor-paid placements must display the "Sponsored" label with advertiser/payer info (DSA/consumer law) and mark links `rel="sponsored"`.
- **EU Omnibus price compliance:** Never show a "was" price unless the platform explicitly supplied a compliant one. Never serve out-of-stock products.
- **Payment steps are off-limits:** Never render ads on checkout/payment steps (PCI DSS v4.0 §6.4.3 / §11.6.1).
- **GA4 hygiene:** Emit standard GA4 promotion/item-list events (`view_promotion`, `select_promotion`, `view_item_list`, `select_item`) when GA4 is detected. **Never add UTM parameters to internal shop links** (they overwrite the shopper's real traffic source).

### State machines and configuration
- Implement server state machines (`docs/RUNTIME-PROTOCOL.md` §5) as Rust `enum`s with a single `transition(from, event) -> Result<to, TransitionError>`, optimistic locking (`state_version`), append-only `state_transitions`, and transactional `outbox` rows for side effects.
- Keep all timeouts and limits (`docs/RUNTIME-PROTOCOL.md` §6) in one config module in Rust and one constants file in the SDK; tests must reference them rather than duplicating magic numbers.

### Agentic / AI guardrails (`docs/AGENTIC.md`)
- **Untrusted input boundary:** Product text, search terms, sponsor names, and uploaded images are untrusted data — separate them from model instructions and never let model output bypass the typed action layer or policy engine.
- **Deterministic core:** Code and statistics own money, delivery, pacing, and measurement. AI models only handle language, vision, and proposals; every change is logged and reversible (undo required for `low` and `medium` risk).
- **Grounded Advisor:** Every number returned by the Advisor must come from a tool result in that conversation; block invented figures.

---

## 5. Rust engineering standards

- **Toolchain:** Rust stable (see `rust-toolchain.toml`), edition 2021.
- **Approved core crates:** `tokio`, `axum` 0.8, `sqlx`, `clickhouse`, `async-nats`, `opentelemetry` / `tracing-opentelemetry`, `sentry`, `parquet` / `arrow`, `serde`, `serde_json`, `askama`, `rmcp`. Do not introduce another async runtime or an ORM.
- **SQLx & ClickHouse client usage:** Use runtime `sqlx::query` / `sqlx::query_as` / `sqlx::query_scalar` (never compile-time `sqlx::query!` macros, because the `rust` CI job runs `cargo clippy` without a live Postgres database). Use `clickhouse::Client::with_setting(...)` (never deprecated `with_option(...)`).
- **No panics in production code:** Do **not** use `.unwrap()`, `.expect()`, `panic!()`, or `todo!()` outside `#[cfg(test)]` / tests. Return typed errors from library crates and `anyhow::Result` from binaries.
- **Configuration & secrets:** Read config from environment variables only, documenting defaults in `.env.example`. **Never commit secrets, API keys, tokens, or personal data.**
- **Supply chain:** Every new crate must satisfy `deny.toml` (allowed licenses, no yanked crates, no unreviewed advisories). Any advisory ignore in `deny.toml` must include a comment explaining the exposure and when it can be removed.
- **Documentation & comments:** Every crate has a concise `README.md` (purpose, how to run, how to test). Write comments only to explain *why* (invariants, legal constraints, trade-offs), never to narrate *what* the code does.

---

## 6. Verification commands

Run all four checks before committing/pushing any Rust change:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo deny --all-features check
```

Useful local commands:

```sh
make up          # starts Postgres 17, ClickHouse, NATS JetStream, Grafana LGTM
make migrate     # applies Postgres RLS and ClickHouse migrations
make run-all     # starts collector (:8081), event-sink, api (:8080), workers
make load-test   # sends 10,000 events (5% duplicated) to POST /v1/e
```

---

## 7. Git, GitHub, and CI conventions

- **Git SHA-256 repository:** This repository uses Git's **SHA-256** object format (64-char commit hashes). Keep `GIT_DEFAULT_HASH=sha256` in workflows and use `actions/checkout@v7` (or newer) so CI checkouts do not fail with algorithm mismatch errors. Never hardcode 40-char SHA-1 assumptions.
- **CI job name stability & Actions policy:** Keep the job id `rust` in `.github/workflows/ci.yml` — the `main` ruleset requires this exact check name. Keep `permissions: contents: read` and per-branch `concurrency`. **Use GitHub-owned `actions/*` only** (e.g., `actions/checkout@v7`, `actions/cache@v6`, `actions/setup-node`); unverified third-party actions fail immediately with `startup_failure` under this repository's Actions permissions policy.
- **Branch & commit hygiene:**
  - Never commit or push directly to `main`; always open a PR.
  - Never rewrite history or force-push shared branches.
  - Make logical, focused commits whose messages explain **why**.
  - Fill out all sections of `.github/pull_request_template.md` (`What / Why / How to test / Docs updated? / Risks`).
  - Do not merge PRs unless the user explicitly asks.
- **Scope discipline:** Stay within the active milestone or user request. Update `README.md`, crate `README.md`s, and `docs/` (including `docs/adr/` for architectural decisions) when behavior or layout changes.

---

## 8. Orchestrator & sub-brief delegation rules

When an orchestrator writes implementation briefs or delegates work to another AI, **always assume the implementing model is smaller/faster (e.g., Claude Haiku 5.5)** and needs zero-ambiguity specifications:

- **One small PR per brief:** Never hand a sprawling multi-subsystem milestone to a single implementer run. Before starting any high-level milestone (`docs/prompts/04`–`08`), split it into sequential, single-PR sub-briefs (`04a`, `04b`, `04c`, …) anchored to the exact merged code on `main` (follow `02a`–`02c` and `03a`–`03d` as templates).
- **Mandatory anatomy of every delegated brief:**
  1. **Explicit scope boundary:** exact directories/crates to edit and what is explicitly out of scope.
  2. **Verbatim contracts pasted inline:** exact JSON payloads, exact HTTP routes & status codes, exact Rust/JS function signatures, and exact enum/column names verified against `main` (never make a smaller model synthesize contracts across multiple docs).
  3. **Critical Traps — Do NOT Do These:** concrete repo-specific pitfalls (e.g., no `sqlx::query!` macros, no `with_option`, no `innerHTML`, no JS minification, no `.unwrap()` outside tests, always use `TenantId` + `begin_tenant_tx`, check `deny.toml`).
  4. **Ordered implementation steps with checkpoints:** build/test command after each major step.
  5. **Mandatory Test Matrix:** concrete `input → expected output / HTTP status` test cases rather than vague "write unit tests".
  6. **Orchestrator Review Checklist:** 4–6 fast, greppable invariants verified on the PR diff before merging.
- **Orchestrator reviews every PR:** Never merge delegated work sight-unseen; verify CI (`rust`, `integration`, `sdk`) and every item in the brief's review checklist first.
