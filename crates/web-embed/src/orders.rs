//! Generic order ingestion for any website (`POST /v1/orders`).
//!
//! Two paths, and the difference is billing, not convenience:
//!
//! * **Signed** — a server-to-server call carrying `X-SC-Signature` (hex HMAC-SHA256 of the raw body,
//!   keyed with `catalog_feeds.encrypted_hmac_key`). Stored `verified = TRUE` and therefore eligible
//!   for verified CPA billing.
//! * **Reported** — the shop's own thank-you page, with no signature but a registered
//!   `shop_domains` origin. Stored `verified = FALSE` and **never** billed as a verified CPA.
//!
//! A signature that is present but wrong is a `401`, never a silent downgrade to the reported path.

use async_trait::async_trait;
use chrono::Utc;
use sc_core::hmac::verify_hex_hmac_sha256;
use sc_core::{Order, OrderSource, Shop, TenantId};
use sc_db::repos::orders::{self, VerifiedOrderInput};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

pub const SIGNATURE_HEADER: &str = "X-SC-Signature";
pub const ORDERS_PATH: &str = "/v1/orders";
pub const MAX_ORDER_BODY_BYTES: usize = 32 * 1024;
pub const MAX_ORDER_ITEMS: usize = 100;
pub const MAX_EXTERNAL_ID_LEN: usize = 128;
pub const MAX_PRODUCT_ID_LEN: usize = 64;
/// 1 billion in minor units — a guard against a fat-fingered amount, not a business limit.
pub const MAX_REVENUE_MINOR: i64 = 100_000_000_000;

/// The `POST /v1/orders` body, exactly as documented (`deny_unknown_fields`, so an SDK change that
/// adds a field fails loudly at `400` instead of silently dropping it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrderPayload {
    pub shop_id: i64,
    pub external_id: String,
    pub revenue_minor: i64,
    pub currency: String,
    #[serde(default)]
    pub items: Vec<OrderItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrderItem {
    #[serde(default)]
    pub product_id: String,
}

/// Why an order body was refused. Every variant maps to a `4xx`, never to a stored order.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OrderRejection {
    #[error("the order body exceeds {MAX_ORDER_BODY_BYTES} bytes")]
    TooLarge,
    #[error("invalid order body: {0}")]
    Malformed(String),
    #[error("the order needs a shop_id, an external_id, a currency and a non-negative amount")]
    Incomplete,
    #[error("the order carries more than {MAX_ORDER_ITEMS} items")]
    TooManyItems,
    #[error("the signature header is not a hex HMAC-SHA256 digest")]
    BadSignatureFormat,
}

impl OrderPayload {
    pub fn parse(body: &[u8]) -> Result<Self, OrderRejection> {
        if body.len() > MAX_ORDER_BODY_BYTES {
            return Err(OrderRejection::TooLarge);
        }
        let payload: Self = serde_json::from_slice(body)
            .map_err(|error| OrderRejection::Malformed(error.to_string()))?;
        payload.validate()?;
        Ok(payload)
    }

    pub fn validate(&self) -> Result<(), OrderRejection> {
        let external_id = self.external_id.trim();
        if self.shop_id <= 0
            || external_id.is_empty()
            || external_id.chars().count() > MAX_EXTERNAL_ID_LEN
            || self.currency.trim().chars().count() != 3
            || !self
                .currency
                .trim()
                .chars()
                .all(|c| c.is_ascii_alphabetic())
            || self.revenue_minor < 0
            || self.revenue_minor > MAX_REVENUE_MINOR
        {
            return Err(OrderRejection::Incomplete);
        }
        if self.items.len() > MAX_ORDER_ITEMS {
            return Err(OrderRejection::TooManyItems);
        }
        if self
            .items
            .iter()
            .any(|item| item.product_id.chars().count() > MAX_PRODUCT_ID_LEN)
        {
            return Err(OrderRejection::Incomplete);
        }
        Ok(())
    }

    /// The `orders.items_json` value: only product ids, never anything that identifies the shopper.
    pub fn items_json(&self) -> serde_json::Value {
        serde_json::to_value(&self.items).unwrap_or_else(|_| serde_json::Value::Array(Vec::new()))
    }
}

/// Whether a body may be stored as a verified order.
///
/// * A signature header always has to verify — a malformed or wrong digest is a hard rejection.
/// * Without a header the order is accepted only as *reported*, and only when the request came from
///   a registered domain of the same shop.
pub fn authorize(
    hmac_key: Option<&[u8]>,
    body: &[u8],
    signature_header: Option<&str>,
    origin: Option<&str>,
    domain_matches: bool,
) -> Result<bool, OrderRejection> {
    match signature_header
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(header) => {
            let key = hmac_key.ok_or(OrderRejection::BadSignatureFormat)?;
            if verify_hex_hmac_sha256(key, body, header) {
                Ok(true)
            } else {
                Err(OrderRejection::BadSignatureFormat)
            }
        }
        None => {
            if not_usable(origin) || !domain_matches {
                return Err(OrderRejection::Incomplete);
            }
            Ok(false)
        }
    }
}

fn not_usable(origin: Option<&str>) -> bool {
    origin.map(|value| value.trim().is_empty()).unwrap_or(true)
}

/// Stores an order after [`authorize`] decided whether it is verified.
pub async fn store(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    payload: &OrderPayload,
    verified: bool,
) -> anyhow::Result<i64> {
    let input = VerifiedOrderInput::new(
        shop_id,
        payload.external_id.trim(),
        payload.revenue_minor,
        payload.currency.trim().to_ascii_uppercase(),
        payload.items_json(),
        Utc::now(),
    );
    if verified {
        orders::upsert_verified_order(pool, tenant_id, &input).await
    } else {
        orders::upsert_reported_order(pool, tenant_id, &input).await
    }
}

/// The `OrderSource` implementation the worker uses.
///
/// The trait carries no HTTP headers, so the caller has already verified the request and states the
/// outcome in the payload's `"verified"` flag; it defaults to `false`, which can only ever
/// under-bill, never over-bill.
pub struct WebEmbedOrderSource {
    pool: PgPool,
}

impl WebEmbedOrderSource {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl OrderSource for WebEmbedOrderSource {
    async fn ingest(&self, shop: &Shop, raw: serde_json::Value) -> sc_core::Result<Option<Order>> {
        let verified = raw
            .get("verified")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let payload: OrderPayload = serde_json::from_value(raw)
            .map_err(|error| anyhow::anyhow!("invalid web-embed order payload: {error}"))?;
        payload
            .validate()
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        store(&self.pool, shop.tenant_id, shop.id, &payload, verified)
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        Ok(Some(Order {
            external_id: payload.external_id.trim().to_string(),
            revenue_minor: payload.revenue_minor,
            currency: payload.currency.trim().to_ascii_uppercase(),
            verified,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &[u8] = b"web-embed-order-key";

    fn body() -> Vec<u8> {
        br#"{"shop_id":7,"external_id":"ORD-1","revenue_minor":249900,"currency":"CZK","items":[{"product_id":"SKU-1"}]}"#.to_vec()
    }

    #[test]
    fn the_documented_body_parses() {
        let payload = OrderPayload::parse(&body()).expect("parse");
        assert_eq!(payload.shop_id, 7);
        assert_eq!(payload.revenue_minor, 249_900);
        assert_eq!(payload.currency, "CZK");
        assert_eq!(payload.items[0].product_id, "SKU-1");
        assert!(payload.items_json().is_array());
    }

    #[test]
    fn unknown_fields_and_oversized_bodies_are_refused() {
        let unknown =
            br#"{"shop_id":7,"external_id":"a","revenue_minor":1,"currency":"CZK","customer":"x"}"#;
        assert!(matches!(
            OrderPayload::parse(unknown),
            Err(OrderRejection::Malformed(_))
        ));
        let big = vec![b'x'; MAX_ORDER_BODY_BYTES + 1];
        assert_eq!(OrderPayload::parse(&big), Err(OrderRejection::TooLarge));
    }

    #[test]
    fn incomplete_amounts_and_currencies_are_refused() {
        for bad in [
            br#"{"shop_id":7,"external_id":"","revenue_minor":1,"currency":"CZK"}"#.as_slice(),
            br#"{"shop_id":0,"external_id":"a","revenue_minor":1,"currency":"CZK"}"#.as_slice(),
            br#"{"shop_id":7,"external_id":"a","revenue_minor":-1,"currency":"CZK"}"#.as_slice(),
            br#"{"shop_id":7,"external_id":"a","revenue_minor":1,"currency":"CZKX"}"#.as_slice(),
            br#"{"shop_id":7,"external_id":"a","revenue_minor":1,"currency":"1ZK"}"#.as_slice(),
            br#"{"shop_id":7,"external_id":"a","revenue_minor":999999999999999,"currency":"CZK"}"#
                .as_slice(),
        ] {
            assert!(
                OrderPayload::parse(bad).is_err(),
                "{:?}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn a_valid_signature_is_verified() {
        let header =
            sc_core::hmac::to_hex(&sc_core::hmac::sign_hmac_sha256(KEY, &body()).expect("sign"));
        assert_eq!(
            authorize(Some(KEY), &body(), Some(&header), None, false),
            Ok(true)
        );
    }

    #[test]
    fn a_wrong_or_malformed_signature_is_a_hard_rejection() {
        let header = sc_core::hmac::to_hex(
            &sc_core::hmac::sign_hmac_sha256(b"other-key", &body()).expect("sign"),
        );
        assert_eq!(
            authorize(Some(KEY), &body(), Some(&header), None, false),
            Err(OrderRejection::BadSignatureFormat)
        );
        assert_eq!(
            authorize(
                Some(KEY),
                &body(),
                Some("not-hex"),
                Some("https://shop.example.cz"),
                true
            ),
            Err(OrderRejection::BadSignatureFormat)
        );
        // A signature with no key configured cannot be trusted either.
        assert_eq!(
            authorize(
                None,
                &body(),
                Some(&header),
                Some("https://shop.example.cz"),
                true
            ),
            Err(OrderRejection::BadSignatureFormat)
        );
    }

    #[test]
    fn an_unsigned_order_is_only_accepted_as_reported_from_a_registered_origin() {
        assert_eq!(
            authorize(None, &body(), None, Some("https://shop.example.cz"), true),
            Ok(false)
        );
        assert_eq!(
            authorize(None, &body(), None, Some("https://evil.test"), false),
            Err(OrderRejection::Incomplete)
        );
        assert_eq!(
            authorize(None, &body(), None, None, true),
            Err(OrderRejection::Incomplete)
        );
        assert_eq!(
            authorize(None, &body(), Some("  "), None, true),
            Err(OrderRejection::Incomplete)
        );
    }
}
