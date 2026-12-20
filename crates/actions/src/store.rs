//! Persistence for the action layer: `shop_autonomy_configs`, the append-only
//! `action_executions` change log and the `ai_usage_ledger`.
//!
//! Two implementations exist behind [`ActionStore`]: [`PostgresActionStore`] for production and
//! [`MemoryActionStore`] so the policy engine, the undo flow and the AI budget guard are fully
//! unit-testable without a database (the `rust` CI job has no Postgres).

use crate::layer::DomainStore;
use crate::risk::RiskClass;
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use sc_core::TenantId;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use std::collections::BTreeMap;
use std::sync::Mutex;

/// `shop_autonomy_configs` row, defaulted from the migration when a shop has none yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutonomyConfig {
    pub tenant_id: i64,
    pub shop_id: i64,
    pub level: crate::risk::AutonomyLevel,
    pub max_daily_medium_changes: u32,
    pub monthly_ai_budget_minor: i64,
    pub currency: String,
}

impl AutonomyConfig {
    /// The documented default: Copilot, five storefront changes a day, no AI budget.
    pub fn default_for(tenant_id: TenantId, shop_id: i64) -> Self {
        Self {
            tenant_id: tenant_id.as_i64(),
            shop_id,
            level: crate::risk::AutonomyLevel::default_for_shops(),
            max_daily_medium_changes: 5,
            monthly_ai_budget_minor: 0,
            currency: "EUR".to_string(),
        }
    }
}

/// One row to append to `action_executions`.
#[derive(Debug, Clone)]
pub struct NewExecution {
    pub shop_id: i64,
    pub action_name: String,
    pub risk: RiskClass,
    pub actor: String,
    pub state: String,
    pub input: Value,
    pub diff: Value,
    pub evidence: Value,
    pub reason: String,
    pub undo_payload: Option<Value>,
}

impl NewExecution {
    pub fn new(
        shop_id: i64,
        action_name: impl Into<String>,
        risk: RiskClass,
        actor: impl Into<String>,
        state: impl Into<String>,
        input: Value,
    ) -> Self {
        Self {
            shop_id,
            action_name: action_name.into(),
            risk,
            actor: actor.into(),
            state: state.into(),
            input,
            diff: Value::Object(serde_json::Map::new()),
            evidence: Value::Object(serde_json::Map::new()),
            reason: String::new(),
            undo_payload: None,
        }
    }
}

/// A persisted `action_executions` row as the activity feed and `undo` see it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionRecord {
    pub id: i64,
    pub shop_id: i64,
    pub action_name: String,
    pub risk_class: String,
    pub actor: String,
    pub state: String,
    pub state_version: i64,
    pub input: Value,
    pub diff: Value,
    pub evidence: Value,
    pub reason: String,
    pub undo_payload: Option<Value>,
    pub created_at: DateTime<Utc>,
}

impl ExecutionRecord {
    pub fn has_undo(&self) -> bool {
        self.undo_payload.is_some()
    }
}

/// One `ai_usage_ledger` entry. Money is integer minor units, never a float.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiUsage {
    pub shop_id: i64,
    pub model: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cost_minor: i64,
    pub currency: String,
}

/// Everything the layer needs from storage. Every method takes `TenantId` explicitly: RLS is a
/// second line of defence, never the only one (`AGENTS.md` §4).
#[async_trait]
pub trait ActionStore: Send + Sync {
    async fn autonomy_config(
        &self,
        tenant: TenantId,
        shop_id: i64,
    ) -> anyhow::Result<AutonomyConfig>;

    async fn upsert_autonomy_config(
        &self,
        tenant: TenantId,
        config: &AutonomyConfig,
    ) -> anyhow::Result<()>;

    async fn medium_changes_last_24h(&self, tenant: TenantId, shop_id: i64) -> anyhow::Result<u32>;

    async fn append(&self, tenant: TenantId, row: NewExecution) -> anyhow::Result<i64>;

    async fn advance_state(
        &self,
        tenant: TenantId,
        execution_id: i64,
        expected_version: i64,
        state: &str,
    ) -> anyhow::Result<bool>;

    async fn recent(
        &self,
        tenant: TenantId,
        shop_id: i64,
        limit: u32,
    ) -> anyhow::Result<Vec<ExecutionRecord>>;

    async fn find(
        &self,
        tenant: TenantId,
        shop_id: i64,
        execution_id: i64,
    ) -> anyhow::Result<Option<ExecutionRecord>>;

    async fn ai_spend_minor_this_month(
        &self,
        tenant: TenantId,
        shop_id: i64,
    ) -> anyhow::Result<i64>;

    async fn record_ai_usage(&self, tenant: TenantId, usage: AiUsage) -> anyhow::Result<()>;
}

// ---------------------------------------------------------------------------
// Postgres
// ---------------------------------------------------------------------------

/// Production store over the `0015_` tables. All queries are runtime `sqlx::query` /
/// `query_as` / `query_scalar` calls: the `rust` CI job has no database, so compile-time
/// `sqlx::query!` macros are forbidden (`AGENTS.md` §5).
#[derive(Debug, Clone)]
pub struct PostgresActionStore {
    pool: PgPool,
}

impl PostgresActionStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }
}

#[derive(Debug, sqlx::FromRow)]
struct AutonomyRow {
    autonomy_level: String,
    max_daily_medium_changes: i32,
    monthly_ai_budget_minor: i64,
    currency: String,
}

#[derive(Debug, sqlx::FromRow)]
struct ExecutionRow {
    id: i64,
    shop_id: i64,
    action_name: String,
    risk_class: String,
    actor: String,
    state: String,
    state_version: i64,
    input_json: Value,
    diff_json: Value,
    evidence_json: Value,
    reason: String,
    undo_payload: Option<Value>,
    created_at: DateTime<Utc>,
}

impl From<ExecutionRow> for ExecutionRecord {
    fn from(row: ExecutionRow) -> Self {
        Self {
            id: row.id,
            shop_id: row.shop_id,
            action_name: row.action_name,
            risk_class: row.risk_class,
            actor: row.actor,
            state: row.state,
            state_version: row.state_version,
            input: row.input_json,
            diff: row.diff_json,
            evidence: row.evidence_json,
            reason: row.reason,
            undo_payload: row.undo_payload,
            created_at: row.created_at,
        }
    }
}

const EXECUTION_COLUMNS: &str =
    "id, shop_id, action_name, risk_class, actor, state, state_version, \
     input_json, diff_json, evidence_json, reason, undo_payload, created_at";

#[async_trait]
impl ActionStore for PostgresActionStore {
    async fn autonomy_config(
        &self,
        tenant: TenantId,
        shop_id: i64,
    ) -> anyhow::Result<AutonomyConfig> {
        let mut tx = sc_db::begin_tenant_tx(&self.pool, tenant).await?;
        let row: Option<AutonomyRow> = sqlx::query_as(
            "SELECT autonomy_level, max_daily_medium_changes, monthly_ai_budget_minor, currency
             FROM shop_autonomy_configs WHERE tenant_id = $1 AND shop_id = $2",
        )
        .bind(tenant.as_i64())
        .bind(shop_id)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;

        let mut config = AutonomyConfig::default_for(tenant, shop_id);
        if let Some(row) = row {
            if let Some(level) = crate::risk::AutonomyLevel::from_db(&row.autonomy_level) {
                config.level = level;
            }
            config.max_daily_medium_changes =
                u32::try_from(row.max_daily_medium_changes).unwrap_or(0);
            config.monthly_ai_budget_minor = row.monthly_ai_budget_minor;
            config.currency = row.currency;
        }
        Ok(config)
    }

    async fn upsert_autonomy_config(
        &self,
        tenant: TenantId,
        config: &AutonomyConfig,
    ) -> anyhow::Result<()> {
        let mut tx = sc_db::begin_tenant_tx(&self.pool, tenant).await?;
        sqlx::query(
            "INSERT INTO shop_autonomy_configs
                (tenant_id, shop_id, autonomy_level, max_daily_medium_changes,
                 monthly_ai_budget_minor, currency)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (shop_id) DO UPDATE SET
                autonomy_level = EXCLUDED.autonomy_level,
                max_daily_medium_changes = EXCLUDED.max_daily_medium_changes,
                monthly_ai_budget_minor = EXCLUDED.monthly_ai_budget_minor,
                currency = EXCLUDED.currency,
                updated_at = NOW()
             WHERE shop_autonomy_configs.tenant_id = $1",
        )
        .bind(tenant.as_i64())
        .bind(config.shop_id)
        .bind(config.level.as_str())
        .bind(i64::from(config.max_daily_medium_changes))
        .bind(config.monthly_ai_budget_minor)
        .bind(&config.currency)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn medium_changes_last_24h(&self, tenant: TenantId, shop_id: i64) -> anyhow::Result<u32> {
        let mut tx = sc_db::begin_tenant_tx(&self.pool, tenant).await?;
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM action_executions
             WHERE tenant_id = $1 AND shop_id = $2 AND risk_class = 'medium'
               AND state IN ('applied', 'verifying', 'kept')
               AND created_at >= NOW() - INTERVAL '24 hours'",
        )
        .bind(tenant.as_i64())
        .bind(shop_id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }

    async fn append(&self, tenant: TenantId, row: NewExecution) -> anyhow::Result<i64> {
        let mut tx = sc_db::begin_tenant_tx(&self.pool, tenant).await?;
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO action_executions
                (tenant_id, shop_id, action_name, risk_class, actor, state, input_json,
                 diff_json, evidence_json, reason, undo_payload)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
             RETURNING id",
        )
        .bind(tenant.as_i64())
        .bind(row.shop_id)
        .bind(&row.action_name)
        .bind(row.risk.as_str())
        .bind(&row.actor)
        .bind(&row.state)
        .bind(&row.input)
        .bind(&row.diff)
        .bind(&row.evidence)
        .bind(&row.reason)
        .bind(row.undo_payload.as_ref())
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(id)
    }

    async fn advance_state(
        &self,
        tenant: TenantId,
        execution_id: i64,
        expected_version: i64,
        state: &str,
    ) -> anyhow::Result<bool> {
        let mut tx = sc_db::begin_tenant_tx(&self.pool, tenant).await?;
        let updated = sqlx::query(
            "UPDATE action_executions SET state = $3, state_version = state_version + 1
             WHERE tenant_id = $1 AND id = $2 AND state_version = $4",
        )
        .bind(tenant.as_i64())
        .bind(execution_id)
        .bind(state)
        .bind(expected_version)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(updated == 1)
    }

    async fn recent(
        &self,
        tenant: TenantId,
        shop_id: i64,
        limit: u32,
    ) -> anyhow::Result<Vec<ExecutionRecord>> {
        let mut tx = sc_db::begin_tenant_tx(&self.pool, tenant).await?;
        let sql = format!(
            "SELECT {EXECUTION_COLUMNS} FROM action_executions
             WHERE tenant_id = $1 AND shop_id = $2
             ORDER BY created_at DESC, id DESC LIMIT $3"
        );
        let rows: Vec<ExecutionRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(tenant.as_i64())
            .bind(shop_id)
            .bind(i64::from(limit))
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(rows.into_iter().map(ExecutionRecord::from).collect())
    }

    async fn find(
        &self,
        tenant: TenantId,
        shop_id: i64,
        execution_id: i64,
    ) -> anyhow::Result<Option<ExecutionRecord>> {
        let mut tx = sc_db::begin_tenant_tx(&self.pool, tenant).await?;
        let sql = format!(
            "SELECT {EXECUTION_COLUMNS} FROM action_executions
             WHERE tenant_id = $1 AND shop_id = $2 AND id = $3"
        );
        let row: Option<ExecutionRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(tenant.as_i64())
            .bind(shop_id)
            .bind(execution_id)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(row.map(ExecutionRecord::from))
    }

    async fn ai_spend_minor_this_month(
        &self,
        tenant: TenantId,
        shop_id: i64,
    ) -> anyhow::Result<i64> {
        let mut tx = sc_db::begin_tenant_tx(&self.pool, tenant).await?;
        let spend: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(cost_minor), 0)::BIGINT FROM ai_usage_ledger
             WHERE tenant_id = $1 AND shop_id = $2
               AND created_at >= date_trunc('month', NOW())",
        )
        .bind(tenant.as_i64())
        .bind(shop_id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(spend)
    }

    async fn record_ai_usage(&self, tenant: TenantId, usage: AiUsage) -> anyhow::Result<()> {
        let mut tx = sc_db::begin_tenant_tx(&self.pool, tenant).await?;
        sqlx::query(
            "INSERT INTO ai_usage_ledger
                (tenant_id, shop_id, model, input_tokens, output_tokens, cost_minor, currency)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(tenant.as_i64())
        .bind(usage.shop_id)
        .bind(&usage.model)
        .bind(usage.input_tokens)
        .bind(usage.output_tokens)
        .bind(usage.cost_minor)
        .bind(&usage.currency)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// In-memory (unit tests, demo tenant)
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct MemoryState {
    configs: BTreeMap<(i64, i64), AutonomyConfig>,
    executions: Vec<ExecutionRecord>,
    ai_spend: BTreeMap<(i64, i64), i64>,
    next_id: i64,
    now: DateTime<Utc>,
}

/// Deterministic in-memory store. Used by unit tests and the demo tenant so that policy, undo
/// and budget behaviour are testable with no database and no clock.
#[derive(Debug)]
pub struct MemoryActionStore {
    state: Mutex<MemoryState>,
}

impl MemoryActionStore {
    pub fn new(now: DateTime<Utc>) -> Self {
        Self {
            state: Mutex::new(MemoryState {
                configs: BTreeMap::new(),
                executions: Vec::new(),
                ai_spend: BTreeMap::new(),
                next_id: 1,
                now,
            }),
        }
    }

    pub fn with_autonomy(
        self,
        tenant: TenantId,
        shop_id: i64,
        level: crate::risk::AutonomyLevel,
    ) -> Self {
        let config = AutonomyConfig {
            level,
            ..AutonomyConfig::default_for(tenant, shop_id)
        };
        if let Ok(mut state) = self.state.lock() {
            state.configs.insert((tenant.as_i64(), shop_id), config);
        }
        self
    }

    pub fn set_autonomy(&self, tenant: TenantId, shop_id: i64, level: crate::risk::AutonomyLevel) {
        if let Ok(mut state) = self.state.lock() {
            let mut config = state
                .configs
                .get(&(tenant.as_i64(), shop_id))
                .cloned()
                .unwrap_or_else(|| AutonomyConfig::default_for(tenant, shop_id));
            config.level = level;
            state.configs.insert((tenant.as_i64(), shop_id), config);
        }
    }

    pub fn set_max_daily_medium_changes(&self, tenant: TenantId, shop_id: i64, max: u32) {
        if let Ok(mut state) = self.state.lock() {
            let mut config = state
                .configs
                .get(&(tenant.as_i64(), shop_id))
                .cloned()
                .unwrap_or_else(|| AutonomyConfig::default_for(tenant, shop_id));
            config.max_daily_medium_changes = max;
            state.configs.insert((tenant.as_i64(), shop_id), config);
        }
    }

    pub fn set_ai_budget_minor(&self, tenant: TenantId, shop_id: i64, budget_minor: i64) {
        if let Ok(mut state) = self.state.lock() {
            let mut config = state
                .configs
                .get(&(tenant.as_i64(), shop_id))
                .cloned()
                .unwrap_or_else(|| AutonomyConfig::default_for(tenant, shop_id));
            config.monthly_ai_budget_minor = budget_minor;
            state.configs.insert((tenant.as_i64(), shop_id), config);
        }
    }

    pub fn set_now(&self, now: DateTime<Utc>) {
        if let Ok(mut state) = self.state.lock() {
            state.now = now;
        }
    }
}

#[async_trait]
impl ActionStore for MemoryActionStore {
    async fn autonomy_config(
        &self,
        tenant: TenantId,
        shop_id: i64,
    ) -> anyhow::Result<AutonomyConfig> {
        let state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("memory store poisoned"))?;
        Ok(state
            .configs
            .get(&(tenant.as_i64(), shop_id))
            .cloned()
            .unwrap_or_else(|| AutonomyConfig::default_for(tenant, shop_id)))
    }

    async fn upsert_autonomy_config(
        &self,
        tenant: TenantId,
        config: &AutonomyConfig,
    ) -> anyhow::Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("memory store poisoned"))?;
        state
            .configs
            .insert((tenant.as_i64(), config.shop_id), config.clone());
        Ok(())
    }

    async fn medium_changes_last_24h(&self, tenant: TenantId, shop_id: i64) -> anyhow::Result<u32> {
        let state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("memory store poisoned"))?;
        let cutoff = state.now - Duration::hours(24);
        let count = state
            .executions
            .iter()
            .filter(|row| {
                row.shop_id == shop_id
                    && row.risk_class == RiskClass::Medium.as_str()
                    && matches!(row.state.as_str(), "applied" | "verifying" | "kept")
                    && row.created_at >= cutoff
            })
            .count();
        let _ = tenant;
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }

    async fn append(&self, tenant: TenantId, row: NewExecution) -> anyhow::Result<i64> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("memory store poisoned"))?;
        let id = state.next_id;
        state.next_id += 1;
        let created_at = state.now;
        state.executions.push(ExecutionRecord {
            id,
            shop_id: row.shop_id,
            action_name: row.action_name,
            risk_class: row.risk.as_str().to_string(),
            actor: row.actor,
            state: row.state,
            state_version: 1,
            input: row.input,
            diff: row.diff,
            evidence: row.evidence,
            reason: row.reason,
            undo_payload: row.undo_payload,
            created_at,
        });
        let _ = tenant;
        Ok(id)
    }

    async fn advance_state(
        &self,
        tenant: TenantId,
        execution_id: i64,
        expected_version: i64,
        state: &str,
    ) -> anyhow::Result<bool> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("memory store poisoned"))?;
        for row in guard.executions.iter_mut() {
            if row.id == execution_id && row.state_version == expected_version {
                row.state = state.to_string();
                row.state_version += 1;
                let _ = tenant;
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn recent(
        &self,
        tenant: TenantId,
        shop_id: i64,
        limit: u32,
    ) -> anyhow::Result<Vec<ExecutionRecord>> {
        let state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("memory store poisoned"))?;
        let _ = tenant;
        let mut rows: Vec<ExecutionRecord> = state
            .executions
            .iter()
            .filter(|row| row.shop_id == shop_id)
            .cloned()
            .collect();
        rows.sort_by_key(|row| std::cmp::Reverse(row.id));
        rows.truncate(limit as usize);
        Ok(rows)
    }

    async fn find(
        &self,
        tenant: TenantId,
        shop_id: i64,
        execution_id: i64,
    ) -> anyhow::Result<Option<ExecutionRecord>> {
        let state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("memory store poisoned"))?;
        let _ = tenant;
        Ok(state
            .executions
            .iter()
            .find(|row| row.id == execution_id && row.shop_id == shop_id)
            .cloned())
    }

    async fn ai_spend_minor_this_month(
        &self,
        tenant: TenantId,
        shop_id: i64,
    ) -> anyhow::Result<i64> {
        let state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("memory store poisoned"))?;
        Ok(state
            .ai_spend
            .get(&(tenant.as_i64(), shop_id))
            .copied()
            .unwrap_or(0))
    }

    async fn record_ai_usage(&self, tenant: TenantId, usage: AiUsage) -> anyhow::Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("memory store poisoned"))?;
        *state
            .ai_spend
            .entry((tenant.as_i64(), usage.shop_id))
            .or_insert(0) += usage.cost_minor;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::risk::AutonomyLevel;

    #[tokio::test]
    async fn memory_store_defaults_to_copilot_and_append_only_ids() {
        let tenant = TenantId(4);
        let store = MemoryActionStore::new(Utc::now());
        let config = store.autonomy_config(tenant, 7).await.expect("config");
        assert_eq!(config.level, AutonomyLevel::Copilot);
        assert_eq!(config.max_daily_medium_changes, 5);

        let first = store
            .append(
                tenant,
                NewExecution::new(
                    7,
                    "pause",
                    RiskClass::Low,
                    "human:1",
                    "applied",
                    Value::Null,
                ),
            )
            .await
            .expect("append");
        let second = store
            .append(
                tenant,
                NewExecution::new(7, "pause", RiskClass::Low, "human:1", "undone", Value::Null),
            )
            .await
            .expect("append");
        assert_eq!(second, first + 1);
        assert_eq!(store.recent(tenant, 7, 10).await.expect("recent").len(), 2);
    }

    #[tokio::test]
    async fn upsert_autonomy_config_stores_and_updates_per_tenant() {
        let tenant = TenantId(4);
        let other_tenant = TenantId(9);
        let store = MemoryActionStore::new(Utc::now());

        let config = AutonomyConfig {
            level: AutonomyLevel::Autopilot,
            max_daily_medium_changes: 10,
            monthly_ai_budget_minor: 5000,
            currency: "EUR".to_string(),
            ..AutonomyConfig::default_for(tenant, 7)
        };
        store
            .upsert_autonomy_config(tenant, &config)
            .await
            .expect("upsert");

        let loaded = store.autonomy_config(tenant, 7).await.expect("config");
        assert_eq!(loaded.level, AutonomyLevel::Autopilot);
        assert_eq!(loaded.max_daily_medium_changes, 10);
        assert_eq!(loaded.monthly_ai_budget_minor, 5000);
        assert_eq!(loaded.currency, "EUR");

        let updated = AutonomyConfig {
            level: AutonomyLevel::Advisor,
            max_daily_medium_changes: 0,
            monthly_ai_budget_minor: 0,
            currency: "CZK".to_string(),
            ..AutonomyConfig::default_for(tenant, 7)
        };
        store
            .upsert_autonomy_config(tenant, &updated)
            .await
            .expect("upsert update");
        let loaded = store.autonomy_config(tenant, 7).await.expect("config");
        assert_eq!(loaded.level, AutonomyLevel::Advisor);
        assert_eq!(loaded.max_daily_medium_changes, 0);
        assert_eq!(loaded.currency, "CZK");

        let other = store
            .autonomy_config(other_tenant, 7)
            .await
            .expect("other tenant config");
        assert_eq!(
            other.level,
            AutonomyLevel::Copilot,
            "another tenant's config is unaffected"
        );
        assert_eq!(other.max_daily_medium_changes, 5);
    }

    #[tokio::test]
    async fn medium_changes_are_counted_within_the_last_24_hours() {
        let tenant = TenantId(1);
        let now = Utc::now();
        let store = MemoryActionStore::new(now);
        for _ in 0..3 {
            store
                .append(
                    tenant,
                    NewExecution::new(
                        2,
                        "publish",
                        RiskClass::Medium,
                        "autopilot",
                        "applied",
                        Value::Null,
                    ),
                )
                .await
                .expect("append");
        }
        assert_eq!(
            store
                .medium_changes_last_24h(tenant, 2)
                .await
                .expect("count"),
            3
        );

        store.set_now(now + Duration::hours(25));
        assert_eq!(
            store
                .medium_changes_last_24h(tenant, 2)
                .await
                .expect("count"),
            0
        );
    }
}

// ---------------------------------------------------------------------------
// The production domain store
// ---------------------------------------------------------------------------

/// The production domain writer, used by the dashboard, the MCP server and the Autopilot holdout
/// rollback. It reads and writes only the fields the action diffs touch, so `undo_change` restores
/// a previous state byte for byte.
#[derive(Clone)]
pub struct PostgresDomainStore {
    pool: PgPool,
}

impl PostgresDomainStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn numeric_id(id: &str) -> Option<i64> {
        id.rsplit('_').next().and_then(|value| value.parse().ok())
    }
}

#[async_trait]
impl DomainStore for PostgresDomainStore {
    async fn read(
        &self,
        tenant: TenantId,
        shop_id: i64,
        entity: &str,
        id: &str,
    ) -> anyhow::Result<Option<Value>> {
        let Some(entity_id) = Self::numeric_id(id) else {
            return Ok(None);
        };
        let mut tx = sc_db::begin_tenant_tx(&self.pool, tenant).await?;
        let value: Option<Value> = match entity {
            "campaign" => {
                sqlx::query_scalar(
                    "SELECT jsonb_build_object('state', state, 'budget_minor', budget_minor)
                 FROM campaigns WHERE tenant_id = $1 AND shop_id = $2 AND id = $3",
                )
                .bind(tenant.as_i64())
                .bind(shop_id)
                .bind(entity_id)
                .fetch_optional(&mut *tx)
                .await?
            }
            "line_item" => {
                sqlx::query_scalar(
                    "SELECT jsonb_build_object('state', state) FROM line_items
                 WHERE tenant_id = $1 AND id = $2",
                )
                .bind(tenant.as_i64())
                .bind(entity_id)
                .fetch_optional(&mut *tx)
                .await?
            }
            "placement" => {
                sqlx::query_scalar(
                    "SELECT jsonb_build_object('enabled', active) FROM placements
                 WHERE tenant_id = $1 AND shop_id = $2 AND id = $3",
                )
                .bind(tenant.as_i64())
                .bind(shop_id)
                .bind(entity_id)
                .fetch_optional(&mut *tx)
                .await?
            }
            "creative" => {
                sqlx::query_scalar(
                    "SELECT jsonb_build_object('state', state) FROM creatives
                 WHERE tenant_id = $1 AND id = $2",
                )
                .bind(tenant.as_i64())
                .bind(entity_id)
                .fetch_optional(&mut *tx)
                .await?
            }
            "shop" => {
                sqlx::query_scalar(
                    "SELECT jsonb_build_object('kill_switch', kill_switch) FROM shops
                 WHERE tenant_id = $1 AND id = $2",
                )
                .bind(tenant.as_i64())
                .bind(shop_id)
                .fetch_optional(&mut *tx)
                .await?
            }
            _ => None,
        };
        tx.commit().await?;
        Ok(value)
    }

    async fn write(
        &self,
        tenant: TenantId,
        shop_id: i64,
        entity: &str,
        id: &str,
        value: &Value,
    ) -> anyhow::Result<()> {
        let Some(entity_id) = Self::numeric_id(id) else {
            return Ok(());
        };
        let mut tx = sc_db::begin_tenant_tx(&self.pool, tenant).await?;
        if let Some(state) = value.get("state").and_then(Value::as_str) {
            match entity {
                "campaign" => {
                    sqlx::query(
                        "UPDATE campaigns SET state = $3, state_changed_at = NOW()
                         WHERE tenant_id = $1 AND shop_id = $2 AND id = $4",
                    )
                    .bind(tenant.as_i64())
                    .bind(shop_id)
                    .bind(state)
                    .bind(entity_id)
                    .execute(&mut *tx)
                    .await?;
                }
                "line_item" => {
                    sqlx::query(
                        "UPDATE line_items SET state = $3, state_changed_at = NOW()
                         WHERE tenant_id = $1 AND id = $4",
                    )
                    .bind(tenant.as_i64())
                    .bind(shop_id)
                    .bind(state)
                    .bind(entity_id)
                    .execute(&mut *tx)
                    .await?;
                }
                "creative" => {
                    sqlx::query("UPDATE creatives SET state = $3 WHERE tenant_id = $1 AND id = $4")
                        .bind(tenant.as_i64())
                        .bind(shop_id)
                        .bind(state)
                        .bind(entity_id)
                        .execute(&mut *tx)
                        .await?;
                }
                _ => {}
            }
        }
        if let Some(enabled) = value.get("enabled").and_then(Value::as_bool) {
            if entity == "placement" {
                sqlx::query(
                    "UPDATE placements SET active = $3
                     WHERE tenant_id = $1 AND shop_id = $2 AND id = $4",
                )
                .bind(tenant.as_i64())
                .bind(shop_id)
                .bind(enabled)
                .bind(entity_id)
                .execute(&mut *tx)
                .await?;
            }
        }
        if let Some(budget_minor) = value.get("budget_minor").and_then(Value::as_i64) {
            if entity == "campaign" {
                sqlx::query(
                    "UPDATE campaigns SET budget_minor = $3
                     WHERE tenant_id = $1 AND shop_id = $2 AND id = $4",
                )
                .bind(tenant.as_i64())
                .bind(shop_id)
                .bind(budget_minor)
                .bind(entity_id)
                .execute(&mut *tx)
                .await?;
            }
        }
        if let Some(kill_switch) = value.get("kill_switch").and_then(Value::as_bool) {
            if entity == "shop" {
                sqlx::query("UPDATE shops SET kill_switch = $3 WHERE tenant_id = $1 AND id = $2")
                    .bind(tenant.as_i64())
                    .bind(shop_id)
                    .bind(kill_switch)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }
}
