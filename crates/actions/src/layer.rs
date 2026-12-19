//! The single entry point every mutation goes through: policy decision, dry run, apply, undo and
//! the append-only `action_executions` log (`docs/AGENTIC.md` §2).
//!
//! Nothing in this crate writes to a shop by itself: the caller supplies a [`DomainStore`], and
//! the layer refuses to apply anything the [`PolicyEngine`] did not authorise.

use crate::diff::{ActionDiff, Confidence, DiffChange, ExpectedImpact};
use crate::policy::{CatalogClaims, PolicyContext, PolicyEngine, SponsorFreeze};
use crate::registry::{ActionDefinition, ActionRegistry};
use crate::risk::{Actor, AskReason, HardLimit, PolicyDecision, RiskClass};
use crate::store::{ActionStore, NewExecution};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sc_core::TenantId;
use serde_json::{json, Value};
use std::sync::Arc;

/// Wall clock, injected so tests are deterministic.
pub trait Clock: Send + Sync {
    fn now(&self) -> DateTime<Utc>;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct FixedClock(pub DateTime<Utc>);

impl Clock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        self.0
    }
}

/// What the caller knows about the shop that policy needs: the catalog slice for claims checks,
/// the contracted sponsor budget ceiling and any live guarantee inside the freeze window.
#[derive(Debug, Clone, Default)]
pub struct ActionEvidence {
    pub catalog: CatalogClaims,
    pub sponsor_budget_ceiling_minor: Option<i64>,
    pub sponsor_guarantee_freeze: Option<SponsorFreeze>,
}

/// One request to change one shop.
#[derive(Debug, Clone)]
pub struct ActionRequest {
    pub shop_id: i64,
    pub action_name: String,
    pub input: Value,
}

impl ActionRequest {
    pub fn new(shop_id: i64, action_name: impl Into<String>, input: Value) -> Self {
        Self {
            shop_id,
            action_name: action_name.into(),
            input,
        }
    }

    fn field_i64(&self, key: &str) -> Option<i64> {
        self.input.get(key).and_then(Value::as_i64)
    }

    /// The entities this request touches, as readable ids shared by UI, API, MCP and CSV.
    fn targets(&self) -> Vec<(String, String)> {
        let mut targets = Vec::new();
        if let Some(id) = self.field_i64("line_item_id") {
            targets.push(("line_item".to_string(), format!("li_{id}")));
        }
        if let Some(id) = self.field_i64("campaign_id") {
            targets.push(("campaign".to_string(), format!("cmp_{id}")));
        }
        if let Some(id) = self.field_i64("placement_id") {
            targets.push(("placement".to_string(), format!("plc_{id}")));
        }
        if let Some(id) = self.field_i64("creative_id") {
            targets.push(("creative".to_string(), format!("crv_{id}")));
        }
        if targets.is_empty() {
            targets.push(("shop".to_string(), format!("shop_{}", self.shop_id)));
        }
        targets
    }
}

/// Reads and writes the shop entities an action touches. Implemented in memory for tests/demos
/// and against Postgres in production.
#[async_trait]
pub trait DomainStore: Send + Sync {
    async fn read(
        &self,
        tenant: TenantId,
        shop_id: i64,
        entity: &str,
        id: &str,
    ) -> anyhow::Result<Option<Value>>;

    async fn write(
        &self,
        tenant: TenantId,
        shop_id: i64,
        entity: &str,
        id: &str,
        value: &Value,
    ) -> anyhow::Result<()>;
}

/// In-memory [`DomainStore`]: a plain document map keyed by `entity:id`.
#[derive(Debug, Default)]
pub struct MemoryDomainStore {
    documents: std::sync::Mutex<std::collections::BTreeMap<String, Value>>,
}

impl MemoryDomainStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn seed(&self, entity: &str, id: &str, value: Value) {
        if let Ok(mut documents) = self.documents.lock() {
            documents.insert(format!("{entity}:{id}"), value);
        }
    }

    pub fn get(&self, entity: &str, id: &str) -> Option<Value> {
        self.documents
            .lock()
            .ok()
            .and_then(|documents| documents.get(&format!("{entity}:{id}")).cloned())
    }
}

#[async_trait]
impl DomainStore for MemoryDomainStore {
    async fn read(
        &self,
        _tenant: TenantId,
        _shop_id: i64,
        entity: &str,
        id: &str,
    ) -> anyhow::Result<Option<Value>> {
        Ok(self.get(entity, id))
    }

    async fn write(
        &self,
        _tenant: TenantId,
        _shop_id: i64,
        entity: &str,
        id: &str,
        value: &Value,
    ) -> anyhow::Result<()> {
        if let Ok(mut documents) = self.documents.lock() {
            documents.insert(format!("{entity}:{id}"), value.clone());
        }
        Ok(())
    }
}

/// What happened to a request.
#[derive(Debug, Clone)]
pub enum ActionOutcome {
    Applied {
        execution_id: i64,
        diff: ActionDiff,
    },
    AwaitingApproval {
        execution_id: i64,
        reason: AskReason,
        diff: ActionDiff,
    },
    Forbidden {
        execution_id: Option<i64>,
        limit: HardLimit,
    },
    /// A read-only (`observe`) action was routed through the layer; nothing was written.
    ReadOnly {
        action_name: String,
    },
}

impl ActionOutcome {
    pub fn is_applied(&self) -> bool {
        matches!(self, Self::Applied { .. })
    }

    pub fn execution_id(&self) -> Option<i64> {
        match self {
            Self::Applied { execution_id, .. } | Self::AwaitingApproval { execution_id, .. } => {
                Some(*execution_id)
            }
            Self::Forbidden { execution_id, .. } => *execution_id,
            Self::ReadOnly { .. } => None,
        }
    }
}

/// A dry run plus the decision that produced it, before anything is written.
#[derive(Debug, Clone)]
pub struct PreparedAction {
    pub action: &'static ActionDefinition,
    pub decision: PolicyDecision,
    pub diff: ActionDiff,
}

#[derive(Debug, thiserror::Error)]
pub enum ActionError {
    #[error("unknown action `{0}`")]
    UnknownAction(String),
    #[error("`{0}` is read-only and cannot be executed through the action layer")]
    ReadOnly(String),
    #[error("action {0} requires undo but the dry run produced no reversible changes")]
    UndoRequired(String),
    #[error("execution {0} has no undo payload")]
    UndoNotAvailable(i64),
    #[error("execution {0} is in state `{1}` and cannot be undone")]
    NotUndoable(i64, String),
    #[error("execution {0} is not awaiting approval")]
    NotAwaitingApproval(i64),
    #[error(transparent)]
    Store(#[from] anyhow::Error),
}

/// The action layer: policy, dry run, apply, undo and the change log.
#[derive(Clone)]
pub struct ActionLayer {
    store: Arc<dyn ActionStore>,
    domain: Arc<dyn DomainStore>,
    clock: Arc<dyn Clock>,
}

impl ActionLayer {
    pub fn new(
        store: Arc<dyn ActionStore>,
        domain: Arc<dyn DomainStore>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            store,
            domain,
            clock,
        }
    }

    pub fn memory(store: Arc<dyn ActionStore>, now: DateTime<Utc>) -> Self {
        Self::new(
            store,
            Arc::new(MemoryDomainStore::new()),
            Arc::new(FixedClock(now)),
        )
    }

    pub fn store(&self) -> &Arc<dyn ActionStore> {
        &self.store
    }

    pub fn domain(&self) -> &Arc<dyn DomainStore> {
        &self.domain
    }

    fn now(&self) -> DateTime<Utc> {
        self.clock.now()
    }

    /// Builds the policy context from the stored autonomy config, the 24-hour medium-change count
    /// and the caller's evidence.
    pub async fn policy_context(
        &self,
        tenant: TenantId,
        shop_id: i64,
        evidence: &ActionEvidence,
    ) -> anyhow::Result<PolicyContext> {
        let config = self.store.autonomy_config(tenant, shop_id).await?;
        let medium_changes_last_24h = self.store.medium_changes_last_24h(tenant, shop_id).await?;
        Ok(PolicyContext {
            autonomy: config.level,
            max_daily_medium_changes: config.max_daily_medium_changes,
            medium_changes_last_24h,
            sponsor_guarantee_freeze: evidence.sponsor_guarantee_freeze.clone(),
            sponsor_budget_ceiling_minor: evidence.sponsor_budget_ceiling_minor,
            catalog: evidence.catalog.clone(),
            now: self.now(),
        })
    }

    /// Decides and dry-runs one request without writing anything to the shop or the log.
    pub async fn dry_run(
        &self,
        tenant: TenantId,
        actor: &Actor,
        request: &ActionRequest,
        evidence: &ActionEvidence,
    ) -> Result<PreparedAction, ActionError> {
        let action = ActionRegistry::get(&request.action_name)
            .ok_or_else(|| ActionError::UnknownAction(request.action_name.clone()))?;
        let ctx = self
            .policy_context(tenant, request.shop_id, evidence)
            .await
            .map_err(ActionError::Store)?;
        let decision = PolicyEngine::decide(action, &request.input, actor, &ctx);
        let diff = if action.is_read {
            ActionDiff::default()
        } else {
            self.build_diff(tenant, request).await?
        };
        Ok(PreparedAction {
            action,
            decision,
            diff,
        })
    }

    /// Decides, logs and — only for `auto` — applies one request.
    pub async fn execute(
        &self,
        tenant: TenantId,
        actor: &Actor,
        request: ActionRequest,
        evidence: &ActionEvidence,
    ) -> Result<ActionOutcome, ActionError> {
        self.execute_with(tenant, actor, request, evidence, false)
            .await
    }

    /// Executes a request whose `medium` diff an MCP client already confirmed with a single-use
    /// `confirmation_token` (`docs/AGENTIC.md` §6). Only [`AskReason::DiffConfirmationToken`]
    /// turns into an apply: every other approval still needs the owner, and a hard limit still
    /// refuses. The caller must verify the token against the exact diff hash before calling this.
    pub async fn execute_confirmed(
        &self,
        tenant: TenantId,
        actor: &Actor,
        request: ActionRequest,
        evidence: &ActionEvidence,
    ) -> Result<ActionOutcome, ActionError> {
        self.execute_with(tenant, actor, request, evidence, true)
            .await
    }

    async fn execute_with(
        &self,
        tenant: TenantId,
        actor: &Actor,
        request: ActionRequest,
        evidence: &ActionEvidence,
        diff_confirmed: bool,
    ) -> Result<ActionOutcome, ActionError> {
        let prepared = self.dry_run(tenant, actor, &request, evidence).await?;
        let actor_value = actor.as_log_value();

        if prepared.action.is_read {
            return Ok(ActionOutcome::ReadOnly {
                action_name: prepared.action.name.to_string(),
            });
        }

        match &prepared.decision {
            PolicyDecision::Forbid { limit } => {
                let mut row = NewExecution::new(
                    request.shop_id,
                    prepared.action.name,
                    prepared.action.risk,
                    actor_value,
                    "rejected",
                    request.input.clone(),
                );
                row.reason = limit.message();
                row.evidence = json!({ "hard_limit": limit.code() });
                let execution_id = self.store.append(tenant, row).await?;
                Ok(ActionOutcome::Forbidden {
                    execution_id: Some(execution_id),
                    limit: limit.clone(),
                })
            }
            PolicyDecision::Ask { reason }
                if diff_confirmed && *reason == AskReason::DiffConfirmationToken =>
            {
                let diff = self.ensure_undoable(prepared.action, prepared.diff.clone())?;
                self.commit_diff(tenant, request.shop_id, &diff).await?;
                let mut row = NewExecution::new(
                    request.shop_id,
                    prepared.action.name,
                    prepared.action.risk,
                    actor_value,
                    "applied",
                    request.input.clone(),
                );
                row.diff = json!(diff);
                row.undo_payload = Some(diff.undo_payload(self.now()));
                row.reason = "policy:diff_confirmation_token".to_string();
                row.evidence = json!({ "ask_reason": reason.as_str(), "confirmed_by": "mcp" });
                let execution_id = self.store.append(tenant, row).await?;
                Ok(ActionOutcome::Applied { execution_id, diff })
            }
            PolicyDecision::Ask { reason } => {
                let mut row = NewExecution::new(
                    request.shop_id,
                    prepared.action.name,
                    prepared.action.risk,
                    actor_value,
                    "awaiting_approval",
                    request.input.clone(),
                );
                row.diff = json!(prepared.diff);
                row.reason = reason.as_str().to_string();
                row.evidence = json!({ "ask_reason": reason.as_str() });
                let execution_id = self.store.append(tenant, row).await?;
                Ok(ActionOutcome::AwaitingApproval {
                    execution_id,
                    reason: reason.clone(),
                    diff: prepared.diff,
                })
            }
            PolicyDecision::Auto => {
                let diff = self.ensure_undoable(prepared.action, prepared.diff)?;
                self.commit_diff(tenant, request.shop_id, &diff).await?;
                let mut row = NewExecution::new(
                    request.shop_id,
                    prepared.action.name,
                    prepared.action.risk,
                    actor_value,
                    "applied",
                    request.input.clone(),
                );
                row.diff = json!(diff);
                row.undo_payload = Some(diff.undo_payload(self.now()));
                row.reason = "policy:auto".to_string();
                let execution_id = self.store.append(tenant, row).await?;
                Ok(ActionOutcome::Applied { execution_id, diff })
            }
        }
    }

    /// The gate every route, MCP handler and Autopilot job uses when it performs its own domain
    /// write: policy decides, the refusal or approval is appended to `action_executions`, and an
    /// authorised change is logged as `applied` with its undo payload before the caller writes.
    pub async fn authorize_and_log(
        &self,
        tenant: TenantId,
        actor: &Actor,
        request: ActionRequest,
        evidence: &ActionEvidence,
    ) -> Result<ActionOutcome, ActionError> {
        let prepared = self.dry_run(tenant, actor, &request, evidence).await?;
        let actor_value = actor.as_log_value();
        if prepared.action.is_read {
            return Ok(ActionOutcome::ReadOnly {
                action_name: prepared.action.name.to_string(),
            });
        }

        match &prepared.decision {
            PolicyDecision::Forbid { limit } => {
                let mut row = NewExecution::new(
                    request.shop_id,
                    prepared.action.name,
                    prepared.action.risk,
                    actor_value,
                    "rejected",
                    request.input.clone(),
                );
                row.reason = limit.message();
                row.evidence = json!({ "hard_limit": limit.code() });
                let execution_id = self.store.append(tenant, row).await?;
                Ok(ActionOutcome::Forbidden {
                    execution_id: Some(execution_id),
                    limit: limit.clone(),
                })
            }
            PolicyDecision::Ask { reason } => {
                let mut row = NewExecution::new(
                    request.shop_id,
                    prepared.action.name,
                    prepared.action.risk,
                    actor_value,
                    "awaiting_approval",
                    request.input.clone(),
                );
                row.diff = json!(prepared.diff);
                row.reason = reason.as_str().to_string();
                row.evidence = json!({ "ask_reason": reason.as_str() });
                let execution_id = self.store.append(tenant, row).await?;
                Ok(ActionOutcome::AwaitingApproval {
                    execution_id,
                    reason: reason.clone(),
                    diff: prepared.diff,
                })
            }
            PolicyDecision::Auto => {
                let diff = prepared.diff.clone();
                let mut row = NewExecution::new(
                    request.shop_id,
                    prepared.action.name,
                    prepared.action.risk,
                    actor_value,
                    "applied",
                    request.input.clone(),
                );
                row.diff = json!(diff);
                row.undo_payload = (!diff.is_empty()).then(|| diff.undo_payload(self.now()));
                row.reason = "policy:auto".to_string();
                row.evidence = json!({ "executed_by": "caller" });
                let execution_id = self.store.append(tenant, row).await?;
                Ok(ActionOutcome::Applied { execution_id, diff })
            }
        }
    }

    /// Approves a request that policy sent to `awaiting_approval`, applying its stored diff.
    pub async fn approve(
        &self,
        tenant: TenantId,
        shop_id: i64,
        execution_id: i64,
    ) -> Result<ActionOutcome, ActionError> {
        let record = self
            .store
            .find(tenant, shop_id, execution_id)
            .await?
            .ok_or(ActionError::NotAwaitingApproval(execution_id))?;
        if record.state != "awaiting_approval" {
            return Err(ActionError::NotAwaitingApproval(execution_id));
        }
        let diff: ActionDiff = serde_json::from_value(record.diff.clone()).map_err(|error| {
            ActionError::Store(anyhow::Error::new(error).context("stored diff is not a diff"))
        })?;
        self.commit_diff(tenant, shop_id, &diff).await?;
        let advanced = self
            .store
            .advance_state(tenant, execution_id, record.state_version, "applied")
            .await?;
        if !advanced {
            return Err(ActionError::NotAwaitingApproval(execution_id));
        }
        let mut row = NewExecution::new(
            shop_id,
            record.action_name,
            RiskClass::from_db(&record.risk_class),
            "human:approval",
            "applied",
            record.input.clone(),
        );
        row.diff = json!(diff);
        row.undo_payload = Some(diff.undo_payload(self.now()));
        row.reason = "approved".to_string();
        row.evidence = json!({ "approved_execution_id": execution_id });
        let undo_id = self.store.append(tenant, row).await?;
        Ok(ActionOutcome::Applied {
            execution_id: undo_id,
            diff,
        })
    }

    /// Restores the state an earlier applied change replaced. Undo is mandatory for `low` and
    /// `medium` actions, and it appends a new row instead of rewriting history.
    pub async fn undo(
        &self,
        tenant: TenantId,
        actor: &Actor,
        shop_id: i64,
        execution_id: i64,
    ) -> Result<ActionOutcome, ActionError> {
        let record = self
            .store
            .find(tenant, shop_id, execution_id)
            .await?
            .ok_or(ActionError::UndoNotAvailable(execution_id))?;
        let payload = record
            .undo_payload
            .clone()
            .ok_or(ActionError::UndoNotAvailable(execution_id))?;
        if !matches!(record.state.as_str(), "applied" | "verifying" | "kept") {
            return Err(ActionError::NotUndoable(execution_id, record.state));
        }
        let changes = ActionDiff::from_undo_payload(&payload)
            .ok_or(ActionError::UndoNotAvailable(execution_id))?;

        for change in &changes {
            self.domain
                .write(
                    tenant,
                    shop_id,
                    &change.entity,
                    &change.entity_id,
                    &change.before,
                )
                .await
                .map_err(ActionError::Store)?;
        }
        let advanced = self
            .store
            .advance_state(tenant, execution_id, record.state_version, "undone")
            .await?;
        if !advanced {
            return Err(ActionError::NotUndoable(execution_id, record.state));
        }

        let mut row = NewExecution::new(
            shop_id,
            "undo_change",
            RiskClass::Low,
            actor.as_log_value(),
            "applied",
            json!({ "execution_id": execution_id }),
        );
        row.diff = json!(ActionDiff::new(
            format!("undo {}", record.action_name),
            changes.clone()
        ));
        row.undo_payload = Some(json!({ "changes": changes }));
        row.reason = "undo".to_string();
        row.evidence = json!({ "undone_execution_id": execution_id });
        let undo_id = self.store.append(tenant, row).await?;

        Ok(ActionOutcome::Applied {
            execution_id: undo_id,
            diff: ActionDiff::new(format!("undo {}", record.action_name), changes),
        })
    }

    /// The activity feed: recent changes for one shop.
    pub async fn activity(
        &self,
        tenant: TenantId,
        shop_id: i64,
        limit: u32,
    ) -> anyhow::Result<Vec<crate::store::ExecutionRecord>> {
        self.store.recent(tenant, shop_id, limit).await
    }

    fn ensure_undoable(
        &self,
        action: &'static ActionDefinition,
        diff: ActionDiff,
    ) -> Result<ActionDiff, ActionError> {
        if action.requires_undo() && diff.is_empty() {
            return Err(ActionError::UndoRequired(action.name.to_string()));
        }
        Ok(diff)
    }

    async fn commit_diff(
        &self,
        tenant: TenantId,
        shop_id: i64,
        diff: &ActionDiff,
    ) -> Result<(), ActionError> {
        for change in &diff.changes {
            self.domain
                .write(
                    tenant,
                    shop_id,
                    &change.entity,
                    &change.entity_id,
                    &change.after,
                )
                .await
                .map_err(ActionError::Store)?;
        }
        Ok(())
    }

    /// Builds the dry-run diff: the persisted `before` of every touched entity and the `after`
    /// the action asks for.
    async fn build_diff(
        &self,
        tenant: TenantId,
        request: &ActionRequest,
    ) -> Result<ActionDiff, ActionError> {
        let mut changes = Vec::new();
        for (entity, id) in request.targets() {
            let before = self
                .domain
                .read(tenant, request.shop_id, &entity, &id)
                .await
                .map_err(ActionError::Store)?
                .unwrap_or(Value::Null);
            let after = intended_after(&request.action_name, &request.input, &before);
            changes.push(DiffChange::new(entity, id, "state", before, after));
        }
        let mut diff = ActionDiff::new(
            format!("{} on shop {}", request.action_name, request.shop_id),
            changes,
        );
        diff.preview_url = Some(format!(
            "https://preview.merchant.example.eu/shop/{}?action={}",
            request.shop_id, request.action_name
        ));
        diff.expected_impact = Some(ExpectedImpact {
            metric: impact_metric(&request.action_name).to_string(),
            delta_bp: 150,
            confidence: Confidence::Low,
            modelled: true,
        });
        Ok(diff)
    }
}

fn impact_metric(action_name: &str) -> &'static str {
    match action_name {
        "publish" | "publish_campaign" | "set_placement_enabled" => "viewable_click_rate",
        "adjust_sponsor_budget" | "set_reserve_price" => "revenue_per_mille",
        _ => "click_rate",
    }
}

/// The intended persisted value for one entity, derived strictly from the request.
fn intended_after(action_name: &str, input: &Value, before: &Value) -> Value {
    let mut after = match before {
        Value::Object(map) => map.clone(),
        _ => serde_json::Map::new(),
    };
    match action_name {
        "pause" | "pause_line_item" => {
            after.insert("state".to_string(), Value::from("paused"));
        }
        "publish" | "publish_campaign" => {
            after.insert("state".to_string(), Value::from("live"));
        }
        "rollback_publish" => {
            after.insert("state".to_string(), Value::from("rolled_back"));
        }
        "set_placement_enabled" => {
            let enabled = input
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            after.insert("enabled".to_string(), Value::Bool(enabled));
        }
        "adjust_sponsor_budget" => {
            if let Some(budget) = input.get("budget_minor") {
                after.insert("budget_minor".to_string(), budget.clone());
            }
        }
        "set_reserve_price" => {
            if let Some(reserve) = input.get("reserve_price_minor") {
                after.insert("reserve_price_minor".to_string(), reserve.clone());
            }
        }
        _ => {
            for (key, value) in input.as_object().into_iter().flatten() {
                if key != "shop_id" {
                    after.insert(key.clone(), value.clone());
                }
            }
        }
    }
    Value::Object(after)
}
