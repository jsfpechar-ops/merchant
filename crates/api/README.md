# sc-api

Control-plane HTTP service (Axum + Askama + htmx): the merchant dashboard, the JSON report API,
and streamed CSV/XLSX exports over the `sc-db` repositories and the `sc-analytics` semantic layer.

## Routes

| Method | Path | Purpose |
|---|---|---|
| `GET` | `/healthz`, `/readyz` | Liveness; readiness checks Postgres and ClickHouse |
| `GET`/`POST` | `/login`, `/auth/magic`, `/auth/logout` | Magic-link sign-in (link is logged in dev), logout |
| `GET` | `/` | Goal-first wizard with no placements, otherwise the Overview report |
| `GET`/`POST` | `/shops`, `/shops/{id}/kill-switch` | List/create shops, toggle the kill switch and request a publish |
| `GET`/`POST` | `/placements` | List/create placements |
| `GET` | `/dashboard/shops/{id}/embed` (legacy alias `/shops/{id}/embed`) | Tenant-scoped HTML/PHP, WordPress/WooCommerce, verified-order and visual-picker install snippets |
| `GET`/`POST` | `/campaigns`, `/campaigns/{id}/transition` | Campaigns with Equativ guardrails, DSA sponsor disclosure, and links to an existing sponsor of the same shop |
| `GET`/`POST` | `/campaigns/{id}/line-items` | Line items (tier 1–4, targeting) |
| `GET`/`POST` | `/creatives`, `/media/upload`, `/media/{hash}` | Banner builder with magic-byte checked images |
| `GET`/`POST` | `/first-banner` | Guided first paid banner: one resumable draft per shop (`draft_key`), saved in place so a resubmit never duplicates rows; 422 with field errors, no rows written on invalid input |
| `POST` | `/first-banner/publish` | Publish the saved banner after the readiness check (kill switch, complete draft, House fallback). A refused publish returns 422 and writes nothing; a publish already in flight is not re-enqueued |
| `POST` | `/first-banner/pause` | Pause the live paid campaign and republish the storefront without it (House fallback takes over) |
| `POST` | `/first-banner/rollback` | Roll back to the previous live setup as the next version; refused (422) if that setup would revive a paused or ended campaign |
| `GET`/`POST` | `/publishes`, `/shops/{id}/publish`, `/publishes/{id}/rollback` | Publish history, requests and rollback |
| `GET` | `/reports/{report}` | Any of the six standard reports |
| `GET` | `/api/v1/reports/{report}` | Same report as JSON |
| `GET` | `/api/v1/exports/reports/{report}` | Streamed `csv_cz_sk`, `csv_rfc` or `xlsx` export |
| `GET` | `/audit`, `/api/v1/exports/audit` | Activity log and its CSV export |
| `GET` | `/billing` | Merchant plan/status; optional Stripe actions only for standalone `web_embed` tenants |
| `POST` | `/billing/checkout`, `/billing/portal` | Owner-only, CSRF-checked Stripe Checkout and Customer Portal redirects |
| `GET` | `/connectors/shoptet/install` | Owner/admin consent start: `PendingAuth` row + sealed `state` cookie, `303` to Shoptet |
| `GET` | `/connectors/shoptet/callback` | Constant-time `state` check, token exchange (never inside a transaction), `ShopInfo`/domains, webhook registration, `303` to `/shops` |
| `POST` | `/v1/webhooks/shoptet` | HMAC-verified platform webhooks, including `addon:uninstall` teardown |
| `POST` | `/v1/webhooks/stripe` | Signature-verified Checkout and subscription events, applied idempotently |
| `POST` | `/invoices/generate` | Owner/admin only (`403` for other sessions). Issues one invoice per shop, sponsor and period from the ledger entries whose billing day falls inside that period; returns the existing invoice unchanged if one exists. `422` for an empty period or one that mixes currencies |
| `GET` | `/invoices/{id}`, `/invoices/{id}/export.csv` | Issued invoice with its lines (charges and credits, each with campaign and billing day when present) in HTML or `csv_rfc`; another sponsor's invoice answers `404` |

## Security invariants

- The tenant is derived **only** from the opaque `sc_session` cookie, resolved through
  `sc_db::repos::auth::resolve_session` (a `SECURITY DEFINER` function, because `sessions`
  keeps `FORCE ROW LEVEL SECURITY`). No route reads a `tenant_id` from a parameter or body.
- Cross-tenant resources answer `404`, never `403`, so existence does not leak.
- `DEV_AUTH_BYPASS=true` with `APP_ENV=production` aborts startup before the listener binds.
- Uploads are decoded and validated by `sc_creative::validate_upload` (PNG/JPEG/WebP only, 600–8000 px
  per side, 5 MiB) before they are stored or become a row; SVG, HTML and GIF are rejected, and a
  decompression bomb is refused on its header. Each accepted file is mirrored atomically to
  `{CDN_DIR}/m/{hash}.{ext}` and stored with the absolute `CDN_BASE_URL` asset URL when one is
  configured. Creative links must pass `sc_core::ad_rules::validate_safe_href`.
- Every export appends an `audit_log` row and streams row by row, capped at 10,000 inline rows;
  larger ranges belong to `export_jobs`.
- The Shoptet OAuth `state` cookie is sealed with `TOKEN_ENCRYPTION_KEY` and compared in constant
  time before any database write or upstream call; the access token is encrypted with
  `sc_db::crypto::encrypt_with_env_key` and never stored in plaintext.
- Stripe billing is optional and limited to tenants whose shops are all `web_embed`. Checkout and
  portal mutations are owner-only and pass the same origin CSRF gate as other dashboard writes.
  Shoptet and Shopify remain platform-billed. Stripe webhook HMAC and its 300-second replay window
  are verified before JSON parsing or Postgres access; secret keys are redacted in `Debug` output.

## How to run

```sh
DATABASE_URL=postgres://merchant:merchant@127.0.0.1:5432/merchant \
APP_ENV=dev \
API_ADDR=127.0.0.1:8080 \
cargo run -p sc-api
```

The same role runs through the single `merchant` binary, with an identical startup path:

```sh
cargo run -p merchant -- serve --role api
```

## How to test

```sh
cargo test -p sc-api
# live Postgres + ClickHouse (CI `integration` job)
DATABASE_URL=... CLICKHOUSE_URL=... cargo test -p sc-api -- --ignored
```
