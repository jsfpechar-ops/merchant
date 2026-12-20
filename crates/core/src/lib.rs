//! Platform-neutral core: domain types, versioned event schema, server state machines,
//! setup validity checks, protocol limits, and connector traits.
//!
//! Nothing in here may know about Shoptet, Shopify, or any specific website.

pub mod ad_rules;
pub mod artifacts;
pub mod event;
pub mod hmac;
pub mod limits;
pub mod money;
pub mod net;
pub mod seasonal;
pub mod setup;
pub mod state_machines;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::fmt;

pub type Result<T> = anyhow::Result<T>;

/// Explicit tenant identifier required by every tenant-scoped query signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TenantId(pub i64);

impl TenantId {
    pub fn as_i64(self) -> i64 {
        self.0
    }
}

impl fmt::Display for TenantId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Monetary amount in integer minor units paired with a 3-letter ISO-4217 currency code.
/// Floats are never used for money.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Money {
    pub amount_minor: i64,
    pub currency: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    Shoptet,
    Shopify,
    WebEmbed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Shop {
    pub id: i64,
    pub tenant_id: TenantId,
    pub platform: Platform,
    pub time_zone: String,
    pub currency: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Order {
    pub external_id: String,
    pub revenue_minor: i64,
    pub currency: String,
    /// `true` when verified against a platform API; `false` when site-reported.
    pub verified: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SyncReport {
    pub upserted: u64,
    pub removed: u64,
}

pub type PublishId = i64;

#[async_trait]
pub trait CatalogSource: Send + Sync {
    async fn sync(&self, shop: &Shop) -> Result<SyncReport>;
}

#[async_trait]
pub trait Publisher: Send + Sync {
    async fn publish(&self, shop: &Shop, setup: &setup::SetupDocument) -> Result<PublishId>;
}

#[async_trait]
pub trait OrderSource: Send + Sync {
    async fn ingest(&self, shop: &Shop, raw: serde_json::Value) -> Result<Option<Order>>;
}
