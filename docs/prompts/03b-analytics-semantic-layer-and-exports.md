# Brief 03b — Dashboard + Analytics v1 (Part 2/4): Semantic Layer, ClickHouse Compiler, 6 Standard Reports & Streamed CSV/XLSX

*Paste everything below the line into your implementing AI on a fresh branch off `main` after `03a` is merged.*

---

You are implementing **PR 2 of 4** for Step 3 (`Dashboard + Analytics v1`): the versioned semantic layer (`crates/analytics/metrics.yaml`), the safe parameterized ClickHouse SQL compiler, the 6 standard reports, and streamed CSV (CZ/SK Excel + RFC 4180) and XLSX export formatters inside `crates/analytics`.

Do **not** build Axum HTTP routes or Askama HTML templates yet (that is `03c`).

## Read first

1. `AGENTS.md` (§4 Tenancy/SQL/Money/Time, §5 Rust rules).
2. `crates/analytics/migrations/0001_events_and_agg_hourly.sql` (exact ClickHouse column names & table engines).
3. `crates/analytics/src/lib.rs` (note: use `client.with_setting(...)`, NEVER deprecated `with_option(...)`).
4. `docs/ARCHITECTURE.md` §7 (metrics catalogue, dimensions, semantic layer) and §9b (CSV/XLSX export of everything, CZ/SK Excel preset).

## CRITICAL TRAPS — DO NOT DO THESE

- **NEVER accept raw SQL expressions, raw column names, or raw `WHERE` clauses from callers.** Every metric and dimension MUST be looked up by exact ID in `metrics.yaml`; unknown IDs return `Err(CompilerError::UnknownMetric / UnknownDimension)`.
- **NEVER interpolate user strings into ClickHouse SQL.** Every filter value, date bound, and `tenant_id` MUST use ClickHouse bound parameters (`{tenant_id:UInt64}`, `{p0:String}`, etc. or `?` bindings supported by `clickhouse` 0.15).
- **ALWAYS inject `tenant_id = ?`** in every compiled `WHERE` clause — no exception, no opt-out flag.
- **NEVER use deprecated `clickhouse::Client::with_option`** — use `with_setting("max_execution_time", "10")` and `with_setting("max_rows_to_read", "10000000")`.
- **Check `deny.toml` licenses before adding any crate** (`serde_yaml` / `serde_yml`, `rust_xlsxwriter`, `csv` — run `/tmp/cargo-deny` or `cargo deny --all-features check`).

---

## Exact Deliverables

### Step 1: Versioned Metrics Registry (`crates/analytics/metrics.yaml` + `src/registry.rs`)

Create `crates/analytics/metrics.yaml` embedded via `include_str!("../metrics.yaml")` and parsed once via `std::sync::OnceLock`:

Must define at least these **metrics** (with `id`, `label`, `format` [`integer`|`percent`|`currency_minor`|`float`], `agg_hourly_expr: Option<String>`, `events_expr: String`, `description`):
- `renders` (`agg_hourly`: `sum(renders)`, `events`: `countIf(event_type = 'render')`)
- `viewables` (`agg_hourly`: `sum(viewables)`, `events`: `countIf(event_type = 'viewable')`)
- `viewability_pct` (`agg_hourly`: `if(sum(renders) = 0, 0.0, 100.0 * sum(viewables) / sum(renders))`, `events`: same on `countIf`)
- `clicks` (`agg_hourly`: `sum(clicks)`, `events`: `countIf(event_type = 'click')`)
- `ctr_pct` (`agg_hourly`: `if(sum(viewables) = 0, 0.0, 100.0 * sum(clicks) / sum(viewables))`, `events`: same)
- `add_to_carts` (`agg_hourly`: `sum(add_to_carts)`, `events`: `countIf(event_type = 'add_to_cart')`)
- `atc_rate_pct` (`agg_hourly`: `if(sum(clicks) = 0, 0.0, 100.0 * sum(add_to_carts) / sum(clicks))`, `events`: same)
- `requests` (`agg_hourly`: `null` [forces `events` table], `events`: `countIf(event_type = 'request')`)
- `sdk_errors` (`agg_hourly`: `null`, `events`: `countIf(event_type = 'error')`)
- `revenue_minor` (`agg_hourly`: `null`, `events`: `sumIf(revenue_minor, event_type = 'purchase')`)
- `ivt_events` (`agg_hourly`: `sumIf(renders + clicks, ivt = 1)`, `events`: `countIf(traffic_class IN ('givt', 'sivt'))`)
- `consented_visitors` (`agg_hourly`: `uniqMerge(visitors)`, `events`: `uniqExact(visitor_id)`)

And these **dimensions** (with `id`, `agg_hourly_col: Option<String>`, `events_col: String`, `filterable: bool`):
- `hour` (`toStartOfHour(hour)` / `toStartOfHour(event_time)`)
- `day` (`toDate(hour, ?)` / `toDate(event_time, ?)`) — uses validated IANA timezone (e.g. `Europe/Prague`)!
- `shop_id`, `placement_id`, `format`, `campaign_id`, `creative_id`, `sponsor_id`, `product_id`, `page_type`, `device_class`, `country`, `consent_state` (all on both `agg_hourly` and `events`)
- `traffic_class` (`agg_hourly: null`, `events: traffic_class`) — automatically routes Data Quality queries to `events FINAL`!

### Step 2: Safe Parameterized Query Compiler (`crates/analytics/src/compiler.rs`)

Define:
```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReportQuery {
    pub metrics: Vec<String>,
    pub dimensions: Vec<String>,
    pub filters: Vec<ReportFilter>, // { dimension: String, op: FilterOp (Eq | In), values: Vec<String> }
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    pub time_zone: String,          // validated ASCII IANA name, e.g. "Europe/Prague"
    pub exclude_ivt: bool,          // default true for merchant/sponsor reports
    pub limit: u32,                 // clamped 1..=100_000
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackingTable {
    AggHourly,
    EventsFinal,
}
```

Exact compilation rules (`compile_report(tenant_id: TenantId, query: &ReportQuery) -> Result<CompiledSql, CompilerError>`):
1. Validate `metrics` non-empty (max 15), `dimensions` (max 8), `from < to` (max span 400 days), `time_zone` contains only `[A-Za-z0-9_/+.-]` and length ≤ 64.
2. Validate every metric, dimension, and filter dimension exists in `metrics.yaml`.
3. Choose `BackingTable::AggHourly` if AND ONLY IF every requested metric, dimension, and filter dimension has an `agg_hourly` expression/column AND `exclude_ivt` is representable via `ivt = 0`. Otherwise choose `BackingTable::EventsFinal` (`FROM events FINAL`).
4. Build `WHERE` starting with **`tenant_id = ?`** (always parameter #1!), followed by time range (`hour >= ? AND hour < ?` or `event_time >= ? AND event_time < ?`), optional IVT filter (`ivt = 0` or `traffic_class NOT IN ('givt', 'sivt')`), and strictly parameterized filter predicates.
5. Never concatenate filter values into SQL string — return `CompiledSql { table, sql, bindings: Vec<SqlParam>, columns: Vec<String> }`.

### Step 3: 6 Standard Report Presets (`crates/analytics/src/reports.rs`)

Define `pub enum StandardReport { Overview, ByPlacement, ByCampaign, ByProduct, ByBreakdown, DataQuality }` with a pure builder `StandardReport::into_query(shop_id: Option<u64>, from, to, time_zone, exclude_ivt) -> ReportQuery`:
1. `Overview`: dim `day`; metrics `renders`, `viewables`, `viewability_pct`, `clicks`, `ctr_pct`, `add_to_carts`.
2. `ByPlacement`: dims `placement_id`, `format`; metrics `requests`, `renders`, `viewables`, `viewability_pct`, `clicks`, `ctr_pct`, `sdk_errors`.
3. `ByCampaign`: dims `campaign_id`, `creative_id`; metrics `renders`, `viewables`, `clicks`, `ctr_pct`, `add_to_carts`.
4. `ByProduct`: dim `product_id`; metrics `renders`, `clicks`, `ctr_pct`, `add_to_carts`.
5. `ByBreakdown`: dims `device_class`, `page_type`, `country`; metrics `renders`, `viewables`, `clicks`, `ctr_pct`.
6. `DataQuality`: dims `traffic_class`, `consent_state`; metrics `renders`, `clicks`, `ivt_events` (always sets `exclude_ivt = false`!).

Add an executor `run_report_json(client: &Client, tenant_id: TenantId, query: &ReportQuery) -> anyhow::Result<ReportResult>` using ClickHouse `FORMAT JSONEachRow` (so arbitrary metric/dimension column sets decode cleanly into typed `Vec<serde_json::Map<String, serde_json::Value>>` without rigid compile-time row structs!) with `max_execution_time = 10` and `max_rows_to_read = 10000000`.

### Step 4: Streamed CSV (CZ/SK & RFC 4180) + XLSX Exporter (`crates/analytics/src/export.rs` & `docs/exports/v1.md`)

Implement:
- `pub enum CsvPreset { Rfc4180, ExcelCzSk }`
  - `Rfc4180`: delimiter `,`, decimal `.`, no BOM.
  - `ExcelCzSk`: leading UTF-8 BOM (`\u{FEFF}`), delimiter `;`, decimal `,` on numeric float fields, proper CSV quoting (`"` doubled) and formula-injection neutralization (prefix values starting with `=`, `+`, `-`, `@` — except pure numbers — with `'`).
- `write_csv_header` & `write_csv_row` writing directly to any `std::io::Write` (so `sc-api` can stream chunks directly to HTTP responses with zero full-table buffering!).
- `build_xlsx(columns: &[String], rows: &[Vec<ExportCell>]) -> anyhow::Result<Vec<u8>>` using `rust_xlsxwriter` (MIT/Apache-2.0; enforced ≤ 100,000 rows cap).
- Write `docs/exports/v1.md` documenting exact v1 column names, types, and CSV presets for all 6 standard reports, raw events, and audit logs.

---

## Mandatory Test Matrix

1. `registry.rs`: `metrics.yaml` parses cleanly; zero duplicate IDs.
2. `compiler.rs`:
   - `Overview` routes to `BackingTable::AggHourly` and contains `tenant_id = ?`.
   - `ByPlacement` (uses `requests` & `sdk_errors`) and `DataQuality` (uses `traffic_class`) automatically route to `BackingTable::EventsFinal`.
   - SQL injection attempt in `dimension` (`"country; DROP TABLE events"`) → `Err(UnknownDimension)`.
   - SQL injection attempt in `time_zone` (`"UTC') OR 1=1--"`) → `Err(InvalidTimeZone)`.
   - SQL injection attempt in filter value (`"CZ' OR '1'='1"`) → stays in `bindings`, NEVER appears literally in `compiled.sql`!
   - `from >= to` or span > 400 days → `Err(InvalidDateRange)`.
3. `export.rs`:
   - `ExcelCzSk` output starts with UTF-8 BOM `\xEF\xBB\xBF`, separates columns with `;`, formats `12.34` as `12,34`, and neutralizes `=CMD|...` formula cells.
   - `Rfc4180` uses `,`, `.` decimals, and no BOM.
   - `build_xlsx` produces valid ZIP/XLSX magic bytes (`PK\x03\x04`) and rejects >100,000 rows.
4. Live ClickHouse integration test (`#[ignore]` run in CI `integration` job): runs all 6 `StandardReport` presets against the 10,000 synthetic events inserted in CI and verifies Tenant 1 sees non-zero rows while Tenant 999 sees 0 rows!

## Verification commands (ALL must pass)

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo deny --all-features check
```

Open one PR titled `Dashboard v1 (part 2/4): semantic layer, ClickHouse query compiler, 6 reports, and CSV/XLSX exports`.

---

### Orchestrator Review Checklist

- [ ] `compiled.sql` ALWAYS starts `WHERE` with `tenant_id = ?` and NEVER interpolates filter values or caller identifiers.
- [ ] `agg_hourly` is selected for `Overview`/`ByCampaign`/`ByProduct`/`ByBreakdown`, and `events FINAL` for `ByPlacement`/`DataQuality`.
- [ ] `ExcelCzSk` writes UTF-8 BOM + `;` + decimal `,` + CSV formula-injection guard.
- [ ] Zero deprecated `with_option` calls; `cargo deny --all-features check` passes cleanly with any newly added crates (`serde_yml`/`rust_xlsxwriter`).
