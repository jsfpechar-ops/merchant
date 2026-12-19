//! Shoptet connector: API client, native webhooks (HMAC-SHA1, full payloads, async product
//! snapshot), `/template-include` payload, per-template position presets and the CDN publish target
//! with Cloudflare purge.

// Implements sc_core::{CatalogSource, Publisher, OrderSource}.
#[allow(unused_imports)]
use sc_core::{CatalogSource, OrderSource, Publisher};

pub mod client;
pub mod feed;
pub mod oauth;
pub mod orders;
pub mod presets;
pub mod publisher;
pub mod purge;
pub mod snapshot;
pub mod template_include;
pub mod webhooks;
