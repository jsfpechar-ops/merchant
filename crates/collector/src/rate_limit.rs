//! Bounded, stateless salted-IP rate limiter for `sc-collector` (`docs/TRAFFIC-QUALITY.md`).
//!
//! Raw `IpAddr` values are never stored, logged, or returned: each address is hashed immediately
//! with `sha2::Sha256` keyed by an hourly-rotated per-process salt.

use sc_core::limits::{
    COLLECTOR_IP_FLOOD_HARD_CAP_PER_MIN, COLLECTOR_IP_QUOTA_PER_MIN,
    COLLECTOR_RATE_LIMIT_MAX_BUCKETS, COLLECTOR_RATE_LIMIT_SALT_ROTATION,
    COLLECTOR_RATE_LIMIT_WINDOW,
};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};

type SaltedKey = [u8; 16];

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
    buckets: HashMap<SaltedKey, (Instant, u32)>,
}

impl SaltedIpRateLimiter {
    pub fn from_defaults() -> Self {
        Self::with_config(
            COLLECTOR_RATE_LIMIT_MAX_BUCKETS,
            COLLECTOR_RATE_LIMIT_WINDOW,
            COLLECTOR_RATE_LIMIT_SALT_ROTATION,
            COLLECTOR_IP_QUOTA_PER_MIN,
            COLLECTOR_IP_FLOOD_HARD_CAP_PER_MIN,
        )
    }

    pub fn with_config(
        max_buckets: usize,
        window: Duration,
        salt_rotation: Duration,
        quota_per_window: u32,
        flood_hard_cap: u32,
    ) -> Self {
        Self {
            max_buckets,
            window,
            salt_rotation,
            quota_per_window,
            flood_hard_cap,
            salt: fresh_salt(),
            salt_rotated_at: Instant::now(),
            buckets: HashMap::new(),
        }
    }

    /// Evaluates `ip` at `now`, rotating the salt and clearing buckets when `salt_rotation`
    /// elapses, and pruning expired / oldest entries so `self.buckets.len() <= self.max_buckets`.
    pub fn check_at(&mut self, ip: IpAddr, now: Instant) -> RateDecision {
        if now.duration_since(self.salt_rotated_at) >= self.salt_rotation {
            self.salt = fresh_salt();
            self.salt_rotated_at = now;
            self.buckets.clear();
        }

        let key = self.salt_hash(ip);
        let window = self.window;
        let existing = self
            .buckets
            .get(&key)
            .map(|(window_started, count)| (*window_started, *count));
        let count = match existing {
            Some((window_started, count)) => {
                let (started, next) = if now.duration_since(window_started) >= window {
                    (now, 1)
                } else {
                    (window_started, count.saturating_add(1))
                };
                self.buckets.insert(key, (started, next));
                next
            }
            None => {
                self.make_room(now);
                if self.buckets.len() >= self.max_buckets {
                    return RateDecision::Allow;
                }
                self.buckets.insert(key, (now, 1));
                1
            }
        };

        if count > self.flood_hard_cap {
            RateDecision::FloodReject
        } else if count > self.quota_per_window {
            RateDecision::QuotaSampled
        } else {
            RateDecision::Allow
        }
    }

    pub fn check(&mut self, ip: IpAddr) -> RateDecision {
        self.check_at(ip, Instant::now())
    }

    pub fn bucket_count(&self) -> usize {
        self.buckets.len()
    }

    /// Number of buckets dropped when the table is full: one tenth of the cap, so the scan
    /// cost of `retain` is paid once per batch instead of once per request.
    fn eviction_batch(&self) -> usize {
        (self.max_buckets / 10).max(1)
    }

    /// Frees room for one new bucket.
    ///
    /// A spoofed-IP flood keeps the table pinned at `max_buckets`, so rescanning it for every
    /// oversized request would spend ~131k comparisons per packet while holding the collector's
    /// mutex. Expired buckets are pruned first; if the table is still full a bounded batch of
    /// arbitrary buckets is dropped, which makes the whole thing O(1) amortised per request
    /// (the full scan runs once per `eviction_batch` inserts) while keeping
    /// `buckets.len() <= max_buckets` at all times.
    fn make_room(&mut self, now: Instant) {
        if self.buckets.len() < self.max_buckets {
            return;
        }
        let window = self.window;
        self.buckets
            .retain(|_, (window_started, _)| now.duration_since(*window_started) < window);
        if self.buckets.len() < self.max_buckets {
            return;
        }
        let doomed: Vec<SaltedKey> = self
            .buckets
            .keys()
            .take(self.eviction_batch())
            .copied()
            .collect();
        for key in doomed {
            self.buckets.remove(&key);
        }
    }

    fn salt_hash(&self, ip: IpAddr) -> SaltedKey {
        let mut hasher = Sha256::new();
        hasher.update(self.salt);
        match ip {
            IpAddr::V4(v4) => hasher.update(v4.octets()),
            IpAddr::V6(v6) => hasher.update(v6.octets()),
        }
        let digest = hasher.finalize();
        let mut key = [0u8; 16];
        key.copy_from_slice(&digest[..16]);
        key
    }
}

fn fresh_salt() -> [u8; 16] {
    uuid::Uuid::new_v4().into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sc_core::limits::COLLECTOR_RATE_LIMIT_MAX_BUCKETS;

    fn ip(n: u32) -> IpAddr {
        IpAddr::from(std::net::Ipv4Addr::from(n.to_be_bytes()))
    }

    #[test]
    fn quota_threshold_sampled_and_flood_cap_rejected() {
        let mut limiter = SaltedIpRateLimiter::with_config(
            64,
            Duration::from_secs(60),
            Duration::from_secs(3600),
            3,
            5,
        );
        let now = Instant::now();
        let addr = ip(1);
        assert_eq!(limiter.check_at(addr, now), RateDecision::Allow);
        assert_eq!(limiter.check_at(addr, now), RateDecision::Allow);
        assert_eq!(limiter.check_at(addr, now), RateDecision::Allow);
        assert_eq!(limiter.check_at(addr, now), RateDecision::QuotaSampled);
        assert_eq!(limiter.check_at(addr, now), RateDecision::QuotaSampled);
        assert_eq!(limiter.check_at(addr, now), RateDecision::FloodReject);
        assert_eq!(limiter.check_at(addr, now), RateDecision::FloodReject);
    }

    #[test]
    fn strict_bucket_cap_never_exceeded() {
        let max_buckets = 32;
        let mut limiter = SaltedIpRateLimiter::with_config(
            max_buckets,
            Duration::from_secs(60),
            Duration::from_secs(3600),
            600,
            2400,
        );
        let now = Instant::now();
        for n in 0..(max_buckets as u32 + 500) {
            limiter.check_at(ip(n), now);
            assert!(limiter.bucket_count() <= max_buckets);
        }
        // Eviction is batched, so the table hovers just below the cap rather than tracking it.
        assert!(limiter.bucket_count() > max_buckets - limiter.eviction_batch());
        assert!(limiter.bucket_count() <= max_buckets);
    }

    #[test]
    fn full_table_eviction_is_bounded_not_a_full_scan() {
        let max_buckets = 100;
        let mut limiter = SaltedIpRateLimiter::with_config(
            max_buckets,
            Duration::from_secs(60),
            Duration::from_secs(3600),
            600,
            2400,
        );
        let now = Instant::now();
        for n in 0..max_buckets as u32 {
            limiter.check_at(ip(n), now);
        }
        assert_eq!(limiter.bucket_count(), max_buckets);
        assert_eq!(limiter.eviction_batch(), 10);

        // One request past the cap drops exactly one batch and then inserts its own bucket.
        limiter.check_at(ip(9_999), now);
        assert_eq!(limiter.bucket_count(), max_buckets - 10 + 1);

        // The next batch worth of inserts is absorbed without another full scan.
        for n in 0..9u32 {
            limiter.check_at(ip(10_000 + n), now);
            assert!(limiter.bucket_count() <= max_buckets);
        }
        assert_eq!(limiter.bucket_count(), max_buckets);
    }

    #[test]
    fn window_expiry_resets_counter() {
        let mut limiter = SaltedIpRateLimiter::with_config(
            8,
            Duration::from_secs(60),
            Duration::from_secs(3600),
            2,
            4,
        );
        let start = Instant::now();
        let addr = ip(7);
        assert_eq!(limiter.check_at(addr, start), RateDecision::Allow);
        assert_eq!(limiter.check_at(addr, start), RateDecision::Allow);
        assert_eq!(
            limiter.check_at(addr, start + Duration::from_secs(1)),
            RateDecision::QuotaSampled
        );
        assert_eq!(
            limiter.check_at(addr, start + Duration::from_secs(61)),
            RateDecision::Allow
        );
    }

    #[test]
    fn salt_rotation_clears_buckets_and_changes_salt() {
        let mut limiter = SaltedIpRateLimiter::with_config(
            8,
            Duration::from_secs(60),
            Duration::from_secs(3600),
            1,
            4,
        );
        let start = Instant::now();
        let addr = ip(9);
        limiter.check_at(addr, start);
        assert_eq!(limiter.bucket_count(), 1);
        let salt_before = limiter.salt;

        limiter.check_at(addr, start + Duration::from_secs(3_601));
        assert_ne!(limiter.salt, salt_before);
        assert_eq!(limiter.bucket_count(), 1);

        limiter.check_at(ip(10), start + Duration::from_secs(3_601));
        assert_eq!(limiter.bucket_count(), 2);
    }

    #[test]
    fn defaults_match_central_limits() {
        let limiter = SaltedIpRateLimiter::from_defaults();
        assert_eq!(limiter.max_buckets, COLLECTOR_RATE_LIMIT_MAX_BUCKETS);
        assert_eq!(limiter.quota_per_window, COLLECTOR_IP_QUOTA_PER_MIN);
        assert_eq!(limiter.flood_hard_cap, COLLECTOR_IP_FLOOD_HARD_CAP_PER_MIN);
        assert_eq!(limiter.buckets.len(), 0);
    }

    #[test]
    fn distinct_ips_hash_to_distinct_buckets() {
        let mut limiter = SaltedIpRateLimiter::with_config(
            16,
            Duration::from_secs(60),
            Duration::from_secs(3600),
            600,
            2400,
        );
        let now = Instant::now();
        limiter.check_at(ip(1), now);
        limiter.check_at(ip(2), now);
        limiter.check_at(IpAddr::from(std::net::Ipv6Addr::LOCALHOST), now);
        assert_eq!(limiter.bucket_count(), 3);
    }
}
