//! Shopify OAuth install: `GET /connectors/shopify/install` and `GET /connectors/shopify/callback`.
//!
//! The flow mirrors the Shoptet connector's safety properties. The callback HMAC is verified over
//! the sorted raw query and its timestamp before the database is read; the sealed `state` cookie is
//! compared in constant time and opened against a ten-minute window; the code exchange happens with
//! the pool idle; and the token is encrypted before it is stored, so no plaintext credential ever
//! reaches Postgres. There is no REST Admin call anywhere: the shop's currency and time zone come
//! from one GraphQL `shop { … }` query.

use crate::auth::AuthContext;
use crate::routes::shops_for;
use crate::{ApiError, ApiResult, AppState};
use axum::extract::{Query, RawQuery, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use chrono::{Duration as ChronoDuration, Utc};
use sc_core::state_machines::{ConnectorInstallEvent, ConnectorInstallState};
use sc_core::{Platform, TenantId};
use sc_db::repos::{connectors, shops};
use sc_shopify::client::{validate_shop_domain, ShopifyClient};
use sc_shopify::oauth::{self, InstallBinding, OauthCallback, ShopifyAppConfig};
use serde::Deserialize;
use serde_json::json;

pub const SHOPIFY_PLATFORM: Platform = Platform::Shopify;
pub const SHOP_INFO_QUERY: &str = r#"
query ShopInfo {
  shop {
    name
    currencyCode
    ianaTimezone
    primaryDomain { host }
  }
}
"#;
/// An offline Shopify token has no expiry. The column is `NOT NULL`, so it is dated ten years out
/// and the connector never treats it as refreshable.
pub const OFFLINE_TOKEN_TTL_DAYS: i64 = 3650;

#[derive(Debug, Clone, Deserialize)]
pub struct InstallQuery {
    #[serde(default)]
    pub shop_id: Option<String>,
}

fn forbidden() -> ApiError {
    ApiError::new(
        StatusCode::FORBIDDEN,
        "only an owner or admin may install a connector",
    )
}

fn require_install_role(ctx: &AuthContext) -> ApiResult<()> {
    if matches!(ctx.role.as_str(), "owner" | "admin") {
        Ok(())
    } else {
        Err(forbidden())
    }
}

fn parse_shop_id(raw: Option<&str>) -> ApiResult<i64> {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => value
            .parse::<i64>()
            .map_err(|_| ApiError::bad_request("shop_id must be an integer")),
        None => Err(ApiError::bad_request("shop_id is required")),
    }
}

fn app_config(state: &AppState) -> ApiResult<ShopifyAppConfig> {
    state.config.shopify.clone().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "the Shopify connector is not configured on this deployment",
        )
    })
}

fn encryption_key() -> ApiResult<[u8; 32]> {
    sc_db::crypto::encryption_key_from_env()
        .map_err(|error| ApiError::internal("read the connector token key", error))
}

fn set_cookie(response: &mut Response, value: &str) {
    if let Ok(cookie) = HeaderValue::from_str(value) {
        response.headers_mut().insert(header::SET_COOKIE, cookie);
    }
}

fn error_with_cleared_cookie(error: ApiError, secure: bool) -> Response {
    let mut response = error.into_response();
    set_cookie(&mut response, &oauth::cleared_install_cookie(secure));
    response
}

fn bad_gateway(context: &str, error: impl std::fmt::Display) -> ApiError {
    tracing::warn!(error = %error, context, "shopify upstream call failed");
    ApiError::new(StatusCode::BAD_GATEWAY, "shopify rejected the request")
}

pub async fn shopify_install(
    State(state): State<AppState>,
    ctx: AuthContext,
    Query(query): Query<InstallQuery>,
) -> ApiResult<Response> {
    require_install_role(&ctx)?;
    let shop_id = parse_shop_id(query.shop_id.as_deref())?;
    let rows = shops_for(&state, ctx.tenant_id).await?;
    let shop = rows
        .iter()
        .find(|row| row.id == shop_id)
        .ok_or_else(|| ApiError::not_found("shop not found"))?;
    let app = app_config(&state)?;
    let shop_domain = validate_shop_domain(&shop.external_id)
        .map_err(|_| ApiError::bad_request("this shop is not a Shopify shop domain"))?;

    let install =
        connectors::upsert_pending_install(&state.pool, ctx.tenant_id, shop_id, SHOPIFY_PLATFORM)
            .await
            .map_err(|error| ApiError::internal("start the Shopify install", error))?;
    tracing::info!(
        install_state = %install.state,
        shop_id,
        "starting the Shopify OAuth consent flow"
    );

    let sealed = oauth::seal_install_state(
        &encryption_key()?,
        &InstallBinding {
            tenant_id: ctx.tenant_id.as_i64(),
            shop_id,
            issued_at: Utc::now().timestamp(),
        },
    )
    .map_err(|error| ApiError::internal("seal the Shopify OAuth state", error))?;

    let url = oauth::authorize_url(
        &shop_domain,
        &app.api_key,
        oauth::SCOPES,
        &app.redirect_uri,
        &sealed,
    )
    .map_err(|error| ApiError::internal("build the Shopify authorize URL", error))?;

    let mut response = Redirect::to(&url).into_response();
    set_cookie(
        &mut response,
        &oauth::install_cookie(&sealed, state.secure_cookies()),
    );
    Ok(response)
}

/// Ensures a `catalog_feeds` row exists for a newly installed Shopify shop, so the nightly drift
/// sweep (`sc_due_catalog_feeds`) discovers it. The feed URL points at the shop's Admin GraphQL
/// endpoint; the bulk sync replaces it with the signed bulk-operation download URL when a
/// connector token is present. `ON CONFLICT DO NOTHING` keeps a merchant-configured feed intact.
///
/// Note: the brief asked for `feed_format = 'shopify_bulk'`, but the migration `0014` CHECK
/// constraint allows only `('auto', 'shoptet', 'google_merchant', 'heureka', 'zbozi')` and
/// migrations are outside this change's scope, so the column keeps its `'auto'` default. Discovery
/// does not filter on `feed_format`, and `ShopifyBulkCatalogSync` never reads it.
async fn ensure_catalog_feed(
    state: &AppState,
    tenant_id: TenantId,
    shop_id: i64,
    shop_domain: &str,
) -> ApiResult<()> {
    let feed_url = format!(
        "https://{shop_domain}/admin/api/{}/graphql.json",
        sc_shopify::client::DEFAULT_API_VERSION
    );
    let mut tx = sc_db::begin_tenant_tx(&state.pool, tenant_id)
        .await
        .map_err(|error| ApiError::internal("begin the catalog feed bootstrap", error))?;
    sqlx::query(
        "INSERT INTO catalog_feeds (shop_id, tenant_id, feed_url, lang) \
         VALUES ($1, $2, $3, 'en') \
         ON CONFLICT (shop_id) DO NOTHING",
    )
    .bind(shop_id)
    .bind(tenant_id.as_i64())
    .bind(&feed_url)
    .execute(&mut *tx)
    .await
    .map_err(|error| ApiError::internal("bootstrap the Shopify catalog feed", error))?;
    tx.commit()
        .await
        .map_err(|error| ApiError::internal("commit the catalog feed bootstrap", error))?;
    Ok(())
}

pub async fn shopify_callback(
    State(state): State<AppState>,
    ctx: AuthContext,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> ApiResult<Response> {
    require_install_role(&ctx)?;
    let app = app_config(&state)?;
    let pairs = oauth::parse_query(raw_query.as_deref().unwrap_or_default());
    let callback: OauthCallback = oauth::parse_callback(&pairs)
        .map_err(|_| ApiError::bad_request("the OAuth callback is incomplete"))?;

    if !oauth::verify_callback_hmac_raw(
        app.secret(),
        raw_query.as_deref().unwrap_or_default(),
        &callback.hmac,
        Utc::now(),
    ) {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "invalid OAuth callback signature",
        ));
    }

    let raw_cookie = headers
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let sealed = oauth::install_state_from_cookie(raw_cookie)
        .ok_or_else(|| ApiError::bad_request("the OAuth state cookie is missing"))?;
    if !oauth::state_matches(&sealed, &callback.state) {
        return Err(ApiError::bad_request("OAuth state mismatch"));
    }
    let binding = oauth::open_install_state(&encryption_key()?, &sealed, Utc::now())
        .map_err(|_| ApiError::bad_request("the OAuth state is invalid or expired"))?;
    if binding.tenant_id != ctx.tenant_id.as_i64() {
        return Err(forbidden());
    }

    let rows = shops_for(&state, ctx.tenant_id).await?;
    let target = rows
        .iter()
        .find(|shop| shop.id == binding.shop_id)
        .ok_or_else(|| ApiError::not_found("shop not found"))?;
    let expected = validate_shop_domain(&target.external_id)
        .map_err(|_| ApiError::bad_request("this shop is not a Shopify shop domain"))?;
    if expected != callback.shop_domain {
        tracing::warn!(
            shop_id = binding.shop_id,
            expected = %expected,
            returned = %callback.shop_domain,
            "shopify OAuth returned a different shop than the target"
        );
        return Err(ApiError::bad_request(
            "the authorised Shopify store does not match the selected shop",
        ));
    }

    let transport: std::sync::Arc<dyn sc_shopify::client::HttpTransport> = std::sync::Arc::new(
        sc_shopify::client::ReqwestTransport::new()
            .map_err(|error| ApiError::internal("build the Shopify transport", error))?,
    );
    let client_config = app.client_config(&callback.shop_domain, "pending");
    let token = match oauth::exchange_code(
        &transport,
        &client_config,
        &app.api_key,
        &app.api_secret,
        &callback.code,
    )
    .await
    {
        Ok(token) => token,
        Err(error) => {
            return Ok(error_with_cleared_cookie(
                bad_gateway("exchange the Shopify authorisation code", error),
                state.secure_cookies(),
            ))
        }
    };

    let client = ShopifyClient::with_transport(
        app.client_config(&callback.shop_domain, &token.access_token),
        transport.clone(),
        std::time::Duration::from_secs(1),
    )
    .map_err(|error| ApiError::internal("build the Shopify client", error))?;
    let shop_info = match read_shop_info(&client).await {
        Ok(info) => info,
        Err(error) => {
            return Ok(error_with_cleared_cookie(
                bad_gateway("read the Shopify shop info", error),
                state.secure_cookies(),
            ))
        }
    };

    let encrypted = sc_db::crypto::encrypt_with_env_key(token.access_token.as_bytes())
        .map_err(|error| ApiError::internal("encrypt the Shopify token", error))?;
    let expires_at = Utc::now() + ChronoDuration::days(OFFLINE_TOKEN_TTL_DAYS);
    let mut install_state = connectors::store_encrypted_token_and_transition(
        &state.pool,
        ctx.tenant_id,
        binding.shop_id,
        SHOPIFY_PLATFORM,
        &encrypted,
        expires_at,
        &ctx.role,
    )
    .await
    .map_err(|error| ApiError::internal("store the Shopify token", error))?;

    ensure_catalog_feed(
        &state,
        ctx.tenant_id,
        binding.shop_id,
        &callback.shop_domain,
    )
    .await?;

    if install_state == ConnectorInstallState::Installed {
        let (_, next) = connectors::transition_install_state(
            &state.pool,
            ctx.tenant_id,
            binding.shop_id,
            SHOPIFY_PLATFORM,
            ConnectorInstallEvent::StartInitialSync,
            &ctx.role,
            None,
        )
        .await
        .map_err(|error| ApiError::internal("start the Shopify initial sync", error))?;
        install_state = next;
    }
    if !matches!(
        install_state,
        ConnectorInstallState::Syncing
            | ConnectorInstallState::Active
            | ConnectorInstallState::Degraded
    ) {
        return Ok(error_with_cleared_cookie(
            ApiError::bad_request("connector install is not in an authorisable state"),
            state.secure_cookies(),
        ));
    }

    let domains = vec![(shop_info.primary_domain, Some("en".to_string()))];
    connectors::upsert_shop_metadata_and_domains(
        &state.pool,
        ctx.tenant_id,
        binding.shop_id,
        None,
        &shop_info.time_zone,
        &shop_info.currency,
        &domains,
    )
    .await
    .map_err(|error| ApiError::internal("save the Shopify shop metadata", error))?;

    if install_state == ConnectorInstallState::Syncing {
        connectors::transition_install_state(
            &state.pool,
            ctx.tenant_id,
            binding.shop_id,
            SHOPIFY_PLATFORM,
            ConnectorInstallEvent::SyncCompleted,
            &ctx.role,
            None,
        )
        .await
        .map_err(|error| ApiError::internal("activate the Shopify install", error))?;
    }

    let mut response = Redirect::to("/shops").into_response();
    set_cookie(
        &mut response,
        &oauth::cleared_install_cookie(state.secure_cookies()),
    );
    Ok(response)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShopInfo {
    pub name: String,
    pub currency: String,
    pub time_zone: String,
    pub primary_domain: String,
}

/// One GraphQL query, no REST call, no shopper data.
pub async fn read_shop_info(client: &ShopifyClient) -> anyhow::Result<ShopInfo> {
    use anyhow::Context;
    use serde::Deserialize;

    #[derive(Debug, Deserialize)]
    struct Domain {
        #[serde(default)]
        host: String,
    }
    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ShopNode {
        #[serde(default)]
        name: String,
        #[serde(default)]
        currency_code: String,
        #[serde(default, rename = "ianaTimezone")]
        iana_timezone: String,
        #[serde(default)]
        primary_domain: Option<Domain>,
    }
    #[derive(Debug, Deserialize)]
    struct Data {
        shop: ShopNode,
    }

    let data: Data = client
        .execute(SHOP_INFO_QUERY, json!({}))
        .await
        .context("read the shopify shop info")?;
    let currency = data.shop.currency_code.trim().to_ascii_uppercase();
    if currency.len() != 3 {
        anyhow::bail!("shopify returned no usable currency");
    }
    let time_zone = data.shop.iana_timezone.trim();
    if time_zone.is_empty() {
        anyhow::bail!("shopify returned no usable time zone");
    }
    let primary_domain = data
        .shop
        .primary_domain
        .map(|domain| domain.host.trim().to_ascii_lowercase())
        .filter(|host| !host.is_empty())
        .unwrap_or_default();
    Ok(ShopInfo {
        name: data.shop.name.trim().to_string(),
        currency,
        time_zone: time_zone.to_string(),
        primary_domain,
    })
}

/// `shop/redact`: wipe the token, raise the kill switch and record the erasure. Idempotent on a
/// duplicate delivery.
pub(crate) async fn redact_shop(
    state: &AppState,
    tenant_id: TenantId,
    shop_id: i64,
) -> ApiResult<()> {
    let existing = connectors::get_install(&state.pool, tenant_id, shop_id, SHOPIFY_PLATFORM)
        .await
        .map_err(|error| ApiError::internal("read the Shopify install", error))?;
    match existing {
        Some(row) if matches!(row.state.as_str(), "uninstalled" | "purged") => {
            let _ = shops::set_kill_switch(&state.pool, tenant_id, shop_id, true).await;
        }
        Some(row) if matches!(row.state.as_str(), "active" | "degraded" | "syncing") => {
            connectors::transition_install_state(
                &state.pool,
                tenant_id,
                shop_id,
                SHOPIFY_PLATFORM,
                ConnectorInstallEvent::UninstallWebhook,
                "shopify:redact",
                Some("shop/redact privacy webhook"),
            )
            .await
            .map_err(|error| ApiError::internal("redact the Shopify install", error))?;
        }
        _ => {
            connectors::wipe_token_and_raise_kill_switch(
                &state.pool,
                tenant_id,
                shop_id,
                SHOPIFY_PLATFORM,
            )
            .await
            .map_err(|error| ApiError::internal("tear down the Shopify connector", error))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_owner_and_admin_may_install() {
        let ctx = |role: &str| AuthContext::new(1, TenantId(1), role, None);
        assert!(require_install_role(&ctx("owner")).is_ok());
        assert!(require_install_role(&ctx("admin")).is_ok());
        for role in ["editor", "viewer", "agency", "sponsor"] {
            assert!(require_install_role(&ctx(role)).is_err(), "{role}");
        }
    }

    #[test]
    fn shop_id_is_parsed_strictly() {
        assert_eq!(parse_shop_id(Some(" 42 ")).ok(), Some(42));
        assert_eq!(
            parse_shop_id(None).err().map(|error| error.status),
            Some(StatusCode::BAD_REQUEST)
        );
        assert_eq!(
            parse_shop_id(Some("abc")).err().map(|error| error.status),
            Some(StatusCode::BAD_REQUEST)
        );
    }

    #[test]
    fn the_shop_info_query_is_graphql_only() {
        assert!(SHOP_INFO_QUERY.contains("query ShopInfo"));
        assert!(SHOP_INFO_QUERY.contains("currencyCode"));
        assert!(SHOP_INFO_QUERY.contains("ianaTimezone"));
        assert!(!SHOP_INFO_QUERY.contains("products.json"));
    }

    #[tokio::test]
    async fn read_shop_info_deserializes_shopify_iana_timezone_field() {
        use async_trait::async_trait;
        use sc_shopify::client::{
            HttpTransport, ShopifyClientConfig, TransportRequest, TransportResponse,
        };

        struct FakeTransport;
        #[async_trait]
        impl HttpTransport for FakeTransport {
            async fn send(&self, _req: TransportRequest) -> anyhow::Result<TransportResponse> {
                Ok(TransportResponse {
                    status: 200,
                    body: serde_json::to_string(&json!({
                        "data": {
                            "shop": {
                                "name": "Brand Shop",
                                "currencyCode": "EUR",
                                "ianaTimezone": "Europe/Prague",
                                "primaryDomain": { "host": "brand.myshopify.com" }
                            }
                        }
                    }))
                    .expect("json"),
                })
            }
        }

        let cfg = ShopifyClientConfig::new("brand.myshopify.com", "shpat_test");
        let client = ShopifyClient::with_transport(
            cfg,
            std::sync::Arc::new(FakeTransport),
            std::time::Duration::from_millis(1),
        )
        .expect("client");
        let info = read_shop_info(&client).await.expect("shop info");
        assert_eq!(info.name, "Brand Shop");
        assert_eq!(info.currency, "EUR");
        assert_eq!(info.time_zone, "Europe/Prague");
        assert_eq!(info.primary_domain, "brand.myshopify.com");
    }

    #[tokio::test]
    async fn an_unconfigured_app_is_a_service_unavailable() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://user:pass@127.0.0.1:1/db")
            .expect("lazy pool");
        let config = crate::config::AppConfig::for_tests(
            "127.0.0.1:0",
            "postgres://user:pass@127.0.0.1:1/db",
            sc_analytics::ClickHouseConfig::from_env(),
            "/tmp/sc-api-shopify-unconfigured",
        );
        let state = AppState::new(
            pool,
            config.clickhouse.client(),
            crate::config::AppConfig {
                shopify: None,
                ..config
            },
        );
        assert_eq!(
            app_config(&state).err().map(|error| error.status),
            Some(StatusCode::SERVICE_UNAVAILABLE)
        );
    }

    #[test]
    fn an_offline_token_is_dated_far_out() {
        assert_eq!(OFFLINE_TOKEN_TTL_DAYS, 3650);
        assert_eq!(SHOPIFY_PLATFORM, Platform::Shopify);
    }
}
