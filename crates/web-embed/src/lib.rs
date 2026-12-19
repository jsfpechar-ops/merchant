//! Any-website connector: Heureka / Zbozi / Google Merchant feed sync, generic order ingestion and
//! the static CDN publisher with a read-back gate.

// Implements sc_core::{CatalogSource, Publisher, OrderSource}.
#[allow(unused_imports)]
use sc_core::{CatalogSource, OrderSource, Publisher};

pub mod feed;
pub mod orders;
pub mod publisher;
