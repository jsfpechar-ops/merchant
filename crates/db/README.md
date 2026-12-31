# sc-db

Postgres 17 data access layer using SQLx (`sqlx::PgPool`), versioned migrations, and row-level security (RLS) tenant scoping.

Every tenant-scoped query function takes `sc_core::TenantId` explicitly and sets `app.tenant_id` transaction-locally (`SET LOCAL`) so Postgres enforces tenant isolation as a second defense layer.

Connector installs live in `repos::connectors`: `upsert_pending_install`,
`store_encrypted_token_and_transition`, `transition_install_state` and
`upsert_shop_metadata_and_domains`. Every state change goes through
`ConnectorInstallState::transition` with `state_version` optimistic locking and an append-only
`state_transitions` row in the same transaction; `UninstallWebhook` also wipes
`encrypted_token` and raises `shops.kill_switch`.

Verified orders and their attribution lifecycle live in `repos::orders` (migration `0009_`):
`upsert_verified_order` (idempotent on `UNIQUE (shop_id, external_id)` and never reopening an
attributed or reversed order), `reverse_verified_order` (`attributed -> reversed` with
`state_version` optimistic locking and a `state_transitions` row), `mark_attributed`,
`mark_expired`, `clear_attribution_pending`, and `pending_orders_for_attribution`, the worker's
cross-tenant claim through the `SECURITY DEFINER` helper `sc_pending_orders_for_attribution(p_limit)`
(`orders` is under `FORCE ROW LEVEL SECURITY`, so no direct cross-tenant read exists).

Merchant SaaS subscriptions live in `repos::subscriptions` (migration `0019_`). Upsert/get/list
operations take `TenantId` and use `begin_tenant_tx`. Signed Stripe webhooks resolve an existing
row by external customer/subscription id through `sc_resolve_stripe_subscription(TEXT, TEXT)`, a
`SECURITY DEFINER` helper; the repository returns no match for empty identifiers and rejects
ambiguous matches rather than guessing a tenant.

Daily billing lives in `repos::billing`. `freeze_sponsor_day_with_campaigns` freezes one sponsor-day
atomically: it locks every campaign of the sponsor on the shop in ID order, writes one immutable
`campaign_usage_snapshots` row per campaign (`0024_`, `billed_gross_minor` capped at that campaign's own
`budget_minor` less its prior billed gross), then the sponsor-day `usage_snapshots` rollup and its
`billing_ledger` charge. A sponsor-day that already has a `usage_snapshots` row, including a legacy day
with no campaign detail, is returned as `Ok(false)` and never touched. Use
`list_campaign_usage_snapshots_for_day` and `list_campaign_usage_snapshots_for_campaign` to read the
detail; legacy days return an empty list.

Each per-campaign `billing_ledger` charge carries `campaign_id` and `billing_day` (`0025_`) and the
reference `usage:{shop}-{sponsor}-c{campaign}-{day}`, so a campaign's charges sum to its sponsor-day
spend. Late SIVT credits for a campaign use `campaign_late_ivt_reference` (`late-ivt:...-v{rule}`) via
`append_campaign_ledger_credit`; legacy sponsor-level credits keep `campaign_id` and `billing_day` NULL.

`first_banner_drafts` (`0026_`) holds one resumable guided first-banner draft per `(tenant_id, shop_id, draft_key)`.
`repos::first_banner_drafts::save_first_banner_draft` writes the draft and the placement, sponsor, campaign,
line item and creative it points at in one transaction, reusing their ids on resubmit. Draft status is
`draft` until the image, sponsor and flight are all valid, then `ready_to_publish`.
`first_banner_drafts::check_first_banner_publish_readiness` lists every reason a publish is refused
(kill switch, incomplete draft, unpublishable campaign or creative, missing House fallback) in one
tenant transaction, so the merchant sees all of them at once.
`list_ledger_entries_for_period` reads the entries whose `billing_day` (or UTC `created_at` date for
legacy rows) falls inside a closed invoice period, and `get_invoice_for_period` looks up an existing
invoice for that sponsor and period so repeat generation returns it unchanged.

## Postgres roles (P0-01)

Production uses two separate Postgres identities:

| Role | Attributes | Purpose |
|---|---|---|
| `sc_owner` | `LOGIN NOSUPERUSER BYPASSRLS NOCREATEDB NOCREATEROLE` | Owns every table and `SECURITY DEFINER` function. Runs migrations via `sc-migrate-pg`. `BYPASSRLS` lets definer functions (e.g. `sc_resolve_session`, `sc_claim_outbox_rows`) resolve rows under `FORCE ROW LEVEL SECURITY` before `app.tenant_id` is known. |
| `sc_app` | `LOGIN NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE` | Runtime role for api/workers. Gets only DML on tables and EXECUTE on the definer functions (granted by migration `0020_role_separation.sql`). Cannot bypass RLS, cannot alter tables or functions. |

Migrations run as a deploy step via `sc-migrate-pg` using `MIGRATION_DATABASE_URL` (the
`sc_owner` identity). The api and workers binaries never run migrations at startup; they
connect with `DATABASE_URL` (the `sc_app` identity). In local dev both variables point at
the same superuser and the distinction is inert.

## How to run migrations

```sh
MIGRATION_DATABASE_URL=postgres://merchant:merchant@127.0.0.1:5432/merchant \
  cargo run -p merchant -- migrate pg
```

`MIGRATION_DATABASE_URL` falls back to `DATABASE_URL` when unset. `sc-migrate-pg` runs the same
`run_migrations_from_env` function and stays available for existing deploy jobs.

## How to test

```sh
cargo test -p sc-db
```

Integration RLS tests run automatically when `DATABASE_URL` points to a running Postgres 17 instance (e.g. `make up && make migrate && cargo test -p sc-db -- --ignored`). The P0-01 tests (`p0_01_runtime_role_resolves_sessions_claims_outbox_and_cannot_bypass_rls`, `p0_01_negative_control_no_bypass_owner_resolves_zero_rows`) provision the `sc_owner`/`sc_app` role pair and verify session resolution, outbox claim, tenant isolation and DDL denial through a connection authenticated as `sc_app`.
