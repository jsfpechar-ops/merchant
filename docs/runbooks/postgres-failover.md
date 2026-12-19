# Runbook: Postgres failover (replica promotion and pgBackRest PITR)

Severity: critical. Postgres 17 holds tenants, shops, publishes, billing ledger and audit rows. The storefront keeps working on the last published setup while Postgres is down (`valid_until` is 24 h), but dashboards, publishing, webhooks and billing stop.

Replication is asynchronous (`pg_basebackup -R` standby, see `deploy/ansible/roles/postgres`). Promotion can lose the transactions the replica had not yet received. Record the replay position before promoting (step 3) so the loss is measured, not guessed.

## 1. Alert / Symptom

- Primary unreachable: `psql` connections time out from the app tier, `/readyz` on `api` returns non-200 (it checks the database), `sc-api` and `sc-workers` logs show connection errors.
- Replica lag growing or replication stopped (`pg_stat_replication` empty on the primary).
- A bad migration or accidental `DELETE` that needs point-in-time recovery (PITR), not failover. Use the PITR path in step 6 for that case.

The DSN each service uses is `DATABASE_URL` in `deploy/ansible/group_vars/all/app.yml`. It is built from `postgres_primary_ip` in the inventory, so a failover is not complete until that inventory value points at the new primary and the app tier is redeployed.

## 2. Immediate Containment

1. Confirm the primary is actually down and not only unreachable from one place. From the ops host over WireGuard:

   ```bash
   PRIMARY=10.20.0.30   # private address of the current primary (postgres_primary_ip)
   ssh ubuntu@10.100.0.30 'sudo systemctl is-active postgresql@17-main; sudo -u postgres pg_isready -h 127.0.0.1 -p 5432'
   ```

   Only proceed to promotion when the primary is confirmed down or fenced. Never promote while the old primary can still accept writes: that is split brain.

2. Stop writers so no more transactions are attempted against the wrong node. Stop the API and workers on every app node:

   ```bash
   for APP in 10.100.0.10; do
     ssh ubuntu@$APP 'sudo systemctl stop sc-api sc-workers'
   done
   ```

   The collector does not write to Postgres (it publishes to NATS), so it can keep running. Events queue in NATS.

3. Fence the old primary, so a rebooted node does not come back as a writer. On the old primary host:

   ```bash
   ssh ubuntu@<old-primary-wg-address> 'sudo systemctl disable --now postgresql@17-main || true'
   ```

   If the host is still reachable and Postgres still answers, stop it instead of disabling only, and record that you did so.

4. Pick the most caught-up standby. On each candidate replica, check the last replayed position. Record it:

   ```bash
   ssh ubuntu@<replica-wg-address> "sudo -u postgres psql -h 127.0.0.1 -d merchant -Atc \"SELECT pg_is_in_recovery(), pg_last_wal_replay_lsn(), now() - pg_last_xact_replay_timestamp() AS replay_delay;\""
   ```

## 3. Diagnosis

1. Why the primary failed. Check the OS and Postgres logs on the old primary if it is reachable:

   ```bash
   ssh ubuntu@<old-primary-wg-address> 'sudo journalctl -u postgresql@17-main --since "2 hours ago" --no-pager | tail -n 200; df -h /srv/data; free -m'
   ```

   Disk full on `/srv/data` is the most likely cause on the data node. Check for it first.

2. Replication health from the old primary, if it answered earlier:

   ```sql
   SELECT application_name, client_addr, state, sync_state,
          pg_size_pretty(pg_wal_lsn_diff(pg_current_wal_lsn(), replay_lsn)) AS replay_lag
   FROM pg_stat_replication;
   ```

3. Data loss estimate. On the replica you are promoting, the replay delay from step 2.4 is the upper bound on lost commits. Confirm the last committed tenant-scoped write you can see, to size the gap in the incident:

   ```sql
   SELECT max(created_at) AS last_seen_write FROM shops;
   SELECT max(created_at) AS last_seen_outbox FROM outbox;
   ```

4. Archive status (WAL is shipped to R2 by pgBackRest). Check that archive-push is healthy, because a failed archive also blocks the old primary's last WAL:

   ```bash
   ssh ubuntu@<old-primary-wg-address> 'sudo -u postgres pgbackrest --stanza=sc info; sudo ls -t /var/log/pgbackrest/ | head -n 5'
   ```

## 4. Recovery & Verification: promote the replica

1. Promote the chosen replica (the one with the smallest replay delay):

   ```bash
   ssh ubuntu@<replica-wg-address> "sudo -u postgres psql -h 127.0.0.1 -d merchant -Atc \"SELECT pg_promote(true, 60);\""
   ssh ubuntu@<replica-wg-address> "sudo -u postgres psql -h 127.0.0.1 -d merchant -Atc 'SELECT pg_is_in_recovery();'"
   ```

   The second command must return `f`.

2. Point the app tier at the new primary. Set `postgres_primary_ip` in your real inventory (the private one, not committed; the example file is `deploy/ansible/inventory.example.ini`) to the new primary's private IP, then redeploy the app tier so `DATABASE_URL` is regenerated:

   ```bash
   cd deploy/ansible
   ansible-playbook -i inventory.ini playbook.yml --tags app -e @/tmp/secrets.yml -e @/tmp/digests.json
   ```

   Also update the `pg_hba` and replication configuration on the surviving standbys (run the postgres role against the new primary), so the remaining replica follows the new timeline.

3. Restart the app services and check them:

   ```bash
   for APP in 10.100.0.10; do
     ssh ubuntu@$APP 'sudo systemctl start sc-api sc-workers && sleep 5 && systemctl is-active sc-api sc-workers'
   done
   ```

4. Take a new full backup on the new timeline right away, so the next PITR point is clean:

   ```bash
   ssh ubuntu@<replica-wg-address> 'sudo -u postgres pgbackrest --stanza=sc --type=full backup'
   ```

   Standby seeding: rebuild the old primary as a standby (`pg_basebackup -R` against the new primary) only after it has been wiped or its timeline confirmed. Do not rejoin the old primary directly.

### Verification

- `pg_is_in_recovery()` is `f` on the new primary, and `t` on every standby.
- `SELECT count(*) FROM pg_stat_replication;` on the new primary shows the expected standbys.
- `curl -fsS http://127.0.0.1:8080/readyz` on the app node returns 200 (run as `ssh`).
- Row-level security still works. Run as the application role with a tenant set, and confirm a second tenant's rows are invisible:

  ```sql
  SET ROLE sc_app;
  SELECT set_config('app.tenant_id', '<tenant-a>', false);
  SELECT count(*) FROM shops;
  ```

- Background work resumes: after the workers restart, `outbox` rows get `published_at` values again. Check with `SELECT count(*) FROM outbox WHERE published_at IS NULL;` and confirm the count falls.
- Check `pgbackrest --stanza=sc check` passes on the new primary.

## 5. Post-Incident Follow-Up

- Record the measured data-loss window (replay delay at promotion), the time of promotion, and the time the app tier came back.
- Do not treat the old primary as trusted again until its timeline has been wiped and it has been re-seeded.
- If the failover was caused by disk, the data volume size and the alert thresholds must change (`deploy/tofu/main.tf`, `deploy/grafana/alerts/`).
- Replication is asynchronous. If the loss window is unacceptable, open a design discussion for synchronous standby (`synchronous_standby_names`) and its latency cost. Do not change it in the incident.

### PITR path (not failover)

Use this for logical damage such as a bad migration or an accidental delete. It restores to a new host, not the live primary.

1. Stop the app tier (step 2.2) and choose the target time just before the damage, in UTC (for example `2026-12-16 08:30:00+00`; convert from the user's zone, Europe/Prague, when quoting times to them).

2. On a new empty data node, restore the stanza to that time:

   ```bash
   sudo systemctl stop postgresql@17-main || true
   sudo -u postgres pgbackrest --stanza=sc --delta --type=time \
     "--target=2026-12-16 08:30:00+00" --target-action=promote restore
   sudo systemctl start postgresql@17-main
   ```

3. Verify the restored data, then either point the app at the restored host (step 4.2) or copy the missing rows back into the live primary with a reviewed script. Do not run ad hoc `UPDATE`s against the live primary.

4. Keep the damaged primary's data directory until the restore is verified. It is evidence.
