//! Verified Shopify orders with zero shopper PII.
//!
//! `orders/create` and `orders/cancelled` are the only two order topics this app subscribes to.
//! The parser names exactly four fields — `id`, the total price, the currency and
//! `line_items[].product_id` — as a struct with no `deny_unknown_fields`, so the `customer`
//! object, `email`, `phone`, `billing_address` and `shipping_address` that Shopify sends are
//! dropped by serde before any code can see them. What is stored is the order id, the integer
//! revenue, the ISO-4217 currency and the product-id list used for click attribution.
//!
//! Money is always integer minor units derived by `sc_core::money::parse_decimal_to_minor`; there is
//! no float in this crate.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sc_core::money::{currency_decimals, parse_decimal_to_minor};
use sc_core::{Order, OrderSource, Shop};
use serde::{Deserialize, Deserializer};
use serde_json::{json, Value};
use sqlx::PgPool;

pub const ORDER_CREATE_TOPIC: &str = "orders/create";
pub const ORDER_CANCELLED_TOPIC: &str = "orders/cancelled";

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ShopifyLineItem {
    #[serde(default, deserialize_with = "id_or_string")]
    pub product_id: Option<String>,
}

/// The four documented fields. Everything else in a Shopify order payload is an unknown field and
/// is discarded, which is what keeps shopper PII out of Postgres.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ShopifyOrderPayload {
    #[serde(default, deserialize_with = "id_or_string")]
    pub id: Option<String>,
    #[serde(default)]
    pub current_total_price: Option<String>,
    #[serde(default)]
    pub total_price: Option<String>,
    #[serde(default)]
    pub currency: Option<String>,
    #[serde(default)]
    pub line_items: Vec<ShopifyLineItem>,
    #[serde(default)]
    pub created_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub cancelled_at: Option<DateTime<Utc>>,
}

fn id_or_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Number(u64),
        Text(String),
    }

    let raw: Option<Raw> = Option::deserialize(deserializer)?;
    Ok(raw.and_then(|value| match value {
        Raw::Number(number) => Some(number.to_string()),
        Raw::Text(text) => {
            let trimmed = text.trim().to_string();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        }
    }))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShopifyOrder {
    pub external_id: String,
    pub revenue_minor: i64,
    pub currency: String,
    pub items_json: Value,
    pub ordered_at: Option<DateTime<Utc>>,
}

impl ShopifyOrder {
    /// Parses one `orders/create` payload. `fallback_currency` is the shop's currency, used only
    /// when Shopify omits the order currency.
    pub fn parse(raw: &Value, fallback_currency: &str) -> anyhow::Result<Self> {
        let payload: ShopifyOrderPayload = serde_json::from_value(raw.clone())
            .map_err(|_| anyhow::anyhow!("malformed shopify order payload"))?;
        let external_id = payload
            .id
            .clone()
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("the shopify order payload has no id"))?;
        let currency = payload
            .currency
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(fallback_currency)
            .to_ascii_uppercase();
        if currency.len() != 3 || !currency.chars().all(|c| c.is_ascii_alphabetic()) {
            anyhow::bail!("the shopify order currency is not ISO-4217");
        }
        let amount = payload
            .current_total_price
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .or_else(|| {
                payload
                    .total_price
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
            })
            .ok_or_else(|| anyhow::anyhow!("the shopify order payload has no total price"))?;
        let revenue_minor = parse_decimal_to_minor(amount, currency_decimals(&currency))
            .map_err(|_| anyhow::anyhow!("the shopify order total is not a decimal amount"))?;
        let items = payload
            .line_items
            .iter()
            .filter_map(|item| item.product_id.clone())
            .map(|pid| crate::bulk_sync::normalize_product_id(&pid).unwrap_or(pid))
            .map(|product_id| json!({ "product_id": product_id }))
            .collect::<Vec<_>>();
        Ok(Self {
            external_id,
            revenue_minor,
            currency,
            items_json: Value::Array(items),
            ordered_at: payload.created_at,
        })
    }

    /// The product ids kept for attribution, in payload order.
    pub fn product_ids(&self) -> Vec<String> {
        self.items_json
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("product_id"))
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// The external id of a cancelled order, read from `orders/cancelled`.
pub fn cancelled_order_id(raw: &Value) -> anyhow::Result<String> {
    let payload: ShopifyOrderPayload = serde_json::from_value(raw.clone())
        .map_err(|_| anyhow::anyhow!("malformed shopify order payload"))?;
    payload
        .id
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("the shopify order payload has no id"))
}

pub struct ShopifyOrderSource {
    pool: PgPool,
}

impl ShopifyOrderSource {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub async fn store(&self, shop: &Shop, order: &ShopifyOrder) -> anyhow::Result<i64> {
        sc_db::repos::orders::upsert_verified_order(
            &self.pool,
            shop.tenant_id,
            &sc_db::repos::orders::VerifiedOrderInput::new(
                shop.id,
                &order.external_id,
                order.revenue_minor,
                &order.currency,
                order.items_json.clone(),
                order.ordered_at.unwrap_or_else(Utc::now),
            ),
        )
        .await
    }
}

#[async_trait]
impl OrderSource for ShopifyOrderSource {
    async fn ingest(&self, shop: &Shop, raw: Value) -> sc_core::Result<Option<Order>> {
        let order = ShopifyOrder::parse(&raw, &shop.currency)?;
        self.store(shop, &order)
            .await
            .map_err(|error| anyhow::anyhow!("store the shopify order: {error}"))?;
        Ok(Some(Order {
            external_id: order.external_id,
            revenue_minor: order.revenue_minor,
            currency: order.currency,
            verified: true,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pii_payload() -> Value {
        json!({
            "id": 8_201_234_567_890_i64,
            "email": "shopper@example.com",
            "current_total_price": "49.90",
            "total_price": "49.90",
            "currency": "EUR",
            "created_at": "2026-01-04T10:00:00Z",
            "customer": {
                "id": 191167,
                "email": "shopper@example.com",
                "first_name": "Jane",
                "last_name": "Doe",
                "phone": "+420555111222"
            },
            "billing_address": {
                "name": "Jane Doe",
                "address1": "Vinohradska 12",
                "city": "Praha",
                "zip": "12000",
                "phone": "+420555111222"
            },
            "shipping_address": {
                "name": "Jane Doe",
                "address1": "Vinohradska 12",
                "city": "Praha",
                "zip": "12000"
            },
            "line_items": [
                { "id": 1, "product_id": 7_513_621_110_448_i64, "title": "Boots" },
                { "id": 2, "product_id": null, "title": "Laces" },
                { "product_id": "gid://shopify/Product/3" }
            ]
        })
    }

    #[test]
    fn an_order_keeps_integer_money_and_no_pii() {
        let order = ShopifyOrder::parse(&pii_payload(), "USD").expect("parse");
        assert_eq!(order.external_id, "8201234567890");
        assert_eq!(order.revenue_minor, 4_990, "49.90 EUR is 4990 minor units");
        assert_eq!(order.currency, "EUR");
        assert_eq!(
            order.product_ids(),
            vec!["7513621110448".to_string(), "3".to_string()],
            "a null product id is skipped and a gid is normalized"
        );

        let stored = serde_json::to_string(&order.items_json).expect("render");
        for hostile in [
            "shopper@example.com",
            "Jane",
            "Doe",
            "Vinohradska",
            "555111222",
            "customer",
            "address",
        ] {
            assert!(
                !stored.contains(hostile),
                "{hostile} must never reach items_json: {stored}"
            );
        }
    }

    #[test]
    fn the_shop_currency_is_a_fallback_and_bad_amounts_fail() {
        let mut raw = pii_payload();
        raw["currency"] = Value::Null;
        assert_eq!(
            ShopifyOrder::parse(&raw, "czk").expect("parse").currency,
            "CZK"
        );

        raw["current_total_price"] = json!("not-a-price");
        raw["total_price"] = Value::Null;
        assert!(ShopifyOrder::parse(&raw, "CZK").is_err());
        assert!(
            ShopifyOrder::parse(&json!({ "id": 1, "currency": "CZK" }), "CZK").is_err(),
            "a total is required"
        );
        assert!(
            ShopifyOrder::parse(&json!({ "current_total_price": "1.00" }), "CZK").is_err(),
            "an id is required"
        );
        assert!(
            ShopifyOrder::parse(
                &json!({ "id": 1, "current_total_price": "1.00",
                "currency": "EURO" }),
                "CZK"
            )
            .is_err(),
            "a three-letter currency is required"
        );
    }

    #[test]
    fn the_total_price_is_used_when_the_current_total_is_absent() {
        let raw = json!({
            "id": "42",
            "total_price": "120.05",
            "currency": "CZK",
            "line_items": []
        });
        let order = ShopifyOrder::parse(&raw, "CZK").expect("parse");
        assert_eq!(order.revenue_minor, 12_005);
        assert!(order.items_json.as_array().expect("array").is_empty());
    }

    #[test]
    fn order_amounts_use_the_currency_minor_units() {
        for (currency, amount, expected) in [
            ("JPY", "1299", 1_299),
            ("KWD", "1.234", 1_234),
            ("EUR", "1.23", 123),
        ] {
            let raw = json!({
                "id": "42",
                "current_total_price": amount,
                "currency": currency,
                "line_items": []
            });
            assert_eq!(
                ShopifyOrder::parse(&raw, "USD")
                    .expect("parse")
                    .revenue_minor,
                expected,
                "{currency}"
            );
        }
    }

    #[test]
    fn a_cancellation_only_needs_the_id() {
        let raw = json!({
            "id": 8_201_234_567_890_i64,
            "email": "shopper@example.com",
            "customer": { "email": "shopper@example.com" },
            "cancelled_at": "2026-01-05T09:00:00Z"
        });
        assert_eq!(cancelled_order_id(&raw).expect("id"), "8201234567890");
        assert!(cancelled_order_id(&json!({ "customer": {} })).is_err());
    }
}
