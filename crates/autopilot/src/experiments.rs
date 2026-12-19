//! Holdout experiments and automatic rollback (`docs/AGENTIC.md` §3 "Experiments").
//!
//! A bigger change runs against a holdout. When the minimum sample size is reached and the
//! treatment underperforms control beyond the significance threshold, Autopilot transitions the
//! action `Verifying → RolledBack`, executes the action's `undo()` and marks the experiment
//! `rolled_back`. Everything goes through `sc_actions::ActionLayer`, so the rollback is logged and
//! reversible like any other change.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sc_actions::{ActionLayer, ActionOutcome, Actor};
use sc_core::state_machines::{AutopilotActionEvent, AutopilotActionState};
use sc_core::TenantId;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::sync::Mutex;

/// Holdout share in basis points, clamped to the migration's `CHECK` range.
pub const MIN_HOLDOUT_BP: i32 = 100;
pub const MAX_HOLDOUT_BP: i32 = 5_000;
/// Minimum sample size allowed by the migration.
pub const MIN_SAMPLE_SIZE: i64 = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExperimentState {
    Running,
    Kept,
    RolledBack,
    Stopped,
}

impl ExperimentState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Kept => "kept",
            Self::RolledBack => "rolled_back",
            Self::Stopped => "stopped",
        }
    }

    pub fn from_db(raw: &str) -> Option<Self> {
        match raw {
            "running" => Some(Self::Running),
            "kept" => Some(Self::Kept),
            "rolled_back" => Some(Self::RolledBack),
            "stopped" => Some(Self::Stopped),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldoutExperiment {
    pub id: i64,
    pub shop_id: i64,
    pub name: String,
    pub holdout_bp: i32,
    pub min_sample_size: i64,
    pub state: ExperimentState,
    pub action_execution_id: Option<i64>,
    pub started_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArmPerformance {
    pub control_impressions: i64,
    pub control_clicks: i64,
    pub treatment_impressions: i64,
    pub treatment_clicks: i64,
}

impl ArmPerformance {
    pub fn total_impressions(&self) -> i64 {
        self.control_impressions.max(0) + self.treatment_impressions.max(0)
    }

    fn control_ctr(&self) -> f64 {
        if self.control_impressions <= 0 {
            0.0
        } else {
            self.control_clicks as f64 / self.control_impressions as f64
        }
    }

    fn treatment_ctr(&self) -> f64 {
        if self.treatment_impressions <= 0 {
            0.0
        } else {
            self.treatment_clicks as f64 / self.treatment_impressions as f64
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "verdict")]
pub enum HoldoutVerdict {
    /// Not enough data yet.
    Running { impressions: i64, required: i64 },
    /// The treatment is at least as good as the control: keep it.
    Keep { z_bp: i64 },
    /// The treatment is significantly worse: roll it back.
    RollBack { z_bp: i64 },
}

impl HoldoutVerdict {
    pub fn should_roll_back(&self) -> bool {
        matches!(self, Self::RollBack { .. })
    }
}

/// Two-sided z threshold for a confidence level given in basis points.
fn z_threshold(significance_bp: i64) -> f64 {
    match significance_bp {
        value if value >= 9_900 => 2.576,
        value if value >= 9_500 => 1.96,
        value if value >= 9_000 => 1.645,
        _ => 1.96,
    }
}

/// Evaluates one holdout. `significance_bp` is the confidence level, e.g. `9500` for 95 %.
pub fn evaluate_holdout(
    experiment: &HoldoutExperiment,
    performance: &ArmPerformance,
    significance_bp: i64,
) -> HoldoutVerdict {
    if experiment.state != ExperimentState::Running {
        return HoldoutVerdict::Keep { z_bp: 0 };
    }
    let impressions = performance.total_impressions();
    if impressions < experiment.min_sample_size
        || performance.control_impressions <= 0
        || performance.treatment_impressions <= 0
    {
        return HoldoutVerdict::Running {
            impressions,
            required: experiment.min_sample_size,
        };
    }

    let control = performance.control_ctr();
    let treatment = performance.treatment_ctr();
    let pooled = (performance.control_clicks.max(0) + performance.treatment_clicks.max(0)) as f64
        / impressions as f64;
    let variance = pooled
        * (1.0 - pooled)
        * (1.0 / performance.control_impressions as f64
            + 1.0 / performance.treatment_impressions as f64);
    if variance <= 0.0 {
        return HoldoutVerdict::Keep { z_bp: 0 };
    }
    let z = (treatment - control) / variance.sqrt();
    let z_bp = (z * 10_000.0).round() as i64;
    if z <= -z_threshold(significance_bp) {
        HoldoutVerdict::RollBack { z_bp }
    } else {
        HoldoutVerdict::Keep { z_bp }
    }
}

/// What happened to one experiment during an evaluation pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldoutOutcome {
    pub experiment_id: i64,
    pub verdict: HoldoutVerdict,
    /// `true` when the action was undone and the experiment marked `rolled_back`.
    pub rolled_back: bool,
    pub undone_execution_id: Option<i64>,
}

/// Persistence for `experiments`. Every method takes `TenantId` explicitly: RLS is the second line
/// of defence, never the only one.
#[async_trait]
pub trait ExperimentStore: Send + Sync {
    async fn insert(&self, tenant: TenantId, experiment: &HoldoutExperiment)
        -> anyhow::Result<i64>;
    async fn mark_state(
        &self,
        tenant: TenantId,
        experiment_id: i64,
        state: ExperimentState,
    ) -> anyhow::Result<()>;
    async fn running(
        &self,
        tenant: TenantId,
        shop_id: i64,
    ) -> anyhow::Result<Vec<HoldoutExperiment>>;
    async fn get(
        &self,
        tenant: TenantId,
        experiment_id: i64,
    ) -> anyhow::Result<Option<HoldoutExperiment>>;
}

/// Production store over the `0016_` tables, using runtime `sqlx` queries only.
#[derive(Debug, Clone)]
pub struct PostgresExperimentStore {
    pool: PgPool,
}

impl PostgresExperimentStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[derive(Debug, sqlx::FromRow)]
struct ExperimentRow {
    id: i64,
    shop_id: i64,
    name: String,
    holdout_bp: i32,
    min_sample_size: i64,
    state: String,
    action_execution_id: Option<i64>,
    started_at: DateTime<Utc>,
}

impl TryFrom<ExperimentRow> for HoldoutExperiment {
    type Error = anyhow::Error;

    fn try_from(row: ExperimentRow) -> Result<Self, Self::Error> {
        let state = ExperimentState::from_db(&row.state)
            .ok_or_else(|| anyhow::anyhow!("unknown experiment state `{}`", row.state))?;
        Ok(Self {
            id: row.id,
            shop_id: row.shop_id,
            name: row.name,
            holdout_bp: row.holdout_bp,
            min_sample_size: row.min_sample_size,
            state,
            action_execution_id: row.action_execution_id,
            started_at: row.started_at,
        })
    }
}

#[async_trait]
impl ExperimentStore for PostgresExperimentStore {
    async fn insert(
        &self,
        tenant: TenantId,
        experiment: &HoldoutExperiment,
    ) -> anyhow::Result<i64> {
        let mut tx = sc_db_begin(&self.pool, tenant).await?;
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO experiments
                (tenant_id, shop_id, name, holdout_bp, min_sample_size, state, action_execution_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING id",
        )
        .bind(tenant.as_i64())
        .bind(experiment.shop_id)
        .bind(&experiment.name)
        .bind(experiment.holdout_bp.clamp(MIN_HOLDOUT_BP, MAX_HOLDOUT_BP))
        .bind(experiment.min_sample_size.max(MIN_SAMPLE_SIZE))
        .bind(experiment.state.as_str())
        .bind(experiment.action_execution_id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(id)
    }

    async fn mark_state(
        &self,
        tenant: TenantId,
        experiment_id: i64,
        state: ExperimentState,
    ) -> anyhow::Result<()> {
        let mut tx = sc_db_begin(&self.pool, tenant).await?;
        sqlx::query(
            "UPDATE experiments SET state = $3,
                ended_at = CASE WHEN $3 = 'running' THEN NULL ELSE NOW() END
             WHERE tenant_id = $1 AND id = $2",
        )
        .bind(tenant.as_i64())
        .bind(experiment_id)
        .bind(state.as_str())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn running(
        &self,
        tenant: TenantId,
        shop_id: i64,
    ) -> anyhow::Result<Vec<HoldoutExperiment>> {
        let mut tx = sc_db_begin(&self.pool, tenant).await?;
        let rows: Vec<ExperimentRow> = sqlx::query_as(
            "SELECT id, shop_id, name, holdout_bp, min_sample_size, state, action_execution_id, started_at
             FROM experiments
             WHERE tenant_id = $1 AND shop_id = $2 AND state = 'running' ORDER BY id",
        )
        .bind(tenant.as_i64())
        .bind(shop_id)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        rows.into_iter().map(HoldoutExperiment::try_from).collect()
    }

    async fn get(
        &self,
        tenant: TenantId,
        experiment_id: i64,
    ) -> anyhow::Result<Option<HoldoutExperiment>> {
        let mut tx = sc_db_begin(&self.pool, tenant).await?;
        let row: Option<ExperimentRow> = sqlx::query_as(
            "SELECT id, shop_id, name, holdout_bp, min_sample_size, state, action_execution_id, started_at
             FROM experiments WHERE tenant_id = $1 AND id = $2",
        )
        .bind(tenant.as_i64())
        .bind(experiment_id)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        row.map(HoldoutExperiment::try_from).transpose()
    }
}

async fn sc_db_begin<'a>(
    pool: &'a PgPool,
    tenant: TenantId,
) -> anyhow::Result<sqlx::Transaction<'a, sqlx::Postgres>> {
    sc_db::begin_tenant_tx(pool, tenant).await
}

/// In-memory store for tests and the demo tenant.
#[derive(Debug, Default)]
pub struct MemoryExperimentStore {
    experiments: Mutex<Vec<HoldoutExperiment>>,
    next_id: Mutex<i64>,
}

impl MemoryExperimentStore {
    pub fn new() -> Self {
        Self {
            experiments: Mutex::new(Vec::new()),
            next_id: Mutex::new(1),
        }
    }

    pub fn all(&self) -> Vec<HoldoutExperiment> {
        self.experiments
            .lock()
            .map(|experiments| experiments.clone())
            .unwrap_or_default()
    }
}

#[async_trait]
impl ExperimentStore for MemoryExperimentStore {
    async fn insert(
        &self,
        _tenant: TenantId,
        experiment: &HoldoutExperiment,
    ) -> anyhow::Result<i64> {
        let mut next = self
            .next_id
            .lock()
            .map_err(|_| anyhow::anyhow!("experiment store poisoned"))?;
        let id = if experiment.id > 0 {
            experiment.id
        } else {
            *next
        };
        *next = id + 1;
        let mut stored = experiment.clone();
        stored.id = id;
        if let Ok(mut experiments) = self.experiments.lock() {
            experiments.push(stored);
        }
        Ok(id)
    }

    async fn mark_state(
        &self,
        _tenant: TenantId,
        experiment_id: i64,
        state: ExperimentState,
    ) -> anyhow::Result<()> {
        let mut experiments = self
            .experiments
            .lock()
            .map_err(|_| anyhow::anyhow!("experiment store poisoned"))?;
        if let Some(experiment) = experiments.iter_mut().find(|row| row.id == experiment_id) {
            experiment.state = state;
        }
        Ok(())
    }

    async fn running(
        &self,
        _tenant: TenantId,
        shop_id: i64,
    ) -> anyhow::Result<Vec<HoldoutExperiment>> {
        let experiments = self
            .experiments
            .lock()
            .map_err(|_| anyhow::anyhow!("experiment store poisoned"))?;
        Ok(experiments
            .iter()
            .filter(|row| row.shop_id == shop_id && row.state == ExperimentState::Running)
            .cloned()
            .collect())
    }

    async fn get(
        &self,
        _tenant: TenantId,
        experiment_id: i64,
    ) -> anyhow::Result<Option<HoldoutExperiment>> {
        let experiments = self
            .experiments
            .lock()
            .map_err(|_| anyhow::anyhow!("experiment store poisoned"))?;
        Ok(experiments
            .iter()
            .find(|row| row.id == experiment_id)
            .cloned())
    }
}

/// Evaluates one experiment and rolls it back when the holdout regresses.
///
/// The rollback path is exactly the one an owner's undo uses: `ActionLayer::undo` restores the
/// previous state, appends a new `action_executions` row and advances the original action's state.
pub async fn evaluate_and_rollback(
    layer: &ActionLayer,
    store: &dyn ExperimentStore,
    tenant: TenantId,
    experiment: &HoldoutExperiment,
    performance: &ArmPerformance,
    significance_bp: i64,
) -> anyhow::Result<HoldoutOutcome> {
    let verdict = evaluate_holdout(experiment, performance, significance_bp);
    if !verdict.should_roll_back() {
        return Ok(HoldoutOutcome {
            experiment_id: experiment.id,
            verdict,
            rolled_back: false,
            undone_execution_id: None,
        });
    }

    let Some(execution_id) = experiment.action_execution_id else {
        anyhow::bail!(
            "experiment {} regressed but has no action execution to undo",
            experiment.id
        );
    };

    // Verifying -> RolledBack is the only legal transition into a rollback (`RUNTIME-PROTOCOL` §5.8).
    let verifying = AutopilotActionState::Verifying;
    let rolled_back = verifying.transition(AutopilotActionEvent::AutoRollback);
    anyhow::ensure!(
        rolled_back == Ok(AutopilotActionState::RolledBack),
        "rollback must be a legal transition from Verifying"
    );

    let outcome = layer
        .undo(tenant, &Actor::Autopilot, experiment.shop_id, execution_id)
        .await?;
    let undone_execution_id = match outcome {
        ActionOutcome::Applied { execution_id, .. } => Some(execution_id),
        other => anyhow::bail!("undo produced an unexpected outcome: {other:?}"),
    };
    store
        .mark_state(tenant, experiment.id, ExperimentState::RolledBack)
        .await?;

    Ok(HoldoutOutcome {
        experiment_id: experiment.id,
        verdict,
        rolled_back: true,
        undone_execution_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use sc_actions::{
        ActionEvidence, ActionLayer, ActionRequest, ActionStore, Actor, MemoryActionStore,
        MemoryDomainStore, SystemClock,
    };
    use std::sync::Arc;

    fn experiment(state: ExperimentState, execution_id: Option<i64>) -> HoldoutExperiment {
        HoldoutExperiment {
            id: 1,
            shop_id: 5,
            name: "new placement".to_string(),
            holdout_bp: 1_000,
            min_sample_size: 1_000,
            state,
            action_execution_id: execution_id,
            started_at: Utc::now(),
        }
    }

    fn performance(control: (i64, i64), treatment: (i64, i64)) -> ArmPerformance {
        ArmPerformance {
            control_impressions: control.0,
            control_clicks: control.1,
            treatment_impressions: treatment.0,
            treatment_clicks: treatment.1,
        }
    }

    #[test]
    fn a_thin_sample_is_not_judged() {
        let verdict = evaluate_holdout(
            &experiment(ExperimentState::Running, Some(1)),
            &performance((100, 5), (100, 4)),
            9_500,
        );
        assert!(matches!(verdict, HoldoutVerdict::Running { .. }));
    }

    #[test]
    fn a_regressing_treatment_is_rolled_back() {
        let verdict = evaluate_holdout(
            &experiment(ExperimentState::Running, Some(1)),
            &performance((10_000, 800), (10_000, 300)),
            9_500,
        );
        assert!(verdict.should_roll_back());
        if let HoldoutVerdict::RollBack { z_bp } = verdict {
            assert!(z_bp < -19_000, "z in basis points must be clearly negative");
        }
    }

    #[test]
    fn an_equal_or_better_treatment_is_kept() {
        let verdict = evaluate_holdout(
            &experiment(ExperimentState::Running, Some(1)),
            &performance((10_000, 400), (10_000, 420)),
            9_500,
        );
        assert!(!verdict.should_roll_back());
    }

    #[async_trait]
    impl ExperimentStore for &MemoryExperimentStore {
        async fn insert(
            &self,
            tenant: TenantId,
            experiment: &HoldoutExperiment,
        ) -> anyhow::Result<i64> {
            (**self).insert(tenant, experiment).await
        }

        async fn mark_state(
            &self,
            tenant: TenantId,
            experiment_id: i64,
            state: ExperimentState,
        ) -> anyhow::Result<()> {
            (**self).mark_state(tenant, experiment_id, state).await
        }

        async fn running(
            &self,
            tenant: TenantId,
            shop_id: i64,
        ) -> anyhow::Result<Vec<HoldoutExperiment>> {
            (**self).running(tenant, shop_id).await
        }

        async fn get(
            &self,
            tenant: TenantId,
            experiment_id: i64,
        ) -> anyhow::Result<Option<HoldoutExperiment>> {
            (**self).get(tenant, experiment_id).await
        }
    }

    #[tokio::test]
    async fn a_regression_undoes_the_action_and_marks_the_experiment() {
        let tenant = TenantId(1);
        let store = Arc::new(MemoryActionStore::new(Utc::now()));
        store.set_autonomy(tenant, 5, sc_actions::AutonomyLevel::Autopilot);
        let domain = Arc::new(MemoryDomainStore::new());
        domain.seed("line_item", "li_3", serde_json::json!({ "state": "live" }));
        let layer = ActionLayer::new(
            Arc::clone(&store) as Arc<dyn ActionStore>,
            Arc::clone(&domain) as Arc<dyn sc_actions::DomainStore>,
            Arc::new(SystemClock),
        );

        let applied = layer
            .execute(
                tenant,
                &Actor::Autopilot,
                ActionRequest::new(
                    5,
                    "pause_line_item",
                    serde_json::json!({ "shop_id": 5, "line_item_id": 3 }),
                ),
                &ActionEvidence::default(),
            )
            .await
            .expect("applied");
        let execution_id = applied.execution_id().expect("execution id");

        let experiments = MemoryExperimentStore::new();
        let mut experiment = experiment(ExperimentState::Running, Some(execution_id));
        experiment.id = experiments
            .insert(tenant, &experiment)
            .await
            .expect("insert");

        let outcome = evaluate_and_rollback(
            &layer,
            &experiments,
            tenant,
            &experiment,
            &performance((10_000, 800), (10_000, 300)),
            9_500,
        )
        .await
        .expect("rollback");

        assert!(outcome.rolled_back);
        assert!(outcome.undone_execution_id.is_some());
        assert_eq!(
            experiments
                .get(tenant, experiment.id)
                .await
                .expect("get")
                .expect("experiment")
                .state,
            ExperimentState::RolledBack
        );
        assert_eq!(
            domain
                .get("line_item", "li_3")
                .and_then(|value| value.get("state").cloned()),
            Some(serde_json::Value::from("live")),
            "undo restored the previous state"
        );
        let rows = store.recent(tenant, 5, 10).await.expect("activity");
        assert!(rows.iter().any(|row| row.action_name == "undo_change"));
    }
}
