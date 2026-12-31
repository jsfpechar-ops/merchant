# Production launch and Shoptet Marketplace checklist

Use this runbook in order for staging, the friendly pilot, and production. Record the release digest, operator, UTC timestamps, evidence links, and decisions in the launch ticket. Never paste credentials, decrypted SOPS content, real shop data, or private addresses into this file or CI logs. Reserved `.invalid` URLs below are placeholders and must be replaced locally.

## 1. Preflight and EU infrastructure bring-up

- [ ] Start from the reviewed release commit. Run `make preflight` and require the CI `deploy-lint` and `rust` jobs to pass.
- [ ] Resolve every `REPLACE_ME` in the operator-local environment tfvars and backend configuration. Keep real hostnames, account identifiers, addresses, and credentials out of Git.
- [ ] Run `deploy/scripts/preflight.sh --env staging --strict-secrets --live`, then repeat with `--env prod` before the production apply. Do not bypass a placeholder, plaintext-secret, public-ingress, SOPS-recipient, or credential check. The preflight prints line numbers for placeholders, never their values.
- [ ] Follow [`deploy/tofu/README.md`](../deploy/tofu/README.md): confirm EU locations and R2 jurisdiction, a private state bucket, restricted admin CIDRs, and no public Postgres, ClickHouse, NATS, or Valkey ingress. Review a saved plan, especially firewall, public-address, server-count, and volume changes. Serialize applies because the R2 backend has no state locking.
- [ ] Build the real Ansible inventory from `tofu output -json nodes` outside Git. Follow [`deploy/ansible/README.md`](../deploy/ansible/README.md) for WireGuard-first bootstrap, host hardening, data stores, and the app tier. Decrypt secrets only onto tmpfs, use `no_log`, and shred the plaintext file afterwards.
- [ ] Confirm Phase 2 live decisions remain disabled (`sc_enable_live_decision: false`) unless their fallback, capacity, and rollback were separately approved.
- [ ] Record the plan/apply links, inventory location, release digests, and operator sign-off: **____ / ____**.

## 2. Deploy topology, schema gates, and rollback

The application tier runs in one of two topologies, selected by `sc_deploy_mode` in `deploy/ansible/group_vars/all/app.yml`. Both use the same `/var/lib/sc/*` host directories and the same database schemas.

| Mode | Runs | Schema gates before any switch |
|---|---|---|
| `combined` (production target) | One `sc-merchant` container (`merchant serve`) from the `merchant` image | `merchant migrate pg` (owner role) and `merchant migrate ch`, then the ClickHouse `events`, `agg_hourly` and `agg_hourly_mv` check |
| `separate` (default and rollback target) | Four per-role containers: `sc-collector`, `sc-event-sink`, `sc-api`, `sc-workers`, from the per-role images | `migrate-ch` image, then the same ClickHouse verification |

Both modes run `sc-decision` and Valkey only when `sc_enable_live_decision: true`.

- [ ] Confirm the release run published digests for `merchant` and every per-role image (`collector`, `event-sink`, `api`, `workers`, `decision`, `migrate-ch`). Combined mode refuses to start without the `merchant` digest, and separate mode refuses without `migrate-ch`.
- [ ] Deploy staging in `combined` mode first. Confirm the `migrate pg` and `migrate ch` steps succeed in the Ansible output before the `sc-merchant` unit starts. Confirm the legacy `sc-collector`, `sc-event-sink`, `sc-api`, and `sc-workers` units are stopped and disabled. The cutover stops them before anything starts, so ports 8080, 8081, and 8083 never collide.
- [ ] Confirm `sc-merchant` is healthy: `systemctl status sc-merchant`, `docker logs sc-merchant` with no restart loop, and the Grafana pipeline dashboards showing NATS lag and ClickHouse inserts recovering.
- [ ] Rollback: set `sc_deploy_mode: separate` in the operator-local inventory or group vars and redeploy the app tier with the same digests. Ansible stops and disables `sc-merchant`, re-renders the per-role env files and units, and starts the four legacy services on the same `/var/lib/sc/*` directories. The separate-mode `migrate-ch` gate runs again first.
- [ ] Migrations are forward-only and must stay backward-compatible (expand, migrate, contract). Rollback never runs a down-migration. Schema changes made by `merchant migrate pg` must be safe for the per-role binaries, and the rollback drill must confirm that before any contract step ships.
- [ ] Record the topology decision, the release digests, and rollback drill results (time to healthy, lag observed): **____ / ____**.

The combined container's env file contains every allowlisted runtime secret the four roles need. It excludes `MIGRATION_DATABASE_URL` and `VALKEY_URL`, and the migrate gate uses a separate root-only env file. Combined mode does reduce process isolation: a compromise of the one container exposes every role's runtime secrets. Treat that as an accepted trade-off that the security review must sign.

## 3. Backup and restore drills

Complete an isolated restore drill in staging before production and repeat it monthly. Never run a destructive restore against the live data stores.

- [ ] Postgres: confirm pgBackRest repository checks, WAL archiving, and fresh full backups to R2. Restore to a new isolated host, including a point-in-time recovery, then verify schema migrations, tenant RLS isolation, billing-ledger immutability, and expected row counts. Use [`docs/runbooks/postgres-failover.md`](runbooks/postgres-failover.md) for the recovery and verification shape.
- [ ] ClickHouse: restore a nightly R2 backup to an isolated cluster and verify `events`, `agg_hourly`, tenant policies, and reporting queries. Where recovery requires it, rehearse Parquet-archive replay rather than assuming the archive is restorable.
- [ ] R2/CDN: restore a previous known-good loader, setup, and version object in the drill environment. Verify read-back, cache headers, exact purge behavior, and the version/kill response. Keep credentials in the operator secret store.
- [ ] Record backup IDs, restore start/end, measured RPO/RTO, data-loss window, issues, and remediation owner. Link the evidence here: **____**. Use [`docs/runbooks/`](runbooks/) for incident-specific containment, and [`docs/runbooks/bad-sdk-release.md`](runbooks/bad-sdk-release.md) for storefront rollback.

## 4. Release verification and live smoke

- [ ] Deploy staging first. Watch service logs, readiness, queue lag, database health, and alerts, then run the same release procedure for production only after staging passes.
- [ ] Run the live smoke from the operator shell. Set `API_URL`, `COLLECTOR_URL`, `CDN_URL`, and a synthetic numeric `SMOKE_SHOP_ID`, then run `make smoke-live`. For the format, use reserved placeholders such as `https://api-staging.example.invalid`, `https://collector-staging.example.invalid`, and `https://cdn-staging.example.invalid`.
- [ ] Optionally set `SINK_HEALTH_URL`, the event-sink probe. It must be `https://...` or a loopback URL such as `http://127.0.0.1:8083`. Loopback is reachable only on the app host, so run the smoke there over the WireGuard admin path, or leave the variable unset. The script rejects any non-loopback `http://` URL.
- [ ] Require HTTP 200 from API `/healthz`, `/readyz`, `/llms.txt` (including `# merchant`), and `/login`. `/login` must carry `Strict-Transport-Security`, `Content-Security-Policy`, and `X-Content-Type-Options: nosniff`. HSTS is emitted whenever `APP_ENV` is not `dev`.
- [ ] Require collector `/healthz` 200, and collector `/readyz` 200 with a flat JSON body reporting `"status":"ready"` and `"nats_connected":true`. A `spooling` status means NATS is down and the collector is spooling to disk. Treat it as a failed smoke, not a warning.
- [ ] Require collector CORS `OPTIONS /v1/e` to return 204 or 200 with `Access-Control-Allow-Origin`, and the malformed `{}` POST to return 400. The harness sends no valid synthetic impression or click, so collector health and readiness are the non-polluting positive checks.
- [ ] Require the CDN `/v/<shop>.json` response to return 200 with `Cache-Control`, a numeric `version`, and a boolean `kill`. Verify the synthetic shop is the intended one and never substitute a real customer's data for test evidence.
- [ ] When `SINK_HEALTH_URL` is set, require `/healthz` to return exactly `{"status":"ok"}` and `/readyz` to return exactly `{"status":"ready"}`.
- [ ] Exercise the per-shop kill switch and static-setup fallback, confirm recovery within the documented version-check window, and attach smoke output plus dashboard and alert links: **____**. Use [`docs/runbooks/bad-sdk-release.md`](runbooks/bad-sdk-release.md) if verification fails.

## 5. Legal, privacy, and DPA sign-off

- [ ] Privacy counsel has approved the `strict`, `aggregate`, and `full` consent behavior for every launch country. That covers denial by default, withdrawal deletion, and the absence of IP storage, fingerprinting, third-party cookies, and cross-shop visitor identifiers.
- [ ] The controller/processor DPA, sub-processor list, EU processing locations, retention schedule, data-subject request path, and aggregate-only cross-shop benchmarking are signed. Follow [`docs/runbooks/data-subject-request.md`](runbooks/data-subject-request.md) for the operational path.
- [ ] Terms, privacy notice, cookie/CMP guidance, support and incident contacts, sponsor/advertiser transparency, DSA labels, `rel="sponsored"`, EU Omnibus reference-price rules, stock accuracy, accessibility, and the checkout/payment exclusion are approved.
- [ ] Legal/DPA approver, date, and evidence: **____ / ____ / ____**. Any unresolved legal item is a no-go, not a follow-up after launch.

## 6. Friendly Shoptet pilot QA (5–10 shops)

- [ ] Recruit 5–10 friendly Shoptet shops with representative products, templates, languages, currencies, and traffic. Keep the all-template automated matrix as a separate gate; the live pilot does not replace it.
- [ ] Verify install/OAuth consent, token renewal and reconnect, webhook registration, signature, and replay handling, catalog snapshot, product/stock/price updates, and uninstall cleanup with each pilot's explicit permission.
- [ ] On desktop and mobile, check home, category, product, and cart placements, reserved geometry and CLS 0.00, Lighthouse performance drop ≤ 5 points, accessibility ≥ 95, keyboard and reduced-motion behavior, readable unminified SDK delivery, and no ad on checkout or payment steps.
- [ ] Test consent denial and withdrawal, sponsored labels and payer/advertiser visibility, compliant prices and in-stock substitutes, order attribution only when permitted, verified-clean-traffic reporting, and billing behavior.
- [ ] Test collector and API unavailability without storefront breakage, per-shop kill and rollback, support response, and merchant-facing controls. Record each shop's template and page matrix and anonymized feedback in the pilot evidence: **____**.
- [ ] Exit only when all critical and high issues are closed, smoke and restore evidence is current, legal sign-off is complete, and the pilot owner approves: **____ / ____**.

## 7. Shoptet Marketplace submission — 1 February 2027

Shoptet Doplňky intake is planned to reopen on **1 February 2027**. Treat submission as a separate go/no-go gate. This date does not imply review or approval.

- [ ] Update and review [`docs/shoptet-review.md`](shoptet-review.md) in the same PR as any relevant behavior change. Include the complete API-call and frequency table, OAuth and webhook security, template-include payloads and limits, EU R2 artifact paths and cache behavior, and storefront fallback guarantees.
- [ ] Package readable, unminified source and the loader and SDK size-budget results. Include all-template desktop and mobile E2E, CLS, Lighthouse, and accessibility evidence, and the 5–10-shop pilot results.
- [ ] Include listing copy and assets, version and changelog, pricing, support and legal contacts, legal entity and VAT details, terms, privacy notice, DPA and sub-processors, consent behavior, Omnibus, stock, and sponsorship compliance, and security and contact information required by the current intake form.
- [ ] Attach the final preflight, live-smoke, backup and restore, rollback and kill-switch, legal and DPA, and pilot sign-offs. Confirm every URL and credential is supplied through the approved submission or secret channel, never committed here.
- [ ] Submission owner, package evidence, submission UTC timestamp, and Shoptet response: **____ / ____ / ____ / ____**.

## 8. Final production go/no-go

- [ ] Infrastructure, restore, smoke, legal and DPA, pilot, on-call, and rollback owners all explicitly approve the same release digest and the same `sc_deploy_mode`.
- [ ] Any unresolved severity-1 or severity-2 defect, expired drill, unsigned legal item, or failed mandatory check means **no-go**. Record the final decision and the monitoring window: **____**.
