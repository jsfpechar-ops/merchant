# Prompt for the coding AI — Step 7: Stage 2 Infrastructure, Live Decision Service & Runbooks

*Paste everything below the line into your implementing AI on a clean branch off `main` (when ready to scale beyond Stage 1 / single-node ops, after Steps 5–6).*

---

You are the senior Rust + Infrastructure engineer on **merchant**. Work in this repository only.

## Read first (source of truth, in order)

1. `AGENTS.md` — control-plane fallback invariant, security, no secrets in repo, verification rules.
2. `docs/ARCHITECTURE.md` — §3 (`decision`, Valkey), §10 (observability & SLOs), §11 (network, Cloudflare Tunnel / authenticated origin pull, WireGuard/Tailscale, SOPS + age, SBOM), §12 (OpenTofu + Ansible, staging/prod, Stage 2 sizing), §13 (reliability, pgBackRest, ClickHouse backup/replay, runbooks).
3. `docs/RUNTIME-PROTOCOL.md` — §2 (B7 `POST /v1/decide`), §3.4 (150 ms budget + static fallback), §6 (limits).
4. `docs/AD-SERVING.md` — §1 (frequency capping, pacing), §3 (real-time auctions).

## Your task: build-order step 7, "Stage 2 infrastructure + live decision service"

### 1. Live Decision Service (`crates/decision`) + Valkey

- Add `crates/decision` (`sc-decision`) to the Cargo workspace (with `README.md`):
  - `POST /v1/decide` accepts placement context (page type, category, search term, active filters, device class, and `visitor_id` **only when consent is granted**).
  - Uses **Valkey** (Redis-compatible) for low-latency atomic counters:
    - Real-time sponsor budget pacing & instant exhaustion cutoff.
    - Cross-device/cross-page frequency caps (per X min/hour/day, per 30-min session, per lifetime, and shared brand caps — consented visitors only; obeys strict vs. non-strict flag).
    - Deterministic per-visitor A/B and holdout assignment (consented visitors) or per-pageview fallback.
  - Strict internal latency budget (timeout Valkey reads at 40 ms so total server latency stays well under the SDK's 150 ms timeout).
  - Returns chosen creative + `propensity` + `decision_source = "decision"` + `expiry` (30 min).
  - Includes `/healthz`, `/readyz`, shared `sc-telemetry` instrumentation, and load test in `bench/decision-load/`.
- Wire optional `live: true` support in `sdk/`:
  - Calls `POST /v1/decide` with an `AbortController` set to **150 ms** (`LIVE_DECISION_TIMEOUT`); on timeout or error, seamlessly renders from the pre-computed setup file and records `decision_source: "fallback"`.

### 2. Infrastructure as Code (`deploy/tofu/`, `deploy/ansible/`, `deploy/docker/`)

- Add multi-stage distroless/minimal `Dockerfile`s for `sc-collector`, `sc-event-sink`, `sc-api`, `sc-workers`, and `sc-decision` (non-root user, healthchecks, release build).
- Add **OpenTofu** modules (`deploy/tofu/`) for EU hosting (Hetzner Cloud private network + Cloudflare DNS/WAF/R2/Tunnel):
  - `staging` and `prod` workspaces with identical topology and parameterized sizes (Stage 1 launch vs. Stage 2 growth).
  - Private-network-only placement for Postgres, ClickHouse, NATS, and Valkey; Cloudflare-only ingress for `collector`, `api`, and `decision`.
- Add **Ansible** playbooks (`deploy/ansible/`) for host hardening, WireGuard/Tailscale admin access, Grafana Alloy OTel forwarding, 3-node NATS JetStream cluster, Postgres primary + streaming replica + **pgBackRest continuous WAL archiving to R2**, and nightly ClickHouse `BACKUP` to R2.
- Add SOPS + `age` configuration template (`.sops.yaml`, no real keys or secrets committed) and a **ClickHouse Parquet replay CLI** (`sc-analytics` subcommand) to prove disaster recovery from `ARCHIVE_DIR` / R2.

### 3. Supply-chain release pipeline & Runbooks

- Add a release GitHub Actions workflow (`.github/workflows/release.yml`) that builds & pushes container images to GHCR, generates an SBOM (SPDX/CycloneDX), signs images with Cosign (OIDC keyless), deploys to `staging` automatically, and deploys to `production` behind GitHub Environment approval.
- Write concrete operational **runbooks** under `docs/runbooks/` matching every alert in `deploy/grafana/alerts/` and `docs/ARCHITECTURE.md` §13:
  - `collector-overload.md`
  - `collector-abuse.md`
  - `nats-lag.md`
  - `clickhouse-disk-full.md`
  - `postgres-failover.md`
  - `bad-sdk-release.md` (kill switch + rollback)
  - `connector-outage.md`
  - `data-subject-request.md`

## Rules

- **Storefront fallback guarantee:** Stopping `sc-decision` completely must never prevent an ad from rendering — `sdk` falls back cleanly within 150 ms.
- **Zero plaintext secrets** anywhere in `deploy/` or `.github/workflows/`.
- Validate OpenTofu (`tofu fmt -check`, `tofu validate`) and Dockerfiles in CI.

## How to deliver

- Feature branch, logical commits explaining **why**, one PR titled `Stage 2 infra, live decision service, backups, and operational runbooks`.

## Done means

- `sc-decision` integration tests verify frequency capping, real-time budget exhaustion, holdout determinism, and SDK 150 ms fallback when `sc-decision` stalls.
- Parquet replay CLI rebuilds ClickHouse `events` from archived Parquet files with exact row count parity.
- All Rust, SDK, OpenTofu validate, and CI checks pass.

---

### Orchestrator Review Checklist (for reviewing the PR)

- [ ] **150 ms fallback:** SDK `AbortController` enforces 150 ms hard timeout and sets `decision_source = "fallback"` on timeout/5xx.
- [ ] **Consent boundary in `decision`:** Frequency caps and visitor holdouts never accept or fabricate `visitor_id` when consent is not granted.
- [ ] **Network isolation:** Databases and NATS have zero public firewall exposure in OpenTofu configs.
- [ ] **Secrets hygiene:** Zero credentials, private keys, or real tokens in IaC/Ansible/workflows.
- [ ] **DR proven:** Parquet replay test reconstructs ClickHouse rows idempotently.
