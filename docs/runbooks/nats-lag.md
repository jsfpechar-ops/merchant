# Runbook: NATS lag / pipeline freshness

Severity: warning. The freshness objective is p95 under 60 s from collection to ClickHouse (`docs/ARCHITECTURE.md` §10). Lag does not lose data while JetStream retains it, but the clock is running.

## 1. Alert / Symptom

- Grafana alert `sc-pipeline-freshness-burn` (`deploy/grafana/alerts/pipeline.yaml`, `slo: pipeline_freshness`) fires for 5 minutes when either:
  - `max(sc_sink_consumer_lag) > 50000` (the event-sink durable consumer is far behind the stream), or
  - `histogram_quantile(0.95, sum by (le) (rate(sc_sink_clickhouse_insert_duration_seconds_bucket[5m]))) > 10` (ClickHouse inserts are slow).
- Dashboards show `events` arriving late in ClickHouse while the collector looks healthy.

**The hard deadline:** JetStream stream `EVENTS_V1` keeps messages for 72 hours (`max_age` in `crates/collector/src/publisher.rs`). If the consumer falls further behind than that, the unprocessed messages expire. Treat lag above roughly 48 hours as a data-loss risk and escalate immediately. The hourly Parquet archive written by the event-sink is the second copy and the only recovery path after expiry, so do not lose that either.

## 2. Immediate Containment

1. Check the sink is running and talking to NATS and ClickHouse. The event-sink unit runs on the app tier:

   ```bash
   APP=10.100.0.10
   ssh ubuntu@$APP 'systemctl is-active sc-event-sink; sudo journalctl -u sc-event-sink --since "20 min ago" --no-pager | tail -n 100'
   ```

2. If the sink is crashlooping or hung, restart it once and watch lag for five minutes:

   ```bash
   ssh ubuntu@$APP 'sudo systemctl restart sc-event-sink'
   ```

   Do not restart repeatedly. Repeated restarts re-deliver batches and increase work for ClickHouse. The sink filters cross-batch retries with the dedup token, but each restart still adds load.

3. If ClickHouse is the bottleneck (insert p95 high, merges backing up), do not change the batch size as an emergency lever. `SINK_BATCH_SIZE` and `SINK_FLUSH_INTERVAL_MS` are not in the event-sink env allowlist in `deploy/ansible/group_vars/all/app.yml` today, so changing them needs a PR that adds them and redeploys with `--tags app`. Smaller batches also add insert count and make the bottleneck worse, so only tune them after the diagnosis in section 3.

4. If lag is past 24 hours and rising, page the on-call owner of the data platform. Do not wait for the alert to clear.

5. Do not purge the JetStream stream or delete the Parquet archive during containment. Those are the recovery copies.

## 3. Diagnosis

1. **Where is the lag?** Check the NATS consumer. The monitoring endpoint listens on the private address only (`http: <private_ip>:8222` in `nats-server.conf.j2`), so query it from an app node or the ops host over WireGuard:

   ```bash
   NATS_MON=http://<nats-private-ip>:8222
   curl -s "$NATS_MON/jsz?streams=1&consumers=1" | python3 -m json.tool | less
   ```

   Look at `num_pending` and `num_ack_pending` for the sink's durable consumer. The default durable name is `event-sink-v1` (`SINK_CONSUMER_NAME` default in `crates/event-sink/src/consumer.rs`; the playbook does not override it). Look at `last_active` too. High `num_ack_pending` with no movement means the sink is holding batches it has not acknowledged.

   The same data is available with the `nats` CLI if installed on the ops host: `nats consumer info EVENTS_V1 <consumer-name>`.

2. **Is the sink receiving?** Consumer `delivered` moving but `ack_floor` not moving means batches are failing before ack. Check the sink log for `insert` errors.

3. **ClickHouse insert health.** Run on the ClickHouse node (or with `clickhouse-client` through the private address):

   ```sql
   SELECT
       toStartOfMinute(event_time) AS minute,
       count() AS inserts,
       quantileTDigest(0.95)(query_duration_ms) AS p95_ms,
       countIf(exception != '') AS failed
   FROM system.query_log
   WHERE query_kind = 'Insert'
     AND event_time > now() - INTERVAL 1 HOUR
     AND type IN ('QueryFinish', 'ExceptionWhileProcessing')
   GROUP BY minute
   ORDER BY minute;
   ```

4. **Too many parts.** Many small inserts create parts faster than merges can combine them, which slows every insert:

   ```sql
   SELECT table, count() AS active_parts, formatReadableSize(sum(bytes_on_disk)) AS size
   FROM system.parts
   WHERE database = 'merchant' AND active
   GROUP BY table
   ORDER BY active_parts DESC;
   ```

   Check merge pressure:

   ```sql
   SELECT table, elapsed, progress, num_parts FROM system.merges ORDER BY elapsed DESC LIMIT 10;
   ```

5. **Recent insert errors** (disk, memory, schema):

   ```sql
   SELECT event_time, exception_code, substring(exception, 1, 200) AS exception
   FROM system.query_log
   WHERE type = 'ExceptionWhileProcessing' AND event_time > now() - INTERVAL 1 HOUR
   ORDER BY event_time DESC
   LIMIT 20;
   ```

   If the errors mention disk space, go to `clickhouse-disk-full.md`.

6. **Freshness by shop**, to see whether lag is global or one tenant's burst:

   ```sql
   SELECT shop_id,
          max(event_time) AS newest_event,
          now() - max(event_time) AS age
   FROM events
   WHERE event_time > now() - INTERVAL 2 HOUR
   GROUP BY shop_id
   ORDER BY age DESC
   LIMIT 20;
   ```

   A single shop with a huge burst usually resolves on its own. Systemic lag shows many shops aging together.

## 4. Recovery & Verification

- `max(sc_sink_consumer_lag)` returns below 50,000 and falls steadily toward zero.
- `num_pending` on the durable consumer is near zero and `ack_floor` is advancing with `delivered`.
- The insert p95 is back under 10 s in Grafana.
- Freshness query (diagnosis step 6) shows the newest event within a minute of now for active shops.
- Confirm no data loss: compare the sink's `sc_sink_events_inserted_total` over the window with the collector's accepted request count, and check the rows present. Duplicates are normal after a restart and are collapsed by `ReplacingMergeTree` on `event_id`. Check with:

  ```sql
  SELECT count() AS rows, uniqExact(event_id) AS unique_events FROM events FINAL
  WHERE event_time > now() - INTERVAL 2 HOUR;
  ```

  The dedup check is correct only with `FINAL` or after merges.

- If messages expired from JetStream before they were consumed, recover from the Parquet archive using `sc-replay-parquet` (see `clickhouse-disk-full.md`, Recovery step 3). That CLI ships with the Stage 2 decision work (brief 07a) and must be merged before this step is possible.

## 5. Post-Incident Follow-Up

- Record the peak lag, the time it crossed 50,000, and the time it returned under threshold.
- If expiry occurred, record the window of expired messages and the replay result, and tell the affected sponsors and owners in the next report if their data window has a gap.
- If ClickHouse was the bottleneck, review the batch size and flush interval against the observed insert p95, and consider whether the `events` table needs a larger merge budget or a second ClickHouse node (stage 2 profile in `deploy/tofu/main.tf`).
- If the sink crashed, add or extend a test in `crates/event-sink` for the failing path.
- Update the thresholds in `deploy/grafana/alerts/pipeline.yaml` only with a note explaining the measured baseline.
