# Brief `09g` — Public Collector & Event-Contract Hardening + Pipelined NATS Acks

*Paste everything below the line into your implementing AI on a clean branch off `main` (parallelizable with `09a`–`09f`).*

---

## 1. Explicit Scope Boundary

* **Allowed files to edit:**
  * `crates/core/src/event.rs`
  * `crates/core/src/ad_rules.rs`
  * `crates/collector/Cargo.toml` *(add `futures.workspace = true` — already in root `Cargo.toml`)*
  * `crates/collector/src/http.rs`
  * `crates/collector/src/ivt.rs`
  * `crates/collector/src/main.rs`
  * `crates/collector/src/publisher.rs`
  * `crates/collector/src/spool.rs`
  * `crates/collector/data/datacenter_cidrs.txt`
  * `.env.example`
* **Explicitly out of scope:** Changing the 31-key JSON wire field set of `IncomingEvent` (`crates/core/tests/sdk_contract.rs` MUST stay at 31 keys), `crates/event-sink`, `crates/analytics`, `sdk/`.

## 2. Verbatim Contracts (Verified Against `main`)

### A. Force `verified: false` & Harden Event Validation (`crates/core/src/{event,ad_rules}.rs`)

* Keep `pub verified: bool` on `IncomingEvent` (preserving the 31-key wire contract), **but inside `IncomingEvent::enrich`, ALWAYS write `verified: false`**. Browser beacons on public `POST /v1/e` may never forge server-verified purchase conversions.
* In `IncomingEvent::validate`:
  * Add `EventValidationError::InvalidRevenue { index: usize }` (`reason_label() -> "invalid_revenue"`), rejecting `self.revenue_minor < 0 || (self.revenue_minor > 0 && self.event_type != EventType::Purchase)`.
  * Cap `traffic_source` at `MAX_ID_STRING_LEN` (`128` bytes): `FieldTooLong { index, field: "traffic_source" }`.
  * Reject `#` fragments and ASCII control characters (`b < 0x20 || b == 0x7f`) in `page_path` (`InvalidPagePath`), and reject ASCII control characters in `product_id`, `order_id`, `creative_hash`, and `traffic_source`.
* In `crates/core/src/ad_rules.rs` (`validate_safe_href`): reject whitespace/control characters (`b <= 0x20 || b == 0x7f`) and bare `"https://"` with no host segment.

### B. Streaming 16 KiB Body Limit Preserving CORS & Explicit Proxy-Trust IP Extraction (`crates/collector/src/{http,main}.rs`)

* Replace `body: Bytes` extractor in `ingest_events` with `body: axum::body::Body` and read via `axum::body::to_bytes(body, sc_core::limits::MAX_EVENT_BATCH_BYTES).await`. On limit error, return `413 Payload Too Large` **with** `apply_cors_headers` so RAM is capped at 16 KiB before allocation while browsers still read the CORS response cleanly.
* Extract `peer: Option<axum::extract::ConnectInfo<std::net::SocketAddr>>` (keep `Option<...>` so `app.oneshot` tests keep working!) and wire `router.into_make_service_with_connect_info::<std::net::SocketAddr>()` in `crates/collector/src/main.rs`.
* Add `pub trust_proxy_headers: bool` (`COLLECTOR_TRUST_PROXY_HEADERS`, default `false`) on `CollectorState`:
  * Trust `CF-Connecting-IP` / `X-Forwarded-For` when:
    1. `peer` is `None` (in-process unit tests), OR
    2. `peer_ip` is loopback or private/link-local/WireGuard (`is_loopback()` or RFC1918 `10/8`, `172.16/12`, `192.168/16`, CGNAT `100.64/10`, IPv6 ULA `fc00::/7`), OR
    3. `state.trust_proxy_headers == true` (when port `8081` is directly behind Cloudflare with firewall rules allowing only Cloudflare edge CIDRs).
  * Otherwise ignore spoofed forwarded headers and rate-limit/classify on `peer_ip` directly.
  * When forwarded headers are absent, always fall back to `peer_ip` so direct-socket callers can never bypass `SaltedIpRateLimiter`.

### C. Empty/Headless User-Agent Flagging, Aggregated Binary-Search CIDR Matcher & Prod Guard (`crates/collector/src/{ivt,main}.rs`, `datacenter_cidrs.txt`)

* In `IvtClassifier::classify` (`crates/collector/src/ivt.rs`):
  * Set `ivt_flags::HEADLESS_SIGNAL` and `TrafficClass::Givt` whenever `user_agent` is missing/empty (after trim) OR matches (case-insensitive) `"headlesschrome"`, `"phantomjs"`, `"playwright"`, `"puppeteer"`, `"selenium"`, or `"webdriver"`.
* Remove RFC 5737 documentation block `198.51.100.0/24` from `crates/collector/data/datacenter_cidrs.txt` (update unit tests to use a real datacenter test IP such as `65.21.0.10`).
* Store aggregated `Vec<ipnet::Ipv4Net>` (`Ipv4Net::aggregate`) and `Vec<ipnet::Ipv6Net>` (`Ipv6Net::aggregate`) and look up via `binary_search_by` (`if net.contains(&ip) { Ordering::Equal } else { net.network().cmp(&ip) }`).
* Add `pub fn validate_for_env(&self, app_env: &str) -> anyhow::Result<()>` refusing `APP_ENV=production` startup with the tiny embedded CIDR list unless `DATACENTER_CIDR_LIST_PATH` provides `>= 500` prefixes OR `ALLOW_EMBEDDED_IVT_LISTS=true` is explicitly set (called from `main.rs` on boot).

### D. Pipelined NATS Batch Acks & Corrupt Spool Quarantine (`crates/collector/src/{publisher,spool}.rs`)

* In `crates/collector/src/publisher.rs`:
  * In both `publish_or_spool` and `drain_once`, enqueue all `js.publish_with_headers(...)` calls first, collect their `PublishAckFuture`s into a `Vec`, and await `futures::future::join_all(futs)` under a single 3-second timeout — spooling only failed/unacked events (replacing up to 100 sequential RTTs per batch with 1 pipelined RTT).
  * In `drain_once`: if an `.ndjson` spool file fails UTF-8 or JSON deserialization, rename it to `<name>.corrupt` (with `tracing::error!`) instead of returning `Err` and permanently head-of-line blocking subsequent healthy spool files.
* In `crates/collector/src/spool.rs` (`DiskSpool::with_max_bytes`): delete any leftover `*.ndjson.tmp` crash-orphan files on startup.

## 3. Critical Traps — Do NOT Do These

* **Do NOT remove `pub verified: bool` from `IncomingEvent`:** `cargo test -p sc-core --test sdk_contract` strictly asserts 31 wire fields.
* **Label, never drop invalid traffic (`AGENTS.md` §4):** empty/headless UAs and datacenter IPs must still be accepted (`204`) and persisted with `TrafficClass::Givt` / `Suspect`.
* **Never store or log raw IP addresses.**
* **Use `Option<ConnectInfo<SocketAddr>>`** in `ingest_events`, never bare `ConnectInfo<SocketAddr>`.
* **No `.unwrap()` / `.expect()` outside `#[cfg(test)]`.**

## 4. Ordered Implementation Steps with Checkpoints

1. Update `crates/core/src/{event,ad_rules}.rs`.
   Checkpoint: `cargo test -p sc-core`
2. Add `futures.workspace = true` to `crates/collector/Cargo.toml`; update `datacenter_cidrs.txt`, `ivt.rs`, `spool.rs`, `publisher.rs`, `http.rs`, `main.rs`, and `.env.example`.
   Checkpoint: `cargo test -p sc-collector`
3. Run all four verification gates:
   ```sh
   cargo fmt --all --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   cargo deny --all-features check
   ```

## 5. Mandatory Test Matrix

| Test Case | Input / Setup | Expected Output / Status |
| :--- | :--- | :--- |
| Spoofed `verified: true` | `IncomingEvent` with `verified: true, event_type: Purchase, revenue_minor: 50000` | `enriched.verified == false` |
| Negative / non-purchase revenue | `revenue_minor: -100` or `Render` with `revenue_minor: 100` | `Err(EventValidationError::InvalidRevenue { .. })` (`400`) |
| Oversized stream > 16 KiB | `POST /v1/e` with 64 KiB body + `Origin: https://shop.example.cz` | `413` **with** `Access-Control-Allow-Origin` |
| Direct socket IP fallback | `POST /v1/e` with no proxy headers and `ConnectInfo(203.0.113.5:1234)` | Rate limiter counts `203.0.113.5` (not bypassed) |
| Missing / headless User-Agent | `POST /v1/e` with absent `User-Agent` or `HeadlessChrome/120` | `HEADLESS_SIGNAL` bit set + `TrafficClass::Givt` |
| Aggregated CIDR + prod guard | `65.21.12.34` vs `8.8.8.8`; `validate_for_env("production")` on embedded list | `Suspect` vs `Valid`; prod guard returns `Err` |
| Corrupt spool quarantine | `0001-bad.ndjson` followed by `0002-good.ndjson` | `0001-bad.ndjson` renamed `.corrupt`; `0002-good.ndjson` drains cleanly |

## 6. Orchestrator Review Checklist

- [ ] `cargo test -p sc-core --test sdk_contract` passes (31 wire fields preserved).
- [ ] `IncomingEvent::enrich` hardcodes `verified: false`.
- [ ] `198.51.100.0/24` is removed from `crates/collector/data/datacenter_cidrs.txt`.
- [ ] `crates/collector/src/publisher.rs` uses `futures::future::join_all` for batch acks.
- [ ] All four verification commands (`fmt`, `clippy`, `test`, `deny`) pass with exit code `0`.
