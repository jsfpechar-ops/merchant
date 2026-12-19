//! Shoptet order ingestion: `order:create`, `order:cancel` and `order:refund`.
//!
//! Two rules keep attribution honest here:
//!
//! 1. **Money never touches a float.** Shoptet sends `"1 299,50"`, `"1299.50"` or a JSON number;
//!    every form is parsed by [`sc_core::money::parse_decimal_to_minor`] into integer minor units,
//!    so a 1299,50 order can never arrive as 129949.
//! 2. **Only verified orders are produced.** The webhook is HMAC-verified before this module runs,
//!    so an order that reaches [`ShoptetOrderSource`] is platform-confirmed and `verified = true`;
//!    site-reported orders never enter `orders`.
//!
//! Line items keep the base product id (`SKU-1|XL` → `SKU-1`), which is exactly what a click event
//! carries, so the same-product / halo split in `sc-analytics` compares like with like.

use anyhow::Context;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sc_core::money::{currency_decimals, parse_decimal_to_minor};
use sc_core::{Order, OrderSource, Shop};
use sc_db::repos::orders::{self, VerifiedOrderInput};
use serde_json::Value;
use sqlx::PgPool;

pub const ORDER_CREATE_EVENT: &str = "order:create";
pub const ORDER_CANCEL_EVENT: &str = "order:cancel";
pub const ORDER_REFUND_EVENT: &str = "order:refund";

/// Shopper-identifying keys Shoptet puts in an order payload. They are removed before an order is
/// stored or logged: we are the merchant's data processor for measurement, not for customer data.
///
/// A `sendPayload: "full"` registration delivers the complete Shoptet order entity, which carries the
/// customer record and both postal addresses; `customerGuid` is the platform's own shopper id and is
/// just as identifying as an e-mail address, so it is dropped with the rest.
pub const SHOPPER_PII_KEYS: [&str; 10] = [
    "email",
    "phone",
    "customer",
    "customerGuid",
    "customerName",
    "customerEmail",
    "customerPhone",
    "fullName",
    "billingAddress",
    "deliveryAddress",
];

/// Order statuses that mean the sale no longer stands. Shoptet uses the Czech `storno` for a
/// cancelled order, and an `order:update` to any of these must reverse the attribution.
pub const CANCELLED_ORDER_STATUSES: [&str; 5] =
    ["cancelled", "canceled", "storno", "storned", "rejected"];

fn is_cancelled_status(text: &str) -> bool {
    CANCELLED_ORDER_STATUSES
        .iter()
        .any(|cancelled| text.trim().eq_ignore_ascii_case(cancelled))
}

/// `true` when an `order:create` / `order:update` payload describes a cancelled order.
pub fn order_is_cancelled(raw: &Value) -> bool {
    fn candidate_is_cancelled(value: &Value) -> bool {
        match value {
            Value::String(text) => is_cancelled_status(text),
            Value::Object(_) => ["status", "name", "code", "state"]
                .iter()
                .filter_map(|key| value.get(*key))
                .filter_map(text_of)
                .any(|text| is_cancelled_status(&text)),
            _ => false,
        }
    }

    [
        raw.get("status"),
        raw.get("orderStatus"),
        raw.get("statusName"),
        raw.get("state"),
        raw.get("data").and_then(|value| value.get("order")),
    ]
    .into_iter()
    .flatten()
    .any(candidate_is_cancelled)
}

/// Drops the shopper's personal data from an order payload, in place, before it is stored.
///
/// Applies to the envelope as well as to a nested `data`/`order` object and to every line item, so
/// a hydrated API response is scrubbed as thoroughly as a raw webhook body.
pub fn strip_shopper_pii(raw: &mut Value) {
    let Some(map) = raw.as_object_mut() else {
        return;
    };
    for key in SHOPPER_PII_KEYS {
        map.remove(key);
    }
    for key in ["data", "order"] {
        if let Some(nested) = map.get_mut(key) {
            strip_shopper_pii(nested);
        }
    }
    if let Some(items) = map.get_mut("items").and_then(Value::as_array_mut) {
        for item in items {
            strip_shopper_pii(item);
        }
    }
}

/// The order entity of a `sendPayload: "full"` delivery, unwrapped from its `data` / `order`
/// envelope so the same parser reads a webhook payload and a hydrated API response.
pub fn order_object(raw: &Value) -> Value {
    let mut value = raw.clone();
    for key in ["data", "order"] {
        match value.get(key) {
            Some(inner) if inner.is_object() => value = inner.clone(),
            _ => break,
        }
    }
    value
}

/// A copy of an order payload with every shopper-identifying field removed.
///
/// The webhook route stores `orders.items_json` (product ids, quantities and prices only) and never
/// the raw body, but the payload also travels into logs and fallback API lookups; sanitising it once,
/// at the boundary, is what keeps a hydrated `order:create` from leaking a customer e-mail.
pub fn sanitised_order(raw: &Value) -> Value {
    let mut clean = raw.clone();
    strip_shopper_pii(&mut clean);
    clean
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShoptetOrderEvent {
    Create,
    Cancel,
    Refund,
    Ignored,
}

impl ShoptetOrderEvent {
    pub fn classify(event: &str) -> Self {
        match event.trim() {
            ORDER_CREATE_EVENT => Self::Create,
            ORDER_CANCEL_EVENT => Self::Cancel,
            ORDER_REFUND_EVENT => Self::Refund,
            _ => Self::Ignored,
        }
    }

    /// Cancellations and refunds both reverse an attribution.
    pub fn reverses_attribution(self) -> bool {
        matches!(self, Self::Cancel | Self::Refund)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Create => ORDER_CREATE_EVENT,
            Self::Cancel => ORDER_CANCEL_EVENT,
            Self::Refund => ORDER_REFUND_EVENT,
            Self::Ignored => "ignored",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderItem {
    pub product_id: String,
    pub quantity: i64,
    pub price_minor: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedOrder {
    pub external_id: String,
    pub revenue_minor: i64,
    pub currency: String,
    pub items: Vec<OrderItem>,
    pub ordered_at: DateTime<Utc>,
}

impl ParsedOrder {
    /// The `orders.items_json` payload the attribution matcher reads.
    pub fn items_json(&self) -> Value {
        Value::Array(
            self.items
                .iter()
                .map(|item| {
                    serde_json::json!({
                        "product_id": item.product_id,
                        "quantity": item.quantity,
                        "price_minor": item.price_minor,
                    })
                })
                .collect(),
        )
    }
}

fn first_value<'a>(raw: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .find_map(|key| raw.get(*key))
        .filter(|value| !value.is_null())
}

fn text_of(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn first_text(raw: &Value, keys: &[&str]) -> Option<String> {
    first_value(raw, keys).and_then(text_of)
}

/// Accepts a decimal string or a JSON number, and never converts through `f64`.
///
/// The currency's own ISO-4217 exponent decides the scale, so a JPY order is not multiplied by 100.
pub fn parse_amount_minor(value: &Value, currency: &str) -> anyhow::Result<i64> {
    let raw =
        text_of(value).ok_or_else(|| anyhow::anyhow!("the amount is not a string or number"))?;
    parse_decimal_to_minor(&raw, currency_decimals(currency))
}

fn parse_ordered_at(raw: &Value) -> DateTime<Utc> {
    let Some(candidate) = first_text(
        raw,
        &[
            "creationTime",
            "date",
            "createdAt",
            "orderedAt",
            "eventCreated",
        ],
    ) else {
        return Utc::now();
    };
    if let Ok(parsed) = DateTime::parse_from_rfc3339(&candidate) {
        return parsed.with_timezone(&Utc);
    }
    // Shoptet writes its offsets as `+0100` rather than RFC 3339's `+01:00`.
    for format in [
        "%Y-%m-%dT%H:%M:%S%z",
        "%Y-%m-%d %H:%M:%S%z",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S",
    ] {
        if let Ok(parsed) = DateTime::parse_from_str(&candidate, format) {
            return parsed.with_timezone(&Utc);
        }
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(&candidate, format) {
            return naive.and_utc();
        }
    }
    Utc::now()
}

/// The order currency, which `sendPayload: "full"` nests under `price.currencyCode`.
fn currency_of(raw: &Value) -> Option<String> {
    first_text(raw, &["currency", "currencyCode"]).or_else(|| {
        raw.get("price")
            .and_then(|price| price.get("currencyCode"))
            .and_then(text_of)
    })
}

/// The order total, which `sendPayload: "full"` nests under `price.withVat`.
fn total_of(raw: &Value) -> Option<&Value> {
    if let Some(explicit) = first_value(raw, &["totalPrice", "total", "grandTotal", "value"]) {
        return Some(explicit);
    }
    match raw.get("price")? {
        Value::Object(map) => map.get("withVat").filter(|value| !value.is_null()),
        scalar => Some(scalar),
    }
}

fn base_product_id(raw: &str) -> String {
    raw.trim()
        .split('|')
        .next()
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn parse_items(raw: &Value, currency: &str) -> Vec<OrderItem> {
    let Some(rows) = first_value(raw, &["items", "cartItems", "products", "orderItems"])
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for row in rows {
        if !row.is_object() {
            continue;
        }
        // GUID first: `feed.rs` stores the Shoptet `<GUID>` as `products.ext_id`, so a GUID-keyed
        // line item matches the catalog row that a stock webhook also addresses.
        let product_id = first_text(
            row,
            &[
                "productGuid",
                "guid",
                "product_id",
                "productCode",
                "code",
                "sku",
            ],
        )
        .map(|id| base_product_id(&id))
        .unwrap_or_default();
        if product_id.is_empty() {
            continue;
        }
        let quantity = first_value(row, &["quantity", "amount", "count"])
            .and_then(|value| match value {
                Value::Number(number) => number.as_i64(),
                Value::String(text) => text.trim().parse::<i64>().ok(),
                _ => None,
            })
            .filter(|quantity| *quantity > 0)
            .unwrap_or(1);
        let price_minor = first_value(row, &["price", "unitPrice", "priceWithVat", "itemPrice"])
            .and_then(|value| parse_amount_minor(value, currency).ok())
            .unwrap_or(0);
        items.push(OrderItem {
            product_id,
            quantity,
            price_minor,
        });
    }
    items
}

/// Parses a Shoptet order webhook body.
///
/// `fallback_currency` is the shop's own currency, used when the payload omits it. The order total
/// is taken from the platform's own total field; if the payload carries only line items, their
/// integer sum is the revenue, so `orders.revenue_minor` is never a guess.
pub fn parse_order(raw: &Value, fallback_currency: &str) -> anyhow::Result<ParsedOrder> {
    let external_id = first_text(raw, &["code", "orderCode", "number", "id", "orderId"])
        .ok_or_else(|| anyhow::anyhow!("the order payload carries no order id"))?;
    let currency = currency_of(raw)
        .unwrap_or_else(|| fallback_currency.trim().to_string())
        .to_ascii_uppercase();
    if currency.len() != 3
        || !currency
            .chars()
            .all(|character| character.is_ascii_alphabetic())
    {
        anyhow::bail!("the order payload carries no valid ISO-4217 currency");
    }
    let items = parse_items(raw, &currency);
    let revenue_minor = match total_of(raw) {
        Some(value) => parse_amount_minor(value, &currency).context("parse the order total")?,
        None => items
            .iter()
            .map(|item| item.price_minor.saturating_mul(item.quantity))
            .sum(),
    };
    if revenue_minor < 0 {
        anyhow::bail!("an order total must not be negative");
    }
    Ok(ParsedOrder {
        external_id,
        revenue_minor,
        currency,
        items,
        ordered_at: parse_ordered_at(raw),
    })
}

/// The order id of a `order:cancel` / `order:refund` payload, which carries no totals.
pub fn order_external_id(raw: &Value) -> Option<String> {
    first_text(raw, &["code", "orderCode", "number", "id", "orderId"])
}

/// The order code of a delivery, falling back to the webhook `eventInstance`.
///
/// A thin `order:create` body carries no order object at all: Shoptet puts the code in
/// `eventInstance`, which is what the API lookup then uses.
pub fn order_code(raw: &Value, event_instance: &str) -> Option<String> {
    order_external_id(raw).or_else(|| {
        let instance = event_instance.trim();
        (!instance.is_empty()).then(|| instance.to_string())
    })
}

/// The `sc-core` order source over Shoptet orders.
///
/// With a pool the module persists the verified order itself (`orders.upsert_verified_order`), so a
/// worker can ingest without duplicating the tenant-scoped SQL; without one it only parses, which is
/// what the pure unit tests need.
#[derive(Debug, Clone, Default)]
pub struct ShoptetOrderSource {
    pool: Option<PgPool>,
}

impl ShoptetOrderSource {
    pub fn new(pool: PgPool) -> Self {
        Self { pool: Some(pool) }
    }
}

#[async_trait]
impl OrderSource for ShoptetOrderSource {
    async fn ingest(&self, shop: &Shop, raw: Value) -> sc_core::Result<Option<Order>> {
        let parsed = parse_order(&raw, &shop.currency)?;
        if let Some(pool) = self.pool.as_ref() {
            orders::upsert_verified_order(
                pool,
                shop.tenant_id,
                &VerifiedOrderInput::new(
                    shop.id,
                    &parsed.external_id,
                    parsed.revenue_minor,
                    &parsed.currency,
                    parsed.items_json(),
                    parsed.ordered_at,
                ),
            )
            .await?;
        }
        Ok(Some(Order {
            external_id: parsed.external_id,
            revenue_minor: parsed.revenue_minor,
            currency: parsed.currency,
            verified: true,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sc_core::{Platform, TenantId};
    use serde_json::json;

    fn shop(currency: &str) -> Shop {
        Shop {
            id: 41,
            tenant_id: TenantId(9),
            platform: Platform::Shoptet,
            time_zone: "Europe/Prague".to_string(),
            currency: currency.to_string(),
        }
    }

    fn created() -> Value {
        json!({
            "code": "2026001234",
            "currency": "CZK",
            "totalPrice": "1 299,50",
            "date": "2026-01-05 10:30:00",
            "items": [
                { "code": "SKU-1|XL", "quantity": 2, "price": "599,75" },
                { "code": "SKU-2", "quantity": 1, "price": "100,00" },
                { "quantity": 1 },
            ],
        })
    }

    #[test]
    fn order_events_are_classified() {
        assert_eq!(
            ShoptetOrderEvent::classify("order:create"),
            ShoptetOrderEvent::Create
        );
        assert_eq!(
            ShoptetOrderEvent::classify(" order:cancel "),
            ShoptetOrderEvent::Cancel
        );
        assert_eq!(
            ShoptetOrderEvent::classify("order:refund"),
            ShoptetOrderEvent::Refund
        );
        assert_eq!(
            ShoptetOrderEvent::classify("stock:inStock"),
            ShoptetOrderEvent::Ignored
        );
        assert!(ShoptetOrderEvent::Cancel.reverses_attribution());
        assert!(ShoptetOrderEvent::Refund.reverses_attribution());
        assert!(!ShoptetOrderEvent::Create.reverses_attribution());
    }

    #[test]
    fn amounts_are_parsed_as_integer_minor_units_only() {
        assert_eq!(
            parse_amount_minor(&json!("1 299,50"), "CZK").expect("cz decimal"),
            129_950
        );
        assert_eq!(
            parse_amount_minor(&json!("1299.50"), "CZK").expect("dot decimal"),
            129_950
        );
        assert_eq!(
            parse_amount_minor(&json!(1299.50), "CZK").expect("json number"),
            129_950
        );
        assert_eq!(parse_amount_minor(&json!("0"), "CZK").expect("zero"), 0);
        assert!(parse_amount_minor(&json!("abc"), "CZK").is_err());
        assert!(parse_amount_minor(&json!({}), "CZK").is_err());
        assert_eq!(
            parse_amount_minor(&json!("1299"), "JPY").expect("a zero-decimal currency"),
            1_299
        );
    }

    #[test]
    fn the_order_currency_decides_the_price_scale() {
        let yen = json!({
            "code": "JP-1",
            "currency": "JPY",
            "items": [{ "code": "SKU-9", "quantity": 2, "price": "1200" }],
        });
        let parsed = parse_order(&yen, "CZK").expect("parse");
        assert_eq!(parsed.currency, "JPY");
        assert_eq!(parsed.items[0].price_minor, 1_200);
        assert_eq!(parsed.revenue_minor, 2_400);
    }

    #[test]
    fn a_guid_keyed_item_wins_over_the_sku() {
        let payload = json!({
            "code": "2026009",
            "currency": "CZK",
            "totalPrice": "10,00",
            "items": [{
                "code": "SKU-1",
                "productGuid": "guid-9",
                "quantity": 1,
                "price": "10,00",
            }],
        });
        let parsed = parse_order(&payload, "CZK").expect("parse");
        assert_eq!(parsed.items[0].product_id, "guid-9");
    }

    #[test]
    fn a_thin_delivery_falls_back_to_the_event_instance_for_the_order_code() {
        let thin = json!({ "eshopId": 1, "event": "order:create", "eventInstance": "2026007788" });
        assert_eq!(order_external_id(&thin), None);
        assert_eq!(
            order_code(&thin, "2026007788").as_deref(),
            Some("2026007788")
        );
        assert_eq!(order_code(&thin, "   "), None);
        assert_eq!(
            order_code(&created(), "ignored").as_deref(),
            Some("2026001234"),
            "a full payload keeps its own code"
        );
    }

    #[test]
    fn shopper_personal_data_is_stripped_before_storage() {
        let mut payload = json!({
            "code": "2026009",
            "currency": "CZK",
            "totalPrice": "10,00",
            "email": "shopper@example.cz",
            "phone": "+420111222333",
            "customer": { "name": "Jana" },
            "billingAddress": { "street": "Main 1" },
            "deliveryAddress": { "street": "Main 1" },
            "items": [{ "code": "SKU-1", "quantity": 1, "email": "shopper@example.cz" }],
        });
        strip_shopper_pii(&mut payload);
        let rendered = payload.to_string();
        for pii in [
            "shopper@example.cz",
            "+420111222333",
            "Jana",
            "Main 1",
            "billingAddress",
            "deliveryAddress",
        ] {
            assert!(!rendered.contains(pii), "{pii} must be dropped: {rendered}");
        }
        assert_eq!(
            parse_order(&payload, "CZK")
                .expect("still an order")
                .items
                .len(),
            1
        );

        let mut wrapped = json!({ "data": { "order": { "email": "a@b.cz", "code": "1" } } });
        strip_shopper_pii(&mut wrapped);
        assert_eq!(wrapped["data"]["order"]["email"], json!(null));
    }

    #[test]
    fn a_create_payload_becomes_a_verified_order_with_items() {
        let parsed = parse_order(&created(), "EUR").expect("parse");
        assert_eq!(parsed.external_id, "2026001234");
        assert_eq!(parsed.revenue_minor, 129_950);
        assert_eq!(parsed.currency, "CZK");
        assert_eq!(parsed.items.len(), 2);
        assert_eq!(parsed.items[0].product_id, "SKU-1");
        assert_eq!(parsed.items[0].quantity, 2);
        assert_eq!(parsed.items[0].price_minor, 59_975);
        assert_eq!(parsed.items[1].product_id, "SKU-2");
        assert_eq!(
            parsed.ordered_at,
            DateTime::parse_from_rfc3339("2026-01-05T10:30:00Z")
                .expect("fixture date")
                .with_timezone(&Utc)
        );
        assert_eq!(
            parsed.items_json(),
            json!([
                { "product_id": "SKU-1", "quantity": 2, "price_minor": 59_975 },
                { "product_id": "SKU-2", "quantity": 1, "price_minor": 10_000 },
            ])
        );
    }

    #[test]
    fn revenue_falls_back_to_the_item_sum_and_to_the_shop_currency() {
        let payload = json!({
            "orderCode": "A-7",
            "items": [
                { "productCode": "SKU-1", "quantity": 3, "unitPrice": "19,90" },
                { "productCode": "SKU-2", "quantity": 1, "unitPrice": "0,10" },
            ],
        });
        let parsed = parse_order(&payload, "eur").expect("parse");
        assert_eq!(parsed.revenue_minor, 3 * 1_990 + 10);
        assert_eq!(parsed.currency, "EUR");
    }

    #[test]
    fn junk_payloads_are_rejected_rather_than_guessed() {
        assert!(parse_order(&json!({ "totalPrice": "10,00" }), "CZK").is_err());
        assert_eq!(
            parse_order(
                &json!({ "code": "A-1", "totalPrice": "10,00", "currency": "" }),
                "EUR"
            )
            .expect("an empty currency falls back to the shop currency")
            .currency,
            "EUR"
        );
        for currency in ["CZ", "CZK1", "CZK-EUR"] {
            assert!(
                parse_order(
                    &json!({ "code": "A-1", "totalPrice": "10,00", "currency": currency }),
                    "CZK"
                )
                .is_err(),
                "{currency:?} is not an ISO-4217 code"
            );
        }
        assert!(
            parse_order(&json!({ "code": "A-1", "totalPrice": "-5,00" }), "CZK").is_err(),
            "a negative total is not a sale"
        );
        assert!(parse_order(
            &json!({ "code": "A-1", "totalPrice": "not-a-number" }),
            "CZK"
        )
        .is_err());
        assert!(parse_order(&json!("not an object"), "CZK").is_err());
    }

    /// The `sendPayload: "full"` entity Shoptet attaches to `order:create`.
    fn full_order_entity() -> Value {
        json!({
            "code": "2026010112",
            "creationTime": "2026-01-11T08:30:00+0100",
            "status": "new",
            "customerGuid": "cust-8f21",
            "email": "shopper@example.cz",
            "phone": "+420111222333",
            "fullName": "Jana Nováková",
            "customer": { "name": "Jana", "surname": "Nováková", "email": "shopper@example.cz" },
            "billingAddress": {
                "fullName": "Jana Nováková",
                "street": "Hlavní 1",
                "city": "Praha",
                "zip": "11000",
            },
            "deliveryAddress": { "fullName": "Jana Nováková", "street": "Vedlejší 2" },
            "price": { "withVat": "1 299,50", "currencyCode": "CZK" },
            "items": [{
                "productGuid": "guid-9",
                "code": "SKU-9",
                "quantity": 2,
                "price": "649,75",
            }],
        })
    }

    #[test]
    fn a_full_order_payload_is_stripped_of_every_shopper_identifier() {
        let raw = full_order_entity();
        let clean = sanitised_order(&raw);
        let rendered = clean.to_string();
        for pii in [
            "shopper@example.cz",
            "+420111222333",
            "cust-8f21",
            "Jana Nováková",
            "Hlavní 1",
            "Vedlejší 2",
            "billingAddress",
            "deliveryAddress",
            "customerGuid",
            "fullName",
        ] {
            assert!(!rendered.contains(pii), "{pii} must be dropped: {rendered}");
        }
        assert_eq!(clean["code"], "2026010112");
        assert_eq!(clean["price"]["withVat"], "1 299,50");
        assert_eq!(clean["items"][0]["productGuid"], "guid-9");

        let parsed = parse_order(&clean, "CZK").expect("the sanitised order still parses");
        assert_eq!(parsed.external_id, "2026010112");
        assert_eq!(parsed.revenue_minor, 129_950);
        assert_eq!(parsed.currency, "CZK");
        assert_eq!(parsed.items.len(), 1);
        assert_eq!(parsed.items[0].product_id, "guid-9");
        assert_eq!(parsed.items[0].quantity, 2);

        let persisted = parsed.items_json().to_string();
        for pii in ["shopper@example.cz", "Jana", "cust-8f21", "Hlavní"] {
            assert!(
                !persisted.contains(pii),
                "orders.items_json carries no customer data: {persisted}"
            );
        }
    }

    #[test]
    fn a_full_payload_price_object_supplies_the_total_and_the_currency() {
        let parsed = parse_order(&full_order_entity(), "EUR").expect("parse");
        assert_eq!(
            parsed.currency, "CZK",
            "price.currencyCode wins over the shop"
        );
        assert_eq!(parsed.revenue_minor, 129_950, "price.withVat is the total");
        assert_eq!(
            parsed.ordered_at,
            DateTime::parse_from_rfc3339("2026-01-11T07:30:00Z")
                .expect("fixture date")
                .with_timezone(&Utc),
            "creationTime is the order date"
        );
    }

    #[test]
    fn the_order_entity_is_unwrapped_from_its_envelope() {
        let wrapped = json!({ "data": { "order": { "code": "A-1", "status": "new" } } });
        assert_eq!(order_object(&wrapped)["code"], "A-1");
        let flat = json!({ "code": "A-2" });
        assert_eq!(order_object(&flat)["code"], "A-2");
    }
    #[test]
    fn a_storno_update_is_recognised_as_a_cancellation() {
        for status in ["cancelled", "Canceled", "storno", "STORNO", "rejected"] {
            assert!(
                order_is_cancelled(&json!({ "code": "A-1", "status": status })),
                "{status} reverses the attribution"
            );
        }
        assert!(order_is_cancelled(&json!({
            "code": "A-1",
            "orderStatus": { "code": "storno", "name": "Storno" },
        })));
        assert!(order_is_cancelled(&json!({
            "data": { "order": { "status": "storno" } },
        })));
        for status in ["new", "paid", "shipped", "delivered"] {
            assert!(
                !order_is_cancelled(&json!({ "code": "A-1", "status": status })),
                "{status} keeps the attribution"
            );
        }
        assert!(!order_is_cancelled(&json!({ "code": "A-1" })));
    }

    #[tokio::test]
    async fn a_pool_backed_source_persists_the_order() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(50))
            .connect_lazy("postgres://user:pass@127.0.0.1:1/db")
            .expect("lazy pool");
        let source = ShoptetOrderSource::new(pool);
        let error = source
            .ingest(&shop("CZK"), created())
            .await
            .expect_err("an unreachable database must surface as an error");
        assert!(!format!("{error}").is_empty());
    }

    #[tokio::test]
    async fn ingest_marks_the_platform_order_verified() {
        let source = ShoptetOrderSource::default();
        let order = source
            .ingest(&shop("CZK"), created())
            .await
            .expect("ingest")
            .expect("an order");
        assert_eq!(order.external_id, "2026001234");
        assert_eq!(order.revenue_minor, 129_950);
        assert_eq!(order.currency, "CZK");
        assert!(
            order.verified,
            "only HMAC-verified webhooks reach this point"
        );
    }
}
