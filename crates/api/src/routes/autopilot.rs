//! Grounded Advisor and Autopilot control-center screens (`11a`).
//!
//! Every page is plain server-rendered HTML with zero inline `<script>`: the strict CSP
//! (`auth::security_headers`) and the CSRF gate apply unchanged. All writes go through
//! `require_write` and the action layer; a sponsor session is refused by `require_merchant`.

use crate::auth::AuthContext;
use crate::forms::{
    parse_currency, parse_optional_i64, parse_required_i64, AdvisorAskForm, AutonomyConfigForm,
    ExecutionIdForm,
};
use crate::routes::{
    nav_for_shop, record_audit, require_merchant, require_shop, require_write, shop_options,
    shops_for,
};
use crate::templates::{AdvisorTemplate, AutopilotTemplate, ExecutionViewRow, ToolCallView};
use crate::{format_money, render, ApiError, ApiResult, AppState};
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::Form;
use sc_actions::{ActionError, Actor, AutonomyConfig, AutonomyLevel};
use sc_advisor::{Advisor, AdvisorRequest};
use sc_core::TenantId;
use serde::Deserialize;
use serde_json::json;

#[derive(Debug, Deserialize)]
pub struct ShopQuery {
    pub shop_id: Option<i64>,
}

fn bad_field(message: impl Into<String>) -> ApiError {
    ApiError::bad_request(message)
}

/// Picks the requested shop when it belongs to the tenant, else the tenant's first shop.
fn selected_shop(shops: &[sc_db::repos::shops::ShopRow], requested: Option<i64>) -> Option<i64> {
    requested
        .filter(|id| shops.iter().any(|shop| shop.id == *id))
        .or_else(|| shops.first().map(|shop| shop.id))
}

fn parse_autonomy_level(raw: &str) -> ApiResult<AutonomyLevel> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "advisor" => Ok(AutonomyLevel::Advisor),
        "copilot" => Ok(AutonomyLevel::Copilot),
        "autopilot" => Ok(AutonomyLevel::Autopilot),
        _ => Err(bad_field(
            "autonomy_level must be advisor, copilot or autopilot",
        )),
    }
}

// ---------------------------------------------------------------------------
// Advisor
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn render_advisor(
    state: &AppState,
    ctx: &AuthContext,
    shops: &[sc_db::repos::shops::ShopRow],
    shop_id: Option<i64>,
    question: String,
    answer: Option<sc_advisor::AdvisorAnswer>,
    error: String,
) -> ApiResult<Response> {
    let ai_enabled = state.ai.is_some();
    let tool_calls = answer
        .as_ref()
        .map(|a| {
            a.tool_calls
                .iter()
                .map(|call| ToolCallView {
                    name: call.name.clone(),
                    ok: call.ok,
                    error: call.error.clone().unwrap_or_default(),
                })
                .collect()
        })
        .unwrap_or_default();
    render(AdvisorTemplate {
        nav: nav_for_shop(ctx, shops, "advisor", shop_id),
        shop_options: shop_options(shops, shop_id),
        shop_id: shop_id.map_or_else(String::new, |id| id.to_string()),
        question,
        answer_text: answer.as_ref().map(|a| a.text.clone()).unwrap_or_default(),
        grounded: answer.as_ref().is_some_and(|a| a.grounded),
        degraded: answer.as_ref().is_some_and(|a| a.degraded),
        blocked_numbers: answer
            .as_ref()
            .map(|a| a.blocked_numbers.clone())
            .unwrap_or_default(),
        disclosures: answer
            .as_ref()
            .map(|a| a.disclosures.clone())
            .unwrap_or_default(),
        tool_calls,
        ai_enabled,
        has_answer: answer.is_some(),
        error,
    })
}

pub async fn advisor_page(
    State(state): State<AppState>,
    ctx: AuthContext,
    Query(query): Query<ShopQuery>,
) -> ApiResult<Response> {
    require_merchant(&ctx)?;
    let shops = shops_for(&state, ctx.tenant_id).await?;
    let shop_id = selected_shop(&shops, query.shop_id);
    render_advisor(
        &state,
        &ctx,
        &shops,
        shop_id,
        String::new(),
        None,
        String::new(),
    )
}

pub async fn advisor_ask_form(
    State(state): State<AppState>,
    ctx: AuthContext,
    Form(form): Form<AdvisorAskForm>,
) -> ApiResult<Response> {
    require_merchant(&ctx)?;
    let shops = shops_for(&state, ctx.tenant_id).await?;
    let shop_id = parse_required_i64(form.shop_id.as_deref(), "shop_id").map_err(bad_field)?;
    require_shop(&shops, shop_id)?;
    let question = form.question.unwrap_or_default().trim().to_string();
    if question.is_empty() {
        return render_advisor(
            &state,
            &ctx,
            &shops,
            Some(shop_id),
            String::new(),
            None,
            "question is required".to_string(),
        );
    }

    let tenant_id = TenantId(ctx.tenant_id.as_i64());
    let model = state.advisor_models(tenant_id, shop_id).await;
    let answer = match model {
        Some(model) => {
            let source = std::sync::Arc::new(crate::read_model::ApiReadDataSource::new(
                state.pool.clone(),
                state.ch.clone(),
            ));
            let advisor = Advisor::new(
                source,
                model,
                state.advisor_model_name().unwrap_or_default(),
            );
            match advisor
                .ask(&AdvisorRequest {
                    tenant: tenant_id,
                    shop_id,
                    question: question.clone(),
                })
                .await
            {
                Ok(answer) => Some(answer),
                Err(error) => {
                    return render_advisor(
                        &state,
                        &ctx,
                        &shops,
                        Some(shop_id),
                        question,
                        None,
                        format!("the Advisor could not answer: {error}"),
                    );
                }
            }
        }
        None => None,
    };

    render_advisor(
        &state,
        &ctx,
        &shops,
        Some(shop_id),
        question,
        answer,
        String::new(),
    )
}

// ---------------------------------------------------------------------------
// Autopilot
// ---------------------------------------------------------------------------

fn execution_rows(
    records: &[sc_actions::ExecutionRecord],
    can_write: bool,
) -> Vec<ExecutionViewRow> {
    records
        .iter()
        .map(|record| ExecutionViewRow {
            id: record.id,
            action_name: record.action_name.clone(),
            risk_class: record.risk_class.clone(),
            actor: record.actor.clone(),
            state: record.state.clone(),
            reason: record.reason.clone(),
            created_at: record.created_at.to_rfc3339(),
            can_approve: can_write && record.state == "awaiting_approval",
            can_undo: can_write
                && record.has_undo()
                && matches!(record.state.as_str(), "applied" | "verifying" | "kept"),
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn render_autopilot(
    state: &AppState,
    ctx: &AuthContext,
    shops: &[sc_db::repos::shops::ShopRow],
    shop_id: Option<i64>,
    config: Option<AutonomyConfig>,
    spend_minor: i64,
    records: Vec<sc_actions::ExecutionRecord>,
    error: String,
) -> ApiResult<Response> {
    let can_write = ctx.can_write();
    let config = config.unwrap_or_else(|| {
        shop_id.map_or_else(
            || AutonomyConfig::default_for(ctx.tenant_id, 0),
            |id| AutonomyConfig::default_for(ctx.tenant_id, id),
        )
    });
    let currency = config.currency.clone();
    render(AutopilotTemplate {
        nav: nav_for_shop(ctx, shops, "autopilot", shop_id),
        shop_options: shop_options(shops, shop_id),
        shop_id: shop_id.map_or_else(String::new, |id| id.to_string()),
        autonomy_level: config.level.as_str().to_string(),
        max_daily_medium_changes: config.max_daily_medium_changes.to_string(),
        monthly_ai_budget_minor: config.monthly_ai_budget_minor.to_string(),
        currency: currency.clone(),
        ai_spend_this_month: format_money(spend_minor, &currency),
        ai_budget: format_money(config.monthly_ai_budget_minor, &currency),
        executions: execution_rows(&records, can_write),
        can_write,
        ai_enabled: state.ai.is_some(),
        error,
    })
}

pub async fn autopilot_page(
    State(state): State<AppState>,
    ctx: AuthContext,
    Query(query): Query<ShopQuery>,
) -> ApiResult<Response> {
    require_merchant(&ctx)?;
    let shops = shops_for(&state, ctx.tenant_id).await?;
    let shop_id = selected_shop(&shops, query.shop_id);

    let (config, spend, records) = match shop_id {
        Some(id) => {
            let config = state
                .actions
                .store()
                .autonomy_config(ctx.tenant_id, id)
                .await
                .map_err(|error| ApiError::internal("load autonomy config", error))?;
            let spend = state
                .actions
                .store()
                .ai_spend_minor_this_month(ctx.tenant_id, id)
                .await
                .map_err(|error| ApiError::internal("load AI spend", error))?;
            let records = state
                .actions
                .activity(ctx.tenant_id, id, 50)
                .await
                .map_err(|error| ApiError::internal("load activity", error))?;
            (Some(config), spend, records)
        }
        None => (None, 0, Vec::new()),
    };

    render_autopilot(
        &state,
        &ctx,
        &shops,
        shop_id,
        config,
        spend,
        records,
        String::new(),
    )
}

pub async fn autopilot_config_save(
    State(state): State<AppState>,
    ctx: AuthContext,
    Form(form): Form<AutonomyConfigForm>,
) -> ApiResult<Response> {
    require_merchant(&ctx)?;
    require_write(&ctx)?;

    let shops = shops_for(&state, ctx.tenant_id).await?;
    let shop_id = parse_required_i64(form.shop_id.as_deref(), "shop_id").map_err(bad_field)?;
    require_shop(&shops, shop_id)?;

    let level = parse_autonomy_level(&form.autonomy_level.unwrap_or_default())?;
    let max_daily = parse_optional_i64(
        form.max_daily_medium_changes.as_deref(),
        "max_daily_medium_changes",
    )
    .map_err(bad_field)?
    .unwrap_or(5);
    if !(0..=50).contains(&max_daily) {
        return Err(bad_field(
            "max_daily_medium_changes must be between 0 and 50",
        ));
    }
    let budget_minor = parse_optional_i64(
        form.monthly_ai_budget_minor.as_deref(),
        "monthly_ai_budget_minor",
    )
    .map_err(bad_field)?
    .unwrap_or(0);
    if budget_minor < 0 {
        return Err(bad_field("monthly_ai_budget_minor cannot be negative"));
    }
    let currency = parse_currency(form.currency.as_deref()).map_err(bad_field)?;

    let config = AutonomyConfig {
        tenant_id: ctx.tenant_id.as_i64(),
        shop_id,
        level,
        max_daily_medium_changes: u32::try_from(max_daily).unwrap_or(0),
        monthly_ai_budget_minor: budget_minor,
        currency,
    };
    state
        .actions
        .store()
        .upsert_autonomy_config(ctx.tenant_id, &config)
        .await
        .map_err(|error| ApiError::internal("save autonomy config", error))?;

    record_audit(
        &state,
        &ctx,
        Some(shop_id),
        "autopilot.config_updated",
        &json!({
            "shop_id": shop_id,
            "autonomy_level": config.level.as_str(),
            "max_daily_medium_changes": config.max_daily_medium_changes,
            "monthly_ai_budget_minor": config.monthly_ai_budget_minor,
            "currency": config.currency,
        }),
    )
    .await?;

    Ok(Redirect::to(&format!("/autopilot?shop_id={shop_id}")).into_response())
}

pub async fn autopilot_approve(
    State(state): State<AppState>,
    ctx: AuthContext,
    Path(execution_id): Path<i64>,
    Form(form): Form<ExecutionIdForm>,
) -> ApiResult<Response> {
    require_merchant(&ctx)?;
    require_write(&ctx)?;

    let shops = shops_for(&state, ctx.tenant_id).await?;
    let shop_id = parse_required_i64(form.shop_id.as_deref(), "shop_id").map_err(bad_field)?;
    require_shop(&shops, shop_id)?;

    match state
        .actions
        .approve(ctx.tenant_id, shop_id, execution_id)
        .await
    {
        Ok(_) => {
            record_audit(
                &state,
                &ctx,
                Some(shop_id),
                "autopilot.execution_approved",
                &json!({ "shop_id": shop_id, "execution_id": execution_id }),
            )
            .await?;
            Ok(Redirect::to(&format!("/autopilot?shop_id={shop_id}")).into_response())
        }
        Err(ActionError::NotAwaitingApproval(_)) => Err(ApiError::new(
            axum::http::StatusCode::CONFLICT,
            "execution is not awaiting approval",
        )),
        Err(error) => Err(ApiError::internal("approve execution", error)),
    }
}

pub async fn autopilot_undo(
    State(state): State<AppState>,
    ctx: AuthContext,
    Path(execution_id): Path<i64>,
    Form(form): Form<ExecutionIdForm>,
) -> ApiResult<Response> {
    require_merchant(&ctx)?;
    require_write(&ctx)?;

    let shops = shops_for(&state, ctx.tenant_id).await?;
    let shop_id = parse_required_i64(form.shop_id.as_deref(), "shop_id").map_err(bad_field)?;
    require_shop(&shops, shop_id)?;

    let actor = Actor::Human {
        user_id: ctx.user_id,
    };
    match state
        .actions
        .undo(ctx.tenant_id, &actor, shop_id, execution_id)
        .await
    {
        Ok(_) => {
            record_audit(
                &state,
                &ctx,
                Some(shop_id),
                "autopilot.execution_undone",
                &json!({ "shop_id": shop_id, "execution_id": execution_id }),
            )
            .await?;
            Ok(Redirect::to(&format!("/autopilot?shop_id={shop_id}")).into_response())
        }
        Err(ActionError::UndoNotAvailable(_)) | Err(ActionError::NotUndoable(_, _)) => {
            Err(ApiError::new(
                axum::http::StatusCode::CONFLICT,
                "execution cannot be undone",
            ))
        }
        Err(error) => Err(ApiError::internal("undo execution", error)),
    }
}
