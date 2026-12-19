# Brief `09c` — Money Currency Scale, Live `sc-creative` Validation, Static CDN Media Delivery & Read-Model Hardening

*Paste everything below the line into your implementing AI on a clean branch off `main` (after `09a` is merged).*

---

## 1. Explicit Scope Boundary

* **Allowed files to edit:**
  * `crates/core/src/money.rs`
  * `crates/creative/src/validate.rs`
  * `crates/api/Cargo.toml` *(add `sc-creative.workspace = true` — already in workspace, zero external crates)*
  * `crates/api/src/config.rs` *(add `cdn_dir` and `cdn_base_url`)*
  * `crates/api/src/media.rs`
  * `crates/api/src/routes/creatives.rs`
  * `crates/api/templates/banner_builder.html`
  * `crates/api/src/lib.rs`
  * `crates/api/src/read_model.rs`
  * `crates/workers/src/publisher.rs` *(delegate duplicate `format_money_minor` to `sc_core::money::format_money_minor` only)*
  * `.env.example`
* **Explicitly out of scope:** Adding new external crates to root `Cargo.toml`; changing `SetupDocument` or `PlatformPublishers` (`09d`–`09e`).

## 2. Verbatim Contracts (Verified Against `main`)

### A. Currency-Scale & `i64::MIN`-Safe Money Helpers (`crates/core/src/money.rs`, `api/src/lib.rs`, `workers/src/publisher.rs`)

* Add to `crates/core/src/money.rs`:
  ```rust
  /// ISO-4217 minor-unit exponent used across formatting and connector price parsers.
  pub fn currency_decimals(currency: &str) -> u8 {
      match currency.trim().to_ascii_uppercase().as_str() {
          "JPY" | "KRW" | "ISK" | "VND" => 0,
          "BHD" | "KWD" | "OMR" => 3,
          _ => 2,
      }
  }
  ```
* Update `sc_core::money::format_money_minor(minor: i64, currency: &str) -> String` to use `let absolute: u64 = minor.unsigned_abs();` and `currency_decimals(currency)` so `i64::MIN` never panics and 0/3-decimal currencies format accurately while keeping 2-decimal output identical (`"1299,00 CZK"`).
* Delegate `sc_api::format_money` (`crates/api/src/lib.rs`) and `sc_workers::publisher::format_money_minor` (`crates/workers/src/publisher.rs`) directly to `sc_core::money::format_money_minor`.

### B. Bounded Header-First Image Decode & Live Upload Wiring (`crates/creative/src/validate.rs`, `crates/api/src/media.rs`, `crates/api/src/routes/creatives.rs`, `banner_builder.html`)

* Unify upload cap and formats across `sc-creative` and `sc-api`:
  * `MAX_UPLOAD_BYTES = 5 * 1024 * 1024` (5 MiB) in both `crates/creative/src/validate.rs` and `crates/api/src/media.rs`.
  * Supported formats: **PNG, JPEG, WebP only** (remove `ImageKind::Gif` from `media.rs` and update `banner_builder.html` `accept="image/png,image/jpeg,image/webp"`).
* In `crates/creative/src/validate.rs` (`validate_upload`):
  * Replace `image::load_from_memory(bytes)` with `image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format()?` configured with `image::Limits`:
    * `limits.max_image_width = Some(MAX_SOURCE_EDGE);` (`8_000`)
    * `limits.max_image_height = Some(MAX_SOURCE_EDGE);` (`8_000`)
    * `limits.max_alloc = Some(128 * 1024 * 1024);` (`128 MiB`)
  * Call `let decoder = reader.into_decoder()?;`, inspect `let (width, height) = decoder.dimensions();`, and enforce `MIN_SOURCE_EDGE` / `MAX_SOURCE_EDGE` **before** calling `image::DynamicImage::from_decoder(decoder)` so decompression bombs are rejected without allocating pixel buffers.
* In `crates/api/src/routes/creatives.rs` (`upload`):
  * Call `sc_creative::validate_upload(&bytes)` **before** storing media or creating the `creatives` DB row! Return `400 Bad Request` / `413 Payload Too Large` on validation error (never auto-approve unvalidated magic-byte-only files).

### C. Static CDN Media Delivery for Storefront Banners (`crates/api/src/config.rs`, `media.rs`, `routes/creatives.rs`, `.env.example`)

* **Why (GAP-44):** Previously `creatives.rs:199-201` stored `"desktop": "/media/{hash}"`, which 404s on merchant storefronts (`shop.cz/media/{hash}`) and fails auth on `sc-api` (`GET /media/{hash}` requires a dashboard cookie, violating `AGENTS.md` §4 *"The storefront never depends on our servers being up"*).
* Add to `AppConfig` (`crates/api/src/config.rs`):
  * `pub cdn_dir: String` (`CDN_DIR`, default `"./data/cdn"`).
  * `pub cdn_base_url: Option<String>` (`CDN_BASE_URL`, trimmed, trailing `/` stripped, validated `https://` when `Some` unless `app_env == "dev"`).
* In `crates/api/src/media.rs`:
  * Add `pub fn mirror_to_cdn(cdn_dir: &Path, hash: &str, kind: ImageKind, bytes: &[u8]) -> anyhow::Result<String>` writing atomically via `sc_core::artifacts::write_atomic(&cdn_dir.join("m").join(format!("{hash}.{}", kind.extension())), bytes)` and returning relative path `format!("/m/{hash}.{}", kind.extension())`.
* In `crates/api/src/routes/creatives.rs` (`upload`):
  * Call `media::mirror_to_cdn(Path::new(&state.config.cdn_dir), &hash, kind, &bytes)`.
  * Compute public storefront asset URL:
    * When `state.config.cdn_base_url` is `Some(base)`: `format!("{base}/m/{hash}.{}", kind.extension())` (absolute `https://...` CDN URL — works on every Shoptet/Shopify/Web-Embed storefront with zero dependency on `sc-api`!).
    * When `cdn_base_url` is `None` (local dev without CDN): fall back to `format!("/media/{hash}")` so local dashboard tests keep working.
  * Store that resolved URL in `asset_urls["desktop"]` and `asset_urls["mobile"]`, while dashboard preview keeps `uploaded_preview: format!("/media/{hash}")`.

### D. Read-Model Shop Ownership, Shop Timezone, Escaped `ILIKE`, UTC Usage Ledger & AI Price Map (`crates/api/src/read_model.rs`, `crates/api/src/lib.rs`)

* In `ApiReadDataSource` (`crates/api/src/read_model.rs`):
  * Add `async fn require_shop_meta(&self, tenant: TenantId, shop_id: i64) -> anyhow::Result<String>` running `SELECT time_zone FROM shops WHERE tenant_id = $1 AND id = $2` inside `begin_tenant_tx` (bailing if `None`).
  * Call `require_shop_meta` in every `ApiReadDataSource` tool method (`overview`, `run_report`, `export_csv`, `list_placements`, `list_campaigns`, `get_campaign`, `catalog`, `recommendations`, `activity_log`, `preview`), and pass the shop's real `time_zone` into `ReportQuery` instead of hardcoded `"Europe/Prague"`.
  * In `catalog()`, escape `\`, `%`, and `_` in the search query and append `ESCAPE '\'` to `ILIKE`.
* In `PgUsageLedger::spend_minor_this_month`: pin month boundary to UTC: `created_at >= (date_trunc('month', NOW() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC')`.
* In `AppState::build_ai` (`crates/api/src/lib.rs`): populate a non-zero default `BTreeMap<String, ModelPrice>` for configured models (configurable or sensible fallback rates in minor units per 1M tokens) so `ai_usage_ledger.cost_minor` is never silently `0`.

## 3. Critical Traps — Do NOT Do These

* **Keep 2-decimal formatting identical** (`"1299,00 CZK"`) so existing tests in `sc-core`, `sc-api`, and `sc-workers` pass untouched.
* **Check `crates/api/tests/dashboard_flow.rs` and `crates/api/src/routes/creatives.rs` tests:** Existing upload tests may upload tiny 16-byte stub PNGs that fail `MIN_SOURCE_EDGE` in `sc-creative`. Update test fixtures in `crates/api` to use valid minimal PNG bytes meeting `MIN_SOURCE_EDGE` (e.g. a real in-memory PNG encoded via `image` or valid dimensions) rather than weakening `validate_upload`.
* **No `sqlx::query!` macros and no `.unwrap()` / `.expect()` outside `#[cfg(test)]`.**

## 4. Ordered Implementation Steps with Checkpoints

1. Add `currency_decimals` and `unsigned_abs()` in `crates/core/src/money.rs`, and deduplicate `sc-api` and `sc-workers`.
   Checkpoint: `cargo test -p sc-core -p sc-api -p sc-workers`
2. Upgrade `crates/creative/src/validate.rs` to bounded `ImageReader` + `Limits` + 5 MiB cap; wire `sc-creative` and `mirror_to_cdn` into `crates/api` (`Cargo.toml`, `config.rs`, `media.rs`, `routes/creatives.rs`, `banner_builder.html`).
   Checkpoint: `cargo test -p sc-creative -p sc-api`
3. Harden `crates/api/src/read_model.rs` and `AppState::build_ai` in `crates/api/src/lib.rs`; document `CDN_DIR` / `CDN_BASE_URL` in `.env.example`.
4. Run all four verification gates:
   ```sh
   cargo fmt --all --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   cargo deny --all-features check
   ```

## 5. Mandatory Test Matrix

| Test Case | Input / Setup | Expected Output / Status |
| :--- | :--- | :--- |
| `i64::MIN` & ISO-4217 decimals | `format_money_minor(i64::MIN, "CZK")`; `currency_decimals("JPY")`, `"CZK"`, `"KWD"` | No panic; returns `0`, `2`, `3` respectively |
| PNG decompression bomb | Minimal PNG header claiming `20000x20000` passed to `validate_upload` and `POST /creatives/upload` | Rejected with `TooBig` / `400` before pixel allocation |
| GIF rejected everywhere | GIF bytes posted to `POST /creatives/upload` | Rejected (`400 Bad Request`) |
| Static CDN media URL | `CDN_BASE_URL=https://cdn.merchant.example.eu` + valid PNG upload | File written at `{cdn_dir}/m/{hash}.png` and `asset_urls.desktop == "https://cdn.merchant.example.eu/m/{hash}.png"` |
| Unowned shop in `ApiReadDataSource` | `call(TenantId(1), 99999, "get_shop_overview", ...)` | Returns `Err` (`shop 99999 not found`) |
| Escaped `ILIKE` | Search catalog for `"100%_off"` | `%` and `_` treated as literals, not wildcards |

## 6. Orchestrator Review Checklist

- [ ] `git grep -n "\.abs()" crates/core/src/money.rs crates/api/src/lib.rs crates/workers/src/publisher.rs` returns **0 matches**.
- [ ] `git grep -n "load_from_memory" crates/creative/` returns **0 matches**.
- [ ] `crates/api/src/routes/creatives.rs` calls `sc_creative::validate_upload` and `media::mirror_to_cdn`.
- [ ] `crates/api/src/read_model.rs` checks `require_shop_meta` and has **0 hardcoded `"Europe/Prague"`** strings.
- [ ] All four verification commands (`fmt`, `clippy`, `test`, `deny`) pass with exit code `0`.
