//! Control-plane API service: configuration validation, Postgres and ClickHouse wiring, and the
//! listener. The `sc-api` binary and `merchant serve --role api` both run [`run`].
//!
//! Startup order matters: configuration is validated (and the `DEV_AUTH_BYPASS` guard runs)
//! before the listener binds, so an unsafe configuration can never serve a single request.

use crate::config::AppConfig;
use crate::{build_router, AppState};
use anyhow::Context;

pub async fn run() -> anyhow::Result<()> {
    let config = AppConfig::from_env().context("load sc-api configuration")?;
    tracing::info!(
        app_env = %config.app_env,
        dev_auth_bypass = config.dev_auth_bypass,
        "sc-api configuration validated"
    );

    // Migrations run as a separate deploy step via sc-migrate-pg with the owner role
    // (MIGRATION_DATABASE_URL). The runtime role (sc_app, NOBYPASSRLS) must not own or
    // alter schema objects, so the API never migrates at startup (P0-01).
    let pool = sc_db::connect(&config.database_url, config.db_max_connections).await?;
    let client = config.clickhouse.client();
    let addr = config.api_addr.clone();

    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .with_context(|| format!("bind sc-api on {addr}"))?;
    tracing::info!(%addr, "sc-api listening");

    axum::serve(listener, build_router(AppState::new(pool, client, config)))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .context("serve sc-api")?;

    Ok(())
}
