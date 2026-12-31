//! Background workers service. Runs eleven loops against one shutdown signal: the transactional
//! outbox dispatcher (every second), the `publishes.v1.requested` consumer that compiles and pushes
//! setups, the 1-minute pacing loop, the hourly billing close, the attribution sweep over verified
//! orders, the staggered nightly catalog drift sweep, the synthetic slot-health sweep, the weekly
//! merchant summary, the three Autopilot loops (hourly anomaly detection, daily creative fatigue,
//! holdout evaluation with automatic rollback), and the two Layer-4 SIVT loops (a one-minute
//! streaming pass and the hourly nightly re-scoring that records `sivt_runs`).
//!
//! The `sc-workers` binary and `merchant serve --role workers` both run [`run`] (or, in combined
//! mode, [`prepare`] then [`WorkersService::run`]). `replay-ivt` is the one non-daemon command: a
//! strictly read-only re-evaluation of every SIVT rule over raw events.

use crate::autopilot::{self, AutopilotIntervals};
use crate::config::WorkerConfig;
use crate::publisher::{cdn_target_from_config, CdnTarget};
use crate::scheduled_reports;
use crate::sivt::{self, Command};
use crate::slot_health::{self, SlotHealthSnapshot};
use crate::weekly_report::{self, LocalDevMailer, Mailer, ResendMailer};
use crate::{attribution, billing, catalog_drift, outbox, pacing};
use anyhow::Context;
use async_nats::jetstream::stream::Stream;
use async_nats::jetstream::Context as JetStream;
use chrono::Utc;
use sqlx::PgPool;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::watch;
use tracing::Instrument;

pub struct WorkersService {
    inner: Inner,
}

enum Inner {
    Daemon(Box<DaemonParts>),
    ReplayIvt {
        pool: PgPool,
        config: Box<WorkerConfig>,
        days: i64,
    },
}

struct DaemonParts {
    config: WorkerConfig,
    pool: PgPool,
    cdn: Arc<dyn CdnTarget>,
    jetstream: JetStream,
    stream: Stream,
    publishers: Arc<catalog_drift::PlatformPublishers>,
    mailer: Arc<dyn Mailer>,
    scheduled_mailer: Arc<dyn Mailer>,
}

/// `sc-workers replay-ivt --days <N>` re-evaluates every Layer-4 SIVT rule over raw events and
/// prints the delta it *would* label. It writes nothing anywhere, so migrations are skipped too:
/// a read-only operator command must not alter a schema.
async fn run_replay_ivt(
    pool: &sqlx::PgPool,
    config: &WorkerConfig,
    days: i64,
) -> anyhow::Result<()> {
    let client = config.clickhouse.client();
    let rows = sivt::replay_ivt(pool, &client, days, Utc::now()).await?;
    print!("{}", sivt::render_replay_table(&rows));
    tracing::info!(days, shops = rows.len(), "replay-ivt complete (read-only)");
    Ok(())
}

pub async fn prepare(command: Command) -> anyhow::Result<WorkersService> {
    let config = WorkerConfig::from_env()?;

    // Eleven loops share this pool; `WORKER_DB_MAX_CONNECTIONS` sizes it (clamped 4..=100) so a
    // larger fleet cannot starve Postgres of connections.
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(config.db_max_connections)
        .acquire_timeout(std::time::Duration::from_secs(10))
        .connect(&config.database_url)
        .await
        .context("connect to Postgres")?;
    if let Command::ReplayIvt { days } = command {
        return Ok(WorkersService {
            inner: Inner::ReplayIvt {
                pool,
                config: Box::new(config),
                days,
            },
        });
    }
    // Migrations run as a separate deploy step via `merchant migrate pg` (or `sc-migrate-pg`) with
    // the owner role (MIGRATION_DATABASE_URL). The runtime role (sc_app, NOBYPASSRLS) must not own
    // or alter schema objects, so workers never migrate at startup (P0-01).

    let cdn: Arc<dyn CdnTarget> = cdn_target_from_config(&config)?;
    let jetstream = outbox::connect(&config.nats_url).await?;
    let stream = outbox::ensure_worker_stream(&jetstream, &config.events_stream).await?;

    let publishers = Arc::new(catalog_drift::PlatformPublishers::new(
        Path::new(&config.cdn_dir),
        pool.clone(),
    )?);
    tracing::info!(
        platforms = ?catalog_drift::ALL_PLATFORMS,
        "platform publishers registered"
    );

    let mailer = build_mailer(&config)?;
    let scheduled_mailer = build_mailer(&config)?;

    Ok(WorkersService {
        inner: Inner::Daemon(Box::new(DaemonParts {
            config,
            pool,
            cdn,
            jetstream,
            stream,
            publishers,
            mailer,
            scheduled_mailer,
        })),
    })
}

fn build_mailer(config: &WorkerConfig) -> anyhow::Result<Arc<dyn Mailer>> {
    let mailer: Arc<dyn Mailer> = match config.resend_api_key.as_deref() {
        Some(key) => Arc::new(ResendMailer::new(key, config.mail_from.clone())?),
        None => Arc::new(LocalDevMailer::new(config.mail_dev_outbox_dir.clone())),
    };
    Ok(mailer)
}

impl WorkersService {
    pub async fn run(self, shutdown: watch::Receiver<bool>) -> anyhow::Result<()> {
        match self.inner {
            Inner::ReplayIvt { pool, config, days } => run_replay_ivt(&pool, &config, days).await,
            Inner::Daemon(parts) => run_daemon(*parts, shutdown).await,
        }
    }

    fn is_daemon(&self) -> bool {
        matches!(self.inner, Inner::Daemon(_))
    }
}

pub async fn run(command: Command) -> anyhow::Result<()> {
    let service = prepare(command).await?;
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    if service.is_daemon() {
        tokio::spawn(async move {
            wait_for_os_shutdown_signal().await;
            let _ = shutdown_tx.send(true);
        });
    }
    service.run(shutdown_rx).await
}

async fn run_daemon(parts: DaemonParts, shutdown: watch::Receiver<bool>) -> anyhow::Result<()> {
    let DaemonParts {
        config,
        pool,
        cdn,
        jetstream,
        stream,
        publishers,
        mailer,
        scheduled_mailer,
    } = parts;

    tracing::info!(
        cdn_dir = %config.cdn_dir,
        cdn_target = if config.r2.is_some() { "r2" } else { "local_disk" },
        stream = %config.events_stream,
        pacing_interval_secs = config.pacing_interval.as_secs(),
        outbox_interval_secs = config.outbox_interval.as_secs(),
        catalog_drift_interval_secs = config.catalog_drift_interval.as_secs(),
        autopilot_anomaly_interval_secs = config.autopilot_anomaly_interval.as_secs(),
        autopilot_fatigue_interval_secs = config.autopilot_fatigue_interval.as_secs(),
        autopilot_holdout_interval_secs = config.autopilot_holdout_interval.as_secs(),
        slot_health_interval_secs = config.slot_health_interval.as_secs(),
        weekly_report_interval_secs = config.weekly_report_interval.as_secs(),
        sivt_stream_interval_secs = config.sivt_stream_interval.as_secs(),
        sivt_nightly_interval_secs = config.sivt_nightly_interval.as_secs(),
        sivt_nightly_delay_secs = config.sivt_nightly_delay.as_secs(),
        db_max_connections = config.db_max_connections,
        mailer = if config.resend_api_key.is_some() { "resend" } else { "local_dev" },
        "sc-workers running"
    );

    let outbox_pool = pool.clone();
    let outbox_js = jetstream.clone();
    let outbox_interval = config.outbox_interval;
    let outbox_shutdown = shutdown.clone();
    let outbox_task = tokio::spawn(
        async move {
            outbox::run_outbox_loop(outbox_pool, outbox_js, outbox_interval, outbox_shutdown).await;
        }
        .in_current_span(),
    );

    let publish_pool = pool.clone();
    let publish_cdn = Arc::clone(&cdn);
    let publish_publishers = Arc::clone(&publishers);
    let publish_shutdown = shutdown.clone();
    let publish_task = tokio::spawn(
        async move {
            outbox::run_publish_consumer(
                publish_pool,
                stream,
                publish_cdn,
                Some(publish_publishers),
                publish_shutdown,
            )
            .await;
        }
        .in_current_span(),
    );

    let pacing_pool = pool.clone();
    let pacing_client = config.clickhouse.client();
    let pacing_interval = config.pacing_interval;
    let pacing_shutdown = shutdown.clone();
    let pacing_task = tokio::spawn(
        async move {
            pacing::run_pacing_loop(pacing_pool, pacing_client, pacing_interval, pacing_shutdown)
                .await;
        }
        .in_current_span(),
    );

    let billing_pool = pool.clone();
    let billing_client = config.clickhouse.client();
    let billing_interval = config.billing_interval;
    let billing_shutdown = shutdown.clone();
    let billing_task = tokio::spawn(
        async move {
            billing::run_billing_loop(
                billing_pool,
                billing_client,
                billing_interval,
                billing_shutdown,
            )
            .await;
        }
        .in_current_span(),
    );

    let attribution_pool = pool.clone();
    let attribution_client = config.clickhouse.client();
    let attribution_interval = config.attribution_interval;
    let attribution_shutdown = shutdown.clone();
    let attribution_task = tokio::spawn(
        async move {
            attribution::run_attribution_loop(
                attribution_pool,
                attribution_client,
                attribution_interval,
                attribution_shutdown,
            )
            .await;
        }
        .in_current_span(),
    );

    let drift_pool = pool.clone();
    let drift_interval = config.catalog_drift_interval;
    let drift_shutdown = shutdown.clone();
    let drift_task = tokio::spawn(
        async move {
            catalog_drift::run_catalog_drift_loop(drift_pool, drift_interval, drift_shutdown).await;
        }
        .in_current_span(),
    );

    let slot_snapshot = Arc::new(tokio::sync::RwLock::new(SlotHealthSnapshot::default()));
    let health_pool = pool.clone();
    let health_client = config.clickhouse.client();
    let health_interval = config.slot_health_interval;
    let health_shutdown = shutdown.clone();
    let health_snapshot = Arc::clone(&slot_snapshot);
    let health_task = tokio::spawn(
        async move {
            slot_health::run_slot_health_loop(
                health_pool,
                health_client,
                health_snapshot,
                health_interval,
                health_shutdown,
            )
            .await;
        }
        .in_current_span(),
    );

    let weekly_pool = pool.clone();
    let weekly_client = config.clickhouse.client();
    let weekly_interval = config.weekly_report_interval;
    let weekly_shutdown = shutdown.clone();
    let weekly_snapshot = Arc::clone(&slot_snapshot);
    let weekly_task = tokio::spawn(
        async move {
            weekly_report::run_weekly_report_loop(
                weekly_pool,
                weekly_client,
                mailer,
                weekly_snapshot,
                weekly_interval,
                weekly_shutdown,
            )
            .await;
        }
        .in_current_span(),
    );

    let scheduled_pool = pool.clone();
    let scheduled_client = config.clickhouse.client();
    let scheduled_interval = config.scheduled_report_interval;
    let scheduled_shutdown = shutdown.clone();
    let scheduled_export_dir = std::path::PathBuf::from(&config.export_dir);
    let scheduled_task = tokio::spawn(
        async move {
            scheduled_reports::run_scheduled_report_loop(
                scheduled_pool,
                scheduled_client,
                scheduled_mailer,
                scheduled_export_dir,
                scheduled_interval,
                scheduled_shutdown,
            )
            .await;
        }
        .in_current_span(),
    );

    let sivt_stream_pool = pool.clone();
    let sivt_stream_client = config.clickhouse.client();
    let sivt_stream_interval = config.sivt_stream_interval;
    let sivt_stream_shutdown = shutdown.clone();
    let sivt_stream_task = tokio::spawn(
        async move {
            sivt::run_streaming_loop(
                sivt_stream_pool,
                sivt_stream_client,
                sivt_stream_interval,
                sivt_stream_shutdown,
            )
            .await;
        }
        .in_current_span(),
    );

    let sivt_nightly_pool = pool.clone();
    let sivt_nightly_client = config.clickhouse.client();
    let sivt_nightly_interval = config.sivt_nightly_interval;
    let sivt_nightly_delay = config.sivt_nightly_delay;
    let sivt_nightly_shutdown = shutdown.clone();
    let sivt_nightly_task = tokio::spawn(
        async move {
            sivt::run_nightly_loop(
                sivt_nightly_pool,
                sivt_nightly_client,
                sivt_nightly_interval,
                sivt_nightly_delay,
                sivt_nightly_shutdown,
            )
            .await;
        }
        .in_current_span(),
    );

    let autopilot_parts = autopilot::build(pool.clone(), config.clickhouse.client());
    let autopilot_tasks = autopilot::spawn(
        autopilot_parts,
        pool.clone(),
        AutopilotIntervals {
            anomaly: config.autopilot_anomaly_interval,
            fatigue: config.autopilot_fatigue_interval,
            holdout: config.autopilot_holdout_interval,
        },
        config.autopilot_prior_ctr_bp,
        shutdown.clone(),
    );

    wait_for_shutdown(shutdown).await;
    tracing::info!("shutdown signal received");

    for task in [
        outbox_task,
        publish_task,
        pacing_task,
        billing_task,
        attribution_task,
        drift_task,
        health_task,
        weekly_task,
        scheduled_task,
        sivt_stream_task,
        sivt_nightly_task,
    ] {
        let _ = task.await;
    }
    for task in autopilot_tasks {
        let _ = task.await;
    }
    tracing::info!("sc-workers stopped");
    Ok(())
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
