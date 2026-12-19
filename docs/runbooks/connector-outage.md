# Runbook: Connector outage (Shoptet, Shopify, or web embed sync failing)

Severity: warning per affected platform, critical if a platform outage blocks publishing for a large share of shops. Storefronts keep showing the last published setup until its `valid_until` (24 h), so most shoppers see no change for a while. Our job is to stop the sync from making things worse and to resume cleanly.

## 1. Alert / Symptom

- Merchants report that catalog, orders, or publishing are stale.
- Connector sync errors in the `sc-workers` log: HTTP 429 or 5xx from the platform API, token expiry, or repeated timeouts.
- `connector_installs.state` shows `degraded` for many shops on one platform.
- The outbox backs up: rows in `outbox` with `published_at IS NULL` grow for a topic that calls the platform.

There is no connector-specific Grafana alert on main yet. Detect it with the queries in section 3 and add an alert as a follow-up.

## 2. Immediate Containment

1. **Confirm the platform is the cause**, not us. Check the platform status page and a single direct API call with a test token. Do not keep calling the platform while it is failing with 429 or 5xx; retries add to the outage.

2. **Stop the sync if it is hammering the platform.** The sync client retries with exponential backoff: Shoptet starts at 250 ms and caps at 1 s, honouring `Retry-After` up to 30 s (`crates/shoptet/src/client.rs`); Shopify caps backoff at 30 s (`crates/shopify/src/client.rs`). Those limits bound the retry rate, but many shops retrying in parallel still add load. There is **no circuit breaker in code on main**, and no per-platform pause flag. The only lever is stopping the workers, which also stops every other worker job:

   ```bash
   for APP in 10.100.0.10; do
     ssh ubuntu@$APP 'sudo systemctl stop sc-workers'
   done
   ```

   Stop workers only while the platform is failing with 429 or 5xx. Restart them as soon as the platform recovers (section 4). Record the stop time.

3. **Do not disable or uninstall shops** because of a platform outage. Uninstall is a merchant action and it wipes tokens (`wipe_token_and_raise_kill_switch` in `crates/db/src/repos/connectors.rs`). The only automatic uninstall path is a real `app/uninstalled` webhook from Shopify.

4. **Protect the storefront.** If the platform outage also breaks the loader on that platform, follow `bad-sdk-release.md` for the purge steps. Otherwise do nothing on the CDN.

## 3. Diagnosis

1. Connector state per platform. Run on the primary as the `postgres` OS user (operator use; bypasses RLS):

   ```sql
   SELECT platform, state, count(*) AS installs
   FROM connector_installs
   GROUP BY platform, state
   ORDER BY platform, state;
   ```

2. Which shops are degraded and for how long:

   ```sql
   SELECT shop_id, platform, state, state_changed_at, now() - state_changed_at AS in_state
   FROM connector_installs
   WHERE state IN ('degraded', 'syncing')
   ORDER BY state_changed_at
   LIMIT 100;
   ```

   A large number entering `degraded` at the same minute is the platform. A slow trickle is usually token expiry or one merchant's configuration.

3. Token expiry. Shoptet and Shopify tokens have expiry times (`token_expires_at`). Check whether the failures are authentication errors, and whether a refresh is due:

   ```sql
   SELECT platform, count(*) AS expiring_soon
   FROM connector_installs
   WHERE token_expires_at IS NOT NULL AND token_expires_at < now() + INTERVAL 1 DAY
   GROUP BY platform;
   ```

4. Outbox backlog, by topic. Outbox rows have a unique `idempotency_key`, so a retry does not duplicate work:

   ```sql
   SELECT topic, count(*) AS pending, min(created_at) AS oldest
   FROM outbox
   WHERE published_at IS NULL
   GROUP BY topic
   ORDER BY pending DESC;
   ```

5. Publishes stuck in a platform push. A publish that stays in `pushing` for longer than an hour is a stuck push, not a slow one:

   ```sql
   SELECT state, count(*) AS publishes, min(state_changed_at) AS oldest
   FROM publishes
   WHERE state IN ('pushing', 'partially_live', 'failed')
   GROUP BY state;
   ```

6. The worker log, filtered to the platform, for the last hour. Look for HTTP status codes and `Retry-After` values:

   ```bash
   ssh ubuntu@10.100.0.10 'sudo journalctl -u sc-workers --since "1 hour ago" --no-pager | grep -iE "shoptet|shopify|429|503|401|timeout" | tail -n 200'
   ```

## 4. Recovery & Verification

1. Confirm the platform is healthy again with one direct call, then restart the workers:

   ```bash
   ssh ubuntu@10.100.0.10 'sudo systemctl start sc-workers && sleep 10 && systemctl is-active sc-workers'
   ```

2. Let the backlog drain gradually. Watch the outbox query (section 3, step 4) and the connector state query (step 1). `degraded` installs should move back to `active` without manual action. Do not run a bulk replay of every pending outbox row at once: that re-creates the load that caused the outage.

3. Token problems: if a token expired, ask the merchant to re-authorize through the connector flow. Do not copy tokens between shops, and do not write tokens by hand. Tokens are stored encrypted (`encrypted_token`).

4. Publishes: a publish that is `failed` or stuck in `pushing` is retried by the publisher. If it does not recover after the platform is healthy, record the publish id and re-request the publish from the dashboard rather than editing its state in SQL. Editing `publishes.state` by hand bypasses the `state_transitions` record.

5. Verification: connector states return to `active`, the outbox pending count falls to the normal baseline, and a test shop's catalog updates within one sync interval.

## 5. Post-Incident Follow-Up

- Record the platform, the start and end times, the number of shops that entered `degraded`, and the time workers were stopped.
- Add a circuit breaker to the Shoptet and Shopify clients as a PR: open after a sustained run of 429 or 5xx, with a half-open probe. Document the thresholds in `docs/RUNTIME-PROTOCOL.md` §6 and keep them in the single config module, not as magic numbers.
- Add a per-platform pause flag so the worker can stop one platform without stopping everything. This removes the need to stop `sc-workers` in section 2.
- Add an alert on `connector_installs` degraded count and on the outbox pending count per topic.
- Review token refresh timing: if tokens expired during the outage, move the refresh earlier.
