//! Bounded FIFO `event_id` deduplication ring for `sc-event-sink`.
//!
//! ClickHouse `agg_hourly_mv` aggregates every inserted block immediately before
//! `ReplacingMergeTree` merges duplicates asynchronously. Filtering cross-batch
//! `event_id` retries upstream prevents `agg_hourly` sums from inflating while
//! keeping invalid traffic (GIVT/SIVT) intact for auditability.

use sc_core::event::Event;
use std::collections::{HashSet, VecDeque};
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct RecentEventDedup {
    capacity: usize,
    ring: VecDeque<Uuid>,
    seen: HashSet<Uuid>,
}

impl RecentEventDedup {
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity,
            ring: VecDeque::with_capacity(capacity.min(4096)),
            seen: HashSet::with_capacity(capacity.min(4096)),
        }
    }

    pub fn len(&self) -> usize {
        self.seen.len()
    }

    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }

    /// Returns `true` if `event_id` is new (and records it); `false` if already seen in window.
    pub fn insert(&mut self, event_id: Uuid) -> bool {
        if self.capacity == 0 {
            return true;
        }
        if !self.seen.insert(event_id) {
            return false;
        }
        if self.ring.len() == self.capacity {
            if let Some(oldest) = self.ring.pop_front() {
                self.seen.remove(&oldest);
            }
        }
        self.ring.push_back(event_id);
        true
    }

    /// Filters a batch of events in-place order, returning `(unique_events, dropped_duplicates)`
    /// and recording the surviving IDs in the ring.
    pub fn filter_batch(&mut self, events: Vec<Event>) -> (Vec<Event>, usize) {
        let mut unique = Vec::with_capacity(events.len());
        let mut dropped = 0usize;
        for ev in events {
            if self.insert(ev.event_id) {
                unique.push(ev);
            } else {
                dropped += 1;
            }
        }
        (unique, dropped)
    }

    /// Filters a batch against both previously committed IDs and intra-batch duplicates
    /// without mutating the ring, so callers can defer [`Self::commit`] until ClickHouse
    /// and Parquet writes succeed.
    pub fn prepare_batch(&self, events: Vec<Event>) -> (Vec<Event>, usize) {
        let mut batch_seen = HashSet::with_capacity(events.len());
        let mut unique = Vec::with_capacity(events.len());
        let mut dropped = 0usize;
        for ev in events {
            if self.seen.contains(&ev.event_id) || !batch_seen.insert(ev.event_id) {
                dropped += 1;
            } else {
                unique.push(ev);
            }
        }
        (unique, dropped)
    }

    /// Commits previously prepared `event_id`s into the ring after downstream persistence succeeds.
    pub fn commit(&mut self, ids: impl IntoIterator<Item = Uuid>) {
        for id in ids {
            let _ = self.insert(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use sc_core::event::*;

    fn event_with_id(event_id: Uuid) -> Event {
        Event {
            schema_version: EVENT_SCHEMA_V1,
            event_id,
            event_time: Utc::now(),
            client_time: Utc::now(),
            tenant_id: 1,
            shop_id: 2,
            event_type: EventType::Render,
            placement_id: 3,
            format: Format::HeroCarousel,
            campaign_id: 4,
            line_item_id: 5,
            creative_id: 6,
            sponsor_id: 0,
            product_id: String::new(),
            slot_index: 0,
            impression_id: Uuid::now_v7(),
            page_type: PageType::Home,
            page_path: "/".to_string(),
            device_class: DeviceClass::Desktop,
            viewport_w: 1440,
            country: "CZ".to_string(),
            traffic_source: "direct".to_string(),
            consent_state: ConsentState::Aggregate,
            gdpr_applies: GdprApplies::Yes,
            consent_string_status: ConsentStringStatus::None,
            cmp_id: 0,
            personal_data_allowed: false,
            visitor_id: None,
            session_id: None,
            ivt_flags: 0,
            traffic_class: TrafficClass::Valid,
            decision_source: DecisionSource::Static,
            order_id: String::new(),
            revenue_minor: 0,
            currency: "CZK".to_string(),
            verified: false,
            sdk_version: "0.1.0".to_string(),
            setup_version: 1,
            creative_hash: "abc123".to_string(),
            propensity: 1.0,
        }
    }

    #[test]
    fn intra_batch_duplicate_event_id_is_dropped() {
        let mut dedup = RecentEventDedup::with_capacity(16);
        let dup = Uuid::now_v7();
        let other = Uuid::now_v7();

        let (unique, dropped) = dedup.filter_batch(vec![
            event_with_id(dup),
            event_with_id(other),
            event_with_id(dup),
        ]);

        assert_eq!(dropped, 1);
        assert_eq!(unique.len(), 2);
        assert_eq!(unique[0].event_id, dup);
        assert_eq!(unique[1].event_id, other);
    }

    #[test]
    fn cross_batch_duplicate_event_id_is_dropped() {
        let mut dedup = RecentEventDedup::with_capacity(16);
        let id_a = Uuid::now_v7();
        let id_b = Uuid::now_v7();

        let (batch1, dropped1) = dedup.filter_batch(vec![event_with_id(id_a)]);
        assert_eq!(batch1.len(), 1);
        assert_eq!(dropped1, 0);

        let (batch2, dropped2) = dedup.filter_batch(vec![event_with_id(id_a), event_with_id(id_b)]);
        assert_eq!(dropped2, 1);
        assert_eq!(batch2.len(), 1);
        assert_eq!(batch2[0].event_id, id_b);
    }

    #[test]
    fn ring_evicts_oldest_entry_when_capacity_exceeded() {
        let mut dedup = RecentEventDedup::with_capacity(4);
        let ids: Vec<Uuid> = (0..5).map(|_| Uuid::now_v7()).collect();

        for &id in &ids {
            assert!(dedup.insert(id));
        }
        assert_eq!(dedup.len(), 4);

        // u2..=u5 stay deduplicated while u1 was evicted.
        assert!(!dedup.insert(ids[1]));
        assert!(!dedup.insert(ids[2]));
        assert!(!dedup.insert(ids[3]));
        assert!(!dedup.insert(ids[4]));
        assert!(dedup.insert(ids[0]));
    }

    #[test]
    fn prepare_batch_does_not_commit_until_explicit_commit() {
        let mut dedup = RecentEventDedup::with_capacity(16);
        let id_b = Uuid::now_v7();

        let (first_attempt, dropped) =
            dedup.prepare_batch(vec![event_with_id(id_b), event_with_id(id_b)]);
        assert_eq!(first_attempt.len(), 1);
        assert_eq!(dropped, 1);
        assert!(dedup.is_empty());

        // Simulated ClickHouse failure: retry still sees id_b as new.
        let (retry_attempt, retry_dropped) = dedup.prepare_batch(vec![event_with_id(id_b)]);
        assert_eq!(retry_attempt.len(), 1);
        assert_eq!(retry_dropped, 0);

        // After success, commit suppresses future duplicates.
        dedup.commit(retry_attempt.iter().map(|e| e.event_id));
        let (after_commit, after_dropped) = dedup.prepare_batch(vec![event_with_id(id_b)]);
        assert!(after_commit.is_empty());
        assert_eq!(after_dropped, 1);
    }
}
