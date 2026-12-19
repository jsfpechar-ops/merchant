# Brief `09e` — Wire Platform Publishers, Compiler Targeting/Copy/Rollback, Poison-Publish Cap & Web-Embed SSRF/XML Safety

*Paste everything below the line into your implementing AI on a clean branch off `main` (after `09b` and `09d` are merged).*

---

## 1. Explicit Scope Boundary

* **Allowed files to edit:**
  * `crates/workers/src/publisher.rs`
  * `crates/workers/src/outbox.rs`
  * `crates/workers/src/catalog_drift.rs`
  * `crates/workers/src/main.rs`
  * `crates/web-embed/src/feed.rs`
* **Explicitly out of scope:** `crates/shoptet`, `crates/shopify`, `crates/web-embed/src/{orders,publisher}.rs`, `sdk/` (SDK consumption of `targeting` and `headline`/`cta`/`title` is handled in `09f`).

## 2. Verbatim Contracts (Verified Against `main`)

### A. Setup Compiler Targeting, Creative Copy, Format-Accurate Aspect & Atomic Write Dedup (`crates/workers/src/publisher.rs`)

* Add `pub targeting: Value` to `Candidate` (default `json!({})` in test fixtures) and `targeting: Value` to `LiveLineItemRow`. Select `li.targeting` in `load_bundle` and emit `"targeting": candidate.targeting` on every compiled candidate JSON object.
* In `creative_entry`:
  * Emit `"headline": creative.asset_urls.get("headline").and_then(Value::as_str).unwrap_or_default()`,
  * Emit `"cta": creative.asset_urls.get("cta").and_then(Value::as_str).unwrap_or_default()`,
  * Emit `"title": creative.asset_urls.get("headline").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(&creative.alt_text)` (so `corner-card.js` and `thank-you-offer.js`, which read `creative.title`, render the real headline instead of `"Offer"`).
* Replace hardcoded `"aspect": { "d": "21:9", "m": "4:5" }` with:
  ```rust
  pub fn aspect_for_format(format: &str) -> Value {
      match format {
          "hero_carousel" => json!({ "d": "21:9", "m": "4:5" }),
          "strip" => json!({ "d": "8:1", "m": "4:1" }),
          "skyscraper" => json!({ "d": "1:2", "m": "1:2" }),
          "honeypot" | "in_grid_sponsored" | "basket_sponsored" | "pdp_sponsored"
          | "corner_card" | "native_tile" => json!({ "d": "1:1", "m": "1:1" }),
          _ => json!({ "d": "16:9", "m": "1:1" }),
      }
  }
  ```
* Deduplicate `LocalFileCdnTarget::write_atomic` by calling `sc_core::artifacts::write_atomic(path, bytes)`.

### B. Version Non-Regression, Persisted `publishes.setup_json` & Rollback Snapshot Restore (`crates/workers/src/publisher.rs`)

* In `LocalFileCdnTarget::put_setup`: read existing `self.version_path(shop_id)` if present; if existing `version > incoming_version`, return `Err(...)` refusing to overwrite a newer version.
* In `load_publish`: also select `setup_json` from `publishes`.
  * When `publish.setup_json.get("placements").and_then(Value::as_array).is_some()` (a rollback snapshot written by `rollback_and_republish` in `09b`), clone that snapshot and stamp the new `version`, `published_at`, `valid_until`, `server_time`, and current `bundle.kill_switch` onto it rather than recompiling current DB tables.
  * On normal compiles, after `validate_setup` succeeds, persist the compiled `document` via `sc_db::repos::publishes::save_compiled_setup(pool, tenant_id, publish_id, &document).await?` before transitioning to `Live`.

### C. Wire `PlatformPublishers` into `run_publish_consumer` & Add Poison-Publish Circuit Breaker (`publisher.rs`, `outbox.rs`, `catalog_drift.rs`, `main.rs`)

* In `load_bundle` (`publisher.rs`): also load `platform` from `shops` (alongside `external_id`, `kill_switch`, `time_zone`, `currency`).
* Add `pub async fn compile_and_publish_with_platforms(pool: &PgPool, cdn: &dyn CdnTarget, publishers: Option<&PlatformPublishers>, tenant_id: TenantId, publish_id: i64) -> anyhow::Result<PublishOutcome>`, keeping the existing 4-arg `compile_and_publish` delegating with `None` so all existing tests compile untouched.
  * When `publishers` is `Some(publishers)`: deserialize the validated compiled `document` into `sc_core::setup::SetupDocument` (all 13 keys preserved by `09d`!) and invoke `publishers.for_platform(platform).publish(&shop, &setup_doc).await` (running Shoptet `/template-include` + Cloudflare purge / Web-Embed 3-gate publish + purge).
* Remove the unused `_publishers` parameter from `run_catalog_drift_loop` (`crates/workers/src/catalog_drift.rs`) and pass `Arc::clone(&publishers)` into `outbox::run_publish_consumer` in `crates/workers/src/main.rs`.
* In `crates/workers/src/outbox.rs`:
  * Set `max_deliver: 5` on `pull::Config` in `run_publish_consumer`.
  * When `handle_publish_message` returns `Err`: inspect `message.info().map(|i| i.delivered).unwrap_or(1)`. If the payload is unparseable JSON OR `delivered >= 5`, terminate with `message.ack_with(jetstream::AckKind::Term).await` (and if `tenant_id` + `publish_id` parsed cleanly, mark the non-terminal publish `PublishEvent::Fail` in Postgres so the dashboard shows `failed` instead of stuck `requested`). Otherwise `AckKind::Nak(Some(Duration::from_secs(2)))`.
  * In `dispatch_outbox_once`: pipeline NATS publish acks concurrently via `futures::future::join_all` (`futures` is already in `crates/workers/Cargo.toml`).

### D. Web-Embed DNS-Pinning SSRF Defense, Bounded `ItemSplitter` & Per-Item Resilience (`crates/web-embed/src/feed.rs`)

* Reuse `sc_core::net::is_forbidden_feed_ip` (`09d`): in `WebEmbedFeedSync::sync`, resolve `host:port` once via `tokio::net::lookup_host`, reject any forbidden IP (unless `WEB_EMBED_ALLOW_LOOPBACK=1`), and build the fetch client with `.redirect(reqwest::redirect::Policy::none()).resolve(host, pinned_addr)` (zero DNS-rebinding TOCTOU).
* Enforce `pub const MAX_ITEM_FRAGMENT_BYTES: usize = 256 * 1024;` and XML tag-boundary checks (`>`, whitespace, `/`) after `<item`, `<entry`, and `<shopitem` in `ItemSplitter` (keep `ItemSplitter::push` intact for existing unit tests; add `pub fn try_push(&mut self, chunk: &[u8]) -> anyhow::Result<Vec<Vec<u8>>>` and use `try_push` in `sync`).
* In `WebEmbedFeedSync::sync`: catch per-item `parse_item(&fragment)` errors, log `tracing::warn!`, and `continue` so 1 malformed SKU never aborts a full shop sync (keep `parse_item` itself returning `Err` on `http://` / `javascript:` URLs so existing unit tests stay green).

## 3. Critical Traps — Do NOT Do These

* **Ensure `09d` is merged first:** `SetupDocument` must already carry all 13 keys (`shop`, `tenant_id`, `consent`, `collector`, `sponsored_products`) before `compile_and_publish_with_platforms` deserializes `document` into `SetupDocument`.
* **Do NOT change the signature of 4-arg `compile_and_publish`:** `crates/workers/tests/*` calls it directly.
* **Do NOT alter `parse_item`'s error behavior on plain `http://`:** only `WebEmbedFeedSync::sync` skips erred items.
* **No `sqlx::query!` macros and no `.unwrap()` / `.expect()` outside `#[cfg(test)]`.**

## 4. Ordered Implementation Steps with Checkpoints

1. Update `crates/workers/src/publisher.rs` (`targeting`, `headline`/`cta`/`title`, `aspect_for_format`, `write_atomic` dedup, version non-regression, `save_compiled_setup` / rollback snapshot, `compile_and_publish_with_platforms`).
   Checkpoint: `cargo test -p sc-workers publisher::tests`
2. Update `crates/workers/src/{outbox,catalog_drift,main}.rs` (wire `PlatformPublishers`, `max_deliver: 5` + `AckKind::Term`, pipelined outbox acks).
   Checkpoint: `cargo test -p sc-workers`
3. Update `crates/web-embed/src/feed.rs` (DNS-pinning SSRF guard, bounded `try_push` `ItemSplitter`, per-item skip).
   Checkpoint: `cargo test -p sc-web-embed`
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
| Targeting & copy compiled | Candidate with `targeting: {"page_type":"category"}` and creative `headline`/`cta` | Compiled JSON carries `targeting`, `headline`, `cta`, and `title` |
| Format aspect ratios | `strip` vs `skyscraper` vs `hero_carousel` placement | `8:1`/`4:1`, `1:2`/`1:2`, `21:9`/`4:5` |
| CDN version non-regression | Push v5 to `LocalFileCdnTarget`, then attempt v4 | v4 returns `Err`; v5 remains on disk |
| Rollback snapshot restore | Publish row carrying prior compiled `setup_json` with `placements` | Compiler stamps new `version`/`valid_until` onto prior snapshot instead of recompiling |
| Poison NATS payload | `b"not-json"` delivered to `run_publish_consumer` | Terminated (`AckKind::Term`), zero infinite `Nak` loop |
| Web-Embed SSRF & 256 KiB cap | Feed resolving to `169.254.169.254` / `300 KiB` unclosed `<item>` | Both rejected with `Err` |
| Web-Embed 1 bad SKU | XML feed with 1 `http://` item + 2 valid `https://` items | Sync succeeds and upserts the 2 valid items |

## 6. Orchestrator Review Checklist

- [ ] `_publishers` unused parameter is gone from `run_catalog_drift_loop` and `publishers` is invoked in `run_publish_consumer`.
- [ ] `publishes.setup_json` is persisted via `save_compiled_setup` before transitioning to `Live`.
- [ ] `run_publish_consumer` sets `max_deliver: 5` and terminates poison payloads via `AckKind::Term`.
- [ ] `WebEmbedFeedSync` pins validated IPs via `.resolve(...)` and sets `redirect::Policy::none()`.
- [ ] All four verification commands (`fmt`, `clippy`, `test`, `deny`) pass with exit code `0`.
