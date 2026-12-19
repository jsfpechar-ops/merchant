# Brief 03c — Dashboard + Analytics v1 (Part 3/4): Axum API, Askama + htmx Dashboard & Banner Builder

*Paste everything below the line into your implementing AI on a fresh branch off `main` after `03a` and `03b` are merged.*

---

You are implementing **PR 3 of 4** for Step 3 (`Dashboard + Analytics v1`): wiring `crates/api` (`sc-api`) into a working merchant dashboard (Askama + htmx) and JSON/CSV/XLSX HTTP API using the repos from `03a` (`sc-db`) and semantic layer from `03b` (`sc-analytics`).

Do **not** implement the background setup compiler or 1-minute pacing loop in `crates/workers` yet (that is `03d`).

## Read first

1. `AGENTS.md` (§4 Tenancy, Money, Ad safety, §5 Rust rules).
2. `crates/db/src/repos/*` (exact function signatures from `03a`).
3. `crates/analytics/src/{compiler,reports,export}.rs` (exact report & export APIs from `03b`).
4. `crates/api/src/main.rs` and `docs/ARCHITECTURE.md` §3, §7, §9b, §11.

## CRITICAL TRAPS — DO NOT DO THESE

- **NEVER allow `DEV_AUTH_BYPASS=true` when `APP_ENV=production`.** If both are set at startup, `sc-api` MUST exit immediately with an error before binding the port!
- **NEVER trust a `tenant_id` from a query param or form body.** Always derive `tenant_id: TenantId` exclusively from the authenticated session (`AuthContext` Axum extractor). Cross-tenant resource lookups return `404 Not Found` (never `403` leaking existence).
- **NEVER buffer large CSV exports in memory.** Stream CSV rows via `axum::body::Body::from_stream` and write an `audit_log` row on every export.
- **NEVER accept non-image uploads or `http:`/`javascript:` creative links.** Validate image magic bytes (PNG, JPEG, WebP, GIF only — reject SVG/HTML!) and call `sc_core::ad_rules::validate_safe_href`.
- **NO npm / SPA build pipeline.** Use `askama` server-rendered HTML templates + `htmx` (serve a pinned vendored `htmx.min.js` from `crates/api/static/` so the dashboard works offline with zero CDN dependency).

---

## Exact Deliverables

### Step 1: Config, Auth Extractor & Security Headers (`crates/api/src/auth.rs`)

- Startup env vars (document defaults in `.env.example`): `API_ADDR`, `DATABASE_URL`, `CLICKHOUSE_URL`, `CLICKHOUSE_DATABASE`, `CLICKHOUSE_USER`, `CLICKHOUSE_PASSWORD`, `MEDIA_DIR` (default `./data/media`), `APP_ENV` (`dev` | `staging` | `production`), `DEV_AUTH_BYPASS` (`false` by default; **hard-fail startup if `APP_ENV == "production" && DEV_AUTH_BYPASS == "true"`**).
- `AuthContext` Axum extractor (`user_id`, `tenant_id: TenantId`, `role`):
  - Reads `sc_session` `HttpOnly; SameSite=Lax` cookie (`Secure` when `APP_ENV != "dev"`), hashes with SHA-256, validates via `sc_db::repos::auth::resolve_session` (the `SECURITY DEFINER` function returning `(id, tenant_id, user_id, expires_at)` from an opaque token hash alone).
  - Unauthenticated HTML requests redirect `303` → `/login`; unauthenticated `/api/*` requests return `401 Unauthorized`.
- Security headers middleware: `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, `Referrer-Policy: strict-origin-when-cross-origin`, and strict CSP (`default-src 'self'; img-src 'self' https:; style-src 'self' 'unsafe-inline'`).

### Step 2: Exact HTTP Route Table (`crates/api/src/routes/`)

| Method | Path | Purpose | Status codes |
|---|---|---|---|
| `GET` | `/healthz`, `/readyz` | Liveness + Postgres/ClickHouse readiness | `200`, `503` |
| `GET` / `POST` | `/login`, `/auth/magic`, `/auth/logout` | Magic-link login (logs link in dev), dev quick-login when `DEV_AUTH_BYPASS=true` | `200`, `303`, `400` |
| `GET` | `/` | Dashboard overview (goal-first wizard if 0 placements, else Overview report) | `200`, `303` |
| `GET` / `POST` | `/shops`, `/shops/{id}/kill-switch` | List/create shop; toggle global shop kill switch (+ audit log + request publish) | `200`, `303`, `404` |
| `GET` / `POST` | `/placements` | List/create placements | `200`, `303`, `422` |
| `GET` / `POST` | `/campaigns`, `/campaigns/{id}/transition` | List/create campaigns (enforces Equativ guardrails + sponsor DSA fields), transition state | `200`, `303`, `404`, `422` |
| `GET` / `POST` | `/campaigns/{id}/line-items` | Create line items (tier 1–4, targeting, schedule in shop TZ) | `200`, `303`, `422` |
| `GET` / `POST` | `/creatives`, `/media/upload`, `/media/{hash}` | Banner builder: upload PNG/JPEG/WebP/GIF (max 5 MB, magic-byte checked, content-hashed filename), set headline/CTA/alt/`https:` href, desktop+mobile crop preview | `200`, `201`, `400`, `413`, `422` |
| `GET` / `POST` | `/publishes`, `/shops/{id}/publish`, `/publishes/{id}/rollback` | Request publish (`request_publish`), view publish history, rollback to prior version | `200`, `303`, `404`, `422` |
| `GET` | `/reports/{report}` | Render any of the 6 standard reports (`overview`, `placements`, `campaigns`, `products`, `breakdown`, `quality`) with date range & IVT toggle | `200`, `400` |
| `GET` | `/api/v1/reports/{report}` | JSON report endpoint (same semantic layer) | `200`, `400`, `401` |
| `GET` | `/api/v1/exports/reports/{report}` | Streamed export (`?format=csv_cz_sk\|csv_rfc\|xlsx&from=...&to=...`); writes `audit_log` row | `200`, `400`, `401` |
| `GET` | `/audit` & `/api/v1/exports/audit` | Activity/audit log table + streamed CSV export | `200`, `401` |

### Step 3: Askama + htmx Templates (`crates/api/templates/`)

Create clean, minimal, accessible HTML templates (no bloated CSS framework needed — a clean ~150-line `static/app.css` works great):
- `base.html` (nav bar: Overview, Campaigns, Banner Builder, Reports, Publishes, Audit Log, Kill Switch badge, Logout)
- `login.html`
- `wizard.html` (goal-first 3 cards: "Promote a banner", "Auto-fill product carousel", "Sponsored placement")
- `campaigns.html`, `banner_builder.html` (live desktop/mobile preview + `https:` href validation feedback), `publishes.html`, `report.html` (KPI summary + filter bar + table + **Export CSV (Excel CZ/SK) / RFC CSV / XLSX** links), `audit.html`.

---

## Mandatory Test Matrix (`crates/api`)

1. Startup guard test: `validate_auth_config("production", true)` returns `Err(...)`.
2. Media upload test: rejects SVG (`<svg ...>`) and HTML (`<html>`) with `400`; accepts valid PNG magic bytes and returns deterministic content hash.
3. Equativ guardrail HTTP test: posting a campaign with `href = "javascript:alert(1)"` or daily-only + pacing returns `422`.
4. Live Postgres + ClickHouse integration test (run in CI `integration` job):
   - Authenticate as Tenant A → create shop, placement, campaign, creative, request publish → query `GET /api/v1/reports/overview` (`200`) → download `GET /api/v1/exports/reports/overview?format=csv_cz_sk` (assert UTF-8 BOM + `;` delimiter + `audit_log` entry created).
   - Authenticate as Tenant B → attempt to toggle Tenant A's kill switch or view Tenant A's campaign → assert `404`; query `GET /api/v1/reports/overview` → assert `0` rows returned.

## Verification commands (ALL must pass)

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo deny --all-features check
```

Open one PR titled `Dashboard v1 (part 3/4): Axum API, Askama + htmx UI, banner builder, and streamed exports`.

---

### Orchestrator Review Checklist

- [ ] `APP_ENV=production` + `DEV_AUTH_BYPASS=true` fails fast before binding.
- [ ] `tenant_id` comes strictly from `AuthContext`, never request params; cross-tenant access returns `404`/empty.
- [ ] Media upload verifies binary magic bytes (rejects SVG/HTML); creative links pass `validate_safe_href`.
- [ ] Every report screen has Export buttons for Excel (CZ/SK), RFC CSV, and XLSX; exports write `audit_log`.
- [ ] Zero `.unwrap()`/`.expect()` outside tests; all CI jobs green.
