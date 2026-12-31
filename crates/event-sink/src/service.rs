//! Event-sink service: the durable JetStream consumer, the Parquet archive, and the optional
//! health probe listener. The `sc-event-sink` binary and `merchant serve --role event-sink` both
//! run [`run`].

use crate::archive::LocalParquetArchiver;
use crate::consumer::{run_sink, SinkConfig};
use anyhow::Context;
use sc_analytics::ClickHouseConfig;
use sc_telemetry::PipelineMetrics;
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tracing::Instrument;

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const PROBE_REQUEST_MAX_BYTES: usize = 1024;

pub struct EventSinkService {
    cfg: SinkConfig,
    archiver: LocalParquetArchiver,
    metrics: PipelineMetrics,
    nats: async_nats::Client,
    probe: Option<ProbeListener>,
}

struct ProbeListener {
    addr: String,
    listener: TcpListener,
}

pub async fn prepare() -> anyhow::Result<EventSinkService> {
    let cfg = SinkConfig::from_env();
    let archive_dir = PathBuf::from(
        std::env::var("ARCHIVE_DIR").unwrap_or_else(|_| "./data/archive".to_string()),
    );
    let archiver = LocalParquetArchiver::new(archive_dir)?;
    let metrics = PipelineMetrics::new("sc-event-sink");

    let nats = async_nats::connect(&cfg.nats_url)
        .await
        .with_context(|| format!("connect event-sink to NATS at {}", cfg.nats_url))?;

    let probe = match health_addr_from_env() {
        Some(addr) => {
            let listener = TcpListener::bind(&addr)
                .await
                .with_context(|| format!("bind event-sink health probe on {addr}"))?;
            Some(ProbeListener { addr, listener })
        }
        None => None,
    };

    Ok(EventSinkService {
        cfg,
        archiver,
        metrics,
        nats,
        probe,
    })
}

impl EventSinkService {
    pub async fn run(self, shutdown: tokio::sync::watch::Receiver<bool>) -> anyhow::Result<()> {
        let probe_task = self.probe.map(|probe| {
            tokio::spawn(
                serve_probes(
                    probe.listener,
                    probe.addr,
                    self.nats.clone(),
                    self.cfg.clickhouse.clone(),
                    shutdown.clone(),
                )
                .in_current_span(),
            )
        });

        let result = run_sink(self.cfg, self.archiver, self.metrics, self.nats, shutdown).await;

        if let Some(task) = probe_task {
            // The sink can stop without a shutdown signal (for example a failed stream setup). The
            // probe must not keep the sink task alive in that case, or the supervisor never sees it exit.
            task.abort();
            match task.await {
                Ok(()) => {}
                Err(err) if err.is_cancelled() => {}
                Err(err) => {
                    tracing::error!(error = %err, "event-sink health probe task panicked");
                }
            }
        }
        result
    }
}

pub async fn run() -> anyhow::Result<()> {
    let service = prepare().await?;
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        let _ = shutdown_tx.send(true);
    });
    service.run(shutdown_rx).await
}

fn health_addr_from_env() -> Option<String> {
    std::env::var("SINK_HEALTH_ADDR")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

async fn wait_for_shutdown_signal() {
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
    tracing::info!("shutdown signal received; draining event-sink");
}

async fn serve_probes(
    listener: TcpListener,
    addr: String,
    nats: async_nats::Client,
    clickhouse: ClickHouseConfig,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    tracing::info!(addr, "sc-event-sink health probe listening");

    loop {
        let accepted = tokio::select! {
            _ = shutdown.wait_for(|&flag| flag) => break,
            accepted = listener.accept() => accepted,
        };
        let (mut socket, _peer) = match accepted {
            Ok(accepted) => accepted,
            Err(err) => {
                tracing::warn!(error = %err, "failed to accept event-sink probe connection");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let nats = nats.clone();
        let clickhouse = clickhouse.clone();
        tokio::spawn(async move {
            if let Err(err) = answer_probe(&mut socket, &nats, &clickhouse).await {
                tracing::debug!(error = %err, "event-sink probe request failed");
            }
        });
    }
    tracing::info!(addr, "sc-event-sink health probe stopped");
}

async fn answer_probe(
    socket: &mut TcpStream,
    nats: &async_nats::Client,
    clickhouse: &ClickHouseConfig,
) -> anyhow::Result<()> {
    let mut request = [0u8; PROBE_REQUEST_MAX_BYTES];
    let read = tokio::time::timeout(PROBE_TIMEOUT, socket.read(&mut request))
        .await
        .context("event-sink probe read timed out")??;
    let head = std::str::from_utf8(&request[..read]).unwrap_or_default();
    let (status, body) = probe_response(request_path(head), nats, clickhouse).await;

    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n{body}",
        len = body.len()
    );
    socket
        .write_all(response.as_bytes())
        .await
        .context("write event-sink probe response")?;
    socket
        .flush()
        .await
        .context("flush event-sink probe response")?;
    Ok(())
}

fn request_path(head: &str) -> &str {
    head.lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or_default()
}

async fn probe_response(
    path: &str,
    nats: &async_nats::Client,
    clickhouse: &ClickHouseConfig,
) -> (&'static str, &'static str) {
    match path {
        "/healthz" => liveness_response(),
        "/readyz" => readiness_response(readiness(nats, clickhouse).await.is_ok()),
        _ => not_found_response(),
    }
}

fn liveness_response() -> (&'static str, &'static str) {
    ("200 OK", "{\"status\":\"ok\"}")
}

fn readiness_response(ready: bool) -> (&'static str, &'static str) {
    if ready {
        ("200 OK", "{\"status\":\"ready\"}")
    } else {
        ("503 Service Unavailable", "{\"status\":\"unavailable\"}")
    }
}

fn not_found_response() -> (&'static str, &'static str) {
    ("404 Not Found", "{\"error\":\"not_found\"}")
}

async fn readiness(nats: &async_nats::Client, clickhouse: &ClickHouseConfig) -> anyhow::Result<()> {
    if nats.connection_state() != async_nats::connection::State::Connected {
        anyhow::bail!("NATS connection is not established");
    }
    let client = clickhouse.client();
    tokio::time::timeout(PROBE_TIMEOUT, client.query("SELECT 1").fetch_one::<u8>())
        .await
        .context("ClickHouse readiness query timed out")?
        .context("ClickHouse readiness query failed")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_path_extracts_the_probe_route() {
        assert_eq!(
            request_path("GET /healthz HTTP/1.1\r\nHost: 127.0.0.1:8083\r\n\r\n"),
            "/healthz"
        );
        assert_eq!(
            request_path("GET /readyz HTTP/1.1\r\nHost: 127.0.0.1:8083\r\n\r\n"),
            "/readyz"
        );
        assert_eq!(request_path(""), "");
        assert_eq!(request_path("garbage"), "");
    }

    #[test]
    fn probe_responses_match_the_health_contract() {
        assert_eq!(liveness_response(), ("200 OK", "{\"status\":\"ok\"}"));
        assert_eq!(
            readiness_response(true),
            ("200 OK", "{\"status\":\"ready\"}")
        );
        assert_eq!(
            readiness_response(false),
            ("503 Service Unavailable", "{\"status\":\"unavailable\"}")
        );
        assert_eq!(not_found_response().0, "404 Not Found");
    }
}
