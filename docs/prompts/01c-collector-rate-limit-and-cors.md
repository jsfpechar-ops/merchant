# Brief `01c` — Stateless Collector Salted-IP Rate Limiter & `/v1/e` CORS Hardening

*Paste everything below the line into your implementing AI on a clean branch off `main`.*

---

## 1. Explicit Scope Boundary

* **Files to create or edit**
  * `crates/core/src/limits.rs` (append collector rate-limiter bucket cap, salt rotation interval, quota threshold, and hard flood ceiling constants)
  * `crates/collector/Cargo.toml` (add `sha2.workspace = true` — already present in root `Cargo.toml` `[workspace.dependencies]`, zero new external crates)
  * `crates/collector/src/rate_limit.rs` (bounded in-memory salted-IP rate limiter, `<= 65,536` buckets, hourly-rotated `Uuid::new_v4()` per-process salt, never storing raw `IpAddr`)
  * `crates/collector/src/lib.rs`, `crates/collector/src/http.rs`, `crates/collector/src/main.rs` (wire `OPTIONS /v1/e` + `POST /v1/e` CORS headers and `SaltedIpRateLimiter` into `CollectorState`)
* **Explicitly out of scope**
  * Modifying `SetupDocument`, `IncomingEvent` (frozen at 31 fields), `crates/analytics/`, `crates/db/`, or `sdk/`.
  * Adding a Postgres or Redis/Valkey dependency to `sc-collector` (`sc-collector` stays strictly stateless per `docs/ARCHITECTURE.md` §3).
  * Implementing `ORIGIN_MISMATCH` (`shop_domains` lookup) or publish-history `STALE_DELIVERY` (both require control-plane state not present in stateless `sc-collector`).
  * Adding any new crate to root `Cargo.toml` or modifying `deny.toml`.

## 2. Verbatim Contracts (Verified Against `main`)

### A. Constants to Append to `crates/core/src/limits.rs`

```rust
/// Maximum in-memory rate-limiter buckets in `sc-collector` so spoofed-IP floods stay bounded.
pub const COLLECTOR_RATE_LIMIT_MAX_BUCKETS: usize = 65_536;

/// Rotation interval for the per-process random salt hashing client IPs in memory (1 hour).
pub const COLLECTOR_RATE_LIMIT_SALT_ROTATION: Duration = Duration::from_secs(60 * 60);

/// Sliding/fixed window for per-IP collector rate checks (1 minute).
pub const COLLECTOR_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);

/// Per-IP requests/min above which events are retained but labelled `QUOTA_SAMPLED` + `Givt`.
pub const COLLECTOR_IP_QUOTA_PER_MIN: u32 = 600;

/// Volumetric flood ceiling per IP/min above which `/v1/e` returns `429 Too Many Requests`
/// without publishing to NATS or writing to the local disk spool.
pub const COLLECTOR_IP_FLOOD_HARD_CAP_PER_MIN: u32 = 2_400;
```

### B. Bounded Salted-IP Rate Limiter (`crates/collector/src/rate_limit.rs`)

Raw `IpAddr` values are hashed immediately with `sha2::Sha256` + an hourly-rotated 16-byte salt generated via `uuid::Uuid::new_v4().into_bytes()` (never logged, never serialized, never stored as `IpAddr`):

```rust
use std::collections::HashMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateDecision {
    /// Normal traffic — process and classify normally.
    Allow,
    /// Above `quota_per_window` but below `flood_hard_cap` — retain event with
    /// `ivt_flags::QUOTA_SAMPLED` and `TrafficClass::Givt` (`AGENTS.md` §4: label, never drop).
    QuotaSampled,
    /// Above volumetric `flood_hard_cap` — shed immediately with HTTP `429 Too Many Requests`
    /// (`docs/TRAFFIC-QUALITY.md`: protecting collector from DoS floods).
    FloodReject,
}

pub struct SaltedIpRateLimiter {
    max_buckets: usize,
    window: Duration,
    salt_rotation: Duration,
    quota_per_window: u32,
    flood_hard_cap: u32,
    salt: [u8; 16],
    salt_rotated_at: Instant,
    buckets: HashMap<[u8; 16], (Instant, u32)>,
}

impl SaltedIpRateLimiter {
    pub fn from_defaults() -> Self;

    pub fn with_config(
        max_buckets: usize,
        window: Duration,
        salt_rotation: Duration,
        quota_per_window: u32,
        flood_hard_cap: u32,
    ) -> Self;

    /// Evaluates `ip` at `now`, rotating the salt and clearing buckets when `salt_rotation`
    /// elapses, and pruning expired / oldest entries so `self.buckets.len() <= self.max_buckets`.
    pub fn check_at(&mut self, ip: IpAddr, now: Instant) -> RateDecision;

    pub fn check(&mut self, ip: IpAddr) -> RateDecision;

    pub fn bucket_count(&self) -> usize;
}
```

* **Strict Memory Cap Rule:** Before inserting a new key when `self.buckets.len() >= self.max_buckets`, first drop all expired entries (`now.duration_since(started) >= self.window`). If still at `self.max_buckets`, evict the oldest entry (or clear a bounded slice) so `self.buckets.len()` **never exceeds `self.max_buckets`**.
* **Integration in `CollectorState` (`crates/collector/src/http.rs`):**
  * Add `pub rate_limiter: Arc<tokio::sync::Mutex<SaltedIpRateLimiter>>` (or `std::sync::Mutex` held only for the nanosecond hash-map lookup — never across `.await`!).
  * When `client_ip` is `Some(ip)`:
    * `RateDecision::FloodReject` → record metric (`status = 429`), return `429 Too Many Requests` with `Retry-After: 60` + CORS headers, and **skip** NATS/spool writes.
    * `RateDecision::QuotaSampled` → enrich every event in the batch with `ivt.flags |= ivt_flags::QUOTA_SAMPLED` and `TrafficClass::Givt` (still published/retained for auditability).
    * `RateDecision::Allow` (or `client_ip.is_none()`) → normal flow unchanged.

### C. `/v1/e` CORS Contract (`crates/collector/src/http.rs`)

`sendBeacon` sends `POST /v1/e` with `Content-Type: text/plain` (CORS-safelisted simple request), while `fetch(..., { keepalive: true })` fallbacks inspect HTTP status and non-simple callers may send preflight `OPTIONS /v1/e`:

* **Route:** `.route("/v1/e", post(ingest_events).options(preflight_events))`
* **Allowed `Origin` Header Reflection Helper:**
  * If request carries a syntactically safe `Origin` header starting with `"https://"` (or `"http://localhost"`, `"http://127.0.0.1"` for local dev) without whitespace/CR/LF and `<= 253` chars, reflect it in `Access-Control-Allow-Origin`; otherwise emit `Access-Control-Allow-Origin: *`.
  * Always emit `Vary: Origin`.
* **`OPTIONS /v1/e` Response:** `204 No Content` with:
  * `Access-Control-Allow-Origin: <origin or *>`
  * `Vary: Origin`
  * `Access-Control-Allow-Methods: POST, OPTIONS`
  * `Access-Control-Allow-Headers: content-type`
  * `Access-Control-Max-Age: 86400`
* **`POST /v1/e` Responses (`204`, `400`, `413`, `429`, `500`):** Always include `Access-Control-Allow-Origin` and `Vary: Origin`.

## 3. Critical Traps — Do NOT Do These

* **Do NOT store, log, or return raw `IpAddr` values** — hash `IpAddr` with the rotated salt immediately inside `SaltedIpRateLimiter` (`AGENTS.md` §4).
* **Do NOT add `rand` or any new external crate to root `Cargo.toml`** — generate the 16-byte salt with `uuid::Uuid::new_v4().into_bytes()` and hash with `sha2.workspace = true`.
* **Do NOT hold a `MutexGuard` across any `.await` point** — lock, call `check(ip)`, drop guard immediately before publishing to NATS/spool.
* **Do NOT drop `QuotaSampled` events** — only `FloodReject` (`> COLLECTOR_IP_FLOOD_HARD_CAP_PER_MIN`) returns `429`; `QuotaSampled` events must be retained with `ivt_flags::QUOTA_SAMPLED` and `TrafficClass::Givt`.
* **Do NOT touch `IncomingEvent`, `SetupDocument`, or `crates/analytics/`**.
* **Do NOT use `.unwrap()`, `.expect()`, `panic!()`, or `todo!()`** outside `#[cfg(test)]`.

## 4. Ordered Implementation Steps With Checkpoints

1. **Constants & Rate Limiter:** Append the five constants to `crates/core/src/limits.rs`, add `sha2.workspace = true` to `crates/collector/Cargo.toml`, and implement `crates/collector/src/rate_limit.rs` + unit tests.
   * *Checkpoint:* `cargo test -p sc-core -p sc-collector rate_limit`
2. **HTTP Router, CORS & State Wiring:** Export `pub mod rate_limit;` in `crates/collector/src/lib.rs`, wire `SaltedIpRateLimiter` + `OPTIONS /v1/e` + CORS headers in `crates/collector/src/http.rs` and `crates/collector/src/main.rs`, and add HTTP tests in `http.rs`.
   * *Checkpoint:* `cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace && cargo deny --all-features check`

## 5. Mandatory Test Matrix

| Test Case | Input | Expected Output / Side Effect |
| :--- | :--- | :--- |
| **Preflight `OPTIONS /v1/e`** | `OPTIONS /v1/e` with `Origin: https://shop.example.cz` | HTTP `204 No Content`; `Access-Control-Allow-Origin: https://shop.example.cz`, `Vary: Origin`, `Access-Control-Allow-Methods: POST, OPTIONS`, `Access-Control-Allow-Headers: content-type` |
| **`POST /v1/e` CORS headers** | Valid `POST /v1/e` with `Origin: https://shop.example.cz` | HTTP `204 No Content` with `Access-Control-Allow-Origin: https://shop.example.cz` and `Vary: Origin` |
| **Quota sampled (retained, labelled)** | Requests from same IP exceeding `quota_per_window` but `<= flood_hard_cap` | HTTP `204 No Content`; spooled/published event has `ivt_flags & QUOTA_SAMPLED != 0` and `traffic_class == TrafficClass::Givt` |
| **Volumetric flood rejected** | Requests from same IP exceeding `flood_hard_cap` | HTTP `429 Too Many Requests` with `Retry-After: 60` + CORS headers; **0** new spool/NATS writes |
| **Strict bucket cap (`<= max_buckets`)** | Insert `max_buckets + 500` distinct IPs into `SaltedIpRateLimiter` | `limiter.bucket_count() <= max_buckets` at every step |
| **Salt rotation resets buckets** | Advance `now` past `salt_rotation` | Salt changes; prior bucket entries cleared cleanly |

## 6. Orchestrator Review Checklist

- [ ] Root `Cargo.toml` adds **0 new external crates** (`crates/collector/Cargo.toml` uses existing `sha2.workspace = true` and `uuid.workspace = true`).
- [ ] `git grep -nE "\.unwrap\(\)|\.expect\(|panic!\(|todo!\(" crates/collector/src crates/core/src` returns **0 matches** outside `#[cfg(test)]`.
- [ ] `SaltedIpRateLimiter` stores `[u8; 16]` salted hashes only (never `IpAddr`) and enforces `buckets.len() <= max_buckets`.
- [ ] `OPTIONS /v1/e` and `POST /v1/e` (including `429`) emit `Access-Control-Allow-Origin` and `Vary: Origin`.
- [ ] All four CI checks (`fmt`, `clippy`, `test`, `deny`) pass.
