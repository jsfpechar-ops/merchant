# Brief `05c` — SIVT Pipeline, Confirmed Clicks View, Traffic Quality Dashboard & 30-Day Rule Replay CLI

*Paste everything below the line into your implementing AI on a clean branch off `main` after `05b` (`0011_`) is merged.*

---

## 1. Explicit Scope Boundary

* **Files to create or edit**
  * `crates/db/migrations/0012_ivt_allowlist_and_sivt_findings.sql` (RLS-enforced `ivt_allowlists` storing **salted/hashed** IP/CIDR allow-list entries — never raw IP addresses — and `sivt_runs` tracking nightly SIVT completion per shop-day for `05d`'s billing gate)
  * `crates/db/src/repos/traffic_quality.rs` and `crates/db/src/repos/mod.rs` (allow-list CRUD + `record_sivt_run_complete` / `is_sivt_complete_for_day`)
  * `crates/analytics/migrations/0004_confirmed_clicks_and_sivt.sql` and `crates/analytics/src/migrations.rs` (ClickHouse `confirmed_clicks` + `sivt_labels` `ReplacingMergeTree` overlay keyed by `event_id` so raw `events` remains immutable)
  * `crates/analytics/src/traffic_quality.rs` and `crates/analytics/src/lib.rs` (ClickHouse queries for Traffic Quality dashboard metrics & SIVT detection)
  * `crates/workers/src/sivt.rs`, `crates/workers/src/config.rs`, `crates/workers/src/lib.rs`, and `crates/workers/src/main.rs` (streaming micro-batch SIVT rules, nightly re-scoring job, and `sc-workers replay-ivt --days 30` CLI subcommand)
  * `crates/api/src/routes/traffic_quality.rs`, `crates/api/src/lib.rs`, and `crates/api/templates/traffic_quality.html` (Traffic Quality "Bot Shield" dashboard + per-shop allow-list management)
* **Explicitly out of scope**
  * Storing raw IP addresses in Postgres or ClickHouse (strictly forbidden by `AGENTS.md` §4).
  * Dropping or mutating raw `events` rows (label-only architecture: SIVT adds rows to `sivt_labels` overlay).
  * Invoice generation and billing credit issuance (`05d`).

## 2. Verbatim Contracts (Verified Against `main`)

### A. Postgres Migration `crates/db/migrations/0012_ivt_allowlist_and_sivt_findings.sql`

```sql
-- Step 5c: privacy-safe shop allow-lists (hashed, never raw IPs) and nightly SIVT completion log.
CREATE TABLE ivt_allowlists (
    id          BIGSERIAL PRIMARY KEY,
    tenant_id   BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id     BIGINT NOT NULL REFERENCES shops(id) ON DELETE CASCADE,
    entry_kind  TEXT NOT NULL CHECK (entry_kind IN ('ip_hash', 'asn', 'ua_substring')),
    entry_hash  TEXT NOT NULL, -- hex SHA-256 for ip_hash, canonical string for asn/ua_substring
    label       TEXT NOT NULL DEFAULT '',
    created_by  TEXT NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (shop_id, entry_kind, entry_hash)
);

CREATE TABLE sivt_runs (
    id             BIGSERIAL PRIMARY KEY,
    tenant_id      BIGINT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    shop_id        BIGINT NOT NULL REFERENCES shops(id) ON DELETE CASCADE,
    billing_day    DATE NOT NULL,
    events_scored  BIGINT NOT NULL DEFAULT 0,
    events_flagged BIGINT NOT NULL DEFAULT 0,
    completed_at   TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (shop_id, billing_day)
);

DO $$
DECLARE tbl TEXT;
BEGIN
    FOREACH tbl IN ARRAY ARRAY['ivt_allowlists', 'sivt_runs'] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', tbl);
        EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', tbl);
        EXECUTE format(
            'CREATE POLICY %I ON %I USING (tenant_id = NULLIF(current_setting(''app.tenant_id'', true), '''')::BIGINT) WITH CHECK (tenant_id = NULLIF(current_setting(''app.tenant_id'', true), '''')::BIGINT)',
            tbl || '_tenant_isolation', tbl
        );
    END LOOP;
END $$;
```

### B. ClickHouse Migration `crates/analytics/migrations/0004_confirmed_clicks_and_sivt.sql`

```sql
CREATE TABLE IF NOT EXISTS confirmed_clicks (
    tenant_id        UInt64,
    shop_id          UInt64,
    sponsor_id       UInt64,
    campaign_id      UInt64,
    impression_id    UUID,
    click_event_id   UUID,
    click_time       DateTime64(3, 'UTC'),
    landing_time     DateTime64(3, 'UTC'),
    confirm_delay_ms UInt32
) ENGINE = ReplacingMergeTree
PARTITION BY toYYYYMM(click_time)
ORDER BY (tenant_id, shop_id, impression_id);

-- Append-only SIVT overlay: raw `events` are never mutated; billing and reporting join against
-- `sivt_labels FINAL` on `(tenant_id, shop_id, event_id)`.
CREATE TABLE IF NOT EXISTS sivt_labels (
    tenant_id     UInt64,
    shop_id       UInt64,
    event_id      UUID,
    event_time    DateTime64(3, 'UTC'),
    sivt_reason   LowCardinality(String), -- 'fast_click' | 'repeat_impression' | 'honeypot' | 'ctr_outlier' | 'cluster' | 'stale_verified'
    rule_version  UInt32,
    labelled_at   DateTime64(3, 'UTC') DEFAULT now64(3)
) ENGINE = ReplacingMergeTree(labelled_at)
PARTITION BY toYYYYMM(event_time)
ORDER BY (tenant_id, shop_id, event_id);
```

* Register version `4` (`"0004_confirmed_clicks_and_sivt"`) in `crates/analytics/src/migrations.rs`.

### C. Deterministic SIVT Detection Rules (`crates/workers/src/sivt.rs`, `TRAFFIC-QUALITY.md` Layer 4)

| Rule | `sivt_reason` | Trigger Condition |
| :--- | :--- | :--- |
| **Sub-300ms click** | `fast_click` | `click.event_time - render.event_time < 300ms` for the same `(tenant_id, shop_id, impression_id)` |
| **Duplicate impression click** | `repeat_impression` | `count() > 1` `click` events for the same `(tenant_id, shop_id, impression_id)` (flags clicks after the first) |
| **Honeypot interaction** | `honeypot` | Any `viewable` or `click` event where `format = 'honeypot'` |
| **Robust CTR outlier (nightly)** | `ctr_outlier` | Placement-day CTR exceeds `median + 3.5 * MAD` across peer placements with `viewables >= 100` (computed purely over integer/deterministic robust statistics) |
| **Attribute cluster (nightly)** | `cluster` | `>= 50` clicks in 5 minutes sharing identical `(shop_id, country, device_class, viewport_w, page_path)` with `0` confirmed landings |

### D. 30-Day Rule Replay CLI (`sc-workers replay-ivt --days 30`)

* Extend `crates/workers/src/main.rs` to inspect CLI args:
  * No subcommand → starts the daemon worker loops as today.
  * `sc-workers replay-ivt --days <N>` (default `30`, max `60` matching raw `events` TTL) → reads ClickHouse `events FINAL` **read-only** (writes **0** rows to `sivt_labels` or Postgres), evaluates all SIVT rules, and prints a per-shop table `(tenant_id, shop_id, total_valid_events, newly_flagged_sivt, delta_bp)` to stdout.

### E. Traffic Quality ("Bot Shield") Dashboard (`crates/api/src/routes/traffic_quality.rs`)

| Method | Path | Auth | Behavior | Status |
| :--- | :--- | :--- | :--- | :--- |
| `GET` | `/traffic-quality` | Session cookie (non-sponsor) | Shows IVT rate by reason (`KNOWN_BOT_UA`, `DATACENTER_*`, `HEADLESS_SIGNAL`, `STALE_DELIVERY`, SIVT reasons), confirmed vs. total clicks, datacenter share, honeypot hits, stale delivery rate, and current allow-list entries | `200`, `403` |
| `POST` | `/traffic-quality/allowlist` | `owner`/`admin` | Hashes any IP entry with `TOKEN_ENCRYPTION_KEY`-keyed HMAC-SHA256 before storing in `ivt_allowlists` (**never stores raw IP**), logs `audit_log` | `303`, `403`, `422` |

## 3. Critical Traps — Do NOT Do These

* **Do NOT store raw IP addresses anywhere in Postgres, ClickHouse, or logs** — `ivt_allowlists` stores only keyed hashes (`ip_hash`), ASNs, or UA substrings.
* **Do NOT `DELETE` or `ALTER TABLE events UPDATE` in ClickHouse** — SIVT labels live strictly in `sivt_labels` (`ReplacingMergeTree`).
* **Do NOT mutate production tables during `sc-workers replay-ivt`** — replay mode must be strictly read-only.
* **Do NOT expose `/traffic-quality` allow-list writes to `viewer` or `sponsor` roles.**
* **Do NOT use `sqlx::query!` macros, `clickhouse::Client::with_option`, or `.unwrap()` outside tests.**

## 4. Ordered Implementation Steps With Checkpoints

1. **Postgres `0012_` + ClickHouse `0004_` + Repos (`crates/db`, `crates/analytics`):** Add migrations, `traffic_quality` repo + analytics queries, and live-PG + RLS coverage.
   * *Checkpoint:* `cargo test -p sc-db -p sc-analytics`
2. **SIVT Engine & `replay-ivt` CLI (`crates/workers/src/sivt.rs`, `main.rs`):** Implement streaming + nightly SIVT rules, `sivt_runs` completion recording, and read-only `sc-workers replay-ivt --days 30` subcommand with live ClickHouse integration test.
   * *Checkpoint:* `cargo test -p sc-workers`
3. **Traffic Quality Dashboard (`crates/api/src/routes/traffic_quality.rs`, template):** Wire `/traffic-quality` and `/traffic-quality/allowlist` with RBAC + raw-IP-never-stored test.
   * *Checkpoint:* `cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace && cargo deny --all-features check`

## 5. Mandatory Test Matrix

| Test Case | Input | Expected Output / Side Effect |
| :--- | :--- | :--- |
| **Sub-300ms click flagged SIVT** | `render` at `t=0`, `click` at `t=+120ms` for same `impression_id` | Row written to `sivt_labels` with `sivt_reason = 'fast_click'`; raw `events` row unchanged |
| **Honeypot hit flagged SIVT** | `click` event with `format = 'honeypot'` | Row written to `sivt_labels` with `sivt_reason = 'honeypot'` |
| **Repeat impression click** | 3 `click` events sharing one `impression_id` | Subsequent duplicate clicks flagged `repeat_impression` |
| **Read-only replay CLI** | Run `replay-ivt --days 30` against seeded ClickHouse events | Prints per-shop delta summary; `SELECT count() FROM sivt_labels` remains `0` |
| **Allow-list never stores raw IP** | `POST /traffic-quality/allowlist` with `ip = "203.0.113.42"` | Stored `entry_hash` is 64-char hex HMAC digest; raw `"203.0.113.42"` absent from DB |

## 6. Orchestrator Review Checklist

- [ ] `git grep -niE "ALTER\s+TABLE\s+events\s+(UPDATE|DELETE)" crates/` returns **0 matches**.
- [ ] `0012_ivt_allowlist_and_sivt_findings.sql` enables `FORCE ROW LEVEL SECURITY` on `ivt_allowlists` and `sivt_runs` and contains no raw `INET` / IP column.
- [ ] `0004_confirmed_clicks_and_sivt.sql` creates `confirmed_clicks` and `sivt_labels` with `ReplacingMergeTree`.
- [ ] `sc-workers replay-ivt --days 30` executes strictly read-only.
- [ ] All four checks (`fmt`, `clippy`, `test`, `deny`) and live `integration` tests pass.
