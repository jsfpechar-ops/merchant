# Brief 02a — SDK v1 Part 1: Constants, State Machines, Decisioning & `/v1/e` Transport

*Paste everything below the line into your implementing AI on a fresh branch off `main`.*

---

You are implementing **PR 1 of 3** for the `merchant` storefront SDK (`sdk/`).
This PR is **pure JavaScript logic with ZERO DOM rendering** (renderers come in `02c`, browser APIs like `IntersectionObserver`/CMPs come in `02b`). Keep your changes strictly inside `sdk/` and one Rust contract test file under `crates/core/tests/`.

## Read first

1. `AGENTS.md` (especially §4 Storefront SDK & Privacy rules).
2. `crates/core/src/event.rs` (exact JSON fields & enum strings enforced by `sc-collector`).
3. `crates/core/src/limits.rs` (exact byte/count/timeout limits).
4. `docs/RUNTIME-PROTOCOL.md` §3.2, §3.3, §4.1–4.5, §6.

## CRITICAL TRAPS — DO NOT DO THESE

- **NO TypeScript, NO React/Preact/Vue, NO bundler, NO minifier, NO runtime npm packages.** Use plain, readable ES2020 ES modules (`.js` with `"type": "module"` in `sdk/package.json`) and Node's built-in `node --test` runner.
- **NO unknown JSON fields** in batches sent to `/v1/e`. `sc-collector` uses `#[serde(deny_unknown_fields)]` and rejects any extra key with HTTP `400`.
- **NEVER emit `visitor_id` or `session_id`** unless `consent_state === "granted"` AND `personal_data_allowed === true`. Otherwise omit them or set `null`.
- **NEVER use `localStorage`, `sessionStorage`, or `document.cookie`** in this PR. The outbox and `memoryToken` live strictly in JS memory.
- **NEVER throw on illegal state transitions** in any state machine reducer. Ignore illegal transitions and return an `{ type: "emit_error", reason: "illegal_transition", from, event }` effect.

---

## Exact Deliverables (implement in this exact order)

### Step 1: `sdk/package.json` and `sdk/src/constants.js`

Create `sdk/package.json`:
```json
{
  "name": "merchant-sdk",
  "version": "0.1.0",
  "private": true,
  "type": "module",
  "scripts": {
    "test": "node --test test/*.test.js"
  }
}
```

Create `sdk/src/constants.js` exporting **exact** values from `docs/RUNTIME-PROTOCOL.md` §6 and `crates/core/src/limits.rs`:
- `SDK_VERSION = "0.1.0"`
- `EVENT_SCHEMA_V1 = 1`
- `ANCHOR_WAIT_MS = 3000`
- `IMAGE_LOAD_TIMEOUT_MS = 4000`
- `LIVE_DECISION_TIMEOUT_MS = 150`
- `EVENT_FLUSH_COUNT = 20`
- `EVENT_FLUSH_INTERVAL_MS = 10000`
- `MAX_BATCH_BYTES = 16384`
- `MAX_BATCH_EVENTS = 100`
- `MAX_PAGE_PATH_LEN = 512`
- `MAX_CLIENT_RETRIES = 1`
- `VERSION_RECHECK_MS = 15 * 60 * 1000`
- `DECISION_EXPIRY_MS = 30 * 60 * 1000`
- `MRC_STANDARD_RATIO = 0.5`
- `MRC_LARGE_AD_RATIO = 0.3`
- `MRC_LARGE_AD_AREA_PX = 242500`
- `MRC_DISPLAY_DURATION_MS = 1000`

### Step 2: All 5 pure state-machine reducers (`sdk/src/machines/`)

Every reducer has the exact signature:
```js
export function transition(state, event) // -> { state, effects: Array<object> }
```
Never mutate input `state`; return a new object `{ state, effects }`.

1. **`sdk/src/machines/sdk-lifecycle.js`** (initial state: `"Booting"`):
   - `Booting` + `SCRIPT_LOADED` → `SetupResolving`
   - `SetupResolving` + `SETUP_VALID` → `Ready`
   - `SetupResolving` + `SETUP_FAILED` → `Dormant` (effect: `emit_error` with `reason: "no_setup"`)
   - `SetupResolving` + `KILL` → `Killed` (effect: `remove_all_ads`, `emit_killed`)
   - `Ready` + `VERSION_SAME` → `Ready`
   - `Ready` + `VERSION_NEWER` → `Updating`
   - `Updating` + `SETUP_APPLIED` → `Ready` (effect: `redecide_affected`)
   - `Ready` + `KILL` → `Killed` (effect: `remove_all_ads`, `emit_killed`)
   - `Updating` + `KILL` → `Killed` (effect: `remove_all_ads`, `emit_killed`)
   - `Ready` + `PAGE_HIDE` → `Suspended`
   - `Suspended` + `PAGE_SHOW_PERSISTED` → `Ready` (effect: `check_version`, `start_new_impressions`)
   - `Ready` + `SPA_NAVIGATE` → `Navigating`
   - `Navigating` + `PLACEMENTS_RESET` → `Ready`
   - Terminal states: `Killed`, `Dormant` (all events rejected with `illegal_transition` effect).

2. **`sdk/src/machines/placement.js`** (initial state: `{ status: "Discovered", retries: 0 }`):
   - `Discovered` + `ANCHOR_MISSING` → `WaitingForAnchor`
   - `Discovered` + `ANCHOR_FOUND` → `Deciding`
   - `WaitingForAnchor` + `ANCHOR_FOUND` → `Deciding`
   - `WaitingForAnchor` + `ANCHOR_TIMEOUT` → `Collapsed` (effect: `emit_error` `reason: "anchor_missing"`)
   - `Deciding` + `CANDIDATE_CHOSEN` → `Rendering` (`retries: 0`)
   - `Deciding` + `NO_CANDIDATE` → `Collapsed`
   - `Rendering` + `CREATIVE_LOADED` → `Rendered`
   - `Rendering` + `IMAGE_FAILED`: if `retries < 2`, stay `Rendering` with `retries + 1` (effect: `try_next_creative`); else → `Collapsed` (effect: `emit_error` `reason: "render_failed"`)
   - `Rendered` + `REVOKED` → `Revoked`
   - `Revoked` + `REDECIDE` → `Deciding`
   - `Collapsed` + `NEW_CANDIDATE_AVAILABLE` → `Deciding`
   - `Rendered` / `Collapsed` / `WaitingForAnchor` / `Rendering` + `DESTROY` → `Destroyed` (terminal).

3. **`sdk/src/machines/impression.js`** (initial state: `{ status: "Rendered", emittedRender: false, emittedViewable: false, emittedClick: false }`):
   - On creation helper `createImpression(impressionId)`: returns state `{ status: "Rendered", impressionId, emittedRender: true, emittedViewable: false, emittedClick: false }` and effect `[{ type: "emit_event", eventType: "render", impressionId }]`.
   - `Rendered` + `ENTER_VIEW` → `InView` (effect: `start_viewability_timer`)
   - `InView` + `LEAVE_VIEW` / `TAB_HIDDEN` → `Rendered` (effect: `cancel_viewability_timer`)
   - `InView` + `VIEWABILITY_MET` → `Viewable` (sets `emittedViewable: true`; emits `viewable` ONLY if `!emittedViewable`)
   - `Rendered` / `InView` / `Viewable` + `CLICK` → `Clicked` (emits `click` ONLY if `!emittedClick`, sets `emittedClick: true`, effect: `append_landing_fragment`)
   - `Clicked` + `CLICK` → `Clicked` (no new billable click emitted; effect: `repeat_click_ignored`)
   - Any non-`Ended` state + `END` → `Ended` (effect: `cancel_viewability_timer`; terminal).

4. **`sdk/src/machines/outbox.js`** (initial state: `{ status: "Buffering", queue: [], inFlight: [], seq: 0, droppedN: 0 }`):
   - `Buffering` + `ENQUEUE` (payload: `event`): appends event; if `queue.length >= EVENT_FLUSH_COUNT`, transitions to `Flushing` (moves up to `MAX_BATCH_EVENTS` into `inFlight`, increments `seq`, emits `send_batch` effect).
   - `Buffering` + `FLUSH_TRIGGER`: if `queue.length > 0`, transitions to `Flushing` (increments `seq`, emits `send_batch`).
   - `Flushing` + `SEND_OK` → `Buffering` (clears `inFlight`, resets `droppedN = 0`).
   - `Flushing` + `SEND_4XX` → `Buffering` (never retry! `droppedN += inFlight.length`, clears `inFlight`).
   - `Flushing` + `SEND_5XX_OR_NETWORK` → `RetryOnce` (effect: `retry_batch` once).
   - `RetryOnce` + `SEND_OK` → `Buffering` (clears `inFlight`, resets `droppedN = 0`).
   - `RetryOnce` + `SEND_FAILED` → `Buffering` (`droppedN += inFlight.length`, clears `inFlight`).

5. **`sdk/src/machines/consent.js`** (initial state: `{ status: "Unknown", personalDataAllowed: false }`):
   - `Unknown` + `DENY` → `Denied` (`personalDataAllowed: false`)
   - `Unknown` + `GRANT` → `Granted` (`personalDataAllowed: true`)
   - `Denied` + `GRANT` → `Granted` (`personalDataAllowed: true`, effect: `start_first_party_ids`)
   - `Granted` + `DENY` → `Denied` (`personalDataAllowed: false`, effect: `delete_first_party_storage`)
   - `Granted` + `UPDATE` → `Granted` (re-evaluates `personalDataAllowed`; if now false, transitions to `Denied` + `delete_first_party_storage`).
   - Helper `canSendEvents(shopMode, consentStatus)`:
     - `shopMode === "strict"` → only `consentStatus === "Granted"`
     - `shopMode === "aggregate"` → always `true` (IDs only when `Granted`)
     - `shopMode === "full"` → always `true` (IDs only when `Granted`)

**Checkpoint 1:** Run `cd sdk && npm test` with tests for all 5 state machines passing before moving to Step 3!

### Step 3: Browser decisioning (`sdk/src/decision.js`)

Export `decidePlacement({ setup, placement, context, serverNowMs, rng, memoryShownIds, freqCounts })`:

Exact `setup` JSON shape (from `docs/RUNTIME-PROTOCOL.md` §3.3):
```json
{
  "schema": 3,
  "shop_id": 2,
  "tenant_id": 1,
  "version": 1842,
  "published_at": "2026-12-14T10:00:00Z",
  "valid_until": "2026-12-15T10:00:00Z",
  "server_time": "2026-12-14T10:00:00Z",
  "kill": false,
  "consent": { "mode": "aggregate", "adapters": ["shoptet", "gpp", "tcf", "gcm"] },
  "collector": "https://e.example.eu/v1/e",
  "placements": [
    {
      "id": 10,
      "format": "hero_carousel",
      "page_types": ["home"],
      "devices": ["desktop", "mobile"],
      "fallback": 99,
      "candidates": [
        {
          "li": 30,
          "campaign_id": 20,
          "sponsor_id": 0,
          "tier": 1,
          "weight": 100,
          "start": "2026-12-14T00:00:00Z",
          "end": "2026-12-21T00:00:00Z",
          "pacing": 1.0,
          "requires_consent": false,
          "strict_cap": false,
          "freq_cap": null,
          "exhausted": false,
          "in_stock": true,
          "creatives": [
            { "id": 40, "p": 0.62, "hash": "ab12cd34", "img": { "d": "https://cdn.example/d.webp", "m": "https://cdn.example/m.webp" }, "href": "/kategorie/x/", "rel": "sponsored" }
          ]
        }
      ]
    }
  ]
}
```

Exact decision algorithm:
1. If `setup.kill === true` or `serverNowMs > Date.parse(setup.valid_until)` → return `null`.
2. If `!placement.page_types.includes(context.pageType)` or (if `placement.devices` present and `!placement.devices.includes(context.deviceClass)`) → return `null`.
3. Filter `placement.candidates` where:
   - `!c.exhausted` and `c.in_stock !== false`
   - `(!c.start || serverNowMs >= Date.parse(c.start))` and `(!c.end || serverNowMs <= Date.parse(c.end))`
   - `!c.requires_consent || context.personalDataAllowed === true`
   - Frequency cap check: if `c.freq_cap` is set:
     - If `context.personalDataAllowed`: exclude if `(freqCounts[c.li] || 0) >= c.freq_cap.max`.
     - If `!context.personalDataAllowed`: exclude ONLY if `c.strict_cap === true` (non-strict default shows without cap).
   - `!memoryShownIds.has(c.li)`
   - `Array.isArray(c.creatives) && c.creatives.length > 0`
4. Group eligible candidates by `tier` (`1`, `2`, `3`, `4`) in ascending order.
5. For the highest-priority tier with eligible candidates:
   - Keep candidates that pass pacing coin-flip (`c.pacing >= 1 || rng() < c.pacing`).
   - If any pass, choose one by normalized `weight` (computing `candidateProb = effectivePacing * (weight / sumWeights)`), then choose a creative by normalized `p` (`creativeProb = p / sumP`), returning `{ candidate, creative, propensity: clamp(candidateProb * creativeProb, 1e-6, 1.0), decisionSource: "static", expiresAtMs: serverNowMs + DECISION_EXPIRY_MS }`.
6. If no tier selected anything, try `placement.fallback` (matching `c.li === placement.fallback`, still respecting `!exhausted` & `in_stock !== false`). If none, return `null` (placement collapses to 0 px).

### Step 4: `/v1/e` wire serializer & batch splitter (`sdk/src/transport.js`)

MUST match `crates/core/src/event.rs` **field-for-field with ZERO extra fields**:

Exact batch JSON shape:
```json
{
  "schema_version": 1,
  "tenant_id": 1,
  "shop_id": 2,
  "seq": 1,
  "dropped_n": 0,
  "sdk_version": "0.1.0",
  "events": [
    {
      "event_id": "0193c1e0-0000-7000-8000-000000000001",
      "client_time": "2026-12-14T12:00:00.000Z",
      "event_type": "render",
      "placement_id": 10,
      "format": "hero_carousel",
      "campaign_id": 20,
      "line_item_id": 30,
      "creative_id": 40,
      "sponsor_id": 0,
      "product_id": "",
      "slot_index": 0,
      "impression_id": "0193c1e0-0000-7000-8000-000000000002",
      "page_type": "home",
      "page_path": "/",
      "viewport_w": 1440,
      "traffic_source": "direct",
      "consent_state": "aggregate",
      "gdpr_applies": "yes",
      "consent_string_status": "none",
      "cmp_id": 0,
      "personal_data_allowed": false,
      "visitor_id": null,
      "session_id": null,
      "decision_source": "static",
      "order_id": "",
      "revenue_minor": 0,
      "currency": "CZK",
      "verified": false,
      "setup_version": 1842,
      "creative_hash": "ab12cd34",
      "propensity": 0.62
    }
  ]
}
```

Required helpers in `sdk/src/transport.js`:
- `uuidV7(nowMs, randomBytesFn)` — generates valid RFC 9562 UUIDv7 strings (never nil).
- `sanitizePagePath(rawPath)` — strips `?query` and `#hash`, truncates to `MAX_PAGE_PATH_LEN`.
- `buildIncomingEvent(fields)` — enforces consent gate (`visitor_id`/`session_id` forced to `null` unless `consent_state === "granted" && personal_data_allowed === true`), emits ONLY the exact 31 keys above.
- `splitBatches({ tenantId, shopId, seqStart, droppedN, sdkVersion, events })` — returns array of JSON strings, each guaranteed `<= MAX_BATCH_BYTES` (UTF-8 byte length via `new TextEncoder().encode(s).length`) and `<= MAX_BATCH_EVENTS` events.
- `sendPayload(url, jsonBody, { sendBeacon, fetchFn })` — uses `sendBeacon(url, new Blob([jsonBody], { type: "text/plain" }))` first; if unavailable or returns `false`, falls back to `fetchFn(url, { method: "POST", headers: { "content-type": "text/plain" }, body: jsonBody, keepalive: true })`. Classifies result as `"ok"` (2xx), `"drop_4xx"` (4xx), or `"retry_5xx"` (5xx/network error).

### Step 5: Rust ↔ JS Contract Test (`crates/core/tests/sdk_contract.rs`)

- Write `sdk/scripts/emit-sample-batch.mjs` that builds two batches using `sdk/src/transport.js` (one `aggregate` without visitor IDs, one `granted` with `visitor_id` & `session_id`) and prints them to stdout (or writes a fixture checked into `sdk/test/fixtures/sample-batches.json`).
- Add `crates/core/tests/sdk_contract.rs` that reads `../../sdk/test/fixtures/sample-batches.json` and asserts `sc_core::event::IncomingEventBatch::parse_and_validate` returns `Ok(...)` for every fixture batch!

---

## Mandatory Test Matrix (write every case under `sdk/test/`)

1. `sdk-lifecycle.test.js`: valid boot → ready → updating → ready; kill from `SetupResolving`, `Ready`, `Updating`; bfcache `PAGE_HIDE` → `Suspended` → `PAGE_SHOW_PERSISTED` → `Ready` with `start_new_impressions` effect; terminal `Killed` & `Dormant` ignore all events with `illegal_transition`.
2. `placement.test.js`: anchor present vs late anchor vs 3 s timeout (`anchor_missing`); image failure retries 2× then collapses (`render_failed`); `Rendered` → `Revoked` → `Deciding`; `Destroyed` is terminal.
3. `impression.test.js`: `render` emitted once on creation; `InView` → `LEAVE_VIEW` cancels timer; `VIEWABILITY_MET` emits `viewable` once; second `CLICK` does NOT emit a second billable click; `END` is terminal.
4. `outbox.test.js`: auto-flush at 20 events; `SEND_4XX` drops without retry and increments `droppedN`; `SEND_5XX_OR_NETWORK` transitions to `RetryOnce` and drops on second failure.
5. `consent.test.js`: `Granted` → `DENY` emits `delete_first_party_storage`; `canSendEvents("strict", "Denied") === false`; `canSendEvents("aggregate", "Denied") === true`.
6. `decision.test.js`: expired `valid_until` returns `null`; `kill: true` returns `null`; tier 1 beats tier 2 beats tier 4; pacing `0.0` skips candidate and falls through to House fallback; strict cap skips unconsented visitor while non-strict cap still serves; `memoryShownIds` prevents page duplicate; propensity equals `pacing * weightShare * creativeShare`.
7. `transport.test.js`: `sanitizePagePath("/cat?utm_source=x#top") === "/cat"`; `visitor_id` stripped to `null` when `consent_state !== "granted"`; `splitBatches` splits 120 events and large payloads so every chunk is `<= 16384` bytes and `<= 100` events; `sendPayload` maps 204 → `"ok"`, 400 → `"drop_4xx"`, 503 → `"retry_5xx"`.
8. `crates/core/tests/sdk_contract.rs`: fixture JSON emitted by `sdk/src/transport.js` passes `IncomingEventBatch::parse_and_validate`.

## Verification commands (ALL must pass)

```sh
cd sdk && npm test
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Open one PR titled `SDK v1 (part 1/3): state machines, decisioning, and /v1/e transport`.

---

### Orchestrator Review Checklist

- [ ] Zero runtime dependencies in `sdk/package.json`; plain readable ES modules.
- [ ] Every key emitted by `buildIncomingEvent` exists in `crates/core/src/event.rs` and `crates/core/tests/sdk_contract.rs` passes.
- [ ] Zero `localStorage`/`sessionStorage`/`document.cookie` calls anywhere in `02a`.
- [ ] All 5 reducers handle illegal transitions without throwing.
- [ ] `splitBatches` checks UTF-8 byte length (`TextEncoder`), not `.length` character count.
