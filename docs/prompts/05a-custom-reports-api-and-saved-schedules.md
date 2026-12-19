# Brief `05a` — Custom Report Builder, Saved/Scheduled Reports & Versioned Reporting REST API

*Paste everything below the line into your implementing AI on a clean branch off `main` after `04f` (`0009_`) is merged.*

---

## 1. Explicit Scope Boundary

* **Files to create or edit**
  * `crates/db/migrations/0010_saved_reports_and_api_keys.sql` (RLS-enforced `saved_reports`, `scheduled_reports`, and `api_keys` tables + `SECURITY DEFINER` `sc_resolve_api_key(BYTEA)` and `sc_due_scheduled_reports(INTEGER)` with `REVOKE ALL ... FROM PUBLIC`)
  * `crates/db/src/repos/reports.rs` and `crates/db/src/repos/mod.rs` (tenant-scoped CRUD for `saved_reports`, `scheduled_reports`, and SHA-256-hashed scoped `api_keys`)
  * `crates/analytics/metrics.yaml`, `crates/analytics/src/registry.rs`, and `crates/analytics/src/compiler.rs` (extend semantic layer with sponsor/quality metrics & comparison periods: `previous_period`, `yoy`; zero raw SQL from callers)
  * `crates/api/src/auth.rs`, `crates/api/src/routes/reports.rs`, `crates/api/src/lib.rs`, and `crates/api/templates/report_builder.html` (Custom Report Builder UI via Askama + htmx, saved/scheduled report routes, `POST /api/v1/reports/run`, `POST /api/v1/reports/export.csv`, scoped Bearer API-key authentication)
  * `crates/workers/src/scheduled_reports.rs`, `crates/workers/src/config.rs`, `crates/workers/src/lib.rs`, and `crates/workers/src/main.rs` (scheduled report runner + daily Parquet export job)
  * `docs/openapi-reporting.yaml` (OpenAPI 3.1 spec covering `/api/v1/reports/*` and `/api/v1/exports/*`)
* **Explicitly out of scope**
  * Sponsor portal RBAC & share links (`05b`).
  * SIVT pipeline & Traffic Quality dashboard (`05c`).
  * Billing day state machine & invoicing (`05d`).

## 2. Verbatim Contracts (Verified Against `main`)

### A. Postgres Migration `crates/db/migrations/0010_saved_reports_and_api_keys.sql`

```sql
-- Step 5a: saved custom reports, scheduled deliveries, and scoped Reporting API keys.
CREATE TABLE saved_reports (
    id          BIGSERIAL PRIMARY KEY,
    tenant_id   BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id     BIGINT REFERENCES shops(id) ON DELETE CASCADE,
    name        TEXT NOT NULL,
    spec_json   JSONB NOT NULL,
    created_by  TEXT NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE scheduled_reports (
    id               BIGSERIAL PRIMARY KEY,
    tenant_id        BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    saved_report_id  BIGINT NOT NULL REFERENCES saved_reports(id) ON DELETE CASCADE,
    cadence          TEXT NOT NULL CHECK (cadence IN ('daily', 'weekly', 'monthly')),
    format           TEXT NOT NULL CHECK (format IN ('csv', 'xlsx', 'parquet')),
    destination_kind TEXT NOT NULL CHECK (destination_kind IN ('email', 'bucket')),
    destination_cfg  JSONB NOT NULL DEFAULT '{}'::jsonb,
    next_run_at      TIMESTAMPTZ NOT NULL,
    last_run_at      TIMESTAMPTZ,
    active           BOOLEAN NOT NULL DEFAULT TRUE,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE api_keys (
    id           BIGSERIAL PRIMARY KEY,
    tenant_id    BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    name         TEXT NOT NULL,
    key_prefix   TEXT NOT NULL,
    token_hash   BYTEA NOT NULL UNIQUE, -- SHA-256 of raw bearer token; raw token never stored
    scopes       JSONB NOT NULL DEFAULT '["reports:read"]'::jsonb,
    revoked_at   TIMESTAMPTZ,
    last_used_at TIMESTAMPTZ,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- Enable + FORCE RLS matching 0001_init.sql
DO $$
DECLARE tbl TEXT;
BEGIN
    FOREACH tbl IN ARRAY ARRAY['saved_reports', 'scheduled_reports', 'api_keys'] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', tbl);
        EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', tbl);
        EXECUTE format(
            'CREATE POLICY %I ON %I USING (tenant_id = NULLIF(current_setting(''app.tenant_id'', true), '''')::BIGINT) WITH CHECK (tenant_id = NULLIF(current_setting(''app.tenant_id'', true), '''')::BIGINT)',
            tbl || '_tenant_isolation', tbl
        );
    END LOOP;
END $$;

CREATE OR REPLACE FUNCTION sc_resolve_api_key(p_token_hash BYTEA)
RETURNS TABLE (id BIGINT, tenant_id BIGINT, scopes JSONB)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public, pg_temp
AS $$
    SELECT k.id, k.tenant_id, k.scopes
    FROM api_keys k
    WHERE k.token_hash = p_token_hash AND k.revoked_at IS NULL
    LIMIT 1;
$$;
REVOKE ALL ON FUNCTION sc_resolve_api_key(BYTEA) FROM PUBLIC;

CREATE OR REPLACE FUNCTION sc_due_scheduled_reports(p_limit INTEGER)
RETURNS TABLE (
    id BIGINT, tenant_id BIGINT, saved_report_id BIGINT,
    cadence TEXT, format TEXT, destination_kind TEXT, destination_cfg JSONB, spec_json JSONB
)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public, pg_temp
AS $$
    SELECT sr.id, sr.tenant_id, sr.saved_report_id, sr.cadence, sr.format,
           sr.destination_kind, sr.destination_cfg, r.spec_json
    FROM scheduled_reports sr
    JOIN saved_reports r ON r.id = sr.saved_report_id AND r.tenant_id = sr.tenant_id
    WHERE sr.active = TRUE AND sr.next_run_at <= NOW()
    ORDER BY sr.next_run_at ASC
    LIMIT GREATEST(LEAST(COALESCE(p_limit, 1), 100), 1);
$$;
REVOKE ALL ON FUNCTION sc_due_scheduled_reports(INTEGER) FROM PUBLIC;
```

### B. Semantic Layer Extensions (`crates/analytics/metrics.yaml` + `compiler.rs`)

* Append new metrics at the **end** of `metrics:` in `crates/analytics/metrics.yaml` (never rename or remove existing v1 metric IDs; keep every column table-qualified inside aggregates to avoid ClickHouse Code 184 `ILLEGAL_AGGREGATION`):
  * `confirmed_clicks` (integer), `stale_delivery_rate` (percent), `spend_minor` (currency_minor), `cpm_minor` (currency_minor), `cpc_minor` (currency_minor), `cpa_minor` (currency_minor), `roas` (ratio), `pacing_pct` (percent), `share_of_voice` (percent).
* Add optional `comparison: Option<ComparisonPeriod>` (`PreviousPeriod | YearOverYear`) to `ReportSpec` in `crates/analytics/src/compiler.rs`.
* Hard guardrails preserved on every compiled query:
  1. `tenant_id = ?` is always bound first from `AuthContext` (never from JSON input).
  2. `max_execution_time = "30"`, `max_rows_to_read = "50000000"`, `LIMIT <= 10_000` (row cap on interactive runs; streaming cap on exports).
  3. Unknown metric IDs, unknown dimensions, non-filterable dimensions, or invalid date ranges (`end < start`, span > 400 days) return `422 Unprocessable Entity`.

### C. HTTP Routes (`crates/api/src/routes/reports.rs`)

| Method | Path | Auth | Behavior | Status |
| :--- | :--- | :--- | :--- | :--- |
| `GET` | `/reports/builder` | Session cookie | Renders Askama + htmx Custom Report Builder (`report_builder.html`) populated from `metrics.yaml` | `200` |
| `POST` | `/reports/saved` | Session cookie (write role) | Validates `ReportSpec` through compiler, saves to `saved_reports`, writes `audit_log` | `303`, `422` |
| `POST` | `/reports/schedules` | Session cookie (write role) | Creates `scheduled_reports` row (`daily`/`weekly`/`monthly`, `csv`/`xlsx`/`parquet`) | `303`, `422` |
| `POST` | `/api/v1/reports/run` | Session cookie **or** `Authorization: Bearer <api_key>` (`reports:read`) | Compiles validated JSON `ReportSpec` (plus optional comparison window) and returns structured JSON rows + metadata | `200`, `401`, `403`, `422` |
| `POST` | `/api/v1/reports/export.csv` | Session cookie **or** Bearer API key (`reports:read`) | Streams CSV (`Content-Disposition: attachment`) with formula-injection neutralization via existing `sc_analytics::export` | `200`, `401`, `403`, `422` |

## 3. Critical Traps — Do NOT Do These

* **Do NOT accept or concatenate any raw SQL string from `ReportSpec` or API input** — every column/expression must resolve from `metrics.yaml` by allow-listed ID.
* **Do NOT store raw API keys in Postgres or log them** — hash with SHA-256 (`token_hash`) and show the raw key once on creation.
* **Do NOT omit table-qualification inside ClickHouse aggregate expressions in `metrics.yaml`** (ClickHouse Code 184 `ILLEGAL_AGGREGATION`).
* **Do NOT use `clickhouse::Client::with_option`** — always use `with_setting(...)`.
* **Do NOT use `sqlx::query!` macros or `.unwrap()` outside tests.**

## 4. Ordered Implementation Steps With Checkpoints

1. **Migration & DB Repo (`0010_`, `crates/db/src/repos/reports.rs`):** Add migration, repo functions, and live-PG + RLS cross-tenant isolation tests in `crates/db/tests/repos_full_coverage.rs` & `rls_isolation.rs`.
   * *Checkpoint:* `cargo test -p sc-db`
2. **Semantic Layer & Comparison Periods (`crates/analytics`):** Extend `metrics.yaml`, `registry.rs`, and `compiler.rs` with unit tests verifying unknown metric rejection, comparison windows, and mandatory `tenant_id` binding.
   * *Checkpoint:* `cargo test -p sc-analytics`
3. **API Routes, Builder UI, Scheduled Worker & OpenAPI (`crates/api`, `crates/workers`, `docs/openapi-reporting.yaml`):** Implement routes, Bearer API-key auth via `sc_resolve_api_key`, Askama template, scheduled report runner, and OpenAPI 3.1 spec.
   * *Checkpoint:* `cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace && cargo deny --all-features check`

## 5. Mandatory Test Matrix

| Test Case | Input | Expected Output / Side Effect |
| :--- | :--- | :--- |
| **Raw SQL injection rejected** | `POST /api/v1/reports/run` with `metrics: ["renders; DROP TABLE events"]` | `422 Unprocessable Entity`; zero ClickHouse queries executed |
| **Scoped API key auth & revocation** | Valid `Bearer` key with `reports:read` vs. revoked key vs. missing scope | Valid → `200`; revoked → `401`; wrong scope → `403` |
| **Cross-tenant report isolation** | Tenant B requests Tenant A's `saved_report_id` or passes Tenant A's `shop_id` filter | `404` for saved report; ClickHouse query still binds Tenant B's `tenant_id` (0 Tenant A rows) |
| **Comparison period alignment** | `ReportSpec` with `2026-12-08..2026-12-14` and `comparison: previous_period` | Returns primary window + `2026-12-01..2026-12-07` comparison totals |
| **Scheduled report advances `next_run_at`** | Due `daily` schedule processed by `run_scheduled_reports_once` | Output artifact written; `last_run_at` set; `next_run_at` advanced by 1 day |

## 6. Orchestrator Review Checklist

- [ ] `git grep -n "with_option(" crates/` returns **0 matches**.
- [ ] `git grep -n "sqlx::query!" crates/` returns **0 matches**.
- [ ] `0010_saved_reports_and_api_keys.sql` enables `FORCE ROW LEVEL SECURITY` on all 3 tables and revokes `PUBLIC` on both `SECURITY DEFINER` helpers.
- [ ] Every ClickHouse query compiled by `compiler.rs` binds `tenant_id` from `AuthContext` as parameter #1.
- [ ] `docs/openapi-reporting.yaml` validates cleanly and documents `/api/v1/reports/run` and `/api/v1/reports/export.csv`.
- [ ] All four checks (`fmt`, `clippy`, `test`, `deny`) and live `integration` tests pass.
