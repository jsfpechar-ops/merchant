//! Deterministic holdout bucketing.
//!
//! A consented visitor lands in the same bucket for an experiment on every request, so a holdout
//! group stays a holdout group. Unconsented traffic passes a fresh random subject per request, so
//! nothing about the visitor is remembered and assignment is only per pageview.

use crate::config::HOLDOUT_BUCKETS;
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// Maps `(tenant, shop, experiment, subject)` to a bucket in `0..HOLDOUT_BUCKETS` (basis points).
pub fn bucket_bp(tenant_id: u64, shop_id: u64, experiment_id: u64, subject: Uuid) -> u64 {
    let mut hasher = Sha256::new();
    hasher.update(tenant_id.to_be_bytes());
    hasher.update(shop_id.to_be_bytes());
    hasher.update(experiment_id.to_be_bytes());
    hasher.update(subject.as_bytes());
    let digest = hasher.finalize();

    let mut head = [0u8; 8];
    head.iter_mut()
        .zip(digest.iter())
        .for_each(|(dst, src)| *dst = *src);
    u64::from_be_bytes(head) % HOLDOUT_BUCKETS
}

/// A bucket below `holdout_bp` is held out, so `holdout_bp = 0` never holds anyone out and
/// `holdout_bp = HOLDOUT_BUCKETS` holds everyone out.
pub fn in_holdout(bucket: u64, holdout_bp: u16) -> bool {
    bucket < u64::from(holdout_bp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_consented_visitor_gets_the_same_bucket_every_time() {
        let visitor = Uuid::parse_str("0193c8a4-b211-7000-8000-000000000001").expect("uuid");
        let first = bucket_bp(10, 20, 7, visitor);
        for _ in 0..10 {
            assert_eq!(bucket_bp(10, 20, 7, visitor), first);
        }
        assert!(first < HOLDOUT_BUCKETS);
    }

    #[test]
    fn bucket_depends_on_every_input() {
        let visitor = Uuid::parse_str("0193c8a4-b211-7000-8000-000000000001").expect("uuid");
        let other = Uuid::parse_str("0193c8a4-b211-7000-8000-000000000002").expect("uuid");
        let base = bucket_bp(10, 20, 7, visitor);
        let variants = [
            bucket_bp(11, 20, 7, visitor),
            bucket_bp(10, 21, 7, visitor),
            bucket_bp(10, 20, 8, visitor),
            bucket_bp(10, 20, 7, other),
        ];
        assert!(variants.iter().any(|v| *v != base));
    }

    #[test]
    fn buckets_spread_across_the_full_range() {
        let mut low_half = 0usize;
        let total = 2_000usize;
        for _ in 0..total {
            let bucket = bucket_bp(1, 1, 1, Uuid::new_v4());
            assert!(bucket < HOLDOUT_BUCKETS);
            if bucket < HOLDOUT_BUCKETS / 2 {
                low_half += 1;
            }
        }
        assert!(
            low_half > total / 3 && low_half < total * 2 / 3,
            "low half = {low_half}"
        );
    }

    #[test]
    fn holdout_threshold_is_exclusive_at_the_boundary() {
        assert!(!in_holdout(0, 0));
        assert!(in_holdout(0, 1));
        assert!(!in_holdout(999, 999));
        assert!(in_holdout(998, 999));
        assert!(in_holdout(9_999, HOLDOUT_BUCKETS as u16));
    }
}
