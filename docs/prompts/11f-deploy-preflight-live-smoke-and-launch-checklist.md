# Brief `11f` — Production Go-Live Preflight, Live Smoke Harness & Launch Checklist (`deploy/`)

*Paste everything below the line into your implementing AI on a clean branch off `main` (can run in parallel with `11a`–`11e`).*

---

## 1. Explicit Scope Boundary

* **Goal:** Add deterministic, CI-verified preflight and post-deploy verification scripts plus a single consolidated launch checklist so spinning up **staging** and **production** (and submitting to **Shoptet Doplňky** when intake reopens on **1 February 2027**) has zero manual guesswork:
  1. **`deploy/scripts/preflight.sh`:** Validates a target environment (`staging` or `prod`) before any `tofu apply` or `ansible-playbook`: checks for remaining `REPLACE_ME` tokens in `deploy/tofu/environments/<env>.tfvars`, checks `deploy/tofu/` for forbidden public database/broker ingress (`0.0.0.0/0` or `::/0`), checks `deploy/ansible/playbook.yml` syntax, verifies `.sops.yaml` has real age recipients (when `--strict-secrets` is passed), and checks required env vars (`HCLOUD_TOKEN`, `CLOUDFLARE_API_TOKEN`) when `--live` is passed.
  2. **`deploy/scripts/smoke-live.sh`:** Non-destructive post-deploy verification against live `API_URL`, `COLLECTOR_URL`, and optional `CDN_URL`: verifies HTTPS `/healthz`, `/readyz`, `/llms.txt`, security headers (`Strict-Transport-Security`, `Content-Security-Policy`, `X-Content-Type-Options`), collector CORS `OPTIONS /v1/e` + synthetic `POST /v1/e` schema validation (`400` on malformed payload, `202`/`200` on valid dry-run ping or health check), and R2 CDN cache-control headers.
  3. **`Makefile` targets & CI check:** Add `make preflight` (runs static safety checks even without cloud creds) and `make smoke-live`, plus a fast `deploy-lint` step in `.github/workflows/ci.yml` (`bash -n` + `deploy/scripts/preflight.sh --static-only`) using GitHub-owned `actions/*` only!
  4. **`docs/launch-checklist.md`:** Single-page, end-to-end operator runbook linking infra bring-up (`deploy/tofu` → `deploy/ansible`), backup/restore drill, live smoke test, legal/DPA sign-off, 5–10 friendly Shoptet pilot checks, and the **1 February 2027** Shoptet Marketplace submission package (`docs/shoptet-review.md`).
* **Allowed files to edit:**
  * `deploy/scripts/preflight.sh` *(new executable POSIX/bash script, `chmod +x`)*
  * `deploy/scripts/smoke-live.sh` *(new executable POSIX/bash script, `chmod +x`)*
  * `Makefile` *(add `preflight` and `smoke-live` targets)*
  * `.github/workflows/ci.yml` *(add lightweight `deploy-lint` job — do **NOT** rename or break the required `rust` job id!)*
  * `docs/launch-checklist.md` *(new operator go-live & Shoptet Feb 1, 2027 submission checklist)*
* **Explicitly OUT of scope:** Do **not** commit any real credentials, tokens, domains, IP addresses, or decrypted SOPS secrets. Do **not** use any third-party GitHub Actions (only `actions/checkout@v7` etc., per `AGENTS.md` §7). Do **not** rename the `rust` CI job id.

## 2. Verbatim Contracts & CLI Interfaces

### A. `deploy/scripts/preflight.sh`

```sh
# Usage:
#   deploy/scripts/preflight.sh --static-only
#   deploy/scripts/preflight.sh --env staging [--strict-secrets] [--live]
#   deploy/scripts/preflight.sh --env prod    [--strict-secrets] [--live]
```

Exit codes & checks:
- Always (`--static-only` and `--env <env>`):
  1. Verify zero `0.0.0.0/0` or `::/0` rules exist anywhere in `deploy/tofu/*.tf` (`grep -rnE '(0\.){3}0/0|:{2}/0' deploy/tofu/` must return 0 matches).
  2. Verify `deploy/ansible/group_vars/all/app.yml` has `sc_enable_live_decision: false` (or prints an explicit notice if Phase 2 is intentionally enabled).
  3. Verify no plaintext `deploy/secrets/*.yaml` other than `deploy/secrets/example.yaml` exists in the repo (prevents accidental secret commits).
  4. Verify `bash -n deploy/scripts/preflight.sh deploy/scripts/smoke-live.sh`.
- When `--env <staging|prod>` is passed:
  5. Fail if `deploy/tofu/environments/<env>.tfvars` still contains `REPLACE_ME`.
  6. Fail if `deploy/tofu/backend.hcl` is missing (when `--live` is set).
  7. Fail if `deploy/secrets/<env>.enc.yaml` is missing (when `--strict-secrets` is set).
  8. If `tofu` is on `PATH`, run `tofu fmt -check -recursive deploy/tofu` and `tofu -chdir=deploy/tofu init -backend=false && tofu -chdir=deploy/tofu validate`.

### B. `deploy/scripts/smoke-live.sh`

```sh
# Usage:
#   API_URL=https://app-staging.example.eu \
#   COLLECTOR_URL=https://collect-staging.example.eu \
#   CDN_URL=https://cdn-staging.example.eu \
#   deploy/scripts/smoke-live.sh
```

Checks (using `curl -fsS --max-time 10` only — zero extra dependencies):
1. `GET $API_URL/healthz` → `200`
2. `GET $API_URL/readyz` → `200`
3. `GET $API_URL/llms.txt` → `200` and contains `# merchant`
4. `GET $API_URL/login` → verifies `Strict-Transport-Security`, `Content-Security-Policy`, and `X-Content-Type-Options: nosniff` headers (when URL is `https://`)
5. `GET $COLLECTOR_URL/healthz` → `200`
6. `OPTIONS $COLLECTOR_URL/v1/e` with `Origin: https://example-shop.cz` & `Access-Control-Request-Method: POST` → verifies `204` / `200` and `Access-Control-Allow-Origin`
7. `POST $COLLECTOR_URL/v1/e` with `{}` → verifies `400` (proves schema validation is active without polluting ClickHouse with fake events!)
8. If `CDN_URL` and optional `SMOKE_SHOP_ID` are set: `GET $CDN_URL/v/${SMOKE_SHOP_ID}.json` → `200` and valid JSON containing `"version"` and `"kill"`.

## 3. Critical Traps — Do NOT Do These

* **NEVER use third-party GitHub Actions in `.github/workflows/ci.yml`:** Only GitHub-owned `actions/*` (`actions/checkout@v7`) are permitted under this repo's Actions policy (`AGENTS.md` §7).
* **NEVER rename or alter the required `rust` CI job id** in `.github/workflows/ci.yml`.
* **NEVER commit secrets or real tokens** into `deploy/` or scripts; never echo `$HCLOUD_TOKEN` or `$CLOUDFLARE_API_TOKEN` in stdout/logs.
* **Keep `smoke-live.sh` non-polluting:** Never write fake clean impressions/clicks into a production ClickHouse tenant during smoke tests.

## 4. Ordered Implementation Steps with Checkpoints

1. Write `deploy/scripts/preflight.sh` and `deploy/scripts/smoke-live.sh` (`chmod +x`) with `set -euo pipefail`.
   Checkpoint: `deploy/scripts/preflight.sh --static-only`
2. Add `preflight` and `smoke-live` targets to `Makefile` and add the `deploy-lint` job to `.github/workflows/ci.yml`.
   Checkpoint: `make preflight`
3. Write `docs/launch-checklist.md` covering Infra Bring-Up, Backup/Restore Drill, Legal/Compliance, Friendly Shop Pilot, and Feb 1, 2027 Shoptet Submission.
4. Run verification gates:
   ```sh
   make preflight
   cargo fmt --all --check
   cargo test --workspace
   ```

## 5. Mandatory Test Matrix

| Test Case | Input / Setup | Expected Output / Status |
| :--- | :--- | :--- |
| Static preflight on clean repo | `deploy/scripts/preflight.sh --static-only` | Exits `0`; confirms zero `0.0.0.0/0` / `::/0` ingress and zero unencrypted secret files |
| `REPLACE_ME` detection | `deploy/scripts/preflight.sh --env staging` on current template tfvars | Exits non-zero naming the `REPLACE_ME` lines in `deploy/tofu/environments/staging.tfvars` |
| Unencrypted secret guard | Temp file `deploy/secrets/prod.yaml` present (test & delete) | `preflight.sh --static-only` exits non-zero refusing plaintext secrets |
| `smoke-live.sh` missing env guard | Run `deploy/scripts/smoke-live.sh` without `API_URL` | Exits non-zero immediately with clear usage message |
| CI workflow validity | Inspect `.github/workflows/ci.yml` | Uses `actions/checkout@v7` only, keeps `rust` job id intact, runs `deploy/scripts/preflight.sh --static-only` |

## 6. Orchestrator Review Checklist

- [ ] `deploy/scripts/preflight.sh --static-only` exits `0`.
- [ ] `git grep -n "uses:" .github/workflows/ci.yml` shows **only** `actions/*` (zero third-party actions) and keeps the `rust` job id intact.
- [ ] Zero real credentials, domains, or tokens committed anywhere in `deploy/` or `docs/launch-checklist.md`.
- [ ] `docs/launch-checklist.md` references verified files (`deploy/tofu/README.md`, `deploy/ansible/README.md`, `docs/shoptet-review.md`, `docs/runbooks/`).
