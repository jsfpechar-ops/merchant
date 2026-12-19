# Brief `09q` — Shoptet `/api/template-include` 8,192-Char Boot-Config Split & Real OpenAPI Contract

*Paste everything below the line into your implementing AI on a clean branch off `main` (right after [`09p-cloudflare-r2-cdn-storage.md`](09p-cloudflare-r2-cdn-storage.md); supersedes earlier `09d` `/template-include` payload assumptions wherever Shoptet's official reply and OpenAPI contract differ).*

---

## 1. Explicit Scope Boundary

* **Goal:** Replace full inline `SetupDocument` embedding in `crates/shoptet/src/template_include.rs` and `crates/shoptet/src/publisher.rs` with Shoptet support's recommended tiny boot-config JSON (`< 1 KiB`) + Shoptet's real `POST /api/template-include` snippets payload (`common-header`, `common-footer`, optional `order-confirmed`), keeping every location strictly `<= 8,192` characters and isolating live ad changes/kill-switches from Shoptet's unguaranteed HTML template cache.
* **Allowed files to edit:**
  * `crates/shoptet/src/template_include.rs`
  * `crates/shoptet/src/publisher.rs`
  * `crates/shoptet/src/client.rs` *(add `upsert_template_includes` and `delete_template_include`)*
  * `sdk/src/entry.js` *(if present in workspace; support `#sc-boot` loader bootstrap fetching `{cdn_base}/s/{shop_id}.json` while preserving inline `#sc-setup` for tests)*
* **Explicitly OUT of scope:**
  * Do **not** inline campaign candidates, creatives, or product lists inside `/api/template-include`.
  * Do **not** load `sc.js` from our own domain on Shoptet storefronts when an Addon Repository URL (`https://cdn.myshoptet.com/...`) is configured.

## 2. Verbatim Contracts & Signatures

### A. Hard Character Limit & Locations (`crates/shoptet/src/template_include.rs`)

```rust
/// Shoptet hard limit per `/api/template-include` location is 8,192 characters
/// (Unicode scalar count; keep both `.len()` and `.chars().count() <= 8_192`).
pub const MAX_LOCATION_CHARS: usize = 8_192;
pub const LOCATION_HEADER: &str = "common-header";
pub const LOCATION_FOOTER: &str = "common-footer";
pub const LOCATION_ORDER_CONFIRMED: &str = "order-confirmed";
pub const BOOT_SCRIPT_ID: &str = "sc-boot";
```

### B. Shoptet OpenAPI `POST /api/template-include` Payload (`crates/shoptet/src/client.rs`)

```rust
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TemplateSnippet {
    pub location: String, // "common-header" | "common-footer" | "order-confirmed"
    pub html: String,     // Must satisfy html.chars().count() <= 8_192
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct TemplateIncludeRequest {
    pub data: TemplateIncludeData,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct TemplateIncludeData {
    pub snippets: Vec<TemplateSnippet>,
}
```

* `POST https://api.myshoptet.com/api/template-include` with header `Shoptet-Access-Token: <api_token>` and `Content-Type: application/json`.
* When a shop's kill switch is turned on or all placements are removed, either push an empty/minimal boot snippet or call `DELETE https://api.myshoptet.com/api/template-include/common-header` so zero vertical CLS space is reserved on the merchant's pages.

### C. Boot-Config `common-footer` Output (`render_boot_include` in `crates/shoptet/src/template_include.rs`)

Instead of serializing the up-to-256 KiB `SetupDocument` into `common-footer`, render a compact, script-escaped boot block using Shoptet's native template placeholders (`#PROJECT_ID#`, `#LANGUAGE#`, `#TEMPLATE#`) and our EU R2 `cdn_base_url` (`CDN_PUBLIC_BASE_URL` from Brief `09p`), plus an optional external `<script async src="...">` tag when `loader_url` is supplied (note: if `sc.js` is already linked globally by the Addon Repository's `scripts.*.min.js` field, `loader_url` may be `None` so `<script src=...>` is not injected twice):

```html
<script type="application/json" id="sc-boot">{"schema":3,"shop_id":41,"tenant_id":9,"cdn":"https://cdn.merchant.example.eu","setup_url":"https://cdn.merchant.example.eu/s/41.json","version_url":"https://cdn.merchant.example.eu/v/41.json","collector":"https://collector.merchant.example.eu/v1/e","shoptet_project":"#PROJECT_ID#","lang":"#LANGUAGE#","template":"#TEMPLATE#"}</script>
```

* Validate `head_html.chars().count() <= MAX_LOCATION_CHARS` and `body_html.chars().count() <= MAX_LOCATION_CHARS` (fail closed with `anyhow::bail!` before any network call if either exceeds `8_192` chars).
* **Cache-churn optimization in `ShoptetPublisher` (`crates/shoptet/src/publisher.rs`):** Compute a SHA-256 digest of `(head_html, body_html)`. Only call `POST /api/template-include` when the rendered `(head_html, body_html)` hash actually changed (e.g., on initial install, placement added/removed, reserved height changed, or kill-switch toggled). Ordinary campaign edits, price/stock changes, and 1-minute pacing updates only update `/s/{shop_id}.json` + `/v/{shop_id}.json` on Cloudflare R2 + `CloudflarePurger`, bypassing Shoptet's unguaranteed `/template-include` HTML cache.

## 3. Critical Traps — Do NOT Do These

* **Do NOT check `.len()` (UTF-8 bytes) alone without checking `.chars().count() <= 8_192`:** Shoptet enforces an 8,192-character limit per location; keep both byte and char counts `<= 8_192`.
* **Do NOT put `SetupDocument.placements` or product titles inside `common-footer`:** Keeps `common-footer` under ~450 chars and prevents stale ads or delayed kill-switches in Shoptet's HTML cache.
* **Do NOT load `sc.js` from a non-Shoptet CDN on live Shoptet shops:** In production (`!loopback_enabled()`), if `loader_url` is configured for Shoptet, validate that its host is `https://cdn.myshoptet.com/` (or `None` when Addon Repository auto-links `scripts.*.min.js`).
* **Do NOT use `.unwrap()` or `.expect()` outside `#[cfg(test)]`.**

## 4. Ordered Implementation Steps with Checkpoints

1. Add `TemplateSnippet`, `TemplateIncludeRequest`, `TemplateIncludeData`, `upsert_template_includes`, and `delete_template_include` to `crates/shoptet/src/client.rs`.
   Checkpoint: `cargo test -p sc-shoptet`
2. Add `render_boot_include` (preserving `escape_json_for_script` escaping `<`, `>`, `&`, `\u{2028}`, `\u{2029}`) in `crates/shoptet/src/template_include.rs`, enforcing `MAX_LOCATION_CHARS = 8_192` on every snippet.
   Checkpoint: `cargo test -p sc-shoptet`
3. Update `ShoptetPublisher` in `crates/shoptet/src/publisher.rs` to write `/s/{shop_id}.json` + `/v/{shop_id}.json` to R2/CDN on every publish, while pushing `common-header` + `common-footer` to `/api/template-include` only when the snippet hash changes (and clearing/deleting `common-header` on `setup.kill == true`).
   Checkpoint: `cargo test -p sc-shoptet -p sc-workers`
4. Update `sdk/src/entry.js` (if in tree) to read `#sc-boot` (fetching `setup_url` from R2 CDN with a 1,500 ms timeout and non-blocking failure) while keeping inline `#sc-setup` support.
5. Run all four mandatory gates:
   ```sh
   cargo fmt --all --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   cargo deny --all-features check
   ```

## 5. Mandatory Test Matrix

| Test Case | Input / Setup | Expected Output / Status |
| :--- | :--- | :--- |
| Large setup boot split | `render_boot_include` with 50 placements / 200 KB `SetupDocument` | `common-footer` output is `< 600` chars (`<= 8_192`), contains `"setup_url":"https://cdn.merchant.example.eu/s/41.json"`, and contains zero `<` or `</script>` inside the JSON string |
| Oversized `common-header` | `render_boot_include` with pathological placement rules exceeding `8_192` chars in `common-header` | Returns `Err` before any Shoptet API call |
| Snippet-hash deduplication | `ShoptetPublisher::publish` called twice for consecutive pacing updates (`v12 -> v13`) with unchanged placement geometry | Updates `/s/41.json` and `/v/41.json` and purges Cloudflare twice, but calls `POST /api/template-include` only once |
| Kill-switch CLS removal | `ShoptetPublisher::publish` with `setup.kill = true` | Removes/empties `common-header` height reservations so zero blank gap remains on the storefront |

## 6. Orchestrator Review Checklist

- [ ] `POST /api/template-include` request JSON matches `{"data":{"snippets":[{"location":"common-header","html":"..."},{"location":"common-footer","html":"..."}]}}`.
- [ ] Both `common-header` and `common-footer` enforce `.chars().count() <= 8_192`.
- [ ] `common-footer` carries `#sc-boot` config pointing to R2 `/s/{shop_id}.json` rather than inlining full campaign/product payloads.
- [ ] `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, and `cargo deny --all-features check` all exit `0`.
