# Brief `07a` — Live Decision Service (`sc-decision` + Valkey), SDK 150 ms Fallback & ClickHouse Parquet DR Replay

*Paste everything below the line into your implementing AI on a clean branch off `main` after `05d` and `06a` are merged.*

---

## 1. Explicit Scope Boundary

* **Files to create or edit**
  * `Cargo.toml` (add `"crates/decision"` and `"bench/decision-load"` to workspace `members`; add `redis` / Valkey client crate compatible with `deny.toml`)
  * `crates/decision/` (`Cargo.toml`, `README.md`, `src/lib.rs`, `src/main.rs`, `src/http.rs`, `src/valkey.rs`, `src/caps.rs`, `src/holdout.rs`): Axum `POST /v1/decide`, `/healthz`, `/readyz`, Valkey atomic pacing/frequency-cap counters (40 ms timeout), deterministic holdout assignment, `sc-telemetry` spans/metrics
  * `bench/decision-load/` (`Cargo.toml`, `README.md`, `src/main.rs`): p50/p95/p99 latency load generator against `POST /v1/decide`
  * `sdk/src/decision.js`, `sdk/src/entry.js`, and `sdk/test/decision.test.js`: wire optional `live: true` placement call to `POST /v1/decide` with `AbortController` set strictly to `LIVE_DECISION_TIMEOUT` (**150 ms**), falling back seamlessly to the static setup and setting `decision_source = "fallback"`
  * `crates/analytics/src/bin/replay_parquet.rs` and `crates/analytics/Cargo.toml`: disaster-recovery CLI (`sc-replay-parquet --archive-dir <path>`) rebuilding ClickHouse `events` idempotently from hourly Parquet archives
  * `deploy/dev/docker-compose.yml` and `.env.example`: add `valkey:8-alpine` service (`127.0.0.1:6379`) and document `DECISION_ADDR`, `VALKEY_URL`, `VALKEY_TIMEOUT_MS`
* **Explicitly out of scope**
  * OpenTofu/Ansible/Dockerfiles/runbooks (`07b`).
  * Any change that makes storefront rendering depend on `sc-decision` being up (`AGENTS.md` §4 hard invariant).

## 2. Verbatim Contracts (Verified Against `main`)

### A. `POST /v1/decide` Wire Contract (`crates/decision/src/http.rs`, `RUNTIME-PROTOCOL.md` §2 B7)

Request (`application/json`, max `16 KiB`, `#[serde(deny_unknown_fields)]`):
```json
{
  "tenant_id": 10,
  "shop_id": 20,
  "placement_id": 1,
  "page_type": "category",
  "category": "running-shoes",
  "search_term": null,
  "device_class": "desktop",
  "consent_state": "granted",
  "personal_data_allowed": true,
  "visitor_id": "0193c8a4-b211-7000-8000-000000000001"
}
```

* **Consent hard rule:** When `personal_data_allowed != true` or `consent_state != "granted"`, **`visitor_id` MUST be ignored/rejected** (never read from or written to Valkey frequency-cap keys, and never fabricated). Non-consented requests still receive pacing, budget-exhaustion, and pageview-level holdout decisions.

Response (`200 OK`, `application/json`):
```json
{
  "creative_id": 400,
  "line_item_id": 300,
  "campaign_id": 200,
  "propensity": 1.0,
  "decision_source": "decision",
  "expires_in_secs": 1800
}
```

### B. Valkey Atomic Counters & Latency Budget (`crates/decision/src/valkey.rs`, `caps.rs`)

* Hard internal Valkey command timeout: **`40 ms`** (`VALKEY_TIMEOUT_MS=40`) so p99 server response stays well below the SDK's `150 ms` ceiling. If Valkey times out or is down, return `503 Service Unavailable` immediately so the SDK falls back to its static setup without waiting.
* **Frequency caps** (consented visitors only): atomic `INCR` + `EXPIRE` on keyed windows (`min`, `hour`, `day`, `session_30m`, `lifetime`, and brand-level shared cap). Respects `strict_cap: bool` (if `strict_cap == true` and Valkey is unavailable or consent is denied, exclude that capped line item rather than over-serving it).
* **Budget exhaustion cutoff:** atomic budget counter in integer minor units (`*_minor: i64`); once `spent_minor >= budget_minor`, immediately exclude the campaign from selection.
* **Deterministic holdout (`crates/decision/src/holdout.rs`):** SHA-256 hash of `(tenant_id, shop_id, experiment_id, visitor_id)` mapped to `0..10_000` basis points (consistent across requests for the same consented visitor; per-request random fallback when unconsented).

### C. SDK 150 ms Hard Fallback (`sdk/src/decision.js`, `entry.js`)

* Only invoked when a placement in the static setup carries `live: true` and `setup.decision_url` is `https://`.
* Uses `AbortController` with `setTimeout(..., LIVE_DECISION_TIMEOUT_MS)` (`150 ms`, imported from `sdk/src/constants.js` — never hardcoded).
* On abort, network error, non-`200`, or malformed JSON: renders the pre-computed static candidate immediately and sets `decision_source: "fallback"` on emitted events.

### D. ClickHouse Parquet DR Replay CLI (`crates/analytics/src/bin/replay_parquet.rs`)

* Reads every `*.parquet` file recursively under `--archive-dir`, decodes Arrow record batches back into `sc_core::event::Event`, and inserts in bounded chunks (10,000 rows) into ClickHouse `events` (`ReplacingMergeTree` deduplicates on `event_id`). Running twice produces exact row-count parity (`uniqExact(event_id)` unchanged).

## 3. Critical Traps — Do NOT Do These

* **Do NOT exceed `150 ms` in the SDK or allow an unhandled fetch rejection to stop placement rendering.**
* **Do NOT use `visitor_id` for frequency caps or holdouts when `personal_data_allowed != true`.**
* **Do NOT store or log client IP addresses in `sc-decision` or Valkey.**
* **Do NOT use `f32`/`f64` for budget counters in Valkey.**
* **Do NOT add any crate that fails `cargo deny --all-features check` or use `.unwrap()` outside tests.**

## 4. Ordered Implementation Steps With Checkpoints

1. **Valkey + `sc-decision` Crate (`crates/decision/`, `deploy/dev/docker-compose.yml`):** Implement `/v1/decide`, Valkey frequency caps & budget exhaustion (40 ms timeout), deterministic holdouts, `/healthz`, `/readyz`, and `bench/decision-load/`.
   * *Checkpoint:* `cargo test -p sc-decision`
2. **SDK 150 ms Live Fallback (`sdk/src/decision.js`, `entry.js`, `test/decision.test.js`):** Implement `AbortController` 150 ms timeout + static fallback with `decision_source = "fallback"` and verify bundle size budget.
   * *Checkpoint:* `cd sdk && npm test && npm run build`
3. **ClickHouse Parquet Replay CLI (`crates/analytics/src/bin/replay_parquet.rs`):** Implement DR replay binary and live ClickHouse parity test.
   * *Checkpoint:* `cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace && cargo deny --all-features check`

## 5. Mandatory Test Matrix

| Test Case | Input | Expected Output / Side Effect |
| :--- | :--- | :--- |
| **SDK 150 ms timeout fallback** | Mock `/v1/decide` stalls for `400 ms` (or returns `503`) | SDK aborts at `150 ms`, renders static fallback candidate, emits `decision_source = "fallback"` |
| **Consent boundary enforced** | `POST /v1/decide` with `personal_data_allowed: false` + `visitor_id: "<uuid>"` | `visitor_id` ignored; zero Valkey visitor cap keys written |
| **Frequency cap & instant budget cutoff** | 3rd request for visitor with cap=2; request after `spent_minor == budget_minor` | Capped/exhausted line item excluded; fallback house creative selected |
| **Deterministic holdout** | Same `(shop_id, experiment_id, visitor_id)` queried 10 times | Identical holdout assignment every time |
| **Parquet DR replay parity** | Archive 100 events to Parquet, truncate/new DB, run `sc-replay-parquet` twice | `SELECT uniqExact(event_id) FROM events FINAL` == `100` after both runs |

## 6. Orchestrator Review Checklist

- [ ] SDK enforces `LIVE_DECISION_TIMEOUT_MS` (`150`) via `AbortController` and emits `decision_source: "fallback"` on timeout/error.
- [ ] `sc-decision` ignores `visitor_id` whenever `personal_data_allowed != true` or `consent_state != "granted"`.
- [ ] Valkey calls enforce a `<= 40 ms` timeout and fail open to SDK static fallback.
- [ ] `sc-replay-parquet` rebuilds ClickHouse `events` idempotently with exact `uniqExact(event_id)` parity.
- [ ] All four Rust checks (`fmt`, `clippy`, `test`, `deny`) and `sdk` tests pass.
