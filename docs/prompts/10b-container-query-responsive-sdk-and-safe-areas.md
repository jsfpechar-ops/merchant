# Brief `10b` — Container-Query Responsive SDK (Tablet, Ultrawide, Double Screens & Phone Safe Areas)

*Paste everything below the line into your implementing AI on a clean branch off `main` (can run after `10a`, or in parallel if `img.t` is treated as optional).*

---

## 1. Explicit Scope Boundary

* **Goal:** Upgrade the storefront SDK (`sdk/src/`) so banners adapt cleanly to **tablets, split-screen/foldables, double screens, ultrawide monitors, narrow sidebars, and modern phone notches/gesture bars** — while preserving **CLS `0.00`**, **readable unminified source**, and the gzip size budget:
  * Replace brittle `window.innerWidth >= 768` checks with **slot-container width** (`anchor.clientWidth || win.innerWidth || 1024`) + CSS Container Queries (`container-type: inline-size` / `@container`) across 3 tiers:
    * **Mobile:** slot `< 480 px` → `img.m` (fallback `img.t || img.d`), aspect `aspect.m`
    * **Tablet:** slot `480–899 px` → `img.t` (fallback `img.d || img.m`), aspect `aspect.t` (default `16:9` for hero, `6:1` for strip)
    * **Desktop / Ultrawide:** slot `>= 900 px` → `img.d` (fallback `img.t || img.m`), aspect `aspect.d`, with a sane ultrawide height cap (`max-height: min(640px, 70vh)`) so a 2560 px or dual-screen viewport never turns a hero banner into a 1,100 px wall.
  * Add **phone safe-area insets** (`env(safe-area-inset-bottom)`, `env(safe-area-inset-right)`) to floating formats (`corner-card.js` / `placement-element.js`) and responsive safe padding on overlay text (`sc-headline`, `sc-cta`) so iPhone notches and mobile gesture bars never cover the close button or CTA.
* **Allowed files to edit:**
  * `sdk/src/renderers/placement-element.js`
  * `sdk/src/renderers/hero-carousel.js`
  * `sdk/src/renderers/strip.js`
  * `sdk/src/renderers/corner-card.js`
  * `sdk/src/renderers/format-parts.js`
  * `sdk/src/entry.js` *(pass slot container width into renderers)*
  * `sdk/test/renderers.test.js`
  * `crates/core/src/setup.rs` *(add `"t"` tablet aspect ratio to `aspect_for_format`, e.g. `hero_carousel: { d: "21:9", t: "16:9", m: "4:5" }`, `strip: { d: "8:1", t: "6:1", m: "4:1" }`)*
* **Explicitly OUT of scope:** Minifying `sdk/dist/*` (strictly forbidden by `AGENTS.md` §4); adding `innerHTML` anywhere in `sdk/src/`; adding external JS/CSS frameworks.

## 2. Verbatim Contracts & Signatures

### A. 3-Tier Slot-Width Image & Aspect Selection (`sdk/src/renderers/`)

```js
/// Selects the best creative image URL for the slot's rendered width (not just window.innerWidth,
/// so tablets, split-screen, foldables and narrow sidebars pick the right crop).
export function pickResponsiveImage(img, slotWidth) {
  const w = Number(slotWidth) || 1024;
  const src = img || {};
  if (w < 480) {
    return src.m || src.t || src.d || "";
  }
  if (w < 900) {
    return src.t || src.d || src.m || "";
  }
  return src.d || src.t || src.m || "";
}
```

* Shadow DOM / wrapper CSS in `sdk/src/renderers/placement-element.js`:
  * Set `container-type: inline-size;` on `:host` and `[data-sc-placement]`.
  * Use `@container (max-width: 479px)` → `aspect-ratio: var(--sc-aspect-m)`, `@container (min-width: 480px) and (max-width: 899px)` → `aspect-ratio: var(--sc-aspect-t, var(--sc-aspect-d))`, `@container (min-width: 900px)` → `aspect-ratio: var(--sc-aspect-d); max-height: min(640px, 70vh);`.
  * Add `margin-bottom: env(safe-area-inset-bottom, 0px); margin-right: env(safe-area-inset-right, 0px);` on `.sc-corner` so iOS/Android gesture bars and notches never cover the card or its `×` dismiss button.
  * Ensure `.sc-headline` / `.sc-cta` overlays have `padding-inline: clamp(12px, 4%, 32px)` and `padding-bottom: max(12px, env(safe-area-inset-bottom, 0px))` so text stays inside the safe zone on narrow screens.

### B. Tablet Aspect Ratios (`crates/core/src/setup.rs`)

```rust
pub fn aspect_for_format(format: &str) -> serde_json::Value {
    match format {
        "hero_carousel" => serde_json::json!({ "d": "21:9", "t": "16:9", "m": "4:5" }),
        "strip" => serde_json::json!({ "d": "8:1", "t": "6:1", "m": "4:1" }),
        "skyscraper" => serde_json::json!({ "d": "1:2", "t": "1:2", "m": "1:2" }),
        "honeypot" | "in_grid_sponsored" | "basket_sponsored" | "pdp_sponsored" | "corner_card"
        | "native_tile" => serde_json::json!({ "d": "1:1", "t": "1:1", "m": "1:1" }),
        _ => serde_json::json!({ "d": "16:9", "t": "16:9", "m": "1:1" }),
    }
}
```

## 3. Critical Traps — Do NOT Do These

* **Watch the base SDK gzip budget (`22,528 B`):** `main` is currently at `22,490 B` gzipped (`38 B` headroom). Keep `pickResponsiveImage` in `sdk/src/renderers/safe-dom.js` (or `placement-element.js`), deduplicate `copyNodes` between `hero-carousel.js` and `strip.js` (which saves ~120 B gzip!), and run `npm --prefix sdk run build && npm --prefix sdk test` after every edit to verify `sdkGzipBytes <= 22528` with **zero minification**.
* **Never use `innerHTML`, `outerHTML`, or `insertAdjacentHTML`** in `sdk/src/`.
* **Keep existing `aspect.d` / `aspect.m` tests green:** update any exact-JSON unit tests in `crates/workers/src/publisher.rs` that assert the full `aspect_for_format` JSON to include `"t"`.

## 4. Ordered Implementation Steps with Checkpoints

1. Add `"t"` tablet aspect ratio to `crates/core/src/setup.rs` and update `aspect_for_format` tests in `crates/workers/src/publisher.rs`.
   Checkpoint: `cargo test -p sc-core -p sc-workers`
2. Deduplicate `copyNodes` + add `pickResponsiveImage`, `@container` 3-tier CSS, ultrawide `max-height`, and `env(safe-area-inset-*)` in `sdk/src/renderers/` and `sdk/src/entry.js`.
   Checkpoint: `npm --prefix sdk run build && npm --prefix sdk test`
3. Add unit tests in `sdk/test/renderers.test.js` covering mobile (`360px`), tablet (`768px`), desktop (`1440px`), ultrawide (`2560px`), narrow sidebar on desktop window (`320px` slot on `1440px` window!), and safe-area CSS rules.
4. Run all verification gates:
   ```sh
   npm --prefix sdk run build && npm --prefix sdk test
   cargo fmt --all --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   cargo deny --all-features check
   ```

## 5. Mandatory Test Matrix

| Test Case | Input / Setup | Expected Output / Status |
| :--- | :--- | :--- |
| Tablet tier selection | `slotWidth = 768`, `img: { d, t, m }` | Picks `img.t` and sets `--sc-aspect-t: 16 / 9` |
| Narrow sidebar on desktop | `win.innerWidth = 1440`, `anchor.clientWidth = 320` | Picks `img.m` (container width wins over window width) |
| Legacy 2-variant fallback | `slotWidth = 768`, `img: { d, m }` (no `t`) | Gracefully falls back to `img.d` |
| Safe-area & ultrawide CSS | Render `placement-element.js` & `corner-card.js` | Contains `container-type: inline-size`, `@container`, `env(safe-area-inset-bottom`, and ultrawide `max-height` |
| SDK budget & XSS gate | `npm --prefix sdk run build && npm --prefix sdk test` | Readable unminified bundle `<= 22,528 B` gz, zero `innerHTML`, 100% tests pass |

## 6. Orchestrator Review Checklist

- [ ] `sdk/src/` uses `@container` + slot `clientWidth` (not `win.innerWidth` alone) for mobile/tablet/desktop tiers.
- [ ] `corner-card.js` / `placement-element.js` applies `env(safe-area-inset-bottom)` so phone gesture bars never overlap.
- [ ] `npm --prefix sdk run build && npm --prefix sdk test` exits `0` with `sdkGzipBytes <= 22,528` and zero minification.
- [ ] `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, and `cargo deny --all-features check` all exit `0`.
