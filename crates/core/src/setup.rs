//! Setup document versioning, expiry, and server-clock validation (`docs/TRAFFIC-QUALITY.md` Part 1).

use crate::limits::SETUP_VALIDITY;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

pub fn aspect_for_format(format: &str) -> serde_json::Value {
    match format {
        "hero_carousel" => serde_json::json!({ "d": "21:9", "t": "16:9", "m": "4:5" }),
        "strip" => serde_json::json!({ "d": "8:1", "t": "6:1", "m": "4:1" }),
        "skyscraper" => serde_json::json!({ "d": "1:2", "t": "1:2", "m": "1:2" }),
        "honeypot" | "in_grid_sponsored" | "basket_sponsored" | "pdp_sponsored" | "corner_card"
        | "native_tile" => serde_json::json!({ "d": "1:1", "t": "1:1", "m": "1:1" }),
        _ => serde_json::json!({ "d": "16:9", "t": "16:9", "m": "1:1" }),
    }
}

/// Minimal payload published at `/v/{shop}.json` for non-blocking version & kill-switch checks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionCheckPayload {
    pub shop_id: i64,
    pub version: u64,
    pub kill: bool,
    pub server_time: DateTime<Utc>,
}

/// Versioned storefront setup document delivered inline or via CDN `/s/{shop}.json`.
///
/// The document has thirteen keys. Every key the SDK reads is a field here, so re-serializing a
/// compiled setup inside a publisher (`ShoptetPublisher`, `WebEmbedPublisher`, `ShopifyPublisher`)
/// round-trips it instead of silently stripping `shop`, `tenant_id`, `consent`, `collector` or
/// `sponsored_products` on the way to the CDN.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetupDocument {
    pub schema: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shop: Option<String>,
    pub shop_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<i64>,
    pub version: u64,
    pub published_at: DateTime<Utc>,
    pub valid_until: DateTime<Utc>,
    pub server_time: DateTime<Utc>,
    pub kill: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consent: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collector: Option<String>,
    pub placements: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sponsored_products: Option<serde_json::Value>,
}

impl SetupDocument {
    pub fn new(shop_id: i64, version: u64, now: DateTime<Utc>) -> Self {
        let valid_until = now + Duration::seconds(SETUP_VALIDITY.as_secs() as i64);
        Self {
            schema: 3,
            shop: None,
            shop_id,
            tenant_id: None,
            version,
            published_at: now,
            valid_until,
            server_time: now,
            kill: false,
            consent: None,
            collector: None,
            placements: Vec::new(),
            sponsored_products: None,
        }
    }

    /// Returns `true` when the setup is neither killed nor expired relative to server time.
    ///
    /// Using the CDN/server clock prevents wrong device clocks from reviving expired campaigns.
    pub fn is_usable_at(&self, server_now: DateTime<Utc>) -> bool {
        !self.kill && server_now <= self.valid_until
    }

    /// Checks whether a campaign/line-item schedule window is active at `server_now`.
    pub fn is_within_schedule(
        server_now: DateTime<Utc>,
        starts_at: Option<DateTime<Utc>>,
        ends_at: Option<DateTime<Utc>>,
    ) -> bool {
        if let Some(start) = starts_at {
            if server_now < start {
                return false;
            }
        }
        if let Some(end) = ends_at {
            if server_now > end {
                return false;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_expiry_and_kill_switch_respected() {
        let now = Utc::now();
        let mut doc = SetupDocument::new(42, 1, now);
        assert!(doc.is_usable_at(now + Duration::hours(12)));
        assert!(!doc.is_usable_at(now + Duration::hours(25)));

        doc.kill = true;
        assert!(!doc.is_usable_at(now));
    }

    #[test]
    fn every_compiled_key_survives_a_round_trip() {
        let now = Utc::now();
        let mut doc = SetupDocument::new(41, 7, now);
        doc.shop = Some("shop.example.cz".to_string());
        doc.tenant_id = Some(9);
        doc.consent = Some(serde_json::json!({ "mode": "full", "cmp": "cookiebot" }));
        doc.collector = Some("https://collector.merchant.example.eu/v1/e".to_string());
        doc.sponsored_products = Some(serde_json::json!({ "schema": 1, "items": [] }));
        doc.placements = vec![serde_json::json!({ "id": 101 })];

        let json = serde_json::to_string(&doc).expect("serialize the setup document");
        let decoded: SetupDocument =
            serde_json::from_str(&json).expect("deserialize the setup document");
        let reencoded = serde_json::to_value(&decoded).expect("re-serialize the setup document");
        let original = serde_json::to_value(&doc).expect("serialize the original document");
        assert_eq!(reencoded, original);
        assert_eq!(
            reencoded.as_object().map(|object| object.len()),
            Some(13),
            "all thirteen compiled keys are present"
        );
        for key in [
            "schema",
            "shop",
            "shop_id",
            "tenant_id",
            "version",
            "published_at",
            "valid_until",
            "server_time",
            "kill",
            "consent",
            "collector",
            "placements",
            "sponsored_products",
        ] {
            assert!(reencoded.get(key).is_some(), "{key} must survive");
        }

        let minimal = SetupDocument::new(41, 1, now);
        let minimal = serde_json::to_value(&minimal).expect("serialize a fresh document");
        for key in [
            "shop",
            "tenant_id",
            "consent",
            "collector",
            "sponsored_products",
        ] {
            assert!(
                minimal.get(key).is_none(),
                "an unset {key} is omitted rather than emitted as null"
            );
        }
    }

    #[test]
    fn schedule_window_checks_bounds() {
        let now = Utc::now();
        assert!(SetupDocument::is_within_schedule(
            now,
            Some(now - Duration::minutes(5)),
            Some(now + Duration::minutes(5)),
        ));
        assert!(!SetupDocument::is_within_schedule(
            now,
            Some(now + Duration::minutes(1)),
            None,
        ));
        assert!(!SetupDocument::is_within_schedule(
            now,
            None,
            Some(now - Duration::minutes(1)),
        ));
    }
}
