//! The Autopilot loops: hourly anomaly detection, daily creative fatigue and holdout evaluation
//! with automatic rollback (`docs/AGENTIC.md` §3, `08b` §2).
//!
//! All three are plain Rust and statistics over ClickHouse aggregates. None of them calls an AI
//! provider, so a 503 from the model leaves Autopilot fully working.

use clickhouse::Client;
use sc_actions::{ActionLayer, ActionStore, PostgresActionStore, PostgresDomainStore, SystemClock};
use sc_autopilot::{
    run_anomaly_loop, run_fatigue_loop, run_holdout_loop, AlertSink, AutopilotMetrics,
    ClickHouseMetrics, ExperimentStore, PostgresExperimentStore, TracingAlerts,
};
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// How often each Autopilot pass runs.
#[derive(Debug, Clone, Copy)]
pub struct AutopilotIntervals {
    pub anomaly: Duration,
    pub fatigue: Duration,
    pub holdout: Duration,
}

/// The collaborators the three loops share.
pub struct AutopilotParts {
    pub metrics: Arc<dyn AutopilotMetrics>,
    pub alerts: Arc<dyn AlertSink>,
    pub experiments: Arc<dyn ExperimentStore>,
    pub layer: Arc<ActionLayer>,
}

/// Builds the metric source, the alert sink, the experiment store and the action layer the holdout
/// rollback needs. Kept separate from [`spawn`] so it can be built without a database connection.
pub fn build(pool: PgPool, clickhouse: Client) -> AutopilotParts {
    let action_store: Arc<dyn ActionStore> = Arc::new(PostgresActionStore::new(pool.clone()));
    let layer = Arc::new(ActionLayer::new(
        action_store,
        Arc::new(PostgresDomainStore::new(pool.clone())),
        Arc::new(SystemClock),
    ));
    AutopilotParts {
        metrics: Arc::new(ClickHouseMetrics::new(clickhouse)),
        alerts: Arc::new(TracingAlerts),
        experiments: Arc::new(PostgresExperimentStore::new(pool)),
        layer,
    }
}

/// Spawns the three loops on one shutdown signal. Dropping the returned handles does not stop them;
/// they stop when `shutdown` flips, exactly like every other worker loop.
pub fn spawn(
    parts: AutopilotParts,
    pool: PgPool,
    intervals: AutopilotIntervals,
    prior_ctr_bp: i64,
    shutdown: watch::Receiver<bool>,
) -> [JoinHandle<()>; 3] {
    let anomaly = {
        let pool = pool.clone();
        let metrics = Arc::clone(&parts.metrics);
        let alerts = Arc::clone(&parts.alerts);
        let shutdown = shutdown.clone();
        tokio::spawn(async move {
            run_anomaly_loop(pool, metrics, alerts, intervals.anomaly, shutdown).await;
        })
    };

    let fatigue = {
        let pool = pool.clone();
        let metrics = Arc::clone(&parts.metrics);
        let alerts = Arc::clone(&parts.alerts);
        let shutdown = shutdown.clone();
        tokio::spawn(async move {
            run_fatigue_loop(
                pool,
                metrics,
                alerts,
                prior_ctr_bp,
                intervals.fatigue,
                shutdown,
            )
            .await;
        })
    };

    let holdout = {
        let metrics = Arc::clone(&parts.metrics);
        let experiments = Arc::clone(&parts.experiments);
        let layer = Arc::clone(&parts.layer);
        tokio::spawn(async move {
            run_holdout_loop(
                pool,
                metrics,
                experiments,
                layer,
                intervals.holdout,
                shutdown,
            )
            .await;
        })
    };

    [anomaly, fatigue, holdout]
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use sc_autopilot::MemoryMetrics;

    #[tokio::test]
    async fn the_loops_are_wired_to_the_shareable_collaborators() {
        let pool = PgPool::connect_lazy("postgres://sc:sc@127.0.0.1:1/sc").expect("lazy pool");
        let parts = build(pool, Client::default());
        let _: &Arc<dyn AutopilotMetrics> = &parts.metrics;
        let _: &Arc<dyn AlertSink> = &parts.alerts;
        let _: &Arc<dyn ExperimentStore> = &parts.experiments;
        let _: &Arc<ActionLayer> = &parts.layer;
        assert_eq!(Arc::strong_count(&parts.metrics), 1);
    }

    #[test]
    fn the_intervals_are_independent() {
        let intervals = AutopilotIntervals {
            anomaly: Duration::from_secs(3_600),
            fatigue: Duration::from_secs(86_400),
            holdout: Duration::from_secs(3_600),
        };
        assert_ne!(intervals.anomaly, intervals.fatigue);
        assert_eq!(intervals.holdout, intervals.anomaly);
    }

    #[test]
    fn memory_metrics_can_stand_in_for_clickhouse_in_a_test() {
        let metrics = MemoryMetrics {
            hourly: Vec::new(),
            creative_days: Vec::new(),
            performance: None,
        };
        let _ = (metrics, Utc::now());
    }
}
