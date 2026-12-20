//! Worker configuration from the environment (`AGENTS.md` §5: env only, never secrets in code).

use anyhow::Context;
use std::time::Duration;

pub const DEFAULT_CDN_DIR: &str = "./data/cdn";
pub const DEFAULT_NATS_URL: &str = "nats://127.0.0.1:4222";
pub const DEFAULT_EVENTS_STREAM: &str = "WORKER_EVENTS_V1";
pub const DEFAULT_PACING_INTERVAL_SECS: u64 = 60;
pub const DEFAULT_OUTBOX_INTERVAL_SECS: u64 = 1;
pub const DEFAULT_BILLING_INTERVAL_SECS: u64 = 60 * 60;
pub const DEFAULT_CATALOG_DRIFT_INTERVAL_SECS: u64 = 60;
pub const DEFAULT_ATTRIBUTION_INTERVAL_SECS: u64 = 60;
pub const DEFAULT_AUTOPILOT_ANOMALY_INTERVAL_SECS: u64 = 60 * 60;
pub const DEFAULT_AUTOPILOT_FATIGUE_INTERVAL_SECS: u64 = 24 * 60 * 60;
pub const DEFAULT_AUTOPILOT_HOLDOUT_INTERVAL_SECS: u64 = 60 * 60;
pub const DEFAULT_AUTOPILOT_PRIOR_CTR_BP: i64 = 200;
pub const DEFAULT_SLOT_HEALTH_INTERVAL_SECS: u64 = 15 * 60;
pub const DEFAULT_WEEKLY_REPORT_INTERVAL_SECS: u64 = 7 * 24 * 60 * 60;
pub const DEFAULT_SCHEDULED_REPORT_INTERVAL_SECS: u64 = 60;
pub const DEFAULT_SIVT_STREAM_INTERVAL_SECS: u64 = 60;
pub const DEFAULT_SIVT_NIGHTLY_INTERVAL_SECS: u64 = 60 * 60;
pub const DEFAULT_SIVT_NIGHTLY_DELAY_SECS: u64 = 60 * 60;
pub const DEFAULT_MAIL_FROM: &str = "ads@merchant.example.eu";
pub const DEFAULT_DB_MAX_CONNECTIONS: u32 = 25;
pub const MIN_DB_MAX_CONNECTIONS: u32 = 4;
pub const MAX_DB_MAX_CONNECTIONS: u32 = 100;

#[derive(Debug, Clone)]
pub struct WorkerConfig {
    pub database_url: String,
    pub clickhouse: sc_analytics::ClickHouseConfig,
    pub cdn_dir: String,
    /// Cloudflare R2 credentials; `None` publishes the artifacts to [`Self::cdn_dir`] instead.
    pub r2: Option<sc_storage::R2Config>,
    pub nats_url: String,
    pub events_stream: String,
    pub pacing_interval: Duration,
    pub valkey_url: Option<String>,
    pub outbox_interval: Duration,
    pub billing_interval: Duration,
    pub catalog_drift_interval: Duration,
    pub attribution_interval: Duration,
    pub autopilot_anomaly_interval: Duration,
    pub autopilot_fatigue_interval: Duration,
    pub autopilot_holdout_interval: Duration,
    /// Pooled click rate, in basis points, a creative must still beat to be worth keeping.
    pub autopilot_prior_ctr_bp: i64,
    pub slot_health_interval: Duration,
    pub weekly_report_interval: Duration,
    pub scheduled_report_interval: Duration,
    /// Streaming micro-batch cadence of the Layer-4 SIVT rules.
    pub sivt_stream_interval: Duration,
    /// Nightly re-scoring cadence (robust CTR outlier and attribute cluster need a whole day).
    pub sivt_nightly_interval: Duration,
    /// How long after the shop's local midnight the nightly pass starts, so it completes before
    /// the 6-hour billing close that gates on `sivt_runs`.
    pub sivt_nightly_delay: Duration,
    /// Sender address of merchant email; defaults to a neutral, non-branded mailbox.
    pub mail_from: String,
    /// Directory of the development mailer, used whenever `RESEND_API_KEY` is unset.
    pub mail_dev_outbox_dir: String,
    /// Resend API key. Never logged, never echoed, never rendered.
    pub resend_api_key: Option<String>,
    /// Local directory the scheduled-report worker writes its export files to.
    pub export_dir: String,
    /// Size of the Postgres pool eleven concurrent loops share.
    pub db_max_connections: u32,
}

fn sc_workers_mail_outbox_default() -> &'static str {
    crate::weekly_report::DEFAULT_MAIL_OUTBOX_DIR
}

fn var_or(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
}

fn optional_var(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn secs_or(name: &str, default: u64) -> anyhow::Result<Duration> {
    match std::env::var(name) {
        Ok(raw) => {
            let parsed: u64 = raw
                .trim()
                .parse()
                .with_context(|| format!("{name} must be a whole number of seconds"))?;
            if parsed == 0 {
                anyhow::bail!("{name} must be greater than zero");
            }
            Ok(Duration::from_secs(parsed))
        }
        Err(_) => Ok(Duration::from_secs(default)),
    }
}

/// Clamps a configured pool size into the range eleven concurrent loops can share safely.
pub fn clamp_db_max_connections(value: u32) -> u32 {
    value.clamp(MIN_DB_MAX_CONNECTIONS, MAX_DB_MAX_CONNECTIONS)
}

fn connections_or(name: &str, default: u32) -> anyhow::Result<u32> {
    match std::env::var(name) {
        Ok(raw) => {
            let parsed: u32 = raw
                .trim()
                .parse()
                .with_context(|| format!("{name} must be a whole number of connections"))?;
            Ok(clamp_db_max_connections(parsed))
        }
        Err(_) => Ok(default),
    }
}

fn bp_or(name: &str, default: i64) -> anyhow::Result<i64> {
    match std::env::var(name) {
        Ok(raw) => {
            let parsed: i64 = raw
                .trim()
                .parse()
                .with_context(|| format!("{name} must be a whole number of basis points"))?;
            if !(0..=10_000).contains(&parsed) {
                anyhow::bail!("{name} must be between 0 and 10000 basis points");
            }
            Ok(parsed)
        }
        Err(_) => Ok(default),
    }
}

impl WorkerConfig {
    pub fn from_env() -> anyhow::Result<Self> {
        Ok(Self {
            database_url: std::env::var("DATABASE_URL").context("DATABASE_URL must be set")?,
            clickhouse: sc_analytics::ClickHouseConfig::from_env(),
            cdn_dir: var_or("CDN_DIR", DEFAULT_CDN_DIR),
            r2: sc_storage::R2Config::from_env()?,
            nats_url: var_or("NATS_URL", DEFAULT_NATS_URL),
            events_stream: var_or("WORKER_EVENTS_STREAM", DEFAULT_EVENTS_STREAM),
            pacing_interval: secs_or("PACING_INTERVAL_SECS", DEFAULT_PACING_INTERVAL_SECS)?,
            valkey_url: optional_var("VALKEY_URL"),
            outbox_interval: secs_or("OUTBOX_INTERVAL_SECS", DEFAULT_OUTBOX_INTERVAL_SECS)?,
            billing_interval: secs_or("BILLING_INTERVAL_SECS", DEFAULT_BILLING_INTERVAL_SECS)?,
            attribution_interval: secs_or(
                "ATTRIBUTION_INTERVAL_SECS",
                DEFAULT_ATTRIBUTION_INTERVAL_SECS,
            )?,
            catalog_drift_interval: secs_or(
                "CATALOG_DRIFT_INTERVAL_SECS",
                DEFAULT_CATALOG_DRIFT_INTERVAL_SECS,
            )?,
            autopilot_anomaly_interval: secs_or(
                "AUTOPILOT_ANOMALY_INTERVAL_SECS",
                DEFAULT_AUTOPILOT_ANOMALY_INTERVAL_SECS,
            )?,
            autopilot_fatigue_interval: secs_or(
                "AUTOPILOT_FATIGUE_INTERVAL_SECS",
                DEFAULT_AUTOPILOT_FATIGUE_INTERVAL_SECS,
            )?,
            autopilot_holdout_interval: secs_or(
                "AUTOPILOT_HOLDOUT_INTERVAL_SECS",
                DEFAULT_AUTOPILOT_HOLDOUT_INTERVAL_SECS,
            )?,
            autopilot_prior_ctr_bp: bp_or(
                "AUTOPILOT_PRIOR_CTR_BP",
                DEFAULT_AUTOPILOT_PRIOR_CTR_BP,
            )?,
            slot_health_interval: secs_or(
                "SLOT_HEALTH_INTERVAL_SECS",
                DEFAULT_SLOT_HEALTH_INTERVAL_SECS,
            )?,
            weekly_report_interval: secs_or(
                "WEEKLY_REPORT_INTERVAL_SECS",
                DEFAULT_WEEKLY_REPORT_INTERVAL_SECS,
            )?,
            scheduled_report_interval: secs_or(
                "SCHEDULED_REPORT_INTERVAL_SECS",
                DEFAULT_SCHEDULED_REPORT_INTERVAL_SECS,
            )?,
            sivt_stream_interval: secs_or(
                "SIVT_STREAM_INTERVAL_SECS",
                DEFAULT_SIVT_STREAM_INTERVAL_SECS,
            )?,
            sivt_nightly_interval: secs_or(
                "SIVT_NIGHTLY_INTERVAL_SECS",
                DEFAULT_SIVT_NIGHTLY_INTERVAL_SECS,
            )?,
            sivt_nightly_delay: secs_or(
                "SIVT_NIGHTLY_DELAY_SECS",
                DEFAULT_SIVT_NIGHTLY_DELAY_SECS,
            )?,
            mail_from: var_or("MAIL_FROM", DEFAULT_MAIL_FROM),
            mail_dev_outbox_dir: var_or("MAIL_DEV_OUTBOX_DIR", sc_workers_mail_outbox_default()),
            resend_api_key: std::env::var("RESEND_API_KEY")
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty()),
            export_dir: var_or("EXPORT_DIR", "./data/exports"),
            db_max_connections: connections_or(
                "WORKER_DB_MAX_CONNECTIONS",
                DEFAULT_DB_MAX_CONNECTIONS,
            )?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_documented_contract() {
        assert_eq!(DEFAULT_PACING_INTERVAL_SECS, 60);
        assert_eq!(DEFAULT_OUTBOX_INTERVAL_SECS, 1);
        assert_eq!(DEFAULT_BILLING_INTERVAL_SECS, 60 * 60);
        assert_eq!(DEFAULT_CATALOG_DRIFT_INTERVAL_SECS, 60);
        assert_eq!(DEFAULT_EVENTS_STREAM, "WORKER_EVENTS_V1");
        assert_eq!(DEFAULT_AUTOPILOT_ANOMALY_INTERVAL_SECS, 60 * 60);
        assert_eq!(DEFAULT_AUTOPILOT_FATIGUE_INTERVAL_SECS, 24 * 60 * 60);
        assert_eq!(DEFAULT_AUTOPILOT_PRIOR_CTR_BP, 200);
        assert_eq!(DEFAULT_CDN_DIR, "./data/cdn");
        assert_eq!(DEFAULT_SLOT_HEALTH_INTERVAL_SECS, 900);
        assert_eq!(DEFAULT_WEEKLY_REPORT_INTERVAL_SECS, 604_800);
        assert_eq!(DEFAULT_SIVT_STREAM_INTERVAL_SECS, 60);
        assert_eq!(DEFAULT_SIVT_NIGHTLY_INTERVAL_SECS, 3_600);
        assert_eq!(DEFAULT_SIVT_NIGHTLY_DELAY_SECS, 3_600);
        assert_eq!(DEFAULT_DB_MAX_CONNECTIONS, 25);
    }

    #[test]
    fn the_pool_size_is_clamped_into_the_documented_range() {
        assert_eq!(clamp_db_max_connections(1), MIN_DB_MAX_CONNECTIONS);
        assert_eq!(clamp_db_max_connections(4), 4);
        assert_eq!(clamp_db_max_connections(25), 25);
        assert_eq!(clamp_db_max_connections(100), MAX_DB_MAX_CONNECTIONS);
        assert_eq!(clamp_db_max_connections(10_000), MAX_DB_MAX_CONNECTIONS);
        assert_eq!(
            connections_or("SC_TEST_CONNECTIONS_ABSENT", DEFAULT_DB_MAX_CONNECTIONS).ok(),
            Some(25)
        );

        std::env::set_var("SC_TEST_CONNECTIONS_OK", "40");
        assert_eq!(connections_or("SC_TEST_CONNECTIONS_OK", 25).ok(), Some(40));
        std::env::set_var("SC_TEST_CONNECTIONS_LOW", "1");
        assert_eq!(connections_or("SC_TEST_CONNECTIONS_LOW", 25).ok(), Some(4));
        std::env::set_var("SC_TEST_CONNECTIONS_GARBAGE", "many");
        assert!(connections_or("SC_TEST_CONNECTIONS_GARBAGE", 25).is_err());
        std::env::remove_var("SC_TEST_CONNECTIONS_OK");
        std::env::remove_var("SC_TEST_CONNECTIONS_LOW");
        std::env::remove_var("SC_TEST_CONNECTIONS_GARBAGE");
    }

    #[test]
    fn basis_points_are_validated() {
        assert_eq!(
            bp_or("SC_TEST_BP_ABSENT", DEFAULT_AUTOPILOT_PRIOR_CTR_BP).ok(),
            Some(200)
        );
        std::env::set_var("SC_TEST_BP_GARBAGE", "-40");
        assert!(bp_or("SC_TEST_BP_GARBAGE", 200).is_err());
        std::env::set_var("SC_TEST_BP_OK", "150");
        assert_eq!(bp_or("SC_TEST_BP_OK", 200).ok(), Some(150));
        std::env::remove_var("SC_TEST_BP_GARBAGE");
        std::env::remove_var("SC_TEST_BP_OK");
    }

    #[test]
    fn optional_valkey_url_ignores_unset_and_blank_values() {
        std::env::remove_var("SC_TEST_VALKEY_URL");
        assert_eq!(optional_var("SC_TEST_VALKEY_URL"), None);
        std::env::set_var("SC_TEST_VALKEY_URL", "  ");
        assert_eq!(optional_var("SC_TEST_VALKEY_URL"), None);
        std::env::set_var("SC_TEST_VALKEY_URL", "  redis://127.0.0.1:6379  ");
        assert_eq!(
            optional_var("SC_TEST_VALKEY_URL").as_deref(),
            Some("redis://127.0.0.1:6379")
        );
        std::env::remove_var("SC_TEST_VALKEY_URL");
    }

    #[test]
    fn interval_parsing_rejects_zero_and_garbage() {
        assert!(secs_or("SC_TEST_INTERVAL_ABSENT", 5).is_ok());

        std::env::set_var("SC_TEST_INTERVAL_ZERO", "0");
        assert!(secs_or("SC_TEST_INTERVAL_ZERO", 5).is_err());
        std::env::set_var("SC_TEST_INTERVAL_GARBAGE", "soon");
        assert!(secs_or("SC_TEST_INTERVAL_GARBAGE", 5).is_err());
        std::env::set_var("SC_TEST_INTERVAL_OK", "15");
        assert_eq!(
            secs_or("SC_TEST_INTERVAL_OK", 5).ok(),
            Some(Duration::from_secs(15))
        );
        std::env::remove_var("SC_TEST_INTERVAL_ZERO");
        std::env::remove_var("SC_TEST_INTERVAL_GARBAGE");
        std::env::remove_var("SC_TEST_INTERVAL_OK");
    }
}
