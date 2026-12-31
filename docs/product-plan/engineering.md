# Engineering sequence after sponsor wiring

Use one focused PR per numbered brief. Verify the current function
signatures, migrations and fixtures against the PR base before editing.
The exact first PR is [13a](13a-sponsor-campaign.md).

## 13b1 · Enforce the agreed cap per campaign

**Scope** · Campaign billing close, the affected Postgres migration and
repositories, and billing integration tests. The
[current worker](../../crates/workers/src/billing.rs) prices usage by
campaign, then sums it by sponsor and applies a pooled sponsor cap.
Use the documented shop-local day and the existing verified ClickHouse
usage. Preserve integer CPM and CPC helpers.

**Contract** · Keep campaign/day verified counts and billed gross as
immutable detail keyed by tenant, shop, campaign and billing day. Resolve
the campaign currency from the typed persisted contract. For each campaign
with a positive cap, charge the smaller of verified gross and its own
remaining cap. Derive remaining cap from already frozen gross of that
campaign. A zero legacy cap keeps its existing uncapped meaning. The
guided paid offer will require a positive cap. Freeze the campaign detail
and its current sponsor/day rollup atomically. Serialize closes that can
draw on the same cap, make retries idempotent, and keep bounded,
tenant-scoped reads across campaigns in one shop-day.

Apply an additive migration. First exercise fresh and previously migrated
databases. Expose old sponsor/day totals as sponsor-level history. A
historical sponsor snapshot cannot establish older campaign charges. Use
an operator-reviewed boundary and fresh pilot campaigns. Resolve any
remaining cap for an active legacy campaign from known records before
enabling the new close for that campaign.

| Fixture | Expected result |
|---|---|
| A and B have one sponsor. A has a cap of 10,000 minor and 15,000 verified gross. B has a cap of 100,000 and zero verified gross. | Freeze 10,000 for A and zero for B. Sponsor/day total is 10,000. |
| A later receives more billable delivery after its cap is spent | Preserve the verified delivery count and freeze zero additional gross. |
| A job crashes mid-close, retries, or overlaps a second worker | The stored campaign detail and sponsor rollup reconcile exactly once. |
| Duplicate, invalid, and outside-grace stale delivery joins valid delivery | Each eligible verified event is counted according to the existing close rules. |
| Old frozen sponsor/day has no campaign detail | Preserve the row and its total. Campaign spend is unavailable for that day. |
| Same-day activity on both sides of Prague daylight saving and activity for another tenant | Use the shop-local billing boundary and keep tenant totals isolated. |

Run the existing [live billing close suite](../../crates/workers/tests/billing_close.rs)
and repo-required checks. Include migration, compatibility and concurrency
evidence in the PR.

## 13b2 · Tie invoice and credit lines to closed charges

**Scope** · Existing invoice and late-IVT billing paths, append-only
ledger detail, printable invoice/export and tests.

**Contract** · The invoice reads frozen gross and approved credits for its
period from the reconciled ledger. Tie new charge and credit detail back to
the campaign and frozen day. A late fraud credit offsets only the amount
that campaign was charged and applies once per existing idempotent credit
reference. Keep prior issued invoices immutable. Show a later adjustment
as a separate ledger entry. Treat older sponsor-only records as
sponsor-level invoice lines. A repeated issue action for the same billable
period must preserve the stable invoice and its amount.

**Verify** · A 10,000-minor gross invoice equals the sum of its campaign
lines. A 2,000-minor eligible late credit appears exactly once in the
ledger under retry and does not change the original invoice. A larger
fraud finding credits at most the amount previously charged. Test
capped, uncapped, zero-delivery and multi-campaign days, period edges,
currency and sponsor scope. Reconcile HTML and CSV totals. Check
[worker billing](../../crates/workers/src/billing.rs) and
[API invoices](../../crates/api/src/routes/invoices.rs) through their
actual entry points.

## 13c · Use billed spend in merchant and sponsor reports

**Scope** · ClickHouse spend migration, synchronization from the
authoritative Postgres close and credit records, semantic layer, reports
and exports. Evaluate [draft #13](https://github.com/jsfpechar-ops/merchant/pull/13)
against 13b's exact campaign detail before borrowing its migration or
query wiring.

**Contract** · Use the exact billed campaign-day detail for spend and
credits. Materialize or synchronize it idempotently after commit with a
bounded catch-up path. Aggregate activity and spend independently at
compatible grains before joining. Show data freshness and unavailable
values when a report's filters or dates cannot support a real amount.
Use verified counts for billed CPM and use verified attributed revenue
and supported spend for applicable ROAS. Preserve the existing metric IDs
and report API compatibility. Distinguish settled spend from ongoing
delivery and avoid treating absent campaign detail as zero spend.

**Verify** · Repeated sync and a transient ClickHouse failure converge
to the same numbers. Compare the same sponsor, campaign, day and
currency across the merchant report, sponsor report, CSV and invoice.
Exercise incompatible groupings, unavailable historical detail, zero
denominators, late credits and cross-tenant isolation. Measure common
reports on realistic pilot data and check the existing report SLO.

## 13d1 · Save and resume the first banner draft

**Scope** · Dashboard, selected placement preset, campaign authoring
and Banner Builder. Reuse `/campaigns`, `/creatives` and
`POST /media/upload` behind a guided merchant flow. Propose the exact
new form and route contract on the implementation PR after reconciling
dashboard code on main.

**Contract** · Once a shop is connected, let the merchant create a
single draft for a chosen shop. Show an eligible suggested placement,
sponsor, flight in the shop timezone, fixed CPM, positive spend cap,
one image, destination and accessible text. Convert validated display
money to integer minor units with the configured currency scale. Store
timestamps as UTC and let the merchant confirm the local flight.
Reuse validated image processing and desktop/tablet/mobile previews.
Require a deliberate change to advanced placement or crop options.

Persist the draft, scope it to the authorized shop and use retry-safe
writes. Reuse the existing campaign, placement, line item and creative
records. Support resume and corrections after a validation or storage
failure. Keep placement and sponsor lookups tenant- and shop-scoped.

**Verify** · A new merchant with a connected shop produces a draft from
one image. Refresh, back navigation and duplicate submit resolve to the
same draft and associations. Invalid address, upload, timezone, price
or cross-shop selection receives a clear field error. An interrupted or
failed upload leaves a resumable draft. Desktop, tablet and phone
previews match the selected placement.

## 13d2 · Publish with a visible storefront result

**Scope** · Guided confirmation and status, existing action gate,
publisher and status views. Use the current publish state machine, outbox,
versioning and rollback operation.

**Contract** · A publish requires an eligible house fallback and a
valid linked paid campaign, placement and creative. Explain any missing
requirement before submitting. Provide one explicit publish action and
a storefront preview link. Derive live status from persisted publish
verification. Keep publish retry idempotent and available after an
actionable failure. Pause paid delivery through the normal state
transition and verify the resulting version. Use the existing rollback
path to restore the prior known-good setup.

**Verify** · An approved banner goes from draft through queued and verified
live; a failing CDN or platform write shows an actionable state and
permits safe retry. Pending, paused and expired campaigns yield the
appropriate fallback. Repeated publish, pause and rollback checks
preserve monotonic versions. Pass checkout and consent checks on real
storefront code.

## 13e1 · Legal pages and localized support

**Scope** · Public legal pages, authenticated help, configuration and
merchant navigation. Rebase the applicable parts of
[draft #17](https://github.com/jsfpechar-ops/merchant/pull/17) onto main.

**Contract** · Provide public `/legal/privacy`, `/legal/terms` and
`/legal/dpa`. Reuse the existing help proposal at `/help?lang=en|cs|sk`
and an authenticated support action. Give support enough context to
identify the affected shop and publish version while keeping credentials,
shopper identifiers and unnecessary personal data out of messages. Use
approved legal entity, contacts and subprocessors in published content.

**Verify** · The legal pages respond without authentication. Localized help
links resolve. Protected support actions check merchant role and shop
scope. Test language fallback, input validation and success/error states.
Obtain accountable legal sign-off on the text and behavior for launch.

## 13e2 · Complete the Shoptet verification matrix

**Scope** · Existing SDK and browser test suite and Shoptet install smoke.
Evaluate the all-template work in
[draft #14](https://github.com/jsfpechar-ops/merchant/pull/14).

**Contract** · Test the supported Shoptet templates on desktop and mobile
with the actual readable SDK. Add the guided paid fixture after 13d2.
Exercise consent denial and withdrawal, isolated sponsorship disclosure,
checkout exclusion, in-stock fallbacks, click destination, responsive
geometry, keyboard use, visual stability and kill/rollback behavior.
Test install and uninstall in staging with an approved test shop.

**Verify** · Preserve the repository's existing gzip and performance
budgets. Run the SDK and Playwright/Lighthouse CI gates including the
fallback path with the API and collector unavailable. A failed gate
names the template, device and scenario. Extend the proof with the paid
rehearsal in [the launch plan](launch.md).
