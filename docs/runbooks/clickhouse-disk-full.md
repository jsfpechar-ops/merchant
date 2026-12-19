# Runbook: ClickHouse disk full

Severity: critical. Inserts fail once the data volume is full, the event-sink backs up, and freshness and billing-adjacent reporting stop. The fix is to add space first, then recover any gap from the archive.

## 1. Alert / Symptom

- Inserts fail with `NOT_ENOUGH_SPACE` or `Cannot reserve space` in the event-sink log and in `system.query_log`.
- The freshness alert `sc-pipeline-freshness-burn` fires as lag grows (see `nats-lag.md`).
- Node-level free space on the ClickHouse volume is below 10 %. The data volume is mounted at `/srv/data` (`clickhouse_data_mount` in `roles/clickhouse`); ClickHouse stores its data in `/srv/data/clickhouse/`.
- Note: there is no dedicated disk alert on main yet. Add one to `deploy/grafana/alerts/` as part of the follow-up.

## 2. Immediate Containment

1. Stop writes into ClickHouse so a failing insert does not leave partial parts behind. The event-sink is the only writer. Stopping it leaves events in JetStream (72-hour retention) and in the Parquet archive:

   ```bash
   APP=10.100.0.10
   ssh ubuntu@$APP 'sudo systemctl stop sc-event-sink && systemctl is-active sc-event-sink || true'
   ```

   Stopping the sink also stops the archive writer, so events from this window go to JetStream only until the sink restarts. That is still within the 72-hour window if you restart within a few hours.

2. Check how much space is actually free, on the host and in ClickHouse:

   ```bash
   ssh ubuntu@10.100.0.30 'df -h /srv/data; sudo du -sh /srv/data/clickhouse/* 2>/dev/null | sort -h | tail -n 10'
   ```

   ```sql
   SELECT name, path, formatReadableSize(free_space) AS free, formatReadableSize(total_space) AS total
   FROM system.disks;
   ```

3. Add space. The fastest safe fix is to grow the Hetzner volume. Set `volume_gb` for the ClickHouse or data profile in `deploy/tofu/main.tf` (stage 1 uses the `data` profile at 400 GB, stage 2 uses `clickhouse` at 1000 GB), then apply:

   ```bash
   cd deploy/tofu
   tofu plan -var-file=environments/prod.tfvars -out=grow.tfplan
   tofu apply grow.tfplan
   ```

   Hetzner volumes grow online. After the apply, resize the filesystem on the host (`sudo resize2fs /dev/disk/by-id/scsi-0HC_Volume_<id>` for ext4, or `xfs_growfs /srv/data` for XFS) and confirm with `df -h /srv/data`.

4. Do **not** delete ClickHouse partitions by hand as the first move. The `events` table already has a 60-day TTL (`0002_raw_events_60d_ttl.sql`), so the data that expires is designed to expire. Deleting a partition removes rows that may still be needed for billing evidence and for the archive comparison in the recovery steps.

## 3. Diagnosis

1. Which tables use the space:

   ```sql
   SELECT
       table,
       formatReadableSize(sum(bytes_on_disk)) AS on_disk,
       count() AS active_parts
   FROM system.parts
   WHERE database = 'merchant' AND active
   GROUP BY table
   ORDER BY sum(bytes_on_disk) DESC;
   ```

2. Whether the TTL is working. The `events` table should only hold roughly 60 days:

   ```sql
   SELECT min(event_time) AS oldest, max(event_time) AS newest, count() AS rows
   FROM events;
   ```

   If `oldest` is far older than 60 days, the TTL is not running. Check the table definition:

   ```sql
   SHOW CREATE TABLE events;
   ```

   and look for `MODIFY TTL toDateTime(event_time) + INTERVAL 60 DAY DELETE`. Check the TTL merge activity in `system.parts` and `system.merges`. The hourly aggregate `agg_hourly` keeps data for 5 years, which is intentional, so growth there is expected and slow.

3. Unmerged parts holding space. A burst of small inserts can leave many old parts before merges combine them:

   ```sql
   SELECT partition, count() AS parts, formatReadableSize(sum(bytes_on_disk)) AS size
   FROM system.parts
   WHERE database = 'merchant' AND table = 'events' AND active
   GROUP BY partition
   ORDER BY partition DESC
   LIMIT 12;
   ```

   Active parts are normal. Thousands in one partition point to insert pressure (see `nats-lag.md`).

4. Failed or stuck mutations, which can hold space:

   ```sql
   SELECT database, table, mutation_id, command, is_done, latest_fail_reason
   FROM system.mutations
   WHERE is_done = 0 OR latest_fail_reason != ''
   ORDER BY create_time DESC
   LIMIT 20;
   ```

5. Backups are not the cause. The nightly backup writes to R2, not to the local volume. Check the last backup log for the timing and result, but do not assume the backup filled the local disk:

   ```bash
   ssh ubuntu@10.100.0.30 'sudo grep CRON /var/log/syslog | tail -n 10; sudo tail -n 20 /var/mail/root'
   ```

## 4. Recovery & Verification

1. Confirm free space is comfortably above threshold (at least 20 %). Confirm ClickHouse is accepting inserts:

   ```sql
   SELECT 1 AS ok;
   ```

   ```bash
   ssh ubuntu@10.100.0.30 'curl -s http://<clickhouse-private-ip>:8123/ping'
   ```

2. Restart the event-sink and watch it drain:

   ```bash
   ssh ubuntu@10.100.0.10 'sudo systemctl start sc-event-sink && sleep 10 && systemctl is-active sc-event-sink'
   ```

   Lag should fall (see `nats-lag.md`). If JetStream has already expired messages (lag older than 72 hours), go to step 3.

3. **Gap recovery from the archive.** The event-sink writes hourly Zstd-compressed Parquet files under `ARCHIVE_DIR` (`archive/YYYY/MM/DD/HH/events-<id>.parquet`, default `/var/lib/sc/archive` on the app node). The `sc-replay-parquet` disaster-recovery CLI (brief 07a: `crates/analytics/src/bin/replay_parquet.rs`) rebuilds ClickHouse `events` from those files idempotently. Only run it after the merge that adds it to `main`:

   `sc-replay-parquet` is not one of the five release images (`collector`, `event-sink`, `api`, `workers`, `decision`). Run it from a build of the `crates/analytics` binary from the same commit that is deployed, on a host that can reach ClickHouse over the private network, with the archive directory copied or mounted read-only:

   ```bash
   sc-replay-parquet --archive-dir /path/to/archive
   ```

   Confirm the archive covers the gap before you run it: list the hours that are missing from ClickHouse and compare them with the archive directories (`archive/YYYY/MM/DD/HH/`).

   Replay is idempotent. Running it twice must give the same row count. Verify parity:

   ```sql
   SELECT uniqExact(event_id) AS unique_events FROM events FINAL
   WHERE event_time BETWEEN '<gap-start>' AND '<gap-end>';
   ```

   Compare that count with the number of unique `event_id` values in the archive for the same window. They must match.

4. Re-check the backup. The nightly BACKUP runs at 03:10 UTC through `/usr/local/sbin/sc-clickhouse-backup` and writes to the `clickhouse-backups` R2 bucket under `clickhouse/<timestamp>`. Confirm the most recent run has an object under that prefix, and that the next run is scheduled.

## 5. Post-Incident Follow-Up

- Record the time the disk filled, the time the sink stopped, the volume size before and after, and the replay window if one was needed.
- Add a Grafana alert on free space below 20 % for the ClickHouse volume, and a second one at 10 %. Put the alert rule in `deploy/grafana/alerts/` with a `runbook_url` pointing at this file.
- Review the volume sizing in `deploy/tofu/main.tf` against the measured growth per day, so stage 1 and stage 2 keep 30 % headroom.
- If the TTL was not running, add a test or a query check to the ClickHouse migrations and document the cause in `crates/analytics/migrations/` as a new migration, never by editing an applied one.
