# Brief `04e` — Shoptet `/template-include` Payload, 3rd-Gen Template Presets & Cloudflare Purge

*Paste everything below the line into your implementing AI on a clean branch off `main` after `04d` is merged.*

---

## 1. Explicit Scope Boundary

* **Files to create or edit**
  * `crates/shoptet/presets/templates.json` (versioned preset anchor table for all 11 Shoptet 3rd-generation templates × 4 page types × desktop/mobile)
  * `crates/shoptet/src/presets.rs` (loader, validator, and lookup API for Shoptet template presets)
  * `crates/shoptet/src/template_include.rs` (renders the exact Shoptet `/template-include` payload: `<style>` CLS-0.00 reservations + `<script type="application/json" id="sc-setup">` + async `<script src=".../sc.js">` loader tag)
  * `crates/shoptet/src/purge.rs` (Cloudflare cache purge client by exact URL and/or `Cache-Tag` with explicit timeouts, clean no-op when `CLOUDFLARE_ZONE_ID` / `CLOUDFLARE_API_TOKEN` are unset)
  * `crates/shoptet/src/publisher.rs` and `crates/shoptet/src/lib.rs` (wire template-include HTML rendering, read-back verification of `/s/{shop}.json` before advancing `/v/{shop}.json`, and Cloudflare purge into `ShoptetPublisher`)
  * `docs/shoptet-review.md` (Shoptet addon review readiness document: every API endpoint, call frequency, CDN URLs, unminified JS policy, and CLS/Lighthouse guarantees)
  * `.env.example` (document `CLOUDFLARE_ZONE_ID`, `CLOUDFLARE_API_TOKEN`, `CDN_PUBLIC_BASE_URL`, `SHOPTET_CDN_LOADER_URL`)
* **Explicitly out of scope**
  * New Postgres or ClickHouse migrations.
  * Storefront JS changes in `sdk/` (the existing `sc.js` loader & `#sc-setup` parser already support this contract).
  * Order attribution (`04f`) and Playwright E2E harness (`04g`).

## 2. Verbatim Contracts (Verified Against `main`)

### A. Shoptet 3rd-Generation Template Preset Table (`crates/shoptet/presets/templates.json` + `presets.rs`)

Must cover all **11** current Shoptet 3rd-gen templates: `step`, `classic`, `techno`, `waltz`, `tango`, `samba`, `disco`, `soul`, `rock`, `pop`, `echo`, each with safe CSS anchor selectors for all **4** non-payment page types (`home`, `category`, `product`, `cart`) and both `desktop` and `mobile` viewports:

```rust
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct AnchorRule {
    pub selector: String,
    pub insert_position: InsertPosition, // BeforeBegin | AfterBegin | BeforeEnd | AfterEnd
    pub min_height_desktop_px: u16,
    pub min_height_mobile_px: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InsertPosition {
    BeforeBegin,
    AfterBegin,
    BeforeEnd,
    AfterEnd,
}

pub const SUPPORTED_TEMPLATES: &[&str] = &[
    "step", "classic", "techno", "waltz", "tango",
    "samba", "disco", "soul", "rock", "pop", "echo",
];

/// Resolves `(template_name, page_type, format)` to a safe CSS anchor rule.
/// Payment/checkout page types always return `None` (PCI DSS v4.0 §6.4.3 / §11.6.1).
pub fn resolve_preset(
    template: &str,
    page_type: &str,
    format: &str,
) -> Option<&'static AnchorRule>;
```

* **Safety invariants:**
  * Never match or include any checkout/payment page type (`checkout`, `payment`, `order_step_*`).
  * `min_height_desktop_px` and `min_height_mobile_px` must be `> 0` for every non-collapsed visible format so `<style>` reserves exact vertical space before JS runs (**CLS = `0.00`**).
  * Validate preset JSON at compile/test time (`include_str!("../presets/templates.json")`) so missing templates or empty selectors fail `cargo test -p sc-shoptet`.

### B. `/template-include` HTML Payload Renderer (`crates/shoptet/src/template_include.rs`)

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateIncludePayload {
    /// Minimal `<style>` block injected into `<head>` reserving exact placement height (CLS 0.00).
    pub head_html: String,
    /// Inline `<script type="application/json" id="sc-setup">` + async `<script src=".../sc.js">`.
    pub body_html: String,
}

pub fn render_template_include(
    setup: &sc_core::setup::SetupDocument,
    template_name: Option<&str>,
    loader_url: &str,
) -> anyhow::Result<TemplateIncludePayload>;
```

* **Strict escaping & safety rules:**
  1. `loader_url` **must** be `https://` (`sc_core::ad_rules::validate_safe_href` + `starts_with("https://")`).
  2. JSON embedded inside `<script type="application/json" id="sc-setup">...</script>` **must** escape `<`, `>`, `&`, `\u2028`, and `\u2029` (e.g. `<` → `\u003c`, `>` → `\u003e`, `&` → `\u0026`) so no product title containing `</script>` can ever break out of the script tag (XSS prevention).
  3. **Zero merchant-authored HTML or JS** may ever appear in `head_html` or `body_html`.
  4. When `setup.kill == true`, `head_html` emits `""` (reserves zero height so collapsed placements leave no blank space) while `body_html` still ships the valid kill JSON so cached tabs turn off immediately.

### C. Publish Read-Back Verification & Cloudflare Purge (`crates/shoptet/src/purge.rs` & `publisher.rs`)

Per `docs/RUNTIME-PROTOCOL.md` §5.3 & `docs/TRAFFIC-QUALITY.md` Part 1:

1. Write `/s/{shop}.json` atomically (`tmp` + rename).
2. **Verify `/s/{shop}.json` is readable and parses back with `document.version == setup.version`** *before* advancing `/v/{shop}.json` (invariant: `/v/{shop}.json` never points to a missing or older setup file).
3. Write `/v/{shop}.json` atomically.
4. Push `TemplateIncludePayload` to Shoptet `/template-include` when configured (explicit connect timeout `3s`, request timeout `5s`).
5. Trigger `CloudflarePurger::purge_shop(shop_id)` purging exact URLs (`{cdn_base}/s/{shop_id}.json`, `{cdn_base}/v/{shop_id}.json`) and cache tag `shop-{shop_id}` via `POST https://api.cloudflare.com/client/v4/zones/{zone_id}/purge_cache` with Bearer auth (`CLOUDFLARE_API_TOKEN`) and `3s` connect / `5s` request timeouts. When `CLOUDFLARE_ZONE_ID` is unset (dev/CI), log `tracing::debug!` and succeed as a no-op.

### D. Shoptet Review Readiness Document (`docs/shoptet-review.md`)

Document concisely:
* Complete table of Shoptet API endpoints called, HTTP methods, triggers, and max request frequency per shop (confirming compliance with Shoptet rate limits and zero-cost XML feed strategy).
* Confirmation of unminified readable `sc.js` on Shoptet CDN, zero payment-step injection, CLS `0.00` CSS reservation, and EU Omnibus price rule.

## 3. Critical Traps — Do NOT Do These

* **Do NOT embed raw `serde_json::to_string` inside `<script>` without escaping `</script>` (`<` → `\u003c`).**
* **Do NOT advance `/v/{shop}.json` before verifying `/s/{shop}.json` exists and matches `setup.version`.**
* **Do NOT emit CSS height reservations when `setup.kill == true`.**
* **Do NOT log `CLOUDFLARE_API_TOKEN` or send it over non-`https://` URLs.**
* **Do NOT use `.unwrap()`, `.expect()`, `panic!()`, or `todo!()` outside `#[cfg(test)]`.**

## 4. Ordered Implementation Steps With Checkpoints

1. **Template Preset Table (`crates/shoptet/presets/templates.json` + `src/presets.rs`):** Define and validate all 11 Shoptet 3rd-gen templates × 4 page types × 4 launch formats, with unit tests verifying 100% coverage and payment-page rejection.
   * *Checkpoint:* `cargo test -p sc-shoptet`
2. **Template-Include Renderer (`crates/shoptet/src/template_include.rs`):** Implement `render_template_include` with strict `<script>` JSON escaping, CLS `<style>` rules, kill-switch collapse, and `https://`-only loader validation.
   * *Checkpoint:* `cargo test -p sc-shoptet`
3. **Cloudflare Purger, Read-Back Verification & Review Doc (`purge.rs`, `publisher.rs`, `docs/shoptet-review.md`, `.env.example`):** Wire read-back verification and Cloudflare purge into `ShoptetPublisher`, add loopback HTTP tests for purge + template-include, and write `docs/shoptet-review.md`.
   * *Checkpoint:* `cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace && cargo deny --all-features check`

## 5. Mandatory Test Matrix

| Test Case | Input | Expected Output / Side Effect |
| :--- | :--- | :--- |
| **All 11 Shoptet templates resolve** | Every `(template, page_type)` in `SUPPORTED_TEMPLATES × [home, category, product, cart]` | `resolve_preset` returns `Some(rule)` with non-empty selector and `min_height_*_px > 0` |
| **Checkout/payment pages rejected** | `resolve_preset("step", "checkout", "hero_carousel")` and `"payment"` | Returns `None` |
| **`</script>` XSS escaping** | Setup placement title contains `</script><img src=x onerror=alert(1)>` | `body_html` contains `\u003c/script\u003e` and **zero** raw `</script>` inside the JSON block |
| **Kill switch collapses CSS reservation** | `setup.kill = true` | `head_html` is empty (`""`); `body_html` still carries `"kill":true` |
| **Non-HTTPS loader URL rejected** | `render_template_include(&setup, Some("step"), "http://cdn.example/sc.js")` | Returns `Err` |
| **Version file gated on setup read-back** | `ShoptetPublisher::publish` writes `/s/{shop}.json` then verifies version match | `/v/{shop}.json` matches `setup.version`; mocked Cloudflare purge receives exact URLs + `tags: ["shop-{id}"]` |

## 6. Orchestrator Review Checklist

- [ ] `crates/shoptet/presets/templates.json` covers all 11 templates (`step`, `classic`, `techno`, `waltz`, `tango`, `samba`, `disco`, `soul`, `rock`, `pop`, `echo`) and excludes checkout/payment pages.
- [ ] `render_template_include` escapes `<`, `>`, `&` inside `<script type="application/json" id="sc-setup">`.
- [ ] `ShoptetPublisher::publish` verifies `/s/{shop}.json` version before writing `/v/{shop}.json`.
- [ ] `git grep -nE "\.unwrap\(\)|\.expect\(|panic!\(|todo!\(" crates/shoptet/src` returns **0 matches** outside `#[cfg(test)]`.
- [ ] `docs/shoptet-review.md` exists and lists every Shoptet API endpoint and frequency.
- [ ] All four checks (`fmt`, `clippy`, `test`, `deny`) pass.
