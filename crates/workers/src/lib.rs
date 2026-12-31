//! Background control-plane workers: setup compiler, 1-minute pacing loop, the transactional outbox
//! dispatcher, synthetic slot health, the weekly merchant summary and scheduled report delivery
//! (`docs/ARCHITECTURE.md` §3, `docs/RUNTIME-PROTOCOL.md` §5.3).

pub mod attribution;
pub mod autopilot;
pub mod billing;
pub mod catalog_drift;
pub mod config;
pub mod gsp;
pub mod outbox;
pub mod pacing;
pub mod publisher;
pub mod scheduled_reports;
pub mod service;
pub mod sivt;
pub mod slot_health;
pub mod weekly_report;
