//! Centralized protocol timeouts and limits from `docs/RUNTIME-PROTOCOL.md` §6.
//!
//! Services and tests read limits from here rather than duplicating magic numbers.

use std::time::Duration;

/// Maximum incoming HTTP body size for `POST /v1/e` (16 KiB).
pub const MAX_EVENT_BATCH_BYTES: usize = 16 * 1024;

/// Maximum number of events allowed in a single `POST /v1/e` batch.
pub const MAX_EVENT_BATCH_COUNT: usize = 100;

/// Maximum length of a `page_path` string (no query string).
pub const MAX_PAGE_PATH_LEN: usize = 512;

/// Maximum length of a `product_id`, `order_id`, or `creative_hash`.
pub const MAX_ID_STRING_LEN: usize = 128;

/// Maximum client-vs-server clock drift tolerated before flagging `IVT_CLOCK_SKEW` (10 min).
pub const MAX_CLIENT_CLOCK_SKEW: Duration = Duration::from_secs(10 * 60);

/// Default setup validity window (24 hours; workers re-publish at least daily).
pub const SETUP_VALIDITY: Duration = Duration::from_secs(24 * 60 * 60);

/// Stale delivery grace window after a setup change (10 minutes).
pub const STALE_GRACE_WINDOW: Duration = Duration::from_secs(10 * 60);

/// Browser wait budget for late DOM anchors (3 seconds).
pub const ANCHOR_WAIT: Duration = Duration::from_secs(3);

/// Phase-2 live decision timeout before falling back to static setup (150 ms).
pub const LIVE_DECISION_TIMEOUT: Duration = Duration::from_millis(150);

/// Attribution window for confirmed clicks (7 days) — `docs/RUNTIME-PROTOCOL.md` §5.5.
pub const CLICK_ATTRIBUTION_WINDOW: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Attribution window for consented viewables (1 day) — `docs/RUNTIME-PROTOCOL.md` §5.5.
pub const VIEW_ATTRIBUTION_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);

/// Landing confirmation window for CPC billable clicks (60 seconds).
pub const LANDING_CONFIRMATION_WINDOW: Duration = Duration::from_secs(60);

/// Publish debounce window to merge rapid edits (2 seconds).
pub const PUBLISH_DEBOUNCE: Duration = Duration::from_secs(2);

/// Delay after shop local day-end before closing a billing day (6 hours).
pub const BILLING_DAY_CLOSE_DELAY: Duration = Duration::from_secs(6 * 60 * 60);

/// Pending OAuth timeout before marking an install abandoned (24 hours).
pub const PENDING_OAUTH_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

/// Autopilot approval expiration window (7 days).
pub const AWAITING_APPROVAL_TIMEOUT: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Default event-sink batch size threshold.
pub const DEFAULT_SINK_BATCH_SIZE: usize = 10_000;

/// Default event-sink flush interval.
pub const DEFAULT_SINK_FLUSH_INTERVAL: Duration = Duration::from_secs(2);

/// Bounded in-memory `event_id` deduplication ring in `sc-event-sink` (262,144 UUIDs ≈ 4 MiB RAM).
pub const SINK_DEDUP_RING_CAPACITY: usize = 262_144;

/// Maximum local Parquet archive age before automatic pruning once verified (72 hours).
pub const LOCAL_ARCHIVE_RETENTION: Duration = Duration::from_secs(72 * 60 * 60);

/// Maximum local collector disk-spool budget before shedding oldest files (512 MiB).
pub const MAX_SPOOL_BYTES: u64 = 512 * 1024 * 1024;

/// Background hot-reload check interval for external GIVT bot/ASN/CIDR files (15 minutes).
pub const IVT_LIST_RELOAD_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// Coalescing window for catalog/stock webhook bursts (30 seconds).
pub const CATALOG_BURST_DEBOUNCE: Duration = Duration::from_secs(30);

/// Hard response timeout budget for incoming platform webhooks (3 seconds; Shopify/Shoptet max is 5s).
pub const WEBHOOK_RESPONSE_BUDGET: Duration = Duration::from_secs(3);

/// Nightly XML/bulk catalog drift-reconciliation interval (24 hours).
pub const NIGHTLY_FEED_SYNC_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// Maximum compressed/uncompressed XML feed body accepted in streaming sync (64 MiB).
pub const MAX_CATALOG_FEED_BYTES: usize = 64 * 1024 * 1024;

/// Number of extra in-stock backup products packed per product placement for client self-healing.
pub const PLACEMENT_BACKUP_PRODUCTS: usize = 2;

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
