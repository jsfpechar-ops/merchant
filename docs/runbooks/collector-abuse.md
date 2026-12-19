# Runbook: Collector abuse (bot or fraud traffic)

Severity: warning, escalate to critical if it starts exhausting capacity (see `collector-overload.md`). The core rule still applies: **label invalid traffic, never drop it** (AGENTS.md §4). Events stay in ClickHouse with `ivt_flags` and `traffic_class` so owners and sponsors can audit the filtering. Containment at the edge stops the load, but it also removes those rows from the audit trail, so keep the decision and its reason in the incident record.

## 1. Alert / Symptom

- A sudden jump in events that are not `valid`, or a per-shop IVT rate spike (`docs/TRAFFIC-QUALITY.md`: "A sudden jump after a rule change triggers an alert").
- Rising `sc_collector_rejected_events_total` (malformed or rejected payloads) with no matching change in shop traffic.
- Collector CPU or request volume up, with 2xx responses dominated by one ASN, country, or user agent.
- Note: there is no dedicated Grafana alert for this on main yet. Detect it with the queries in section 3 and record the detection in the incident.

## 2. Immediate Containment

1. Confirm the abuse pattern first (section 3, query 1). Do not block on a guess. Legitimate spikes happen after promotions.

2. Block at the edge, which removes load before it reaches the collector. Create a Cloudflare WAF custom rule through the dashboard for speed, or add it to `cloudflare_ruleset.edge_waf` in `deploy/tofu/cloudflare.tf` for an audited change. Example expression for a user-agent substring:

   ```text
   (http.request.uri.path eq "/v1/e" and lower(http.user_agent) contains "<substring>")
   ```

   Example for a hostile autonomous system (replace `12345` with the ASN; only do this if it is clearly abusive):

   ```text
   (http.request.uri.path eq "/v1/e" and ip.geoip.asnum eq 12345)
   ```

   Use action `block` with a time limit, and record the expression and the time in the incident.

3. Tighten the collector rate limit only if the abuse is high-volume from many IPs. Follow step 3 of `collector-overload.md`.

4. Do **not** delete events, spool files, or JetStream messages to "clean up" abuse. Labelling runs in the pipeline. Deleting rows breaks the audit trail and the billing evidence (AGENTS.md §4: billing uses only verified clean traffic, which is defined by the labels).

5. Do not add a shop-level kill switch for traffic abuse. The kill switch stops ad delivery for the shop, which harms a legitimate merchant. Use it only for the shop's own safety decisions (see `bad-sdk-release.md`).

## 3. Diagnosis

Run these against ClickHouse as the operator user. Replace the time window to fit the incident.

1. Traffic class mix over the last six hours, per hour. A healthy shop is dominated by `valid`:

   ```sql
   SELECT
       toStartOfHour(event_time) AS hour,
       traffic_class,
       count() AS events
   FROM events
   WHERE event_time > now() - INTERVAL 6 HOUR
   GROUP BY hour, traffic_class
   ORDER BY hour, traffic_class;
   ```

2. Which IVT rules fire, per shop. `ivt_flags` is a bitmask, so group on the raw value and map the bits against the rule definitions in `crates/collector/src/ivt.rs`:

   ```sql
   SELECT
       shop_id,
       ivt_flags,
       traffic_class,
       count() AS events
   FROM events
   WHERE event_time > now() - INTERVAL 1 HOUR
   GROUP BY shop_id, ivt_flags, traffic_class
   ORDER BY events DESC
   LIMIT 50;
   ```

3. Concentration by user agent, sdk, and setup version. Abuse often replays one `sdk_version` or a `setup_version` that never existed:

   ```sql
   SELECT
       sdk_version,
       setup_version,
       count() AS events,
       uniqExact(visitor_id) AS visitors
   FROM events
   WHERE event_time > now() - INTERVAL 1 HOUR
   GROUP BY sdk_version, setup_version
   ORDER BY events DESC
   LIMIT 20;
   ```

4. Post-hoc SIVT findings from the worker, per shop and reason (`sivt_labels` in ClickHouse; `sivt_reason` is one of `fast_click`, `repeat_impression`, `honeypot`, `ctr_outlier`, `cluster`, `stale_verified`):

   ```sql
   SELECT shop_id, sivt_reason, count() AS labelled
   FROM sivt_labels
   WHERE labelled_at > now() - INTERVAL 1 DAY
   GROUP BY shop_id, sivt_reason
   ORDER BY labelled DESC
   LIMIT 50;
   ```

5. Postgres side, the latest SIVT runs per shop and billing day (run on the primary as the `postgres` OS user; this bypasses RLS, so use it for operator investigation only and record the query in the incident):

   ```bash
   ssh ubuntu@10.100.0.30 "sudo -u postgres psql -d merchant -c \"SELECT shop_id, billing_day, events_scored, events_flagged, completed_at FROM sivt_runs ORDER BY completed_at DESC LIMIT 10;\""
   ```

6. Collector-side rejects, to see whether the abuse is malformed traffic rather than valid-looking bots:

   ```bash
   ssh ubuntu@10.100.0.10 'sudo journalctl -u sc-collector --since "1 hour ago" --no-pager | grep -ciE "reject|invalid"'
   ```

   Check `sc_collector_rejected_events_total` in Grafana for the same window.

## 4. Recovery & Verification

- Confirm the abusive rows are labelled, not lost: query 1 should show the abusive hours in `givt` or `sivt`, and the total event count for the window should match the pre-incident rate plus the labelled abuse.
- Check the false-positive side. If a legitimate shop's valid traffic dropped, add its IP hash, ASN, or UA substring to the allowlist: `ivt_allowlists` (entry kinds `ip_hash`, `asn`, `ua_substring`, with an `entry_hash` of hex SHA-256 for `ip_hash`). Never store raw IP addresses (AGENTS.md §4).
- Remove any temporary edge rule once the traffic is normal, or convert it into a permanent rule through a PR.
- Watch for the same ASN, UA, or setup version returning for at least 24 hours.

## 5. Post-Incident Follow-Up

- Record which rules matched, what was blocked at the edge (with the rule expression), and the period it was active. Edge-blocked requests never reach the collector and are not in ClickHouse, so this record is the only evidence of them.
- If the abuse was missed by the labelling rules, add a rule and a test in `crates/collector` and update `docs/TRAFFIC-QUALITY.md`.
- Check whether any sponsor or owner report needs a note. Billing uses only verified clean traffic; if SIVT rows were reclassified after a report closed, the correction goes in the append-only `billing_ledger` as a new credit entry, never as an edit to a closed `usage_snapshots` row (AGENTS.md §4).
- Note the cost of the incident in the GIVT/SIVT rate for the affected shop so the trend is visible in the next weekly report.
