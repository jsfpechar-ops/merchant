# Brief `09f` — SDK PCI SPA Checkout Guard, Line-Item Targeting/Copy, Consented v1 Freq-Cap & Chunk Fallbacks

*Paste everything below the line into your implementing AI on a clean branch off `main` (after `09e` is merged).*

---

## 1. Explicit Scope Boundary

* **Allowed files to edit:**
  * `sdk/src/entry.js`
  * `sdk/src/decision.js`
  * `sdk/src/renderers/hero-carousel.js`
  * `sdk/src/renderers/strip.js`
  * `sdk/test/spa-navigation.test.js`
  * `sdk/test/decision.test.js`
  * `sdk/test/renderers.test.js`
  * `sdk/test/sdk-lifecycle.test.js`
  * `crates/api/templates/line_items.html` *(hide/mark Phase-2 `country` targeting input so v1 merchants cannot set an unenforceable geo filter)*
* **Explicitly out of scope:** Minifying `sdk/dist/*` (strictly forbidden by `AGENTS.md` §4), exceeding the readable SDK gzip size budget (`docs/adr/0003-sdk-format-chunk-and-base-guard.md`), adding `innerHTML` anywhere in `sdk/src/`, or enabling `sc-decision` in v1.

## 2. Verbatim Contracts (Verified Against `main`)

### A. PCI DSS v4.0 Checkout Exclusion on SPA Navigation (`sdk/src/entry.js`)

* **Bug (GAP-45):** Initial `boot()` (`sdk/src/entry.js:126`) checks `isPaymentStep(loc.pathname, pageType)`, but `mount()` (`entry.js:417-420`) and `remount()` (`entry.js:539-544`) only check `pageType === "checkout" || pageType === "payment"`. Paths like `/checkout/step-2`, `/platba`, `/pokladna/krok-3` map to `pageType === "other"`, causing ads to render on payment steps after client-side navigation.
* **Fix:**
  * In `remount()`: compute `const pathname = (win.location && win.location.pathname) || "";` and `pageType = pageTypeOf(doc, pathname);`. Immediately `if (isPaymentStep(pathname, pageType)) { return; }` after `teardown()` so zero placements mount on payment routes.
  * In `mount(placement)`: replace `if (pageType === "checkout" || pageType === "payment")` with `if (isPaymentStep((win.location && win.location.pathname) || "", pageType)) { return; }`.
  * Also import and call `formatAllowed(placement.format, pageType, win.innerWidth || 1024)` from `./renderers/format-rules.js` inside `mount(placement)` (or skip mounting when `!formatAllowed(...)`) so `format-rules.js` page/viewport gates are enforced on the real shopper path.

### B. Enforce Line-Item `targeting.page_type` & Render Compiled Creative Copy (`sdk/src/decision.js`, `hero-carousel.js`, `strip.js`, `line_items.html`)

* In `sdk/src/decision.js` (`selectCandidate` / candidate eligibility):
  * Check `candidate.targeting`: if `candidate.targeting && typeof candidate.targeting.page_type === "string" && candidate.targeting.page_type.length > 0`, the candidate is eligible **only** when `candidate.targeting.page_type === ctx.pageType`.
  * Ignore empty/absent `candidate.targeting` so existing fixtures without `targeting` keep working unchanged.
* In `sdk/src/renderers/hero-carousel.js` and `sdk/src/renderers/strip.js`:
  * When `creative.headline` or `creative.cta` is a non-empty string, render an accessible text overlay / CTA badge using `el()` text nodes only (**never** `innerHTML`!). Keep pure image-only rendering untouched when both are empty.
* In `crates/api/templates/line_items.html`:
  * Remove or disable the `targeting_country` form input with a short note (`"Country targeting requires Phase 2 live decisions"`) so v1 merchants do not configure a geo filter that static CDN setups cannot evaluate.

### C. Consented First-Party Persistence for v1 Frequency Caps (`sdk/src/entry.js`)

* **Bug (GAP-51):** With `sc-decision` + Valkey deferred in v1, `counts` in `sdk/src/entry.js:159` lives only in JS memory and is wiped on every `teardown()` (`entry.js:534-536`) and every page reload.
* **Fix (strictly consent-gated per `AGENTS.md` §4):**
  * Add a tiny helper `loadCapCounts` / `saveCapCounts` backed by `sessionStorage` (key `"__sc_fc"`, JSON `{ [lineItemId]: { n, exp } }` with 24h expiry, wrapped in `try/catch`).
  * **Only read or write `"__sc_fc"` when `consent.personalDataAllowed === true`!** When consent is denied or withdrawn, clear `"__sc_fc"` immediately and fall back to page-memory `counts` only.
  * On SPA `teardown()`, do **not** wipe persisted consented `counts` (only clear in-memory `shown` so the same impression isn't duplicated without a new route render).

### D. Graceful Fallbacks on Live-Chunk & Format-Chunk Load Failures (`sdk/src/entry.js`)

* In `loadLive(anchor, placement)` (`sdk/src/entry.js:486-492`):
  * On `loadChunk(win.__scDecisionChunk, (ok) => { ... })`, call `start(anchor, placement)` even when `ok === false`! Because `liveTried` is already `true`, `start()` immediately falls back to static selection instead of leaving a permanently blank slot.
* In `loadFormats()` (`sdk/src/entry.js:468-480`):
  * When `ok === false`, drain `deferred.splice(0)` and emit `{ event_type: "error", placement_id: placement.id, format: placement.format }` for each deferred placement so slot-health monitoring detects broken format chunks instead of failing silently.

## 3. Critical Traps — Do NOT Do These

* **NEVER minify `sdk/dist/sc.js` or `sdk/dist/sc-formats.js`** (`AGENTS.md` §4 Shoptet requirement).
* **NEVER use `innerHTML`, `outerHTML`, or `insertAdjacentHTML`** (`sdk/test/build.test.js` rejects them).
* **Check SDK size budget after every edit:** run `npm test` inside `sdk/` (`build.test.js` enforces loader <= 1.5 KB gz, base <= 21 KB gz, format chunk <= 6 KB gz per `docs/adr/0003-sdk-format-chunk-and-base-guard.md`).
* **Never store `"__sc_fc"` when `consent.personalDataAllowed` is `false`.**

## 4. Ordered Implementation Steps with Checkpoints

1. Fix PCI `isPaymentStep` in `remount()`/`mount()`, wire `formatAllowed()`, fix `loadLive`/`loadFormats` fallbacks, and add consent-gated `"__sc_fc"` persistence in `sdk/src/entry.js`.
   Checkpoint: `npm --prefix sdk test`
2. Add `candidate.targeting.page_type` filtering in `sdk/src/decision.js`, safe DOM `headline`/`cta` rendering in `hero-carousel.js`/`strip.js`, and hide v1 `country` targeting in `crates/api/templates/line_items.html`.
   Checkpoint: `npm --prefix sdk test`
3. Run SDK build + tests + Rust verification gates:
   ```sh
   npm --prefix sdk test
   cargo fmt --all --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   ```

## 5. Mandatory Test Matrix

| Test Case | Input / Setup | Expected Output / Status |
| :--- | :--- | :--- |
| SPA navigation into `/checkout` / `/platba` | Boot on `/`, then `history.pushState({}, "", "/platba")` | Existing placements torn down; 0 placements mounted on `/platba` |
| Line-item `targeting.page_type` | Candidate with `targeting: { page_type: "category" }` on `pageType: "home"` vs `"category"` | Skipped on `"home"`; eligible on `"category"` |
| Consented vs denied `freq_cap` | `freq_cap: 1`, `personalDataAllowed: true` across SPA `remount()` / reboot vs `personalDataAllowed: false` | Enforced via `"__sc_fc"` when consented; `"__sc_fc"` never written when denied |
| Live chunk load error | `placement.live = true`, `__scDecisionChunk` triggers `error` | Falls back to static candidate render (slot is NOT left blank) |
| Format chunk load error | Lazy placement (`skyscraper`), `__scFormatChunk` triggers `error` | Emits `event_type: "error"` for deferred placement |
| SDK size & XSS gate | `npm --prefix sdk test` | 100% green, readable unminified bundles within gzip caps, zero `innerHTML` |

## 6. Orchestrator Review Checklist

- [ ] `sdk/src/entry.js` calls `isPaymentStep` inside both `remount()` and `mount()`.
- [ ] `"__sc_fc"` is strictly gated on `consent.personalDataAllowed` and wiped on withdrawal.
- [ ] `loadLive` invokes `start(anchor, placement)` on `ok === false` (static fallback).
- [ ] `npm --prefix sdk test` passes (size budget + no `innerHTML` + all unit tests).
- [ ] `cargo test --workspace` passes with exit code `0`.
