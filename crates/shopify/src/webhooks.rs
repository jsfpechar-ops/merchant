//! Shopify push webhook parsing and base64 HMAC-SHA256 verification.
//!
//! The signature is checked against the raw body bytes with a constant-time comparison before any
//! database lookup, so a forged request costs one HMAC and never touches Postgres. The handler
//! never calls the Shopify GraphQL Admin API: an inventory update for a non-advertised SKU must
//! cost 0 points.

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use hmac::{Hmac, KeyInit, Mac};
use sc_core::money::{currency_decimals, parse_decimal_to_minor};
use serde::{Deserialize, Deserializer};
use sha2::Sha256;
use subtle::ConstantTimeEq;

pub const HMAC_HEADER: &str = "X-Shopify-Hmac-Sha256";
pub const SHOP_DOMAIN_HEADER: &str = "X-Shopify-Shop-Domain";
pub const TOPIC_HEADER: &str = "X-Shopify-Topic";
pub const WEBHOOK_PATH: &str = "/v1/webhooks/shopify";
pub const PRODUCT_UPDATE_TOPIC: &str = "products/update";
pub const PRODUCT_DELETE_TOPIC: &str = "products/delete";
pub const INVENTORY_LEVEL_TOPIC: &str = "inventory_levels/update";

/// Decodes the base64 `X-Shopify-Hmac-Sha256` header into exactly 32 bytes.
pub fn decode_base64_signature(header: &str) -> Option<[u8; 32]> {
    let decoded = STANDARD.decode(header.trim()).ok()?;
    if decoded.len() != 32 {
        return None;
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&decoded);
    Some(out)
}

/// Constant-time HMAC-SHA256 verification over the raw request body.
pub fn verify_signature(secret: &[u8], body: &[u8], provided: [u8; 32]) -> bool {
    let mut mac = match Hmac::<Sha256>::new_from_slice(secret) {
        Ok(mac) => mac,
        Err(_) => return false,
    };
    mac.update(body);
    mac.finalize()
        .into_bytes()
        .as_slice()
        .ct_eq(&provided)
        .into()
}

/// Computes the expected base64 digest (diagnostics and integration tests).
pub fn sign_body(secret: &[u8], body: &[u8]) -> Option<String> {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).ok()?;
    mac.update(body);
    Some(STANDARD.encode(mac.finalize().into_bytes().as_slice()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShopifyEvent {
    ProductUpdate,
    ProductDelete,
    OrderCreate,
    OrderCancelled,
    /// A GDPR privacy topic delivered to the store webhook path instead of its own route. The store
    /// route rejects it rather than acknowledging without the required erasure work.
    Privacy(crate::privacy::GdprTopic),
    Ignored,
}

/// `products/*`, `orders/create`, `orders/cancelled`, the three GDPR topics, and everything else
/// (`inventory_levels/update` included).
pub fn classify_topic(topic: &str) -> ShopifyEvent {
    match topic.trim() {
        PRODUCT_UPDATE_TOPIC => ShopifyEvent::ProductUpdate,
        PRODUCT_DELETE_TOPIC => ShopifyEvent::ProductDelete,
        crate::orders::ORDER_CREATE_TOPIC => ShopifyEvent::OrderCreate,
        crate::orders::ORDER_CANCELLED_TOPIC => ShopifyEvent::OrderCancelled,
        other => match crate::privacy::GdprTopic::from_header(other) {
            Some(topic) => ShopifyEvent::Privacy(topic),
            None => ShopifyEvent::Ignored,
        },
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ShopifyProduct {
    #[serde(deserialize_with = "id_or_string")]
    pub id: String,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub variants: Vec<ShopifyVariant>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ShopifyVariant {
    #[serde(default)]
    pub price: Option<String>,
    /// Shopify merchants often leave a stale `compare_at_price`; it is never an Omnibus reference.
    #[serde(default)]
    pub compare_at_price: Option<String>,
    #[serde(default)]
    pub inventory_quantity: Option<i64>,
    #[serde(default)]
    pub inventory_policy: Option<String>,
}

fn id_or_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Number(u64),
        Text(String),
    }

    Ok(match Raw::deserialize(deserializer)? {
        Raw::Number(value) => value.to_string(),
        Raw::Text(value) => value.trim().to_string(),
    })
}

impl ShopifyProduct {
    /// `in_stock` is `status == "active"` and at least one variant is buyable.
    pub fn in_stock(&self) -> bool {
        let active = self
            .status
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .map(|status| status == "active")
            .unwrap_or(false);
        active
            && self.variants.iter().any(|variant| {
                variant.inventory_quantity.unwrap_or(0) > 0
                    || variant
                        .inventory_policy
                        .as_deref()
                        .map(str::trim)
                        .map(str::to_ascii_lowercase)
                        .map(|policy| policy == "continue")
                        .unwrap_or(false)
            })
    }

    /// Cheapest variant price in integer minor units.
    pub fn price_minor(&self, currency: &str) -> anyhow::Result<Option<i64>> {
        let mut cheapest: Option<i64> = None;
        for variant in &self.variants {
            let Some(raw) = variant.price.as_deref() else {
                continue;
            };
            if raw.trim().is_empty() {
                continue;
            }
            let minor = parse_decimal_to_minor(raw, currency_decimals(currency))?;
            cheapest = Some(cheapest.map_or(minor, |current| current.min(minor)));
        }
        Ok(cheapest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &[u8] = b"shopify-webhook-key";

    #[test]
    fn base64_signatures_decode_and_reject_junk() {
        let digest = sign_body(SECRET, b"payload").expect("sign");
        assert!(decode_base64_signature(&digest).is_some());
        assert!(decode_base64_signature("").is_none());
        assert!(decode_base64_signature("not base64!!").is_none());
        assert!(decode_base64_signature("AAAA").is_none(), "wrong length");
        assert!(decode_base64_signature(&STANDARD.encode([0u8; 16])).is_none());
    }

    #[test]
    fn hmac_verification_is_constant_time_and_exact() {
        let body = br#"{"id":8912345678901}"#;
        let good =
            decode_base64_signature(&sign_body(SECRET, body).expect("sign")).expect("decode");
        assert!(verify_signature(SECRET, body, good));
        assert!(!verify_signature(SECRET, b"other", good));
        assert!(!verify_signature(b"another-key", body, good));
    }

    #[test]
    fn topics_are_classified_without_any_lookup() {
        assert_eq!(
            classify_topic("products/update"),
            ShopifyEvent::ProductUpdate
        );
        assert_eq!(
            classify_topic("products/delete"),
            ShopifyEvent::ProductDelete
        );
        assert_eq!(
            classify_topic("inventory_levels/update"),
            ShopifyEvent::Ignored,
            "inventory updates carry no product id and cost 0 GraphQL points"
        );
        assert_eq!(classify_topic("orders/create"), ShopifyEvent::OrderCreate);
        assert_eq!(
            classify_topic("orders/cancelled"),
            ShopifyEvent::OrderCancelled
        );
        assert_eq!(
            classify_topic("shop/redact"),
            ShopifyEvent::Privacy(crate::privacy::GdprTopic::ShopRedact)
        );
        assert_eq!(
            classify_topic("customers/redact"),
            ShopifyEvent::Privacy(crate::privacy::GdprTopic::CustomersRedact)
        );
    }

    #[test]
    fn a_sold_out_product_is_out_of_stock() {
        let sold_out: ShopifyProduct = serde_json::from_str(
            r#"{"id": 8912345678901, "status": "active", "variants": [
                {"id": 1, "price": "1299.00", "compare_at_price": null,
                 "inventory_quantity": 0, "inventory_policy": "deny"}]}"#,
        )
        .expect("parse");
        assert!(!sold_out.in_stock());
        assert_eq!(sold_out.id, "8912345678901");
        assert_eq!(sold_out.price_minor("CZK").ok(), Some(Some(129_900)));
    }

    #[test]
    fn any_buyable_variant_keeps_the_product_in_stock() {
        let product: ShopifyProduct = serde_json::from_str(
            r#"{"id": "2", "status": "active", "variants": [
                {"price": "800.00", "inventory_quantity": 0, "inventory_policy": "deny"},
                {"price": "900.00", "inventory_quantity": 3, "inventory_policy": "deny"}]}"#,
        )
        .expect("parse");
        assert!(product.in_stock());
        assert_eq!(
            product.price_minor("CZK").ok(),
            Some(Some(80_000)),
            "the cheapest variant price wins"
        );

        let continuing: ShopifyProduct = serde_json::from_str(
            r#"{"id": "3", "status": "active", "variants": [
                {"price": "1.00", "inventory_quantity": 0, "inventory_policy": "continue"}]}"#,
        )
        .expect("parse");
        assert!(continuing.in_stock(), "backorder policy keeps selling");

        let draft: ShopifyProduct = serde_json::from_str(
            r#"{"id": "4", "status": "draft", "variants": [
                {"price": "1.00", "inventory_quantity": 5}]}"#,
        )
        .expect("parse");
        assert!(!draft.in_stock(), "a draft product is never advertised");
    }

    #[test]
    fn compare_at_price_is_never_treated_as_an_omnibus_reference() {
        let product: ShopifyProduct = serde_json::from_str(
            r#"{"id": "5", "status": "active", "variants": [
                {"price": "800.00", "compare_at_price": "1000.00",
                 "inventory_quantity": 4, "inventory_policy": "deny"}]}"#,
        )
        .expect("parse");
        assert_eq!(product.price_minor("CZK").ok(), Some(Some(80_000)));
        assert_eq!(
            product.variants[0].compare_at_price.as_deref(),
            Some("1000.00"),
            "the raw field is parsed but never promoted to a was price"
        );
    }

    #[test]
    fn prices_use_the_currency_minor_units() {
        let kwd: ShopifyProduct =
            serde_json::from_str(r#"{"id":"7","status":"active","variants":[{"price":"1.234"}]}"#)
                .expect("parse");
        assert_eq!(kwd.price_minor("KWD").ok(), Some(Some(1_234)));

        let jpy: ShopifyProduct =
            serde_json::from_str(r#"{"id":"8","status":"active","variants":[{"price":"1299"}]}"#)
                .expect("parse");
        assert_eq!(jpy.price_minor("JPY").ok(), Some(Some(1_299)));
    }

    #[test]
    fn junk_prices_fail_without_floats() {
        let product: ShopifyProduct = serde_json::from_str(
            r#"{"id": "6", "status": "active", "variants": [{"price": "1e5", "inventory_quantity": 1}]}"#,
        )
        .expect("parse");
        assert!(product.price_minor("CZK").is_err());
    }
}
