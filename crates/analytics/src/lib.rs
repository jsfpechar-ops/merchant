//! ClickHouse client, migrations, and typed batch insertion for `merchant`.

pub mod attribution;
pub mod billing_query;
pub mod billing_spend;
pub mod compiler;
pub mod export;
pub mod migrations;
pub mod registry;
pub mod replay;
pub mod reports;
pub mod row;
pub mod traffic_quality;

use anyhow::Context;
use clickhouse::Client;
use sc_core::event::Event;

pub use migrations::run_migrations;
pub use row::EventRow;

#[derive(Debug, Clone)]
pub struct ClickHouseConfig {
    pub url: String,
    pub database: String,
    pub user: String,
    pub password: String,
}

impl ClickHouseConfig {
    pub fn from_env() -> Self {
        Self {
            url: std::env::var("CLICKHOUSE_URL")
                .unwrap_or_else(|_| "http://127.0.0.1:8123".to_string()),
            database: std::env::var("CLICKHOUSE_DATABASE")
                .unwrap_or_else(|_| "merchant".to_string()),
            user: std::env::var("CLICKHOUSE_USER").unwrap_or_else(|_| "merchant".to_string()),
            password: std::env::var("CLICKHOUSE_PASSWORD")
                .unwrap_or_else(|_| "merchant".to_string()),
        }
    }

    pub fn client(&self) -> Client {
        Client::default()
            .with_url(&self.url)
            .with_database(&self.database)
            .with_user(&self.user)
            .with_password(&self.password)
    }
}

/// Inserts a batch of events into ClickHouse `events` with insert deduplication enabled.
///
/// The caller supplies a stable `dedup_token` (e.g. derived from the JetStream sequence range)
/// so retrying the same batch after a transient network error does not duplicate rows.
pub async fn insert_events_batch(
    client: &Client,
    events: &[Event],
    dedup_token: &str,
) -> anyhow::Result<usize> {
    if events.is_empty() {
        return Ok(0);
    }
    let insert_client = client
        .clone()
        .with_setting("insert_deduplicate", "1")
        .with_setting("insert_deduplication_token", dedup_token);

    let mut insert = insert_client
        .insert::<EventRow>("events")
        .await
        .context("prepare ClickHouse insert into events")?;

    for ev in events {
        let row = EventRow::from(ev);
        insert
            .write(&row)
            .await
            .context("write EventRow to ClickHouse insert stream")?;
    }

    insert
        .end()
        .await
        .context("commit ClickHouse insert batch")?;

    Ok(events.len())
}

/// Applies ClickHouse migrations using the configuration from the environment. Shared by
/// `sc-migrate-ch` and `merchant migrate ch` so both run the same versioned schema steps.
pub async fn run_migrations_from_env() -> anyhow::Result<()> {
    let cfg = ClickHouseConfig::from_env();
    let client = cfg.client();
    run_migrations(&client, &cfg.database).await?;
    tracing::info!(database = %cfg.database, "ClickHouse migrations applied successfully");
    Ok(())
}
