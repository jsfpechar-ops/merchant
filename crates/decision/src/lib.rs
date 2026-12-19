//! Live decision service for `POST /v1/decide` (`docs/RUNTIME-PROTOCOL.md` §2 B7).
//!
//! The storefront never depends on this crate being up: the SDK renders its static setup
//! whenever the call fails or exceeds `LIVE_DECISION_TIMEOUT_MS`. Pacing, frequency caps and
//! budgets live in Valkey and are checked atomically per request.

pub mod caps;
pub mod catalog;
pub mod config;
pub mod holdout;
pub mod http;
pub mod select;
pub mod valkey;
