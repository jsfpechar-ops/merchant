//! Read-only MCP tools, generated from the action registry so the MCP list, the REST API and the
//! Advisor can never drift apart (`docs/AGENTIC.md` §6).

use crate::auth::{required_scope_for_tool, Scope, TokenClaims};
use rmcp::model::{Tool, ToolAnnotations};
use sc_actions::read::read_tool_catalogue;
use sc_actions::{ActionDefinition, ReadDataSource};
use sc_core::TenantId;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

/// The read-only tool list, in the registry's deterministic order.
pub fn read_tools() -> Vec<Tool> {
    read_tool_catalogue().into_iter().map(to_mcp_tool).collect()
}

fn to_mcp_tool(action: &'static ActionDefinition) -> Tool {
    let schema = (action.schema)();
    let mut tool = Tool::new(
        action.name,
        format!("{} [risk: {}]", action.description, action.risk.as_str()),
        json_object(schema),
    );
    tool.annotations = Some(ToolAnnotations::from_raw(
        Some(action.name.replace('_', " ")),
        Some(action.is_read),
        Some(false),
        Some(action.idempotent),
        Some(false),
    ));
    tool
}

fn json_object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ToolCallError {
    #[error("unknown tool `{0}`")]
    UnknownTool(String),
    #[error("`{tool}` is not a read-only tool")]
    NotReadOnly { tool: String },
    #[error("`{tool}` requires `{scope}`")]
    MissingScope { tool: String, scope: &'static str },
    #[error("the token does not cover shop {shop_id}")]
    ShopNotGranted { shop_id: i64 },
    #[error("`{tool}` requires an integer `shop_id`")]
    MissingShopId { tool: String },
    #[error("the tool failed: {0}")]
    Failed(String),
}

impl ToolCallError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::UnknownTool(_) => "tool.unknown",
            Self::NotReadOnly { .. } => "tool.not_read_only",
            Self::MissingScope { .. } => "tool.insufficient_scope",
            Self::ShopNotGranted { .. } => "tool.shop_not_granted",
            Self::MissingShopId { .. } => "tool.missing_shop_id",
            Self::Failed(_) => "tool.failed",
        }
    }

    /// A machine-readable `fix` hint, as the REST API also returns.
    pub fn fix(&self) -> Option<String> {
        match self {
            Self::MissingScope { scope, .. } => {
                Some(format!("request the `{scope}` scope for this client"))
            }
            Self::MissingShopId { .. } => Some("pass `shop_id` in the tool arguments".to_string()),
            Self::ShopNotGranted { .. } => {
                Some("re-authorize the client for this shop".to_string())
            }
            _ => None,
        }
    }
}

/// Authorised read-only tool execution. Scope and shop grant are re-checked here, so even a
/// caller that skipped [`crate::auth::McpAuthorizer`] cannot read another shop's data.
pub async fn call_read_tool(
    claims: &TokenClaims,
    source: &Arc<dyn ReadDataSource>,
    tool: &str,
    arguments: &Value,
) -> Result<Value, ToolCallError> {
    let definition = sc_actions::ActionRegistry::get(tool)
        .ok_or_else(|| ToolCallError::UnknownTool(tool.to_string()))?;
    if !definition.is_read {
        return Err(ToolCallError::NotReadOnly {
            tool: tool.to_string(),
        });
    }
    let scope = required_scope_for_tool(tool).ok_or_else(|| ToolCallError::NotReadOnly {
        tool: tool.to_string(),
    })?;
    if !claims.scopes.contains(scope) {
        return Err(ToolCallError::MissingScope {
            tool: tool.to_string(),
            scope: scope.as_str(),
        });
    }
    let shop_id = arguments
        .get("shop_id")
        .and_then(Value::as_i64)
        .ok_or_else(|| ToolCallError::MissingShopId {
            tool: tool.to_string(),
        })?;
    if !claims.covers_shop(shop_id) {
        return Err(ToolCallError::ShopNotGranted { shop_id });
    }
    source
        .call(TenantId(claims.tenant_id), shop_id, tool, arguments)
        .await
        .map_err(|error| ToolCallError::Failed(error.to_string()))
}

/// Error payload shape shared by MCP and the REST API: machine-readable, with a `fix` hint.
pub fn error_payload(error: &ToolCallError) -> Value {
    json!({
        "error": error.code(),
        "message": error.to_string(),
        "fix": error.fix(),
    })
}

/// The resources every MCP session exposes: the metric catalogue, the placement format specs,
/// the brand kit and our docs as markdown (`docs/AGENTIC.md` §6 "Also exposed").
pub fn resources() -> BTreeMap<&'static str, &'static str> {
    let mut resources = BTreeMap::new();
    resources.insert(
        "merchant://metrics/catalogue",
        "metric catalogue: units, definitions and caveats for every metric",
    );
    resources.insert(
        "merchant://specs/placements",
        "placement format specifications: sizes, aspect ratios and safe zones",
    );
    resources.insert(
        "merchant://shop/brand-kit",
        "the shop's brand kit: logo, colours and fonts",
    );
    resources.insert(
        "merchant://docs/agentic",
        "how Autopilot, the Advisor and this MCP server decide what to do",
    );
    resources
}

/// The prompt templates from `docs/AGENTIC.md` §6.
pub fn prompt_templates() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "weekly_review",
            "Review the last seven days and list what Autopilot changed and why.",
        ),
        (
            "plan_seasonal_campaign",
            "Plan a seasonal campaign with dates, products, creatives and placements.",
        ),
        (
            "diagnose_a_drop",
            "Diagnose a drop in a metric using the reports and the activity log.",
        ),
        (
            "prepare_sponsor_report",
            "Prepare a sponsor report with delivered impressions, clicks and spend.",
        ),
    ]
}

/// Scope needed for a read tool, exposed for the tool-list tests.
pub fn scope_of(tool: &str) -> Option<Scope> {
    required_scope_for_tool(tool)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::ScopeSet;
    use sc_actions::read::DemoReadDataSource;

    fn claims(scopes: Vec<Scope>, shop_ids: Vec<i64>) -> TokenClaims {
        TokenClaims {
            client_id: "cl_1".to_string(),
            client_name: "Claude".to_string(),
            issuer: "https://auth.merchant.example.eu".to_string(),
            scopes: ScopeSet::of(scopes),
            expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
            tenant_id: 3,
            shop_ids,
        }
    }

    #[test]
    fn the_tool_list_is_read_only_and_deterministic() {
        let tools = read_tools();
        let names: Vec<String> = tools.iter().map(|tool| tool.name.to_string()).collect();
        assert_eq!(names, sc_actions::ActionRegistry::read_names());

        for tool in &tools {
            let annotations = tool.annotations.as_ref().expect("annotations");
            assert_eq!(annotations.read_only_hint, Some(true));
            assert_eq!(annotations.destructive_hint, Some(false));
            assert_eq!(tool.input_schema.get("type"), Some(&Value::from("object")));
        }
    }

    #[test]
    fn annotations_are_present_for_every_read_tool() {
        for tool in read_tools() {
            assert!(
                tool.annotations.is_some(),
                "{} has no annotations",
                tool.name
            );
            assert!(scope_of(&tool.name).is_some());
        }
    }

    #[tokio::test]
    async fn a_granted_read_tool_returns_data() {
        let source: Arc<dyn ReadDataSource> = Arc::new(DemoReadDataSource::default());
        let value = call_read_tool(
            &claims(vec![Scope::ReportsRead], vec![5]),
            &source,
            "get_shop_overview",
            &json!({ "shop_id": 5 }),
        )
        .await
        .expect("authorized read");
        assert_eq!(value["clicks"], Value::from(312));
    }

    #[tokio::test]
    async fn a_shop_outside_the_grant_is_refused() {
        let source: Arc<dyn ReadDataSource> = Arc::new(DemoReadDataSource::default());
        let error = call_read_tool(
            &claims(vec![Scope::ReportsRead], vec![5]),
            &source,
            "get_shop_overview",
            &json!({ "shop_id": 6 }),
        )
        .await
        .expect_err("shop 6 is not granted");
        assert_eq!(error.code(), "tool.shop_not_granted");
        assert!(error.fix().is_some());
    }

    #[tokio::test]
    async fn write_tools_are_not_reachable_through_the_read_path() {
        let source: Arc<dyn ReadDataSource> = Arc::new(DemoReadDataSource::default());
        let error = call_read_tool(
            &claims(vec![Scope::CampaignsPublish], vec![5]),
            &source,
            "publish",
            &json!({ "shop_id": 5, "campaign_id": 1 }),
        )
        .await
        .expect_err("publish is not a read tool");
        assert_eq!(error.code(), "tool.not_read_only");
    }

    #[test]
    fn the_documented_resources_and_prompts_are_exposed() {
        assert_eq!(resources().len(), 4);
        let prompts: Vec<&str> = prompt_templates()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(
            prompts,
            vec![
                "weekly_review",
                "plan_seasonal_campaign",
                "diagnose_a_drop",
                "prepare_sponsor_report"
            ]
        );
    }
}
