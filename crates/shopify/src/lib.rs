//! Shopify connector: GraphQL-only Admin client, OAuth/App Bridge sessions, mandatory GDPR privacy
//! webhooks, minimal-PII verified orders, GraphQL Billing helpers, base64 HMAC webhook verification,
//! nightly 10-point JSONL bulk catalog sync and the setup artifact publisher.
//!
//! Implements `sc_core::{CatalogSource, Publisher, OrderSource}`. Nothing in this crate talks to the
//! REST Admin API: [`client::ShopifyClientConfig::graphql_url`] is the only admin URL it can build,
//! and no shopper PII is ever named by a payload struct.

#[allow(unused_imports)]
use sc_core::{CatalogSource, OrderSource, Publisher};

pub mod billing;
pub mod bulk_sync;
pub mod client;
pub mod oauth;
pub mod orders;
pub mod privacy;
pub mod publisher;
pub mod webhooks;
