// Protocol constants. Mirrors docs/RUNTIME-PROTOCOL.md §6 and crates/core/src/limits.rs.
// Tests reference these values instead of duplicating magic numbers.

export const SDK_VERSION = "0.1.0";

export const EVENT_SCHEMA_V1 = 1;

export const ANCHOR_WAIT_MS = 3000;

export const IMAGE_LOAD_TIMEOUT_MS = 4000;

export const LIVE_DECISION_TIMEOUT_MS = 150;

export const EVENT_FLUSH_COUNT = 20;

export const EVENT_FLUSH_INTERVAL_MS = 10000;

export const MAX_BATCH_BYTES = 16384;

export const MAX_BATCH_EVENTS = 100;

export const MAX_PAGE_PATH_LEN = 512;

export const MAX_CLIENT_RETRIES = 1;

export const VERSION_RECHECK_MS = 15 * 60 * 1000;

// The Shoptet `#sc-boot` config carries URLs only, so the setup document is fetched from the CDN
// (brief 09q). The fetch is optional and bounded: a timeout boots nothing and never blocks the page.
export const BOOT_FETCH_TIMEOUT_MS = 1500;

export const DECISION_EXPIRY_MS = 30 * 60 * 1000;

// MRC display viewability: 1,000 ms of 50% of the pixels for a standard ad, and 30% for a large ad
// whose area is at least 242,500 px² (e.g. 970×250). A 300×600 tower is 180,000 px² and therefore
// stays at 50%, which is the trap this constant pair exists to prevent.
export const STANDARD_MIN_RATIO = 0.5;

export const LARGE_AD_MIN_RATIO = 0.3;

export const LARGE_AD_AREA_PX = 242500;

export const MRC_DISPLAY_DURATION_MS = 1000;

// CPC attribution window shared with crates/core/src/limits.rs LANDING_CONFIRMATION_WINDOW.
export const LANDING_CONFIRMATION_WINDOW_MS = 60 * 1000;

// Ephemeral out-of-stock suppression: product catalog metadata only, never identifiers.
export const OOS_SUPPRESSION_TTL_MS = 30 * 60 * 1000;
