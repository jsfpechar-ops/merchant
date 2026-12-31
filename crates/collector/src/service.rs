//! Collector service: env configuration, GIVT list validation, NATS publisher with the disk spool,
//! and the HTTP listener. The `sc-collector` binary and `merchant serve --role collector` both run
//! [`run`].

use crate::http::{router, CollectorState};
use crate::ivt::IvtClassifier;
use crate::publisher::EventPublisher;
use crate::rate_limit::SaltedIpRateLimiter;
use crate::spool::DiskSpool;
use anyhow::Context;
use sc_core::limits::IVT_LIST_RELOAD_INTERVAL;
use sc_telemetry::PipelineMetrics;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::RwLock;

pub async fn run() -> anyhow::Result<()> {
    let addr = std::env::var("COLLECTOR_ADDR").unwrap_or_else(|_| "127.0.0.1:8081".to_string());
    let nats_url =
        std::env::var("NATS_URL").unwrap_or_else(|_| "nats://127.0.0.1:4222".to_string());
    let stream_name =
        std::env::var("NATS_EVENTS_STREAM").unwrap_or_else(|_| "EVENTS_V1".to_string());
    let spool_dir =
        PathBuf::from(std::env::var("SPOOL_DIR").unwrap_or_else(|_| "./data/spool".to_string()));
    let app_env = std::env::var("APP_ENV").unwrap_or_else(|_| "dev".to_string());
    let trust_proxy_headers = std::env::var("COLLECTOR_TRUST_PROXY_HEADERS")
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            )
        })
        .unwrap_or(false);

    let metrics = PipelineMetrics::new("sc-collector");
    let classifier = IvtClassifier::from_env().context("load GIVT data lists")?;
    classifier
        .validate_for_env(&app_env)
        .context("validate GIVT data lists for APP_ENV")?;
    let ivt = Arc::new(RwLock::new(classifier));
    let spool = DiskSpool::new(spool_dir)?;
    let publisher = EventPublisher::new(nats_url, stream_name, spool, metrics.clone()).await;

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let drain_task = tokio::spawn(publisher.clone().drain_loop(shutdown_rx.clone()));
    let ivt_reload_task = tokio::spawn(IvtClassifier::reload_loop(
        Arc::clone(&ivt),
        IVT_LIST_RELOAD_INTERVAL,
        shutdown_rx,
    ));

    let app = router(CollectorState {
        publisher,
        ivt,
        metrics,
        rate_limiter: Arc::new(std::sync::Mutex::new(SaltedIpRateLimiter::from_defaults())),
        trust_proxy_headers,
    });

    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .with_context(|| format!("bind collector on {addr}"))?;
    tracing::info!(%addr, trust_proxy_headers, "sc-collector listening");

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        let _ = tokio::signal::ctrl_c().await;
        let _ = shutdown_tx.send(true);
    })
    .await
    .context("serve sc-collector")?;

    let _ = drain_task.await;
    let _ = ivt_reload_task.await;
    Ok(())
}
