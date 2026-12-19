# Brief 02b — SDK v1 Part 2: Consent Waterfall, MRC Viewability, GA4 Bridge, Traffic Quality & Version Check

*Paste everything below the line into your implementing AI on a fresh branch off `main` after `02a` is merged.*

---

You are implementing **PR 2 of 3** for the `merchant` storefront SDK (`sdk/`).
This PR adds the browser measurement, privacy, GA4, traffic-quality, and version-check modules on top of `02a`'s state machines and transport. Shadow DOM format renderers and the build/CI pipeline come in `02c`.

## Read first

1. `AGENTS.md` (§4 Privacy/Consent, GA4 hygiene, Traffic Quality).
2. `docs/AD-SERVING.md` §2 (Equativ consent waterfall & reporting fields).
3. `docs/ARCHITECTURE.md` §5, §6, §9a (GA4 bridge — **never internal UTMs**).
4. `docs/TRAFFIC-QUALITY.md` Part 1 (version check, server-clock offset, bfcache, 15-min tab recheck) and Part 2 Layers 2–3 (automation signals, `#sc=<impression_id>` landing confirmation).
5. Existing `sdk/src/constants.js`, `sdk/src/machines/*`, `sdk/src/transport.js`.

## CRITICAL TRAPS — DO NOT DO THESE

- **NEVER overwrite or redefine `window.gtag` or `window.dataLayer`.** Only read/push to them if they already exist.
- **NEVER append `utm_*` query parameters to any URL.** Landing confirmation uses ONLY a URL fragment `#sc=<impression_id>` which is stripped immediately via `history.replaceState`.
- **NEVER read or write `localStorage` / cookies** when `mode !== "full"` or `personal_data_allowed !== true`. When consent transitions from granted → denied, immediately delete our first-party keys (`sc_vid`, `sc_sid`).
- **NO third-party npm runtime dependencies.** Inject browser globals (`win`, `doc`, `IntersectionObserverCtor`, `fetchFn`, `setTimeoutFn`, `clearTimeoutFn`) as optional parameters with `globalThis` defaults so every module is 100% unit-testable in plain Node without a headless browser!

---

## Exact Deliverables

### Step 1: Equativ consent waterfall (`sdk/src/consent.js`)

Export `readConsent(win, adapters)` returning the exact object matching `crates/core/src/event.rs`:
```js
{
  consent_state: "unknown" | "denied" | "aggregate" | "granted",
  gdpr_applies: "unknown" | "no" | "yes",
  consent_string_status: "none" | "valid" | "malformed",
  cmp_id: 0, // uint16
  personal_data_allowed: false
}
```

Exact precedence waterfall (`docs/AD-SERVING.md` §2):
1. **IAB GPP (`win.__gpp`):** query `ping` / `getSection("tcfeuv2")`. If malformed → `consent_string_status: "malformed"`, `personal_data_allowed: false`, `consent_state: "denied"`. If valid → require Purpose 1 AND Purpose 7 (and Purpose 4 if personalized) granted.
2. **Standalone IAB TCF v2.2 (`win.__tcfapi`):** read `tcData` (`gdprApplies`, `cmpId`, `purpose.consents[1]` & `[7]`). Malformed → `"malformed"` + denied.
3. **Google Consent Mode v2:** inspect `win.dataLayer` for latest `["consent", "update"|"default", obj]` checking `ad_storage === "granted" && analytics_storage === "granted"`.
4. **CMP adapters** (checked in order listed in `setup.consent.adapters`):
   - `shoptet`: `win.shoptet?.cookieConsent` or `shoptet_cookie_consent` cookie (`personalisation` / `analytics` flags)
   - `cookiebot`: `win.Cookiebot?.consent?.marketing && win.Cookiebot?.consent?.statistics`
   - `cookieyes`: `win.getCkyConsent?.()?.categories?.advertisement`
   - `onetrust`: `win.OnetrustActiveGroups` includes `,C0004,`
   - `didomi`: `win.Didomi?.getUserStatus?.()?.purposes?.consent?.enabled`
5. **Fallback:** No CMP / no answer / unreadable → `consent_state: "denied"`, `personal_data_allowed: false`.

Also export `FirstPartyIdStore(storage)`:
- `getOrCreateIds(allowed)`: if `!allowed` → returns `{ visitor_id: null, session_id: null }` WITHOUT calling `storage.getItem`/`setItem`. If `allowed` → reads/creates `sc_vid` (7-day TTL, UUIDv7) and `sc_sid` (30-min rolling TTL, UUIDv7).
- `wipe()`: removes `sc_vid` and `sc_sid` immediately on consent withdrawal.

### Step 2: MRC Viewability observer (`sdk/src/viewability.js`)

Export `observeViewability(element, { impressionId, onEnterView, onLeaveView, onViewable, win, doc, IntersectionObserverCtor, setTimeoutFn, clearTimeoutFn })`:
- Compute creative area `rect.width * rect.height`:
  - If `area >= MRC_LARGE_AD_AREA_PX` (`242500`), threshold is `MRC_LARGE_AD_RATIO` (`0.3`).
  - Otherwise threshold is `MRC_STANDARD_RATIO` (`0.5`).
- Start a `MRC_DISPLAY_DURATION_MS` (`1000` ms) continuous timer ONLY when `entry.intersectionRatio >= threshold` AND `doc.visibilityState === "visible"`.
- Cancel and reset the timer immediately if ratio drops below threshold, `visibilitychange` switches to `"hidden"`, or `pagehide` fires.
- Once 1,000 continuous ms elapse, call `onViewable(impressionId)` **at most once** and disconnect the observer.
- Return a `disconnect()` cleanup function removing all event listeners and cancelling pending timers.

### Step 3: GA4 Bridge (`sdk/src/ga-bridge.js`)

Export `createGaBridge(win, config)`:
- `config`: `{ enabled = true, prefix = "", sendTo = null, events = ["view_promotion", "select_promotion", "view_item_list", "select_item"] }`.
- Detects `typeof win.gtag === "function"` or `Array.isArray(win.dataLayer)`. If neither exists, acts as a silent no-op (NEVER creates `win.dataLayer`).
- Tracks emitted `impressionId`s in an in-memory `Set` so `view_promotion` / `view_item_list` fire at most once per impression.
- Exact GA4 payloads (`docs/ARCHITECTURE.md` §9a):
  - `view_promotion` / `select_promotion`: `{ promotion_id: String(campaignId), promotion_name, creative_name, creative_slot: "${placementId}:${slotIndex}" }` (plus `send_to` if configured).
  - `view_item_list` / `select_item`: `{ item_list_id: String(placementId), item_list_name, items: [{ item_id, index: slotIndex, promotion_id: String(campaignId) }] }`.

### Step 4: Traffic quality & landing confirmation (`sdk/src/traffic.js`)

Export:
- `collectAutomationSignals(win, doc)`: returns `{ webdriver: Boolean(win.navigator?.webdriver), zeroViewport: (win.innerWidth || 0) === 0 || (win.innerHeight || 0) === 0, hiddenAtRender: doc.visibilityState === "hidden" }`.
- `decorateClickHref(href, impressionId)`: appends `#sc=<impressionId>` to safe `https://` or relative `/` URLs without adding any query params (`utm_*` never touched). Preserves existing path and query string.
- `consumeLandingConfirmation(win)`: if `win.location.hash` matches `/^#sc=([0-9a-f-]{36})$/i`, extracts `impressionId`, calls `win.history.replaceState(null, "", win.location.pathname + win.location.search)` immediately, and returns `impressionId`; otherwise returns `null`.

### Step 5: Non-blocking version check, server-clock offset & bfcache (`sdk/src/version-check.js`)

Export `createVersionWatcher({ shopId, currentVersion, versionUrl, fetchFn, win, doc, onKill, onNewVersion, onBfcacheRestore, setIntervalFn, clearIntervalFn, nowFn })`:
- `checkNow()`: fetches `versionUrl` (`/v/{shop}.json`), reads `Date` response header + `server_time` JSON field to estimate `serverClockOffsetMs`, invokes:
  - `onKill()` immediately if `payload.kill === true`.
  - `onNewVersion(payload.version, serverClockOffsetMs)` if `payload.version > currentVersion`.
  - Silently ignores network errors (storefront never breaks when CDN version check fails).
- Listens to `win` `"pageshow"`: when `event.persisted === true`, invokes `onBfcacheRestore()` and triggers `checkNow()`.
- Tracks hidden timestamp on `visibilitychange`: when tab becomes visible after `> VERSION_RECHECK_MS` (15 min), triggers `checkNow()`.
- Sets periodic `VERSION_RECHECK_MS` interval while visible; returns `stop()` cleanup handle.

---

## Mandatory Test Matrix (`sdk/test/`)

1. `consent.test.js`: GPP overrides TCF; malformed TCF returns `consent_string_status: "malformed"` + `personal_data_allowed: false`; GCM v2 granted works when no GPP/TCF; Shoptet & Cookiebot adapters work; missing CMP returns denied; `FirstPartyIdStore` never touches storage when `allowed === false` and deletes keys on `wipe()`.
2. `viewability.test.js`: 50% visible for 1000 ms fires `onViewable` once; leaving at 900 ms resets timer; `visibilityState = "hidden"` resets timer; large ad (`500×500 = 250,000 px²`) triggers at 30% (`0.31`) while standard ad (`300×250 = 75,000 px²`) does NOT trigger at `0.35`.
3. `ga-bridge.test.js`: no-op when `dataLayer` absent (does not define `window.dataLayer`); pushes exact `view_promotion` once per `impressionId`; respects `prefix` and `sendTo`; never touches URLs.
4. `traffic.test.js`: `decorateClickHref("/cat?sort=asc", id)` → `"/cat?sort=asc#sc=" + id` (no UTM added); `consumeLandingConfirmation` extracts UUID and calls `history.replaceState` with path+search only; non-matching hashes like `#reviews` are untouched and return `null`.
5. `version-check.test.js`: `kill: true` invokes `onKill`; higher `version` invokes `onNewVersion` with calibrated clock offset; network failure does not throw; `pageshow` with `persisted: true` invokes `onBfcacheRestore` + re-check; tab return after 16 min triggers re-check while 5 min does not.

## Verification commands (ALL must pass)

```sh
cd sdk && npm test
cargo test --workspace
```

Open one PR titled `SDK v1 (part 2/3): consent waterfall, MRC viewability, GA4 bridge, traffic quality, version check`.

---

### Orchestrator Review Checklist

- [ ] `FirstPartyIdStore` has zero storage calls when `!allowed` and wipes keys on withdrawal.
- [ ] `ga-bridge.js` never defines `window.dataLayer` or adds UTM params.
- [ ] `viewability.js` enforces the 242,500 px² large-ad threshold and resets on `visibilitychange`.
- [ ] `consumeLandingConfirmation` ignores unrelated URL hashes (`#section-1`) and strips `#sc=<uuid>` cleanly.
- [ ] `version-check.js` swallows fetch errors so an outage never breaks storefront rendering.
