//! Shoptet webhook verification and event parsing (`docs/PLAN.md` Shoptet review constraints).
//!
//! The signature is checked against the raw body bytes with a constant-time comparison *before*
//! any database lookup, so a forged request costs one HMAC and never touches Postgres.
//!
//! Shoptet signs with **HMAC-SHA1** over the raw body and sends the digest as lowercase 40-character
//! hex in `Shoptet-Webhook-Signature`. Brief `09r` moved the connector onto that native scheme; the
//! 64-character HMAC-SHA256 branch survives only so existing local harnesses keep working.

use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use sha1::Sha1;
use subtle::ConstantTimeEq;

pub const SIGNATURE_HEADER: &str = "Shoptet-Webhook-Signature";
pub const WEBHOOK_PATH: &str = "/v1/webhooks/shoptet";

/// Shoptet's own HMAC-SHA1 digest, hex encoded: 20 bytes, 40 characters.
pub const SIGNATURE_HEX_LEN_SHA1: usize = 40;
/// HMAC-SHA256, hex encoded: 32 bytes, 64 characters. Only a local test harness uses this.
pub const SIGNATURE_HEX_LEN_SHA256: usize = 64;

/// Shoptet sends `eshopId` as a JSON integer, while `shops.external_id` is text.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ShoptetWebhook {
    #[serde(rename = "eshopId", deserialize_with = "int_or_string")]
    pub eshop_id: String,
    pub event: String,
    #[serde(rename = "eventCreated", default)]
    pub event_created: Option<String>,
    #[serde(rename = "eventInstance", default)]
    pub event_instance: String,
    /// The complete entity a `sendPayload: "full"` registration attaches to the envelope.
    ///
    /// Parsing it inline keeps a full delivery at one read of the body: no second API call, and the
    /// route can answer Shoptet's 4-second webhook budget immediately. `data` is accepted as an
    /// alias because the API documents both spellings for batched events.
    #[serde(default, alias = "data")]
    pub payload: Option<Value>,
}

fn int_or_string<'de, D>(deserializer: D) -> Result<String, D::Error>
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShoptetEvent {
    /// `job:finished`: an async job (the product snapshot) is ready to be downloaded.
    JobFinished,
    /// `product:create` / `product:update` / `product:massUpdate`: a product entity changed, either
    /// with a full payload or as a signal to re-read the item.
    ProductChanged,
    /// `stock:movement`: one SKU's stock level after the movement.
    StockMovement,
    /// `stock:massMovement`: several SKUs' stock levels after a bulk edit.
    StockMassMovement,
    /// `product:delete` / `product:massDelete`: the SKU (or SKUs) is no longer sellable.
    SoldOut,
    /// `order:create` / `order:update`: a platform-verified order to ingest and attribute.
    OrderCreate,
    /// `order:cancel` / `order:refund`: reverse the attribution of an already attributed order.
    OrderReversed,
    /// Shoptet's `addon:uninstall`: the merchant removed the add-on, so the whole connector
    /// install is torn down and the token is wiped.
    AddonUninstall,
    /// Legacy `stock:inStock`: not a real Shoptet event, kept so an old queued delivery still lands
    /// on the right side of the stock state.
    InStock,
    Ignored,
}

/// One row of a `stock:movement` / `stock:massMovement` delivery.
///
/// Shoptet identifies these by `productCode`, which maps onto `products.sku_code`, *not* onto
/// `products.ext_id`: `product:*` deliveries use the GUID. The migration
/// `0018_products_sku_code.sql` exists so this code resolves in O(1) instead of a catalogue rescan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StockMovement {
    pub product_code: String,
    /// `actualAmount` — the stock level *after* the movement, in whole units.
    pub actual_amount: i64,
}

impl StockMovement {
    /// `actualAmount > 0` means sellable; zero or a negative oversell means out of stock.
    pub fn in_stock(&self) -> bool {
        self.actual_amount > 0
    }
}

/// Envelope keys that carry the movement rows of a `stock:massMovement` delivery.
const MOVEMENT_ARRAY_KEYS: [&str; 4] = ["data", "items", "movements", "stockMovements"];

/// Exact stock levels that mean "not sellable".
const OUT_OF_STOCK_EXACT: [&str; 3] = ["0", "false", "no"];
/// Exact stock levels that mean "sellable".
const IN_STOCK_EXACT: [&str; 3] = ["1", "true", "yes"];

impl ShoptetWebhook {
    /// The full entity attached by a `sendPayload: "full"` registration, when it is an object or a
    /// batch array rather than a scalar.
    pub fn payload(&self) -> Option<&Value> {
        self.payload
            .as_ref()
            .filter(|value| value.is_object() || value.is_array())
    }

    /// The product-level payload of a `product:*` delivery, unwrapped from a one-element batch.
    pub fn product_payload(&self) -> Option<&Value> {
        let payload = self.payload()?;
        match payload {
            Value::Array(rows) => rows.iter().find(|row| row.is_object()),
            _ => Some(payload),
        }
    }

    /// Maps a delivery onto the shared event vocabulary.
    ///
    /// Every one of the eleven registered Shoptet events has its own meaning here: product and stock
    /// deliveries are no longer collapsed into one blind "refresh the feed" signal, because
    /// `sendPayload: "full"` lets each of them be applied without a follow-up API call.
    pub fn classify(&self) -> ShoptetEvent {
        match self.event.trim() {
            "job:finished" => ShoptetEvent::JobFinished,
            "product:create"
            | "product:update"
            | "product:massUpdate"
            | "productVariantPrice:update" => ShoptetEvent::ProductChanged,
            "stock:movement" | "stock:update" => ShoptetEvent::StockMovement,
            "stock:massMovement" => ShoptetEvent::StockMassMovement,
            "product:delete" | "product:massDelete" | "stock:soldOut" => ShoptetEvent::SoldOut,
            "stock:inStock" => ShoptetEvent::InStock,
            "addon:uninstall" => ShoptetEvent::AddonUninstall,
            "order:create" | "order:update" => ShoptetEvent::OrderCreate,
            "order:cancel" | "order:refund" => ShoptetEvent::OrderReversed,
            _ => ShoptetEvent::Ignored,
        }
    }

    /// Every stock line of a `stock:movement` / `stock:massMovement` delivery.
    ///
    /// A thin delivery carries no payload at all; the caller then falls back to
    /// [`Self::product_ext_id`], and the stock state is left untouched because a movement without
    /// an `actualAmount` says nothing about availability.
    pub fn stock_movements(&self) -> Vec<StockMovement> {
        let Some(payload) = self.payload() else {
            return Vec::new();
        };
        let rows: Vec<&Value> = match MOVEMENT_ARRAY_KEYS
            .iter()
            .find_map(|key| payload.get(*key).and_then(Value::as_array))
        {
            Some(array) => array.iter().collect(),
            None => vec![payload],
        };

        let mut movements = Vec::new();
        for row in rows {
            if !row.is_object() {
                continue;
            }
            let code = row
                .get("productCode")
                .or_else(|| row.get("code"))
                .and_then(text_of)
                .unwrap_or_else(|| self.product_ext_id());
            let Some(actual_amount) = row
                .get("actualAmount")
                .or_else(|| row.get("amount"))
                .and_then(whole_units_of)
            else {
                continue;
            };
            let code = code.trim();
            if code.is_empty() {
                continue;
            }
            movements.push(StockMovement {
                product_code: code.to_string(),
                actual_amount,
            });
        }
        movements
    }

    /// `true` when a stock delivery reports a level rather than omitting it.
    pub fn reports_stock_level(&self) -> bool {
        !self.stock_movements().is_empty()
    }

    /// Shoptet sends `"<productGuid>"` or `"<productGuid>|<variantCode>"`.
    pub fn product_ext_id(&self) -> String {
        base_product_id(&self.event_instance).to_string()
    }
}

fn text_of(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

/// Reads a stock level out of a full entity or a stock movement, in whole units.
pub fn stock_level(value: &Value) -> Option<i64> {
    whole_units_of(value)
}

/// Parses a stock level into whole units without ever converting through `f64`.
///
/// Shoptet reports an oversold stock as a negative `actualAmount`, which the shared money parser
/// refuses (a price is never negative), so the sign is stripped here and reapplied afterwards.
fn whole_units_of(value: &Value) -> Option<i64> {
    let raw = match value {
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.trim().to_string(),
        Value::Bool(flag) => return Some(i64::from(*flag)),
        _ => return None,
    };
    if raw.is_empty() {
        return None;
    }
    let (negative, digits) = match raw.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, raw.as_str()),
    };
    let units = sc_core::money::parse_decimal_to_minor(digits, 0).ok()?;
    Some(if negative { -units } else { units })
}

/// Reads a plain availability flag out of a full product payload, when it carries one.
pub fn availability_flag(value: &Value) -> Option<bool> {
    for key in ["inStock", "isInStock", "available"] {
        if let Some(flag) = value.get(key).and_then(Value::as_bool) {
            return Some(flag);
        }
    }
    for key in ["stock", "stockAmount", "actualAmount"] {
        if let Some(level) = value.get(key).and_then(whole_units_of) {
            return Some(level > 0);
        }
    }
    let label = value
        .get("availability")
        .or_else(|| value.get("availabilityName"))
        .and_then(Value::as_str)?
        .trim()
        .to_ascii_lowercase();
    if label.is_empty() {
        return None;
    }
    if OUT_OF_STOCK_EXACT.contains(&label.as_str()) {
        return Some(false);
    }
    if IN_STOCK_EXACT.contains(&label.as_str()) {
        return Some(true);
    }
    Some(crate::feed::availability_is_in_stock(&label))
}

pub fn base_product_id(event_instance: &str) -> &str {
    event_instance
        .split('|')
        .next()
        .unwrap_or(event_instance)
        .trim()
}

/// `true` when the header is 40 hex characters, i.e. a Shoptet HMAC-SHA1 digest.
pub fn signature_is_well_formed(header: &str) -> bool {
    let text = header.trim();
    matches!(
        text.len(),
        SIGNATURE_HEX_LEN_SHA1 | SIGNATURE_HEX_LEN_SHA256
    ) && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Hex-decodes a 20-byte digest; anything that is not exactly 40 hex characters is malformed.
pub fn decode_hex_sha1(header: &str) -> Option<[u8; 20]> {
    let text = header.trim();
    if text.len() != SIGNATURE_HEX_LEN_SHA1 {
        return None;
    }
    let mut out = [0u8; 20];
    for (index, slot) in out.iter_mut().enumerate() {
        let hi = (text.as_bytes()[index * 2] as char).to_digit(16)?;
        let lo = (text.as_bytes()[index * 2 + 1] as char).to_digit(16)?;
        *slot = ((hi << 4) | lo) as u8;
    }
    Some(out)
}

/// The digest Shoptet would send for `body` under `secret`; `None` for an empty key.
pub fn sign_hmac_sha1(secret: &[u8], body: &[u8]) -> Option<[u8; 20]> {
    if secret.is_empty() {
        return None;
    }
    let mut mac = Hmac::<Sha1>::new_from_slice(secret).ok()?;
    mac.update(body);
    Some(mac.finalize().into_bytes().into())
}

/// Lowercase hex of a 20-byte digest, for diagnostics scripts and the integration tests.
pub fn encode_hex_sha1(digest: &[u8; 20]) -> String {
    sc_core::hmac::to_hex(digest)
}

/// Verifies Shoptet's documented 40-char hex HMAC-SHA1 signature in constant time
/// (also accepts 64-char hex HMAC-SHA256 if configured in local test harnesses).
pub fn verify_shoptet_signature(secret: &[u8], body: &[u8], header: &str) -> bool {
    if secret.is_empty() {
        return false;
    }
    let header = header.trim();
    match header.len() {
        SIGNATURE_HEX_LEN_SHA1 => match (decode_hex_sha1(header), sign_hmac_sha1(secret, body)) {
            (Some(provided), Some(expected)) => provided.ct_eq(&expected).into(),
            _ => false,
        },
        SIGNATURE_HEX_LEN_SHA256 => sc_core::hmac::verify_hex_hmac_sha256(secret, body, header),
        _ => false,
    }
}

// The SHA-256 helpers below predate brief `09r` and are kept for the local harnesses that still
// sign with HMAC-SHA256 (`crates/api/tests/shoptet_webhook.rs`); production traffic is HMAC-SHA1.

/// Decodes a hex header into exactly 32 bytes; anything else is a malformed signature.
pub fn decode_hex_signature(header: &str) -> Option<[u8; 32]> {
    sc_core::hmac::decode_hex_32(header)
}

/// Constant-time HMAC-SHA256 verification over the raw request body.
pub fn verify_signature(secret: &[u8], body: &[u8], provided: [u8; 32]) -> bool {
    sc_core::hmac::verify_hex_hmac_sha256(secret, body, &sc_core::hmac::to_hex(&provided))
}

/// Computes the expected digest; used by diagnostics scripts and the integration tests.
pub fn sign_body(secret: &[u8], body: &[u8]) -> Option<[u8; 32]> {
    sc_core::hmac::sign_hmac_sha256(secret, body)
}

/// Lowercase hex encoding for a 32-byte digest.
pub fn encode_hex_signature(signature: &[u8; 32]) -> String {
    sc_core::hmac::to_hex(signature)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SECRET: &[u8] = b"shoptet-webhook-key";

    /// Shoptet's own documentation example: HMAC-SHA1, 40-char lowercase hex.
    const OFFICIAL_BODY: &[u8] = br#"{"eshopId":315185,"event":"addon:uninstall","eventCreated":"2019-09-23T22:01:36+0200","eventInstance":"315185"}"#;
    const OFFICIAL_KEY: &[u8] = b"61d1175f54c47dd67df14c17002a17b2";
    const OFFICIAL_SIGNATURE: &str = "a0e0a3e7689bd4c80e4d6ffcccb05235b864e1d0";

    fn sign_sha1(body: &[u8]) -> String {
        encode_hex_sha1(&sign_hmac_sha1(SECRET, body).expect("sign"))
    }

    #[test]
    fn the_official_shoptet_vector_verifies() {
        assert!(verify_shoptet_signature(
            OFFICIAL_KEY,
            OFFICIAL_BODY,
            OFFICIAL_SIGNATURE
        ));
        assert_eq!(OFFICIAL_SIGNATURE.len(), SIGNATURE_HEX_LEN_SHA1);
        assert_eq!(
            encode_hex_sha1(&sign_hmac_sha1(OFFICIAL_KEY, OFFICIAL_BODY).expect("sign")),
            OFFICIAL_SIGNATURE,
            "the implementation reproduces Shoptet's published digest"
        );
    }

    #[test]
    fn a_tampered_body_or_key_fails_the_official_vector() {
        assert!(!verify_shoptet_signature(
            OFFICIAL_KEY,
            br#"{"eshopId":315185,"event":"addon:uninstall","eventCreated":"2019-09-23T22:01:36+0200","eventInstance":"315186"}"#,
            OFFICIAL_SIGNATURE
        ));
        assert!(!verify_shoptet_signature(
            b"61d1175f54c47dd67df14c17002a17b3",
            OFFICIAL_BODY,
            OFFICIAL_SIGNATURE
        ));
        assert!(!verify_shoptet_signature(
            b"",
            OFFICIAL_BODY,
            OFFICIAL_SIGNATURE
        ));
        assert!(
            verify_shoptet_signature(
                OFFICIAL_KEY,
                OFFICIAL_BODY,
                &OFFICIAL_SIGNATURE.to_uppercase()
            ),
            "hex is case-insensitive; the digest bytes are what get compared"
        );
    }

    #[test]
    fn malformed_signature_headers_are_refused() {
        assert!(!signature_is_well_formed(""));
        assert!(!signature_is_well_formed("zz"));
        assert!(!signature_is_well_formed(&"a".repeat(39)));
        assert!(signature_is_well_formed(&"a".repeat(40)));
        assert!(signature_is_well_formed(&"a".repeat(64)));
        assert!(!signature_is_well_formed(&format!("{}g", "a".repeat(39))));

        assert!(decode_hex_sha1(&"a".repeat(40)).is_some());
        assert!(decode_hex_sha1(&"A".repeat(40)).is_some());
        assert!(decode_hex_sha1(&"a".repeat(64)).is_none());
        assert!(decode_hex_sha1("").is_none());
        assert!(decode_hex_sha1(&format!("{}g", "a".repeat(39))).is_none());

        let body = br#"{"eshopId":1,"event":"addon:uninstall","eventInstance":""}"#;
        assert!(!verify_shoptet_signature(SECRET, body, &"a".repeat(39)));
        assert!(!verify_shoptet_signature(SECRET, body, "not-hex"));
    }

    #[test]
    fn the_sha1_round_trip_accepts_exactly_one_body() {
        let body = br#"{"eshopId":1,"event":"stock:movement","eventInstance":"g1"}"#;
        let header = sign_sha1(body);
        assert_eq!(header.len(), SIGNATURE_HEX_LEN_SHA1);
        assert!(verify_shoptet_signature(SECRET, body, &header));
        assert!(verify_shoptet_signature(
            SECRET,
            body,
            &format!("  {header} ")
        ));
        assert!(!verify_shoptet_signature(SECRET, b"other", &header));
        assert!(!verify_shoptet_signature(b"other-key", body, &header));
    }

    #[test]
    fn a_local_harness_may_still_sign_with_sha256() {
        let body = br#"{"eshopId":1,"event":"addon:uninstall","eventInstance":""}"#;
        let digest = sign_body(SECRET, body).expect("sign");
        let header = encode_hex_signature(&digest);
        assert_eq!(header.len(), SIGNATURE_HEX_LEN_SHA256);
        assert!(verify_shoptet_signature(SECRET, body, &header));
        assert!(!verify_shoptet_signature(b"other-key", body, &header));
        assert_eq!(decode_hex_signature(&header), Some(digest));
        assert!(verify_signature(SECRET, body, digest));
        assert!(!verify_signature(SECRET, b"different", digest));
    }

    #[test]
    fn eshop_id_accepts_an_integer_or_a_string() {
        let numeric: ShoptetWebhook = serde_json::from_str(
            r#"{"eshopId": 519812, "event": "product:delete", "eventCreated": "2026-12-15T10:15:30+0100", "eventInstance": "7f9c2d10-1b4e-4f8a-9c2a-0193c8a4b211|variant-XL"}"#,
        )
        .expect("numeric eshopId");
        assert_eq!(numeric.eshop_id, "519812");
        assert_eq!(numeric.classify(), ShoptetEvent::SoldOut);
        assert_eq!(
            numeric.product_ext_id(),
            "7f9c2d10-1b4e-4f8a-9c2a-0193c8a4b211"
        );

        let textual: ShoptetWebhook = serde_json::from_str(
            r#"{"eshopId": "519812", "event": "stock:inStock", "eventInstance": "g1"}"#,
        )
        .expect("string eshopId");
        assert_eq!(textual.eshop_id, "519812");
        assert_eq!(textual.classify(), ShoptetEvent::InStock);
    }

    #[test]
    fn the_addon_uninstall_event_is_classified_on_its_own() {
        let hook: ShoptetWebhook = serde_json::from_str(
            r#"{"eshopId": 123, "event": "addon:uninstall", "eventInstance": ""}"#,
        )
        .expect("parse");
        assert_eq!(hook.classify(), ShoptetEvent::AddonUninstall);
        assert_eq!(hook.eshop_id, "123");
    }

    #[test]
    fn unknown_events_are_ignored_rather_than_rejected() {
        let hook: ShoptetWebhook = serde_json::from_str(
            r#"{"eshopId": 1, "event": "newsletter:subscribe", "eventInstance": "g1"}"#,
        )
        .expect("parse");
        assert_eq!(hook.classify(), ShoptetEvent::Ignored);
    }

    #[test]
    fn the_job_finished_delivery_carries_the_job_id() {
        let hook: ShoptetWebhook = serde_json::from_str(
            r#"{"eshopId": 1, "event": "job:finished", "eventInstance": "job-42"}"#,
        )
        .expect("parse");
        assert_eq!(hook.classify(), ShoptetEvent::JobFinished);
        assert_eq!(hook.event_instance, "job-42");
    }

    #[test]
    fn order_events_reach_the_order_source() {
        for (event, expected) in [
            ("order:create", ShoptetEvent::OrderCreate),
            ("order:update", ShoptetEvent::OrderCreate),
            ("order:cancel", ShoptetEvent::OrderReversed),
            ("order:refund", ShoptetEvent::OrderReversed),
        ] {
            let hook: ShoptetWebhook = serde_json::from_str(&format!(
                r#"{{"eshopId": 1, "event": "{event}", "eventInstance": "2026001234"}}"#
            ))
            .expect("parse");
            assert_eq!(hook.classify(), expected, "{event}");
        }
    }

    #[test]
    fn the_legacy_stock_names_are_classified_but_never_registered() {
        for (event, expected) in [
            ("stock:soldOut", ShoptetEvent::SoldOut),
            ("stock:inStock", ShoptetEvent::InStock),
        ] {
            assert!(
                !crate::oauth::webhook_events().contains(&event),
                "{event} is not a real Shoptet event and must not be registered"
            );
            let hook: ShoptetWebhook = serde_json::from_str(&format!(
                r#"{{"eshopId": 1, "event": "{event}", "eventInstance": "g1"}}"#
            ))
            .expect("parse");
            assert_eq!(hook.classify(), expected, "{event}");
        }
    }

    #[test]
    fn every_registered_webhook_is_handled() {
        for event in crate::oauth::webhook_events() {
            let hook: ShoptetWebhook = serde_json::from_str(&format!(
                r#"{{"eshopId": 1, "event": "{event}", "eventInstance": "g1"}}"#
            ))
            .expect("parse");
            assert_ne!(
                hook.classify(),
                ShoptetEvent::Ignored,
                "{event} is registered, so it must be handled"
            );
        }
    }

    #[test]
    fn real_stock_and_product_events_are_classified_individually() {
        for (event, expected) in [
            ("stock:movement", ShoptetEvent::StockMovement),
            ("stock:massMovement", ShoptetEvent::StockMassMovement),
            ("product:create", ShoptetEvent::ProductChanged),
            ("product:update", ShoptetEvent::ProductChanged),
            ("product:massUpdate", ShoptetEvent::ProductChanged),
            ("stock:update", ShoptetEvent::StockMovement),
            ("product:delete", ShoptetEvent::SoldOut),
            ("product:massDelete", ShoptetEvent::SoldOut),
            ("job:finished", ShoptetEvent::JobFinished),
        ] {
            let hook: ShoptetWebhook = serde_json::from_str(&format!(
                r#"{{"eshopId": 1, "event": "{event}", "eventInstance": "g1"}}"#
            ))
            .expect("parse");
            assert_eq!(hook.classify(), expected, "{event}");
        }
    }

    #[test]
    fn a_single_stock_movement_reports_the_level_after_the_movement() {
        let hook: ShoptetWebhook = serde_json::from_str(
            r#"{"eshopId": 1, "event": "stock:movement", "eventInstance": "guid-1",
                "payload": {"productCode": "SKU-1", "actualAmount": "0.00", "amountChange": "-2.00"}}"#,
        )
        .expect("parse");
        let movements = hook.stock_movements();
        assert_eq!(movements.len(), 1);
        assert_eq!(movements[0].product_code, "SKU-1");
        assert_eq!(movements[0].actual_amount, 0);
        assert!(!movements[0].in_stock());
        assert!(hook.reports_stock_level());

        let restocked: ShoptetWebhook = serde_json::from_str(
            r#"{"eshopId": 1, "event": "stock:movement", "eventInstance": "guid-1",
                "data": {"productCode": "SKU-1", "actualAmount": "3.00"}}"#,
        )
        .expect("parse");
        assert!(restocked.stock_movements()[0].in_stock());
        assert_eq!(restocked.stock_movements()[0].actual_amount, 3);
    }

    #[test]
    fn a_mass_stock_movement_yields_every_sku() {
        let hook: ShoptetWebhook = serde_json::from_str(
            r#"{"eshopId": 1, "event": "stock:massMovement", "eventInstance": "",
                "payload": {"data": [
                    {"id": 1, "productCode": "SKU-1", "actualAmount": "0.00", "amountChange": "-1.00"},
                    {"id": 2, "productCode": "SKU-2", "actualAmount": "7.00", "amountChange": "2.00"},
                    {"id": 3, "productCode": "SKU-3", "actualAmount": "-1.00", "amountChange": "-3.00"}
                ]}}"#,
        )
        .expect("parse");
        let movements = hook.stock_movements();
        assert_eq!(movements.len(), 3);
        assert_eq!(
            movements
                .iter()
                .map(|movement| (movement.product_code.clone(), movement.in_stock()))
                .collect::<Vec<_>>(),
            vec![
                ("SKU-1".to_string(), false),
                ("SKU-2".to_string(), true),
                ("SKU-3".to_string(), false),
            ]
        );
    }

    #[test]
    fn a_thin_stock_delivery_carries_no_level() {
        let hook: ShoptetWebhook = serde_json::from_str(
            r#"{"eshopId": 1, "event": "stock:movement", "eventInstance": "guid-1"}"#,
        )
        .expect("parse");
        assert!(hook.stock_movements().is_empty());
        assert!(!hook.reports_stock_level());
    }

    #[test]
    fn a_full_product_payload_is_read_inline() {
        let hook: ShoptetWebhook = serde_json::from_str(
            r#"{"eshopId": 1, "event": "product:update", "eventInstance": "guid-1",
                "data": {"guid": "guid-1", "code": "SKU-1", "name": "Tea", "price": "1299.00"}}"#,
        )
        .expect("parse");
        assert_eq!(hook.classify(), ShoptetEvent::ProductChanged);
        let product = hook.product_payload().expect("inline product");
        assert_eq!(product["code"], "SKU-1");
        assert_eq!(product["price"], "1299.00");

        let batched: ShoptetWebhook = serde_json::from_str(
            r#"{"eshopId": 1, "event": "product:massUpdate", "eventInstance": "",
                "payload": [{"guid": "guid-1"}]}"#,
        )
        .expect("parse");
        assert_eq!(
            batched.product_payload().map(|value| value["guid"].clone()),
            Some(json!("guid-1"))
        );
    }

    #[test]
    fn availability_flags_prefer_an_explicit_boolean_then_a_level_then_a_label() {
        assert_eq!(availability_flag(&json!({"inStock": false})), Some(false));
        assert_eq!(availability_flag(&json!({"stock": "0.00"})), Some(false));
        assert_eq!(availability_flag(&json!({"stockAmount": 4})), Some(true));
        assert_eq!(
            availability_flag(&json!({"availability": "Vyprodáno"})),
            Some(false)
        );
        assert_eq!(
            availability_flag(&json!({"availability": "Skladem"})),
            Some(true)
        );
        assert_eq!(availability_flag(&json!({"availability": ""})), None);
        assert_eq!(availability_flag(&json!({"name": "Tea"})), None);
    }

    #[test]
    fn variant_ids_normalize_to_the_base_product() {
        assert_eq!(base_product_id("guid-123|var-XL"), "guid-123");
        assert_eq!(base_product_id("guid-123"), "guid-123");
        assert_eq!(base_product_id(" guid-123 | x "), "guid-123");
    }
}
