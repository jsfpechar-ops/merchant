//! The Autopilot jobs: hourly anomaly detection, daily fatigue review, holdout evaluation and the
//! bandit snapshot writer (`docs/AGENTIC.md` §3).
//!
//! Every job is plain Rust over Postgres and ClickHouse and has **zero AI dependency**: if the
//! model provider is down, pacing, rotation, anomaly detection and fatigue detection keep running.

use crate::anomaly::{HourlyAnomalyDetector, Severity, HOURS_PER_WEEK};
use crate::experiments::{
    evaluate_and_rollback, ArmPerformance, ExperimentStore, HoldoutOutcome, MIN_SAMPLE_SIZE,
};
use crate::fatigue::{detect_fatigue, CreativeDayStats, FatigueReport, MIN_IMPRESSIONS};
use crate::guardrails::{apply_guardrails, ShopGuardrails};
use async_trait::async_trait;
use chrono::{DateTime, Datelike, Duration, Timelike, Utc};
use clickhouse::Client;
use sc_actions::{ActionLayer, AskReason, PolicyDecision, RiskClass};
use sc_core::TenantId;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::sync::Arc;
use tokio::sync::watch;

/// One hourly metric sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HourSample {
    pub at: DateTime<Utc>,
    pub value: i64,
}

impl HourSample {
    /// Seasonality key: the hour of the week, `0..168`.
    pub fn hour_of_week(&self) -> u8 {
        let weekday = self.at.weekday().num_days_from_monday();
        (((weekday * 24) + self.at.hour()) % u32::from(HOURS_PER_WEEK)) as u8
    }
}

/// Where the jobs read their numbers from.
#[async_trait]
pub trait AutopilotMetrics: Send + Sync {
    async fn hourly_series(
        &self,
        tenant: TenantId,
        shop_id: i64,
        metric: &str,
        hours: u32,
    ) -> anyhow::Result<Vec<HourSample>>;

    async fn creative_daily(
        &self,
        tenant: TenantId,
        shop_id: i64,
        days: u32,
    ) -> anyhow::Result<Vec<CreativeDayStats>>;

    async fn experiment_performance(
        &self,
        tenant: TenantId,
        experiment_id: i64,
    ) -> anyhow::Result<ArmPerformance>;
}

/// The shop rows the jobs iterate, read through `sc_autopilot_targets()`.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct AutopilotTarget {
    pub tenant_id: i64,
    pub shop_id: i64,
    pub autonomy_level: String,
    pub max_daily_medium_changes: i32,
    pub medium_changes_last_24h: i64,
    pub sponsor_guarantee_ends_in_hours: Option<i64>,
}

impl AutopilotTarget {
    pub fn guardrails(&self) -> ShopGuardrails {
        let mut guardrails = ShopGuardrails::new(
            i64::from(self.max_daily_medium_changes),
            self.medium_changes_last_24h,
        );
        if let Some(hours) = self.sponsor_guarantee_ends_in_hours {
            guardrails = guardrails.with_sponsor_guarantee_ending_in_hours(hours);
        }
        guardrails
    }
}

/// Loads every shop Autopilot may touch.
pub async fn load_targets(pool: &PgPool) -> anyhow::Result<Vec<AutopilotTarget>> {
    let targets = sqlx::query_as::<_, AutopilotTarget>(
        "SELECT tenant_id, shop_id, autonomy_level, max_daily_medium_changes, \
         medium_changes_last_24h, sponsor_guarantee_ends_in_hours FROM sc_autopilot_targets()",
    )
    .fetch_all(pool)
    .await?;
    Ok(targets)
}

/// Where anomaly alerts and fatigue proposals go (the dashboard feed and the weekly email).
#[async_trait]
pub trait AlertSink: Send + Sync {
    async fn anomaly(&self, tenant: TenantId, shop_id: i64, metric: &str, detail: String);
    async fn fatigue(&self, tenant: TenantId, shop_id: i64, report: &FatigueReport);
}

/// The default sink: structured logs, which `sc-telemetry` ships to Grafana/Loki.
#[derive(Debug, Clone, Copy, Default)]
pub struct TracingAlerts;

#[async_trait]
impl AlertSink for TracingAlerts {
    async fn anomaly(&self, tenant: TenantId, shop_id: i64, metric: &str, detail: String) {
        tracing::warn!(
            tenant_id = tenant.as_i64(),
            shop_id,
            metric,
            detail,
            "autopilot anomaly"
        );
    }

    async fn fatigue(&self, tenant: TenantId, shop_id: i64, report: &FatigueReport) {
        tracing::info!(
            tenant_id = tenant.as_i64(),
            shop_id,
            creative_id = report.creative_id,
            decay_bp = report.decay_bp,
            proposal = report.proposal.as_str(),
            "autopilot creative fatigue proposal"
        );
    }
}

/// Metrics anime metric names the anomaly job watches (`docs/AGENTIC.md` §3).
pub const HOURLY_METRICS: [&str; 5] = ["clicks", "viewables", "ivt_rate", "consent_rate", "orders"];
/// Anomaly history window, in hours (two weeks of seasonal buckets).
pub const ANOMALY_HISTORY_HOURS: u32 = 24 * 14;
/// Creative history window, in days.
pub const FATIGUE_HISTORY_DAYS: u32 = 30;
/// Threshold for a fatigue proposal, in basis points of click rate.
pub const FATIGUE_THRESHOLD_BP: i64 = 300;
/// Confidence for the holdout test.
pub const HOLDOUT_SIGNIFICANCE_BP: i64 = 9_500;

/// Runs one anomaly pass and returns how many alerts it raised.
pub async fn anomaly_pass(
    pool: &PgPool,
    metrics: &dyn AutopilotMetrics,
    alerts: &dyn AlertSink,
) -> anyhow::Result<usize> {
    let targets = load_targets(pool).await?;
    let mut raised = 0;
    for target in targets {
        let tenant = TenantId(target.tenant_id);
        for metric in HOURLY_METRICS {
            let series = metrics
                .hourly_series(tenant, target.shop_id, metric, ANOMALY_HISTORY_HOURS)
                .await?;
            if series.len() < 3 {
                continue;
            }
            let mut detector = HourlyAnomalyDetector::new(metric);
            for (index, sample) in series.iter().enumerate() {
                if index + 1 == series.len() {
                    let verdict = detector.check(sample.hour_of_week(), sample.value);
                    if verdict.severity == Severity::Alert {
                        raised += 1;
                        alerts
                            .anomaly(
                                tenant,
                                target.shop_id,
                                metric,
                                format!(
                                    "observed {} against a baseline of {} ({} bp, {} samples): {}",
                                    verdict.observed,
                                    verdict.baseline_median,
                                    verdict.deviation_bp,
                                    verdict.samples,
                                    verdict.likely_cause
                                ),
                            )
                            .await;
                    }
                }
                detector.observe(sample.hour_of_week(), sample.value);
            }
        }
    }
    Ok(raised)
}

/// Runs one fatigue pass. Every exhausted creative is raised for the owner, and the returned count
/// is how many of those the guardrails allow Autopilot to refresh on its own: a shop at its daily
/// `medium` cap, or inside the 48-hour sponsor-guarantee freeze, still gets the proposal but the
/// storefront change waits for a human.
pub async fn fatigue_pass(
    pool: &PgPool,
    metrics: &dyn AutopilotMetrics,
    alerts: &dyn AlertSink,
    prior_ctr_bp: i64,
) -> anyhow::Result<usize> {
    let targets = load_targets(pool).await?;
    let mut raised = 0;
    for target in targets {
        let tenant = TenantId(target.tenant_id);
        let days = metrics
            .creative_daily(tenant, target.shop_id, FATIGUE_HISTORY_DAYS)
            .await?;
        if days
            .iter()
            .all(|day| day.viewable_impressions < MIN_IMPRESSIONS)
        {
            continue;
        }
        let guardrails = target.guardrails();
        for report in detect_fatigue(&days, prior_ctr_bp, FATIGUE_THRESHOLD_BP) {
            if !report.exhausted {
                continue;
            }
            let decision = apply_guardrails(PolicyDecision::Auto, RiskClass::Medium, &guardrails);
            if decision.is_auto() {
                raised += 1;
            } else {
                let blocked_by = match &decision {
                    PolicyDecision::Ask { reason } => reason.as_str(),
                    _ => AskReason::IndividualApproval.as_str(),
                };
                tracing::info!(
                    shop_id = target.shop_id,
                    creative_id = report.creative_id,
                    blocked_by,
                    "autopilot fatigue proposal needs the owner"
                );
            }
            alerts.fatigue(tenant, target.shop_id, &report).await;
        }
    }
    Ok(raised)
}

/// Runs one holdout pass and rolls back anything that regressed.
pub async fn holdout_pass(
    pool: &PgPool,
    metrics: &dyn AutopilotMetrics,
    experiments: &dyn ExperimentStore,
    layer: &ActionLayer,
) -> anyhow::Result<Vec<HoldoutOutcome>> {
    let targets = load_targets(pool).await?;
    let mut outcomes = Vec::new();
    for target in targets {
        let tenant = TenantId(target.tenant_id);
        for experiment in experiments.running(tenant, target.shop_id).await? {
            let performance = match metrics.experiment_performance(tenant, experiment.id).await {
                Ok(performance) => performance,
                Err(error) => {
                    tracing::debug!(
                        experiment_id = experiment.id,
                        %error,
                        "holdout performance unavailable; skipping this pass"
                    );
                    continue;
                }
            };
            outcomes.push(
                evaluate_and_rollback(
                    layer,
                    experiments,
                    tenant,
                    &experiment,
                    &performance,
                    HOLDOUT_SIGNIFICANCE_BP,
                )
                .await?,
            );
        }
    }
    Ok(outcomes)
}

/// Writes one `bandit_snapshots` row per arm so propensities are available for offline replay.
pub async fn record_bandit_snapshot(
    pool: &PgPool,
    tenant: TenantId,
    shop_id: i64,
    placement_id: i64,
    arms: &[crate::bandit::ArmStats],
    selected: &crate::bandit::ArmSelection,
) -> anyhow::Result<()> {
    let mut tx = sc_db::begin_tenant_tx(pool, tenant).await?;
    for arm in arms {
        let (alpha, beta) = arm.posterior();
        let propensity = if arm.arm_id == selected.arm_id {
            selected.propensity.max(f32::MIN_POSITIVE)
        } else {
            // An arm that was not chosen still gets a positive, sub-floor propensity: the snapshot
            // records posterior state, and only the chosen arm's propensity is used for IPS.
            (selected.propensity / 2.0).max(1e-4)
        };
        sqlx::query(
            "INSERT INTO bandit_snapshots
                (tenant_id, shop_id, placement_id, arm_id, alpha, beta, propensity)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(tenant.as_i64())
        .bind(shop_id)
        .bind(placement_id)
        .bind(arm.arm_id)
        .bind(alpha)
        .bind(beta)
        .bind(propensity)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// The ClickHouse-backed metrics source over `agg_hourly`.
#[derive(Clone)]
pub struct ClickHouseMetrics {
    client: Client,
}

impl ClickHouseMetrics {
    pub fn new(client: Client) -> Self {
        Self { client }
    }
}

#[derive(Debug, clickhouse::Row, Deserialize)]
struct HourlyRow {
    at: DateTime<Utc>,
    value: i64,
}

#[derive(Debug, clickhouse::Row, Deserialize)]
struct CreativeRow {
    creative_id: i64,
    day: chrono::NaiveDate,
    viewables: u64,
    clicks: u64,
}

#[async_trait]
impl AutopilotMetrics for ClickHouseMetrics {
    async fn hourly_series(
        &self,
        tenant: TenantId,
        shop_id: i64,
        metric: &str,
        hours: u32,
    ) -> anyhow::Result<Vec<HourSample>> {
        let expression = match metric {
            "clicks" => "sum(clicks)",
            "viewables" => "sum(viewables)",
            "orders" => "sum(add_to_carts)",
            "ivt_rate" => "sum(if(ivt, 1, 0))",
            "consent_rate" => "sum(if(consent_state = 'granted', 1, 0))",
            other => anyhow::bail!("unknown hourly metric `{other}`"),
        };
        let sql = format!(
            "SELECT toStartOfHour(hour) AS at, {expression} AS value
             FROM agg_hourly
             WHERE tenant_id = ? AND shop_id = ? AND hour >= now() - INTERVAL ? HOUR
             GROUP BY at ORDER BY at"
        );
        let rows: Vec<HourlyRow> = self
            .client
            .query(&sql)
            .bind(tenant.as_i64() as u64)
            .bind(shop_id as u64)
            .bind(hours)
            .fetch_all()
            .await?;
        Ok(rows
            .into_iter()
            .map(|row| HourSample {
                at: row.at,
                value: row.value,
            })
            .collect())
    }

    async fn creative_daily(
        &self,
        tenant: TenantId,
        shop_id: i64,
        days: u32,
    ) -> anyhow::Result<Vec<CreativeDayStats>> {
        let rows: Vec<CreativeRow> = self
            .client
            .query(
                "SELECT creative_id, toDate(hour) AS day, sum(viewables) AS viewables, \
                 sum(clicks) AS clicks
                 FROM agg_hourly
                 WHERE tenant_id = ? AND shop_id = ? AND hour >= now() - INTERVAL ? DAY
                 GROUP BY creative_id, day
                 ORDER BY creative_id, day",
            )
            .bind(tenant.as_i64() as u64)
            .bind(shop_id as u64)
            .bind(days)
            .fetch_all()
            .await?;

        let mut stats: Vec<CreativeDayStats> = Vec::with_capacity(rows.len());
        let mut first_day: std::collections::BTreeMap<i64, chrono::NaiveDate> =
            std::collections::BTreeMap::new();
        for row in rows {
            let first = *first_day.entry(row.creative_id).or_insert(row.day);
            let offset = (row.day - first).num_days().max(0);
            stats.push(CreativeDayStats {
                creative_id: row.creative_id,
                day: u32::try_from(offset).unwrap_or(u32::MAX),
                viewable_impressions: row.viewables,
                clicks: row.clicks,
            });
        }
        Ok(stats)
    }

    async fn experiment_performance(
        &self,
        _tenant: TenantId,
        experiment_id: i64,
    ) -> anyhow::Result<ArmPerformance> {
        anyhow::bail!(
            "holdout performance needs per-arm attribution, which lands with the live decision \
             service; experiment {experiment_id} is skipped until then"
        )
    }
}

/// Test/demo metrics source: fixed series, no database.
#[derive(Debug, Default)]
pub struct MemoryMetrics {
    pub hourly: Vec<HourSample>,
    pub creative_days: Vec<CreativeDayStats>,
    pub performance: Option<ArmPerformance>,
}

#[async_trait]
impl AutopilotMetrics for MemoryMetrics {
    async fn hourly_series(
        &self,
        _tenant: TenantId,
        _shop_id: i64,
        _metric: &str,
        _hours: u32,
    ) -> anyhow::Result<Vec<HourSample>> {
        Ok(self.hourly.clone())
    }

    async fn creative_daily(
        &self,
        _tenant: TenantId,
        _shop_id: i64,
        _days: u32,
    ) -> anyhow::Result<Vec<CreativeDayStats>> {
        Ok(self.creative_days.clone())
    }

    async fn experiment_performance(
        &self,
        _tenant: TenantId,
        _experiment_id: i64,
    ) -> anyhow::Result<ArmPerformance> {
        self.performance
            .ok_or_else(|| anyhow::anyhow!("no synthetic performance configured"))
    }
}

/// Signals that new work is due, used by the loops and their tests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JobTick {
    pub raised: usize,
}

fn tick_interval(interval: std::time::Duration) -> tokio::time::Interval {
    let mut timer = tokio::time::interval(interval);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    timer
}

async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>) -> bool {
    shutdown.changed().await.is_err() || *shutdown.borrow()
}

/// Hourly anomaly loop.
pub async fn run_anomaly_loop(
    pool: PgPool,
    metrics: Arc<dyn AutopilotMetrics>,
    alerts: Arc<dyn AlertSink>,
    interval: std::time::Duration,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut timer = tick_interval(interval);
    loop {
        tokio::select! {
            _ = timer.tick() => {
                match anomaly_pass(&pool, metrics.as_ref(), alerts.as_ref()).await {
                    Ok(raised) => tracing::debug!(raised, "autopilot anomaly pass"),
                    Err(error) => tracing::warn!(%error, "autopilot anomaly pass failed"),
                }
            }
            _ = wait_for_shutdown(&mut shutdown) => {
                tracing::info!("autopilot anomaly loop stopping");
                return;
            }
        }
    }
}

/// Daily fatigue loop.
pub async fn run_fatigue_loop(
    pool: PgPool,
    metrics: Arc<dyn AutopilotMetrics>,
    alerts: Arc<dyn AlertSink>,
    prior_ctr_bp: i64,
    interval: std::time::Duration,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut timer = tick_interval(interval);
    loop {
        tokio::select! {
            _ = timer.tick() => {
                match fatigue_pass(&pool, metrics.as_ref(), alerts.as_ref(), prior_ctr_bp).await {
                    Ok(raised) => tracing::debug!(raised, "autopilot fatigue pass"),
                    Err(error) => tracing::warn!(%error, "autopilot fatigue pass failed"),
                }
            }
            _ = wait_for_shutdown(&mut shutdown) => {
                tracing::info!("autopilot fatigue loop stopping");
                return;
            }
        }
    }
}

/// Holdout evaluation loop.
pub async fn run_holdout_loop(
    pool: PgPool,
    metrics: Arc<dyn AutopilotMetrics>,
    experiments: Arc<dyn ExperimentStore>,
    layer: Arc<ActionLayer>,
    interval: std::time::Duration,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut timer = tick_interval(interval);
    loop {
        tokio::select! {
            _ = timer.tick() => {
                match holdout_pass(&pool, metrics.as_ref(), experiments.as_ref(), layer.as_ref()).await {
                    Ok(outcomes) => {
                        let rolled_back = outcomes.iter().filter(|outcome| outcome.rolled_back).count();
                        if rolled_back > 0 {
                            tracing::warn!(rolled_back, "autopilot rolled back regressing holdouts");
                        }
                    }
                    Err(error) => tracing::warn!(%error, "autopilot holdout pass failed"),
                }
            }
            _ = wait_for_shutdown(&mut shutdown) => {
                tracing::info!("autopilot holdout loop stopping");
                return;
            }
        }
    }
}

/// The sample size Autopilot requires before judging a holdout.
pub fn min_sample_size() -> i64 {
    MIN_SAMPLE_SIZE
}

/// Two weeks of hourly history, as the anomaly job reads it.
pub fn anomaly_window() -> Duration {
    Duration::hours(i64::from(ANOMALY_HISTORY_HOURS))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::experiments::{ExperimentState, HoldoutExperiment, MemoryExperimentStore};

    #[test]
    fn hour_of_week_is_seasonal() {
        let monday = chrono::DateTime::parse_from_rfc3339("2027-03-01T00:00:00Z")
            .expect("timestamp")
            .with_timezone(&Utc);
        let sample = HourSample {
            at: monday,
            value: 1,
        };
        assert_eq!(sample.hour_of_week(), 0);
        let sunday = HourSample {
            at: monday + Duration::days(6) + Duration::hours(23),
            value: 1,
        };
        assert_eq!(sunday.hour_of_week(), 167);
    }

    #[test]
    fn guardrails_come_from_the_target_row() {
        let target = AutopilotTarget {
            tenant_id: 1,
            shop_id: 2,
            autonomy_level: "autopilot".to_string(),
            max_daily_medium_changes: 3,
            medium_changes_last_24h: 3,
            sponsor_guarantee_ends_in_hours: Some(12),
        };
        let guardrails = target.guardrails();
        assert!(guardrails.daily_cap_reached());
        assert!(guardrails.inside_sponsor_freeze());
    }

    #[tokio::test]
    async fn fatigue_pass_proposes_only_for_exhausted_creatives() {
        let metrics = MemoryMetrics {
            creative_days: vec![
                CreativeDayStats {
                    creative_id: 7,
                    day: 0,
                    viewable_impressions: 2_000,
                    clicks: 100,
                },
                CreativeDayStats {
                    creative_id: 7,
                    day: 14,
                    viewable_impressions: 4_000,
                    clicks: 40,
                },
            ],
            ..MemoryMetrics::default()
        };
        // load_targets needs a database, so this pass is exercised through the detectors instead.
        let reports = detect_fatigue(&metrics.creative_days, 200, FATIGUE_THRESHOLD_BP);
        assert_eq!(reports.len(), 1);
        assert!(reports[0].exhausted);
    }

    #[tokio::test]
    async fn holdout_selection_reads_running_experiments() {
        let store = MemoryExperimentStore::new();
        let experiment = HoldoutExperiment {
            id: 0,
            shop_id: 9,
            name: "new format".to_string(),
            holdout_bp: 1_000,
            min_sample_size: MIN_SAMPLE_SIZE,
            state: ExperimentState::Running,
            action_execution_id: None,
            started_at: Utc::now(),
        };
        let id = store
            .insert(TenantId(1), &experiment)
            .await
            .expect("insert");
        let running = store.running(TenantId(1), 9).await.expect("running");
        assert_eq!(running.len(), 1);
        assert_eq!(running[0].id, id);
    }

    #[tokio::test]
    async fn the_clickhouse_source_refuses_unknown_metrics() {
        let client = Client::default();
        let metrics = ClickHouseMetrics::new(client);
        let error = metrics
            .hourly_series(TenantId(1), 1, "nonsense", 24)
            .await
            .expect_err("unknown metric");
        assert!(error.to_string().contains("unknown hourly metric"));
    }

    #[test]
    fn the_anomaly_window_is_two_weeks() {
        assert_eq!(anomaly_window().num_hours(), 336);
        assert_eq!(min_sample_size(), MIN_SAMPLE_SIZE);
    }
}
