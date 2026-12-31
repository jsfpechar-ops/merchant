#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _telemetry = sc_telemetry::init("sc-migrate-pg")?;
    sc_db::run_migrations_from_env().await
}
