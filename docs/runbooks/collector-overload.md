# Runbook: Collector overload (availability fast burn)

Severity: critical. Storefront placements keep rendering while this is active, because the SDK and CDN never depend on `/v1/e` being up (AGENTS.md §4). The cost is lost measurement and a burning error budget, not a broken shop.

## 1. Alert / Symptom

- Grafana alert `sc-collector-availability-fast-burn` (`deploy/grafana/alerts/pipeline.yaml`, `slo: collector_availability`) fires when both windows exceed 0.72 % 5xx on `/v1/e` (14.4x burn of the 99.95 % / 30-day budget):
  - 5 min: `sum(rate(sc_http_requests_total{route="/v1/e",status_class="5xx"}[5m])) / clamp_min(sum(rate(sc_http_requests_total{route="/v1/e"}[5m])), 1e-9) > 0.0072`
  - 1 h: same expression over `[1h]`.
- Secondary signs: `sc_collector_nats_publish_errors_total` rising, `sc_collector_spool_size` rising, `sc_http_request_duration_seconds` p95 climbing.

Hosts are addressed by their WireGuard address (`ansible_host` in `deploy/ansible/inventory.example.ini`). Set `APP=<wg address of the affected app node>` in your shell before running the commands below; the example value `10.100.0.10` is the stage 1 app node.

## 2. Immediate Containment

Run these in order and stop as soon as the 5xx ratio is back under 0.72 %.

1. Confirm which node is unhealthy and capture recent logs before restarting anything:

   ```bash
   APP=10.100.0.10
   ssh ubuntu@$APP 'sudo journalctl -u sc-collector --since "30 min ago" --no-pager | tail -n 300' > /tmp/sc-collector-$(date -u +%Y%m%dT%H%MZ).log
   ssh ubuntu@$APP 'curl -fsS -o /dev/null -w "healthz %{http_code}\n" http://127.0.0.1:8081/healthz; curl -s -o /dev/null -w "readyz %{http_code}\n" http://127.0.0.1:8081/readyz'
   ```

2. Restart the collector unit on the affected node only (the unit is `sc-collector`, a `docker run` wrapper with `--read-only` and the `/var/lib/sc/spool` bind mount):

   ```bash
   ssh ubuntu@$APP 'sudo systemctl restart sc-collector && sleep 5 && systemctl is-active sc-collector'
   ```

3. Shed load at the edge if the traffic is genuinely higher than the fleet can take. The rate limit is `cloudflare_ruleset.collector_rate_limit` in `deploy/tofu/cloudflare.tf` (300 requests per 10 s per colo and IP, 60 s mitigation). Lower `requests_per_period` in a PR, then apply it from the ops host:

   ```bash
   cd deploy/tofu
   tofu plan -var-file=environments/prod.tfvars -out=rl.tfplan
   tofu apply rl.tfplan
   ```

   Emergency alternative while the PR is in review: edit the rule in the Cloudflare dashboard (Security > WAF > Rate limiting rules), then reconcile the code afterwards so the next apply does not revert it.

4. Roll back the last release if the error started right after a deploy. Find the previous digest in the GitHub Actions run for the prior tag (or `docker buildx imagetools inspect ghcr.io/jsfpechar-ops/merchant/collector:<previous-tag>`), write it to a file, and redeploy only the app tier:

   ```bash
   cat > /tmp/digests-rollback.json <<'JSON'
   {"sc_image_digests": {"collector": "sha256:<previous-digest>", "event-sink": "sha256:<previous-digest>", "api": "sha256:<previous-digest>", "workers": "sha256:<previous-digest>", "decision": "sha256:<previous-digest>"}}
   JSON
   cd deploy/ansible
   ansible-playbook -i inventory.ini playbook.yml --tags app -e @/tmp/secrets.yml -e @/tmp/digests-rollback.json
   ```

   Decrypt `/tmp/secrets.yml` with `sops --decrypt deploy/secrets/prod.enc.yaml > /tmp/secrets.yml` and delete it afterwards (`shred -u`).

## 3. Diagnosis

Work from the outside in. The question is whether requests fail before the collector (edge or tunnel), inside it (handler, spool, NATS), or after it (not an intake problem).

- **Edge vs. origin:** in Grafana, compare `sc_http_requests_total` by `status_class` with Cloudflare Analytics for the same zone. Requests that never reach the origin are edge or tunnel problems. Check the tunnel:

  ```bash
  ssh ubuntu@$APP 'sudo systemctl status cloudflared --no-pager | tail -n 20; sudo journalctl -u cloudflared --since "30 min ago" --no-pager | tail -n 50'
  ```

- **NATS publish failures:** `sc_collector_nats_publish_errors_total` rising means the collector cannot reach JetStream. Check the private NATS endpoint from the app node:

  ```bash
  ssh ubuntu@$APP 'curl -s "http://<nats-private-ip>:8222/healthz"; echo'
  ```

  Then follow `docs/runbooks/nats-lag.md` for the NATS side.

- **Spool growth:** `sc_collector_spool_size` rising while NATS is healthy means the spool is not draining. Inspect the spool directory on the node (`/var/lib/sc/spool` is the bind mount):

  ```bash
  ssh ubuntu@$APP 'sudo ls -la /var/lib/sc/spool | head -n 40; sudo du -sh /var/lib/sc/spool'
  ```

- **Latency, not errors:** `histogram_quantile(0.95, sum by (le) (rate(sc_http_request_duration_seconds_bucket{route="/v1/e"}[5m])))`. A p95 that climbs with no 5xx usually means CPU or the connection pool is saturated. Check `ssh ubuntu@$APP 'uptime; free -m'`.

- **Recent deploy or config drift:** `sudo journalctl -u sc-collector --since "2 hours ago" | grep -iE "panic|error|fatal" | head`. Compare `sc_image_digests` in `deploy/ansible/group_vars/all/main.yml` with the digest actually running: `ssh ubuntu@$APP 'sudo docker inspect --format "{{.Image}}" sc-collector'`.

- **OpenTelemetry noise is not the cause:** the collector logs a reactor panic in the OTLP batch-log thread when no OTLP collector listens on `127.0.0.1:4318`. Production nodes run Alloy there, so this should not occur on a healthy node. If it does, treat it as an Alloy outage (`sudo systemctl status alloy`) and not as the incident itself.

## 4. Recovery & Verification

- The alert clears only after both windows drop below 0.72 %. Confirm in Grafana, not only in the logs.
- Confirm `curl -fsS https://collect.<your-domain>/readyz` returns 200 through the tunnel (the public host name comes from `public_hostnames` in the tfvars).
- Confirm spool drain: `sc_collector_spool_size` returns to its baseline. If it does not drain within 15 minutes after NATS is healthy, escalate and do not delete spool files.
- Confirm the pipeline catches up: `max(sc_sink_consumer_lag)` falls, and `events` rows arrive. Spot-check ClickHouse:

  ```sql
  SELECT toStartOfMinute(event_time) AS minute, count() AS events
  FROM events
  WHERE event_time > now() - INTERVAL 30 MINUTE
  GROUP BY minute
  ORDER BY minute;
  ```

- Remove any temporary edge rate-limit change once the rate is back to normal, through a PR that restores the agreed value.

## 5. Post-Incident Follow-Up

- Write the timeline (alert, containment step, recovery) in the incident record. Include the Cloudflare rule values before and after.
- Note how many events were spooled or lost. Spooled events are recovered by the normal drain; events lost at the edge (rate limited, 5xx before the origin) are not recoverable and must be counted as measurement gaps in the shop's report.
- If the root cause is a bug, add a regression test in `crates/collector` before closing.
- If the root cause is capacity, change the stage profile in `deploy/tofu/main.tf` (for example `app.count`) in a PR, not on the host.
- Review whether the 300 / 10 s rate limit still matches measured per-IP traffic. Update this runbook if the threshold changed.
