//! AI-friendly surface: `/llms.txt`, the markdown documentation index, and the read-only Advisor
//! endpoint (`docs/AGENTIC.md` §7).
//!
//! `llms.txt` is public and contains no shop data: it documents the action names, the scopes and
//! the hard limits, so any AI can read what it may and may not do.

use crate::auth::AuthContext;
use crate::read_model::ApiReadDataSource;
use crate::routes::{require_merchant, require_shop, shops_for};
use crate::{ApiError, ApiResult, AppState};
use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use sc_advisor::{Advisor, AdvisorRequest};
use sc_core::TenantId;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The `llms.txt` body. Static text: no tenant, shop or customer value is interpolated.
pub fn llms_txt() -> String {
    let mut body = String::from(
        "# merchant\n\n\
> On-site ad and merchandising control plane for small e-shops (Shoptet, Shopify, any website). \
We pre-compute every placement and publish it to the platform or a CDN; the storefront never \
waits for us.\n\n\
## What you can do\n\n\
- Read reports, catalog, campaigns, placements, recommendations and the activity log.\n\
- Draft campaigns and creatives; publishing needs an owner approval.\n\
- Every change is a typed action, decided by the policy engine and logged in `action_executions`.\n\n\
## Hard limits nobody can override\n\n\
- Never change product prices, discounts or stock.\n\
- Never publish a discount the catalog does not support (EU Omnibus).\n\
- Never exceed a sponsor's contracted budget.\n\
- Never render ads on checkout or payment steps (PCI DSS v4.0).\n\
- Never publish a creative that failed its checks.\n\n\
## Actions\n\n",
    );
    for action in sc_actions::ActionRegistry::all() {
        body.push_str(&format!(
            "- `{}` — risk: {} — {}\n",
            action.name,
            action.risk.as_str(),
            action.description
        ));
    }
    body.push_str(
        "\n## MCP\n\n\
- Endpoint: `POST /api/v1/mcp` (Streamable HTTP, MCP 2026-07-28; 2025-11-25 accepted).\n\
- Auth: OAuth 2.1 bearer tokens; the default grant is read-only plus drafts.\n\
- Scopes: reports:read, catalog:read, campaigns:read, campaigns:write_draft, \
campaigns:publish, creatives:write, settings:write, sponsors:read, sponsors:write.\n\
- Tool inputs are JSON Schema objects generated from the action registry.\n\n\
## Errors\n\n\
Machine-readable with a `fix` hint, e.g. `{\"error\":\"hard_limit.payment_step\",\"message\":…}`.\n",
    );
    body
}

pub async fn llms(State(_state): State<AppState>) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        llms_txt(),
    )
        .into_response()
}

/// `POST /api/v1/advisor/ask` request body.
#[derive(Debug, Clone, Deserialize)]
pub struct AdvisorAskBody {
    pub shop_id: i64,
    pub question: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct AdvisorAskResponse {
    pub answer: String,
    pub grounded: bool,
    pub blocked_numbers: Vec<String>,
    pub disclosures: Vec<String>,
    pub degraded: bool,
    pub tool_calls: Vec<Value>,
}

/// Answers a question with the grounded Advisor. The question is untrusted data: the Advisor
/// wraps it before it reaches the model (`crates/advisor/src/prompt.rs`).
pub async fn advisor_ask(
    State(state): State<AppState>,
    ctx: AuthContext,
    Json(body): Json<AdvisorAskBody>,
) -> ApiResult<Response> {
    require_merchant(&ctx)?;
    if body.question.trim().is_empty() {
        return Err(ApiError::bad_request("question is required"));
    }
    // A shop id from another tenant is simply not in this tenant's list, so it answers 404 rather
    // than letting the Advisor gather context for a shop the caller cannot see.
    let shops = shops_for(&state, ctx.tenant_id).await?;
    require_shop(&shops, body.shop_id)?;
    let tenant_id = TenantId(ctx.tenant_id.as_i64());
    let model = match state.advisor_models(tenant_id, body.shop_id).await {
        Some(model) => model,
        None => {
            return Ok((
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "error": "ai.disabled",
                    "message": "The AI assistant is not configured in this deployment. Reports and Autopilot are unaffected."
                })),
            )
                .into_response())
        }
    };

    let source = std::sync::Arc::new(ApiReadDataSource::new(state.pool.clone(), state.ch.clone()));
    let advisor = Advisor::new(
        source,
        model,
        state.advisor_model_name().unwrap_or_default(),
    );
    let answer = advisor
        .ask(&AdvisorRequest {
            tenant: tenant_id,
            shop_id: body.shop_id,
            question: body.question,
        })
        .await
        .map_err(|error| ApiError::internal("advisor answer", error))?;

    Ok(Json(AdvisorAskResponse {
        answer: answer.text,
        grounded: answer.grounded,
        blocked_numbers: answer.blocked_numbers,
        disclosures: answer.disclosures,
        degraded: answer.degraded,
        tool_calls: answer
            .tool_calls
            .iter()
            .map(|call| {
                json!({
                    "name": call.name,
                    "ok": call.ok,
                    "error": call.error,
                })
            })
            .collect(),
    })
    .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn llms_txt_documents_every_action_and_the_hard_limits() {
        let body = llms_txt();
        for action in sc_actions::ActionRegistry::all() {
            assert!(body.contains(action.name), "missing {}", action.name);
        }
        assert!(body.contains("Never change product prices"));
        assert!(body.contains("checkout or payment steps"));
        assert!(body.contains("reports:read"));
        assert!(body.contains("2026-07-28"));
        assert!(!body.contains("<script"));
    }

    #[test]
    fn llms_txt_is_plain_text_without_shop_data() {
        let body = llms_txt();
        assert!(body.starts_with("# merchant"));
        assert!(!body.contains("tenant_id"));
        assert!(!body.contains("DATABASE_URL"));
    }
}
