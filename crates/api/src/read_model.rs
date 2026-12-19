//! The production read model behind the Advisor and the MCP server.
//!
//! It reads Postgres for catalog, campaigns, placements and the change log, and ClickHouse through
//! the dashboard's semantic layer for reports, so an MCP client and the dashboard always see the
//! same numbers (`docs/AGENTIC.md` §5, §6).

use async_trait::async_trait;
use clickhouse::Client;
use sc_actions::read::{metric_catalogue, ReadDataSource, ReadToolError};
use sc_actions::ActionRegistry;
pub use sc_actions::PostgresDomainStore as PgDomainStore;
use sc_core::TenantId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;

#[derive(Clone)]
pub struct ApiReadDataSource {
    pool: PgPool,
    ch: Client,
}

impl ApiReadDataSource {
    pub fn new(pool: PgPool, ch: Client) -> Self {
        Self { pool, ch }
    }

    /// Every tool call is scoped to a shop this tenant really owns, and the shop's own timezone
    /// decides which local day a report covers (`AGENTS.md` §4).
    async fn require_shop_meta(&self, tenant: TenantId, shop_id: i64) -> anyhow::Result<String> {
        let mut tx = sc_db::begin_tenant_tx(&self.pool, tenant).await?;
        let time_zone: Option<String> =
            sqlx::query_scalar("SELECT time_zone FROM shops WHERE tenant_id = $1 AND id = $2")
                .bind(tenant.as_i64())
                .bind(shop_id)
                .fetch_optional(&mut *tx)
                .await?;
        tx.commit().await?;
        time_zone.ok_or_else(|| anyhow::anyhow!("shop {shop_id} not found"))
    }

    async fn overview(&self, tenant: TenantId, shop_id: i64) -> anyhow::Result<Value> {
        self.require_shop_meta(tenant, shop_id).await?;
        let mut tx = sc_db::begin_tenant_tx(&self.pool, tenant).await?;
        let placements: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM placements WHERE tenant_id = $1 AND shop_id = $2 AND active",
        )
        .bind(tenant.as_i64())
        .bind(shop_id)
        .fetch_one(&mut *tx)
        .await?;
        let campaigns: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM campaigns WHERE tenant_id = $1 AND shop_id = $2",
        )
        .bind(tenant.as_i64())
        .bind(shop_id)
        .fetch_one(&mut *tx)
        .await?;
        let products: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM products WHERE tenant_id = $1 AND shop_id = $2 AND in_stock",
        )
        .bind(tenant.as_i64())
        .bind(shop_id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;

        Ok(json!({
            "shop_id": shop_id,
            "active_placements": placements,
            "campaigns": campaigns,
            "in_stock_products": products,
        }))
    }

    async fn report(&self, tenant: TenantId, shop_id: i64, args: &Value) -> anyhow::Result<Value> {
        let time_zone = self.require_shop_meta(tenant, shop_id).await?;
        let metrics: Vec<String> = args
            .get("metrics")
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_else(|| vec!["renders".to_string(), "clicks".to_string()]);
        let query = sc_analytics::compiler::ReportQuery {
            metrics,
            dimensions: Vec::new(),
            filters: vec![sc_analytics::compiler::ReportFilter {
                dimension: "shop_id".to_string(),
                op: sc_analytics::compiler::FilterOp::Eq,
                values: vec![shop_id.to_string()],
            }],
            from: chrono::Utc::now() - chrono::Duration::days(7),
            to: chrono::Utc::now(),
            time_zone,
            exclude_ivt: true,
            limit: 1_000,
            comparison: None,
        };
        let report = sc_analytics::reports::run_report_json(&self.ch, tenant, &query).await?;
        Ok(json!({
            "shop_id": shop_id,
            "columns": report.columns,
            "rows": report.rows,
            "period": "last_7_days",
            "exclude_ivt": true,
        }))
    }

    async fn placements(&self, tenant: TenantId, shop_id: i64) -> anyhow::Result<Value> {
        self.require_shop_meta(tenant, shop_id).await?;
        let mut tx = sc_db::begin_tenant_tx(&self.pool, tenant).await?;
        let rows: Vec<(i64, String, Value, bool)> = sqlx::query_as(
            "SELECT id, format, page_types, active FROM placements
             WHERE tenant_id = $1 AND shop_id = $2 ORDER BY id",
        )
        .bind(tenant.as_i64())
        .bind(shop_id)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let placements: Vec<Value> = rows
            .into_iter()
            .map(|(id, format, page_types, active)| {
                json!({ "id": id, "format": format, "page_types": page_types, "active": active })
            })
            .collect();
        Ok(json!({ "shop_id": shop_id, "placements": placements }))
    }

    async fn campaigns(&self, tenant: TenantId, shop_id: i64) -> anyhow::Result<Value> {
        self.require_shop_meta(tenant, shop_id).await?;
        let mut tx = sc_db::begin_tenant_tx(&self.pool, tenant).await?;
        let rows: Vec<(i64, String, String, String, String, i64)> = sqlx::query_as(
            "SELECT id, name, kind, pricing_model, state, budget_minor FROM campaigns
             WHERE tenant_id = $1 AND shop_id = $2 ORDER BY id",
        )
        .bind(tenant.as_i64())
        .bind(shop_id)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let campaigns: Vec<Value> = rows
            .into_iter()
            .map(|(id, name, kind, pricing_model, state, budget_minor)| {
                json!({
                    "id": id,
                    "name": name,
                    "kind": kind,
                    "pricing_model": pricing_model,
                    "state": state,
                    "budget_minor": budget_minor,
                })
            })
            .collect();
        Ok(json!({ "shop_id": shop_id, "campaigns": campaigns }))
    }

    async fn campaign(
        &self,
        tenant: TenantId,
        shop_id: i64,
        campaign_id: i64,
    ) -> anyhow::Result<Value> {
        self.require_shop_meta(tenant, shop_id).await?;
        let mut tx = sc_db::begin_tenant_tx(&self.pool, tenant).await?;
        let campaign: Option<(i64, String, String, String)> = sqlx::query_as(
            "SELECT id, name, kind, state FROM campaigns
             WHERE tenant_id = $1 AND shop_id = $2 AND id = $3",
        )
        .bind(tenant.as_i64())
        .bind(shop_id)
        .bind(campaign_id)
        .fetch_optional(&mut *tx)
        .await?;
        let line_items: Vec<(i64, i64, i16, String, i32)> = sqlx::query_as(
            "SELECT id, placement_id, tier, state, weight FROM line_items
             WHERE tenant_id = $1 AND campaign_id = $2 ORDER BY id",
        )
        .bind(tenant.as_i64())
        .bind(campaign_id)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let Some((id, name, kind, state)) = campaign else {
            return Ok(json!({ "shop_id": shop_id, "campaign": Value::Null }));
        };
        let line_items: Vec<Value> = line_items
            .into_iter()
            .map(|(id, placement_id, tier, state, weight)| {
                json!({
                    "id": id,
                    "placement_id": placement_id,
                    "tier": tier,
                    "state": state,
                    "weight": weight,
                })
            })
            .collect();
        Ok(json!({
            "shop_id": shop_id,
            "campaign": { "id": id, "name": name, "kind": kind, "state": state },
            "line_items": line_items,
        }))
    }

    async fn catalog(&self, tenant: TenantId, shop_id: i64, args: &Value) -> anyhow::Result<Value> {
        self.require_shop_meta(tenant, shop_id).await?;
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let limit = args
            .get("limit")
            .and_then(Value::as_i64)
            .unwrap_or(20)
            .clamp(1, 50);
        let mut tx = sc_db::begin_tenant_tx(&self.pool, tenant).await?;
        let rows: Vec<(String, String, i64, Option<i64>, bool)> = sqlx::query_as(
            "SELECT ext_id, title, price_minor, was_price_minor, in_stock FROM products
             WHERE tenant_id = $1 AND shop_id = $2 AND title ILIKE '%' || $3 || '%' ESCAPE '\\'
             ORDER BY title LIMIT $4",
        )
        .bind(tenant.as_i64())
        .bind(shop_id)
        .bind(escape_like_pattern(&query))
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let products: Vec<Value> = rows
            .into_iter()
            .map(|(ext_id, title, price_minor, was_price_minor, in_stock)| {
                json!({
                    "ext_id": ext_id,
                    "title": title,
                    "price_minor": price_minor,
                    "was_price_minor": was_price_minor,
                    "in_stock": in_stock,
                })
            })
            .collect();
        Ok(json!({
            "shop_id": shop_id,
            "query": query,
            "untrusted": true,
            "products": products,
        }))
    }

    async fn activity(&self, tenant: TenantId, shop_id: i64, limit: i64) -> anyhow::Result<Value> {
        self.require_shop_meta(tenant, shop_id).await?;
        let mut tx = sc_db::begin_tenant_tx(&self.pool, tenant).await?;
        let rows: Vec<(i64, String, String, String, String, bool)> = sqlx::query_as(
            "SELECT id, actor, action_name, state, reason, (undo_payload IS NOT NULL)
             FROM action_executions
             WHERE tenant_id = $1 AND shop_id = $2
             ORDER BY created_at DESC, id DESC LIMIT $3",
        )
        .bind(tenant.as_i64())
        .bind(shop_id)
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let changes: Vec<Value> = rows
            .into_iter()
            .map(|(id, actor, action_name, state, reason, undo_available)| {
                json!({
                    "id": id,
                    "actor": actor,
                    "action_name": action_name,
                    "state": state,
                    "reason": reason,
                    "undo_available": undo_available,
                })
            })
            .collect();
        Ok(json!({ "shop_id": shop_id, "changes": changes }))
    }

    async fn recommendations(&self, tenant: TenantId, shop_id: i64) -> anyhow::Result<Value> {
        self.require_shop_meta(tenant, shop_id).await?;
        let mut tx = sc_db::begin_tenant_tx(&self.pool, tenant).await?;
        let rows: Vec<(i64, String, String, Value)> = sqlx::query_as(
            "SELECT id, action_name, reason, diff_json FROM action_executions
             WHERE tenant_id = $1 AND shop_id = $2 AND state = 'awaiting_approval'
             ORDER BY created_at DESC, id DESC LIMIT 20",
        )
        .bind(tenant.as_i64())
        .bind(shop_id)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let recommendations: Vec<Value> = rows
            .into_iter()
            .map(|(id, action_name, reason, diff)| {
                json!({
                    "execution_id": id,
                    "action_name": action_name,
                    "reason": reason,
                    "diff": diff,
                })
            })
            .collect();
        Ok(json!({ "shop_id": shop_id, "recommendations": recommendations }))
    }
}

#[async_trait]
impl ReadDataSource for ApiReadDataSource {
    async fn call(
        &self,
        tenant: TenantId,
        shop_id: i64,
        tool: &str,
        args: &Value,
    ) -> anyhow::Result<Value> {
        let Some(action) = ActionRegistry::get(tool) else {
            return Err(ReadToolError::NotAReadTool(tool.to_string()).into());
        };
        if !action.is_read {
            return Err(ReadToolError::NotAReadTool(tool.to_string()).into());
        }
        match tool {
            "get_shop_overview" => self.overview(tenant, shop_id).await,
            "run_report" => self.report(tenant, shop_id, args).await,
            "export_csv" => {
                let mut report = self.report(tenant, shop_id, args).await?;
                if let Some(map) = report.as_object_mut() {
                    map.insert(
                        "download_url".to_string(),
                        json!("https://api.merchant.example.eu/api/v1/exports/reports/overview"),
                    );
                }
                Ok(report)
            }
            "explain_metric" => {
                let metric = args.get("metric").and_then(Value::as_str).ok_or_else(|| {
                    ReadToolError::MissingArgument {
                        tool: tool.to_string(),
                        argument: "metric".to_string(),
                    }
                })?;
                let catalogue = metric_catalogue();
                let entry =
                    catalogue
                        .get(metric)
                        .ok_or_else(|| ReadToolError::MissingArgument {
                            tool: tool.to_string(),
                            argument: format!("known metric (got `{metric}`)"),
                        })?;
                Ok(json!({ "metric": metric, "catalogue": entry }))
            }
            "list_placements" => self.placements(tenant, shop_id).await,
            "list_campaigns" => self.campaigns(tenant, shop_id).await,
            "get_campaign" => {
                let campaign_id =
                    args.get("campaign_id")
                        .and_then(Value::as_i64)
                        .ok_or_else(|| ReadToolError::MissingArgument {
                            tool: tool.to_string(),
                            argument: "campaign_id".to_string(),
                        })?;
                self.campaign(tenant, shop_id, campaign_id).await
            }
            "search_catalog" => self.catalog(tenant, shop_id, args).await,
            "get_recommendations" => self.recommendations(tenant, shop_id).await,
            "get_activity_log" => {
                let limit = args
                    .get("limit")
                    .and_then(Value::as_i64)
                    .unwrap_or(20)
                    .clamp(1, 200);
                self.activity(tenant, shop_id, limit).await
            }
            "preview" => {
                self.require_shop_meta(tenant, shop_id).await?;
                Ok(json!({
                    "shop_id": shop_id,
                    "preview_url": format!("https://preview.merchant.example.eu/shop/{shop_id}"),
                }))
            }
            "propose_publish" => Err(ReadToolError::Unavailable {
                tool: tool.to_string(),
                reason:
                    "publish proposals need a confirmed diff and are not mounted read-only here"
                        .to_string(),
            }
            .into()),
            other => Err(ReadToolError::NotAReadTool(other.to_string()).into()),
        }
    }
}

/// `ai_usage_ledger` as the AI budget guard's ledger.
#[derive(Clone)]
pub struct PgUsageLedger {
    pool: PgPool,
}

impl PgUsageLedger {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl sc_ai::UsageLedger for PgUsageLedger {
    async fn spend_minor_this_month(&self, tenant: TenantId, shop_id: i64) -> anyhow::Result<i64> {
        let mut tx = sc_db::begin_tenant_tx(&self.pool, tenant).await?;
        let spend: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(cost_minor), 0)::BIGINT FROM ai_usage_ledger
             WHERE tenant_id = $1 AND shop_id = $2
               AND created_at >= (date_trunc('month', NOW() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC')",
        )
        .bind(tenant.as_i64())
        .bind(shop_id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(spend)
    }

    async fn record(&self, tenant: TenantId, usage: sc_ai::UsageRecord) -> anyhow::Result<()> {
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

/// The Advisor's model, scoped to one shop so the budget guard always sees the right ledger row.
pub struct AiClientModel {
    client: Arc<sc_ai::AiClient>,
    tenant: TenantId,
    shop_id: i64,
    budget_minor: i64,
}

impl AiClientModel {
    pub fn new(
        client: Arc<sc_ai::AiClient>,
        tenant: TenantId,
        shop_id: i64,
        budget_minor: i64,
    ) -> Self {
        Self {
            client,
            tenant,
            shop_id,
            budget_minor,
        }
    }
}

#[async_trait]
impl sc_advisor::ChatModel for AiClientModel {
    async fn complete(
        &self,
        request: sc_ai::ChatRequest,
    ) -> Result<sc_ai::ChatResponse, sc_ai::AiError> {
        self.client
            .chat_with_request(self.tenant, self.shop_id, self.budget_minor, request)
            .await
    }
}

/// A merchant's search term is data, not a pattern: `%` and `_` are matched literally, so a search
/// for `100%_off` cannot turn into a wildcard scan of the whole catalogue.
fn escape_like_pattern(raw: &str) -> String {
    let mut escaped = String::with_capacity(raw.len());
    for character in raw.chars() {
        if matches!(character, '\\' | '%' | '_') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn like_wildcards_in_a_search_term_are_escaped() {
        assert_eq!(escape_like_pattern("100%_off"), "100\\%\\_off");
        assert_eq!(escape_like_pattern("pes\\k"), "pes\\\\k");
        assert_eq!(escape_like_pattern("konzerva"), "konzerva");
        assert_eq!(escape_like_pattern("%"), "\\%");
    }
}
