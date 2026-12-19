//! MCP write tools: low-risk drafts plus the two-step `propose_publish` → `publish` confirmation
//! flow (`docs/AGENTIC.md` §6, `08b` §D).
//!
//! Three rules hold here and nowhere else:
//!
//! 1. Every write goes through [`sc_actions::ActionLayer`], so the policy engine decides and
//!    `action_executions` records the attempt. This crate never touches a shop itself.
//! 2. A `medium` change needs a single-use `confirmation_token` bound to the exact SHA-256 of the
//!    diff `propose_publish` returned. Missing, expired, replayed or stale tokens are refused.
//! 3. A `high`-risk action (money, sponsors, billing) is never executed through MCP at all: it
//!    becomes an owner approval, exactly as if a human had not asked.

use crate::auth::{required_scope_for_tool, TokenClaims};
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use rmcp::model::{Tool, ToolAnnotations};
use sc_actions::diff::hex_sha256;
use sc_actions::{
    ActionDiff, ActionEvidence, ActionLayer, ActionOutcome, ActionRegistry, ActionRequest, Actor,
    Clock, RiskClass, SystemClock,
};
use sc_core::TenantId;
use sc_db::begin_tenant_tx;
use serde_json::{json, Map, Value};
use sqlx::PgPool;
use std::sync::{Arc, Mutex};

/// The token lifetime `08b` §D requires: five minutes, single use.
pub const TOKEN_TTL_SECONDS: i64 = 300;

/// What `propose_publish` stores and hands back.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfirmationRequest {
    pub tenant_id: i64,
    pub shop_id: i64,
    pub action_name: String,
    pub client_id: String,
    pub request_input: Value,
    pub token_hash: String,
    pub diff_sha256: String,
    pub expires_at: DateTime<Utc>,
}

/// One stored `mcp_confirmation_tokens` row.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfirmationRecord {
    pub id: i64,
    pub tenant_id: i64,
    pub shop_id: i64,
    pub action_name: String,
    pub client_id: String,
    pub request_input: Value,
    pub token_hash: String,
    pub diff_sha256: String,
    pub expires_at: DateTime<Utc>,
    pub consumed_at: Option<DateTime<Utc>>,
}

impl ConfirmationRecord {
    fn is_expired(&self, now: DateTime<Utc>) -> bool {
        self.expires_at <= now
    }

    fn is_consumed(&self) -> bool {
        self.consumed_at.is_some()
    }
}

/// Storage for confirmation tokens. [`consume`](ConfirmationStore::consume) is the only way a
/// token can be spent, and it must be a compare-and-set so two concurrent `publish` calls cannot
/// both execute.
#[async_trait]
pub trait ConfirmationStore: Send + Sync {
    async fn issue(&self, request: ConfirmationRequest) -> anyhow::Result<i64>;

    async fn find(
        &self,
        tenant: TenantId,
        shop_id: i64,
        token_hash: &str,
    ) -> anyhow::Result<Option<ConfirmationRecord>>;

    /// Marks the token consumed when — and only when — it is unexpired, unconsumed and still bound
    /// to `diff_sha256`. `None` means the token was already spent or no longer matches.
    async fn consume(
        &self,
        tenant: TenantId,
        shop_id: i64,
        token_hash: &str,
        diff_sha256: &str,
        now: DateTime<Utc>,
    ) -> anyhow::Result<Option<ConfirmationRecord>>;
}

/// In-memory store: the whole MCP confirmation flow is testable without Postgres.
#[derive(Debug, Default)]
pub struct MemoryConfirmationStore {
    rows: Mutex<Vec<ConfirmationRecord>>,
    next_id: Mutex<i64>,
}

impl MemoryConfirmationStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.rows.lock().map(|rows| rows.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn record(&self, token_hash: &str) -> Option<ConfirmationRecord> {
        self.rows.lock().ok().and_then(|rows| {
            rows.iter()
                .find(|row| row.token_hash == token_hash)
                .cloned()
        })
    }

    /// Test helper: pretend the owner never confirmed, so the row ages past its TTL.
    pub fn expire(&self, token_hash: &str, at: DateTime<Utc>) {
        if let Ok(mut rows) = self.rows.lock() {
            for row in rows.iter_mut().filter(|row| row.token_hash == token_hash) {
                row.expires_at = at;
            }
        }
    }
}

#[async_trait]
impl ConfirmationStore for MemoryConfirmationStore {
    async fn issue(&self, request: ConfirmationRequest) -> anyhow::Result<i64> {
        let mut next = self
            .next_id
            .lock()
            .map_err(|_| anyhow::anyhow!("confirmation store lock is poisoned"))?;
        *next += 1;
        let id = *next;
        drop(next);
        let mut rows = self
            .rows
            .lock()
            .map_err(|_| anyhow::anyhow!("confirmation store lock is poisoned"))?;
        rows.push(ConfirmationRecord {
            id,
            tenant_id: request.tenant_id,
            shop_id: request.shop_id,
            action_name: request.action_name,
            client_id: request.client_id,
            request_input: request.request_input,
            token_hash: request.token_hash,
            diff_sha256: request.diff_sha256,
            expires_at: request.expires_at,
            consumed_at: None,
        });
        Ok(id)
    }

    async fn find(
        &self,
        tenant: TenantId,
        shop_id: i64,
        token_hash: &str,
    ) -> anyhow::Result<Option<ConfirmationRecord>> {
        let rows = self
            .rows
            .lock()
            .map_err(|_| anyhow::anyhow!("confirmation store lock is poisoned"))?;
        Ok(rows
            .iter()
            .find(|row| {
                row.tenant_id == tenant.as_i64()
                    && row.shop_id == shop_id
                    && row.token_hash == token_hash
            })
            .cloned())
    }

    async fn consume(
        &self,
        tenant: TenantId,
        shop_id: i64,
        token_hash: &str,
        diff_sha256: &str,
        now: DateTime<Utc>,
    ) -> anyhow::Result<Option<ConfirmationRecord>> {
        let mut rows = self
            .rows
            .lock()
            .map_err(|_| anyhow::anyhow!("confirmation store lock is poisoned"))?;
        let Some(row) = rows.iter_mut().find(|row| {
            row.tenant_id == tenant.as_i64()
                && row.shop_id == shop_id
                && row.token_hash == token_hash
                && row.diff_sha256 == diff_sha256
                && row.consumed_at.is_none()
                && row.expires_at > now
        }) else {
            return Ok(None);
        };
        row.consumed_at = Some(now);
        Ok(Some(row.clone()))
    }
}

/// Postgres-backed store over `mcp_confirmation_tokens` (FORCE ROW LEVEL SECURITY).
pub struct PostgresConfirmationStore {
    pool: PgPool,
}

impl PostgresConfirmationStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[derive(Debug, sqlx::FromRow)]
struct TokenRow {
    id: i64,
    tenant_id: i64,
    shop_id: i64,
    action_name: String,
    client_id: String,
    request_input: Value,
    token_hash: Vec<u8>,
    diff_sha256: Vec<u8>,
    expires_at: DateTime<Utc>,
    consumed_at: Option<DateTime<Utc>>,
}

impl TokenRow {
    fn into_record(self) -> ConfirmationRecord {
        ConfirmationRecord {
            id: self.id,
            tenant_id: self.tenant_id,
            shop_id: self.shop_id,
            action_name: self.action_name,
            client_id: self.client_id,
            request_input: self.request_input,
            token_hash: hex_encode(&self.token_hash),
            diff_sha256: hex_encode(&self.diff_sha256),
            expires_at: self.expires_at,
            consumed_at: self.consumed_at,
        }
    }
}

const FIND_TOKEN_SQL: &str =
    "SELECT id, tenant_id, shop_id, action_name, client_id, request_input, token_hash, \
            diff_sha256, expires_at, consumed_at
     FROM mcp_confirmation_tokens
     WHERE tenant_id = $1 AND shop_id = $2 AND token_hash = $3";

const CONSUME_TOKEN_SQL: &str = "UPDATE mcp_confirmation_tokens SET consumed_at = $6
     WHERE tenant_id = $1 AND shop_id = $2 AND token_hash = $3
       AND diff_sha256 = $4 AND consumed_at IS NULL AND expires_at > $5
     RETURNING id, tenant_id, shop_id, action_name, client_id, request_input, token_hash,
               diff_sha256, expires_at, consumed_at";

#[async_trait]
impl ConfirmationStore for PostgresConfirmationStore {
    async fn issue(&self, request: ConfirmationRequest) -> anyhow::Result<i64> {
        let tenant = TenantId(request.tenant_id);
        let mut tx = begin_tenant_tx(&self.pool, tenant).await?;
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO mcp_confirmation_tokens
                 (tenant_id, shop_id, token_hash, diff_sha256, action_name, request_input,
                  client_id, expires_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
             RETURNING id",
        )
        .bind(request.tenant_id)
        .bind(request.shop_id)
        .bind(hex_decode(&request.token_hash)?)
        .bind(hex_decode(&request.diff_sha256)?)
        .bind(&request.action_name)
        .bind(&request.request_input)
        .bind(&request.client_id)
        .bind(request.expires_at)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(id)
    }

    async fn find(
        &self,
        tenant: TenantId,
        shop_id: i64,
        token_hash: &str,
    ) -> anyhow::Result<Option<ConfirmationRecord>> {
        let hash = hex_decode(token_hash)?;
        let mut tx = begin_tenant_tx(&self.pool, tenant).await?;
        let row: Option<TokenRow> = sqlx::query_as(FIND_TOKEN_SQL)
            .bind(tenant.as_i64())
            .bind(shop_id)
            .bind(hash)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(row.map(TokenRow::into_record))
    }

    async fn consume(
        &self,
        tenant: TenantId,
        shop_id: i64,
        token_hash: &str,
        diff_sha256: &str,
        now: DateTime<Utc>,
    ) -> anyhow::Result<Option<ConfirmationRecord>> {
        let hash = hex_decode(token_hash)?;
        let expected = hex_decode(diff_sha256)?;
        let mut tx = begin_tenant_tx(&self.pool, tenant).await?;
        let row: Option<TokenRow> = sqlx::query_as(CONSUME_TOKEN_SQL)
            .bind(tenant.as_i64())
            .bind(shop_id)
            .bind(hash)
            .bind(expected)
            .bind(now)
            .bind(now)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(row.map(TokenRow::into_record))
    }
}

/// Why an MCP write was refused. Every variant carries a machine-readable code and an HTTP status
/// so the transport, the REST API and the tests agree on the answer.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum WriteError {
    #[error("unknown tool `{0}`")]
    UnknownTool(String),
    #[error("`{tool}` is a read-only tool; call it through the read path")]
    NotWriteTool { tool: String },
    #[error("`{tool}` requires `{scope}`")]
    MissingScope { tool: String, scope: &'static str },
    #[error("the token does not cover shop {shop_id}")]
    ShopNotGranted { shop_id: i64 },
    #[error("`{tool}` requires an integer `shop_id`")]
    MissingShopId { tool: String },
    #[error("`{tool}` needs an individual owner approval and can never be confirmed through MCP")]
    OwnerApprovalRequired { tool: String },
    #[error("`{tool}` requires a `confirmation_token` from `propose_publish`")]
    MissingToken { tool: String },
    #[error("the confirmation token is not valid for this shop")]
    UnknownToken,
    #[error("the confirmation token expired at {0}")]
    ExpiredToken(DateTime<Utc>),
    #[error("the confirmation token was already used")]
    TokenReplayed,
    #[error("the confirmation token was issued for `{issued}` and not `{requested}`")]
    TokenActionMismatch { issued: String, requested: String },
    #[error("the confirmation token was issued to a different OAuth client")]
    ConfirmationClientMismatch,
    #[error("the shop changed since `propose_publish`: the diff hash no longer matches")]
    DiffChanged,
    #[error("`{code}`: {message}")]
    Forbidden { code: String, message: String },
    #[error("the change was not applied: {0}")]
    Failed(String),
}

impl WriteError {
    /// Stable code for MCP error payloads, matching the REST API vocabulary.
    pub fn code(&self) -> &'static str {
        match self {
            Self::UnknownTool(_) => "tool.unknown",
            Self::NotWriteTool { .. } => "tool.read_only",
            Self::MissingScope { .. } => "tool.insufficient_scope",
            Self::ShopNotGranted { .. } => "tool.shop_not_granted",
            Self::MissingShopId { .. } => "tool.missing_shop_id",
            Self::OwnerApprovalRequired { .. } => "tool.owner_approval_required",
            Self::MissingToken { .. } => "confirmation.missing",
            Self::UnknownToken => "confirmation.unknown",
            Self::ExpiredToken(_) => "confirmation.expired",
            Self::TokenReplayed => "confirmation.replayed",
            Self::TokenActionMismatch { .. } => "confirmation.action_mismatch",
            Self::ConfirmationClientMismatch => "confirmation.client_mismatch",
            Self::DiffChanged => "confirmation.diff_changed",
            Self::Forbidden { .. } => "policy.forbidden",
            Self::Failed(_) => "tool.failed",
        }
    }

    pub fn status(&self) -> u16 {
        match self {
            Self::UnknownTool(_) | Self::NotWriteTool { .. } | Self::MissingShopId { .. } => 400,
            Self::Failed(_) => 500,
            _ => 403,
        }
    }

    pub fn fix(&self) -> Option<&'static str> {
        match self {
            Self::MissingToken { .. } => {
                Some("call `propose_publish` and pass the `confirmation_token` it returns")
            }
            Self::DiffChanged => {
                Some("call `propose_publish` again and confirm the diff you just saw")
            }
            Self::TokenReplayed => Some("call `propose_publish` for a new single-use token"),
            Self::ConfirmationClientMismatch => {
                Some("call `propose_publish` from this client to get its own token")
            }
            Self::OwnerApprovalRequired { .. } => {
                Some("ask the shop owner to approve this in the dashboard")
            }
            Self::MissingScope { .. } => Some("request the scope this tool needs for the client"),
            _ => None,
        }
    }

    /// The payload returned to the MCP client: a code, a message and a `fix` hint.
    pub fn payload(&self) -> Value {
        json!({
            "error": self.code(),
            "message": self.to_string(),
            "status": self.status(),
            "fix": self.fix(),
        })
    }
}

/// The write tools an MCP client sees, generated from the same registry as the REST API.
pub fn write_tools() -> Vec<Tool> {
    ActionRegistry::write_actions()
        .map(|action| {
            let mut tool = Tool::new(
                action.name,
                format!(
                    "{} [risk: {}; needs a confirmation_token: {}]",
                    action.description,
                    action.risk.as_str(),
                    action.risk == RiskClass::Medium
                ),
                object_schema((action.schema)()),
            );
            tool.annotations = Some(ToolAnnotations::from_raw(
                Some(action.name.replace('_', " ")),
                Some(false),
                Some(action.risk != RiskClass::Low),
                Some(action.idempotent),
                Some(false),
            ));
            tool
        })
        .collect()
}

fn object_schema(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// Everything a write tool needs: the action layer, the token store and a clock.
#[derive(Clone)]
pub struct McpWriteService {
    layer: ActionLayer,
    confirmations: Arc<dyn ConfirmationStore>,
    clock: Arc<dyn Clock>,
    token_ttl_seconds: i64,
}

impl McpWriteService {
    pub fn new(layer: ActionLayer, confirmations: Arc<dyn ConfirmationStore>) -> Self {
        Self {
            layer,
            confirmations,
            clock: Arc::new(SystemClock),
            token_ttl_seconds: TOKEN_TTL_SECONDS,
        }
    }

    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Tests use short or already-expired tokens; production keeps the five-minute default.
    pub fn with_token_ttl_seconds(mut self, seconds: i64) -> Self {
        self.token_ttl_seconds = seconds;
        self
    }

    pub fn layer(&self) -> &ActionLayer {
        &self.layer
    }

    fn now(&self) -> DateTime<Utc> {
        self.clock.now()
    }

    fn actor(claims: &TokenClaims) -> Actor {
        Actor::Mcp {
            client: claims.client_id.clone(),
        }
    }

    /// Step one: compute the exact diff `publish` would apply, and issue a single-use token bound
    /// to its SHA-256. Nothing about the shop changes here.
    pub async fn propose_publish(
        &self,
        claims: &TokenClaims,
        arguments: &Value,
    ) -> Result<Value, WriteError> {
        let tool = "propose_publish";
        let definition =
            ActionRegistry::get(tool).ok_or_else(|| WriteError::UnknownTool(tool.to_string()))?;
        self.authorize(claims, definition.name)?;
        let shop_id = shop_id_of(tool, arguments)?;
        ensure_shop_grant(claims, shop_id)?;

        let request = ActionRequest::new(shop_id, "publish", publish_input(arguments));
        let evidence = ActionEvidence::default();
        let prepared = self
            .layer
            .dry_run(
                TenantId(claims.tenant_id),
                &Self::actor(claims),
                &request,
                &evidence,
            )
            .await
            .map_err(|error| WriteError::Failed(error.to_string()))?;
        if let sc_actions::PolicyDecision::Forbid { limit } = &prepared.decision {
            return Err(WriteError::Forbidden {
                code: limit.code().to_string(),
                message: limit.message(),
            });
        }

        let diff_sha256 = prepared
            .diff
            .sha256_hex()
            .map_err(|error| WriteError::Failed(error.to_string()))?;
        let token = new_confirmation_token();
        let token_hash = hex_sha256(token.as_bytes());
        let expires_at = self.now() + Duration::seconds(self.token_ttl_seconds);

        self.confirmations
            .issue(ConfirmationRequest {
                tenant_id: claims.tenant_id,
                shop_id,
                action_name: "publish".to_string(),
                client_id: claims.client_id.clone(),
                request_input: request.input.clone(),
                token_hash: token_hash.clone(),
                diff_sha256: diff_sha256.clone(),
                expires_at,
            })
            .await
            .map_err(|error| WriteError::Failed(error.to_string()))?;

        Ok(json!({
            "action": "publish",
            "shop_id": shop_id,
            "diff": prepared.diff,
            "diff_sha256": diff_sha256,
            "preview_url": prepared.diff.preview_url,
            "confirmation_token": token,
            "expires_at": expires_at,
            "token_hash": token_hash,
        }))
    }

    /// Any write tool. `low` risk applies through the policy engine straight away; `medium` needs a
    /// confirmed token; `high` never executes here.
    pub async fn call(
        &self,
        claims: &TokenClaims,
        tool: &str,
        arguments: &Value,
    ) -> Result<Value, WriteError> {
        let definition =
            ActionRegistry::get(tool).ok_or_else(|| WriteError::UnknownTool(tool.to_string()))?;
        if definition.is_read {
            return Err(WriteError::NotWriteTool {
                tool: tool.to_string(),
            });
        }
        self.authorize(claims, tool)?;
        let shop_id = shop_id_of(tool, arguments)?;
        ensure_shop_grant(claims, shop_id)?;

        if definition.risk == RiskClass::High {
            return Err(WriteError::OwnerApprovalRequired {
                tool: tool.to_string(),
            });
        }

        let request = ActionRequest::new(shop_id, tool, publish_input(arguments));
        if definition.risk == RiskClass::Low {
            let outcome = self
                .layer
                .execute(
                    TenantId(claims.tenant_id),
                    &Self::actor(claims),
                    request,
                    &ActionEvidence::default(),
                )
                .await
                .map_err(|error| WriteError::Failed(error.to_string()))?;
            return outcome_payload(outcome);
        }

        self.confirmed_call(claims, tool, arguments, request).await
    }

    async fn confirmed_call(
        &self,
        claims: &TokenClaims,
        tool: &str,
        arguments: &Value,
        request: ActionRequest,
    ) -> Result<Value, WriteError> {
        let tenant = TenantId(claims.tenant_id);
        let token = arguments
            .get("confirmation_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .ok_or_else(|| WriteError::MissingToken {
                tool: tool.to_string(),
            })?;
        let token_hash = hex_sha256(token.as_bytes());
        let now = self.now();

        let record = self
            .confirmations
            .find(tenant, request.shop_id, &token_hash)
            .await
            .map_err(|error| WriteError::Failed(error.to_string()))?
            .ok_or(WriteError::UnknownToken)?;
        if record.client_id != claims.client_id {
            return Err(WriteError::ConfirmationClientMismatch);
        }
        if record.is_consumed() {
            return Err(WriteError::TokenReplayed);
        }
        if record.is_expired(now) {
            return Err(WriteError::ExpiredToken(record.expires_at));
        }
        if record.action_name != tool {
            return Err(WriteError::TokenActionMismatch {
                issued: record.action_name,
                requested: tool.to_string(),
            });
        }
        if request.input != record.request_input {
            return Err(WriteError::DiffChanged);
        }

        let evidence = ActionEvidence::default();
        let prepared = self
            .layer
            .dry_run(tenant, &Self::actor(claims), &request, &evidence)
            .await
            .map_err(|error| WriteError::Failed(error.to_string()))?;
        if let sc_actions::PolicyDecision::Forbid { limit } = &prepared.decision {
            return Err(WriteError::Forbidden {
                code: limit.code().to_string(),
                message: limit.message(),
            });
        }
        let current = current_diff_sha256(&prepared.diff)?;
        if current != record.diff_sha256 {
            return Err(WriteError::DiffChanged);
        }

        let consumed = self
            .confirmations
            .consume(tenant, request.shop_id, &token_hash, &current, now)
            .await
            .map_err(|error| WriteError::Failed(error.to_string()))?;
        if consumed.is_none() {
            return Err(WriteError::TokenReplayed);
        }

        let outcome = self
            .layer
            .execute_confirmed(tenant, &Self::actor(claims), request, &evidence)
            .await
            .map_err(|error| WriteError::Failed(error.to_string()))?;
        let mut payload = outcome_payload(outcome)?;
        if let Some(object) = payload.as_object_mut() {
            object.insert("diff_sha256".to_string(), Value::from(current));
            object.insert("token_consumed".to_string(), Value::Bool(true));
        }
        Ok(payload)
    }

    fn authorize(&self, claims: &TokenClaims, tool: &str) -> Result<(), WriteError> {
        let scope = required_scope_for_tool(tool).ok_or_else(|| WriteError::NotWriteTool {
            tool: tool.to_string(),
        })?;
        if !claims.scopes.contains(scope) {
            return Err(WriteError::MissingScope {
                tool: tool.to_string(),
                scope: scope.as_str(),
            });
        }
        Ok(())
    }
}

fn current_diff_sha256(diff: &ActionDiff) -> Result<String, WriteError> {
    diff.sha256_hex()
        .map_err(|error| WriteError::Failed(error.to_string()))
}

fn ensure_shop_grant(claims: &TokenClaims, shop_id: i64) -> Result<(), WriteError> {
    if !claims.covers_shop(shop_id) {
        return Err(WriteError::ShopNotGranted { shop_id });
    }
    Ok(())
}

fn shop_id_of(tool: &str, arguments: &Value) -> Result<i64, WriteError> {
    let shop_id = arguments
        .get("shop_id")
        .and_then(Value::as_i64)
        .ok_or_else(|| WriteError::MissingShopId {
            tool: tool.to_string(),
        })?;
    Ok(shop_id)
}

/// The action input: the caller's arguments minus the token, which is transport detail and never
/// part of the diff.
fn publish_input(arguments: &Value) -> Value {
    match arguments {
        Value::Object(map) => {
            let mut input = map.clone();
            input.remove("confirmation_token");
            Value::Object(input)
        }
        other => other.clone(),
    }
}

fn outcome_payload(outcome: ActionOutcome) -> Result<Value, WriteError> {
    match outcome {
        ActionOutcome::Applied { execution_id, diff } => Ok(json!({
            "state": "applied",
            "execution_id": execution_id,
            "diff": diff,
        })),
        ActionOutcome::AwaitingApproval {
            execution_id,
            reason,
            diff,
        } => Ok(json!({
            "state": "awaiting_approval",
            "execution_id": execution_id,
            "reason": reason.as_str(),
            "diff": diff,
        })),
        ActionOutcome::Forbidden {
            execution_id,
            limit,
        } => Err(WriteError::Forbidden {
            code: format!("{} (execution {execution_id:?})", limit.code()),
            message: limit.message(),
        }),
        ActionOutcome::ReadOnly { action_name } => {
            Err(WriteError::NotWriteTool { tool: action_name })
        }
    }
}

/// 244 bits of entropy from two v4 UUIDs: unguessable, URL-safe and dependency free.
fn new_confirmation_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn hex_decode(hex: &str) -> Result<Vec<u8>, WriteError> {
    if !hex.len().is_multiple_of(2) {
        return Err(WriteError::UnknownToken);
    }
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    let chars: Vec<char> = hex.chars().collect();
    for pair in chars.chunks(2) {
        let high = pair[0].to_digit(16).ok_or(WriteError::UnknownToken)?;
        let low = pair[1].to_digit(16).ok_or(WriteError::UnknownToken)?;
        bytes.push((high * 16 + low) as u8);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::ScopeSet;
    use crate::Scope;
    use chrono::TimeZone;
    use sc_actions::{FixedClock, MemoryActionStore, MemoryDomainStore};
    use serde_json::json;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2027, 5, 4, 9, 0, 0)
            .single()
            .expect("valid timestamp")
    }

    fn claims(scopes: Vec<Scope>, shop_ids: Vec<i64>) -> TokenClaims {
        TokenClaims {
            client_id: "cl_1".to_string(),
            client_name: "Claude".to_string(),
            issuer: "https://auth.merchant.example.eu".to_string(),
            scopes: ScopeSet::of(scopes),
            expires_at: now() + Duration::hours(1),
            tenant_id: 3,
            shop_ids,
        }
    }

    fn service(at: DateTime<Utc>) -> (McpWriteService, Arc<MemoryConfirmationStore>) {
        let store = Arc::new(MemoryActionStore::new(at));
        let domain = Arc::new(MemoryDomainStore::new());
        domain.seed("campaign", "cmp_21", json!({ "state": "draft" }));
        let layer = ActionLayer::new(
            Arc::clone(&store) as Arc<dyn sc_actions::ActionStore>,
            Arc::clone(&domain) as Arc<dyn sc_actions::DomainStore>,
            Arc::new(FixedClock(at)),
        );
        let confirmations = Arc::new(MemoryConfirmationStore::new());
        let service = McpWriteService::new(
            layer,
            Arc::clone(&confirmations) as Arc<dyn ConfirmationStore>,
        )
        .with_clock(Arc::new(FixedClock(at)));
        (service, confirmations)
    }

    #[tokio::test]
    async fn propose_publish_returns_a_diff_and_a_hashed_token() {
        let (service, confirmations) = service(now());
        let claims = claims(
            vec![Scope::CampaignsRead, Scope::CampaignsWriteDraft],
            vec![5],
        );
        let value = service
            .propose_publish(&claims, &json!({ "shop_id": 5, "campaign_id": 21 }))
            .await
            .expect("proposal");

        let token = value["confirmation_token"].as_str().expect("token");
        assert!(token.len() >= 32);
        assert_eq!(
            value["preview_url"],
            json!("https://preview.merchant.example.eu/shop/5?action=publish")
        );
        assert_eq!(value["diff"]["changes"][0]["after"]["state"], json!("live"));
        assert_eq!(confirmations.len(), 1);

        let record = confirmations
            .record(value["token_hash"].as_str().expect("hash"))
            .expect("stored row");
        assert_ne!(record.token_hash, token, "the raw token is never stored");
        assert_eq!(record.token_hash, hex_sha256(token.as_bytes()));
        assert_eq!(record.diff_sha256, value["diff_sha256"]);
        assert_eq!(record.client_id, "cl_1");
        assert_eq!(
            record.expires_at,
            now() + Duration::seconds(TOKEN_TTL_SECONDS)
        );
    }

    #[tokio::test]
    async fn a_valid_token_publishes_exactly_once() {
        let (service, _confirmations) = service(now());
        let publish_claims = claims(vec![Scope::CampaignsPublish], vec![5]);
        let proposal = service
            .propose_publish(
                &claims(
                    vec![Scope::CampaignsRead, Scope::CampaignsWriteDraft],
                    vec![5],
                ),
                &json!({ "shop_id": 5, "campaign_id": 21 }),
            )
            .await
            .expect("proposal");
        let token = proposal["confirmation_token"].as_str().expect("token");

        let applied = service
            .call(
                &publish_claims,
                "publish",
                &json!({ "shop_id": 5, "campaign_id": 21, "confirmation_token": token }),
            )
            .await
            .expect("publish");
        assert_eq!(applied["state"], json!("applied"));
        assert_eq!(applied["token_consumed"], json!(true));
        assert_eq!(applied["diff_sha256"], proposal["diff_sha256"]);

        let replay = service
            .call(
                &publish_claims,
                "publish",
                &json!({ "shop_id": 5, "campaign_id": 21, "confirmation_token": token }),
            )
            .await
            .expect_err("a token is single use");
        assert_eq!(replay, WriteError::TokenReplayed);
        assert_eq!(replay.status(), 403);
    }

    #[tokio::test]
    async fn a_publish_without_a_token_is_refused() {
        let (service, _confirmations) = service(now());
        let error = service
            .call(
                &claims(vec![Scope::CampaignsPublish], vec![5]),
                "publish",
                &json!({ "shop_id": 5, "campaign_id": 21 }),
            )
            .await
            .expect_err("no token");
        assert!(matches!(error, WriteError::MissingToken { .. }));
        assert_eq!(error.status(), 403);
        assert!(error.fix().is_some());
    }

    #[tokio::test]
    async fn an_expired_token_is_refused() {
        let (service, confirmations) = service(now());
        let proposal = service
            .propose_publish(
                &claims(
                    vec![Scope::CampaignsRead, Scope::CampaignsWriteDraft],
                    vec![5],
                ),
                &json!({ "shop_id": 5, "campaign_id": 21 }),
            )
            .await
            .expect("proposal");
        let token = proposal["confirmation_token"].as_str().expect("token");
        confirmations.expire(
            proposal["token_hash"].as_str().expect("hash"),
            now() - Duration::seconds(1),
        );

        let error = service
            .call(
                &claims(vec![Scope::CampaignsPublish], vec![5]),
                "publish",
                &json!({ "shop_id": 5, "campaign_id": 21, "confirmation_token": token }),
            )
            .await
            .expect_err("expired");
        assert!(matches!(error, WriteError::ExpiredToken(_)));
        assert_eq!(error.status(), 403);
    }

    #[tokio::test]
    async fn an_unknown_token_is_refused() {
        let (service, _confirmations) = service(now());
        let error = service
            .call(
                &claims(vec![Scope::CampaignsPublish], vec![5]),
                "publish",
                &json!({ "shop_id": 5, "campaign_id": 21, "confirmation_token": "deadbeef" }),
            )
            .await
            .expect_err("unknown");
        assert_eq!(error, WriteError::UnknownToken);
        assert_eq!(error.status(), 403);
    }

    #[tokio::test]
    async fn a_draft_modified_after_the_proposal_is_refused() {
        let at = now();
        let store = Arc::new(MemoryActionStore::new(at));
        let domain = Arc::new(MemoryDomainStore::new());
        domain.seed("campaign", "cmp_21", json!({ "state": "draft" }));
        let layer = ActionLayer::new(
            Arc::clone(&store) as Arc<dyn sc_actions::ActionStore>,
            Arc::clone(&domain) as Arc<dyn sc_actions::DomainStore>,
            Arc::new(FixedClock(at)),
        );
        let service = McpWriteService::new(layer, Arc::new(MemoryConfirmationStore::new()))
            .with_clock(Arc::new(FixedClock(at)));

        let proposal = service
            .propose_publish(
                &claims(
                    vec![Scope::CampaignsRead, Scope::CampaignsWriteDraft],
                    vec![5],
                ),
                &json!({ "shop_id": 5, "campaign_id": 21 }),
            )
            .await
            .expect("proposal");
        let token = proposal["confirmation_token"].as_str().expect("token");

        domain.seed(
            "campaign",
            "cmp_21",
            json!({ "state": "draft", "name": "changed meanwhile" }),
        );

        let error = service
            .call(
                &claims(vec![Scope::CampaignsPublish], vec![5]),
                "publish",
                &json!({ "shop_id": 5, "campaign_id": 21, "confirmation_token": token }),
            )
            .await
            .expect_err("the diff moved");
        assert_eq!(error, WriteError::DiffChanged);
        assert_eq!(error.status(), 403);
    }

    #[tokio::test]
    async fn a_token_issued_for_one_action_cannot_publish_another() {
        let (service, _confirmations) = service(now());
        let proposal = service
            .propose_publish(
                &claims(
                    vec![Scope::CampaignsRead, Scope::CampaignsWriteDraft],
                    vec![5],
                ),
                &json!({ "shop_id": 5, "campaign_id": 21 }),
            )
            .await
            .expect("proposal");
        let token = proposal["confirmation_token"].as_str().expect("token");

        let error = service
            .call(
                &claims(vec![Scope::CampaignsPublish, Scope::SettingsWrite], vec![5]),
                "set_placement_enabled",
                &json!({ "shop_id": 5, "placement_id": 7, "enabled": false, "confirmation_token": token }),
            )
            .await
            .expect_err("wrong action");
        assert!(matches!(error, WriteError::TokenActionMismatch { .. }));
        assert_eq!(error.status(), 403);
    }

    #[tokio::test]
    async fn a_confirmation_token_is_bound_to_the_client_that_proposed_it() {
        let (service, confirmations) = service(now());
        let proposal = service
            .propose_publish(
                &claims(vec![Scope::CampaignsWriteDraft], vec![5]),
                &json!({ "shop_id": 5, "campaign_id": 21 }),
            )
            .await
            .expect("proposal");
        let token = proposal["confirmation_token"].as_str().expect("token");

        let mut other_client = claims(vec![Scope::CampaignsPublish], vec![5]);
        other_client.client_id = "cl_2".to_string();
        let error = service
            .call(
                &other_client,
                "publish",
                &json!({ "shop_id": 5, "campaign_id": 21, "confirmation_token": token }),
            )
            .await
            .expect_err("another OAuth client's token");
        assert_eq!(error, WriteError::ConfirmationClientMismatch);
        assert_eq!(error.status(), 403);

        let record = confirmations
            .record(proposal["token_hash"].as_str().expect("hash"))
            .expect("stored row");
        assert!(
            record.consumed_at.is_none(),
            "a mismatched client never consumes the token"
        );

        let applied = service
            .call(
                &claims(vec![Scope::CampaignsPublish], vec![5]),
                "publish",
                &json!({ "shop_id": 5, "campaign_id": 21, "confirmation_token": token }),
            )
            .await
            .expect("the proposing client can still publish");
        assert_eq!(applied["state"], json!("applied"));
    }

    #[tokio::test]
    async fn a_high_risk_action_never_self_approves_through_mcp() {
        let (service, confirmations) = service(now());
        let claims = claims(vec![Scope::SponsorsWrite, Scope::CampaignsPublish], vec![5]);
        for tool in ["adjust_sponsor_budget", "set_reserve_price"] {
            let error = service
                .call(
                    &claims,
                    tool,
                    &json!({
                        "shop_id": 5,
                        "campaign_id": 21,
                        "budget_minor": 50_000,
                        "reserve_price_minor": 300,
                        "confirmation_token": "irrelevant"
                    }),
                )
                .await
                .expect_err("high risk never executes from MCP");
            assert_eq!(
                error,
                WriteError::OwnerApprovalRequired {
                    tool: tool.to_string()
                }
            );
            assert_eq!(error.status(), 403);
        }
        assert!(
            confirmations.is_empty(),
            "a high-risk action never even minted a token"
        );
        let applied = service
            .layer()
            .activity(TenantId(3), 5, 10)
            .await
            .expect("activity");
        assert!(
            applied.is_empty(),
            "a high-risk MCP call writes no execution row"
        );
    }

    #[tokio::test]
    async fn a_low_risk_draft_applies_through_the_policy_engine() {
        let (service, _confirmations) = service(now());
        let value = service
            .call(
                &claims(vec![Scope::CampaignsWriteDraft], vec![5]),
                "create_campaign_draft",
                &json!({ "shop_id": 5, "name": "Spring teaser", "budget_minor": 1000 }),
            )
            .await
            .expect("draft");
        assert_eq!(value["state"], json!("applied"));
        let activity = service
            .layer()
            .activity(TenantId(3), 5, 10)
            .await
            .expect("activity");
        assert_eq!(activity.len(), 1);
        assert_eq!(activity[0].action_name, "create_campaign_draft");
        assert_eq!(activity[0].actor, "mcp:cl_1");
    }

    #[tokio::test]
    async fn scope_and_shop_grants_are_enforced() {
        let (service, _confirmations) = service(now());
        let error = service
            .call(
                &claims(vec![Scope::CampaignsRead], vec![5]),
                "create_campaign_draft",
                &json!({ "shop_id": 5, "name": "x" }),
            )
            .await
            .expect_err("draft needs campaigns:write:draft");
        assert!(matches!(error, WriteError::MissingScope { .. }));

        let error = service
            .call(
                &claims(vec![Scope::CampaignsWriteDraft], vec![5]),
                "create_campaign_draft",
                &json!({ "shop_id": 6, "name": "x" }),
            )
            .await
            .expect_err("shop 6 is not granted to this client");
        assert_eq!(error, WriteError::ShopNotGranted { shop_id: 6 });

        let error = service
            .call(
                &claims(vec![Scope::CampaignsWriteDraft], vec![5]),
                "get_shop_overview",
                &json!({ "shop_id": 5 }),
            )
            .await
            .expect_err("read tools stay on the read path");
        assert!(matches!(error, WriteError::NotWriteTool { .. }));
    }

    #[test]
    fn the_write_tool_list_matches_the_registry_and_is_never_read_only() {
        let tools = write_tools();
        let names: Vec<String> = tools.iter().map(|tool| tool.name.to_string()).collect();
        assert_eq!(
            names,
            ActionRegistry::write_actions()
                .map(|a| a.name)
                .collect::<Vec<_>>()
        );
        for tool in &tools {
            let annotations = tool.annotations.as_ref().expect("annotations");
            assert_eq!(annotations.read_only_hint, Some(false));
            assert!(required_scope_for_tool(&tool.name).is_some());
        }
        assert!(names.contains(&"publish".to_string()));
        assert!(
            !names.contains(&"propose_publish".to_string()),
            "propose_publish is the read-only half of the flow"
        );
    }

    #[test]
    fn hex_round_trips_and_rejects_garbage() {
        assert_eq!(hex_encode(&[0x00, 0xff, 0x10]), "00ff10");
        assert_eq!(
            hex_decode("00ff10").expect("decode"),
            vec![0x00, 0xff, 0x10]
        );
        assert!(hex_decode("abc").is_err());
        assert!(hex_decode("zz").is_err());
    }
}
