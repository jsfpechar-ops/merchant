# Brief `11d` — Client Automation Signal Wire (`01d`: `HEADLESS_SIGNAL`) & Full 11-Template Shoptet E2E Matrix

*Paste everything below the line into your implementing AI on a clean branch off `main` (can run in parallel with `11a`, `11b`, `11c`, `11e`, `11f`).*

---

## 1. Explicit Scope Boundary

* **Goal:** Close the final two technical quality & Shoptet QA items:
  1. **Wire `01d` (`HEADLESS_SIGNAL` client automation bitmask):** Add an additive, backwards-compatible `#[serde(default)] pub client_signals: u32` field on `IncomingEvent` (`crates/core/src/event.rs`), emit it from the SDK using `collectAutomationSignals(win, doc)` (already built in `sdk/src/traffic.js`), and label `ivt_flags::HEADLESS_SIGNAL` in `crates/collector/src/ivt.rs` (label-only, never drops).
  2. **Expand Playwright E2E coverage to all 11 Shoptet 3rd-generation templates** (`step`, `classic`, `techno`, `waltz`, `tango`, `samba`, `disco`, `soul`, `rock`, `pop`, `echo`) × desktop (`1440×900`) and mobile (`390×844`) so every preset in `crates/shoptet/presets/templates.json` is verified in CI for anchor mount and **CLS `0.00`**.
* **Allowed files to edit:**
  * `crates/core/src/event.rs` *(add `client_signals` bitmask constants + `#[serde(default)] pub client_signals: u32` on `IncomingEvent`)*
  * `crates/collector/src/ivt.rs` *(add `client_signals: u32` parameter or helper to `IvtClassifier::classify` that sets `ivt_flags::HEADLESS_SIGNAL` when `webdriver` bit is set, or `zero_viewport` + `hidden_at_render` both set; keep `traffic_class = TrafficClass::Givt` for `webdriver`, `Suspect` for viewport/hidden-only)*
  * `crates/collector/src/http.rs` *(pass `incoming.client_signals` into `classify`)*
  * `sdk/src/traffic.js` *(export `encodeAutomationSignals(win, doc) -> number` bitmask)*
  * `sdk/src/entry.js` *(attach `client_signals` to emitted events when non-zero — staying strictly within the `22,528 B` unminified gzip budget!)*
  * `sdk/test/traffic.test.js` *(unit tests for `encodeAutomationSignals`)*
  * `e2e/fixtures/` *(add lightweight structural fixtures for the 8 uncovered Shoptet 3rd-gen templates: `waltz`, `tango`, `samba`, `disco`, `soul`, `rock`, `pop`, `echo`, or a parameterized template-fixture route in `e2e/support/server.mjs` that loads `crates/shoptet/presets/templates.json` directly so presets and E2E can never drift!)*
  * `e2e/support/server.mjs` *(serve all 11 Shoptet template home fixtures with their exact CSS reservations & structural anchors)*
  * `e2e/tests/templates-matrix.spec.mjs` *(new Playwright spec testing all 11 templates × desktop + mobile for mount + CLS `0.00`)*
* **Explicitly OUT of scope:** Do **not** transmit automation signals via custom HTTP headers (`sendBeacon` cannot send them and `fetch` would trigger CORS preflights). Do **not** minify `sdk/dist/*` (`AGENTS.md` §4). Do **not** drop events flagged with `HEADLESS_SIGNAL` (`AGENTS.md` §4: label invalid traffic, never drop it).

## 2. Verbatim Contracts & Signatures

### A. `client_signals` Bitmask (`crates/core/src/event.rs` & `sdk/src/traffic.js`)

```rust
/// Bitmask sent by the storefront SDK in `IncomingEvent.client_signals` (`01d`).
pub mod client_signals {
    pub const NONE: u32 = 0;
    pub const WEBDRIVER: u32 = 1 << 0;
    pub const ZERO_VIEWPORT: u32 = 1 << 1;
    pub const HIDDEN_AT_RENDER: u32 = 1 << 2;
}
```

* Add to `IncomingEvent` (`crates/core/src/event.rs`, preserving `#[serde(deny_unknown_fields)]`):
  ```rust
  #[serde(default)]
  pub client_signals: u32,
  ```
  Legacy SDK clients that omit `client_signals` deserialize cleanly to `0`.
* Classification rule in `crates/collector/src/ivt.rs`:
  - `(client_signals & client_signals::WEBDRIVER) != 0` → set `ivt_flags::HEADLESS_SIGNAL` and escalate to `TrafficClass::Givt` (deterministic automation signal).
  - `(client_signals & (client_signals::ZERO_VIEWPORT | client_signals::HIDDEN_AT_RENDER)) == (client_signals::ZERO_VIEWPORT | client_signals::HIDDEN_AT_RENDER)` → set `ivt_flags::HEADLESS_SIGNAL` and escalate at least to `TrafficClass::Suspect` (do not downgrade existing `Givt`).
  - Single `HIDDEN_AT_RENDER` alone (e.g. normal background tab opened by a real shopper) MUST **not** mark the shopper as GIVT/Suspect!

### B. SDK Encoder (`sdk/src/traffic.js`)

```js
export function encodeAutomationSignals(win, doc) {
  const s = collectAutomationSignals(win, doc);
  return (s.webdriver ? 1 : 0) | (s.zeroViewport ? 2 : 0) | (s.hiddenAtRender ? 4 : 0);
}
```

### C. All 11 Shoptet 3rd-Gen Templates (`e2e/tests/templates-matrix.spec.mjs`)

Read template keys directly from `crates/shoptet/presets/templates.json`:
`["step", "classic", "techno", "waltz", "tango", "samba", "disco", "soul", "rock", "pop", "echo"]`.
For every template × viewport (`desktop 1440×900`, `mobile 390×844`):
1. Render structural DOM matching that template's home `hero_carousel` anchor selector and `<style id="sc-cls">` reservation from `templates.json`.
2. Assert `[data-sc-placement="1"] .sc-hero` mounts cleanly with `img[alt]` and `https:` / relative `src`.
3. Assert `expectNoLayoutShift(page)` (`CLS === 0.00`).

## 3. Critical Traps — Do NOT Do These

* **BASE SDK GZIP BUDGET IS AT `22,526 / 22,528 B` (ONLY 2 BYTES HEADROOM ON `main`!):**
  - `sdk/dist/sc.<hash>.js` MUST stay `<= 22,528 B` gzipped and **unminified** (`AGENTS.md` §4, ADR-0004).
  - Put `encodeAutomationSignals` in `sdk/src/traffic.js` (check whether `traffic.js` bundles into `sc.core` or base `sc.<hash>.js` in `sdk/scripts/build.mjs`!) and, if `sdkGzipBytes > 22528`, trim verbose redundant inline comments or duplicate tiny helpers in `sdk/src/entry.js` without reducing code readability or changing behavior. Run `npm --prefix sdk run build && npm --prefix sdk test` after every SDK edit!
* **NEVER mark background-tab shoppers (`HIDDEN_AT_RENDER` alone) as IVT:** Real shoppers open product links in background tabs all the time.
* **Do NOT use `innerHTML`, `outerHTML`, or `insertAdjacentHTML`** anywhere in `sdk/src/`.
* **Do NOT use `.unwrap()` or `.expect()` outside `#[cfg(test)]`.**

## 4. Ordered Implementation Steps with Checkpoints

1. Add `client_signals` module & `#[serde(default)] pub client_signals: u32` to `crates/core/src/event.rs`, and wire `HEADLESS_SIGNAL` labelling in `crates/collector/src/ivt.rs` + `http.rs`.
   Checkpoint: `cargo test -p sc-core -p sc-collector`
2. Add `encodeAutomationSignals` in `sdk/src/traffic.js`, attach `client_signals` when non-zero in `sdk/src/entry.js`, and add tests in `sdk/test/traffic.test.js`.
   Checkpoint: `npm --prefix sdk run build && npm --prefix sdk test` (confirm `sdkGzipBytes <= 22528`!)
3. Add the 11-template Shoptet fixture route in `e2e/support/server.mjs` and `e2e/tests/templates-matrix.spec.mjs`, reading presets directly from `crates/shoptet/presets/templates.json`.
   Checkpoint: `npm --prefix e2e test` (or `npx --prefix e2e playwright test`)
4. Run all mandatory verification gates:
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
| Backwards-compatible wire schema | Existing JSON event payload omitting `client_signals` | Deserializes with `client_signals == 0`, zero errors |
| WebDriver bitmask (`01d`) | `client_signals = 1` (`WEBDRIVER`) with normal Chrome UA | Event accepted (not dropped), labelled `ivt_flags::HEADLESS_SIGNAL` and `TrafficClass::Givt` |
| Zero viewport + hidden (`01d`) | `client_signals = 6` (`ZERO_VIEWPORT \| HIDDEN_AT_RENDER`) | Event accepted, labelled `ivt_flags::HEADLESS_SIGNAL` and `TrafficClass::Suspect` |
| Background tab alone | `client_signals = 4` (`HIDDEN_AT_RENDER` only) | `ivt_flags::NONE`, `TrafficClass::Valid` (no false positive on real shoppers) |
| SDK gzip budget & XSS gate | `npm --prefix sdk run build && npm --prefix sdk test` | `sdkGzipBytes <= 22,528`, readable unminified JS, zero `innerHTML` |
| All 11 Shoptet templates E2E | Playwright desktop + mobile across all 11 keys in `templates.json` | All 22 template×viewport runs mount `.sc-hero` with `CLS === 0.00` |

## 6. Orchestrator Review Checklist

- [ ] `npm --prefix sdk run build` reports `sdkGzipBytes <= 22528` with unminified source.
- [ ] `HIDDEN_AT_RENDER` alone does NOT flag `HEADLESS_SIGNAL` or `Givt`/`Suspect`.
- [ ] `e2e/tests/templates-matrix.spec.mjs` covers all 11 templates from `crates/shoptet/presets/templates.json`.
- [ ] `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, and `cargo deny --all-features check` all exit `0`.
