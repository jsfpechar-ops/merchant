use anyhow::Context;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _telemetry = sc_telemetry::init("sc-migrate-pg")?;
    // Migrations run as the owner role (sc_owner, BYPASSRLS), never as the runtime role
    // (sc_app, NOBYPASSRLS). MIGRATION_DATABASE_URL carries the owner credentials;
    // DATABASE_URL is the fallback for local dev where both roles are the same superuser.
    let database_url = std::env::var("MIGRATION_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .context("MIGRATION_DATABASE_URL (or DATABASE_URL) environment variable must be set")?;

    let pool = sc_db::connect(&database_url, 4).await?;
    sc_db::run_migrations(&pool).await?;
    tracing::info!("Postgres migrations applied successfully");
    Ok(())
}
