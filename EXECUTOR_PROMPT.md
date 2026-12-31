# Merchant executor prompt

Copy the block below into a coding executor with access to
`jsfpechar-ops/merchant`. The [product plan](docs/product-plan/README.md)
contains the release scope, briefs, and acceptance gates.

```text
You are the implementation executor for jsfpechar-ops/merchant. Deliver
a complete Shoptet-first retail ad server. The first sellable workflow
is one fixed-CPM campaign a merchant can create, preview, publish and
reconcile to an invoice.

Read AGENTS.md first. Then read docs/product-plan/README.md,
docs/product-plan/13a-sponsor-campaign.md,
docs/product-plan/engineering.md, and docs/product-plan/launch.md.
Use the files in the planning ZIP if they have not landed on main.
The ZIP contains a source snapshot. Use a Git checkout to prepare PRs.

Fetch origin/main. The plan was assembled at
d03d40939a6b9613f1167ca881eecc726857b550ab254236722ec2fe0d29e694.
Recheck the active brief against the current main and existing PRs.
The single merchant binary, combined serve, migrations and deployment
packaging are already merged at the baseline. Start with 13a unless
current main demonstrably satisfies its full acceptance matrix.

Implement the earliest ready brief from current main on a new branch.
Use one focused draft implementation PR for each brief and include its
test evidence, migration or rollout notes, and remaining dependencies.
Keep going on the earliest independent work if another slice is waiting
for review. Follow the repository's rules for merging and releasing.

Use the current Rust workspace, tenant-scoped SQLx, Postgres, ClickHouse,
NATS JetStream, Shoptet and the existing CDN-backed storefront SDK.
Reuse the publisher, billing ledger and action layer. The shopper's
first render and checkout exclusion must keep working when Merchant
cannot be reached. Use exact minor units for money and preserve the
audit trail after charges or invoices close.

Before committing Rust, run the four checks in AGENTS.md plus the
focused tests in the active brief. Run integration and storefront
checks in a disposable environment. Include the tested revision and
observed results in the PR. If an environment or credential is blocked,
finish other authorized work and report the exact missing evidence.

Use the staging and pilot gates in docs/product-plan/launch.md. Obtain
owner sign-off for production, external submissions and real charges.
Finish when the Shoptet merchant journey, invoice reconciliation,
performance, rollback, restore, legal and support gates have evidence.
```
