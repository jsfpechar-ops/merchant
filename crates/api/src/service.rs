//! Control-plane API service: configuration validation, Postgres and ClickHouse wiring, and the
//! listener. The `sc-api` binary runs [`run`]; `merchant serve` runs [`prepare`] and
//! [`ApiService::run`] so all roles can share one process and one shutdown signal.
//!
//! Startup order matters: configuration is validated (and the `DEV_AUTH_BYPASS` guard runs)
//! before the listener binds, so an unsafe configuration can never serve a single request.

use crate::config::AppConfig;
use crate::{build_router, AppState};
use anyhow::Context;
use tokio::net::TcpListener;
use tokio::sync::watch;

pub struct ApiService {
    listener: TcpListener,
    addr: String,
    state: AppState,
}

pub async fn prepare() -> anyhow::Result<ApiService> {
    let config = AppConfig::from_env().context("load sc-api configuration")?;
    tracing::info!(
        app_env = %config.app_env,
        dev_auth_bypass = config.dev_auth_bypass,
        "sc-api configuration validated"
    );

    // Migrations run as a separate deploy step via `merchant migrate pg` (or `sc-migrate-pg`) with
    // the owner role (MIGRATION_DATABASE_URL). The runtime role (sc_app, NOBYPASSRLS) must not own
    // or alter schema objects, so the API never migrates at startup (P0-01).
    let pool = sc_db::connect(&config.database_url, config.db_max_connections).await?;
    let client = config.clickhouse.client();
    let addr = config.api_addr.clone();

    let listener = TcpListener::bind(&addr)
        .await
        .with_context(|| format!("bind sc-api on {addr}"))?;

    Ok(ApiService {
        listener,
        addr,
        state: AppState::new(pool, client, config),
    })
}

impl ApiService {
    pub async fn run(self, shutdown: watch::Receiver<bool>) -> anyhow::Result<()> {
        tracing::info!(addr = %self.addr, "sc-api listening");

        axum::serve(self.listener, build_router(self.state))
            .with_graceful_shutdown(wait_for_shutdown(shutdown))
            .await
            .context("serve sc-api")
    }
}

pub async fn run() -> anyhow::Result<()> {
    let service = prepare().await?;
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    tokio::spawn(async move {
        wait_for_os_shutdown_signal().await;
        let _ = shutdown_tx.send(true);
    });
    service.run(shutdown_rx).await
}

async fn wait_for_shutdown(mut shutdown: watch::Receiver<bool>) {
    let _ = shutdown.wait_for(|&flag| flag).await;
}

async fn wait_for_os_shutdown_signal() {
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut stream) => {
                stream.recv().await;
            }
            Err(err) => {
                tracing::warn!(error = %err, "failed to install SIGTERM handler");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate => {}
    }
}
