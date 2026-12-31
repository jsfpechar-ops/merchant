//! Collector service: env configuration, GIVT list validation, NATS publisher with the disk spool,
//! and the HTTP listener. The `sc-collector` binary runs [`run`]; `merchant serve` runs
//! [`prepare`] and [`CollectorService::run`] so every role shares one shutdown signal.

use crate::http::{router, CollectorState};
use crate::ivt::IvtClassifier;
use crate::publisher::EventPublisher;
use crate::rate_limit::SaltedIpRateLimiter;
use crate::spool::DiskSpool;
use anyhow::Context;
use axum::Router;
use sc_core::limits::IVT_LIST_RELOAD_INTERVAL;
use sc_telemetry::PipelineMetrics;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::{watch, RwLock};
use tracing::Instrument;

pub struct CollectorService {
    listener: TcpListener,
    addr: String,
    trust_proxy_headers: bool,
    publisher: EventPublisher,
    ivt: Arc<RwLock<IvtClassifier>>,
    app: Router,
}

pub async fn prepare() -> anyhow::Result<CollectorService> {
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

    let app = router(CollectorState {
        publisher: publisher.clone(),
        ivt: Arc::clone(&ivt),
        metrics,
        rate_limiter: Arc::new(std::sync::Mutex::new(SaltedIpRateLimiter::from_defaults())),
        trust_proxy_headers,
    });

    let listener = TcpListener::bind(&addr)
        .await
        .with_context(|| format!("bind collector on {addr}"))?;

    Ok(CollectorService {
        listener,
        addr,
        trust_proxy_headers,
        publisher,
        ivt,
        app,
    })
}

impl CollectorService {
    pub async fn run(self, shutdown: watch::Receiver<bool>) -> anyhow::Result<()> {
        let drain_task = tokio::spawn(
            self.publisher
                .clone()
                .drain_loop(shutdown.clone())
                .in_current_span(),
        );
        let ivt_reload_task = tokio::spawn(
            IvtClassifier::reload_loop(
                Arc::clone(&self.ivt),
                IVT_LIST_RELOAD_INTERVAL,
                shutdown.clone(),
            )
            .in_current_span(),
        );

        tracing::info!(
            addr = %self.addr,
            trust_proxy_headers = self.trust_proxy_headers,
            "sc-collector listening"
        );

        axum::serve(
            self.listener,
            self.app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(wait_for_shutdown(shutdown))
        .await
        .context("serve sc-collector")?;

        let _ = drain_task.await;
        let _ = ivt_reload_task.await;
        Ok(())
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
