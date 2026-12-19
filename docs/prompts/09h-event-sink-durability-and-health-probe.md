# Brief `09h` — Event-Sink Parquet-First Ordering, `fsync` Before Rename, Chunked Acks, Graceful Drain & Health Probe

*Paste everything below the line into your implementing AI on a clean branch off `main` (parallelizable with `09a`–`09g`).*

---

## 1. Explicit Scope Boundary

* **Allowed files to edit:**
  * `crates/event-sink/src/archive.rs`
  * `crates/event-sink/src/consumer.rs`
  * `crates/event-sink/src/main.rs`
  * `.env.example`
* **Explicitly out of scope:** Changing the 39-column Arrow/Parquet schema in `event_schema()` or `crates/analytics/src/replay.rs`; adding heavy new dependencies to `crates/event-sink/Cargo.toml` (use `tokio::net::TcpListener` for the lightweight `/healthz` + `/readyz` probe — zero new crates!).

## 2. Verbatim Contracts (Verified Against `main`)

### A. Parquet-First Persistence Ordering (Eliminate `agg_hourly_mv` Double-Count — `crates/event-sink/src/consumer.rs`)

* **Bug (GAP-39):** In `persist_deduped_batch`, `insert_ch(...)` currently runs **before** `write_archive(...)`. If ClickHouse succeeds and `write_archive` fails (transient disk pressure/I/O error), `dedup.commit` is skipped and the NATS batch is NAKed. On redelivery, new messages shift the batch sequence set, changing `compute_dedup_token` and bypassing ClickHouse `insert_deduplication_token`. While `events` (`ReplacingMergeTree`) deduplicates on merge, **`agg_hourly_mv` (`AggregatingMergeTree`) immediately sums the duplicate block a second time, permanently inflating hourly totals**.
* **Fix:**
  * In `persist_deduped_batch`: run `write_archive(Arc::clone(&shared_events)).await?;` **BEFORE** `let inserted = insert_ch(shared_events).await?;`.
  * Local Parquet files are atomic and deduplicated by `event_id` during disaster-recovery replay (`sc-replay-parquet`), so a ClickHouse failure after Parquet write is 100% safe, while a local disk failure aborts before touching ClickHouse (zero MV inflation).
  * Update `failed_parquet_archive_does_not_suppress_retry` and `failed_clickhouse_write_does_not_suppress_retry` in `consumer.rs` to assert that when `write_archive` fails, `insert_ch` is invoked **0 times**, and in both failure cases `dedup.is_empty()` remains `true`.

### B. `fsync` Parquet Files Before Atomic Rename & Prune Stale `.parquet.tmp` Files (`crates/event-sink/src/archive.rs`)

* In `write_parquet_file(path: &Path, events: &[&Event]) -> anyhow::Result<()>`:
  * Verified in `parquet 60.2.0`: `ArrowWriter::into_inner(mut self) -> Result<W>` flushes buffered row groups, writes the `PAR1` metadata footer (`SerializedFileWriter::into_inner`), and returns the underlying `std::fs::File`!
  * Replace `writer.close().context("finalize Parquet file")?;` with:
    ```rust
    let file = writer.into_inner().context("finalize Parquet file")?;
    file.sync_all().context("fsync Parquet file")?;
    ```
  * In the caller (`write_events`): if `write_parquet_file(&tmp_path, &group)` fails, remove `&tmp_path` (`let _ = fs::remove_file(&tmp_path);`) before returning `Err`.
* In `prune_dir_recursive`: also remove orphaned `*.parquet.tmp` files whose `metadata.modified()` is older than `Duration::from_secs(3600)` (1 hour) so crash leftovers do not accumulate.

### C. Chunked Concurrent NATS Acks/NAKs, `max_deliver: 20`, Graceful `SIGTERM` Drain & `/healthz`/`/readyz` (`crates/event-sink/src/{consumer,main}.rs`)

* In `run_sink` (`crates/event-sink/src/consumer.rs`):
  * Set `max_deliver: 20` on `pull::Config` so an unrecoverable schema bug cannot spin indefinitely while transient ClickHouse restarts still redeliver cleanly.
  * Replace sequential `for msg in ack_msgs { msg.ack().await }` and `for msg in ack_msgs { msg.ack_with(Nak(...)).await }` loops with chunked `futures::future::join_all` (`for chunk in ack_msgs.chunks(512)` -> `join_all(chunk.iter().map(...)).await`). (`futures` is already in `crates/event-sink/Cargo.toml`!)
  * On `shutdown` signal: flush any already-collected `batch` before exiting `run_sink` so graceful `SIGTERM` restarts do not leave up to 10,000 events waiting 60 seconds for `ack_wait` expiry.
* In `crates/event-sink/src/main.rs`:
  * Add an optional lightweight HTTP health probe listener when `SINK_HEALTH_ADDR` is set (e.g. `127.0.0.1:8083`, documented in `.env.example`), using `tokio::net::TcpListener` (no new crates):
    * `GET /healthz` -> `HTTP/1.1 200 OK` (`{"status":"ok"}`)
    * `GET /readyz` -> checks `nats.connection_state() == Connected` and ClickHouse `SELECT 1` (with 2s timeout) -> `200 OK` or `503 Service Unavailable`.

## 3. Critical Traps — Do NOT Do These

* **Do NOT change any column name, order, or Arrow `DataType` in `event_schema()`:** `archived_events_round_trip_through_replay_decoder` must remain 100% green.
* **Do NOT add `axum` or any new external crate to `crates/event-sink/Cargo.toml`** when a minimal `tokio::net::TcpListener` handler keeps the binary lean and `deny.toml` untouched.
* **No `.unwrap()` / `.expect()` outside `#[cfg(test)]`.**

## 4. Ordered Implementation Steps with Checkpoints

1. Update `crates/event-sink/src/archive.rs` (`writer.into_inner()?` + `file.sync_all()?`, error temp cleanup, stale `.parquet.tmp` pruning).
   Checkpoint: `cargo test -p sc-event-sink archive::tests`
2. Update `crates/event-sink/src/consumer.rs` (Parquet-first order, chunked `join_all` acks/NAKs, `max_deliver: 20`, graceful shutdown flush).
   Checkpoint: `cargo test -p sc-event-sink consumer::tests`
3. Add optional `SINK_HEALTH_ADDR` `/healthz` + `/readyz` probe in `crates/event-sink/src/main.rs` and document in `.env.example`.
4. Run all four verification gates:
   ```sh
   cargo fmt --all --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   cargo deny --all-features check
   ```

## 5. Mandatory Test Matrix

| Test Case | Input / Setup | Expected Output / Status |
| :--- | :--- | :--- |
| Parquet error skips ClickHouse | `write_archive` returns `Err("disk full")` | `insert_ch` call count == `0`; `dedup.is_empty() == true` |
| ClickHouse error retries cleanly | `write_archive` returns `Ok(())`, `insert_ch` returns `Err` | `persist_deduped_batch` returns `Err`; `dedup.is_empty() == true`; retry succeeds |
| Stale `.parquet.tmp` cleanup | `events-123.parquet.tmp` with mtime > 2h ago | `prune_older_than_at` removes orphan `.tmp` file and prunes empty dir |
| Round-trip `fsync` Parquet | `archiver.write_events(&events)` -> `read_parquet_events` | Decoded events equal input events field-for-field with valid `PAR1` footer |

## 6. Orchestrator Review Checklist

- [ ] `write_archive` executes **before** `insert_ch` in `persist_deduped_batch`.
- [ ] `write_parquet_file` calls `writer.into_inner()?` followed by `file.sync_all()?` before `fs::rename`.
- [ ] NATS acks and NAKs use chunked `futures::future::join_all` (zero sequential 10k `.await` loops).
- [ ] Graceful shutdown flushes the in-flight batch before exiting.
- [ ] All four verification commands (`fmt`, `clippy`, `test`, `deny`) pass with exit code `0`.
