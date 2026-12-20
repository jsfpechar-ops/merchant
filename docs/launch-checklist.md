# Production launch and Shoptet Marketplace checklist

Use this runbook in order for staging, the friendly pilot, and production. Record the release digest, operator, UTC timestamps, evidence links, and decisions in the launch ticket; never paste credentials, decrypted SOPS content, real shop data, or private addresses into this file or CI logs. Reserved `.invalid` URLs below are placeholders and must be replaced locally.

## 1. Preflight and EU infrastructure bring-up

- [ ] Start from the reviewed release commit; run `make preflight` and require the CI `deploy-lint` and `rust` jobs to pass.
- [ ] Resolve every `REPLACE_ME` in the operator-local environment tfvars and backend configuration. Keep real hostnames, account identifiers, addresses, and credentials out of Git.
- [ ] Run `deploy/scripts/preflight.sh --env staging --strict-secrets --live`, then repeat with `--env prod` before the production apply. Do not bypass a placeholder, plaintext-secret, public-ingress, SOPS-recipient, or credential check.
- [ ] Follow [`deploy/tofu/README.md`](../deploy/tofu/README.md): confirm EU locations and R2 jurisdiction, a private state bucket, restricted admin CIDRs, and no public Postgres, ClickHouse, NATS, or Valkey ingress. Review a saved plan, especially firewall, public-address, server-count, and volume changes; serialize applies because the R2 backend has no state locking.
- [ ] Build the real Ansible inventory from `tofu output -json nodes` outside Git. Follow [`deploy/ansible/README.md`](../deploy/ansible/README.md) for WireGuard-first bootstrap, host hardening, data stores, and the app tier. Decrypt secrets only onto tmpfs, use `no_log`, and shred the plaintext file afterwards.
- [ ] Deploy application containers by immutable digest. Confirm Phase 2 live decisions remain disabled unless their fallback, capacity, and rollback were separately approved.
- [ ] Record the plan/apply links, inventory location, release digests, and operator sign-off: **____ / ____**.

## 2. Backup and restore drills

Complete an isolated restore drill in staging before production and repeat it monthly; never run a destructive restore against the live data stores.

- [ ] Postgres: confirm pgBackRest repository checks, WAL archiving, and fresh full backups to R2. Restore to a new isolated host, including a point-in-time recovery, then verify schema migrations, tenant RLS isolation, billing-ledger immutability, and expected row counts. Use [`docs/runbooks/postgres-failover.md`](runbooks/postgres-failover.md) for the recovery and verification shape.
- [ ] ClickHouse: restore a nightly R2 backup to an isolated cluster and verify `events`, `agg_hourly`, tenant policies, and reporting queries. Where recovery requires it, rehearse Parquet-archive replay rather than assuming the archive is restorable.
- [ ] R2/CDN: restore a previous known-good loader, setup, and version object in the drill environment; verify read-back, cache headers, exact purge behavior, and the version/kill response. Keep credentials in the operator secret store.
- [ ] Record backup IDs, restore start/end, measured RPO/RTO, data-loss window, issues, and remediation owner. Link the evidence here: **____**. Use [`docs/runbooks/`](runbooks/) for incident-specific containment and [`docs/runbooks/bad-sdk-release.md`](runbooks/bad-sdk-release.md) for storefront rollback.

## 3. Release verification and live smoke

- [ ] Deploy staging first, watch service logs, readiness, queue lag, database health, and alerts, then run the same release procedure for production only after staging passes.
- [ ] Set `API_URL`, `COLLECTOR_URL`, `CDN_URL`, and a synthetic numeric `SMOKE_SHOP_ID` in the operator shell, then run `make smoke-live`. For example, use reserved placeholders such as `https://api-staging.example.invalid`, `https://collector-staging.example.invalid`, and `https://cdn-staging.example.invalid` only as a format guide.
- [ ] Require HTTP 200 from API `/healthz`, `/readyz`, `/llms.txt` (including `# merchant`), `/login`, and collector `/healthz`; require the HSTS, CSP, and `X-Content-Type-Options: nosniff` headers on `/login`.
- [ ] Require collector CORS `OPTIONS /v1/e` to return 200/204 with `Access-Control-Allow-Origin`, and malformed `{}` to return 400. The harness sends no valid synthetic impression or click; collector health is the non-polluting positive check.
- [ ] Require the CDN `/v/<shop>.json` response to return 200 with `Cache-Control` and numeric `version` plus boolean `kill` fields. Verify the synthetic shop is the intended one and never substitute a real customer's data for test evidence.
- [ ] Exercise the per-shop kill switch and static-setup fallback, confirm recovery within the documented version-check window, and attach smoke output plus dashboard/alert links: **____**. Use [`docs/runbooks/bad-sdk-release.md`](runbooks/bad-sdk-release.md) if verification fails.

## 4. Legal, privacy, and DPA sign-off

- [ ] Privacy counsel has approved the `strict`, `aggregate`, and `full` consent behavior for every launch country, including denial by default, withdrawal deletion, and the absence of IP storage, fingerprinting, third-party cookies, and cross-shop visitor identifiers.
- [ ] The controller/processor DPA, sub-processor list, EU processing locations, retention schedule, data-subject request path, and aggregate-only cross-shop benchmarking are signed. Follow [`docs/runbooks/data-subject-request.md`](runbooks/data-subject-request.md) for the operational path.
- [ ] Terms, privacy notice, cookie/CMP guidance, support and incident contacts, sponsor/advertiser transparency, DSA labels, `rel="sponsored"`, EU Omnibus reference-price rules, stock accuracy, accessibility, and the checkout/payment exclusion are approved.
- [ ] Legal/DPA approver, date, and evidence: **____ / ____ / ____**. Any unresolved legal item is a no-go, not a follow-up after launch.

## 5. Friendly Shoptet pilot QA (5–10 shops)

- [ ] Recruit 5–10 friendly Shoptet shops with representative products, templates, languages, currencies, and traffic. Keep the all-template automated matrix as a separate gate; the live pilot does not replace it.
- [ ] Verify install/OAuth consent, token renewal and reconnect, webhook registration/signature/replay handling, catalog snapshot, product/stock/price updates, and uninstall cleanup with each pilot's explicit permission.
- [ ] On desktop and mobile, check home/category/product/cart placements, reserved geometry and CLS 0.00, Lighthouse performance drop ≤ 5 points, accessibility ≥ 95, keyboard/reduced-motion behavior, readable unminified SDK delivery, and no ad on checkout/payment steps.
- [ ] Test consent denial and withdrawal, sponsored labels and payer/advertiser visibility, compliant prices and in-stock substitutes, order attribution only when permitted, verified-clean-traffic reporting, and billing behavior.
- [ ] Test collector/API unavailability without storefront breakage, per-shop kill and rollback, support response, and merchant-facing controls. Record each shop's template/page matrix and anonymized feedback in the pilot evidence: **____**.
- [ ] Exit only when all critical/high issues are closed, smoke and restore evidence is current, legal sign-off is complete, and the pilot owner approves: **____ / ____**.

## 6. Shoptet Marketplace submission — 1 February 2027

Shoptet Doplňky intake is planned to reopen on **1 February 2027**. Treat submission as a separate go/no-go gate; this date does not imply review or approval.

- [ ] Update and review [`docs/shoptet-review.md`](shoptet-review.md) in the same PR as any relevant behavior change. Include the complete API-call/frequency table, OAuth and webhook security, template-include payloads and limits, EU R2 artifact paths/cache behavior, and storefront fallback guarantees.
- [ ] Package readable, unminified source and the loader/SDK size-budget results; all-template desktop/mobile E2E, CLS, Lighthouse, and accessibility evidence; and the 5–10-shop pilot results.
- [ ] Include listing copy and assets, version/changelog, pricing, support and legal contacts, legal entity/VAT details, terms, privacy notice, DPA/sub-processors, consent behavior, Omnibus/stock/sponsorship compliance, and security/contact information required by the current intake form.
- [ ] Attach the final preflight, live-smoke, backup/restore, rollback/kill-switch, legal/DPA, and pilot sign-offs. Confirm every URL and credential is supplied through the approved submission/secret channel, never committed here.
- [ ] Submission owner, package evidence, submission UTC timestamp, and Shoptet response: **____ / ____ / ____ / ____**.

## 7. Final production go/no-go

- [ ] Infrastructure, restore, smoke, legal/DPA, pilot, operational-on-call, and rollback owners all explicitly approve the same release digest.
- [ ] Any unresolved severity-1/severity-2 defect, expired drill, unsigned legal item, or failed mandatory check means **no-go**. Record the final decision and monitoring window: **____**.
