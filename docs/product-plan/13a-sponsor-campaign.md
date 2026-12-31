# Brief 13a · Connect a paid campaign to its sponsor

## Outcome and scope

The standard campaign form creates a billable candidate with the same
sponsor identity the publisher uses for its disclosure. Start from the
current main branch. The plan was checked at the baseline in the
[product plan](README.md).

The bug is in [dashboard campaign creation](../../crates/api/src/routes/dashboard.rs).
The handler validates advertiser and payer text, stores both in an audit
record, and inserts the campaign with `sponsor_id: None`. The
[publisher](../../crates/workers/src/publisher.rs) gets the disclosure
from `sponsors`. The [billing close function](../../crates/db/migrations/0008_billing_rates_and_close_targets.sql)
requires a non-null `sponsor_id`.

Allowed paths for this PR:

- `crates/api/src/forms.rs`, `crates/api/src/templates.rs`,
  `crates/api/src/routes/dashboard.rs`, and
  `crates/api/templates/campaigns.html`.
- `crates/db/src/repos/campaigns.rs` and
  `crates/db/src/repos/sponsors.rs`.
- `crates/api/tests/dashboard_flow.rs`, the existing worker publisher
  integration test if it needs the new fixture, and the affected crate
  README files.

Use the existing Postgres schema and current publisher, billing, SDK and
campaign state machine. The implementation uses the existing
`CampaignForm`, `NewCampaign`, `SponsorRow`, `require_write`,
`CreateCampaign` action gate and `campaign.created` audit event.

## HTTP and persistence contract

`GET /campaigns` stays the existing dashboard. The write-enabled form
adds a select named `sponsor_id`. Show the sponsor name and shop in each
option and preserve the sponsor-scoped read-only view. A blank selection
supports creating a sponsor using the existing advertiser and payer fields.

`POST /campaigns` keeps the existing form fields and adds

```rust
#[serde(default)]
pub sponsor_id: Option<String>,
```

| Request | Expected result |
|---|---|
| `kind=house`, sponsor absent or blank | Existing success behavior. Create the draft with `sponsor_id IS NULL`. |
| `kind=house`, sponsor ID present | 422. The form instructs the merchant to clear the sponsor or choose a paid campaign. |
| `kind=sponsor`, selected sponsor ID for the same shop and tenant | 303 to `/campaigns`. Link the draft to that sponsor. Use its saved advertiser and payer. |
| `kind=sponsor`, sponsor blank, both trimmed names supplied | 303 to `/campaigns`. Insert the sponsor and linked draft atomically. Use the advertiser name as the initial sponsor display name. |
| `kind=sponsor`, sponsor blank and either name missing or whitespace | 422. Persist neither record. |
| Selected sponsor ID malformed | 400, following existing numeric form parsing. |
| Selected sponsor ID is zero or negative | 422. |
| Selected sponsor is missing or belongs to a different tenant or shop | 404 with the same response for each case. Persist neither record. |
| Selected sponsor has blank stored disclosure fields | 422. Ask the merchant to supply a sponsor with valid disclosure. |
| Viewer or sponsor attempts a write | 403, retaining the existing role check. |

The initial new sponsor row uses `sponsors.tenant_id`,
`sponsors.shop_id`, `sponsors.name`, `sponsors.advertiser_name` and
`sponsors.payer_name`. Persist `campaigns.sponsor_id` as that row's ID.
Use the repo's explicit `TenantId` and `begin_tenant_tx` for both tables.
Validate an existing sponsor inside the transaction that creates the
campaign, with both tenant and shop constraints. Reuse the campaign INSERT
for both house and sponsored creation. Keep the existing public
`create_campaign(&PgPool, TenantId, &NewCampaign) -> anyhow::Result<i64>`
available to current callers. Include the resolved sponsor ID in the
existing campaign audit record and use the persisted sponsor values for
disclosure. Apply the mutation gate and CSRF middleware through the
normal dashboard route.

## Execution

1. Confirm `main` still has the null sponsor write and read the current
   sponsor and campaign repositories. Add the submitted sponsor ID and
   form options.
2. Extract a transaction-aware campaign insert if needed. Attach a
   same-shop sponsor or create one and insert the campaign inside one
   tenant-scoped transaction. Map validation and missing rows to the
   contract above. Run `cargo test -p sc-db -p sc-api`.
3. Drive the normal HTTP route in the existing live Postgres dashboard
   fixture. Query the stored campaign and sponsor, then use a worker
   fixture to verify compiler disclosure and the billing-target predicate.
   Preserve house campaigns and sponsor portal access rules.
4. Run the existing ignored dashboard tests against disposable migrated
   Postgres and ClickHouse and attach the observed results. Run the four
   Rust checks in [AGENTS.md](../../AGENTS.md) before committing or pushing.

## Acceptance and review

- A selected sponsor is reused. Names sent by a form that selects a sponsor
  leave the selected sponsor's saved disclosure intact.
- A newly created sponsor and draft commit together. Force the campaign
  insert to fail in a controlled test and assert the sponsor insert rolls back.
- Same-tenant wrong-shop and wrong-tenant sponsor IDs each return 404.
  The existing authenticated read and write fixtures cover viewer, sponsor
  and merchant roles.
- A live campaign created through the linked path compiles to an eligible
  paid candidate with the correct advertiser and payer. Seed an eligible
  house fallback in this fixture. The campaign appears in the billing
  close targets with its exact CPM rate and sponsor ID.
- House, malformed and incomplete forms follow the response table. The
  sponsorship fixture can be authored through the normal dashboard route.
- The PR records the tested base revision, targeted checks, required Rust
  checks and the CI integration run.

```sh
cargo test -p sc-api --test dashboard_flow -- --ignored --test-threads=1
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo deny --all-features check
git diff --check
```
