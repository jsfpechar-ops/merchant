# sc-decision

Live decision service: `POST /v1/decide` (`docs/RUNTIME-PROTOCOL.md` §2 B7), `GET /healthz`, `GET /readyz`. The binary is `sc-decision`.

The storefront never depends on this service. The SDK renders the pre-computed static setup whenever a call fails, returns non-`200`, or runs past `LIVE_DECISION_TIMEOUT_MS` (150 ms).

## Request and response

`POST /v1/decide` takes `application/json` (max 16 KiB, unknown fields rejected):

```json
{
  "tenant_id": 10,
  "shop_id": 20,
  "placement_id": 1,
  "page_type": "category",
  "category": "running-shoes",
  "search_term": null,
  "device_class": "desktop",
  "consent_state": "granted",
  "personal_data_allowed": true,
  "visitor_id": "0193c8a4-b211-7000-8000-000000000001"
}
```

`200 OK` answers with the chosen candidate:

```json
{
  "creative_id": 400,
  "line_item_id": 300,
  "campaign_id": 200,
  "propensity": 1.0,
  "decision_source": "decision",
  "expires_in_secs": 1800
}
```

`decision_source` is `decision` for a paid candidate and `fallback` for the house candidate. Other answers: `400 invalid_request`, `404 no_candidate` (unknown placement, or nothing eligible and no house candidate), `503 decision_unavailable` (Valkey timed out or failed). CORS mirrors `sc-collector`: `https:` and loopback origins are reflected, and `POST, OPTIONS` with `content-type` is allowed.

Cloudflare's `CF-IPCountry` header supplies coarse country targeting. Only a normalized two-letter code is used; missing, malformed, `XX`, and `T1` values count as no country. The service never reads, stores, or logs the client IP address.

## Consent

`visitor_id` is used only when `personal_data_allowed` is `true` **and** `consent_state` is `granted`. Otherwise it is ignored completely, including its format. Such a request still gets pacing, budget and holdout decisions, but:

- no Valkey key is written or read for a visitor;
- holdout is bucketed on a random value drawn for that request only, so the assignment is not remembered;
- a line item with `strict_cap: true` and visitor caps is excluded, because its caps cannot be honoured.

## Selection

Candidates of a placement are listed in priority order in the catalog. For each paid candidate, in order:

1. Skip it unless its `page_types`, `categories`, and `countries` match the request (empty lists match everything). Country matching uses the sanitized `CF-IPCountry` value; an explicitly targeted house fallback follows the same country rule.
2. Skip it when the visitor's holdout bucket is below `holdout_bp`.
3. Skip it when `strict_cap` is set, its caps need a visitor, and there is none.
4. Skip it when `budget_minor > 0` and the spent counter has reached it.
5. Atomically consume its counters: pacing per minute, brand cap per day, and visitor caps (`per_minute`, `per_session_30m`, `per_hour`, `per_day`, `lifetime`). If any counter is at its limit, none is incremented and the candidate is skipped.

If no paid candidate serves, the placement's `is_house_fallback` candidate answers with `decision_source: "fallback"`. The house candidate cannot carry budget or caps.

Brand caps (`brand_cap_per_day`) share a per-visitor daily counter across all campaigns of the same sponsor (`sc:brand:{tenant}:{shop}:{sponsor}:day:{hash}`) when consent permits personal data; unconsented requests never read or write visitor keys and honor `strict_cap`. Session caps use the visitor id as a proxy, because the request carries no session id.

## Valkey

- Counters live behind the `CounterStore` trait. `ValkeyStore` implements it on `redis::aio::ConnectionManager`.
- Each command runs under `VALKEY_TIMEOUT_MS` (default 40 ms, clamped to 5–100). The whole decision also runs under the same budget. A timeout or failure answers `503` at once.
- Check-and-increment runs as one Lua script (`CONSUME_SCRIPT`), so concurrent requests cannot overshoot a cap.
- Visitor keys hold a truncated SHA-256 of the visitor id, not the id itself: `sc:cap:{tenant}:{shop}:{line_item}:{window}:{hash}`.
- Money counters are integers in minor units: `sc:spent:{tenant}:{campaign}`. The decision path only reads them. Budget writers call `CounterStore::add_minor`.
- Windows are rolling from the first hit (`EXPIRE` on the first increment), not calendar-aligned.
- Start-up waits up to 5 s for the first connection and then exits, so a down Valkey shows as a failed deployment. Readiness (`GET /readyz`) pings Valkey within the same budget.

## Holdout

`holdout::bucket_bp` hashes `(tenant_id, shop_id, experiment_id, subject)` with SHA-256 and takes the first eight bytes modulo 10,000. A visitor below `holdout_bp` is held out of that candidate. The same consented visitor lands in the same bucket every time.

## Configuration

| Variable | Default | Meaning |
|---|---|---|
| `DECISION_ADDR` | `127.0.0.1:8082` | Listen address |
| `VALKEY_URL` | `redis://127.0.0.1:6379` | Counter store (never logged) |
| `VALKEY_TIMEOUT_MS` | `40` | Per-request Valkey budget, clamped to 5–100 |
| `DECISION_CATALOG_PATH` | unset | JSON placements. Unset means an empty catalog and every request answers `404` |

The catalog file holds `{"placements":[{"tenant_id","shop_id","placement_id","candidates":[...]}]}`. Unknown fields are rejected, and so are zero ids, a `holdout_bp` above 10000, a negative budget, a `brand_cap_per_day` without a sponsor, a house fallback with budget or caps, and two house fallbacks in one placement. `countries` defaults to empty; every supplied entry must be two ASCII letters and is normalized to uppercase.

## Telemetry

`sc_telemetry::init("sc-decision")` provides tracing, OTLP export, and `PipelineMetrics` (`record_http_request` on `/v1/decide`). The `decision.decide` span carries `placement_id`, `device_class` and `outcome`. It never carries IP addresses, visitor ids, the request body or the Valkey URL.

## How to run

```sh
make up
VALKEY_URL=redis://127.0.0.1:6379 DECISION_ADDR=127.0.0.1:8082 \
  cargo run -p sc-decision
```

## How to test

Unit and HTTP tests need no server:

```sh
cargo test -p sc-decision
```

Live Valkey tests (atomic consume, TTLs, concurrency, timeout mapping) are ignored by default:

```sh
VALKEY_URL=redis://127.0.0.1:6379 cargo test -p sc-decision --test valkey_live -- --ignored
```

Latency against a running service: see `bench/decision-load`.
