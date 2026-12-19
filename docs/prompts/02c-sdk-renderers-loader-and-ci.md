# Brief 02c — SDK v1 Part 3: Shadow DOM Renderers (4 Formats), Unminified Build, Size Budget & CI

*Paste everything below the line into your implementing AI on a fresh branch off `main` after `02b` is merged.*

---

You are implementing **PR 3 of 3** for the `merchant` storefront SDK (`sdk/`): the Shadow DOM `<sc-placement>` Web Component, the 4 launch ad formats (+ invisible honeypot), the unminified deterministic build script with a hard 12 KB gzipped budget, and the GitHub Actions `sdk` CI job.

## Read first

1. `AGENTS.md` (§4 Storefront SDK & ad safety, §7 CI conventions).
2. `docs/ARCHITECTURE.md` §4 (4 launch formats, sponsored-product integrity, payment-step exclusion) & §15 Step 2.
3. `docs/AD-SERVING.md` §3 (DSA transparency "Sponsored" + ⓘ advertiser/payer tooltip).
4. `docs/TRAFFIC-QUALITY.md` Part 1 (hashed immutable `sc.<hash>.js` + tiny `sc.js` loader) & Part 2 (`rel="sponsored"`, honeypot).
5. Existing `sdk/src/*` from `02a` and `02b`, plus `.github/workflows/ci.yml`.

## CRITICAL TRAPS — DO NOT DO THESE

- **NEVER use `innerHTML`, `outerHTML`, or `insertAdjacentHTML`** with any merchant/sponsor data (titles, prices, labels, alt text, advertiser names). Build DOM exclusively with `doc.createElement(...)` and `el.textContent = ...`.
- **NEVER minify the output JS.** Shoptet reviews readable, unminified source. `sdk/scripts/build.mjs` must concatenate/emit clean, indented, human-readable JavaScript — NO terser, NO esbuild minify, NO uglify.
- **NEVER accept non-`https:` external links.** Allow ONLY relative paths starting with `/` (and NOT `//`) or `https://...`. Reject `http:`, `javascript:`, `data:`, `vbscript:`.
- **NEVER show a "was" price** unless `product.was_price_compliant === true` AND `product.was_price_formatted` is present (EU Omnibus compliance).
- **NEVER render on payment steps** (paths matching `/checkout`, `/payment`, `/platba`, `/pokladna/krok-3` or when `page_type === "payment"` — PCI DSS v4.0 §6.4.3).

---

## Exact Deliverables

### Step 1: Safe URL & DOM helpers (`sdk/src/renderers/safe-dom.js`)

Export:
- `isSafeHref(href)`: returns `true` only if `typeof href === "string"` and (`/^https:\/\//i.test(href)` || `/^\/(?!\/)/.test(href)`).
- `isSafeImageUrl(url)`: same rule as `isSafeHref` plus rejects `data:` and `svg` data URIs.
- `isPaymentStep(pathname, pageType)`: returns `true` if `pageType === "payment"` or pathname matches payment-step patterns.
- `el(doc, tag, attrs, children)`: creates element via `doc.createElement`, sets safe attributes, sets text via `doc.createTextNode` (NEVER `innerHTML`).

### Step 2: Shadow DOM Web Component & 4 Launch Formats (`sdk/src/renderers/`)

Create `sdk/src/renderers/placement-element.js` defining `<sc-placement>` (attached `ShadowRoot` with `mode: "open"` and CSS custom properties `--sc-font`, `--sc-accent`, `--sc-radius`, `--sc-gap` so it inherits theme look cleanly without CSS leakage):

1. **`hero_carousel` (`sdk/src/renderers/hero-carousel.js`):**
   - Reserves fixed aspect ratio (`aspect-ratio` CSS from `placement.aspect.d` / `.m`) so **CLS = `0.00`**.
   - Slide 0 loads eagerly (`loading="eager"`, `fetchpriority="high"`); subsequent slides load `loading="lazy"`.
   - Visible **Pause / Play** button (`aria-pressed`, keyboard-focusable).
   - Respects `window.matchMedia("(prefers-reduced-motion: reduce)").matches` (disables autoplay automatically).
   - Keyboard navigation (`ArrowLeft`, `ArrowRight`, `Space` to pause/resume) + touch/pointer swipe.
   - Required `alt` attribute on every image; headline/CTA overlay rendered as accessible HTML text.
   - Emits `slide_change` / `pause` interactions cleanly.

2. **`strip` (`sdk/src/renderers/strip.js`):**
   - Responsive leaderboard/promo bar with fixed aspect ratio (`CLS 0.00`), desktop/mobile image selection, `https:` link validation, optional DSA badge when sponsor-paid.

3. **`in_grid_sponsored` (`sdk/src/renderers/sponsored-tile.js`):**
   - Renders our own self-contained product card inside Shadow DOM (never clones theme DOM).
   - Shows image, title, live formatted price (and `was_price_formatted` **ONLY** when `was_price_compliant === true`), in-stock badge.
   - When `sponsor` is present:
     - Adds `rel="sponsored noopener"` on the link.
     - Displays visible **"Sponsored"** label + focusable **ⓘ** button toggling tooltip `"Advertiser: <advertiser> · Paid for by: <paid_by>"`.
   - Clicks decorate link with `#sc=<impression_id>` via `decorateClickHref`.

4. **`basket_sponsored` (reuses `sponsored-tile.js` with `variant = "basket"`):**
   - Compact cart/mini-cart tile with optional "Add to cart" button firing an `add_to_cart` event.

5. **`honeypot` (`sdk/src/renderers/honeypot.js`):**
   - Invisible off-screen placement (`position:absolute;left:-9999px;width:1px;height:1px;overflow:hidden;opacity:0;pointer-events:none;aria-hidden="true"`). Any click/viewable on it emits with `format: "honeypot"`.

### Step 3: SDK Entrypoint (`sdk/src/entry.js`) & Tiny Loader (`sdk/src/loader.js`)

- `sdk/src/entry.js`: wires together `sdk-lifecycle`, `placement` (with `MutationObserver` waiting up to `ANCHOR_WAIT_MS = 3000` for late DOM), `impression`, `outbox` (flush every `10s`, 20 events, `visibilitychange` hidden, `pagehide`), `consent`, `decision`, `viewability`, `ga-bridge`, `traffic` (`consumeLandingConfirmation`), `version-check`, and `<sc-placement>` renderers. Exposes `window.__scBoot(config)` and auto-boots when inline `#sc-setup` JSON or `data-shop-id` is present.
- `sdk/src/loader.js` (~1 KB readable): tiny async loader injected into shop pages (`sc.js`) that appends `<script async src="...sc.<hash>.js">` pointing to the current content-hashed build.

### Step 4: Deterministic Readable Build + Size Budget (`sdk/scripts/build.mjs`)

- Zero external build tools (pure Node `fs`, `crypto`, `zlib`).
- Strips `import`/`export` statements cleanly and wraps all `sdk/src/*.js` modules into a single readable, unminified IIFE (`sdk/dist/sc.<sha256-first-8>.js`), plus `sdk/dist/sc.js` loader pointing to that hashed filename, plus `sdk/dist/manifest.json` (`{ version, sdkFile, sdkBytes, sdkGzipBytes, loaderFile, loaderBytes, loaderGzipBytes }`).
- **Hard budget assertions (exit code 1 on failure):**
  - `sdkGzipBytes <= 12288` (12 KB gzipped)
  - `loaderGzipBytes <= 1536` (1.5 KB gzipped)
  - Assert output contains newlines / indentation (not minified).
- Add `"build": "node scripts/build.mjs"` to `sdk/package.json` and ignore `sdk/dist/` in `.gitignore` (built deterministically in CI).
- Update `carousel/README.md` with a one-line pointer to `sdk/README.md` and write `sdk/README.md`.

### Step 5: Add `sdk` job to `.github/workflows/ci.yml`

Add a fast `sdk` job alongside `rust` and `integration` (do NOT rename `rust`):
```yaml
  sdk:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v7
      - uses: actions/setup-node@v4
        with:
          node-version: "22"
      - name: Run SDK unit tests
        working-directory: sdk
        run: npm test
      - name: Build readable SDK and enforce gzip size budget
        working-directory: sdk
        run: npm run build
```

---

## Mandatory Test Matrix (`sdk/test/`)

1. `safe-dom.test.js`: `isSafeHref("javascript:alert(1)") === false`, `isSafeHref("http://evil.com") === false`, `isSafeHref("//evil.com") === false`, `isSafeHref("https://shop.cz/p") === true`, `isSafeHref("/p/1") === true`; `isPaymentStep("/checkout/payment", "other") === true`.
2. `renderers.test.js` (using a tiny mock Document or DOM stub):
   - XSS payload `<img src=x onerror=alert(1)>` in title is rendered via text node (never parsed as HTML).
   - Sponsor tile sets `rel="sponsored noopener"`, displays `"Sponsored"`, and includes advertiser & payer text.
   - `was_price_formatted` is NOT rendered when `was_price_compliant` is `false` or omitted; rendered ONLY when `true`.
   - Hero carousel renders pause button and disables autoplay when `prefers-reduced-motion` matches.
3. `build.test.js`: `npm run build` succeeds, `manifest.json` reports `sdkGzipBytes <= 12288` and `loaderGzipBytes <= 1536`, and the generated `sc.<hash>.js` parses cleanly with `new Function(code)` (valid JS syntax).

## Verification commands (ALL must pass)

```sh
cd sdk && npm test && npm run build
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Open one PR titled `SDK v1 (part 3/3): Shadow DOM renderers, unminified build, size budget, and CI`. Include the exact raw and gzipped byte counts from `sdk/dist/manifest.json` in the PR description.

---

### Orchestrator Review Checklist

- [ ] `rg "innerHTML|outerHTML|insertAdjacentHTML" sdk/src/` returns **zero** matches.
- [ ] `sdk/dist/sc.<hash>.js` is readable unminified source and ≤ 12,288 bytes gzipped.
- [ ] Paid placements always emit `rel="sponsored"` + DSA advertiser/payer info; `was_price` never renders without `was_price_compliant === true`.
- [ ] Payment steps short-circuit before rendering anything.
- [ ] CI `sdk`, `rust`, and `integration` jobs are all green.
