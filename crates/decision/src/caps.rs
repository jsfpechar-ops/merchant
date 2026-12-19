//! Pacing, frequency-cap and budget counters behind a small store trait.
//!
//! Pacing, brand and frequency counters are checked and incremented in one atomic step by
//! [`CounterStore::consume`], so a rejected candidate never leaves a partial increment behind.
//! The budget counter is only read on the decision path; spend is written by budget writers.
//! Visitor identifiers are never placed in keys in clear text: keys carry a truncated SHA-256 of
//! the visitor id, which keeps Valkey dumps free of raw identifiers.

use crate::config::{
    WINDOW_DAY_SECS, WINDOW_HOUR_SECS, WINDOW_LIFETIME_SECS, WINDOW_MINUTE_SECS,
    WINDOW_SESSION_SECS,
};
use async_trait::async_trait;
use sc_core::event::PageType;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum StoreError {
    #[error("counter store did not answer inside the latency budget")]
    Timeout,
    #[error("counter store unavailable ({0})")]
    Unavailable(&'static str),
    #[error("counter store held a value that is not an integer")]
    InvalidValue,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsumeLimit {
    pub key: String,
    pub limit: u64,
    pub ttl_secs: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsumeOutcome {
    Allowed,
    Capped,
}

#[async_trait]
pub trait CounterStore: Send + Sync {
    async fn ping(&self) -> Result<(), StoreError>;

    async fn get_minor(&self, key: &str) -> Result<i64, StoreError>;

    /// Adds `delta_minor` to a money counter and returns the new total. Budget writers call this
    /// when spend is recorded; the decision path only reads.
    async fn add_minor(&self, key: &str, delta_minor: i64) -> Result<i64, StoreError>;

    /// Atomically allows the serve only when every limit still has headroom. On success each
    /// counter is incremented once; on `Capped` none is.
    async fn consume(&self, limits: &[ConsumeLimit]) -> Result<ConsumeOutcome, StoreError>;
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrequencyCaps {
    #[serde(default)]
    pub per_minute: Option<u32>,
    #[serde(default)]
    pub per_session_30m: Option<u32>,
    #[serde(default)]
    pub per_hour: Option<u32>,
    #[serde(default)]
    pub per_day: Option<u32>,
    #[serde(default)]
    pub lifetime: Option<u32>,
}

impl FrequencyCaps {
    pub fn is_empty(&self) -> bool {
        self.per_minute.is_none()
            && self.per_session_30m.is_none()
            && self.per_hour.is_none()
            && self.per_day.is_none()
            && self.lifetime.is_none()
    }
}

pub fn spend_key(tenant_id: u64, campaign_id: u64) -> String {
    format!("sc:spent:{tenant_id}:{campaign_id}")
}

pub fn pacing_limit(tenant_id: u64, campaign_id: u64, per_minute: u64) -> ConsumeLimit {
    ConsumeLimit {
        key: format!("sc:pace:{tenant_id}:{campaign_id}:minute"),
        limit: per_minute,
        ttl_secs: WINDOW_MINUTE_SECS,
    }
}

/// Brand-level shared frequency cap across all campaigns/line items of one sponsor for a single
/// consented visitor. Only callers holding a consented visitor identifier may build this.
pub fn brand_limit(
    tenant_id: u64,
    shop_id: u64,
    sponsor_id: u64,
    visitor: Uuid,
    per_day: u64,
) -> ConsumeLimit {
    let subject = visitor_hash(visitor);
    ConsumeLimit {
        key: format!("sc:brand:{tenant_id}:{shop_id}:{sponsor_id}:day:{subject}"),
        limit: per_day,
        ttl_secs: WINDOW_DAY_SECS,
    }
}

/// Visitor-keyed frequency caps for one line item. Only callers that hold a consented visitor
/// identifier may build these.
pub fn visitor_limits(
    tenant_id: u64,
    shop_id: u64,
    line_item_id: u64,
    visitor: Uuid,
    caps: &FrequencyCaps,
) -> Vec<ConsumeLimit> {
    let subject = visitor_hash(visitor);
    let scope = format!("{tenant_id}:{shop_id}:{line_item_id}");
    let windows = [
        (caps.per_minute, "minute", WINDOW_MINUTE_SECS),
        (caps.per_session_30m, "session30m", WINDOW_SESSION_SECS),
        (caps.per_hour, "hour", WINDOW_HOUR_SECS),
        (caps.per_day, "day", WINDOW_DAY_SECS),
        (caps.lifetime, "lifetime", WINDOW_LIFETIME_SECS),
    ];
    windows
        .into_iter()
        .filter_map(|(limit, window, ttl_secs)| {
            limit.map(|limit| ConsumeLimit {
                key: format!("sc:cap:{scope}:{window}:{subject}"),
                limit: u64::from(limit),
                ttl_secs,
            })
        })
        .collect()
}

/// First 16 bytes of SHA-256 over the visitor id, hex encoded.
pub fn visitor_hash(visitor: Uuid) -> String {
    let digest = Sha256::digest(visitor.as_bytes());
    digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// An empty allow-list targets every page type.
pub fn page_type_matches(allowed: &[PageType], page_type: PageType) -> bool {
    allowed.is_empty() || allowed.contains(&page_type)
}

#[cfg(test)]
pub mod testing {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::time::Duration;

    /// Deterministic in-memory stand-in for Valkey. `delay` simulates a slow server for timeout
    /// tests and `fail` simulates an unreachable one.
    #[derive(Default)]
    pub struct MemoryCounterStore {
        values: Mutex<HashMap<String, i64>>,
        written: Mutex<Vec<String>>,
        pub delay: Mutex<Duration>,
        pub fail: Mutex<bool>,
    }

    impl MemoryCounterStore {
        pub fn set_minor(&self, key: &str, value: i64) {
            lock(&self.values).insert(key.to_owned(), value);
        }

        pub fn value(&self, key: &str) -> Option<i64> {
            lock(&self.values).get(key).copied()
        }

        pub fn written_keys(&self) -> Vec<String> {
            lock(&self.written).clone()
        }

        pub fn set_fail(&self, fail: bool) {
            *lock(&self.fail) = fail;
        }

        pub fn set_delay(&self, delay: Duration) {
            *lock(&self.delay) = delay;
        }

        async fn enter(&self) -> Result<(), StoreError> {
            let delay = *lock(&self.delay);
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            if *lock(&self.fail) {
                return Err(StoreError::Unavailable("injected failure"));
            }
            Ok(())
        }
    }

    fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        mutex
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[async_trait]
    impl CounterStore for MemoryCounterStore {
        async fn ping(&self) -> Result<(), StoreError> {
            self.enter().await
        }

        async fn get_minor(&self, key: &str) -> Result<i64, StoreError> {
            self.enter().await?;
            Ok(lock(&self.values).get(key).copied().unwrap_or(0))
        }

        async fn add_minor(&self, key: &str, delta_minor: i64) -> Result<i64, StoreError> {
            self.enter().await?;
            let mut values = lock(&self.values);
            let entry = values.entry(key.to_owned()).or_insert(0);
            *entry += delta_minor;
            Ok(*entry)
        }

        async fn consume(&self, limits: &[ConsumeLimit]) -> Result<ConsumeOutcome, StoreError> {
            if limits.is_empty() {
                return Ok(ConsumeOutcome::Allowed);
            }
            self.enter().await?;
            let mut values = lock(&self.values);
            let headroom_left = limits
                .iter()
                .all(|limit| values.get(&limit.key).copied().unwrap_or(0) < limit.limit as i64);
            if !headroom_left {
                return Ok(ConsumeOutcome::Capped);
            }
            let mut written = lock(&self.written);
            for limit in limits {
                *values.entry(limit.key.clone()).or_insert(0) += 1;
                written.push(limit.key.clone());
            }
            Ok(ConsumeOutcome::Allowed)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn visitor() -> Uuid {
        Uuid::parse_str("0193c8a4-b211-7000-8000-000000000001").expect("uuid")
    }

    #[test]
    fn visitor_keys_never_contain_the_raw_identifier() {
        let caps = FrequencyCaps {
            per_day: Some(2),
            ..FrequencyCaps::default()
        };
        let limits = visitor_limits(10, 20, 300, visitor(), &caps);
        assert_eq!(limits.len(), 1);
        assert!(!limits[0].key.contains("0193c8a4"));
        assert_eq!(limits[0].limit, 2);
        assert_eq!(limits[0].ttl_secs, WINDOW_DAY_SECS);
    }

    #[test]
    fn visitor_hash_is_stable_and_compact() {
        assert_eq!(visitor_hash(visitor()), visitor_hash(visitor()));
        assert_eq!(visitor_hash(visitor()).len(), 32);
    }

    #[test]
    fn each_configured_window_produces_one_limit_with_its_ttl() {
        let caps = FrequencyCaps {
            per_minute: Some(1),
            per_session_30m: Some(2),
            per_hour: Some(3),
            per_day: Some(4),
            lifetime: Some(5),
        };
        let limits = visitor_limits(1, 2, 3, visitor(), &caps);
        let ttls: Vec<u64> = limits.iter().map(|l| l.ttl_secs).collect();
        assert_eq!(
            ttls,
            vec![
                WINDOW_MINUTE_SECS,
                WINDOW_SESSION_SECS,
                WINDOW_HOUR_SECS,
                WINDOW_DAY_SECS,
                WINDOW_LIFETIME_SECS,
            ]
        );
        assert!(FrequencyCaps::default().is_empty());
        assert!(!caps.is_empty());
    }

    #[test]
    fn different_line_items_do_not_share_visitor_counters() {
        let caps = FrequencyCaps {
            per_day: Some(1),
            ..FrequencyCaps::default()
        };
        let first = visitor_limits(1, 2, 300, visitor(), &caps);
        let second = visitor_limits(1, 2, 301, visitor(), &caps);
        assert_ne!(first[0].key, second[0].key);
    }

    #[test]
    fn page_type_filter_treats_empty_as_any() {
        assert!(page_type_matches(&[], PageType::Search));
        assert!(page_type_matches(&[PageType::Category], PageType::Category));
        assert!(!page_type_matches(&[PageType::Category], PageType::Cart));
    }

    #[tokio::test]
    async fn memory_store_consume_is_all_or_nothing() -> Result<(), StoreError> {
        use testing::MemoryCounterStore;

        let store = MemoryCounterStore::default();
        let a = ConsumeLimit {
            key: "a".into(),
            limit: 5,
            ttl_secs: 60,
        };
        let b = ConsumeLimit {
            key: "b".into(),
            limit: 1,
            ttl_secs: 60,
        };
        assert_eq!(
            store.consume(&[a.clone(), b.clone()]).await?,
            ConsumeOutcome::Allowed
        );
        assert_eq!(
            store.consume(&[a.clone(), b.clone()]).await?,
            ConsumeOutcome::Capped
        );
        assert_eq!(
            store.value("a"),
            Some(1),
            "capped attempt must not increment"
        );
        assert_eq!(store.value("b"), Some(1));
        Ok(())
    }

    #[tokio::test]
    async fn memory_store_budget_counts_in_minor_units() -> Result<(), StoreError> {
        use testing::MemoryCounterStore;

        let store = MemoryCounterStore::default();
        let key = spend_key(1, 2);
        assert_eq!(store.get_minor(&key).await?, 0);
        assert_eq!(store.add_minor(&key, 1_250).await?, 1_250);
        assert_eq!(store.add_minor(&key, 1_250).await?, 2_500);
        assert_eq!(store.get_minor(&key).await?, 2_500);
        Ok(())
    }
}
