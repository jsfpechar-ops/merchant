# Brief `02d` — Storefront `sc.js` Stock Self-Healing, Redirect-Safe `#sc=` Attribution & Size Gate

*Paste everything below the line into your implementing AI on a clean branch off `main`.*

---

## 1. Explicit Scope Boundary

* **Files to create or edit**
  * `sdk/src/constants.js` (extend existing constants with `LANDING_CONFIRMATION_WINDOW_MS`, `OOS_SUPPRESSION_TTL_MS`, `LOADER_MAX_GZIP_BYTES`, and `SDK_MAX_GZIP_BYTES`)
  * `sdk/src/stock-shield.js` (client-side JSON-LD out-of-stock detector + `n + 2` backup item swapper)
  * `sdk/src/consent.js` (ensure `FirstPartyIdStore.wipe()` also clears `sessionStorage._sc_oos` on consent withdrawal)
  * `sdk/src/traffic.js` (extend existing `decorateClickHref` & `consumeLandingConfirmation` with consent-gated, same-origin, non-clobbering `window.name` redirect-safe handoff within 60s — zero device storage when unconsented, no UTMs)
  * `sdk/src/entry.js`, `sdk/src/renderers/safe-dom.js`, `sdk/src/renderers/placement-element.js`, `sdk/src/renderers/sponsored-tile.js` (wire `stock-shield.js`, consent-gated click capture / landing consumption, and additive PCI payment-step guards)
  * `sdk/scripts/build.mjs` and `sdk/scripts/emit-sample-batch.mjs` (keep existing `20480 B` / `1536 B` unminified gzip + readability gate in `build.mjs` and keep `sdk/test/fixtures/sample-batches.json` aligned with `crates/core/tests/sdk_contract.rs`)
  * `sdk/test/stock-shield.test.js`, `sdk/test/traffic.test.js`, `sdk/test/consent.test.js`, and `sdk/test/safe-dom.test.js`
* **Explicitly out of scope**
  * Changing any field in `crates/core/src/event.rs` (`IncomingEventBatch` and `IncomingEvent` have `#[serde(deny_unknown_fields)]` and must remain at **31 event keys**).
  * Minifying, uglifying, or bundling frameworks into `sdk/` (`AGENTS.md` §4 requires readable, unminified vanilla JS for Shoptet review).
  * Breaking existing `sdk/scripts/build.mjs` output paths (`sdk/dist/sc.js` loader + `sdk/dist/sc.<hash>.js` bundle + `sdk/dist/manifest.json`) verified by `sdk/test/build.test.js`.

## 2. Verbatim Contracts (Verified Against `main`)

### A. Wire-Contract Compatibility (`crates/core/src/event.rs` & `crates/core/tests/sdk_contract.rs`)

Every event emitted in `sdk/src/transport.js` and `sdk/scripts/emit-sample-batch.mjs` must contain the **exact 31 keys** verified by `fixture_events_carry_the_exact_server_key_set` in `crates/core/tests/sdk_contract.rs`:

```json
{
  "campaign_id": 10,
  "client_time": "2026-12-15T10:00:00.000Z",
  "cmp_id": 0,
  "consent_state": "denied",
  "consent_string_status": "none",
  "creative_hash": "sha256-abc123",
  "creative_id": 40,
  "currency": "CZK",
  "decision_source": "static",
  "event_id": "0193c8a4-b211-7000-8000-000000000001",
  "event_type": "landing",
  "format": "in_grid_sponsored",
  "gdpr_applies": "yes",
  "impression_id": "0193c8a4-b200-7000-8000-000000000099",
  "line_item_id": 30,
  "order_id": "",
  "page_path": "/produkt/bezecke-boty",
  "page_type": "product",
  "personal_data_allowed": false,
  "placement_id": 5,
  "product_id": "guid-123",
  "propensity": 1.0,
  "revenue_minor": 0,
  "session_id": null,
  "setup_version": 12,
  "slot_index": 0,
  "sponsor_id": 7,
  "traffic_source": "direct",
  "verified": false,
  "viewport_w": 1440,
  "visitor_id": null
}
```

* **Consent Invariant:** Whenever `consent_state !== "granted"`, both `visitor_id` and `session_id` **must** be `null` (enforced by `EventValidationError::IdentifiersWithoutConsent` and `fixture_carries_no_visitor_identifiers_without_granted_consent`).
* **Page Path Invariant:** `page_path` must strip `?query` and `#hash` and stay `<= 512` chars (`MAX_PAGE_PATH_LEN`).

### B. Client-Side Stock Self-Healing (`sdk/src/stock-shield.js`)

1. **PDP Dead-Stock Detection (Zero Platform API Calls):** On any `page_type === "product"` load, inspect `<script type="application/ld+json">` nodes for `@type: "Product"` (or `@graph` entries) whose `offers.availability` ends with `/OutOfStock`, `/SoldOut`, or `/Discontinued`.
2. **Strictly Consent-Gated Suppression (ePrivacy Art. 5(3) / EDPB 2/2023):**
   * Always maintain an **in-memory `Set`** of sold-out `product_id`s (works in every consent mode with **zero device storage**).
   * **ONLY when `consent_state === "granted"` (`personal_data_allowed === true`)** mirror `{ ext_id, exp }` with a 30-minute TTL (`OOS_SUPPRESSION_TTL_MS`) into `sessionStorage` under key `_sc_oos` (wrapped in `try/catch` for private-browsing `SecurityError`).
   * In `strict` and `aggregate` modes without granted consent, **never** read or write `sessionStorage._sc_oos` (preserving `docs/ARCHITECTURE.md` §6 and `sdk/README.md`'s zero-storage guarantee).
   * Clear `sessionStorage.removeItem("_sc_oos")` inside `FirstPartyIdStore.wipe()` (`sdk/src/consent.js`) immediately upon consent withdrawal.
3. **Shared Candidate Product Contract & Instant Backup Swap (`CLS 0.00`):** Align `sdk/src/entry.js` and `sdk/src/renderers/sponsored-tile.js` with the `04b` compiler payload on each product candidate:

```json
{
  "primary_count": 1,
  "items": [
    {
      "product_id": "guid-123",
      "title": "Running Shoes",
      "href": "https://shop.cz/produkt/bezecke-boty",
      "image": "https://cdn.shop.cz/img/1.jpg",
      "price_formatted": "1 299,00 Kč",
      "was_price_compliant": false,
      "was_price_formatted": null,
      "in_stock": true
    }
  ]
}
```

   Filter out any `item.product_id` present in the OOS suppression set (or `item.in_stock === false`) and slice the first `primary_count` remaining items inside the pre-sized fixed-aspect container (`CLS 0.00`). Preserve backwards compatibility with legacy `candidate.product` when `candidate.items` is absent so existing SDK tests keep passing. If a click lands on a PDP detected as `OutOfStock`, emit a diagnostic `event_type: "error"` with `product_id` and `impression_id` so the merchant dashboard tracks dead-stock landings.

### C. Consent-Gated, Redirect-Resilient `#sc=<impression_id>` Attribution (`sdk/src/traffic.js`)

`AGENTS.md` §4 forbids adding UTM parameters to internal shop links and counts CPC clicks only when `#sc=<impression_id>` produces a `landing` event within `60` seconds (`LANDING_CONFIRMATION_WINDOW`):

1. **On Ad Click (`captureClickPendingLanding`):**
   * Keep `decorateClickHref` appending `#sc=<impression_id>` to **same-origin** `https:` / site-relative `href`s (never UTMs; never append `#sc=` or write handoff state for cross-origin external sponsor URLs).
   * **Strictly Consent-Gated `window.name` Fallback:** Write the transient same-tab handoff payload `{ imp: impression_id, cid, lid, crid, spid, pid, slot, fmt, sv, ch, ts: Date.now() }` into `window.name` prefixed with `__sc_clk:` **ONLY when all three guards hold**:
     1. `consent_state === "granted"` (`personal_data_allowed === true`) — when unconsented (`strict` or `aggregate` mode), rely **purely** on the `#sc=<impression_id>` URL fragment with zero terminal-state writes;
     2. The target `href` resolves to the **same origin** as `window.location.origin`;
     3. `window.name` is currently empty (`""`) or already starts with `"__sc_clk:"` — **never** overwrite a host theme or third-party widget's existing `window.name`.
2. **On Target Page Boot (`consumeLandingConfirmation`):**
   * Always check `#sc=<uuid>` in `location.hash` first (and strip `#sc=...` via `history.replaceState` so the shopper's URL bar stays clean).
   * Fall back to reading `__sc_clk:` from `window.name` **only when `consent_state === "granted"`**, `document.referrer` is empty (`Referrer-Policy: no-referrer`) or matches `location.origin` (never cross-origin), and `Date.now() - ts <= LANDING_CONFIRMATION_WINDOW_MS` (`60_000`).
   * Clear `window.name = ""` immediately whenever it starts with `"__sc_clk:"` (both on consume and on consent withdrawal) so a page reload never fires a duplicate `landing` event.
   * Emit `event_type: "landing"` carrying the matched `impression_id` (and optional `sponsor_id`/`campaign_id` when recovered from `__sc_clk:`; direct `#sc=` landings legitimately carry `sponsor_id: 0` and join on `impression_id` in `03e`).

### D. PCI DSS Checkout Guard (`sdk/src/renderers/safe-dom.js`)

Keep `isPaymentStep(pathname, pageType)` **strictly additive**: preserve all existing tested guards (`/checkout`, `/payment`, `/platba`, `/pokladna/krok-3`, `pageType === "payment"` in `sdk/test/safe-dom.test.js`) and do **not** break `thank_you` page detection (`/dekujeme`, `/thank-you`, `/objednavka` in `sdk/src/entry.js`). If adding extra checkout guards (e.g., `/kosik/krok-2`, `window.Shopify?.Checkout`, `<meta name="sc-disable-checkout">`), append them without removing any existing pattern.

### E. Automated Size & Readability Budget Gate (`sdk/scripts/build.mjs`) — `820 B` Remaining Headroom

`sdk/scripts/build.mjs` already builds `sdk/dist/sc.js` (loader, currently `324 B / 1,536 B` gzipped) and `sdk/dist/sc.<hash>.js` (readable unminified bundle, currently **`17,612 B / 20,480 B` gzipped** on `main` — **`820 B` remaining headroom**), asserts line count / average line length / indentation, and exits non-zero if either ceiling is exceeded. Keep `npm run build` and `npm test` (`sdk/test/build.test.js`) passing cleanly without minifying `sc.js` or creating a redundant size script.

## 3. Critical Traps — Do NOT Do These

* **Do NOT read or write `sessionStorage._sc_oos` or `window.name` (`__sc_clk:`) when `consent_state !== "granted"`** — ePrivacy Art. 5(3) / EDPB 2/2023 and `docs/ARCHITECTURE.md` §6 require zero device storage in `strict` and `aggregate` modes without consent.
* **Do NOT overwrite a non-empty host `window.name` or write `window.name` for cross-origin external links** — prevents host theme collisions and cross-origin campaign ID leaks.
* **Do NOT blow the `820 B` remaining gzip headroom (`17,612 B / 20,480 B`)** — write `stock-shield.js` and `traffic.js` concisely in readable vanilla JS; if needed, trim redundant helpers across `sdk/src/` rather than minifying.
* **Do NOT add any extra JSON field to `IncomingEvent`** — `#[serde(deny_unknown_fields)]` in `crates/core/src/event.rs` will reject the entire batch with `HTTP 400 Bad Request` (the 31-key contract stays frozen for v1 launch).
* **Do NOT use `innerHTML` with merchant/product strings** — build DOM nodes exclusively with `sdk/src/renderers/safe-dom.js` (`document.createElement`, `textContent`, validated `https:` attributes).
* **Do NOT append `?utm_*` or custom query parameters to internal shop links** — overwrites GA4 attribution (`AGENTS.md` §4).
* **Do NOT generate or read `visitor_id` / `session_id` when `consent_state !== "granted"`** — missing CMP, no answer, or malformed consent string must evaluate to `denied` and delete storage immediately.
* **Do NOT minify `sc.js` to pass the 20 KB check** — Shoptet rejects minified addon storefront scripts (`AGENTS.md` §4 & §8).
* **Do NOT remove existing PCI payment-step patterns (`/payment`, `/platba`, `/pokladna/krok-3`) or break `thank_you` `/objednavka` mapping**.

## 4. Ordered Implementation Steps With Checkpoints

1. **Constants & Consent-Gated Stock Shield:** Extend `sdk/src/constants.js` (`LANDING_CONFIRMATION_WINDOW_MS = 60_000`, `OOS_SUPPRESSION_TTL_MS = 30 * 60 * 1000`), wire `_sc_oos` wipe into `FirstPartyIdStore.wipe()` in `sdk/src/consent.js`, and implement `sdk/src/stock-shield.js` + `sdk/test/stock-shield.test.js`.
   * *Checkpoint:* `node --test sdk/test/stock-shield.test.js sdk/test/consent.test.js`
2. **Consent-Gated Redirect-Safe Attribution:** Extend `sdk/src/traffic.js` and `sdk/src/entry.js` with `captureClickPendingLanding`, consent-gated same-origin non-clobbering `window.name` 60-second redirect fallback, immediate cleanup, and `history.replaceState` hash stripping; extend `sdk/test/traffic.test.js`.
   * *Checkpoint:* `node --test sdk/test/traffic.test.js`
3. **Wire Renderers, Contract Fixture & Gzip Budget Gate:** Wire `stock-shield.js` into `sdk/src/renderers/placement-element.js` and `sponsored-tile.js`, verify additive PCI payment guards in `safe-dom.js`, regenerate/verify `sdk/test/fixtures/sample-batches.json`, and run the full SDK + Rust contract suite.
   * *Checkpoint:* `cd sdk && npm run build && npm test && cd .. && cargo test -p sc-core --test sdk_contract`

## 5. Mandatory Test Matrix

| Test Case | Input | Expected Output / Side Effect |
| :--- | :--- | :--- |
| **JSON-LD sold-out swap (in-memory)** | Placement has `primary_count: 2` and items `[A, B, C, D]`; `A` detected `http://schema.org/OutOfStock` | Renders `[B, C]` with `CLS 0.00`; `A` suppressed; `error` event queued |
| **Unconsented zero-storage invariant** | `consent_state: "denied"` or `"aggregate"`; PDP shows `OutOfStock` + user clicks ad | `0` reads/writes to `sessionStorage._sc_oos` and `0` writes to `window.name`; `#sc=` URL fragment still decorates same-origin click |
| **Consent withdrawal wipes `_sc_oos`** | `consent_state: "granted"` writes `_sc_oos`, then `FirstPartyIdStore.wipe()` called | `sc_vid`, `sc_sid`, and `sessionStorage._sc_oos` all removed |
| **Direct `#sc=` landing within 60s** | Target URL `https://shop.cz/boty#sc=0193c8a4-...` loaded 4s after click (any consent mode that can send events) | Emits 1 `landing` event with matching `impression_id`; strips `#sc=` from URL; `page_path === "/boty"` |
| **Consented 301 redirect strips `#sc=`** | `consent_state: "granted"`, same-origin `href`, empty `window.name`; click sets `__sc_clk:` at `t = 0`; 301 lands on `/boty/` at `t = 2s` | Emits 1 `landing` event with matching `impression_id`; clears `window.name` so reload emits `0` events |
| **Host `window.name` & cross-origin guard** | Consented click with `window.name === "theme_ctx"` OR external `href = "https://brand.example/"` | `window.name` is **not** overwritten; cross-origin link receives no `__sc_clk:` handoff |
| **Expired landing (> 60s)** | Click at `t = 0`; target page loads at `t = 61s` | Emits `0` `landing` events (`LANDING_CONFIRMATION_WINDOW_MS` enforced) |
| **Server contract validation** | `cargo test -p sc-core --test sdk_contract` | All batches pass `IncomingEventBatch::parse_and_validate`; exact 31 event keys; `null` IDs when consent `!= "granted"` |
| **Unminified size gate** | `cd sdk && npm run build && npm test` | Loader `<= 1536 B` gzipped, `sc.<hash>.js <= 20480 B` gzipped, unminified readability check passes |

## 6. Orchestrator Review Checklist

- [ ] `git grep -n "innerHTML" sdk/` returns **0 matches**.
- [ ] `git grep -ni "utm_" sdk/src/` returns **0 matches** on link builders.
- [ ] Both `sessionStorage._sc_oos` and `window.name` (`__sc_clk:`) are strictly gated on `consent_state === "granted"` (`personal_data_allowed === true`), and `FirstPartyIdStore.wipe()` clears `_sc_oos`.
- [ ] `cd sdk && npm run build && npm test` exits `0` with unminified readable JS `<= 20,480` gzipped bytes.
- [ ] `cargo test -p sc-core --test sdk_contract` passes all contract tests.
