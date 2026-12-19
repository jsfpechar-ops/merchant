use anyhow::Context;
use sc_decision::catalog::DecisionCatalog;
use sc_decision::config::DecisionConfig;
use sc_decision::http::{router, DecisionState};
use sc_decision::valkey::ValkeyStore;
use std::sync::Arc;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _telemetry = sc_telemetry::init("sc-decision")?;
    let config = DecisionConfig::from_env();

    let catalog = match &config.catalog_path {
        Some(path) => {
            let bytes = std::fs::read(path)
                .with_context(|| format!("read decision catalog {}", path.display()))?;
            DecisionCatalog::from_json(&bytes).context("load decision catalog")?
        }
        None => DecisionCatalog::default(),
    };

    let store = ValkeyStore::connect(&config.valkey_url, config.valkey_timeout)
        .await
        .context("connect to Valkey")?;

    let state = DecisionState {
        store: Arc::new(store),
        catalog: Arc::new(catalog),
        valkey_timeout: config.valkey_timeout,
        metrics: sc_telemetry::PipelineMetrics::new("sc-decision"),
    };

    let listener = tokio::net::TcpListener::bind(&config.addr)
        .await
        .with_context(|| format!("bind decision service on {}", config.addr))?;
    tracing::info!(
        addr = %config.addr,
        valkey_timeout_ms = config.valkey_timeout.as_millis() as u64,
        "sc-decision listening"
    );

    axum::serve(listener, router(state))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .context("serve sc-decision")?;
    Ok(())
}
