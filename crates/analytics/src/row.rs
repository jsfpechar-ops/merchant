//! ClickHouse row representation mapped 1:1 to `events` in `0001_events_and_agg_hourly.sql`.

use chrono::{DateTime, Utc};
use clickhouse::Row;
use sc_core::event::Event;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Row, Serialize, Deserialize)]
pub struct EventRow {
    #[serde(with = "clickhouse::serde::uuid")]
    pub event_id: Uuid,
    #[serde(with = "clickhouse::serde::chrono::datetime64::millis")]
    pub event_time: DateTime<Utc>,
    #[serde(with = "clickhouse::serde::chrono::datetime64::millis")]
    pub client_time: DateTime<Utc>,
    pub tenant_id: u64,
    pub shop_id: u64,
    pub event_type: String,
    pub placement_id: u64,
    pub format: String,
    pub campaign_id: u64,
    pub line_item_id: u64,
    pub creative_id: u64,
    pub sponsor_id: u64,
    pub product_id: String,
    pub slot_index: u8,
    #[serde(with = "clickhouse::serde::uuid")]
    pub impression_id: Uuid,
    pub page_type: String,
    pub page_path: String,
    pub device_class: String,
    pub viewport_w: u16,
    pub country: [u8; 2],
    pub traffic_source: String,
    pub consent_state: String,
    pub gdpr_applies: String,
    pub consent_string_status: String,
    pub cmp_id: u16,
    pub personal_data_allowed: u8,
    #[serde(with = "clickhouse::serde::uuid::option")]
    pub visitor_id: Option<Uuid>,
    #[serde(with = "clickhouse::serde::uuid::option")]
    pub session_id: Option<Uuid>,
    pub ivt_flags: u32,
    pub traffic_class: String,
    pub decision_source: String,
    pub order_id: String,
    pub revenue_minor: i64,
    pub currency: [u8; 3],
    pub verified: u8,
    pub sdk_version: String,
    pub setup_version: u64,
    pub creative_hash: String,
    pub propensity: f32,
}

fn fixed_country(s: &str) -> [u8; 2] {
    let b = s.as_bytes();
    if b.len() == 2 && b.is_ascii() {
        [b[0].to_ascii_uppercase(), b[1].to_ascii_uppercase()]
    } else {
        *b"XX"
    }
}

fn fixed_currency(s: &str) -> [u8; 3] {
    let b = s.as_bytes();
    if b.len() == 3 && b.is_ascii() {
        [
            b[0].to_ascii_uppercase(),
            b[1].to_ascii_uppercase(),
            b[2].to_ascii_uppercase(),
        ]
    } else {
        *b"XXX"
    }
}

impl From<&Event> for EventRow {
    fn from(e: &Event) -> Self {
        Self {
            event_id: e.event_id,
            event_time: e.event_time,
            client_time: e.client_time,
            tenant_id: e.tenant_id,
            shop_id: e.shop_id,
            event_type: e.event_type.as_str().to_string(),
            placement_id: e.placement_id,
            format: e.format.as_str().to_string(),
            campaign_id: e.campaign_id,
            line_item_id: e.line_item_id,
            creative_id: e.creative_id,
            sponsor_id: e.sponsor_id,
            product_id: e.product_id.clone(),
            slot_index: e.slot_index,
            impression_id: e.impression_id,
            page_type: e.page_type.as_str().to_string(),
            page_path: e.page_path.clone(),
            device_class: e.device_class.as_str().to_string(),
            viewport_w: e.viewport_w,
            country: fixed_country(&e.country),
            traffic_source: e.traffic_source.clone(),
            consent_state: e.consent_state.as_str().to_string(),
            gdpr_applies: e.gdpr_applies.as_str().to_string(),
            consent_string_status: e.consent_string_status.as_str().to_string(),
            cmp_id: e.cmp_id,
            personal_data_allowed: u8::from(e.personal_data_allowed),
            visitor_id: e.visitor_id,
            session_id: e.session_id,
            ivt_flags: e.ivt_flags,
            traffic_class: e.traffic_class.as_str().to_string(),
            decision_source: e.decision_source.as_str().to_string(),
            order_id: e.order_id.clone(),
            revenue_minor: e.revenue_minor,
            currency: fixed_currency(&e.currency),
            verified: u8::from(e.verified),
            sdk_version: e.sdk_version.clone(),
            setup_version: e.setup_version,
            creative_hash: e.creative_hash.clone(),
            propensity: e.propensity,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_string_helpers_normalize_cleanly() {
        assert_eq!(fixed_country("cz"), *b"CZ");
        assert_eq!(fixed_country(""), *b"XX");
        assert_eq!(fixed_currency("czk"), *b"CZK");
        assert_eq!(fixed_currency("invalid"), *b"XXX");
    }
}
