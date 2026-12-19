# Runbook: Bad SDK release (storefront placement breakage)

Severity: critical for the affected shops. A bad `sc.js` or hashed SDK can break a merchant's page, cause layout shift, or serve creatives that should be stopped. Contain first, then roll back. The storefront does not depend on our servers being up, so a rollback reaches shoppers through the CDN and the version check, not through a deploy of the app tier.

## 1. Alert / Symptom

- Reports from merchants or shoppers about a broken placement, missing shop CSS, a blank slot, or a layout jump.
- A drop in `view_promotion` / `viewable` events or a spike in `sdk_version`-specific errors in ClickHouse (see step 3).
- A Lighthouse or CLS regression from the SDK release check (budgets: loader at most 1.5 KB gzipped, base SDK at most 22 KB gzipped, see `docs/adr/0004-sdk-base-guard-22kb.md`).
- A creative or template that should not be live (an advertiser pause, a policy problem, a `sponsored` label missing). Treat that as containment, not as an SDK release problem.

## 2. Immediate Containment

Decide the scope before changing anything: one shop, one platform, or every shop. Write the decision in the incident record.

1. **Stop the affected shop's delivery (per shop).** The shop kill switch is `shops.kill_switch`. The publisher writes it into the setup and version payload (`"kill": bundle.kill_switch` in `crates/workers/src/publisher.rs`), so a kill reaches shoppers through the version check within about 30 to 60 seconds, even through a stale page cache (`docs/TRAFFIC-QUALITY.md`). Setting the column alone does not republish it. Run:

   ```bash
   ssh ubuntu@10.100.0.30 "sudo -u postgres psql -d merchant -v tenant=<tenant_id> -v shop=<shop_id> -c \"UPDATE shops SET kill_switch = TRUE WHERE tenant_id = :'tenant'::bigint AND id = :'shop'::bigint;\""
   ```

   Then trigger a publish for that shop, so the new version file reaches the CDN: use the dashboard publish action for the shop (`POST /shops/publish`). The publish writes `s/<shop>.json` and advances `v/<shop>.json`.

2. **Stop all delivery (every shop, "global kill").** There is no single global kill switch in the schema on main. The only switch is per shop. For a mass stop, apply the per-shop kill to every affected shop, scoped by platform so you do not touch unrelated shops:

   ```bash
   ssh ubuntu@10.100.0.30 "sudo -u postgres psql -d merchant -c \"UPDATE shops SET kill_switch = TRUE WHERE platform = 'shoptet';\""
   ```

   Then publish each affected shop (step 1). This is a manual procedure until a global switch is implemented. Record the list of shop ids you changed, so you can revert exactly those rows.

3. **Roll back the loader, which is the fastest reversal for every shop.** Each SDK version lives at its own hashed URL, and the loader `sc.js` points at the current one with `max-age=300` (`docs/TRAFFIC-QUALITY.md`). To roll back, restore the previous loader object from the `cdn-artifacts` R2 bucket. Find the previous good version first (the release run's artifacts, or the bucket listing):

   ```bash
   R2_ENDPOINT=https://<account_id>.r2.cloudflarestorage.com
   aws s3 ls s3://cdn-artifacts/ --recursive --endpoint-url "$R2_ENDPOINT" | grep -E "sc\.js|sdk" | tail -n 20
   aws s3 cp s3://cdn-artifacts/<previous-good-prefix>/sc.js ./sc.js --endpoint-url "$R2_ENDPOINT"
   aws s3 cp ./sc.js s3://cdn-artifacts/sc.js --endpoint-url "$R2_ENDPOINT" --cache-control "public, max-age=300"
   ```

   Replace `<previous-good-prefix>` with the object prefix of the last good SDK build, which you read from the bucket listing and the release run's artifacts. The loader path shown (`sc.js` at the bucket root) is the expected layout; confirm it in the listing before copying, because the SDK build and publish step sets the actual prefixes. Use the R2 credentials from the operator password manager (never from the repo).

4. **Purge the Cloudflare cache** for the loader and the shop setup files, so stale copies are removed now and not after `max-age` expires. Use the zone id and API token from the environment (`CLOUDFLARE_ZONE_ID`, `CLOUDFLARE_API_TOKEN`; the token is the purge-scoped token, not the account owner token):

   ```bash
   curl -fsS -X POST "https://api.cloudflare.com/client/v4/zones/$CLOUDFLARE_ZONE_ID/purge_cache" \
     -H "Authorization: Bearer $CLOUDFLARE_API_TOKEN" \
     -H "Content-Type: application/json" \
     --data '{"files":["https://<cdn-host>/sc.js","https://<cdn-host>/s/<shop_id>.json","https://<cdn-host>/v/<shop_id>.json"]}'
   ```

   Purge by exact URL: setup files are purged per publish by URL, because we know every URL (`docs/TRAFFIC-QUALITY.md`). Purge by tag only if the plan supports it.

5. **Shoptet and other platform caches.** Shoptet serves the loader from its own CDN, and the platform's page cache can keep an old loader for longer than our `max-age`. We cannot purge that cache. Rely on the setup `valid_until` (publish time plus 24 hours, so a stale setup expires) and the version check. Tell the merchant that their shoppers may see the old loader for up to the platform cache lifetime.

## 3. Diagnosis

Identify which SDK version and which setup version are affected before rolling back. The events carry both.

1. Event volume by SDK version over the last six hours. A spike in an unexpected version, or a drop in a known one, points to the release:

   ```sql
   SELECT sdk_version, setup_version, count() AS events, uniqExact(visitor_id) AS visitors
   FROM events
   WHERE event_time > now() - INTERVAL 6 HOUR
   GROUP BY sdk_version, setup_version
   ORDER BY events DESC
   LIMIT 30;
   ```

2. Render, viewability, click and error health per SDK version. A broken placement shows as renders without viewable events, or as `error` events from the new SDK:

   ```sql
   SELECT sdk_version,
          countIf(event_type = 'render') AS renders,
          countIf(event_type = 'viewable') AS viewable,
          countIf(event_type = 'click') AS clicks,
          countIf(event_type = 'error') AS errors
   FROM events
   WHERE event_time > now() - INTERVAL 2 HOUR
   GROUP BY sdk_version
   ORDER BY sdk_version;
   ```

   The `event_type` values are the `EventType` variants in `crates/core/src/event.rs` (`Render`, `Viewable`, `Click`, `Error`, and so on). Confirm the serialized spelling in that file before you rely on the filter; if the serde rename differs, use the serialized value.

3. Fallback behaviour. The live decision path has a 150 ms `AbortController` fallback (brief 07a). A release that breaks the fallback shows as placements that stop after the decision timeout. Check the `decision_source` mix:

   ```sql
   SELECT decision_source, count() AS events
   FROM events
   WHERE event_time > now() - INTERVAL 1 HOUR
   GROUP BY decision_source;
   ```

4. Which shops are on the bad release. Use the publish state, so you know which shops still hold a live setup:

   ```sql
   SELECT shop_id, version, state, state_changed_at
   FROM publishes
   WHERE state IN ('live', 'partially_live', 'pushing')
   ORDER BY state_changed_at DESC
   LIMIT 100;
   ```

   Run it on the primary as the `postgres` OS user, which bypasses RLS for operator investigation only.

5. Reproduce on staging before you clear the kill. Use the Playwright matrix in `e2e/` against the release tag, and attach the failing trace to the incident.

## 4. Recovery & Verification

1. Confirm the loader rollback is served: `curl -sI https://<cdn-host>/sc.js` should show the previous version's `etag` and `cache-control: max-age=300`.
2. Confirm the version check reports the expected version for a rolled-back shop: `curl -s https://<cdn-host>/v/<shop_id>.json` must show the restored `version` and `kill` set as intended.
3. Re-enable a shop only after a publish succeeds and a test shop page renders the placement with CLS 0.00. Restore its kill switch to false:

   ```bash
   ssh ubuntu@10.100.0.30 "sudo -u postgres psql -d merchant -v tenant=<tenant_id> -v shop=<shop_id> -c \"UPDATE shops SET kill_switch = FALSE WHERE tenant_id = :'tenant'::bigint AND id = :'shop'::bigint;\""
   ```

   Then publish the shop again.
4. Watch the viewability and `sdk_version` queries from section 3 for at least one hour after the rollback. The old version should carry traffic again within a few minutes of the purge.
5. Confirm the bad release is not running: the next release must not reuse the bad version number. Rollback does not delete the bad artifact; keep it for analysis.

## 5. Post-Incident Follow-Up

- Record each kill-switch change (shop ids, time, actor) and each R2 object you changed. Revert the kill switch for exactly those shops after recovery.
- Add the failing scenario to the Playwright matrix in `e2e/` and to the SDK size and CLS budget checks, so the release is blocked next time.
- Open a PR that restores the release process gap you found. A global kill switch column (not per-shop only) is a known gap; if you needed it here, prioritise it.
- If a creative or sponsor placement caused the breakage, follow the sponsor policy review (`docs/AD-SERVING.md`) and the paid-transparency rules: the "Sponsored" label and `rel="sponsored"` must stay in place on every restored placement.
- Tell the affected merchants what happened, what shoppers saw, and when it was fixed, in the incident channel agreed for the platform.
