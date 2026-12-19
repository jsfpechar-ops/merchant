# Brief `10c` — Smart Auto-Page Recognizer & Live Placement Preview (`?sc_picker=1` v2)

*Paste everything below the line into your implementing AI on a clean branch off `main` (completely disjoint from `10a` and `10b` — can run in parallel right now; adds **0 bytes** to the shopper `sc.<hash>.js` bundle because `sc.picker.js` is merchant-only).*

---

## 1. Explicit Scope Boundary

* **Goal:** Upgrade `sdk/src/picker.js` (`?sc_picker=1`) from a manual click-to-copy selector tool into a **groundbreaking Smart Auto-Page Recognizer** that works on *any* website (Shoptet, Shopify, WordPress/WooCommerce, PrestaShop, Upgates, Webflow, custom PHP/HTML):
  1. **Automatic CMS & page-type detection (`detectPlatform(doc, win)`):** Identifies Shoptet (`window.shoptet` / `cdn.myshoptet.com`), Shopify (`window.Shopify`), WooCommerce (`body.woocommerce`), WordPress (`wp-content`), PrestaShop (`window.prestashop`), or generic HTML, plus detected `page_type` (`home`, `category`, `product`, `cart`, `other`).
  2. **Automatic smart slot discovery (`scanRecommendedSlots(doc, win)`):** Scans the visible DOM and ranks the **Top 5 best banner/carousel slots** using deterministic geometric + semantic scoring:
     * **Hero slot (`hero_carousel`):** First wide (`>= 600 px`), visible block in `<main>` / `#content` / `.homepage-banner` / `[role="main"]` near the top of the viewport (`top < 900 px`).
     * **In-grid / Product list (`in_grid_sponsored`):** Multi-column product grids (`.products`, `.products-block`, `[itemtype*="Product"]` parents, WooCommerce `ul.products`, Shopify `.product-grid`).
     * **Strip (`strip`):** Full-width section break between content blocks (`>= 600 px` wide).
     * **Sidebar (`skyscraper`):** Narrow vertical column (`220–360 px` wide, `>= 400 px` tall) inside `<aside>` or `.sidebar`.
     * **Hard exclusions:** Never recommends `<header>`, `<nav>`, `<footer>`, `<form>`, `<input>`, hidden/zero-size elements, or any checkout/payment step (`isPaymentStep`).
  3. **Interactive overlay with Live Preview Mockup:**
     * Draws numbered pill badges on the page over each suggested slot (*"#1 Hero Carousel · 1180×420 · Above fold"*) — plus keeps full manual hover/click selection for any custom element on the page.
     * Lets the merchant toggle **Insert Position** (`beforebegin`, `afterbegin`, `beforeend`, `afterend`), preview an instant **mock banner box** (with real Desktop/Tablet/Mobile aspect ratio!) live inside their actual website layout before saving, and copy either the **Selector JSON** (`{"selector":"...","insert_position":"beforebegin"}`) or the **one-line HTML placeholder** (`<div data-sc-preset="..."></div>`) in one click.
* **Allowed files to edit:**
  * `sdk/src/picker.js`
  * `sdk/test/picker.test.js` *(new or extended unit tests for `detectPlatform`, `scanRecommendedSlots`, selector uniqueness, checkout exclusion, and zero `innerHTML`)*
  * `sdk/README.md` *(document the Smart Auto-Page Recognizer in `sc.picker.js`)*
* **Explicitly OUT of scope:** Do **not** touch `sdk/src/entry.js`, `sdk/src/decision.js`, or any shopper bundle file (keep shopper `sdkGzipBytes` 100% unchanged!). Never use `innerHTML`, `outerHTML`, or `insertAdjacentHTML`.

## 2. Verbatim Contracts & Signatures (`sdk/src/picker.js`)

```js
/// Detects the storefront platform from safe read-only DOM/window signals.
/// Returns one of: "shoptet" | "shopify" | "woocommerce" | "wordpress" | "prestashop" | "web_embed".
export function detectPlatform(doc, win)

/// Scans visible DOM candidates and returns up to `limit` (default 5) ranked slot recommendations:
/// [{ selector, insert_position, recommended_format, label, width, height, above_fold, score }]
/// Never returns checkout/payment elements, hidden elements, nav/header/footer, or forms.
export function scanRecommendedSlots(doc, win, limit)
```

* Every DOM node created by the picker overlay must use `el()` from `./renderers/safe-dom.js` (strictly zero `innerHTML` — enforced by `sdk/test/build.test.js`).
* `build.mjs` builds `sdk/dist/sc.picker.js` as a separate readable, unminified merchant-only file (`pickerGzipBytes` stays well under `10 KiB`; shopper `sdkGzipBytes` changes by **0 bytes**).

## 3. Critical Traps — Do NOT Do These

* **NEVER use `innerHTML`, `outerHTML`, or `insertAdjacentHTML`** (`sdk/test/build.test.js` scans all of `sdk/src/` and fails the build if found).
* **Never recommend unstable auto-generated class names** (e.g. Tailwind arbitrary classes, CSS-modules hashes like `.sc-a8f92c`, or `:nth-child` chains when an `id`, `data-*`, `role`, or semantic class exists).
* **Always guard `getBoundingClientRect` / `querySelectorAll`:** Unit tests run in Node without a browser DOM, so `scanRecommendedSlots` must work cleanly against lightweight fake DOM nodes.
* **Never activate unless `isPickerRequested(win)` is true** (`?sc_picker=1` or `#sc-picker=1`).

## 4. Ordered Implementation Steps with Checkpoints

1. Implement `detectPlatform(doc, win)` and `scanRecommendedSlots(doc, win, limit)` in `sdk/src/picker.js` with strict checkout/nav/form exclusion and deterministic scoring.
   Checkpoint: `npm --prefix sdk test`
2. Upgrade the interactive picker overlay in `sdk/src/picker.js` with suggested-slot pill badges, `insert_position` selector, live aspect-ratio preview box on the real page, and 1-click Copy buttons (Selector JSON + HTML placeholder).
   Checkpoint: `npm --prefix sdk run build && npm --prefix sdk test`
3. Add comprehensive unit tests in `sdk/test/picker.test.js` covering all 6 platforms, hero/grid/sidebar scoring, nav/header/checkout exclusion, and selector stability.
4. Run all verification gates:
   ```sh
   npm --prefix sdk run build && npm --prefix sdk test
   cargo fmt --all --check
   cargo test --workspace
   ```

## 5. Mandatory Test Matrix

| Test Case | Input / Setup | Expected Output / Status |
| :--- | :--- | :--- |
| Platform detection | Mock `win.shoptet`, `win.Shopify`, `body.woocommerce`, `wp-content`, `win.prestashop`, plain HTML | Returns `"shoptet"`, `"shopify"`, `"woocommerce"`, `"wordpress"`, `"prestashop"`, `"web_embed"` |
| Hero + grid + sidebar ranking | Mock page with `<header>`, `<nav>`, `<main>` hero (`1200×400`, `top: 120`), `.products` grid (`1200×800`), `<aside>` (`300×600`) | Excludes `<header>`/`<nav>`; ranks hero as `hero_carousel`, `.products` as `in_grid_sponsored`, `<aside>` as `skyscraper` |
| Checkout exclusion | `win.location.pathname = "/checkout"` or `"/platba"` | `scanRecommendedSlots` returns `[]` |
| Zero shopper bundle impact | `npm --prefix sdk run build` | `sdkGzipBytes` unchanged (`<= 22,528 B`); `sc.picker.js` readable, unminified, zero `innerHTML` |

## 6. Orchestrator Review Checklist

- [ ] `git grep -n "innerHTML\|outerHTML\|insertAdjacentHTML" sdk/src/` returns `0` matches.
- [ ] `detectPlatform` and `scanRecommendedSlots` are exported from `sdk/src/picker.js` and covered by unit tests.
- [ ] `npm --prefix sdk run build && npm --prefix sdk test` exits `0` with `sdkGzipBytes` unchanged (`<= 22,528 B`).
- [ ] Shopper bundle (`sdk/src/entry.js`) is untouched.
