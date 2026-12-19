# Brief 03d — Dashboard + Analytics v1 (Part 4/4): Setup Compiler, 1-Minute Pacing Loop & Transactional Outbox (`sc-workers`)

*Paste everything below the line into your implementing AI on a fresh branch off `main` after `03a`, `03b`, and `03c` are merged.*

---

You are implementing **PR 4 of 4** for Step 3 (`Dashboard + Analytics v1`): turning `crates/workers` (`sc-workers`) into the live background control-plane worker that compiles versioned storefront setup JSON files, runs the 1-minute pacing loop, dispatches transactional outbox events to NATS JetStream, and proves the full end-to-end loop in CI.

## Read first

1. `AGENTS.md` (§4 Control-plane separation, State machines, §5 Rust rules).
2. `docs/RUNTIME-PROTOCOL.md` §3.3 (exact setup JSON schema), §5.3 (`PublishState` invariants), §6 (timeouts: `PUBLISH_DEBOUNCE = 2s`, `SETUP_VALIDITY = 24h`).
3. `docs/AD-SERVING.md` §1 (1-minute pacing probability calculation, guaranteed cap at 100%, House fallback invariant).
4. `crates/core/src/{setup.rs, state_machines.rs, limits.rs}`, `crates/db/src/repos/*`, `crates/analytics/src/*`, `crates/workers/src/main.rs`.

## CRITICAL TRAPS — DO NOT DO THESE

- **NEVER advance `/v/{shop_id}.json` before `/s/{shop_id}.json` is written and verified readable.** (`RUNTIME-PROTOCOL.md` §5.3 invariant.)
- **NEVER publish a placement without a `Live` House fallback as active:** if a placement has no `Live` House fallback, either fail validation (`PublishState::Invalid`) or mark it collapsed (`candidates: []`, `fallback: null`) per §5.1.
- **NEVER publish `Draft`, `Paused`, `Exhausted`, `Completed`, or `Archived` campaigns/line items**, and **NEVER publish unapproved creatives** (only `Approved` / `InUse`).
- **NEVER leave non-atomic partial files in `CDN_DIR`.** Always write `<file>.tmp`, `sync_all()`, then `rename()` atomically.
- **NEVER use `sqlx::query!` macros or `.unwrap()` outside tests.**

---

## Exact Deliverables

### Step 1: Setup Compiler & Atomic Local CDN Target (`crates/workers/src/publisher.rs`)

Define a clean trait `pub trait CdnTarget: Send + Sync` with a default `LocalFileCdnTarget` writing to `CDN_DIR` (default `./data/cdn`, documented in `.env.example`; R2/S3 + Cloudflare purge plugs into this trait in Steps 4 & 6):
- `put_setup(shop_id: i64, bytes: &[u8]) -> Result<()>` (writes `s/{shop_id}.json` atomically)
- `verify_setup_readable(shop_id: i64, expected_version: u64) -> Result<()>`
- `put_version(shop_id: i64, bytes: &[u8]) -> Result<()>` (writes `v/{shop_id}.json` atomically)

Implement `compile_and_publish(pool, cdn, tenant_id, publish_id)`:
1. Transition `publishes` row `Requested` → `Compiling` (optimistic lock on `state_version`).
2. Load shop (`kill_switch`), active placements, `Live` campaigns/line items, `Approved`/`InUse` creatives, and sponsors inside `begin_tenant_tx`.
3. Compile the exact JSON document matching `docs/RUNTIME-PROTOCOL.md` §3.3 and `02a`'s `decision.js`:
   - `schema: 3`, `tenant_id`, `shop_id`, `version`, `published_at`, `valid_until` (`now + 24h`), `server_time`, `kill`, `consent`, `collector`, `placements[]` (each with `id`, `format`, `page_types`, `fallback`, `candidates[]` containing `li`, `campaign_id`, `sponsor_id`, `tier`, `weight`, `start`, `end`, `pacing`, `requires_consent`, `exhausted`, `sponsor`, `creatives[]`), `sponsored_products`.
4. Validate: all creative `href`s pass `validate_safe_href`; sponsor line items have `advertiser` + `paid_by`; setup JSON size ≤ 256 KiB. On failure → transition `Compiling` → `Invalid` with error reason in `state_transitions`.
5. Transition `Compiling` → `Pushing`.
6. Write `/s/{shop_id}.json`, call `verify_setup_readable`, then write `/v/{shop_id}.json` (`VersionCheckPayload { shop_id, version, kill, server_time }`).
7. On success → transition `Pushing` → `Live` (and transition prior `Live` publish for that shop → `Superseded`). On transient failure → `PartiallyLive` and retry with exponential backoff up to 3 attempts, then `Failed` (leaving previous live setup intact!).

### Step 2: 1-Minute Pacing Loop (`crates/workers/src/pacing.rs`)

Pure math function `compute_pacing_probability(elapsed_secs: f64, total_flight_secs: f64, delivered: u64, goal: u64, current_p: f32) -> f32`:
- If `delivered >= goal` → `0.0` (guaranteed goal stops at 100%).
- If `total_flight_secs <= 0.0` or `elapsed_secs <= 0.0` → `1.0`.
- `expected = (goal as f64) * (elapsed_secs / total_flight_secs).clamp(0.0, 1.0)`.
- If `delivered as f64 <= expected` → ramp up smoothly toward `1.0` (`(current_p * 1.25).clamp(0.1, 1.0)`).
- If `delivered as f64 > expected` → throttle down proportionally (`((expected / delivered as f64) as f32 * current_p).clamp(0.01, 1.0)`).

Background loop (every 60 s, configurable via `PACING_INTERVAL_SECS`):
- Queries ClickHouse `agg_hourly` for current delivery per `Live` Guaranteed (`tier = 2`) line item.
- Calls `compute_pacing_probability`; if `|new_p - current_p| >= 0.05` (or goal reached → transitions line item to `Exhausted`), updates Postgres and requests a debounced publish (`PUBLISH_DEBOUNCE = 2s`).

### Step 3: Transactional Outbox Dispatcher (`crates/workers/src/outbox.rs`)

Background loop (every 1 s):
- Claims unpublished rows (`SELECT id, tenant_id, topic, idempotency_key, payload FROM outbox WHERE published_at IS NULL ORDER BY created_at ASC LIMIT 100 FOR UPDATE SKIP LOCKED`).
- Publishes each row to NATS JetStream (`stream = WORKER_EVENTS_V1`, subject = `row.topic`, `Nats-Msg-Id = row.idempotency_key`).
- Marks `UPDATE outbox SET published_at = NOW() WHERE id = $1` only after JetStream acks.
- Also subscribes to `"publishes.v1.requested"` and drives `compile_and_publish`!

### Step 4: Wire `crates/workers/src/main.rs` & CI Integration Test

- Wire all three loops (`outbox`, `publish_consumer`, `pacing`) with graceful `Ctrl+C` shutdown via `tokio::sync::watch` and shared `sc_telemetry::init("sc-workers")`.
- Extend the `integration` job in `.github/workflows/ci.yml` to start `sc-api` and `sc-workers`, create a shop + placement + live campaign + approved creative, trigger publish, and assert that `/s/{shop_id}.json` and `/v/{shop_id}.json` are written with matching `version` and valid JSON schema!

---

## Mandatory Test Matrix

1. `pacing.rs`:
   - `delivered >= goal` → returns `0.0`.
   - Ahead of schedule (`delivered = 800`, `expected = 400`) → reduces probability strictly below `current_p`.
   - Behind schedule (`delivered = 200`, `expected = 500`) → increases probability toward `1.0`.
   - Output is always finite and within `[0.0, 1.0]`.
2. `publisher.rs`:
   - Only `Live` campaigns and `Approved`/`InUse` creatives appear in compiled setup JSON (`Draft`/`Paused` excluded).
   - Unusable/unsafe `href` (`http://...`) transitions publish to `Invalid` and does NOT overwrite `/s/{shop}.json` or `/v/{shop}.json`.
   - Mock `CdnTarget` verifies `put_setup` + `verify_setup_readable` ALWAYS execute before `put_version`.
   - Version check JSON parses cleanly into `sc_core::setup::VersionCheckPayload`.
3. End-to-end CI test: `sc-api` → `request_publish` → `outbox` → NATS → `sc-workers` → `CDN_DIR/s/{shop}.json` + `v/{shop}.json` verified on disk, and `publishes.state == 'live'`.

## Verification commands (ALL must pass)

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo deny --all-features check
```

Open one PR titled `Dashboard v1 (part 4/4): setup compiler, 1-minute pacing loop, and outbox worker`.

---

### Orchestrator Review Checklist

- [ ] `/v/{shop}.json` is strictly written AFTER `/s/{shop}.json` is verified readable; both use atomic `.tmp` + `rename`.
- [ ] `Draft`/`Paused`/`Exhausted` items and unapproved creatives never leak into published JSON.
- [ ] Pacing probability stays strictly in `[0.0, 1.0]` and hits `0.0` at 100% goal delivery.
- [ ] Outbox uses `FOR UPDATE SKIP LOCKED` and `Nats-Msg-Id` idempotency keys.
- [ ] Full CI (`rust`, `sdk`, `integration`) is green.
