# Brief `01b` — `sc-event-sink` Dedup Ring, Archive/Spool Pruning, 60-Day Raw `events` TTL & Hot-Reloadable GIVT Lists

*Paste everything below the line into your implementing AI on a clean branch off `main`.*

---

## 1. Explicit Scope Boundary

* **Files to create or edit**
  * `crates/core/src/limits.rs` (add sink dedup capacity, local archive retention, spool cap, and GIVT reload interval constants)
  * `crates/event-sink/src/dedup.rs`, `crates/event-sink/src/consumer.rs`, `crates/event-sink/src/archive.rs`, `crates/event-sink/src/lib.rs`
  * `crates/collector/src/spool.rs`, `crates/collector/src/ivt.rs`, `crates/collector/src/http.rs`, `crates/collector/src/main.rs`
  * `crates/analytics/migrations/0002_raw_events_60d_ttl.sql` and `crates/analytics/src/migrations.rs` (register version `2` migration tightening raw `events` TTL from 13 months to 60 days while preserving `agg_hourly` for 5 years)
  * `.env.example` (document `ARCHIVE_PRUNE_ENABLED`)
* **Explicitly out of scope**
  * Adding any new third-party crates to `Cargo.toml` or `deny.toml`.
  * Modifying the 31-field `IncomingEvent` wire format or `EventRow` schema.

## 2. Verbatim Contracts (Verified Against `main`)

### A. Constants to Append to `crates/core/src/limits.rs`

```rust
/// Bounded in-memory event_id deduplication ring in sc-event-sink (262,144 UUIDs ≈ 4 MiB RAM).
pub const SINK_DEDUP_RING_CAPACITY: usize = 262_144;

/// Maximum local Parquet archive age before automatic pruning once verified (72 hours).
pub const LOCAL_ARCHIVE_RETENTION: Duration = Duration::from_secs(72 * 60 * 60);

/// Maximum local collector disk-spool budget before shedding oldest files (512 MiB).
pub const MAX_SPOOL_BYTES: u64 = 512 * 1024 * 1024;

/// Background hot-reload check interval for external GIVT bot/ASN/CIDR files (15 minutes).
pub const IVT_LIST_RELOAD_INTERVAL: Duration = Duration::from_secs(15 * 60);
```

### B. Upstream Batch Deduplicator (`crates/event-sink/src/dedup.rs`)

ClickHouse `agg_hourly_mv` aggregates inserted blocks immediately before `ReplacingMergeTree` merges duplicates in the background, and `insert_deduplication_token` in `crates/analytics/src/lib.rs` only deduplicates identical batch replays with the exact same `dedup_token`. Filter cross-batch `event_id` duplicates inside `sc-event-sink` before calling `sc_analytics::insert_events_batch`:

```rust
use sc_core::event::Event;
use std::collections::{HashSet, VecDeque};
use uuid::Uuid;

pub struct RecentEventDedup {
    capacity: usize,
    ring: VecDeque<Uuid>,
    seen: HashSet<Uuid>,
}

impl RecentEventDedup {
    pub fn with_capacity(capacity: usize) -> Self;

    /// Returns `true` if `event_id` is new (and records it); `false` if already seen in window.
    pub fn insert(&mut self, event_id: Uuid) -> bool;

    /// Filters a batch of events in-place order, returning `(unique_events, dropped_duplicates)`
    /// and recording their IDs.
    pub fn filter_batch(&mut self, events: Vec<Event>) -> (Vec<Event>, usize);

    /// Non-mutating batch filter against `seen` plus intra-batch uniqueness so callers can
    /// defer committing IDs until downstream writes succeed.
    pub fn prepare_batch(&self, events: Vec<Event>) -> (Vec<Event>, usize);

    /// Commits previously prepared `event_id`s after ClickHouse and Parquet writes succeed.
    pub fn commit(&mut self, ids: impl IntoIterator<Item = Uuid>);
}
```

* **Ack Ordering Rule in `crates/event-sink/src/consumer.rs`:** Filter each fetched batch with `prepare_batch` (which uses a batch-local `HashSet<Uuid>` plus `self.seen`), and call `dedup.commit(...)` **only after** both `sc_analytics::insert_events_batch` and `archiver.write_events` succeed (immediately before `msg.ack().await`), so a `Nak`ed batch is never falsely suppressed on redelivery.

### C. ClickHouse Migration `crates/analytics/migrations/0002_raw_events_60d_ttl.sql`

`0001_events_and_agg_hourly.sql` currently sets `TTL toDateTime(event_time) + INTERVAL 13 MONTH DELETE` on `events` while keeping `agg_hourly` for `5 YEAR`. Cut SSD storage burn from retained GIVT/SIVT traffic (`AGENTS.md` §4 requires retaining invalid traffic rather than dropping it) while relying on hourly Zstd Parquet archives for long-term replay:

```sql
ALTER TABLE events
    MODIFY TTL toDateTime(event_time) + INTERVAL 60 DAY DELETE;
```

Register this migration as `version: 2` in `MIGRATIONS` inside `crates/analytics/src/migrations.rs`.

### D. Archive Pruning & Hot-Reloadable GIVT Lists

* **`LocalParquetArchiver::prune_older_than(&self, max_age: Duration) -> anyhow::Result<u64>`** in `crates/event-sink/src/archive.rs`: deletes closed `.parquet` files older than `LOCAL_ARCHIVE_RETENTION` when `ARCHIVE_PRUNE_ENABLED=1`, removing empty `YYYY/MM/DD/HH` directories.
* **`DiskSpool::total_bytes(&self) -> anyhow::Result<u64>`** in `crates/collector/src/spool.rs`: enforces `MAX_SPOOL_BYTES` (shedding oldest `.ndjson` files as needed) so an extended NATS outage cannot exhaust root NVMe disk.
* **Hot-Reloadable `IvtClassifier`** in `crates/collector/src/http.rs`, `crates/collector/src/ivt.rs`, & `crates/collector/src/main.rs`: change `pub ivt: Arc<IvtClassifier>` in `CollectorState` to `pub ivt: Arc<tokio::sync::RwLock<IvtClassifier>>` and spawn a background task every `IVT_LIST_RELOAD_INTERVAL` calling `IvtClassifier::from_env()` to swap updated `BOT_UA_LIST_PATH`, `DATACENTER_ASN_LIST_PATH`, and `DATACENTER_CIDR_LIST_PATH` atomically without restarting `sc-collector`.

## 3. Critical Traps — Do NOT Do These

* **Do NOT record `event_id` in `RecentEventDedup` before ClickHouse and Parquet writes succeed** — if ClickHouse returns an error and the consumer sends `AckKind::Nak`, recording early would drop the entire batch on retry.
* **Do NOT use deprecated `clickhouse::Client::with_option(...)`** — always use `with_setting(...)` per `AGENTS.md` §5.
* **Do NOT persist or log `client_ip` during GIVT reloads or classification** — `AGENTS.md` §4 strictly forbids storing IP addresses.
* **Do NOT drop GIVT/SIVT events in `sc-collector` or `sc-event-sink`** — only duplicate `event_id` retries are deduplicated; invalid traffic must still be written with `ivt_flags` and `traffic_class`.
* **Do NOT use `.unwrap()`, `.expect()`, `panic!()`, or `todo!()`** outside `#[cfg(test)]`.

## 4. Ordered Implementation Steps With Checkpoints

1. **Limits & Dedup Ring:** Add the four constants to `crates/core/src/limits.rs` and implement `crates/event-sink/src/dedup.rs` with unit tests for ring eviction and intra-batch + cross-batch duplicates.
   * *Checkpoint:* `cargo test -p sc-core -p sc-event-sink`
2. **Consumer, Archive Pruning & ClickHouse Migration:** Wire `RecentEventDedup` post-write commit and `LocalParquetArchiver::prune_older_than` into `crates/event-sink/src/consumer.rs` and `archive.rs`, and add + register `0002_raw_events_60d_ttl.sql` in `crates/analytics/migrations/` and `crates/analytics/src/migrations.rs`.
   * *Checkpoint:* `cargo test -p sc-event-sink -p sc-analytics`
3. **Spool Cap & Hot GIVT Reload:** Add `DiskSpool::total_bytes` + `MAX_SPOOL_BYTES` cap enforcement in `crates/collector/src/spool.rs` and `Arc<RwLock<IvtClassifier>>` periodic reload in `crates/collector/src/http.rs` and `main.rs`.
   * *Checkpoint:* `cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace && cargo deny --all-features check`

## 5. Mandatory Test Matrix

| Test Case | Input | Expected Output / Side Effect |
| :--- | :--- | :--- |
| **Intra-batch duplicate `event_id`** | Batch of 3 events where `events[0].event_id == events[2].event_id` | `filter_batch` returns `2` unique events, `1` duplicate dropped |
| **Cross-batch duplicate `event_id` (simulating `make load-test --duplicate-rate 0.05`)** | Batch 1 inserts `uuid-A`; Batch 2 (new `dedup_token`) repeats `uuid-A` | Batch 2 drops `uuid-A` before ClickHouse insert; `agg_hourly_mv` counts `uuid-A` **once** |
| **Ring capacity eviction** | Ring capacity `4`; insert `u1, u2, u3, u4, u5` | `u1` is evicted (`insert(u1) == true`); `u2..=u5` remain deduplicated (`insert(u2) == false`) |
| **Failed ClickHouse write preserves retry** | ClickHouse insert fails on Batch 1 (`uuid-B`); JetStream redelivers Batch 1 | `uuid-B` was **not** committed to `RecentEventDedup` on failure and is inserted cleanly on retry |
| **Hot GIVT file reload** | Update temp file at `DATACENTER_ASN_LIST_PATH` to add ASN `24940` and trigger reload | Subsequent `POST /v1/e` with `x-asn: 24940` sets `ivt_flags::DATACENTER_ASN` and `TrafficClass::Suspect` |
| **Local archive prune & spool cap** | Expired `.parquet` files older than retention; spool writes exceeding `max_bytes` | Expired files + empty hour dirs removed; oldest spool files shed so total stays within cap |

## 6. Orchestrator Review Checklist

- [ ] `git grep -nE "\.unwrap\(\)|\.expect\(|panic!\(|todo!\(" crates/event-sink/src crates/collector/src crates/analytics/src` returns **0 matches** outside `#[cfg(test)]`.
- [ ] `Cargo.toml` adds **0 new external crates**.
- [ ] `RecentEventDedup` commits seen IDs **only after** ClickHouse + Parquet succeed in `crates/event-sink/src/consumer.rs`.
- [ ] `crates/analytics/src/migrations.rs` registers `0002_raw_events_60d_ttl` as version `2`.
- [ ] All four verification commands (`fmt`, `clippy`, `test`, `deny`) pass.
