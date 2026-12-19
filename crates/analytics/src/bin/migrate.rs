#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _telemetry = sc_telemetry::init("sc-migrate-ch")?;
    let cfg = sc_analytics::ClickHouseConfig::from_env();
    let client = cfg.client();
    sc_analytics::run_migrations(&client, &cfg.database).await?;
    tracing::info!(database = %cfg.database, "ClickHouse migrations applied successfully");
    Ok(())
}
