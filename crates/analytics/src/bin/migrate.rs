#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _telemetry = sc_telemetry::init("sc-migrate-ch")?;
    sc_analytics::run_migrations_from_env().await
}
