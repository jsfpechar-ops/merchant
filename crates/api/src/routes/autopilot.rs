//! Grounded Advisor and Autopilot Control Center dashboard pages (`11a`).
//!
//! Two guarantees live here. Every page is merchant-only (`require_merchant`): a `sponsor`
//! session sees its own proof report and nothing else. And every mutation goes through the
//! action layer (`state.actions`), so the policy engine decides and `action_executions` stays
//! append-only; these routes only render HTML forms and map action errors to HTTP statuses.
//!
//! Both pages are plain server-rendered HTML with zero JavaScript, so the strict CSP
//! (`auth::security_headers`) and the CSRF gate apply unchanged. All Askama interpolations are
//! escaped: advisor answers, tool outputs, diffs and reasons carry untrusted shop text.

use crate::auth::AuthContext;
use crate::forms::parse_required_i64;
use crate::read_model::ApiReadDataSource;
use crate::routes::{
    nav_for_shop, record_audit, require_merchant, require_shop, require_write, shop_options,
    shops_for,
};
use crate::templates::{
    AdvisorAnswerView, AdvisorTemplate, AdvisorToolCallView, AutopilotTemplate, ExecutionViewRow,
};
use crate::{format_money, render, ApiError, ApiResult, AppState};
use axum::extract::{Form, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use sc_actions::{ActionError, Actor, AutonomyConfig, AutonomyLevel, ExecutionRecord};
use sc_advisor::{Advisor, AdvisorRequest};
use sc_db::repos::shops::ShopRow;
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

/// The only autonomy levels Postgres `0015_` accepts:
/// `CHECK (autonomy_level IN ('advisor', 'copilot', 'autopilot'))`. `'off'` is never valid.
const AUTONOMY_LEVELS: [&str; 3] = ["advisor", "copilot", "autopilot"];

/// Upper bound from the same migration: `CHECK (max_daily_medium_changes BETWEEN 0 AND 50)`.
const MAX_DAILY_MEDIUM_CHANGES_MAX: i64 = 50;

#[derive(Debug, Clone, Deserialize)]
pub struct ShopQuery {
    #[serde(default)]
    pub shop_id: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AdvisorAskForm {
    #[serde(default)]
    pub shop_id: Option<String>,
    #[serde(default)]
    pub question: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AutopilotConfigForm {
    #[serde(default)]
    pub shop_id: Option<String>,
    #[serde(default)]
    pub autonomy_level: Option<String>,
    #[serde(default)]
    pub max_daily_medium_changes: Option<String>,
    #[serde(default)]
    pub monthly_ai_budget_minor: Option<String>,
    #[serde(default)]
    pub currency: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ExecutionForm {
    #[serde(default)]
    pub shop_id: Option<String>,
}

/// Parses and validates the autonomy level against the three values the `0015_` migration
/// accepts. Anything else — including `'off'` — is a `400` before the database ever sees it.
pub fn parse_autonomy_level(raw: Option<&str>) -> ApiResult<AutonomyLevel> {
    let value = raw.unwrap_or_default().trim();
    AutonomyLevel::from_db(value).ok_or_else(|| {
        ApiError::bad_request(format!(
            "autonomy_level must be one of: {}",
            AUTONOMY_LEVELS.join(", ")
        ))
    })
}

/// `CHECK (max_daily_medium_changes BETWEEN 0 AND 50)` from the `0015_` migration.
pub fn parse_max_daily_medium_changes(raw: Option<&str>) -> ApiResult<u32> {
    let value =
        parse_required_i64(raw, "max_daily_medium_changes").map_err(ApiError::bad_request)?;
    if !(0..=MAX_DAILY_MEDIUM_CHANGES_MAX).contains(&value) {
        return Err(ApiError::bad_request(format!(
            "max_daily_medium_changes must be between 0 and {MAX_DAILY_MEDIUM_CHANGES_MAX}"
        )));
    }
    u32::try_from(value).map_err(|_| {
        ApiError::bad_request(format!(
            "max_daily_medium_changes must be between 0 and {MAX_DAILY_MEDIUM_CHANGES_MAX}"
        ))
    })
}

/// `CHECK (monthly_ai_budget_minor >= 0)` from the `0015_` migration. Money is integer minor
/// units, never a float (`AGENTS.md` §4).
pub fn parse_monthly_ai_budget_minor(raw: Option<&str>) -> ApiResult<i64> {
    let value =
        parse_required_i64(raw, "monthly_ai_budget_minor").map_err(ApiError::bad_request)?;
    if value < 0 {
        return Err(ApiError::bad_request(
            "monthly_ai_budget_minor must be greater than or equal to 0",
        ));
    }
    Ok(value)
}

/// A 3-letter ISO-4217 code, matching the `CHAR(3)` column in `0015_`. Unlike the optional
/// currency on a shop-creation form, the autonomy config requires an explicit code: a missing
/// value is a `400`, never a silent default.
pub fn parse_currency_code(raw: Option<&str>) -> ApiResult<String> {
    let value = raw.unwrap_or_default().trim();
    if value.is_empty() {
        return Err(ApiError::bad_request("currency is required"));
    }
    crate::forms::parse_currency(Some(value)).map_err(ApiError::bad_request)
}

/// Builds the grounded answer card from an Advisor answer. Every field stays plain text; Askama
/// escapes all interpolations, so untrusted shop and product text can never become markup.
fn advisor_answer_view(answer: &sc_advisor::AdvisorAnswer) -> AdvisorAnswerView {
    AdvisorAnswerView {
        answer: answer.text.clone(),
        grounded: answer.grounded,
        degraded: answer.degraded,
        blocked_numbers: answer.blocked_numbers.clone(),
        disclosures: answer.disclosures.clone(),
        tool_calls: answer
            .tool_calls
            .iter()
            .map(|call| AdvisorToolCallView {
                name: call.name.clone(),
                ok: if call.ok { "ok" } else { "failed" }.to_string(),
                error: call.error.clone().unwrap_or_default(),
            })
            .collect(),
    }
}

/// `can_approve` and `can_undo` are decided here from the record state and the session role, so
/// the template never decides whether a mutation is allowed. The action layer re-checks both on
/// the POST, so a forged form submission still fails with `409`.
fn execution_rows(records: &[ExecutionRecord], can_write: bool) -> Vec<ExecutionViewRow> {
    records
        .iter()
        .map(|record| {
            let can_approve = can_write && record.state == "awaiting_approval";
            let can_undo = can_write
                && record.has_undo()
                && matches!(record.state.as_str(), "applied" | "verifying" | "kept");
            ExecutionViewRow {
                id: record.id,
                action_name: record.action_name.clone(),
                risk_class: record.risk_class.clone(),
                actor: record.actor.clone(),
                state: record.state.clone(),
                reason: record.reason.clone(),
                created_at: record.created_at.format("%Y-%m-%d %H:%M UTC").to_string(),
                can_approve,
                can_undo,
            }
        })
        .collect()
}

fn render_advisor(
    state: &AppState,
    ctx: &AuthContext,
    shops: &[ShopRow],
    shop_id: Option<i64>,
    question: String,
    answer: Option<AdvisorAnswerView>,
    error: String,
) -> ApiResult<Response> {
    render(AdvisorTemplate {
        nav: nav_for_shop(ctx, shops, "advisor", shop_id),
        shop_options: shop_options(shops, shop_id),
        shop_id: shop_id.map(|id| id.to_string()).unwrap_or_default(),
        has_shops: !shops.is_empty(),
        ai_enabled: state.ai.is_some(),
        question,
        answer,
        error,
    })
}

fn render_autopilot(
    ctx: &AuthContext,
    shops: &[ShopRow],
    shop_id: Option<i64>,
    config: Option<AutonomyConfig>,
    ai_spend_minor: i64,
    executions: Vec<ExecutionRecord>,
    error: String,
) -> ApiResult<Response> {
    let config = config
        .unwrap_or_else(|| AutonomyConfig::default_for(ctx.tenant_id, shop_id.unwrap_or_default()));
    let can_write = ctx.can_write();
    render(AutopilotTemplate {
        nav: nav_for_shop(ctx, shops, "autopilot", shop_id),
        shop_options: shop_options(shops, shop_id),
        shop_id: shop_id.map(|id| id.to_string()).unwrap_or_default(),
        has_shops: !shops.is_empty(),
        autonomy_level: config.level.as_str().to_string(),
        max_daily_medium_changes: config.max_daily_medium_changes.to_string(),
        monthly_ai_budget_minor: config.monthly_ai_budget_minor.to_string(),
        currency: config.currency.clone(),
        ai_spend_this_month: format_money(ai_spend_minor, &config.currency),
        can_write,
        executions: execution_rows(&executions, can_write),
        error,
    })
}

/// Resolves the selected shop: the explicit `?shop_id=` when it belongs to the tenant, else the
/// tenant's first shop, else `None` (the template renders a helpful empty state).
fn selected_shop(shops: &[ShopRow], requested: Option<i64>) -> ApiResult<Option<i64>> {
    match requested {
        Some(shop_id) => {
            require_shop(shops, shop_id)?;
            Ok(Some(shop_id))
        }
        None => Ok(shops.first().map(|shop| shop.id)),
    }
}

/// `GET /advisor`: the question form and, after a POST, the grounded answer card. A tenant with
/// no shops gets a `200` empty state pointing at `/shops`, not a `404`.
pub async fn advisor_page(
    State(state): State<AppState>,
    ctx: AuthContext,
    Query(query): Query<ShopQuery>,
) -> ApiResult<Response> {
    require_merchant(&ctx)?;
    let shops = shops_for(&state, ctx.tenant_id).await?;
    let shop_id = selected_shop(&shops, query.shop_id)?;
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

/// `POST /advisor/ask`: runs the same grounded Advisor as `POST /api/v1/advisor/ask` and renders
/// the answer card. When AI is not configured (`state.ai == None`) the page renders `200` with
/// the degraded banner instead of failing.
pub async fn advisor_ask(
    State(state): State<AppState>,
    ctx: AuthContext,
    Form(form): Form<AdvisorAskForm>,
) -> ApiResult<Response> {
    require_merchant(&ctx)?;
    // Validate everything that does not need the database first, so a malformed request fails
    // fast with a `400` instead of after a query.
    let shop_id =
        parse_required_i64(form.shop_id.as_deref(), "shop_id").map_err(ApiError::bad_request)?;
    let question = form
        .question
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_string();
    if question.is_empty() {
        return Err(ApiError::bad_request("question is required"));
    }
    let shops = shops_for(&state, ctx.tenant_id).await?;
    require_shop(&shops, shop_id)?;

    let answer = match state.advisor_models(ctx.tenant_id, shop_id).await {
        Some(model) => {
            let source = Arc::new(ApiReadDataSource::new(state.pool.clone(), state.ch.clone()));
            let advisor = Advisor::new(
                source,
                model,
                state.advisor_model_name().unwrap_or_default(),
            );
            match advisor
                .ask(&AdvisorRequest::new(
                    ctx.tenant_id,
                    shop_id,
                    question.clone(),
                ))
                .await
            {
                Ok(answer) => Some(advisor_answer_view(&answer)),
                Err(error) => {
                    return render_advisor(
                        &state,
                        &ctx,
                        &shops,
                        Some(shop_id),
                        question,
                        None,
                        format!("The Advisor could not answer: {error}"),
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

/// `GET /autopilot`: the autonomy config form, the monthly AI spend badge and the recent
/// `action_executions` table with Approve / Undo buttons.
pub async fn autopilot_page(
    State(state): State<AppState>,
    ctx: AuthContext,
    Query(query): Query<ShopQuery>,
) -> ApiResult<Response> {
    require_merchant(&ctx)?;
    let shops = shops_for(&state, ctx.tenant_id).await?;
    let shop_id = selected_shop(&shops, query.shop_id)?;

    let (config, spend, executions) = match shop_id {
        Some(shop_id) => {
            let config = state
                .actions
                .store()
                .autonomy_config(ctx.tenant_id, shop_id)
                .await
                .map_err(|error| ApiError::internal("load autonomy config", error))?;
            let spend = state
                .actions
                .store()
                .ai_spend_minor_this_month(ctx.tenant_id, shop_id)
                .await
                .map_err(|error| ApiError::internal("load AI spend", error))?;
            let executions = state
                .actions
                .activity(ctx.tenant_id, shop_id, 50)
                .await
                .map_err(|error| ApiError::internal("load action activity", error))?;
            (Some(config), spend, executions)
        }
        None => (None, 0, Vec::new()),
    };

    render_autopilot(
        &ctx,
        &shops,
        shop_id,
        config,
        spend,
        executions,
        String::new(),
    )
}

/// `POST /autopilot/config`: validates every field against the `0015_` CHECK constraints, then
/// persists through the action store and records an audit event.
pub async fn autopilot_config(
    State(state): State<AppState>,
    ctx: AuthContext,
    Form(form): Form<AutopilotConfigForm>,
) -> ApiResult<Response> {
    require_merchant(&ctx)?;
    require_write(&ctx)?;

    let shop_id =
        parse_required_i64(form.shop_id.as_deref(), "shop_id").map_err(ApiError::bad_request)?;
    let level = parse_autonomy_level(form.autonomy_level.as_deref())?;
    let max_daily = parse_max_daily_medium_changes(form.max_daily_medium_changes.as_deref())?;
    let budget_minor = parse_monthly_ai_budget_minor(form.monthly_ai_budget_minor.as_deref())?;
    let currency = parse_currency_code(form.currency.as_deref())?;

    let shops = shops_for(&state, ctx.tenant_id).await?;
    require_shop(&shops, shop_id)?;

    let config = AutonomyConfig {
        tenant_id: ctx.tenant_id.as_i64(),
        shop_id,
        level,
        max_daily_medium_changes: max_daily,
        monthly_ai_budget_minor: budget_minor,
        currency: currency.clone(),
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
            "autonomy_level": level.as_str(),
            "max_daily_medium_changes": max_daily,
            "monthly_ai_budget_minor": budget_minor,
            "currency": currency,
        }),
    )
    .await?;

    Ok(Redirect::to(&format!("/autopilot?shop_id={shop_id}")).into_response())
}

/// `POST /autopilot/executions/{execution_id}/approve`: applies a stored `awaiting_approval`
/// diff. Any other state is a `409`, never a silent no-op.
pub async fn approve_execution(
    State(state): State<AppState>,
    ctx: AuthContext,
    Path(execution_id): Path<i64>,
    Form(form): Form<ExecutionForm>,
) -> ApiResult<Response> {
    require_merchant(&ctx)?;
    require_write(&ctx)?;

    let shop_id =
        parse_required_i64(form.shop_id.as_deref(), "shop_id").map_err(ApiError::bad_request)?;
    let shops = shops_for(&state, ctx.tenant_id).await?;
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
                &json!({ "execution_id": execution_id, "shop_id": shop_id }),
            )
            .await?;
            Ok(Redirect::to(&format!("/autopilot?shop_id={shop_id}")).into_response())
        }
        Err(ActionError::NotAwaitingApproval(_)) => Err(ApiError::new(
            StatusCode::CONFLICT,
            "execution is not awaiting approval",
        )),
        Err(error) => Err(ApiError::internal("approve execution", error)),
    }
}

/// `POST /autopilot/executions/{execution_id}/undo`: restores the state an applied change
/// replaced. A missing undo payload or a non-undoable state is a `409`.
pub async fn undo_execution(
    State(state): State<AppState>,
    ctx: AuthContext,
    Path(execution_id): Path<i64>,
    Form(form): Form<ExecutionForm>,
) -> ApiResult<Response> {
    require_merchant(&ctx)?;
    require_write(&ctx)?;

    let shop_id =
        parse_required_i64(form.shop_id.as_deref(), "shop_id").map_err(ApiError::bad_request)?;
    let shops = shops_for(&state, ctx.tenant_id).await?;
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
                &json!({ "execution_id": execution_id, "shop_id": shop_id }),
            )
            .await?;
            Ok(Redirect::to(&format!("/autopilot?shop_id={shop_id}")).into_response())
        }
        Err(ActionError::UndoNotAvailable(_)) | Err(ActionError::NotUndoable(_, _)) => Err(
            ApiError::new(StatusCode::CONFLICT, "execution cannot be undone"),
        ),
        Err(error) => Err(ApiError::internal("undo execution", error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use askama::Template;
    use chrono::Utc;
    use sc_core::TenantId;

    #[test]
    fn autonomy_level_accepts_only_the_three_migration_values() {
        assert_eq!(
            parse_autonomy_level(Some("advisor")).expect("advisor"),
            AutonomyLevel::Advisor
        );
        assert_eq!(
            parse_autonomy_level(Some("copilot")).expect("copilot"),
            AutonomyLevel::Copilot
        );
        assert_eq!(
            parse_autonomy_level(Some("autopilot")).expect("autopilot"),
            AutonomyLevel::Autopilot
        );

        for rejected in ["off", "", "OFF", "Advisor", " full ", "none"] {
            assert_eq!(
                parse_autonomy_level(Some(rejected))
                    .expect_err(rejected)
                    .status,
                StatusCode::BAD_REQUEST,
                "{rejected:?} must be rejected"
            );
        }
        assert_eq!(
            parse_autonomy_level(None).expect_err("missing").status,
            StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn max_daily_medium_changes_is_bounded_by_the_migration_check() {
        assert_eq!(parse_max_daily_medium_changes(Some("0")).expect("zero"), 0);
        assert_eq!(parse_max_daily_medium_changes(Some("50")).expect("max"), 50);
        assert_eq!(parse_max_daily_medium_changes(Some("5")).expect("mid"), 5);

        for rejected in ["99", "-1", "51", "abc", ""] {
            assert_eq!(
                parse_max_daily_medium_changes(Some(rejected))
                    .expect_err(rejected)
                    .status,
                StatusCode::BAD_REQUEST,
                "{rejected:?} must be rejected"
            );
        }
        assert_eq!(
            parse_max_daily_medium_changes(None)
                .expect_err("missing")
                .status,
            StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn monthly_ai_budget_is_non_negative_integer_minor_units() {
        assert_eq!(parse_monthly_ai_budget_minor(Some("0")).expect("zero"), 0);
        assert_eq!(
            parse_monthly_ai_budget_minor(Some("5000")).expect("positive"),
            5000
        );

        for rejected in ["-1", "-100", "abc", "1.5", ""] {
            assert_eq!(
                parse_monthly_ai_budget_minor(Some(rejected))
                    .expect_err(rejected)
                    .status,
                StatusCode::BAD_REQUEST,
                "{rejected:?} must be rejected"
            );
        }
        assert_eq!(
            parse_monthly_ai_budget_minor(None)
                .expect_err("missing")
                .status,
            StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn currency_is_a_three_letter_iso_code() {
        assert_eq!(parse_currency_code(Some("EUR")).expect("EUR"), "EUR");
        assert_eq!(parse_currency_code(Some("czk")).expect("czk"), "CZK");
        for rejected in ["EU", "EURO", "E1R", ""] {
            assert_eq!(
                parse_currency_code(Some(rejected))
                    .expect_err(rejected)
                    .status,
                StatusCode::BAD_REQUEST,
                "{rejected:?} must be rejected"
            );
        }
    }

    fn record(id: i64, state: &str, has_undo: bool) -> ExecutionRecord {
        ExecutionRecord {
            id,
            shop_id: 7,
            action_name: "pause".to_string(),
            risk_class: "low".to_string(),
            actor: "autopilot".to_string(),
            state: state.to_string(),
            state_version: 1,
            input: serde_json::Value::Null,
            diff: serde_json::Value::Null,
            evidence: serde_json::Value::Null,
            reason: String::new(),
            undo_payload: has_undo.then(|| serde_json::json!({ "changes": [] })),
            created_at: Utc::now(),
        }
    }

    #[test]
    fn only_awaiting_approval_rows_offer_approve_and_only_undoable_rows_offer_undo() {
        let rows = execution_rows(
            &[
                record(1, "awaiting_approval", true),
                record(2, "applied", true),
                record(3, "applied", false),
                record(4, "proposed", true),
                record(5, "undone", true),
                record(6, "rejected", false),
            ],
            true,
        );
        assert!(rows[0].can_approve, "awaiting_approval can be approved");
        assert!(!rows[0].can_undo, "awaiting_approval cannot be undone");
        assert!(!rows[1].can_approve);
        assert!(rows[1].can_undo, "applied with payload can be undone");
        assert!(
            !rows[2].can_undo,
            "applied without payload cannot be undone"
        );
        assert!(!rows[3].can_approve && !rows[3].can_undo);
        assert!(!rows[4].can_undo, "already undone");
        assert!(!rows[5].can_approve && !rows[5].can_undo);
    }

    #[test]
    fn a_read_only_session_never_offers_approve_or_undo() {
        let rows = execution_rows(
            &[
                record(1, "awaiting_approval", true),
                record(2, "applied", true),
            ],
            false,
        );
        assert!(!rows[0].can_approve);
        assert!(!rows[1].can_undo);
    }

    fn nav() -> crate::templates::Nav {
        crate::templates::Nav {
            tenant_id: 1,
            role: "owner".to_string(),
            kill_switch: false,
            active: "advisor".to_string(),
            embed_url: String::new(),
        }
    }

    #[test]
    fn advisor_page_renders_empty_state_without_shops() {
        let template = AdvisorTemplate {
            nav: nav(),
            shop_options: Vec::new(),
            shop_id: String::new(),
            has_shops: false,
            ai_enabled: false,
            question: String::new(),
            answer: None,
            error: String::new(),
        };
        let html = template.render().expect("render advisor empty state");
        assert!(html.contains("/shops"), "empty state points to /shops");
        assert!(!html.contains("<script"), "no inline script");
    }

    #[test]
    fn advisor_page_renders_degraded_banner_without_ai() {
        let template = AdvisorTemplate {
            nav: nav(),
            shop_options: vec![crate::templates::ShopOption {
                id: 7,
                label: "shop (shoptet)".to_string(),
                selected: true,
            }],
            shop_id: "7".to_string(),
            has_shops: true,
            ai_enabled: false,
            question: String::new(),
            answer: None,
            error: String::new(),
        };
        let html = template.render().expect("render degraded advisor");
        assert!(html.contains("not configured"), "degraded banner is shown");
        assert!(!html.contains("<script"), "no inline script");
        assert!(!html.contains("|safe"), "no safe filter");
    }

    #[test]
    fn advisor_answer_card_escapes_untrusted_text() {
        let template = AdvisorTemplate {
            nav: nav(),
            shop_options: vec![crate::templates::ShopOption {
                id: 7,
                label: "shop (shoptet)".to_string(),
                selected: true,
            }],
            shop_id: "7".to_string(),
            has_shops: true,
            ai_enabled: true,
            question: "why?".to_string(),
            answer: Some(AdvisorAnswerView {
                answer: "<script>alert(1)</script> clicks dropped".to_string(),
                grounded: false,
                degraded: false,
                blocked_numbers: vec!["99%".to_string()],
                disclosures: vec!["AI assistant".to_string()],
                tool_calls: vec![AdvisorToolCallView {
                    name: "get_shop_overview".to_string(),
                    ok: "ok".to_string(),
                    error: String::new(),
                }],
            }),
            error: String::new(),
        };
        let html = template.render().expect("render answer card");
        assert!(
            !html.contains("<script>alert(1)</script>"),
            "untrusted answer text is escaped"
        );
        assert!(
            html.contains("&#60;script&#62;"),
            "escaped markup is visible as text"
        );
        assert!(html.contains("Blocked figures"));
        assert!(html.contains("get_shop_overview"));
    }

    #[test]
    fn autopilot_page_renders_empty_state_without_shops() {
        let template = AutopilotTemplate {
            nav: nav(),
            shop_options: Vec::new(),
            shop_id: String::new(),
            has_shops: false,
            autonomy_level: "copilot".to_string(),
            max_daily_medium_changes: "5".to_string(),
            monthly_ai_budget_minor: "0".to_string(),
            currency: "EUR".to_string(),
            ai_spend_this_month: "0,00 EUR".to_string(),
            can_write: true,
            executions: Vec::new(),
            error: String::new(),
        };
        let html = template.render().expect("render autopilot empty state");
        assert!(html.contains("/shops"), "empty state points to /shops");
        assert!(!html.contains("<script"), "no inline script");
    }

    #[test]
    fn autopilot_page_renders_config_form_and_execution_rows() {
        let template = AutopilotTemplate {
            nav: nav(),
            shop_options: vec![crate::templates::ShopOption {
                id: 7,
                label: "shop (shoptet)".to_string(),
                selected: true,
            }],
            shop_id: "7".to_string(),
            has_shops: true,
            autonomy_level: "autopilot".to_string(),
            max_daily_medium_changes: "10".to_string(),
            monthly_ai_budget_minor: "5000".to_string(),
            currency: "EUR".to_string(),
            ai_spend_this_month: "50,00 EUR".to_string(),
            can_write: true,
            executions: execution_rows(
                &[
                    record(1, "awaiting_approval", true),
                    record(2, "applied", true),
                ],
                true,
            ),
            error: String::new(),
        };
        let html = template.render().expect("render autopilot page");
        assert!(html.contains("/autopilot/config"));
        assert!(html.contains("/autopilot/executions/1/approve"));
        assert!(html.contains("/autopilot/executions/2/undo"));
        assert!(html.contains("50,00 EUR"));
        assert!(!html.contains("<script"), "no inline script");
        assert!(!html.contains("|safe"), "no safe filter");
    }

    #[test]
    fn autopilot_page_hides_mutation_forms_from_read_only_sessions() {
        let template = AutopilotTemplate {
            nav: nav(),
            shop_options: vec![crate::templates::ShopOption {
                id: 7,
                label: "shop (shoptet)".to_string(),
                selected: true,
            }],
            shop_id: "7".to_string(),
            has_shops: true,
            autonomy_level: "copilot".to_string(),
            max_daily_medium_changes: "5".to_string(),
            monthly_ai_budget_minor: "0".to_string(),
            currency: "EUR".to_string(),
            ai_spend_this_month: "0,00 EUR".to_string(),
            can_write: false,
            executions: execution_rows(&[record(1, "awaiting_approval", true)], false),
            error: String::new(),
        };
        let html = template.render().expect("render read-only autopilot");
        assert!(
            !html.contains("/autopilot/config\""),
            "no config form for a read-only session"
        );
        assert!(
            !html.contains("/approve"),
            "no approve button for a read-only session"
        );
        assert!(
            html.contains("read-only"),
            "explains why the form is hidden"
        );
    }

    #[test]
    fn a_sponsor_is_refused_and_a_viewer_cannot_write() {
        let sponsor = AuthContext::new(5, TenantId(1), "sponsor", Some(41));
        assert_eq!(
            require_merchant(&sponsor).expect_err("sponsor").status,
            StatusCode::FORBIDDEN
        );

        let viewer = AuthContext::new(5, TenantId(1), "viewer", None);
        assert!(require_merchant(&viewer).is_ok(), "viewer reads");
        assert_eq!(
            require_write(&viewer).expect_err("viewer write").status,
            StatusCode::FORBIDDEN
        );

        let owner = AuthContext::new(5, TenantId(1), "owner", None);
        assert!(require_merchant(&owner).is_ok());
        assert!(require_write(&owner).is_ok());
    }

    #[test]
    fn selected_shop_rejects_a_cross_tenant_shop() {
        let shops = vec![ShopRow {
            id: 1,
            tenant_id: 1,
            platform: "shoptet".to_string(),
            external_id: "a".to_string(),
            time_zone: "Europe/Prague".to_string(),
            currency: "CZK".to_string(),
            kill_switch: false,
        }];
        assert_eq!(selected_shop(&shops, None).expect("default"), Some(1));
        assert_eq!(selected_shop(&shops, Some(1)).expect("own"), Some(1));
        assert_eq!(
            selected_shop(&shops, Some(999))
                .expect_err("foreign shop")
                .status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(selected_shop(&[], None).expect("no shops"), None);
    }
}
