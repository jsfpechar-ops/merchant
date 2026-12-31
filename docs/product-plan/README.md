# Merchant product completion plan

**Product** · Self-serve onsite retail ads for Shoptet merchants in Czechia
and Slovakia. Start with merchants who already have a supplier willing
to fund a promotion. They can sell a homepage or category banner and
show exactly what delivered and what the supplier owes.

**Source baseline** · `d03d40939a6b9613f1167ca881eecc726857b550ab254236722ec2fe0d29e694`.
The four-role launcher, combined mode, migrations and deploy packaging
are merged in [#22](https://github.com/jsfpechar-ops/merchant/pull/22),
[#24](https://github.com/jsfpechar-ops/merchant/pull/24) and
[#25](https://github.com/jsfpechar-ops/merchant/pull/25). The five jobs
on that commit passed in [GitHub Actions](https://github.com/jsfpechar-ops/merchant/actions/runs/52930088098).

## Start here

| File | Purpose |
|---|---|
| [Executor prompt](../../EXECUTOR_PROMPT.md) | Copy into the implementation executor. |
| [Brief 13a](13a-sponsor-campaign.md) | Exact implementation contract for the first PR. |
| [Engineering sequence](engineering.md) | The remaining patches in dependency order, with acceptance tests. |
| [Staging, pilot and operation](launch.md) | Verification, unit economics and launch sign-off. |

The baseline CI proves repository checks. Live staging, release digests,
the merchant journey and a commercial pilot each need separate evidence.
[The design discussion](https://github.com/jsfpechar-ops/merchant/pull/21)
records how the packaging and paid campaign decisions were reached.

## What merchants and sponsors get

| User | Complete experience |
|---|---|
| Merchant | Connect a Shoptet shop, select a suggested eligible placement, choose or create a sponsor, book a CPM rate, cap and flight, upload one image, and preview responsive crops. Save and resume the draft. Publish, see the real storefront status, pause or restore a known-good version. |
| Sponsor | See the advertiser and payer disclosure on the actual ad. Open a scoped report showing verified delivery and spend. Receive an invoice whose charge and credit lines reconcile to the same campaign. |
| Shopper | See a responsive, labeled ad or an eligible house creative. Use the store with denied or withdrawn consent, reduced motion, keyboard input, or a temporarily unreachable Merchant app. Payment steps stay clear. |
| Operator | Build a single versioned artifact, run grouped or per-role processes, validate the deployed version, recover the event path from an outage, restore backups, and roll back using the same persisted state. |

Default the guided path to fixed CPM for paid banners and provide a house
creative for each paid placement. Enter a price in the shop currency and
convert to exact minor units at the app boundary. Display draft, scheduled,
live, paused, complete and error states from persisted records. Show
whether the most recent billing day has closed and distinguish billed
spend, delivered volume and remaining billable budget.

The initial commercial offer has two separate agreements. Merchant can
charge the shop for the add-on under the approved Shoptet billing terms.
The shop and sponsor agree a CPM and cap for the placement. In the pilot,
validate willingness to pay and sponsor renewal before deciding pricing
tiers or payment automation. Verify live pricing, consumer disclosures,
privacy and invoices with the accountable owners.

## Architecture and user experience

- Build the existing `merchant` release binary. Postgres, ClickHouse and
  NATS JetStream provide independent persistence. Use the existing
  role-specific commands when separate processes are useful for capacity
  or failure isolation. Deploy a signed, pinned image with explicit
  migration commands. Choose the production topology after staging
  measurement and the rollback drill.
- Compile and version ad candidates in the control plane. Serve setups and
  creative assets through the platform and CDN. The storefront SDK selects
  locally from the approved candidates and records delivery asynchronously.
  The default placement sends zero live decision calls to Merchant. Keep
  the checkout, consent, accessibility, size and layout-shift requirements
  in [AGENTS.md](../../AGENTS.md) and the [runtime protocol](../RUNTIME-PROTOCOL.md).
- Separate the flow that selects an ad, the measurement that verifies a
  viewable impression and the billing close that posts a charge. Keep
  prices, caps and ledger amounts as integer minor units with an ISO
  currency. Use a fresh paid campaign for the pilot and close a reconciled
  day before treating the ad workflow as commercially ready.
- Use the existing dashboard and Banner Builder. Present the common path as
  Connect shop → Create campaign → Upload and preview → Publish. Let
  merchants progress using normal language such as Budget, Start date and
  Placement. Keep low-level setup controls on their existing screens.
  Record why a campaign is waiting or ineligible so support can trace it to
  the shop, placement and published version.

## Milestones

| Brief | Result | Depends on |
|---|---|---|
| 13a | Dashboard creates a sponsored campaign with a valid same-shop sponsor. | Current main. |
| 13b1 | Campaign-level freeze and cap enforcement, with legacy billing compatibility. | 13a. |
| 13b2 | Invoices and late credits reconcile to the amounts each campaign was charged. | 13b1. |
| 13c | Verified spend, actual CPM and applicable ROAS in reporting and sponsor exports. | 13b2. |
| 13d1 | Resumable first-banner draft with placement, creative, flight and economics. | 13a. |
| 13d2 | Guided publish, real publish status, storefront preview, pause and rollback. | 13d1. |
| 13e1 | Public legal pages and localized setup and support flows. | Current main. |
| 13e2 | Shoptet storefront and install verification, including all supported templates. | Current main; extend with paid flow after 13d2. |
| 13f | Stage one release digest, reconcile a paid rehearsal, compare deployment modes, restore and roll back. | 13b2, 13c, 13d2, 13e1, 13e2. |
| 13g | Friendly pilot and Marketplace readiness, then controlled general availability. | 13f plus operator and legal sign-off. |

The order starts with 13a. Branch an independent brief from current main
when it can be verified without a pending dependency. Apply additive
schema changes before features that depend on them.

### Reuse existing work

- [#13](https://github.com/jsfpechar-ops/merchant/pull/13) has a spend sync
  and reporting join. Review it against the per-campaign ledger, especially
  its current pro-rata allocation of sponsor-day amounts.
- [#17](https://github.com/jsfpechar-ops/merchant/pull/17) is stacked on the
  Advisor UI branch. Reuse the legal and support pieces on a fresh main
  branch and reconcile overlapping dashboard changes.
- [#14](https://github.com/jsfpechar-ops/merchant/pull/14) contains the
  all-template browser matrix and traffic-signal work. Use the fixture
  and browser coverage directly. Treat traffic classification changes as a
  separate measurement decision.
- [#11](https://github.com/jsfpechar-ops/merchant/pull/11) overlaps the
  preflight and smoke already on main through #25. Compare only for
  missing checks the new launch process needs.
- [#16](https://github.com/jsfpechar-ops/merchant/pull/16) is a later,
  placement-specific live decision input. Periodic spend snapshots are
  a useful pacing signal with a known delay.

## What earns the next investment

1. **Sponsored products.** Pilot catalog-backed native cards in category
   or search once the paid banner flow has repeat sponsor demand. Verify
   merchant inventory, product relevance, in-stock fallbacks, price
   accuracy, disclosure and attributable orders.
2. **Live decisions.** Add only to a placement whose contract needs shared
   state or tighter delivery. Use a versioned catalog compiled by the
   publisher, atomic reload and bounded shared counter work. Keep the
   150 ms browser deadline and a fallback eligible without live-only
   conditions. Measure live p95/p99 and cost before increasing rollout.
3. **Auctions.** Release when the eligible winner and clearing price agree
   across delivery, verified usage, billing and reports. The compiler
   currently emits auction metadata while the browser selects by tier,
   pacing and weight, and the ledger uses the configured campaign rate.
4. **More distribution.** Expand to Shopify and general web embed after
   Shoptet onboarding, invoices and support are repeatable. Review
   automation features against the actual needs of pilot merchants.
