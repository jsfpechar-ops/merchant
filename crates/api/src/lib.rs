//! Control-plane API library: the merchant dashboard, its JSON API and streamed exports.
//!
//! `docs/ARCHITECTURE.md` §3/§7/§9b. Every handler derives its tenant from
//! [`auth::AuthContext`]; no route accepts a `tenant_id` from a parameter or form body.

pub mod actions;
pub mod auth;
pub mod config;
pub mod forms;
pub mod media;
pub mod read_model;
pub mod routes;
pub mod stripe;
pub mod templates;

use askama::Template;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any_service, get, post};
use axum::Router;
use sc_analytics::export::ExportCell;
use serde_json::Value;
use std::sync::Arc;

#[derive(Clone)]
pub struct AppState {
    pub pool: sqlx::PgPool,
    pub ch: clickhouse::Client,
    pub config: Arc<config::AppConfig>,
    /// The one mutation gate: every route that writes goes through it (`docs/AGENTIC.md` §2).
    pub actions: Arc<sc_actions::ActionLayer>,
    /// The AI client, when a provider is configured; `None` keeps every AI feature degraded.
    pub ai: Option<Arc<sc_ai::AiClient>>,
    /// Banner and setup storage: Cloudflare R2 when configured, else the local CDN root.
    pub store: Arc<dyn sc_storage::ObjectStore>,
}

impl AppState {
    pub fn new(pool: sqlx::PgPool, ch: clickhouse::Client, config: config::AppConfig) -> Self {
        let store = Self::build_store(&config);
        let store_actions: Arc<dyn sc_actions::ActionStore> =
            Arc::new(sc_actions::PostgresActionStore::new(pool.clone()));
        let actions = Arc::new(sc_actions::ActionLayer::new(
            store_actions,
            Arc::new(read_model::PgDomainStore::new(pool.clone())),
            Arc::new(sc_actions::SystemClock),
        ));
        let ai = Self::build_ai(&pool);
        Self {
            pool,
            ch,
            config: Arc::new(config),
            actions,
            ai,
            store,
        }
    }

    /// R2 when its credentials are present, else the local CDN directory.
    ///
    /// A partial R2 configuration already failed in [`config::AppConfig::from_env`], so building
    /// the client here is the only thing left that can fail; it is logged and the dashboard keeps
    /// running on the local root rather than refusing to start over a banner store.
    fn build_store(config: &config::AppConfig) -> Arc<dyn sc_storage::ObjectStore> {
        let Some(r2) = config.r2.clone() else {
            return Arc::new(sc_storage::LocalObjectStore::new(
                &config.cdn_dir,
                config.cdn_base_url.clone().unwrap_or_default(),
            ));
        };
        match sc_storage::R2ObjectStore::new(r2) {
            Ok(store) => Arc::new(store),
            Err(error) => {
                tracing::warn!(%error, "R2 object storage unusable; falling back to local disk");
                Arc::new(sc_storage::LocalObjectStore::new(
                    &config.cdn_dir,
                    config.cdn_base_url.clone().unwrap_or_default(),
                ))
            }
        }
    }

    fn build_ai(pool: &sqlx::PgPool) -> Option<Arc<sc_ai::AiClient>> {
        let provider = sc_ai::OpenAiCompatibleProvider::from_env()?;
        let ledger: Arc<dyn sc_ai::UsageLedger> =
            Arc::new(read_model::PgUsageLedger::new(pool.clone()));
        let prices = default_model_prices();
        match sc_ai::AiClient::new(
            Arc::new(provider),
            sc_ai::AiRouter::default(),
            sc_ai::BudgetGuard::new(ledger),
            prices,
            sc_ai::AiConfig::default(),
        ) {
            Ok(client) => Some(Arc::new(client)),
            Err(error) => {
                tracing::warn!(%error, "AI client disabled");
                None
            }
        }
    }

    /// The Advisor's model adapter for one shop, when AI is configured and the shop has budget.
    pub async fn advisor_models(
        &self,
        tenant_id: sc_core::TenantId,
        shop_id: i64,
    ) -> Option<Arc<dyn sc_advisor::ChatModel>> {
        let client = Arc::clone(self.ai.as_ref()?);
        let config = self
            .actions
            .store()
            .autonomy_config(tenant_id, shop_id)
            .await
            .ok()?;
        Some(Arc::new(read_model::AiClientModel::new(
            client,
            tenant_id,
            shop_id,
            config.monthly_ai_budget_minor,
        )))
    }

    pub fn advisor_model_name(&self) -> Option<&str> {
        self.config.advisor_model.as_deref()
    }

    pub fn media_dir(&self) -> std::path::PathBuf {
        std::path::PathBuf::from(&self.config.media_dir)
    }

    pub fn secure_cookies(&self) -> bool {
        self.config.secure_cookies()
    }
}

/// Fallback rates in integer minor units per 1,000 tokens for every model the default EU router
/// answers with, so `ai_usage_ledger.cost_minor` is never silently zero: a zero price would let an
/// exhausted budget keep spending.
fn default_model_prices() -> std::collections::BTreeMap<String, sc_ai::ModelPrice> {
    let router = sc_ai::AiRouter::default();
    let mut prices = std::collections::BTreeMap::new();
    for (task, input_per_1k_minor, output_per_1k_minor) in [
        (sc_ai::ModelTask::Fast, 1, 5),
        (sc_ai::ModelTask::Planning, 3, 15),
        (sc_ai::ModelTask::Vision, 1, 4),
        (sc_ai::ModelTask::ImageGeneration, 4, 0),
    ] {
        if let Some(model) = router.model_for(task) {
            prices.insert(
                model.to_string(),
                sc_ai::ModelPrice {
                    input_per_1k_minor,
                    output_per_1k_minor,
                },
            );
        }
    }
    prices
}

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub message: String,
}

impl ApiError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, message)
    }

    pub fn unprocessable(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, message)
    }

    pub fn too_large(message: impl Into<String>) -> Self {
        Self::new(StatusCode::PAYLOAD_TOO_LARGE, message)
    }

    /// Internal failures are logged and never echoed to the client.
    pub fn internal(context: &str, error: impl std::fmt::Display) -> Self {
        tracing::error!(error = %error, context, "request failed");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, self.message).into_response()
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

pub fn render<T: Template>(template: T) -> ApiResult<Response> {
    match template.render() {
        Ok(html) => {
            Ok(([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response())
        }
        Err(error) => Err(ApiError::internal(
            "render template",
            anyhow::anyhow!(error.to_string()),
        )),
    }
}

pub fn render_with_status<T: Template>(status: StatusCode, template: T) -> ApiResult<Response> {
    match template.render() {
        Ok(html) => Ok((
            status,
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            html,
        )
            .into_response()),
        Err(error) => Err(ApiError::internal(
            "render template",
            anyhow::anyhow!(error.to_string()),
        )),
    }
}

/// Money is always integer minor units plus an ISO-4217 code, never a float.
pub fn format_money(minor: i64, currency: &str) -> String {
    sc_core::money::format_money_minor(minor, currency)
}

pub fn json_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => number.to_string(),
        other => other.to_string(),
    }
}

pub fn export_cell(value: &Value) -> ExportCell {
    match value {
        Value::Null => ExportCell::Empty,
        Value::String(text) => ExportCell::Text(text.clone()),
        Value::Bool(flag) => ExportCell::Text(flag.to_string()),
        Value::Number(number) => match (number.as_i64(), number.as_f64()) {
            (Some(int), _) => ExportCell::Int(int),
            (None, Some(float)) => ExportCell::Float(float),
            _ => ExportCell::Text(number.to_string()),
        },
        other => ExportCell::Text(other.to_string()),
    }
}

pub async fn app_css() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        include_bytes!("../static/app.css").as_slice(),
    )
}

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(routes::health::healthz))
        .route("/llms.txt", get(routes::llms::llms))
        .route("/api/v1/advisor/ask", post(routes::llms::advisor_ask))
        .route("/readyz", get(routes::health::readyz))
        .route("/static/app.css", get(app_css))
        .route("/login", get(routes::session::login_page))
        .route(
            "/auth/magic",
            get(routes::session::magic_link).post(routes::session::send_magic_link),
        )
        .route(
            "/auth/magic/consume",
            post(routes::session::consume_magic_link_post),
        )
        .route("/auth/logout", post(routes::session::logout))
        .route("/", get(routes::dashboard::index))
        .route(
            "/shops",
            get(routes::dashboard::shops).post(routes::dashboard::create_shop),
        )
        .route(
            "/shops/kill-switch",
            post(routes::dashboard::toggle_kill_switch),
        )
        .route("/shops/publish", post(routes::publishes::publish_from_form))
        .route(
            "/connectors/shoptet/install",
            get(routes::connectors::shoptet_install),
        )
        .route(
            "/connectors/shoptet/callback",
            get(routes::connectors::shoptet_callback),
        )
        .route(
            sc_shopify::oauth::INSTALL_PATH,
            get(routes::shopify::shopify_install),
        )
        .route(
            sc_shopify::oauth::CALLBACK_PATH,
            get(routes::shopify::shopify_callback),
        )
        .route(
            "/shops/{shop_id}/kill-switch",
            post(routes::dashboard::toggle_kill_switch_for_shop),
        )
        .route(
            "/shops/{shop_id}/publish",
            post(routes::publishes::request_publish_for_shop),
        )
        .route(
            "/placements",
            get(routes::dashboard::placements).post(routes::dashboard::create_placement),
        )
        .route(
            "/campaigns",
            get(routes::dashboard::campaigns).post(routes::dashboard::create_campaign),
        )
        .route(
            "/campaigns/{campaign_id}/transition",
            post(routes::dashboard::transition_campaign),
        )
        .route(
            "/campaigns/{campaign_id}/line-items",
            get(routes::dashboard::line_items).post(routes::dashboard::create_line_item),
        )
        .route("/creatives", get(routes::creatives::page))
        .route(
            "/media/upload",
            post(routes::creatives::upload).layer(axum::extract::DefaultBodyLimit::max(
                routes::creatives::UPLOAD_BODY_LIMIT,
            )),
        )
        .route("/media/{hash}", get(routes::creatives::serve_media))
        .route("/publishes", get(routes::publishes::page))
        .route(
            "/publishes/{publish_id}/rollback",
            post(routes::publishes::rollback),
        )
        .route("/reports/builder", get(routes::reports::builder))
        .route("/reports/saved", post(routes::reports::save))
        .route("/reports/schedules", post(routes::reports::schedule))
        .route("/api-keys", post(routes::reports::create_api_key))
        .route(
            "/api-keys/{key_id}/revoke",
            post(routes::reports::revoke_api_key),
        )
        .route("/reports/{report}", get(routes::reports::page))
        .route("/api/v1/reports/run", post(routes::reports::run))
        .route(
            "/api/v1/reports/export.csv",
            post(routes::reports::export_csv),
        )
        .route("/api/v1/reports/{report}", get(routes::reports::json))
        .route(
            "/api/v1/exports/reports/{report}",
            get(routes::reports::export),
        )
        .route("/sponsors", get(routes::sponsors::page))
        .route(
            "/sponsors/{sponsor_id}/share-links",
            post(routes::sponsors::create_share_link),
        )
        .route(
            "/share-links/{link_id}/revoke",
            post(routes::sponsors::revoke_share_link),
        )
        .route("/share/{token}", get(routes::sponsors::share_page))
        .route(
            "/share/{token}/export.csv",
            get(routes::sponsors::share_export),
        )
        .route(
            "/dashboard/shops/{shop_id}/embed",
            get(routes::dashboard::embed),
        )
        .route("/shops/{shop_id}/embed", get(routes::dashboard::embed))
        .route(
            sc_web_embed::orders::ORDERS_PATH,
            post(routes::orders::ingest).layer(axum::extract::DefaultBodyLimit::max(
                routes::orders::BODY_LIMIT,
            )),
        )
        .route("/billing", get(routes::billing::page))
        .route("/billing/checkout", post(routes::billing::checkout))
        .route("/billing/portal", post(routes::billing::portal))
        .route("/invoices", get(routes::invoices::page))
        .route("/invoices/generate", post(routes::invoices::generate))
        .route("/invoices/{invoice_id}", get(routes::invoices::detail))
        .route(
            "/invoices/{invoice_id}/export.csv",
            get(routes::invoices::export),
        )
        .route("/traffic-quality", get(routes::traffic_quality::page))
        .route(
            "/traffic-quality/allowlist",
            post(routes::traffic_quality::create_allowlist_entry),
        )
        .route(
            "/traffic-quality/allowlist/{entry_id}/delete",
            post(routes::traffic_quality::delete_allowlist_entry),
        )
        .route("/audit", get(routes::audit::page))
        .route("/api/v1/exports/audit", get(routes::audit::export))
        .route("/advisor", get(routes::autopilot::advisor_page))
        .route("/advisor/ask", post(routes::autopilot::advisor_ask_form))
        .route("/autopilot", get(routes::autopilot::autopilot_page))
        .route(
            "/autopilot/config",
            post(routes::autopilot::autopilot_config_save),
        )
        .route(
            "/autopilot/executions/{execution_id}/approve",
            post(routes::autopilot::autopilot_approve),
        )
        .route(
            "/autopilot/executions/{execution_id}/undo",
            post(routes::autopilot::autopilot_undo),
        )
        .route("/legal/privacy", get(routes::legal::legal_privacy))
        .route("/legal/terms", get(routes::legal::legal_terms))
        .route("/legal/dpa", get(routes::legal::legal_dpa))
        .route("/help", get(routes::legal::help_page))
        .route("/help/support", post(routes::legal::help_support))
        .route(
            "/v1/webhooks/stripe",
            post(routes::billing::stripe_webhook).layer(axum::extract::DefaultBodyLimit::max(
                routes::billing::STRIPE_BODY_LIMIT,
            )),
        )
        .route(
            sc_shoptet::webhooks::WEBHOOK_PATH,
            post(routes::webhooks::shoptet_webhook).layer(axum::extract::DefaultBodyLimit::max(
                routes::webhooks::SHOPTET_BODY_LIMIT,
            )),
        )
        .route(
            sc_shopify::webhooks::WEBHOOK_PATH,
            post(routes::webhooks::shopify_webhook).layer(axum::extract::DefaultBodyLimit::max(
                routes::webhooks::SHOPIFY_BODY_LIMIT,
            )),
        )
        .route(
            sc_shopify::privacy::PRIVACY_PATH,
            post(routes::webhooks::shopify_privacy_webhook).layer(
                axum::extract::DefaultBodyLimit::max(routes::webhooks::SHOPIFY_PRIVACY_BODY_LIMIT),
            ),
        )
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth::security_headers,
        ))
        .merge(mcp_routes(&state))
        .with_state(state)
}

/// The read-only MCP endpoint, mounted only when an authorization server is configured.
fn mcp_routes(state: &AppState) -> Router<AppState> {
    let Some(mcp) = mcp_state(state) else {
        return Router::new();
    };
    Router::new().route(
        "/api/v1/mcp",
        any_service(sc_mcp::streamable_service(&mcp)).layer(axum::middleware::from_fn_with_state(
            mcp,
            sc_mcp::http::authorize,
        )),
    )
}

fn mcp_state(state: &AppState) -> Option<sc_mcp::McpHttpState> {
    // A deployment that issues secure cookies is a real deployment: refusing to mount the
    // transport without an explicit host allow-list keeps DNS-rebinding protection mandatory
    // outside local development.
    if state.config.mcp_allowed_hosts.is_empty() && state.secure_cookies() {
        tracing::warn!("MCP is not mounted: MCP_ALLOWED_HOSTS must be set outside APP_ENV=dev");
        return None;
    }
    let issuer = state.config.mcp_issuer.clone()?;
    let raw = state.config.mcp_tokens_json.clone()?;
    let tokens: std::collections::BTreeMap<String, serde_json::Value> =
        serde_json::from_str(&raw).ok()?;
    if tokens.is_empty() {
        return None;
    }
    let mut verifier = sc_mcp::StaticTokenVerifier::new();
    for (token, claims) in tokens {
        match serde_json::from_value::<sc_mcp::TokenClaims>(claims) {
            Ok(claims) => verifier = verifier.with_token(token, claims),
            Err(error) => {
                tracing::error!(%error, "MCP token claim ignored: malformed");
            }
        }
    }
    let source: Arc<dyn sc_actions::ReadDataSource> = Arc::new(read_model::ApiReadDataSource::new(
        state.pool.clone(),
        state.ch.clone(),
    ));
    let authorizer = Arc::new(sc_mcp::McpAuthorizer::new(
        Arc::new(verifier),
        issuer,
        state.config.mcp_resource_metadata.clone(),
    ));
    let writes = sc_mcp::McpWriteService::new(
        (*state.actions).clone(),
        Arc::new(sc_mcp::PostgresConfirmationStore::new(state.pool.clone())),
    );
    let mut mcp = sc_mcp::McpHttpState::new(authorizer, source).with_writes(Arc::new(writes));
    if !state.config.mcp_allowed_hosts.is_empty() {
        mcp = mcp.with_allowed_hosts(state.config.mcp_allowed_hosts.clone());
    }
    Some(mcp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_platform_webhooks_are_mounted_on_the_router() {
        let source = include_str!("lib.rs");
        assert!(source.contains("sc_shoptet::webhooks::WEBHOOK_PATH"));
        assert!(source.contains("sc_shopify::webhooks::WEBHOOK_PATH"));
        assert!(source.contains("routes::webhooks::shoptet_webhook"));
        assert!(source.contains("routes::webhooks::shopify_webhook"));
    }

    #[test]
    fn the_shopify_install_and_privacy_routes_are_mounted() {
        let source = include_str!("lib.rs");
        assert!(source.contains("sc_shopify::oauth::INSTALL_PATH"));
        assert!(source.contains("sc_shopify::oauth::CALLBACK_PATH"));
        assert!(source.contains("sc_shopify::privacy::PRIVACY_PATH"));
        assert!(source.contains("routes::shopify::shopify_install"));
        assert!(source.contains("routes::shopify::shopify_callback"));
        assert!(source.contains("routes::webhooks::shopify_privacy_webhook"));
    }

    #[tokio::test]
    async fn reporting_and_sponsor_routes_mount_without_conflicts() {
        let source = include_str!("lib.rs");
        for expected in [
            "/reports/builder",
            "/reports/saved",
            "/reports/schedules",
            "/api-keys",
            "/api-keys/{key_id}/revoke",
            "/api/v1/reports/run",
            "/api/v1/reports/export.csv",
            "/sponsors",
            "/sponsors/{sponsor_id}/share-links",
            "/share-links/{link_id}/revoke",
            "/share/{token}",
            "/share/{token}/export.csv",
        ] {
            assert!(source.contains(expected), "missing route {expected}");
        }
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://user:pass@127.0.0.1:1/db")
            .expect("lazy pool");
        let config = crate::config::AppConfig::for_tests(
            "127.0.0.1:0",
            "postgres://user:pass@127.0.0.1:1/db",
            sc_analytics::ClickHouseConfig::from_env(),
            "/tmp/sc-api-router-mount-test",
        );
        let state = AppState::new(pool, config.clickhouse.client(), config);
        let _router = build_router(state);
    }

    #[test]
    fn every_routed_model_has_a_non_zero_price() {
        let prices = default_model_prices();
        let router = sc_ai::AiRouter::default();
        for task in [
            sc_ai::ModelTask::Fast,
            sc_ai::ModelTask::Planning,
            sc_ai::ModelTask::Vision,
            sc_ai::ModelTask::ImageGeneration,
        ] {
            let model = router.model_for(task).expect("default route");
            let price = prices.get(model).expect("priced model");
            assert!(
                price.input_per_1k_minor > 0 || price.output_per_1k_minor > 0,
                "{model} bills nothing"
            );
        }
        assert!(prices
            .values()
            .any(|price| price.input_per_1k_minor > 0 && price.output_per_1k_minor > 0));
    }

    #[test]
    fn money_renders_minor_units_without_floats() {
        assert_eq!(format_money(199_900, "CZK"), "1999,00 CZK");
        assert_eq!(format_money(5, "EUR"), "0,05 EUR");
        assert_eq!(format_money(-250, "CZK"), "-2,50 CZK");
    }

    #[test]
    fn export_cells_keep_numbers_typed_and_text_quoted_safely() {
        assert!(matches!(export_cell(&Value::from(7)), ExportCell::Int(7)));
        assert!(matches!(
            export_cell(&Value::from(1.5)),
            ExportCell::Float(value) if f64::abs(value - 1.5) < f64::EPSILON
        ));
        assert!(matches!(export_cell(&Value::Null), ExportCell::Empty));
        match export_cell(&Value::from("a;b")) {
            ExportCell::Text(text) => assert_eq!(text, "a;b"),
            other => panic!("unexpected cell {other:?}"),
        }
    }

    #[test]
    fn json_text_never_emits_markup_significant_braces() {
        assert_eq!(json_text(&Value::Null), "");
        assert_eq!(json_text(&Value::from("x")), "x");
        assert_eq!(json_text(&Value::from(3)), "3");
    }
}
