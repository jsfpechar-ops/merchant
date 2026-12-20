//! Versioned event schema covering `docs/ARCHITECTURE.md` §5 & §8,
//! `docs/AD-SERVING.md` §2 (consent reporting), and `docs/TRAFFIC-QUALITY.md` (`traffic_class`).

use crate::limits::{
    MAX_EVENT_BATCH_BYTES, MAX_EVENT_BATCH_COUNT, MAX_ID_STRING_LEN, MAX_PAGE_PATH_LEN,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

pub const EVENT_SCHEMA_V1: u16 = 1;

/// Bitmask flags stored in `events.ivt_flags` (0 = clean).
pub mod ivt_flags {
    pub const NONE: u32 = 0;
    pub const KNOWN_BOT_UA: u32 = 1 << 0;
    pub const DATACENTER_IP: u32 = 1 << 1;
    pub const DATACENTER_ASN: u32 = 1 << 2;
    pub const HEADLESS_SIGNAL: u32 = 1 << 3;
    pub const IMPOSSIBLE_SEQUENCE: u32 = 1 << 4;
    pub const ORIGIN_MISMATCH: u32 = 1 << 5;
    pub const CLOCK_SKEW: u32 = 1 << 6;
    pub const STALE_GRACE: u32 = 1 << 7;
    pub const STALE_DELIVERY: u32 = 1 << 8;
    pub const QUOTA_SAMPLED: u32 = 1 << 9;
}

/// Bitmask sent by the storefront SDK in `IncomingEvent.client_signals` (`01d`).
pub mod client_signals {
    pub const NONE: u32 = 0;
    pub const WEBDRIVER: u32 = 1 << 0;
    pub const ZERO_VIEWPORT: u32 = 1 << 1;
    pub const HIDDEN_AT_RENDER: u32 = 1 << 2;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventType {
    Page,
    Request,
    Render,
    Viewable,
    Click,
    Landing,
    AddToCart,
    Purchase,
    Dismiss,
    Pause,
    SlideChange,
    Error,
}

impl EventType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Page => "page",
            Self::Request => "request",
            Self::Render => "render",
            Self::Viewable => "viewable",
            Self::Click => "click",
            Self::Landing => "landing",
            Self::AddToCart => "add_to_cart",
            Self::Purchase => "purchase",
            Self::Dismiss => "dismiss",
            Self::Pause => "pause",
            Self::SlideChange => "slide_change",
            Self::Error => "error",
        }
    }

    pub fn requires_impression_id(self) -> bool {
        matches!(
            self,
            Self::Render | Self::Viewable | Self::Click | Self::Landing | Self::Dismiss
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    HeroCarousel,
    Strip,
    Skyscraper,
    InGridSponsored,
    PdpSponsored,
    BasketSponsored,
    ThankYouOffer,
    CornerCard,
    NativeTile,
    Honeypot,
    None,
}

impl Format {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HeroCarousel => "hero_carousel",
            Self::Strip => "strip",
            Self::Skyscraper => "skyscraper",
            Self::InGridSponsored => "in_grid_sponsored",
            Self::PdpSponsored => "pdp_sponsored",
            Self::BasketSponsored => "basket_sponsored",
            Self::ThankYouOffer => "thank_you_offer",
            Self::CornerCard => "corner_card",
            Self::NativeTile => "native_tile",
            Self::Honeypot => "honeypot",
            Self::None => "none",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsentState {
    Unknown,
    Denied,
    Aggregate,
    Granted,
}

impl ConsentState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Denied => "denied",
            Self::Aggregate => "aggregate",
            Self::Granted => "granted",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GdprApplies {
    Unknown,
    No,
    Yes,
}

impl GdprApplies {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::No => "no",
            Self::Yes => "yes",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsentStringStatus {
    None,
    Valid,
    Malformed,
}

impl ConsentStringStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Valid => "valid",
            Self::Malformed => "malformed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceClass {
    Desktop,
    Mobile,
    Tablet,
    Bot,
    Unknown,
}

impl DeviceClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::Mobile => "mobile",
            Self::Tablet => "tablet",
            Self::Bot => "bot",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageType {
    Home,
    Category,
    Search,
    Product,
    Cart,
    ThankYou,
    Content,
    Other,
}

impl PageType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Home => "home",
            Self::Category => "category",
            Self::Search => "search",
            Self::Product => "product",
            Self::Cart => "cart",
            Self::ThankYou => "thank_you",
            Self::Content => "content",
            Self::Other => "other",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionSource {
    Static,
    Decision,
    Fallback,
}

impl DecisionSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Static => "static",
            Self::Decision => "decision",
            Self::Fallback => "fallback",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrafficClass {
    Valid,
    Suspect,
    Givt,
    Sivt,
    Stale,
}

impl TrafficClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Valid => "valid",
            Self::Suspect => "suspect",
            Self::Givt => "givt",
            Self::Sivt => "sivt",
            Self::Stale => "stale",
        }
    }

    pub fn is_ivt(self) -> bool {
        matches!(self, Self::Givt | Self::Sivt)
    }
}

fn default_propensity() -> f32 {
    1.0
}

fn default_schema_version() -> u16 {
    EVENT_SCHEMA_V1
}

/// Rejects C0 control characters and DEL, which must never reach storage or log sinks.
fn has_ascii_control(value: &str) -> bool {
    value.bytes().any(|b| b < 0x20 || b == 0x7f)
}

/// Incoming client batch posted to `POST /v1/e`.
///
/// `deny_unknown_fields` ensures unexpected SDK fields fail fast with 400 (never silently dropped).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IncomingEventBatch {
    #[serde(default = "default_schema_version")]
    pub schema_version: u16,
    pub tenant_id: u64,
    pub shop_id: u64,
    #[serde(default)]
    pub seq: u32,
    #[serde(default)]
    pub dropped_n: u32,
    pub sdk_version: String,
    pub events: Vec<IncomingEvent>,
}

/// Single client-originated event inside an `IncomingEventBatch`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IncomingEvent {
    pub event_id: Uuid,
    pub client_time: DateTime<Utc>,
    pub event_type: EventType,
    #[serde(default)]
    pub placement_id: u64,
    pub format: Format,
    #[serde(default)]
    pub campaign_id: u64,
    #[serde(default)]
    pub line_item_id: u64,
    #[serde(default)]
    pub creative_id: u64,
    #[serde(default)]
    pub sponsor_id: u64,
    #[serde(default)]
    pub product_id: String,
    #[serde(default)]
    pub slot_index: u8,
    #[serde(default)]
    pub impression_id: Uuid,
    pub page_type: PageType,
    pub page_path: String,
    #[serde(default)]
    pub viewport_w: u16,
    #[serde(default)]
    pub client_signals: u32,
    #[serde(default)]
    pub traffic_source: String,
    pub consent_state: ConsentState,
    pub gdpr_applies: GdprApplies,
    pub consent_string_status: ConsentStringStatus,
    #[serde(default)]
    pub cmp_id: u16,
    pub personal_data_allowed: bool,
    #[serde(default)]
    pub visitor_id: Option<Uuid>,
    #[serde(default)]
    pub session_id: Option<Uuid>,
    pub decision_source: DecisionSource,
    #[serde(default)]
    pub order_id: String,
    #[serde(default)]
    pub revenue_minor: i64,
    #[serde(default)]
    pub currency: String,
    #[serde(default)]
    pub verified: bool,
    #[serde(default)]
    pub setup_version: u64,
    #[serde(default)]
    pub creative_hash: String,
    #[serde(default = "default_propensity")]
    pub propensity: f32,
}

/// Fully enriched, server-validated event published to NATS (`events.v1.<shop_id>`)
/// and stored in ClickHouse + Parquet archive.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub schema_version: u16,
    pub event_id: Uuid,
    pub event_time: DateTime<Utc>,
    pub client_time: DateTime<Utc>,
    pub tenant_id: u64,
    pub shop_id: u64,
    pub event_type: EventType,
    pub placement_id: u64,
    pub format: Format,
    pub campaign_id: u64,
    pub line_item_id: u64,
    pub creative_id: u64,
    pub sponsor_id: u64,
    pub product_id: String,
    pub slot_index: u8,
    pub impression_id: Uuid,
    pub page_type: PageType,
    pub page_path: String,
    pub device_class: DeviceClass,
    pub viewport_w: u16,
    pub country: String,
    pub traffic_source: String,
    pub consent_state: ConsentState,
    pub gdpr_applies: GdprApplies,
    pub consent_string_status: ConsentStringStatus,
    pub cmp_id: u16,
    pub personal_data_allowed: bool,
    pub visitor_id: Option<Uuid>,
    pub session_id: Option<Uuid>,
    pub ivt_flags: u32,
    pub traffic_class: TrafficClass,
    pub decision_source: DecisionSource,
    pub order_id: String,
    pub revenue_minor: i64,
    pub currency: String,
    pub verified: bool,
    pub sdk_version: String,
    pub setup_version: u64,
    pub creative_hash: String,
    pub propensity: f32,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum EventValidationError {
    #[error("payload size {size} exceeds limit {limit} bytes")]
    PayloadTooLarge { size: usize, limit: usize },
    #[error("invalid JSON payload: {0}")]
    InvalidJson(String),
    #[error("unsupported schema_version {0}")]
    UnsupportedSchemaVersion(u16),
    #[error("missing required tenant_id or shop_id")]
    MissingShopScope,
    #[error("missing sdk_version")]
    MissingSdkVersion,
    #[error("batch must contain between 1 and {MAX_EVENT_BATCH_COUNT} events, got {0}")]
    InvalidBatchCount(usize),
    #[error("event[{index}] has nil event_id")]
    NilEventId { index: usize },
    #[error("event[{index}] requires a non-nil impression_id")]
    MissingImpressionId { index: usize },
    #[error("event[{index}] carries visitor_id/session_id without granted consent")]
    IdentifiersWithoutConsent { index: usize },
    #[error("event[{index}] page_path must not contain query strings and must be <= {MAX_PAGE_PATH_LEN} chars")]
    InvalidPagePath { index: usize },
    #[error("event[{index}] field `{field}` exceeds {MAX_ID_STRING_LEN} chars")]
    FieldTooLong { index: usize, field: &'static str },
    #[error(
        "event[{index}] revenue_minor must be non-negative and only purchases may carry revenue"
    )]
    InvalidRevenue { index: usize },
    #[error("event[{index}] field `{field}` contains ASCII control characters")]
    InvalidFieldChars { index: usize, field: &'static str },
    #[error("event[{index}] currency must be empty or 3 uppercase ASCII letters")]
    InvalidCurrency { index: usize },
    #[error("event[{index}] propensity must be finite and in (0.0, 1.0]")]
    InvalidPropensity { index: usize },
}

impl EventValidationError {
    /// Short stable metric label for `collector_rejected_events_total{reason=...}`.
    pub fn reason_label(&self) -> &'static str {
        match self {
            Self::PayloadTooLarge { .. } => "payload_too_large",
            Self::InvalidJson(_) => "invalid_json",
            Self::UnsupportedSchemaVersion(_) => "unsupported_schema",
            Self::MissingShopScope => "missing_shop_scope",
            Self::MissingSdkVersion => "missing_sdk_version",
            Self::InvalidBatchCount(_) => "invalid_batch_count",
            Self::NilEventId { .. } => "nil_event_id",
            Self::MissingImpressionId { .. } => "missing_impression_id",
            Self::IdentifiersWithoutConsent { .. } => "identifiers_without_consent",
            Self::InvalidPagePath { .. } => "invalid_page_path",
            Self::FieldTooLong { .. } => "field_too_long",
            Self::InvalidRevenue { .. } => "invalid_revenue",
            Self::InvalidFieldChars { .. } => "invalid_field_chars",
            Self::InvalidCurrency { .. } => "invalid_currency",
            Self::InvalidPropensity { .. } => "invalid_propensity",
        }
    }
}

impl IncomingEventBatch {
    /// Parse and validate raw JSON bytes against size, schema, ID, and consent invariants.
    pub fn parse_and_validate(body: &[u8]) -> Result<Self, EventValidationError> {
        if body.len() > MAX_EVENT_BATCH_BYTES {
            return Err(EventValidationError::PayloadTooLarge {
                size: body.len(),
                limit: MAX_EVENT_BATCH_BYTES,
            });
        }
        let batch: Self = serde_json::from_slice(body)
            .map_err(|e| EventValidationError::InvalidJson(e.to_string()))?;
        batch.validate()?;
        Ok(batch)
    }

    pub fn validate(&self) -> Result<(), EventValidationError> {
        if self.schema_version != EVENT_SCHEMA_V1 {
            return Err(EventValidationError::UnsupportedSchemaVersion(
                self.schema_version,
            ));
        }
        if self.tenant_id == 0 || self.shop_id == 0 {
            return Err(EventValidationError::MissingShopScope);
        }
        if self.sdk_version.trim().is_empty() || self.sdk_version.len() > 64 {
            return Err(EventValidationError::MissingSdkVersion);
        }
        if self.events.is_empty() || self.events.len() > MAX_EVENT_BATCH_COUNT {
            return Err(EventValidationError::InvalidBatchCount(self.events.len()));
        }

        for (index, ev) in self.events.iter().enumerate() {
            ev.validate(index)?;
        }
        Ok(())
    }
}

impl IncomingEvent {
    pub fn validate(&self, index: usize) -> Result<(), EventValidationError> {
        if self.event_id.is_nil() {
            return Err(EventValidationError::NilEventId { index });
        }
        if self.event_type.requires_impression_id() && self.impression_id.is_nil() {
            return Err(EventValidationError::MissingImpressionId { index });
        }

        let consent_allows_ids =
            self.personal_data_allowed && self.consent_state == ConsentState::Granted;
        if !consent_allows_ids && (self.visitor_id.is_some() || self.session_id.is_some()) {
            return Err(EventValidationError::IdentifiersWithoutConsent { index });
        }

        if self.revenue_minor < 0
            || (self.revenue_minor > 0 && self.event_type != EventType::Purchase)
        {
            return Err(EventValidationError::InvalidRevenue { index });
        }

        if self.page_path.len() > MAX_PAGE_PATH_LEN
            || self.page_path.contains('?')
            || self.page_path.contains('#')
            || has_ascii_control(&self.page_path)
        {
            return Err(EventValidationError::InvalidPagePath { index });
        }

        for (field, value) in [
            ("product_id", self.product_id.as_str()),
            ("order_id", self.order_id.as_str()),
            ("creative_hash", self.creative_hash.as_str()),
            ("traffic_source", self.traffic_source.as_str()),
        ] {
            if value.len() > MAX_ID_STRING_LEN {
                return Err(EventValidationError::FieldTooLong { index, field });
            }
            if has_ascii_control(value) {
                return Err(EventValidationError::InvalidFieldChars { index, field });
            }
        }
        if !self.currency.is_empty()
            && (self.currency.len() != 3 || !self.currency.bytes().all(|b| b.is_ascii_uppercase()))
        {
            return Err(EventValidationError::InvalidCurrency { index });
        }
        if !self.propensity.is_finite() || self.propensity <= 0.0 || self.propensity > 1.0 {
            return Err(EventValidationError::InvalidPropensity { index });
        }

        Ok(())
    }

    /// Enrich a validated client event with server-side fields.
    #[allow(clippy::too_many_arguments)]
    pub fn enrich(
        self,
        schema_version: u16,
        tenant_id: u64,
        shop_id: u64,
        sdk_version: String,
        event_time: DateTime<Utc>,
        device_class: DeviceClass,
        country: String,
        ivt_flags: u32,
        traffic_class: TrafficClass,
    ) -> Event {
        let normalized_country = if country.len() == 2 && country.is_ascii() {
            country.to_ascii_uppercase()
        } else {
            "XX".to_string()
        };
        let normalized_currency = if self.currency.len() == 3 {
            self.currency
        } else {
            "XXX".to_string()
        };

        Event {
            schema_version,
            event_id: self.event_id,
            event_time,
            client_time: self.client_time,
            tenant_id,
            shop_id,
            event_type: self.event_type,
            placement_id: self.placement_id,
            format: self.format,
            campaign_id: self.campaign_id,
            line_item_id: self.line_item_id,
            creative_id: self.creative_id,
            sponsor_id: self.sponsor_id,
            product_id: self.product_id,
            slot_index: self.slot_index,
            impression_id: self.impression_id,
            page_type: self.page_type,
            page_path: self.page_path,
            device_class,
            viewport_w: self.viewport_w,
            country: normalized_country,
            traffic_source: self.traffic_source,
            consent_state: self.consent_state,
            gdpr_applies: self.gdpr_applies,
            consent_string_status: self.consent_string_status,
            cmp_id: self.cmp_id,
            personal_data_allowed: self.personal_data_allowed,
            visitor_id: self.visitor_id,
            session_id: self.session_id,
            ivt_flags,
            traffic_class,
            decision_source: self.decision_source,
            order_id: self.order_id,
            revenue_minor: self.revenue_minor,
            currency: normalized_currency,
            // Browser beacons on the public intake may never forge a server-verified conversion.
            verified: false,
            sdk_version,
            setup_version: self.setup_version,
            creative_hash: self.creative_hash,
            propensity: self.propensity,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_event() -> IncomingEvent {
        IncomingEvent {
            event_id: Uuid::now_v7(),
            client_time: Utc::now(),
            event_type: EventType::Render,
            placement_id: 10,
            format: Format::HeroCarousel,
            campaign_id: 20,
            line_item_id: 30,
            creative_id: 40,
            sponsor_id: 0,
            product_id: String::new(),
            slot_index: 0,
            impression_id: Uuid::now_v7(),
            page_type: PageType::Home,
            page_path: "/".to_string(),
            viewport_w: 1440,
            client_signals: 0,
            traffic_source: "direct".to_string(),
            consent_state: ConsentState::Aggregate,
            gdpr_applies: GdprApplies::Yes,
            consent_string_status: ConsentStringStatus::None,
            cmp_id: 0,
            personal_data_allowed: false,
            visitor_id: None,
            session_id: None,
            decision_source: DecisionSource::Static,
            order_id: String::new(),
            revenue_minor: 0,
            currency: "CZK".to_string(),
            verified: false,
            setup_version: 1,
            creative_hash: "ab12cd34".to_string(),
            propensity: 1.0,
        }
    }

    fn sample_batch(events: Vec<IncomingEvent>) -> IncomingEventBatch {
        IncomingEventBatch {
            schema_version: EVENT_SCHEMA_V1,
            tenant_id: 1,
            shop_id: 2,
            seq: 1,
            dropped_n: 0,
            sdk_version: "0.1.0".to_string(),
            events,
        }
    }

    #[test]
    fn valid_batch_passes_parse_and_validate() {
        let batch = sample_batch(vec![sample_event()]);
        let raw = serde_json::to_vec(&batch).expect("serialize batch");
        let parsed = IncomingEventBatch::parse_and_validate(&raw).expect("valid batch");
        assert_eq!(parsed.events.len(), 1);
    }

    #[test]
    fn legacy_payloads_without_client_signals_deserialize_to_zero() {
        // SDK clients predating `01d` omit the field entirely; `deny_unknown_fields` must not
        // turn the additive `#[serde(default)]` into a 400.
        let mut val = serde_json::to_value(sample_batch(vec![sample_event()])).expect("to value");
        val["events"][0]
            .as_object_mut()
            .expect("obj")
            .remove("client_signals");
        let raw = serde_json::to_vec(&val).expect("to vec");
        let parsed = IncomingEventBatch::parse_and_validate(&raw).expect("legacy batch");
        assert_eq!(parsed.events[0].client_signals, client_signals::NONE);

        let mut flagged = sample_event();
        flagged.client_signals = client_signals::WEBDRIVER | client_signals::HIDDEN_AT_RENDER;
        let raw = serde_json::to_vec(&sample_batch(vec![flagged])).expect("to vec");
        let parsed = IncomingEventBatch::parse_and_validate(&raw).expect("flagged batch");
        assert_eq!(
            parsed.events[0].client_signals,
            client_signals::WEBDRIVER | client_signals::HIDDEN_AT_RENDER
        );
    }

    #[test]
    fn rejects_payload_over_16kb() {
        let oversized = vec![b' '; MAX_EVENT_BATCH_BYTES + 1];
        let err = IncomingEventBatch::parse_and_validate(&oversized).unwrap_err();
        assert!(matches!(err, EventValidationError::PayloadTooLarge { .. }));
    }

    #[test]
    fn rejects_unknown_fields_on_batch_and_event() {
        let mut val = serde_json::to_value(sample_batch(vec![sample_event()])).expect("to value");
        val.as_object_mut()
            .expect("obj")
            .insert("unexpected".to_string(), serde_json::json!(true));
        let raw = serde_json::to_vec(&val).expect("to vec");
        let err = IncomingEventBatch::parse_and_validate(&raw).unwrap_err();
        assert!(matches!(err, EventValidationError::InvalidJson(_)));

        let mut val2 = serde_json::to_value(sample_batch(vec![sample_event()])).expect("to value");
        val2["events"][0]
            .as_object_mut()
            .expect("obj")
            .insert("rogue_field".to_string(), serde_json::json!(123));
        let raw2 = serde_json::to_vec(&val2).expect("to vec");
        let err2 = IncomingEventBatch::parse_and_validate(&raw2).unwrap_err();
        assert!(matches!(err2, EventValidationError::InvalidJson(_)));
    }

    #[test]
    fn rejects_missing_ids_and_empty_or_huge_batches() {
        let mut batch = sample_batch(vec![sample_event()]);
        batch.tenant_id = 0;
        assert_eq!(
            batch.validate(),
            Err(EventValidationError::MissingShopScope)
        );

        let empty = sample_batch(vec![]);
        assert_eq!(
            empty.validate(),
            Err(EventValidationError::InvalidBatchCount(0))
        );

        let too_many = sample_batch(
            (0..=MAX_EVENT_BATCH_COUNT)
                .map(|_| sample_event())
                .collect(),
        );
        assert_eq!(
            too_many.validate(),
            Err(EventValidationError::InvalidBatchCount(
                MAX_EVENT_BATCH_COUNT + 1
            ))
        );

        let mut nil_ev = sample_event();
        nil_ev.event_id = Uuid::nil();
        assert_eq!(
            sample_batch(vec![nil_ev]).validate(),
            Err(EventValidationError::NilEventId { index: 0 })
        );

        let mut nil_imp = sample_event();
        nil_imp.impression_id = Uuid::nil();
        assert_eq!(
            sample_batch(vec![nil_imp]).validate(),
            Err(EventValidationError::MissingImpressionId { index: 0 })
        );
    }

    #[test]
    fn visitor_and_session_ids_allowed_only_with_consent() {
        let mut denied = sample_event();
        denied.consent_state = ConsentState::Denied;
        denied.personal_data_allowed = false;
        denied.visitor_id = Some(Uuid::now_v7());
        assert_eq!(
            sample_batch(vec![denied]).validate(),
            Err(EventValidationError::IdentifiersWithoutConsent { index: 0 })
        );

        let mut aggregate_with_flag = sample_event();
        aggregate_with_flag.consent_state = ConsentState::Aggregate;
        aggregate_with_flag.personal_data_allowed = true;
        aggregate_with_flag.session_id = Some(Uuid::now_v7());
        assert_eq!(
            sample_batch(vec![aggregate_with_flag]).validate(),
            Err(EventValidationError::IdentifiersWithoutConsent { index: 0 })
        );

        let mut granted = sample_event();
        granted.consent_state = ConsentState::Granted;
        granted.personal_data_allowed = true;
        granted.visitor_id = Some(Uuid::now_v7());
        granted.session_id = Some(Uuid::now_v7());
        assert!(sample_batch(vec![granted]).validate().is_ok());
    }

    #[test]
    fn rejects_query_strings_in_page_path() {
        let mut ev = sample_event();
        ev.page_path = "/kategorie?utm_source=google".to_string();
        assert_eq!(
            sample_batch(vec![ev]).validate(),
            Err(EventValidationError::InvalidPagePath { index: 0 })
        );
    }

    fn enrich_sample(ev: IncomingEvent) -> Event {
        ev.enrich(
            EVENT_SCHEMA_V1,
            1,
            2,
            "0.1.0".to_string(),
            Utc::now(),
            DeviceClass::Desktop,
            "CZ".to_string(),
            ivt_flags::NONE,
            TrafficClass::Valid,
        )
    }

    #[test]
    fn enrich_never_trusts_a_client_asserted_verified_purchase() {
        let mut ev = sample_event();
        ev.event_type = EventType::Purchase;
        ev.impression_id = Uuid::nil();
        ev.revenue_minor = 50_000;
        ev.verified = true;
        ev.order_id = "ORD-1".to_string();
        assert!(sample_batch(vec![ev.clone()]).validate().is_ok());

        let enriched = enrich_sample(ev);
        assert!(!enriched.verified);
        assert_eq!(enriched.revenue_minor, 50_000);
    }

    #[test]
    fn rejects_negative_and_non_purchase_revenue() {
        let mut negative = sample_event();
        negative.revenue_minor = -100;
        assert_eq!(
            sample_batch(vec![negative]).validate(),
            Err(EventValidationError::InvalidRevenue { index: 0 })
        );

        let mut render_with_revenue = sample_event();
        render_with_revenue.event_type = EventType::Render;
        render_with_revenue.revenue_minor = 100;
        assert_eq!(
            sample_batch(vec![render_with_revenue]).validate(),
            Err(EventValidationError::InvalidRevenue { index: 0 })
        );

        let mut purchase = sample_event();
        purchase.event_type = EventType::Purchase;
        purchase.impression_id = Uuid::nil();
        purchase.revenue_minor = 100;
        assert!(sample_batch(vec![purchase]).validate().is_ok());
    }

    #[test]
    fn rejects_fragment_page_paths_and_control_characters() {
        let mut fragment = sample_event();
        fragment.page_path = "/kategorie/psi#recenze".to_string();
        assert_eq!(
            sample_batch(vec![fragment]).validate(),
            Err(EventValidationError::InvalidPagePath { index: 0 })
        );

        let mut control_path = sample_event();
        control_path.page_path = "/kategorie\u{1}psi".to_string();
        assert_eq!(
            sample_batch(vec![control_path]).validate(),
            Err(EventValidationError::InvalidPagePath { index: 0 })
        );

        for inject in [
            |ev: &mut IncomingEvent| ev.product_id = "p\u{7f}1".to_string(),
            |ev: &mut IncomingEvent| ev.order_id = "o\u{1f}1".to_string(),
            |ev: &mut IncomingEvent| ev.creative_hash = "c\u{0}1".to_string(),
            |ev: &mut IncomingEvent| ev.traffic_source = "t\u{1b}1".to_string(),
        ] {
            let mut ev = sample_event();
            inject(&mut ev);
            assert!(
                matches!(
                    sample_batch(vec![ev]).validate(),
                    Err(EventValidationError::InvalidFieldChars { index: 0, .. })
                ),
                "control characters must be rejected"
            );
        }
    }

    #[test]
    fn caps_traffic_source_at_the_id_string_limit() {
        let mut ev = sample_event();
        ev.traffic_source = "a".repeat(MAX_ID_STRING_LEN);
        assert!(sample_batch(vec![ev.clone()]).validate().is_ok());

        ev.traffic_source = "a".repeat(MAX_ID_STRING_LEN + 1);
        assert_eq!(
            sample_batch(vec![ev]).validate(),
            Err(EventValidationError::FieldTooLong {
                index: 0,
                field: "traffic_source"
            })
        );
    }
}
