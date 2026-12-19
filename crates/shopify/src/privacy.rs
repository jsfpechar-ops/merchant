//! Mandatory GDPR privacy webhooks: `customers/data_request`, `customers/redact` and
//! `shop/redact`.
//!
//! Shopify's automated app review posts each topic with a deliberately broken HMAC and expects
//! `401`, so verification is the first statement of the handler and happens before any database
//! work: a forged request costs one constant-time comparison. The payload is parsed into the three
//! fields the platform needs (`shop_domain`, `shop_id`, `data_request.id`); the `customer` object,
//! `orders_requested` and every other shopper field stay in the request body and are never read,
//! logged or stored. The audit row in `data_requests` records the request and the fact that this
//! app holds zero personal data.

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PRIVACY_PATH: &str = "/v1/webhooks/shopify/privacy";
pub const HMAC_HEADER: &str = "X-Shopify-Hmac-Sha256";
pub const SHOP_DOMAIN_HEADER: &str = "X-Shopify-Shop-Domain";
pub const TOPIC_HEADER: &str = "X-Shopify-Topic";
pub const API_VERSION_HEADER: &str = "X-Shopify-Api-Version";

pub const DATA_REQUEST_TOPIC: &str = "customers/data_request";
pub const CUSTOMERS_REDACT_TOPIC: &str = "customers/redact";
pub const SHOP_REDACT_TOPIC: &str = "shop/redact";

/// `data_requests.request_type` values from `0001_init.sql`.
pub const ACCESS_REQUEST_TYPE: &str = "access";
pub const ERASURE_REQUEST_TYPE: &str = "erasure";
pub const COMPLETED_STATUS: &str = "completed";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GdprTopic {
    CustomersDataRequest,
    CustomersRedact,
    ShopRedact,
}

impl GdprTopic {
    pub fn from_header(raw: &str) -> Option<Self> {
        match raw.trim() {
            DATA_REQUEST_TOPIC => Some(Self::CustomersDataRequest),
            CUSTOMERS_REDACT_TOPIC => Some(Self::CustomersRedact),
            SHOP_REDACT_TOPIC => Some(Self::ShopRedact),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::CustomersDataRequest => DATA_REQUEST_TOPIC,
            Self::CustomersRedact => CUSTOMERS_REDACT_TOPIC,
            Self::ShopRedact => SHOP_REDACT_TOPIC,
        }
    }

    /// `customers/data_request` is an access request; both redaction topics are erasures.
    pub fn request_type(self) -> &'static str {
        match self {
            Self::CustomersDataRequest => ACCESS_REQUEST_TYPE,
            Self::CustomersRedact | Self::ShopRedact => ERASURE_REQUEST_TYPE,
        }
    }

    /// `shop/redact` is the only topic that tears the install down.
    pub fn wipes_install(self) -> bool {
        matches!(self, Self::ShopRedact)
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct DataRequestRef {
    #[serde(default)]
    pub id: Option<i64>,
}

/// Only the platform fields are named. `customer`, `orders_requested`, `orders_to_redact` and any
/// shopper identifier are unknown to this struct, so serde drops them on the floor.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct GdprPayload {
    #[serde(default)]
    pub shop_domain: String,
    #[serde(default)]
    pub shop_id: Option<i64>,
    #[serde(default)]
    pub data_request: Option<DataRequestRef>,
}

impl GdprPayload {
    pub fn parse(body: &[u8]) -> anyhow::Result<Self> {
        let value: Value =
            serde_json::from_slice(body).map_err(|_| anyhow::anyhow!("malformed gdpr payload"))?;
        let payload: Self =
            serde_json::from_value(value).map_err(|_| anyhow::anyhow!("malformed gdpr payload"))?;
        if !valid_domain(&payload.shop_domain) {
            anyhow::bail!("the gdpr payload has no usable shop domain");
        }
        Ok(payload)
    }

    /// Shopify sends the shop domain in both places; a non-empty header must match the body.
    pub fn resolved_domain(&self, header: &str) -> Option<String> {
        let header = header.trim();
        if !header.is_empty() {
            let header = crate::client::validate_shop_domain(header).ok()?;
            let body = crate::client::validate_shop_domain(&self.shop_domain).ok()?;
            return (header == body).then_some(header);
        }
        crate::client::validate_shop_domain(&self.shop_domain).ok()
    }
}

fn valid_domain(raw: &str) -> bool {
    crate::client::validate_shop_domain(raw).is_ok()
}

/// Decodes the base64 `X-Shopify-Hmac-Sha256` header into exactly 32 bytes.
pub fn decode_signature(header: &str) -> Option<[u8; 32]> {
    let decoded = STANDARD.decode(header.trim()).ok()?;
    if decoded.len() != 32 {
        return None;
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&decoded);
    Some(out)
}

/// Constant-time HMAC-SHA256 verification over the raw body. Privacy webhooks are signed with the
/// app's client secret, not a per-shop key, so this never needs a database lookup.
pub fn verify(secret: &[u8], body: &[u8], header: &str) -> bool {
    if secret.is_empty() {
        return false;
    }
    match decode_signature(header) {
        Some(provided) => crate::webhooks::verify_signature(secret, body, provided),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &[u8] = b"shopify-app-secret";
    const DOMAIN: &str = "brand.myshopify.com";

    fn body() -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "shop_id": 954889,
            "shop_domain": DOMAIN,
            "customer": {
                "id": 191167,
                "email": "john@example.com",
                "phone": "555-625-1199"
            },
            "orders_requested": [299938, 280263, 220455],
            "orders_to_redact": [299938, 280263, 220455],
            "data_request": { "id": 999 }
        }))
        .expect("body")
    }

    fn signature(body: &[u8]) -> String {
        crate::webhooks::sign_body(SECRET, body).expect("sign")
    }

    #[test]
    fn the_three_topics_are_recognised_and_classified() {
        assert_eq!(
            GdprTopic::from_header("customers/data_request"),
            Some(GdprTopic::CustomersDataRequest)
        );
        assert_eq!(
            GdprTopic::from_header(" customers/redact "),
            Some(GdprTopic::CustomersRedact)
        );
        assert_eq!(
            GdprTopic::from_header("shop/redact"),
            Some(GdprTopic::ShopRedact)
        );
        assert_eq!(GdprTopic::from_header("orders/create"), None);
        assert_eq!(
            GdprTopic::CustomersDataRequest.request_type(),
            ACCESS_REQUEST_TYPE
        );
        assert_eq!(GdprTopic::CustomersRedact.request_type(), "erasure");
        assert_eq!(GdprTopic::ShopRedact.request_type(), "erasure");
        assert!(GdprTopic::ShopRedact.wipes_install());
        assert!(!GdprTopic::CustomersRedact.wipes_install());
        assert_eq!(GdprTopic::ShopRedact.as_str(), SHOP_REDACT_TOPIC);
    }

    #[test]
    fn a_valid_signature_passes_and_a_broken_one_does_not() {
        let body = body();
        let header = signature(&body);
        assert!(verify(SECRET, &body, &header));
        assert!(!verify(SECRET, &body, "not-base64!!"));
        assert!(!verify(SECRET, &body, &STANDARD.encode([0u8; 16])));
        assert!(!verify(b"another-secret", &body, &header));
        assert!(!verify(b"", &body, &header), "an empty secret never passes");
        let mut other = body.clone();
        other.push(b' ');
        assert!(!verify(SECRET, &other, &header));
    }

    #[test]
    fn the_payload_keeps_only_platform_fields() {
        let body = body();
        let payload = GdprPayload::parse(&body).expect("parse");
        assert_eq!(payload.shop_domain, DOMAIN);
        assert_eq!(payload.shop_id, Some(954_889));
        assert_eq!(payload.data_request.as_ref().and_then(|r| r.id), Some(999));

        let rendered = serde_json::to_string(&payload).expect("render");
        for hostile in [
            "john@example.com",
            "555-625-1199",
            "customer",
            "orders_requested",
        ] {
            assert!(
                !rendered.contains(hostile),
                "{hostile} must never survive parsing: {rendered}"
            );
        }
    }

    #[test]
    fn the_header_domain_must_match_and_junk_is_refused() {
        let payload = GdprPayload::parse(&body()).expect("parse");
        assert_eq!(
            payload.resolved_domain(" BRAND.MYSHOPIFY.COM ").as_deref(),
            Some(DOMAIN)
        );
        assert_eq!(payload.resolved_domain("  ").as_deref(), Some(DOMAIN));
        assert_eq!(
            payload.resolved_domain("other.myshopify.com"),
            None,
            "a mismatched header is never authoritative"
        );
        assert_eq!(payload.resolved_domain("evil.example.com/shop"), None);

        let mismatch = GdprPayload {
            shop_domain: "b.myshopify.com".to_string(),
            ..GdprPayload::default()
        };
        assert_eq!(mismatch.resolved_domain("a.myshopify.com"), None);

        for domain in ["", "evil.example.com"] {
            let broken =
                serde_json::to_vec(&serde_json::json!({ "shop_domain": domain })).expect("body");
            assert!(GdprPayload::parse(&broken).is_err());
        }
        assert!(GdprPayload::parse(b"not json").is_err());
    }
}
