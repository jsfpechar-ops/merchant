# Brief `09j` — Lean v1 Deploy (Ansible Env Allowlists, Defer `sc-decision`/Valkey) & Legacy Repo Cleanup

*Paste everything below the line into your implementing AI on a clean branch off `main` (after `09a`, `09d`, `09g`, `09h`, and `09i` are merged).*

---

## 1. Explicit Scope Boundary

* **Allowed files to edit or remove:**
  * `deploy/ansible/group_vars/all/app.yml`
  * `deploy/ansible/roles/app/tasks/main.yml`
  * `deploy/ansible/roles/app/templates/sc-service.env.j2`
  * `deploy/dev/docker-compose.yml` *(move `valkey` behind `profiles: ["phase2"]` so `make up` stays lean)*
  * `deploy/secrets/example.yaml`
  * `.env.example`
  * `README.md`
  * `carousel/README.md` *(delete superseded v0 file)*
  * `deploy/litestream.yml` *(delete legacy v1 SQLite file)*
  * `deploy/merchant.service` *(delete legacy v1 `sc-server` unit)*
* **Explicitly out of scope:** Deleting `crates/decision/` from the Cargo workspace (keep the crate building cleanly for Phase 2 while disabling it in v1 production deploys); changing `.github/workflows/ci.yml` required job names (`rust`).

## 2. Verbatim Contracts (Verified Against `main`)

### A. Update Strict Ansible Env Allowlists (`deploy/ansible/group_vars/all/app.yml`, `deploy/secrets/example.yaml`, `.env.example`)

* **Why (GAP-47):** `deploy/ansible/group_vars/all/app.yml` filters every service's env file to an explicit key list (`sc_services.<name>.env`). Without adding the new v1 keys introduced in `09a`–`09i`, production deploys will return `503` on every magic-link login (`RESEND_API_KEY` stripped) and crash `collector` on boot (`DATACENTER_CIDR_LIST_PATH` stripped under `APP_ENV=production`).
* Add the following keys (rendering only keys present and non-empty in `sc_env` inside `sc-service.env.j2` so optional keys never emit blank `KEY=` lines!):
  * **`collector.env`:** add `DATACENTER_CIDR_LIST_PATH`, `DATACENTER_ASN_LIST_PATH`, `BOT_UA_LIST_PATH`, `ALLOW_EMBEDDED_IVT_LISTS`, `COLLECTOR_TRUST_PROXY_HEADERS`.
  * **`event-sink.env`:** add `SINK_HEALTH_ADDR`.
  * **`api.env`:** add `DB_MAX_CONNECTIONS`, `RESEND_API_KEY`, `MAIL_FROM`, `PUBLIC_BASE_URL`, `CDN_DIR`, `CDN_BASE_URL`, `SHOPTET_CLIENT_ID`, `SHOPTET_CLIENT_SECRET`, `SHOPTET_REDIRECT_URI`, `SHOPTET_API_BASE_URL`, `SHOPTET_OAUTH_BASE_URL`, `SHOPIFY_API_KEY`, `SHOPIFY_API_SECRET`, `SHOPIFY_REDIRECT_URI`, `MCP_ISSUER`, `MCP_RESOURCE_METADATA`, `MCP_TOKENS_JSON`, `MCP_ALLOWED_HOSTS`, `AI_BASE_URL`, `AI_API_KEY`, `ADVISOR_MODEL`.
  * **`workers.env`:** add `WORKER_DB_MAX_CONNECTIONS`, `CDN_BASE_URL`, `CLOUDFLARE_ZONE_ID`, `CLOUDFLARE_API_TOKEN`, `CLOUDFLARE_PURGE_TAGS`, `SHOPTET_TEMPLATE_INCLUDE_URL`, `SHOPTET_TEMPLATE_INCLUDE_AUTH_HEADER`, `SHOPTET_CDN_LOADER_URL`, `RESEND_API_KEY`, `MAIL_FROM`.
* Document placeholder entries in `deploy/secrets/example.yaml` (never real secrets!) and ensure `.env.example` lists every new variable with its default.

### B. Defer `sc-decision` & Valkey Out of Default v1 Production (`deploy/ansible/group_vars/all/app.yml`, `deploy/ansible/roles/app/tasks/main.yml`, `deploy/dev/docker-compose.yml`)

* Add `sc_enable_live_decision: false` in `deploy/ansible/group_vars/all/app.yml`.
* Gate Valkey unit installation/start and `sc_services.decision` deployment in `deploy/ansible/roles/app/tasks/main.yml` behind `when: sc_enable_live_decision | bool` so v1 production runs only the 4 lean services (`api`, `collector`, `event-sink`, `workers`) + Postgres 17 + ClickHouse + NATS JetStream (zero Valkey RAM/monitoring/alerting overhead in v1).
* In `deploy/dev/docker-compose.yml`: add `profiles: ["phase2"]` to the `valkey` service so `make up` brings up only Postgres, ClickHouse, NATS, and Grafana LGTM by default (`docker compose --profile phase2 up` still brings up Valkey when testing `sc-decision`).
* Add an Ansible task (or documented file copy path `/var/lib/sc/ivt/`) in `deploy/ansible/roles/app/tasks/main.yml` ensuring `/var/lib/sc/ivt` exists for `DATACENTER_CIDR_LIST_PATH` so operators can drop or cron-refresh the production datacenter CIDR list without editing unit files.

### C. Legacy v0/v1 File Removal & `README.md` Sync

* Delete superseded legacy files:
  * `carousel/README.md` (and empty `carousel/` dir)
  * `deploy/litestream.yml`
  * `deploy/merchant.service`
* Update `README.md`:
  * Sync the build-order status table with merged milestones (`01`–`08` + Wave `09` hardening).
  * Document the lean v1 production topology (**Shoptet + Web-Embed first**, `api` + `collector` + `event-sink` + `workers`, `sc-decision` + Valkey deferred to Phase 2 via `sc_enable_live_decision: true` / `--profile phase2`, Shopify + MCP gated by env vars).

## 3. Critical Traps — Do NOT Do These

* **Do NOT emit empty `KEY=` lines in `sc-service.env.j2` for unset optional secrets** (e.g. `SHOPIFY_API_KEY=` or `MCP_ISSUER=`): wrap optional entries with `{% if key in sc_env and (sc_env[key] | string | length) > 0 %}`.
* **Do NOT delete `crates/decision/` or remove it from root `Cargo.toml`:** `cargo test --workspace` and Phase 2 readiness must stay green.
* **Never commit real credentials or API keys to `deploy/secrets/example.yaml` or `.env.example`.**

## 4. Ordered Implementation Steps with Checkpoints

1. Update `deploy/ansible/group_vars/all/app.yml`, `deploy/ansible/roles/app/tasks/main.yml`, `deploy/ansible/roles/app/templates/sc-service.env.j2`, and `deploy/secrets/example.yaml`.
   Checkpoint: validate YAML syntax (`python3 -c "import yaml, glob; [yaml.safe_load(open(p)) for p in glob.glob('deploy/ansible/**/*.yml', recursive=True)]"`).
2. Gate `valkey` behind `profiles: ["phase2"]` in `deploy/dev/docker-compose.yml`; delete `carousel/README.md`, `deploy/litestream.yml`, `deploy/merchant.service`; update `.env.example` and `README.md`.
3. Run workspace verification checks:
   ```sh
   cargo fmt --all --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   cargo deny --all-features check
   ```

## 5. Mandatory Test Matrix

| Test Case | Input / Setup | Expected Output / Status |
| :--- | :--- | :--- |
| Valid Ansible YAML | Parse all `deploy/ansible/**/*.yml` + `deploy/dev/docker-compose.yml` | Zero YAML syntax errors |
| v1 default skips decision/Valkey | `sc_enable_live_decision: false` in `app.yml` | `decision` and `valkey` tasks skipped; `api`, `collector`, `event-sink`, `workers` deployed |
| Env allowlist completeness | Check `app.yml` against `.env.example` for `RESEND_API_KEY`, `DATACENTER_CIDR_LIST_PATH`, `CLOUDFLARE_API_TOKEN`, `CDN_BASE_URL`, `SINK_HEALTH_ADDR` | All present in their respective service allowlists |
| Legacy files removed | `git status` / file existence check | `carousel/`, `deploy/litestream.yml`, `deploy/merchant.service` removed |

## 6. Orchestrator Review Checklist

- [ ] `sc_enable_live_decision: false` gates `decision` and `valkey` in Ansible; `valkey` uses `profiles: ["phase2"]` in `docker-compose.yml`.
- [ ] `sc-service.env.j2` skips unset/empty optional env vars instead of emitting blank `KEY=`.
- [ ] `api`, `collector`, `event-sink`, and `workers` allowlists in `app.yml` include every new env var from `09a`–`09i`.
- [ ] Legacy `carousel/README.md`, `deploy/litestream.yml`, and `deploy/merchant.service` are deleted and `README.md` reflects the lean v1 topology.
- [ ] All four Rust verification commands (`fmt`, `clippy`, `test`, `deny`) pass with exit code `0`.
