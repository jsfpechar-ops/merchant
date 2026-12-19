# Brief `07b` — Stage 2 IaC (OpenTofu, Ansible, Dockerfiles), Supply-Chain Release Workflow & Operational Runbooks

*Paste everything below the line into your implementing AI on a clean branch off `main` after `07a` is merged.*

---

## 1. Explicit Scope Boundary

* **Files to create or edit**
  * `deploy/docker/` (`Dockerfile.collector`, `Dockerfile.event-sink`, `Dockerfile.api`, `Dockerfile.workers`, `Dockerfile.decision` — multi-stage release builds on minimal non-root images with `HEALTHCHECK`)
  * `deploy/tofu/` (`main.tf`, `variables.tf`, `outputs.tf`, `network.tf`, `compute.tf`, `cloudflare.tf`, `environments/staging.tfvars`, `environments/prod.tfvars` — EU Hetzner Cloud private network + Cloudflare DNS/WAF/R2/Tunnel; parameterized Stage 1 vs. Stage 2 sizing)
  * `deploy/ansible/` (`inventory.example.ini`, `playbook.yml`, `roles/{hardening,wireguard,alloy,nats,postgres,clickhouse}/` — 3-node NATS JetStream, Postgres primary + streaming replica + **pgBackRest WAL archiving to R2**, nightly ClickHouse `BACKUP` to R2, Grafana Alloy OTel forwarding)
  * `.sops.yaml` (SOPS + `age` encryption rules template — **zero real keys or secrets**)
  * `.github/workflows/release.yml` (builds & pushes container images to GHCR, generates SPDX SBOM, deploys to `staging` automatically and `production` behind GitHub Environment approval; GitHub-owned `actions/*` only, `GIT_DEFAULT_HASH: sha256`)
  * `docs/runbooks/` — all 8 operational runbooks matching `deploy/grafana/alerts/` and `docs/ARCHITECTURE.md` §13:
    * `collector-overload.md`
    * `collector-abuse.md`
    * `nats-lag.md`
    * `clickhouse-disk-full.md`
    * `postgres-failover.md`
    * `bad-sdk-release.md`
    * `connector-outage.md`
    * `data-subject-request.md`
* **Explicitly out of scope**
  * Applying OpenTofu / Ansible against real cloud accounts or mutating live infrastructure.
  * Committing any real API tokens, private SSH/age keys, or Cloudflare/Hetzner credentials.
  * Changing Rust application logic (`07a`).

## 2. Verbatim Contracts (Verified Against `main`)

### A. Network & Security Invariants (`deploy/tofu/network.tf`, `docs/ARCHITECTURE.md` §11–§12)

* **Zero public firewall exposure** for Postgres (`5432`), ClickHouse (`8123`/`9000`), NATS (`4222`/`6222`/`8222`), or Valkey (`6379`) — all data stores live strictly inside the Hetzner private network (`10.20.0.0/16`).
* Public ingress to `collector`, `api`, and `decision` goes **exclusively** through Cloudflare Tunnel / Authenticated Origin Pull (no direct public origin ports).
* Admin SSH / Grafana access goes exclusively over WireGuard / Tailscale private network.
* Staging and production use identical OpenTofu modules (`staging.tfvars` vs. `prod.tfvars`), differing only in node sizing, replica counts, and hostnames.

### B. Container Images (`deploy/docker/`)

* Multi-stage builds: builder stage uses pinned Rust stable image compiling `--release --locked --bin <name>`; runtime stage uses `gcr.io/distroless/cc-debian12:nonroot` (or `debian:bookworm-slim` with non-root UID `10001`).
* **Zero secrets baked into `ENV` or `COPY` layers.**
* Every HTTP service (`collector`, `api`, `decision`) defines a `HEALTHCHECK` probing `/healthz`.

### C. Release Workflow (`.github/workflows/release.yml`)

* **MUST set `GIT_DEFAULT_HASH: sha256`** and use **GitHub-owned `actions/*` only** (`actions/checkout@v7`, etc.) — install `cosign` / `syft` / `tofu` directly via checksum-verified release tarballs in `run:` steps (just like `cargo-deny` in `.github/workflows/ci.yml`), because third-party GitHub Actions fail with `startup_failure` under this repo's Actions policy!
* Least-privilege `permissions:` per job (`packages: write`, `id-token: write` only on build/sign job; `contents: read` elsewhere).
* Production deploy job requires `environment: production`.

### D. Operational Runbooks (`docs/runbooks/*.md`)

Every runbook follows the same actionable structure:
1. **Alert / Symptom** (exact Grafana alert name or SLO breach).
2. **Immediate Containment** (copy-paste commands, e.g., kill switch toggle or rate-limit tighten).
3. **Diagnosis** (exact SQL/ClickHouse/NATS/Grafana queries).
4. **Recovery & Verification** (step-by-step restore, e.g., `sc-replay-parquet`, pgBackRest PITR, rollback publish).
5. **Post-Incident Follow-Up**.

## 3. Critical Traps — Do NOT Do These

* **Do NOT use any third-party GitHub Action** in `.github/workflows/release.yml` — install CLI tools via checksum-verified curl downloads inside `run:` steps.
* **Do NOT expose ports `5432`, `8123`, `9000`, `4222`, or `6379` to `0.0.0.0/0` in `deploy/tofu/`.**
* **Do NOT commit real keys, passwords, tokens, or `*.tfvars` secrets** — use placeholder `REPLACE_ME` or SOPS-encrypted template examples only.
* **Do NOT run containers as `root` in `deploy/docker/`.**
* **Do NOT remove or rename the `rust` job in `.github/workflows/ci.yml`.**

## 4. Ordered Implementation Steps With Checkpoints

1. **Dockerfiles (`deploy/docker/`):** Author all 5 multi-stage non-root Dockerfiles and verify syntax/build of at least one binary (`docker build -f deploy/docker/Dockerfile.collector .` or static lint).
2. **OpenTofu & Ansible (`deploy/tofu/`, `deploy/ansible/`, `.sops.yaml`):** Author modules, `staging.tfvars`/`prod.tfvars`, Ansible roles, and `.sops.yaml`, validating with `tofu fmt -check -recursive deploy/tofu` & `tofu validate` (if `tofu` installed) and YAML lint.
3. **Release Workflow & 8 Runbooks (`.github/workflows/release.yml`, `docs/runbooks/*.md`):** Author release pipeline and all 8 runbooks, verifying zero third-party Actions and zero committed secrets.
   * *Checkpoint:* `cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace && cargo deny --all-features check`

## 5. Mandatory Test Matrix

| Test Case | Input | Expected Output / Side Effect |
| :--- | :--- | :--- |
| **Zero public DB firewall rules** | Inspect `deploy/tofu/network.tf` | Zero inbound rules from `0.0.0.0/0` or `::/0` to ports `5432`, `8123`, `9000`, `4222`, `6379` |
| **Non-root Dockerfiles** | Inspect all 5 `deploy/docker/Dockerfile.*` | Every runtime stage specifies non-root `USER` and multi-stage `--locked` build |
| **GitHub Actions policy compliance** | `git grep "uses:" .github/workflows/` | Every `uses:` entry starts with `actions/` |
| **Complete runbook coverage** | `ls docs/runbooks/` | All 8 required runbooks exist with Containment, Diagnosis, and Recovery sections |
| **Zero plaintext secrets** | Scan `deploy/` and `.sops.yaml` | Zero real tokens, private keys, or credentials |

## 6. Orchestrator Review Checklist

- [ ] `git grep "uses:" .github/workflows/` contains **only** `actions/*`.
- [ ] Every `deploy/docker/Dockerfile.*` uses multi-stage builds and a non-root `USER`.
- [ ] Zero public ingress rules exist for Postgres, ClickHouse, NATS, or Valkey in `deploy/tofu/`.
- [ ] All 8 runbooks exist under `docs/runbooks/`.
- [ ] All four Rust checks (`fmt`, `clippy`, `test`, `deny`) remain green.
