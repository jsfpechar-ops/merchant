# ADR-0005: One Merchant Binary and the First Shoptet Ad

**Status** · Proposed

Merchant currently builds separate executables for the dashboard API, event
collector, event sink, and publishing workers. A merchant also visits separate
screens to create a placement, campaign, line item, and creative before
publishing. The first launch should make both paths repeatable.

## Package the application

Build one release executable, `merchant`. The normal startup command,
`merchant serve`, runs the four v1 roles in one Tokio process with one
telemetry initialization. The same executable can run a single role through
`merchant serve --role api|collector|event-sink|workers` for independent
restarts and scaling. Keep the existing binaries as thin wrappers during the
staging rollout so operators can roll back.

Postgres, ClickHouse, and NATS JetStream remain external services. Use a
separate `merchant migrate pg` or `merchant migrate ch` invocation with
the existing migration credentials. The serving process uses the runtime
roles and their existing privileges.

Reuse each role's current configuration, probes, and network addresses. Keep
the dashboard and collector on their own listeners so their ingress policies
and collector socket metadata still work. Keep role labels on logs and
metrics used for monitoring. Keep the event-sink probe private and preserve
the collector's ready-but-spooling response while NATS is unavailable.

Validate configuration and construct fallible resources before starting
sibling tasks where possible. If a required task exits unexpectedly, signal
the remaining roles to shut down, await them, and exit with an error so the
service manager restarts the process. Ctrl+C and SIGTERM use the same path.
Stop intake and let the existing consumer settle its in-flight batch before
exit. Keep the spool and archive in persistent directories across upgrades.
Combined mode shares a failure domain across all four roles.

The storefront keeps reading its published setup and assets from the
platform or CDN. Follow the [runtime protocol](../RUNTIME-PROTOCOL.md)
for delivery, collection, and fallback behavior.

## Guide the first ad to the storefront

Lead with **Create your first banner** after a merchant connects a Shoptet
shop. Reuse the [placement wizard](../../crates/api/templates/wizard.html),
[Banner Builder](../../crates/api/templates/banner_builder.html), and
[publish workflow](../../crates/api/src/routes/publishes.rs).

1. Confirm the connected shop and suggest an eligible homepage placement
   from its template preset. Give the merchant the option to change it.
2. Upload one image, add a destination and alt text, then preview the
   generated desktop, tablet, and mobile crops. Put manual crops and
   individual device uploads behind the existing advanced controls.
3. Save a draft and keep its place when the merchant returns. Reuse the
   placement, campaign, and line-item records behind the workflow. Retrying
   a failed upload or publish should resume that draft without duplicate
   campaigns or placements.
4. Publish explicitly. Show the real publish state and link to the
   storefront preview. Show the ad as live only once the publisher's
   existing verification succeeds. Give a failed publish a retry action
   and a live publish a rollback action.

Use the existing media validation, tenant and shop checks, and action
policy. Exercise checkout exclusion and consent defaults in the storefront
test. A paid banner uses the existing sponsorship disclosure rules.

## Implementation and verification order

1. Extract callable startup and shutdown entry points from
   [API](../../crates/api/src/main.rs),
   [collector](../../crates/collector/src/main.rs),
   [event sink](../../crates/event-sink/src/main.rs), and
   [workers](../../crates/workers/src/main.rs). Exercise the old entry
   points and the matching role on the new binary against the same services.
2. Add combined mode and the explicit migration commands. Test a startup
   failure, SIGTERM during event ingestion, NATS outage and spool recovery,
   and restart with the same archive and spool. Confirm the dashboard,
   collector, and sink probes retain their existing response contracts.
3. Run the separate-process and combined configurations on the same host
   against identical workloads. Use `make load-test` plus dashboard traffic
   and an in-flight publish. Record total application peak RSS, CPU, setup
   readiness time, collector response p95, dashboard query p95, and
   event-to-dashboard p95. Compare seen, persisted, and deduplicated event
   counts. Check the existing [SLOs](../ARCHITECTURE.md).
   Use the measurements to decide where further optimization is needed.
4. Review the [preflight draft](https://github.com/jsfpechar-ops/merchant/pull/11).
   Extend its smoke test for the combined deployment, then ship the one
   executable through the existing release and staging path. Verify that
   the previous deployment can be restored using the same data and schema.
5. Ship the guided first banner and exercise it on a fresh Shoptet shop
   with the real storefront SDK. Verify responsive preview, visible
   placement, destination, retry without duplication, rollback, event
   visibility, and continued rendering from the CDN while Merchant is
   stopped. Record time to first live ad from a freshly connected shop.
   Reuse applicable onboarding work from
   [the self-serve draft](https://github.com/jsfpechar-ops/merchant/pull/17).
