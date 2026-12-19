//! Environment configuration and the timeouts and limits shared by `sc-decision`.
//!
//! `POST /v1/decide` must answer inside the SDK's 150 ms ceiling (`docs/RUNTIME-PROTOCOL.md` §6),
//! so the Valkey budget is kept far below it. Tests reference these constants instead of
//! repeating the numbers.

use std::path::PathBuf;
use std::time::Duration;

pub const DEFAULT_DECISION_ADDR: &str = "127.0.0.1:8082";
pub const DEFAULT_VALKEY_URL: &str = "redis://127.0.0.1:6379";

pub const VALKEY_TIMEOUT_DEFAULT_MS: u64 = 40;
pub const VALKEY_TIMEOUT_MIN_MS: u64 = 5;
pub const VALKEY_TIMEOUT_MAX_MS: u64 = 100;

/// Start-up connection budget. Only the first connection uses it; request-time commands use
/// `VALKEY_TIMEOUT_MS`.
pub const VALKEY_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

pub const DECIDE_MAX_BODY_BYTES: usize = 16 * 1024;

/// Upper bound for free-text targeting inputs (`category`, `search_term`).
pub const MAX_TARGETING_TEXT_BYTES: usize = 256;

/// Reuse window advertised to the SDK as `expires_in_secs`.
pub const DECISION_TTL_SECS: u32 = 1800;

pub const HOLDOUT_BUCKETS: u64 = 10_000;

pub const WINDOW_MINUTE_SECS: u64 = 60;
pub const WINDOW_SESSION_SECS: u64 = 30 * 60;
pub const WINDOW_HOUR_SECS: u64 = 60 * 60;
pub const WINDOW_DAY_SECS: u64 = 24 * 60 * 60;
/// Lifetime caps are enforced for as long as a first-party visitor identifier can plausibly
/// remain in the browser (13 months, matching the raw-event retention in `docs/ARCHITECTURE.md`).
pub const WINDOW_LIFETIME_SECS: u64 = 396 * 24 * 60 * 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionConfig {
    pub addr: String,
    pub valkey_url: String,
    pub valkey_timeout: Duration,
    pub catalog_path: Option<PathBuf>,
}

impl DecisionConfig {
    /// Reads `DECISION_ADDR`, `VALKEY_URL`, `VALKEY_TIMEOUT_MS` and `DECISION_CATALOG_PATH`.
    ///
    /// The Valkey URL is never logged because it may carry credentials.
    pub fn from_env() -> Self {
        Self {
            addr: std::env::var("DECISION_ADDR").unwrap_or_else(|_| DEFAULT_DECISION_ADDR.into()),
            valkey_url: std::env::var("VALKEY_URL").unwrap_or_else(|_| DEFAULT_VALKEY_URL.into()),
            valkey_timeout: parse_valkey_timeout(
                std::env::var("VALKEY_TIMEOUT_MS").ok().as_deref(),
            ),
            catalog_path: std::env::var("DECISION_CATALOG_PATH")
                .ok()
                .map(|p| p.trim().to_owned())
                .filter(|p| !p.is_empty())
                .map(PathBuf::from),
        }
    }
}

/// Parses `VALKEY_TIMEOUT_MS`. Missing or unparsable values use the default; numbers outside the
/// supported range are clamped so a typo can neither disable the budget nor exceed the SDK ceiling.
pub fn parse_valkey_timeout(raw: Option<&str>) -> Duration {
    let ms = raw
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(VALKEY_TIMEOUT_DEFAULT_MS)
        .clamp(VALKEY_TIMEOUT_MIN_MS, VALKEY_TIMEOUT_MAX_MS);
    Duration::from_millis(ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valkey_timeout_defaults_when_unset_or_invalid() {
        assert_eq!(
            parse_valkey_timeout(None),
            Duration::from_millis(VALKEY_TIMEOUT_DEFAULT_MS)
        );
        assert_eq!(
            parse_valkey_timeout(Some("soon")),
            Duration::from_millis(VALKEY_TIMEOUT_DEFAULT_MS)
        );
    }

    #[test]
    fn valkey_timeout_is_clamped_to_the_sdk_safe_range() {
        assert_eq!(
            parse_valkey_timeout(Some("0")),
            Duration::from_millis(VALKEY_TIMEOUT_MIN_MS)
        );
        assert_eq!(
            parse_valkey_timeout(Some("100000")),
            Duration::from_millis(VALKEY_TIMEOUT_MAX_MS)
        );
        assert_eq!(
            parse_valkey_timeout(Some(" 25 ")),
            Duration::from_millis(25)
        );
    }
}
