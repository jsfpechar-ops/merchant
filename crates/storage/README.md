# `sc-storage` — R2 / local object storage for banners and setup artifacts

Hosts the two artifact families a storefront loads without touching our servers
(`AGENTS.md` §4, `docs/TRAFFIC-QUALITY.md` Part 1):

| Artifact | Object key | Public URL | `Cache-Control` on `PUT` |
| :--- | :--- | :--- | :--- |
| Banner image | `m/{hash}.{png,jpg,webp}` | `{cdn_base}/m/{hash}.{ext}` | `public, max-age=31536000, immutable` |
| Shop setup | `s/{shop_id}.json` | `{cdn_base}/s/{shop_id}.json` | `public, max-age=300, s-maxage=3600, stale-while-revalidate=86400` |
| Shop version | `v/{shop_id}.json` | `{cdn_base}/v/{shop_id}.json` | `public, max-age=30, s-maxage=60` |

## Why the signer is hand-written

Cloudflare R2 speaks the S3 API, but the AWS S3 SDK crates, `rusoto` and `object_store` are not
approved workspace dependencies (`AGENTS.md` §5) and `deny.toml` has no allowance for them. `crates/storage/src/sigv4.rs`
therefore implements AWS Signature Version 4 (`AWS4-HMAC-SHA256`) from the published algorithm with
only `hmac` and `sha2`, and its tests pin the canonical AWS test-suite vector as well as the exact
`PUT` this crate sends for a banner upload.

`sc-core` stays pure and zero-network: nothing in this crate leaks into the domain layer.

## Implementations

- `R2ObjectStore` — path-style `/{bucket}/{key}` requests over `reqwest` with a 3 s connect and 15 s
  request timeout, signing `host`, `x-amz-content-sha256`, `x-amz-date`, `content-type` and
  `cache-control`.
- `LocalObjectStore` — the same object keys written atomically under a local directory; it maps a
  banner key back to `/media/{hash}` when no CDN origin is configured, which keeps offline
  Playwright and integration runs working.

Both implement `sc_storage::ObjectStore`, so `sc-api` (banner uploads) and `sc-workers` (setup
publishes) never need to know which backend is live.

## Configuration

Read from the environment only (see `.env.example`):

| Variable | Meaning |
| :--- | :--- |
| `R2_ACCOUNT_ID` | Cloudflare account id; with `R2_ACCESS_KEY_ID` and `R2_SECRET_ACCESS_KEY` it enables R2 |
| `R2_BUCKET` | Bucket name, default `merchant-cdn` |
| `R2_ACCESS_KEY_ID`, `R2_SECRET_ACCESS_KEY` | R2 S3 credentials; never logged, `[REDACTED]` in `Debug` |
| `R2_JURISDICTION` | `eu` (default) selects `https://{account}.eu.r2.cloudflarestorage.com` |
| `CDN_PUBLIC_BASE_URL` | Public `https://` origin bound to the bucket by a Cloudflare Custom Domain |

`R2Config::from_env()` returns `Ok(None)` when no R2 credential is set — the local backend is then
used — and an error when only some of the three are set, so a half-configured deployment cannot
quietly serve banners from a directory nobody publishes.

## Tests

```sh
cargo test -p sc-storage
cargo clippy -p sc-storage --all-targets -- -D warnings
```

The network tests run against a loopback `TcpListener` mock, so they need no Cloudflare credentials
and no internet access.
