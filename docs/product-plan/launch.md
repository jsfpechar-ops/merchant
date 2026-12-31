# Staging, pilot and launch

This is the completion gate for Merchant's first paid Shoptet workflow.
Use the repo's [launch checklist](../launch-checklist.md) for the full
infrastructure and marketplace procedure. The steps below define the
product evidence to add to that release record.

## 13f · Staging release and paid rehearsal

### Prepare and release

- Use an approved isolated staging account and a test shop with a known
  Shoptet template, catalog, legal contacts and access to the actual addon
  integration. Use sanitized fixtures and keep credentials in the
  configured secret store.
- Record the commit SHA, signed image digest, schema versions and current
  deployment topology. Verify the forward-compatible migration and
  roll back to the per-role images on staging against persistent spool,
  archive, media, and schema state. Capture time to healthy and any backlog.
- Run the repo gates and the affected suites. Run `make preflight` and
  environment-specific preflight in the configured operator environment.
  Deploy through the existing signed release path and run
  `make smoke-live` with the staging API, collector and CDN URLs and a
  synthetic smoke shop. Keep the standard smoke free of valid synthetic
  billable events. Run billing fixtures in the isolated paid rehearsal.

```sh
cargo build --release --locked -p merchant
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo deny --all-features check
make preflight
```

Use the [Ansible instructions](../../deploy/ansible/README.md) for
environment variables, schema gates and `sc_deploy_mode`. Keep staging
release evidence separate from CI evidence. Use the actual release
digest for the deployment comparison, restore and rollback exercises.

### Rehearse a complete paid campaign

1. Install the Shoptet add-on on the test shop. Validate shop identity,
   authorization, catalog snapshot and stock updates. Confirm a fresh
   merchant can identify the next action on the dashboard.
2. Select an eligible placement and prepare its house creative. Create
   a sponsor, book a fixed-CPM campaign, upload one image, preview all
   three crops, and publish. Verify the storefront uses the published
   version, appears on the intended page and shows advertiser and payer
   disclosure. Verify desktop, phone, keyboard and reduced motion.
3. Produce known valid viewables, repeated deliveries of the same event
   and invalid traffic in the test dataset. For a CZK fixture, 1,000
   eligible viewables at 15,000 minor units per thousand with a cap of
   10,000 minor units closes at 10,000 minor units (100 CZK). A different
   campaign from the same sponsor, with unused budget, leaves that result
   unchanged. Compare verified delivery, gross, any late credit, net spend,
   the sponsor CSV and the invoice.
4. Pause the paid campaign and verify the house creative takes over.
   Test the kill switch, version propagation, CDN read-back and rollback.
   Test retained ad rendering while the control plane and collector are
   unavailable. Check consent denial and withdrawal and confirm checkout
   pages lack Merchant placements.
5. Interrupt NATS to check spool readiness, recover it, and verify
   eventual sink catch-up and deduplicated persistence. Run shutdown
   while ingestion is active. Restore Postgres, ClickHouse and R2 fixtures
   into isolated targets and verify tenant isolation, event totals,
   billed amounts and a usable previous publish.

Document the exact event fixture, shop timezone, one draft ID, published
versions and ledger amounts. Use test invoices and the agreed dry-run
mechanism for any practice invoice workflow.

### Prove efficiency on the same workload

Compare `separate` and `combined` on identical staging hardware, data
and release revisions. Start with `make load-test` (10,000 events,
5% duplicates) and repeat with realistic pilot traffic, dashboard queries
and a publish active. Record cache state, run duration and offered
versus accepted load so the comparison is repeatable.

| Measure | Evidence and gate |
|---|---|
| Storefront render | Zero live decision calls on default placements. Asset/setup requests use platform or CDN. Verify layout-shift contribution 0.00 and the existing Lighthouse budget on the template matrix. |
| SDK payload | Use the checked-in gzip gates, including the 22,528 B readable base SDK. Include loader and chunk sizes and test the chunk fallback. |
| Ingestion and freshness | Record collector p50/p95/p99, accepted/stored unique events, spool depth and consumer lag. Use the architecture target of under 60 s p95 from event to queryable and the canary loss target under 0.1%. |
| Reports and publishing | Check standard report p95 under 500 ms and the repo's custom-report SLO. Record publish enqueue-to-visible time and pause/rollback propagation. |
| Operating cost | Record combined total application CPU, peak RSS and recovery time for each topology. Track CDN hit rate, origin fetches, bytes sent, broker/disk footprint and storage growth. Project monthly host, storage, backup, egress and monitoring cost at measured pilot volume. State traffic and vendor-price assumptions. |
| Unit economics | Report cost per million accepted measurement events and cost per thousand verified viewables as separate measures with explicit denominators. Compare later pilot months using the same definitions. |

Save raw measurements and the operator's production topology decision.
Keep the separate topology deployable for rollback and capacity needs.
The architecture's cost estimate is a planning input. Publish a cost
range for Merchant only after the actual staging measurements and
current supplier prices are available.

## 13g · Friendly pilot and controlled release

### Pilot readiness and commercial signal

- Recruit a first Shoptet merchant with a supplier already willing to
  fund a real placement. Expand to the 5–10-shop friendly pilot in
  the launch checklist when the first shop completes the core flow.
- Before a shop's real campaign, confirm merchant and sponsor terms,
  currency, CPM price, spend cap, flight, approved consent behavior,
  invoice ownership, privacy notices, DPA, support contact and who can
  activate or pause it. Obtain permission for the pilot and real charges.
- Observe onboarding and the first publish. Record time from connected
  shop to verified live campaign, where the merchant needed help, publish
  failures, campaign close accuracy, support time, supplier willingness
  to repeat, and whether the shop would pay for ongoing use. Keep the
  evidence anonymized when sharing beyond the operating team.
- Verify API usage, install and uninstall, listing copy, localization,
  pricing route, consent and readable SDK against the current Shoptet
  intake criteria. Confirm Marketplace intake timing with Shoptet and
  assemble the approval evidence using
  [the review notes](../shoptet-review.md).

### Launch record

For each item, record an accountable owner, exact release digest, UTC
timestamp, observed result and evidence link. Use owner sign-off for
external submission, real charges and production deployment.

| Gate | Required result |
|---|---|
| Merchant workflow | One merchant can install, create, preview, publish, pause and restore a paid banner from the dashboard. |
| Sponsor reporting | One paid campaign reconciles from verified viewables and price to the cap, sponsor report and immutable invoice. |
| Storefront | Supported templates pass checkout exclusion, disclosure, consent, accessibility, responsive and fallback checks. |
| Release and recovery | Signed digest, staging smoke, backup restore, spool recovery, rollback and supported topology meet the runbook. |
| Legal and support | Approved CZ/SK terms and notices, DPA, support paths and incident ownership, plus the required Shoptet materials. |
| Business | A real commercial pilot provides pricing and adoption evidence. The owner approves the next release cohort. |
| Production | Launch owner signs the go/no-go for that exact digest with monitoring, alert routing and rollback coverage. |

### Operating handoff

The operator monitors readiness, publish failures, invalid traffic,
queue lag, disk, backup freshness and spend-sync lag. The merchant-support
owner handles install problems, creative rejection, delivery questions
and invoice disputes. Trace incidents with a tenant-scoped shop, campaign,
published version and billing day. Use the current
[runbooks](../runbooks/) for rollback, restored data and incident closure.

Plan the first post-launch review around repeat merchant usage, supplier
renewal, time to first live ad, incident burden and contribution margin.
Use those results to choose the next format or platform.
