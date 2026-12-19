# Brief `09p` — Cloudflare R2 Object Storage & Public CDN Hosting for Banners (`/m/*`) and Setup Artifacts (`/s/*`, `/v/*`)

*Paste everything below the line into your implementing AI on a clean branch off `main` (after `09c` and `09e` are merged; precedes `09q` and `09r`).*

---

## 1. Explicit Scope Boundary

* **Goal:** Host merchant banner images and compiled shop setup/version JSON artifacts on Cloudflare R2 (`R2_JURISDICTION=eu`) behind a public `https://` Cloudflare Custom Domain (`CDN_PUBLIC_BASE_URL`) so Shoptet, Shopify, and Web-Embed storefronts load banners and setups directly from the CDN with zero server critical-path dependency.
* **Allowed files to create or edit:**
  * `Cargo.toml` *(add `"crates/storage"` to workspace members and `sc-storage = { path = "crates/storage" }` to workspace dependencies)*
  * `crates/storage/Cargo.toml`, `crates/storage/README.md`, `crates/storage/src/lib.rs`, `crates/storage/src/sigv4.rs` *(new workspace crate `sc-storage` depending only on `anyhow`, `async-trait`, `bytes`, `chrono`, `hmac`, `reqwest`, `sha2`, `sc-core`, `tokio`, `tracing` — keeps `sc-core` pure and zero-network)*
  * `crates/api/Cargo.toml`, `crates/api/src/config.rs`, `crates/api/src/lib.rs`, `crates/api/src/media.rs`, `crates/api/src/routes/creatives.rs` *(upload banners to R2 when configured — falling back to local disk in dev/tests — and store absolute `https://<CDN_PUBLIC_BASE_URL>/m/<hash>.<ext>` URLs in `creatives.asset_urls`)*
  * `crates/workers/Cargo.toml`, `crates/workers/src/config.rs`, `crates/workers/src/main.rs`, `crates/workers/src/publisher.rs` *(add `R2CdnTarget` implementing `CdnTarget` with read-back verification + `CloudflarePurger` invalidation for `/s/{shop}.json` and `/v/{shop}.json`, falling back to `LocalFileCdnTarget` when R2 env vars are unset)*
  * `.env.example` and `deploy/tofu/cloudflare.tf` *(document `R2_ACCOUNT_ID`, `R2_BUCKET`, `R2_ACCESS_KEY_ID`, `R2_SECRET_ACCESS_KEY`, `R2_JURISDICTION=eu`, `CDN_PUBLIC_BASE_URL`, R2 EU bucket, custom domain binding, CORS, and Cache Rules)*
* **Explicitly OUT of scope:**
  * Do **not** add `aws-sdk-s3`, `rusoto`, or `object_store` to `Cargo.toml`.
  * Do **not** allow SVG or HTML uploads.
  * Do **not** serve uncached/mutable filenames for banner assets.

## 2. Verbatim Contracts & Signatures

### A. Environment Variables (`.env.example`, `AppConfig`, `WorkerConfig`)

```dotenv
# Public HTTPS origin attached to the R2 bucket via Cloudflare Custom Domain (required in staging/production)
CDN_PUBLIC_BASE_URL=https://cdn.merchant.example.eu

# Cloudflare R2 S3-compatible API credentials (optional in APP_ENV=dev; when unset, local disk is used)
R2_ACCOUNT_ID=
R2_BUCKET=merchant-cdn
R2_ACCESS_KEY_ID=
R2_SECRET_ACCESS_KEY=
# Set to "eu" so R2 stores objects strictly inside EU jurisdiction (`https://<account>.eu.r2.cloudflarestorage.com`)
R2_JURISDICTION=eu
```

* **Startup Guard in `AppConfig::from_env` (`crates/api/src/config.rs`):** When `!app_env.eq_ignore_ascii_case("dev")`, `CDN_PUBLIC_BASE_URL` must be set and must start with `"https://"` (no trailing slash after normalization), otherwise `anyhow::bail!("CDN_PUBLIC_BASE_URL must be an https:// URL outside dev")`.

### B. Object Key & `Cache-Control` Contract (`crates/storage/src/lib.rs`)

| Artifact | R2 Object Key | Public CDN URL | `Content-Type` | `Cache-Control` Header Sent on `PUT` |
| :--- | :--- | :--- | :--- | :--- |
| Banner image | `m/{hash}.{ext}` (`png`\|`jpg`\|`webp`) | `{cdn_base}/m/{hash}.{ext}` | `image/png`, `image/jpeg`, `image/webp` | `public, max-age=31536000, immutable` |
| Shop setup | `s/{shop_id}.json` | `{cdn_base}/s/{shop_id}.json` | `application/json; charset=utf-8` | `public, max-age=300, s-maxage=3600, stale-while-revalidate=86400` |
| Shop version | `v/{shop_id}.json` | `{cdn_base}/v/{shop_id}.json` | `application/json; charset=utf-8` | `public, max-age=30, s-maxage=60` |

### C. `crates/storage` Public Rust API (`sc_storage`)

```rust
use async_trait::async_trait;
use bytes::Bytes;

pub const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
pub const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

#[derive(Clone)]
pub struct R2Config {
    pub endpoint_base: String, // e.g. "https://<account>.eu.r2.cloudflarestorage.com"
    pub bucket: String,
    pub region: String,        // "auto" for R2 SigV4
    pub access_key_id: String,
    pub secret_access_key: String, // MUST be "[REDACTED]" in manual fmt::Debug!
    pub cdn_public_base_url: String,
}

#[async_trait]
pub trait ObjectStore: Send + Sync {
    /// Idempotently uploads `bytes` to `key` with explicit `content_type` and `cache_control`.
    async fn put_object(
        &self,
        key: &str,
        bytes: Bytes,
        content_type: &str,
        cache_control: &str,
    ) -> anyhow::Result<()>;

    /// Reads raw bytes back from `key` (used for setup read-back verification before advancing `/v/`).
    async fn get_object(&self, key: &str) -> anyhow::Result<Option<Bytes>>;

    /// Checks whether `key` already exists so content-addressed `/m/{hash}.{ext}` skips duplicate Class A PUTs.
    async fn head_object(&self, key: &str) -> anyhow::Result<bool>;

    /// Returns `{cdn_public_base_url}/{key}` when `cdn_public_base_url` is set, else `/{key}`.
    fn public_url(&self, key: &str) -> String;
}
```

Provide two implementations in `sc_storage`:
1. `LocalObjectStore` (atomic `<file>.tmp` → `sync_all` → `rename` under local directory, returning `/media/{hash}` or `{cdn_public_base_url}/m/{hash}.{ext}`).
2. `R2ObjectStore` (pure-Rust AWS Signature Version 4 `AWS4-HMAC-SHA256` path-style `/{bucket}/{key}` over `reqwest::Client` with `CONNECT_TIMEOUT = 3s`, `REQUEST_TIMEOUT = 15s`, `x-amz-content-sha256` hex SHA-256 of body, `x-amz-date`, `content-type`, and `cache-control` signed headers).

### D. Banner Upload & URL Generation (`crates/api/src/media.rs`, `routes/creatives.rs`)

1. Keep magic-byte validation (`PNG`, `JPEG`, `WebP`, unified across `sc-api` and `sc-creative` with `MAX_UPLOAD_BYTES = 5 * 1024 * 1024`).
2. Compute content-addressed key `format!("m/{hash}.{}", kind.extension())` using the 32-hex SHA-256 prefix.
3. Before calling `store.put_object(...)`, call `store.head_object(&key)` so re-uploading an identical image costs 0 Class A write operations.
4. Write the full `https://` CDN URL (`store.public_url(&key)`, e.g. `"https://cdn.merchant.example.eu/m/a1b2...f0.webp"`) into `creatives.asset_urls` (`{"desktop": url, "mobile": url}`).
5. Keep `GET /media/{hash}` working in `LocalObjectStore` dev mode so offline Playwright/integration tests pass without internet access.

### E. `R2CdnTarget` (`crates/workers/src/publisher.rs`)

Implement `CdnTarget` backed by `Arc<dyn ObjectStore>` + `sc_shoptet::purge::CloudflarePurger`:
1. `put_setup(shop_id, bytes)` → `store.put_object(&format!("s/{shop_id}.json"), Bytes::copy_from_slice(bytes), "application/json; charset=utf-8", "public, max-age=300, s-maxage=3600, stale-while-revalidate=86400")`.
2. `verify_setup_readable(shop_id, expected_version)` → `store.get_object(&format!("s/{shop_id}.json"))`, parse JSON, assert `version == expected_version` and `schema == SETUP_SCHEMA`.
3. `put_version(shop_id, bytes)` → `store.put_object(&format!("v/{shop_id}.json"), Bytes::copy_from_slice(bytes), "application/json; charset=utf-8", "public, max-age=30, s-maxage=60")`, then invoke `purger.purge_shop(shop_id).await?` so Cloudflare edge immediately serves the new `/s/` and `/v/` files.

## 3. Critical Traps — Do NOT Do These

* **Do NOT add `aws-sdk-s3` or any unapproved crate:** Use only existing workspace crates (`reqwest`, `hmac`, `sha2`, `bytes`, `chrono`, `tokio`, `async-trait`, `anyhow`, `thiserror`) so `cargo deny --all-features check` passes cleanly.
* **Do NOT log `R2_SECRET_ACCESS_KEY` or `Authorization` headers:** Implement a manual `std::fmt::Debug` on `R2Config` and `R2ObjectStore` that prints `"[REDACTED]"` for `secret_access_key`.
* **Do NOT store relative `/media/{hash}` URLs in `creatives.asset_urls` when `CDN_PUBLIC_BASE_URL` is configured:** On a Shoptet store (`https://eshop.cz`), a relative `<img src="/media/abc">` requests `https://eshop.cz/media/abc` (404) instead of our CDN. Always emit `https://<CDN_PUBLIC_BASE_URL>/m/<hash>.<ext>` when `CDN_PUBLIC_BASE_URL` is set.
* **Do NOT advance `v/{shop_id}.json` before `verify_setup_readable` succeeds:** Preserves the protocol ordering invariant (`PUT s/` → `GET s/` read-back check → `PUT v/` → Cloudflare purge).
* **Do NOT use `.unwrap()` or `.expect()` outside `#[cfg(test)]`.**

## 4. Ordered Implementation Steps with Checkpoints

1. Create `crates/storage` (`sc-storage`): Implement AWS SigV4 canonical request + string-to-sign + signing key derivation in `crates/storage/src/sigv4.rs` (tested against a deterministic SigV4 vector), plus `LocalObjectStore` and `R2ObjectStore` in `crates/storage/src/lib.rs`, and `crates/storage/README.md`.
   Checkpoint: `cargo test -p sc-storage && cargo clippy -p sc-storage --all-targets -- -D warnings`
2. Wire `sc-storage` into `sc-api` (`config.rs`, `lib.rs`, `media.rs`, `routes/creatives.rs`): Add `ObjectStore` to `AppState`, validate `CDN_PUBLIC_BASE_URL` in non-dev environments, deduplicate uploads via `head_object`, upload immutable `m/{hash}.{ext}` objects, and store full `https://` URLs in `creatives.asset_urls`.
   Checkpoint: `cargo test -p sc-api`
3. Wire `R2CdnTarget` into `sc-workers` (`config.rs`, `publisher.rs`, `main.rs`): Select `R2CdnTarget` when `R2_ACCOUNT_ID` + credentials are set (else `LocalFileCdnTarget`), preserving `CloudflarePurger` invalidation on `/s/{shop_id}.json` and `/v/{shop_id}.json`.
   Checkpoint: `cargo test -p sc-workers`
4. Update `.env.example` & `deploy/tofu/cloudflare.tf`: Add `cloudflare_r2_bucket` (`location = "EEUR"` / `jurisdiction = "eu"`), custom domain binding, CORS (`GET`, `HEAD` from `*` for `/s/*`, `/v/*`, `/m/*`), and Cache Rule respecting origin `Cache-Control`.
5. Run all four mandatory gates from `AGENTS.md` §6:
   ```sh
   cargo fmt --all --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   cargo deny --all-features check
   ```

## 5. Mandatory Test Matrix

| Test Case | Input / Setup | Expected Output / Status |
| :--- | :--- | :--- |
| SigV4 known-vector (`crates/storage/src/sigv4.rs`) | Timestamp `20261217T120000Z`, region `"auto"`, service `"s3"`, bucket `"merchant-cdn"`, key `"m/0123456789abcdef0123456789abcdef.webp"` | Exact deterministic `Authorization: AWS4-HMAC-SHA256 Credential=...` and `x-amz-content-sha256` headers |
| Secret redaction (`crates/storage/src/lib.rs`) | `format!("{config:?}")` | Contains `"[REDACTED]"`, never contains `secret_access_key` |
| Loopback R2 mock (`crates/storage/src/lib.rs`) | Local `TcpListener` mock for `HEAD` (`404` / `200`), `PUT`, `GET` | `head_object` returns `Ok(false)` / `Ok(true)`; `put_object` sends `Cache-Control: public, max-age=31536000, immutable` and `Content-Type: image/webp`; `get_object` round-trips exact bytes |
| Cross-origin Shoptet creative URL (`crates/api`) | `CDN_PUBLIC_BASE_URL=https://cdn.merchant.example.eu` + valid PNG upload | Stores `"https://cdn.merchant.example.eu/m/<32-hex>.png"` in `asset_urls["desktop"]` and passes `sc_workers::publisher::validate_setup` |
| Setup publish ordering (`crates/workers`) | Mocked `ObjectStore` where `get_object("s/7.json")` returns a mismatched version | `R2CdnTarget` fails `verify_setup_readable` and never calls `put_object("v/7.json", ...)` or `CloudflarePurger` |
| Prod config guard (`crates/api/src/config.rs`) | `APP_ENV=production` with missing or `http://` `CDN_PUBLIC_BASE_URL` | Returns `Err` before binding the TCP listener |

## 6. Orchestrator Review Checklist

- [ ] `git grep "aws-sdk" Cargo.toml crates/` returns `0` matches.
- [ ] `git grep "secret_access_key" crates/storage/` confirms manual `Debug` redaction and zero logging.
- [ ] `git grep "max-age=31536000, immutable" crates/` returns `>= 1` match for `/m/` banner uploads.
- [ ] `creatives.asset_urls` stores `https://` absolute CDN URLs whenever `CDN_PUBLIC_BASE_URL` is configured.
- [ ] `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, and `cargo deny --all-features check` all pass with `0` warnings.
