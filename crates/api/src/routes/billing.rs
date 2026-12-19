use crate::auth::AuthContext;
use crate::routes::{nav, require_merchant, shops_for};
use crate::stripe::{
    checkout_idempotency_key, checkout_time_bucket, create_checkout_session, create_portal_session,
    get_subscription, verify_stripe_signature, STRIPE_DISABLED_MESSAGE,
    STRIPE_PRICE_DISABLED_MESSAGE, STRIPE_SIGNATURE_HEADER, STRIPE_WEBHOOK_DISABLED_MESSAGE,
};
use crate::templates::BillingTemplate;
use crate::{render, ApiError, ApiResult, AppState};
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use sc_core::TenantId;
use sc_db::repos::shops::ShopRow;
use sc_db::repos::subscriptions::{
    self, MerchantSubscriptionInput, MerchantSubscriptionRow, StripeEventApplyOutcome,
    StripeEventReceipt,
};
use serde::Deserialize;
use serde_json::{json, Value};

pub const STRIPE_BODY_LIMIT: usize = 256 * 1024;
pub const STRIPE_PROVIDER: &str = "stripe";
pub const PRO_PLAN_CODE: &str = "pro";

#[derive(Debug, Default, Deserialize)]
pub struct BillingQuery {
    pub checkout: Option<String>,
}

#[derive(Debug, Deserialize)]
struct StripeEvent {
    id: String,
    created: i64,
    #[serde(rename = "type")]
    kind: String,
    data: StripeEventData,
}

#[derive(Debug, Deserialize)]
struct StripeEventData {
    object: Value,
}

pub fn is_standalone_web_embed(shops: &[ShopRow]) -> bool {
    !shops.is_empty() && shops.iter().all(|shop| shop.platform == "web_embed")
}

pub fn require_owner(ctx: &AuthContext) -> ApiResult<()> {
    if ctx.role == "owner" {
        Ok(())
    } else {
        Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "only the tenant owner may manage subscription billing",
        ))
    }
}

fn require_standalone(shops: &[ShopRow]) -> ApiResult<()> {
    if is_standalone_web_embed(shops) {
        Ok(())
    } else {
        Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "Stripe billing is only available for standalone web_embed / WordPress tenants",
        ))
    }
}

fn require_checkout_config(state: &AppState) -> ApiResult<()> {
    if !state.config.stripe.is_configured() {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            STRIPE_DISABLED_MESSAGE,
        ));
    }
    if state.config.stripe.price_id_pro().is_none() {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            STRIPE_PRICE_DISABLED_MESSAGE,
        ));
    }
    Ok(())
}

fn require_portal_config(state: &AppState) -> ApiResult<()> {
    if state.config.stripe.is_configured() {
        Ok(())
    } else {
        Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            STRIPE_DISABLED_MESSAGE,
        ))
    }
}

fn platform_note(shops: &[ShopRow]) -> String {
    if shops.is_empty() {
        "Add a standalone web_embed / WordPress shop to enable Stripe billing. Shoptet and Shopify billing remain platform-managed.".to_string()
    } else if is_standalone_web_embed(shops) {
        "This standalone web_embed / WordPress tenant can use optional Stripe subscription billing."
            .to_string()
    } else {
        "Shoptet shops are billed by Shoptet; Shopify shops use the Shopify Billing API. Stripe checkout is not available for this tenant.".to_string()
    }
}

fn stripe_notice(state: &AppState, shops: &[ShopRow]) -> String {
    if !is_standalone_web_embed(shops) {
        return String::new();
    }
    if !state.config.stripe.is_configured() {
        return STRIPE_DISABLED_MESSAGE.to_string();
    }
    if state.config.stripe.price_id_pro().is_none() {
        return STRIPE_PRICE_DISABLED_MESSAGE.to_string();
    }
    String::new()
}

fn current_subscription(
    subscriptions: &[MerchantSubscriptionRow],
) -> Option<&MerchantSubscriptionRow> {
    subscriptions
        .iter()
        .find(|row| row.provider == STRIPE_PROVIDER)
        .or_else(|| subscriptions.first())
}

pub async fn page(
    State(state): State<AppState>,
    ctx: AuthContext,
    Query(query): Query<BillingQuery>,
) -> ApiResult<Response> {
    require_merchant(&ctx)?;
    let shops = shops_for(&state, ctx.tenant_id).await?;
    let subscriptions = subscriptions::list_subscriptions(&state.pool, ctx.tenant_id)
        .await
        .map_err(|error| ApiError::internal("list merchant subscriptions", error))?;
    let current = current_subscription(&subscriptions);
    let notice = match query.checkout.as_deref() {
        Some("success") => "Stripe Checkout completed. The subscription status will appear here after Stripe's signed webhook arrives.".to_string(),
        Some("canceled") => "Stripe Checkout was canceled; no subscription change was made.".to_string(),
        _ => String::new(),
    };
    let standalone = is_standalone_web_embed(&shops);
    let stripe_configured =
        state.config.stripe.is_configured() && state.config.stripe.price_id_pro().is_some();
    render(BillingTemplate {
        nav: nav(&ctx, &shops, "billing"),
        platform_note: platform_note(&shops),
        stripe_notice: stripe_notice(&state, &shops),
        notice,
        has_subscription: current.is_some(),
        provider: current
            .map(|row| row.provider.clone())
            .unwrap_or_else(|| "none".to_string()),
        plan_code: current
            .map(|row| row.plan_code.clone())
            .unwrap_or_else(|| "free".to_string()),
        status: current
            .map(|row| row.status.clone())
            .unwrap_or_else(|| "not subscribed".to_string()),
        current_period_end: current
            .and_then(|row| row.current_period_end)
            .map(|date| date.format("%Y-%m-%d %H:%M UTC").to_string())
            .unwrap_or_else(|| "—".to_string()),
        standalone_web_embed: standalone,
        stripe_configured,
        can_manage: ctx.role == "owner",
    })
}

fn upstream_error(context: &str, error: impl std::fmt::Display) -> ApiError {
    tracing::warn!(error = %error, context, "Stripe API request failed");
    ApiError::new(
        StatusCode::BAD_GATEWAY,
        "Stripe could not create the billing session",
    )
}

fn reconciliation_error(error: impl std::fmt::Display) -> ApiError {
    tracing::warn!(error = %error, "Stripe subscription reconciliation failed");
    ApiError::new(
        StatusCode::BAD_GATEWAY,
        "Stripe could not reconcile the subscription",
    )
}

pub async fn checkout(State(state): State<AppState>, ctx: AuthContext) -> ApiResult<Response> {
    require_owner(&ctx)?;
    let shops = shops_for(&state, ctx.tenant_id).await?;
    require_standalone(&shops)?;
    require_checkout_config(&state)?;
    let base = state.config.public_base_url.trim_end_matches('/');
    let success_url = format!("{base}/billing?checkout=success");
    let cancel_url = format!("{base}/billing?checkout=canceled");
    let time_bucket = checkout_time_bucket(Utc::now().timestamp());
    let idempotency_key = checkout_idempotency_key(ctx.tenant_id, PRO_PLAN_CODE, time_bucket)
        .map_err(|error| ApiError::internal("create Stripe Checkout idempotency key", error))?;
    let url = create_checkout_session(
        &state.config.stripe,
        ctx.tenant_id,
        &success_url,
        &cancel_url,
        &idempotency_key,
    )
    .await
    .map_err(|error| upstream_error("create Stripe Checkout", error))?;
    Ok(Redirect::to(&url).into_response())
}

pub async fn portal(State(state): State<AppState>, ctx: AuthContext) -> ApiResult<Response> {
    require_owner(&ctx)?;
    let shops = shops_for(&state, ctx.tenant_id).await?;
    require_standalone(&shops)?;
    require_portal_config(&state)?;
    let subscription = subscriptions::get_subscription(&state.pool, ctx.tenant_id, STRIPE_PROVIDER)
        .await
        .map_err(|error| ApiError::internal("load Stripe subscription", error))?;
    let customer = subscription
        .as_ref()
        .and_then(|row| row.external_customer_id.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::CONFLICT,
                "No Stripe customer is associated with this tenant yet",
            )
        })?;
    let return_url = format!(
        "{}/billing",
        state.config.public_base_url.trim_end_matches('/')
    );
    let url = create_portal_session(&state.config.stripe, customer, &return_url)
        .await
        .map_err(|error| upstream_error("create Stripe Customer Portal", error))?;
    Ok(Redirect::to(&url).into_response())
}

fn accepted() -> Response {
    (StatusCode::OK, Json(json!({ "status": "accepted" }))).into_response()
}

fn ignored() -> Response {
    (StatusCode::OK, Json(json!({ "status": "ignored" }))).into_response()
}

fn string_value(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) => {
            let text = text.trim();
            (!text.is_empty()).then(|| text.to_string())
        }
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn id_value(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Object(object) => string_value(object.get("id")),
        other => string_value(Some(other)),
    }
}

fn metadata_value(object: &Value, key: &str) -> Option<String> {
    object
        .get("metadata")
        .and_then(Value::as_object)
        .and_then(|metadata| metadata.get(key))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn tenant_reference(object: &Value) -> Option<TenantId> {
    string_value(object.get("client_reference_id"))
        .or_else(|| metadata_value(object, "tenant_id"))
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|value| *value > 0)
        .map(TenantId)
}

fn plan_code(object: &Value) -> Option<String> {
    metadata_value(object, "plan_code").or_else(|| metadata_value(object, "plan"))
}

fn mapped_status(object: &Value, deleted: bool) -> Option<String> {
    if deleted {
        return Some("canceled".to_string());
    }
    let status = string_value(object.get("status"))?.to_ascii_lowercase();
    match status.as_str() {
        "trialing" | "active" | "past_due" | "canceled" => Some(status),
        "unpaid" | "incomplete" => Some("past_due".to_string()),
        "incomplete_expired" => Some("canceled".to_string()),
        _ => None,
    }
}

fn checkout_reconciled_status(session: &Value, subscription: &Value) -> Option<String> {
    let status = mapped_status(subscription, false)?;
    let payment_pending = string_value(session.get("payment_status"))
        .map(|value| value.to_ascii_lowercase())
        .is_some_and(|value| matches!(value.as_str(), "unpaid" | "pending" | "processing"));
    if payment_pending && matches!(status.as_str(), "trialing" | "active") {
        Some("past_due".to_string())
    } else {
        Some(status)
    }
}

fn unix_time(value: Option<&Value>) -> Option<DateTime<Utc>> {
    let seconds = match value? {
        Value::Number(number) => number.as_i64()?,
        Value::String(text) => text.trim().parse::<i64>().ok()?,
        _ => return None,
    };
    DateTime::<Utc>::from_timestamp(seconds, 0)
}

fn period_end(object: &Value) -> Option<DateTime<Utc>> {
    unix_time(object.get("current_period_end")).or_else(|| {
        object
            .get("items")
            .and_then(|items| items.get("data"))
            .and_then(Value::as_array)
            .and_then(|rows| {
                rows.iter()
                    .find_map(|row| unix_time(row.get("current_period_end")))
            })
    })
}

async fn standalone_tenant(state: &AppState, tenant_id: TenantId) -> ApiResult<bool> {
    let shops = shops_for(state, tenant_id).await?;
    Ok(is_standalone_web_embed(&shops))
}

fn webhook_tenant(
    existing: Option<&MerchantSubscriptionRow>,
    reference: Option<TenantId>,
) -> Option<TenantId> {
    match (existing, reference) {
        (Some(row), Some(reference)) if row.tenant_id != reference.as_i64() => None,
        (Some(row), _) => Some(TenantId(row.tenant_id)),
        (None, reference) => reference,
    }
}

async fn store_stripe_event(
    state: &AppState,
    tenant_id: TenantId,
    receipt: &StripeEventReceipt,
    input: &MerchantSubscriptionInput,
) -> ApiResult<Response> {
    let outcome = subscriptions::apply_stripe_event(&state.pool, tenant_id, receipt, input)
        .await
        .map_err(|error| ApiError::internal("store reconciled Stripe subscription", error))?;
    match outcome {
        StripeEventApplyOutcome::Applied(_) | StripeEventApplyOutcome::Duplicate => Ok(accepted()),
        StripeEventApplyOutcome::Stale => Ok(ignored()),
    }
}

async fn checkout_completed(
    state: &AppState,
    receipt: &StripeEventReceipt,
    object: &Value,
) -> ApiResult<Response> {
    let customer = id_value(object.get("customer"))
        .ok_or_else(|| ApiError::bad_request("Stripe Checkout session has no customer"))?;
    let subscription_id = id_value(object.get("subscription"))
        .ok_or_else(|| ApiError::bad_request("Stripe Checkout session has no subscription"))?;
    let existing =
        subscriptions::lookup_by_external_ids(&state.pool, Some(&customer), Some(&subscription_id))
            .await
            .map_err(|error| ApiError::internal("resolve Stripe Checkout subscription", error))?;
    let reference = tenant_reference(object);
    let Some(tenant_id) = webhook_tenant(existing.as_ref(), reference) else {
        return Ok(ignored());
    };
    if !standalone_tenant(state, tenant_id).await? {
        return Ok(ignored());
    }
    let subscription = get_subscription(&state.config.stripe, &subscription_id)
        .await
        .map_err(reconciliation_error)?;
    let reconciled_id = id_value(subscription.get("id"))
        .ok_or_else(|| reconciliation_error("Stripe response has no subscription id"))?;
    let reconciled_customer = id_value(subscription.get("customer"))
        .ok_or_else(|| reconciliation_error("Stripe response has no customer"))?;
    if reconciled_id != subscription_id || reconciled_customer != customer {
        return Err(reconciliation_error(
            "Stripe returned a different subscription identity",
        ));
    }
    if tenant_reference(&subscription).is_some_and(|reference| reference != tenant_id) {
        return Ok(ignored());
    }
    let Some(status) = checkout_reconciled_status(object, &subscription) else {
        return Ok(ignored());
    };
    let input = MerchantSubscriptionInput {
        provider: STRIPE_PROVIDER.to_string(),
        external_customer_id: Some(customer),
        external_subscription_id: Some(subscription_id),
        plan_code: plan_code(&subscription)
            .or_else(|| plan_code(object))
            .unwrap_or_else(|| PRO_PLAN_CODE.to_string()),
        status,
        current_period_end: period_end(&subscription).or_else(|| period_end(object)),
    };
    store_stripe_event(state, tenant_id, receipt, &input).await
}

async fn subscription_changed(
    state: &AppState,
    receipt: &StripeEventReceipt,
    object: &Value,
    deleted: bool,
) -> ApiResult<Response> {
    let subscription_id = id_value(object.get("id"))
        .ok_or_else(|| ApiError::bad_request("Stripe subscription has no id"))?;
    let customer = id_value(object.get("customer"));
    let existing = subscriptions::lookup_by_external_ids(
        &state.pool,
        customer.as_deref(),
        Some(&subscription_id),
    )
    .await
    .map_err(|error| ApiError::internal("resolve Stripe subscription", error))?;
    let reference = tenant_reference(object);
    let Some(tenant_id) = webhook_tenant(existing.as_ref(), reference) else {
        return Ok(ignored());
    };
    if !standalone_tenant(state, tenant_id).await? {
        return Ok(ignored());
    }
    let Some(status) = mapped_status(object, deleted) else {
        return Ok(ignored());
    };
    let input = MerchantSubscriptionInput {
        provider: STRIPE_PROVIDER.to_string(),
        external_customer_id: customer,
        external_subscription_id: Some(subscription_id),
        plan_code: plan_code(object)
            .or_else(|| existing.as_ref().map(|row| row.plan_code.clone()))
            .unwrap_or_else(|| PRO_PLAN_CODE.to_string()),
        status,
        current_period_end: period_end(object),
    };
    store_stripe_event(state, tenant_id, receipt, &input).await
}

pub async fn stripe_webhook(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    if body.len() > STRIPE_BODY_LIMIT {
        return Err(ApiError::too_large("Stripe webhook body is too large"));
    }
    let secret = state.config.stripe.webhook_secret().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            STRIPE_WEBHOOK_DISABLED_MESSAGE,
        )
    })?;
    let signature = headers
        .get(STRIPE_SIGNATURE_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if !verify_stripe_signature(secret, body.as_ref(), signature, Utc::now().timestamp()) {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "invalid Stripe webhook signature",
        ));
    }
    let event: StripeEvent = serde_json::from_slice(&body)
        .map_err(|_| ApiError::bad_request("malformed Stripe webhook payload"))?;
    if event.id.trim().is_empty() {
        return Err(ApiError::bad_request("Stripe webhook event has no id"));
    }
    let event_created = DateTime::from_timestamp(event.created, 0)
        .ok_or_else(|| ApiError::bad_request("Stripe webhook event has an invalid created time"))?;
    let receipt = StripeEventReceipt {
        event_id: event.id.clone(),
        event_type: event.kind.clone(),
        event_created,
    };
    match event.kind.trim() {
        "checkout.session.completed" => {
            checkout_completed(&state, &receipt, &event.data.object).await
        }
        "customer.subscription.updated" => {
            subscription_changed(&state, &receipt, &event.data.object, false).await
        }
        "customer.subscription.deleted" => {
            subscription_changed(&state, &receipt, &event.data.object, true).await
        }
        _ => Ok(ignored()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use crate::stripe::StripeConfig;
    use askama::Template;

    fn shop(platform: &str) -> ShopRow {
        ShopRow {
            id: 1,
            tenant_id: 7,
            platform: platform.to_string(),
            external_id: "shop".to_string(),
            time_zone: "UTC".to_string(),
            currency: "EUR".to_string(),
            kill_switch: false,
        }
    }

    fn state(stripe: StripeConfig) -> AppState {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://user:pass@127.0.0.1:1/db")
            .expect("lazy pool");
        let config = AppConfig {
            stripe,
            ..AppConfig::for_tests(
                "127.0.0.1:0",
                "postgres://user:pass@127.0.0.1:1/db",
                sc_analytics::ClickHouseConfig::from_env(),
                "/tmp/sc-api-billing-test",
            )
        };
        AppState::new(pool, config.clickhouse.client(), config)
    }

    fn template(standalone_web_embed: bool, stripe_configured: bool) -> BillingTemplate {
        BillingTemplate {
            nav: crate::templates::Nav {
                tenant_id: 7,
                role: "owner".to_string(),
                kill_switch: false,
                active: "billing".to_string(),
                embed_url: "/dashboard/shops/1/embed".to_string(),
            },
            platform_note: platform_note(&[shop(if standalone_web_embed {
                "web_embed"
            } else {
                "shoptet"
            })]),
            stripe_notice: String::new(),
            notice: String::new(),
            has_subscription: true,
            provider: "stripe".to_string(),
            plan_code: "pro".to_string(),
            status: "active".to_string(),
            current_period_end: "2027-01-01 00:00 UTC".to_string(),
            standalone_web_embed,
            stripe_configured,
            can_manage: true,
        }
    }

    #[test]
    fn only_standalone_web_embed_tenants_are_eligible() {
        assert!(is_standalone_web_embed(&[shop("web_embed")]));
        assert!(is_standalone_web_embed(&[
            shop("web_embed"),
            shop("web_embed")
        ]));
        assert!(!is_standalone_web_embed(&[]));
        assert!(!is_standalone_web_embed(&[shop("shoptet")]));
        assert!(!is_standalone_web_embed(&[shop("shopify")]));
        assert!(!is_standalone_web_embed(&[
            shop("web_embed"),
            shop("shoptet")
        ]));
    }

    #[test]
    fn only_the_owner_can_manage_subscription_billing() {
        assert!(require_owner(&AuthContext::new(1, TenantId(7), "owner", None)).is_ok());
        for role in ["admin", "editor", "viewer", "agency", "sponsor"] {
            assert_eq!(
                require_owner(&AuthContext::new(1, TenantId(7), role, None))
                    .expect_err("not owner")
                    .status,
                StatusCode::FORBIDDEN,
                "{role}"
            );
        }
    }

    #[test]
    fn billing_template_shows_stripe_actions_only_for_eligible_owner() {
        let eligible = template(true, true).render().expect("render billing");
        assert!(eligible.contains("action=\"/billing/checkout\""));
        assert!(eligible.contains("action=\"/billing/portal\""));
        assert!(eligible.contains("Upgrade"));
        assert!(eligible.contains("Manage Subscription"));
        assert!(eligible.contains("active"));

        let platform = template(false, true).render().expect("render platform");
        assert!(!platform.contains("action=\"/billing/checkout\""));
        assert!(platform.contains("billed by Shoptet"));
        assert!(platform.contains("Shopify Billing API"));

        let disabled = template(true, false).render().expect("render disabled");
        assert!(!disabled.contains("action=\"/billing/checkout\""));
    }

    #[test]
    fn stripe_status_and_period_mapping_is_bounded() {
        assert_eq!(
            mapped_status(&json!({"status": "past_due"}), false).as_deref(),
            Some("past_due")
        );
        assert_eq!(
            mapped_status(&json!({"status": "unpaid"}), false).as_deref(),
            Some("past_due")
        );
        assert_eq!(
            mapped_status(&json!({"status": "active"}), true).as_deref(),
            Some("canceled")
        );
        assert!(mapped_status(&json!({"status": "paused"}), false).is_none());
        assert_eq!(
            checkout_reconciled_status(
                &json!({"payment_status": "unpaid"}),
                &json!({"status": "active"}),
            )
            .as_deref(),
            Some("past_due")
        );
        assert_eq!(
            checkout_reconciled_status(
                &json!({"payment_status": "pending"}),
                &json!({"status": "trialing"}),
            )
            .as_deref(),
            Some("past_due")
        );
        assert_eq!(
            checkout_reconciled_status(
                &json!({"payment_status": "paid"}),
                &json!({"status": "incomplete"}),
            )
            .as_deref(),
            Some("past_due")
        );
        assert_eq!(
            checkout_reconciled_status(
                &json!({"payment_status": "paid"}),
                &json!({"status": "active"}),
            )
            .as_deref(),
            Some("active")
        );
        assert_eq!(
            checkout_reconciled_status(
                &json!({"payment_status": "no_payment_required"}),
                &json!({"status": "trialing"}),
            )
            .as_deref(),
            Some("trialing")
        );
        assert!(checkout_reconciled_status(
            &json!({"payment_status": "unpaid"}),
            &json!({"status": "complete"}),
        )
        .is_none());
        assert_eq!(
            period_end(&json!({"current_period_end": 1_767_225_600})).map(|date| date.timestamp()),
            Some(1_767_225_600)
        );
        assert_eq!(
            tenant_reference(&json!({"metadata": {"tenant_id": "42"}})),
            Some(TenantId(42))
        );
    }

    #[tokio::test]
    async fn disabled_stripe_configuration_has_clear_errors() {
        let disabled = state(StripeConfig::disabled());
        assert_eq!(
            require_checkout_config(&disabled)
                .expect_err("disabled")
                .status,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            require_portal_config(&disabled)
                .expect_err("disabled")
                .status,
            StatusCode::SERVICE_UNAVAILABLE
        );
        let no_price = state(StripeConfig::new(Some("sk-test".to_string()), None, None));
        assert_eq!(
            require_checkout_config(&no_price)
                .expect_err("missing price")
                .message,
            STRIPE_PRICE_DISABLED_MESSAGE
        );
    }

    #[tokio::test]
    async fn invalid_webhook_signature_is_rejected_before_postgres_or_json() {
        let state = state(StripeConfig::new(
            None,
            Some("whsec-test".to_string()),
            None,
        ));
        let mut headers = HeaderMap::new();
        headers.insert(
            STRIPE_SIGNATURE_HEADER,
            "t=1,v1=bad".parse().expect("header"),
        );
        let error = stripe_webhook(
            State(state),
            headers,
            Bytes::from_static(b"this is not JSON"),
        )
        .await
        .expect_err("invalid signature");
        assert_eq!(error.status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn unconfigured_webhook_is_disabled_without_postgres() {
        let error = stripe_webhook(
            State(state(StripeConfig::disabled())),
            HeaderMap::new(),
            Bytes::from_static(b"{}"),
        )
        .await
        .expect_err("disabled webhook");
        assert_eq!(error.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(error.message, STRIPE_WEBHOOK_DISABLED_MESSAGE);
    }
}
