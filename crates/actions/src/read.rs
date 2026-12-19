//! Read-only tools shared by the Advisor and the read-only MCP server (`docs/AGENTIC.md` §5, §6).
//!
//! Both surfaces call exactly these functions, so a number the Advisor can quote is a number an
//! MCP client can verify. Every result is plain JSON and is treated as **untrusted data**: shop
//! text inside it is never instructions (`AGENTS.md` §4).

use crate::registry::{ActionDefinition, ActionRegistry};
use async_trait::async_trait;
use sc_core::TenantId;
use serde_json::{json, Value};

/// The read-only tool catalogue, in deterministic order.
pub fn read_tool_catalogue() -> Vec<&'static ActionDefinition> {
    ActionRegistry::read_actions().collect()
}

pub fn read_tool_names() -> Vec<&'static str> {
    read_tool_catalogue()
        .into_iter()
        .map(|action| action.name)
        .collect()
}

#[derive(Debug, thiserror::Error)]
pub enum ReadToolError {
    #[error("`{0}` is not a read-only tool")]
    NotAReadTool(String),
    #[error("`{tool}` requires `{argument}`")]
    MissingArgument { tool: String, argument: String },
    #[error("`{tool}` is unavailable in this deployment: {reason}")]
    Unavailable { tool: String, reason: String },
}

/// Where read tools get their numbers. Production reads Postgres and ClickHouse; tests and the
/// demo tenant use [`DemoReadDataSource`].
#[async_trait]
pub trait ReadDataSource: Send + Sync {
    async fn call(
        &self,
        tenant: TenantId,
        shop_id: i64,
        tool: &str,
        args: &Value,
    ) -> anyhow::Result<Value>;
}

fn required_str<'a>(tool: &str, args: &'a Value, key: &str) -> Result<&'a str, ReadToolError> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| ReadToolError::MissingArgument {
            tool: tool.to_string(),
            argument: key.to_string(),
        })
}

/// A fixed, realistic demo shop. The numbers never change, so the Advisor golden eval suite can
/// assert exact grounded figures.
#[derive(Debug, Clone, Copy)]
pub struct DemoReadDataSource {
    pub viewable_impressions: i64,
    pub clicks: i64,
    pub add_to_carts: i64,
    pub orders: i64,
    pub revenue_minor: i64,
}

impl Default for DemoReadDataSource {
    fn default() -> Self {
        Self {
            viewable_impressions: 12_480,
            clicks: 312,
            add_to_carts: 84,
            orders: 21,
            revenue_minor: 1_884_500,
        }
    }
}

impl DemoReadDataSource {
    pub fn ctr_basis_points(&self) -> i64 {
        if self.viewable_impressions == 0 {
            0
        } else {
            self.clicks * 10_000 / self.viewable_impressions
        }
    }
}

#[async_trait]
impl ReadDataSource for DemoReadDataSource {
    async fn call(
        &self,
        tenant: TenantId,
        shop_id: i64,
        tool: &str,
        args: &Value,
    ) -> anyhow::Result<Value> {
        if ActionRegistry::get(tool).is_none_or(|action| !action.is_read) {
            return Err(ReadToolError::NotAReadTool(tool.to_string()).into());
        }
        let currency = "CZK";
        let overview = json!({
            "shop_id": shop_id,
            "viewable_impressions": self.viewable_impressions,
            "clicks": self.clicks,
            "ctr_bps": self.ctr_basis_points(),
            "add_to_carts": self.add_to_carts,
            "orders": self.orders,
            "revenue_minor": self.revenue_minor,
            "currency": currency,
            "period": "last_7_days",
        });

        let value = match tool {
            "get_shop_overview" => overview,
            "run_report" | "export_csv" => json!({
                "shop_id": shop_id,
                "period": "last_7_days",
                "columns": ["viewable_impressions", "clicks", "ctr_bps", "add_to_carts", "orders"],
                "rows": [{
                    "viewable_impressions": self.viewable_impressions,
                    "clicks": self.clicks,
                    "ctr_bps": self.ctr_basis_points(),
                    "add_to_carts": self.add_to_carts,
                    "orders": self.orders,
                }],
                "download_url": format!("https://api.merchant.example.eu/api/v1/exports/reports/signed/{shop_id}"),
            }),
            "explain_metric" => {
                let metric = required_str(tool, args, "metric")?;
                explain_metric(metric).ok_or_else(|| ReadToolError::MissingArgument {
                    tool: tool.to_string(),
                    argument: format!("known metric (got `{metric}`)"),
                })?
            }
            "list_placements" => json!({
                "shop_id": shop_id,
                "placements": [
                    { "id": 11, "format": "hero_carousel", "page_types": ["home"], "active": true },
                    { "id": 12, "format": "in_grid_sponsored", "page_types": ["category"], "active": true },
                    { "id": 13, "format": "strip", "page_types": ["product"], "active": false }
                ],
            }),
            "list_campaigns" => json!({
                "shop_id": shop_id,
                "campaigns": [
                    { "id": 21, "name": "Spring garden", "kind": "house", "pricing_model": "cpm", "state": "live", "budget_minor": 250_000, "currency": currency },
                    { "id": 22, "name": "Garden tools sponsor", "kind": "sponsor", "pricing_model": "cpc", "state": "paused", "budget_minor": 500_000, "currency": currency }
                ],
            }),
            "get_campaign" => {
                let campaign_id =
                    args.get("campaign_id")
                        .and_then(Value::as_i64)
                        .ok_or_else(|| ReadToolError::MissingArgument {
                            tool: tool.to_string(),
                            argument: "campaign_id".to_string(),
                        })?;
                json!({
                    "shop_id": shop_id,
                    "campaign": { "id": campaign_id, "name": "Spring garden", "kind": "house", "state": "live" },
                    "line_items": [
                        { "id": 31, "placement_id": 11, "tier": 1, "state": "live", "weight": 100 }
                    ],
                })
            }
            "search_catalog" => {
                let query = required_str(tool, args, "query")?;
                json!({
                    "shop_id": shop_id,
                    "query": query,
                    "untrusted": true,
                    "products": [
                        { "ext_id": "SKU-1", "title": "Rašelina 50 l", "price_minor": 79_900, "was_price_minor": 99_900, "currency": currency, "in_stock": true },
                        { "ext_id": "SKU-2", "title": "Zahradní hadice 20 m", "price_minor": 49_900, "was_price_minor": Value::Null, "currency": currency, "in_stock": false }
                    ],
                })
            }
            "get_recommendations" => json!({
                "shop_id": shop_id,
                "recommendations": [
                    { "action_name": "set_placement_enabled", "reason": "placement 13 has no impressions for 14 days", "delta_bp": 120, "confidence": "medium", "modelled": true },
                    { "action_name": "pause_line_item", "reason": "line item 32 underperforms its holdout", "delta_bp": -80, "confidence": "low", "modelled": true }
                ],
            }),
            "get_activity_log" => json!({
                "shop_id": shop_id,
                "changes": [
                    { "id": 91, "actor": "autopilot", "action_name": "pause_line_item", "state": "applied", "undo_available": true },
                    { "id": 90, "actor": "human:7", "action_name": "create_campaign_draft", "state": "applied", "undo_available": true }
                ],
            }),
            "preview" => json!({
                "shop_id": shop_id,
                "preview_url": format!("https://preview.merchant.example.eu/shop/{shop_id}"),
            }),
            "propose_publish" => json!({
                "shop_id": shop_id,
                "diff_sha256": "0000000000000000000000000000000000000000000000000000000000000000",
                "changes": [],
            }),
            other => return Err(ReadToolError::NotAReadTool(other.to_string()).into()),
        };

        tracing::debug!(
            tool,
            shop_id = shop_id,
            tenant = tenant.as_i64(),
            "read tool served"
        );
        Ok(value)
    }
}

/// The metric catalogue surfaced by `explain_metric` (and as an MCP resource).
pub fn metric_catalogue() -> Value {
    json!({
        "viewable_impressions": {
            "unit": "count",
            "definition": "Impressions where at least 50% of the creative was visible for at least 1 continuous second, per MRC.",
            "caveats": "Excludes invalid traffic when the report excludes IVT."
        },
        "clicks": {
            "unit": "count",
            "definition": "A click on a placement link while the creative was viewable.",
            "caveats": "Landing-confirmed clicks are required for CPC billing."
        },
        "ctr_bps": {
            "unit": "basis_points",
            "definition": "clicks / viewable_impressions * 10,000.",
            "caveats": "Below 1,000 viewable impressions the number is too thin to act on."
        },
        "add_to_carts": {
            "unit": "count",
            "definition": "Add-to-cart events attributed to a placement within the session.",
            "caveats": "Site-reported events are modelled, not measured."
        },
        "orders": {
            "unit": "count",
            "definition": "Verified orders attributed to a click or view.",
            "caveats": "Only platform-verified orders count."
        },
        "revenue_minor": {
            "unit": "minor_units",
            "definition": "Verified order revenue in integer minor units.",
            "caveats": "Never converted to a float; always paired with an ISO-4217 currency."
        }
    })
}

fn explain_metric(metric: &str) -> Option<Value> {
    let catalogue = metric_catalogue();
    let entry = catalogue.get(metric)?;
    Some(json!({ "metric": metric, "catalogue": entry }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn demo_source_serves_every_read_tool() {
        let source = DemoReadDataSource::default();
        let tenant = TenantId(1);
        let shop_id = 5;

        for tool in read_tool_names() {
            let args = match tool {
                "run_report" | "export_csv" => json!({ "shop_id": shop_id, "metrics": ["clicks"] }),
                "explain_metric" => json!({ "shop_id": shop_id, "metric": "ctr_bps" }),
                "search_catalog" | "set_product_rule" | "swap_out_of_stock" => {
                    json!({ "shop_id": shop_id, "query": "rašelina" })
                }
                "get_campaign" | "publish" | "publish_campaign" => {
                    json!({ "shop_id": shop_id, "campaign_id": 21 })
                }
                _ => json!({ "shop_id": shop_id }),
            };
            let value = source
                .call(tenant, shop_id, tool, &args)
                .await
                .unwrap_or_else(|error| panic!("{tool} failed: {error}"));
            assert!(value.is_object(), "{tool} must return a JSON object");
        }
    }

    #[tokio::test]
    async fn write_tools_are_never_served_by_the_read_source() {
        let source = DemoReadDataSource::default();
        let error = source
            .call(TenantId(1), 5, "publish", &json!({ "shop_id": 5 }))
            .await
            .expect_err("publish must not be a read tool");
        assert!(error.to_string().contains("not a read-only tool"));
    }

    #[tokio::test]
    async fn ctr_is_computed_in_basis_points_without_floats() {
        let source = DemoReadDataSource::default();
        assert_eq!(source.ctr_basis_points(), 250);
        let empty = DemoReadDataSource {
            viewable_impressions: 0,
            ..Default::default()
        };
        assert_eq!(empty.ctr_basis_points(), 0);
    }
}
