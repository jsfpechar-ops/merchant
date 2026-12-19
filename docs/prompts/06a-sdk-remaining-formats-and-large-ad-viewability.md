# Brief `06a` — Remaining 5 Storefront Formats, MRC Large-Ad Viewability & SPA Remount

*Paste everything below the line into your implementing AI on a clean branch off `main` after `04g` is merged.*

---

## 1. Explicit Scope Boundary

* **Files to create or edit**
  * `sdk/src/renderers/skyscraper.js` (`160×600`, `300×600`, desktop-only, optional sticky inside sidebar)
  * `sdk/src/renderers/pdp-sponsored.js` (product-detail "you may also like" stock-verified tiles)
  * `sdk/src/renderers/thank-you-offer.js` (order-confirmation offer tile)
  * `sdk/src/renderers/corner-card.js` (dismissible, frequency-capped corner card; never renders on checkout/payment steps)
  * `sdk/src/renderers/native-tile.js` (in-content native tile for blog/content pages)
  * `sdk/src/viewability.js` (implement IAB/MRC **large-ad rule**: creatives with area `>= 242_500 px²` require `30%` visible for `1 s`; smaller ads including `300×600 = 180_000 px²` keep `50%` for `1 s`)
  * `sdk/src/entry.js` (dispatch all 5 new formats + observe SPA `history.pushState` / `replaceState` / `popstate` transitions to remount placements cleanly without leaking observers)
  * `sdk/src/constants.js` (centralize `LARGE_AD_AREA_PX = 242500`, `LARGE_AD_MIN_RATIO = 0.30`, `STANDARD_MIN_RATIO = 0.50`)
  * `sdk/test/*.test.js` (unit tests for all 5 renderers, large-ad viewability threshold, SPA remount cleanup, and bundle size budget)
* **Explicitly out of scope**
  * Minifying `sdk/` (Shoptet requires **readable, unminified** JS; `sdk/scripts/build.mjs` enforces gzip budget).
  * `crates/core` changes (all 5 `Format` variants already exist in `crates/core/src/event.rs`!).
  * Shopify Liquid / `web-embed` XML feeds (`06b`, `06c`).

## 2. Verbatim Contracts (Verified Against `main`)

### A. Format Identifiers (Must Match `crates/core/src/event.rs::Format`)

| Format String | Viewport / Page Rules | Required Safety & Accessibility |
| :--- | :--- | :--- |
| `skyscraper` | Desktop only (`viewport_w >= 768`); optional sticky inside sidebar column | Never overlaps main content; keyboard focusable |
| `pdp_sponsored` | Product detail pages (`page_type === "product"`) | Uses existing JSON-LD stock shield (`n + 2` swap); `"Sponsored"` + `rel="sponsored noopener"` on sponsor items; never fabricates `"was"` price |
| `thank_you_offer` | Order confirmation (`page_type === "thank_you"`) | Non-blocking; direct `https:` / `/` links only |
| `corner_card` | Non-payment pages only (`checkout` / `payment` forbidden) | Accessible dismiss button emitting `dismiss` event; respects frequency cap when consent grants storage (in-memory per-page cap otherwise) |
| `native_tile` | Content/blog pages (`page_type === "content"`) | Neutral `.sc-card` / `.sc-badge` DOM classes; visible `"Sponsored"` + advertiser/payer info when `sponsor_id > 0` |

### B. MRC Large-Ad Viewability Rule (`sdk/src/viewability.js`)

```js
// Exact MRC display thresholds:
// area >= 242_500 px² (e.g. 970×250 = 242,500) -> threshold 0.30 for 1000 ms
// area <  242_500 px² (e.g. 300×600 = 180,000) -> threshold 0.50 for 1000 ms
export function minVisibleRatioForArea(widthPx, heightPx) {
  const area = Math.max(0, Number(widthPx) || 0) * Math.max(0, Number(heightPx) || 0);
  return area >= LARGE_AD_AREA_PX ? LARGE_AD_MIN_RATIO : STANDARD_MIN_RATIO;
}
```

### C. SPA Navigation Support (`sdk/src/entry.js`)

* Wrap `history.pushState` / `history.replaceState` idempotently (once per `window`) and listen to `popstate`.
* On route change: disconnect prior `IntersectionObserver` instances, unmount stale `<sc-placement>` nodes whose anchor vanished, and re-run placement mounting against the already-loaded `setup` document (zero extra network requests).

## 3. Critical Traps — Do NOT Do These

* **Do NOT use `innerHTML`, `outerHTML`, `insertAdjacentHTML`, or `eval`** — build every DOM node via `sdk/src/renderers/safe-dom.js`.
* **Do NOT minify `sdk/` or add a bundler/framework** — keep readable, dependency-free ES modules within the gzip budget in `docs/adr/0002-sdk-bundle-gzip-budget.md` (split lazy format chunks only if needed so core + loader stay within budget).
* **Do NOT render `corner_card` or any placement on checkout/payment steps.**
* **Do NOT apply the 30% large-ad threshold to `300×600`** (`180,000 px² < 242,500 px²` → must stay `50%`).
* **Do NOT add `utm_*` parameters to internal shop links.**

## 4. Ordered Implementation Steps With Checkpoints

1. **Large-Ad Viewability (`sdk/src/constants.js`, `viewability.js`, `test/viewability.test.js`):** Add `minVisibleRatioForArea` and wire dynamic threshold selection into the viewability tracker.
   * *Checkpoint:* `cd sdk && npm test`
2. **5 New Renderers (`sdk/src/renderers/`):** Implement `skyscraper.js`, `pdp-sponsored.js`, `thank-you-offer.js`, `corner-card.js`, `native-tile.js` using `safe-dom.js` with Shadow DOM encapsulation and neutral CSS classes (keeping visible `"Sponsored"` + `rel="sponsored noopener"` on paid items).
   * *Checkpoint:* `cd sdk && npm test`
3. **Entry Dispatch, SPA Remount & Size Budget (`sdk/src/entry.js`, `scripts/build.mjs`):** Wire all 5 formats + SPA route change remounting and verify `npm run build` passes the unminified gzip gate.
   * *Checkpoint:* `cd sdk && npm test && npm run build`

## 5. Mandatory Test Matrix

| Test Case | Input | Expected Output / Side Effect |
| :--- | :--- | :--- |
| **MRC large-ad threshold** | `970×250` (`242,500 px²`) vs. `300×600` (`180,000 px²`) | `970×250` → `0.30`; `300×600` → `0.50` |
| **Skyscraper desktop-only** | Mount `skyscraper` at `viewport_w = 390` vs. `1440` | Skipped on `390`; renders on `1440` |
| **Corner card dismiss & checkout block** | Click dismiss button on `home`; mount on `checkout` | Dismiss hides card & emits `dismiss` event; `checkout` renders nothing |
| **XSS-safe rendering** | Product title `<script>alert(1)</script>` and `href: "javascript:alert(1)"` across all 5 renderers | Title escaped as text node; unsafe `href` rejected |
| **SPA `pushState` remount** | `history.pushState({}, "", "/category/shoes")` on mock DOM | Old observers disconnected; new category anchor mounted without duplicate renders |
| **Gzip budget gate** | `cd sdk && npm run build` | Exits `0`; readable unminified output within `docs/adr/0002` budget |

## 6. Orchestrator Review Checklist

- [ ] `git grep -nE "innerHTML|outerHTML|insertAdjacentHTML|eval\(" sdk/src/` returns **0 matches**.
- [ ] `300×600` uses `0.50` threshold and `>= 242,500 px²` uses `0.30` in `sdk/src/viewability.js`.
- [ ] `cd sdk && npm test && npm run build` passes with unminified output within budget.
- [ ] Paid placements in all 5 renderers include visible `"Sponsored"` + `rel="sponsored"`.
