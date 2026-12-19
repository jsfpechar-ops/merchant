//! Shoptet OAuth install: `GET /connectors/shoptet/install`, `GET /connectors/shoptet/callback`
//! and the `addon:uninstall` teardown shared with the webhook route.
//!
//! Two rules drive the shape of this module. First, the CSRF `state` cookie is verified in constant
//! time *before* the database or Shoptet is touched, so a forged callback costs one comparison.
//! Second, no `sqlx::Transaction` is ever held across a Shoptet call: the code exchange, the shop
//! info read and the webhook registration each happen with the pool idle, and every state change
//! is its own short transaction.

use crate::auth::AuthContext;
use crate::routes::{require_shop, shops_for};
use crate::{ApiError, ApiResult, AppState};
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use chrono::Utc;
use sc_core::state_machines::{ConnectorInstallEvent, ConnectorInstallState};
use sc_core::{Platform, TenantId};
use sc_db::repos::{audit, connectors, publishes, shops};
use sc_shoptet::client::{ShoptetClient, ShoptetClientConfig};
use sc_shoptet::oauth::{self, InstallBinding, ShoptetTokenManager};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

pub const SHOPTET_PLATFORM: Platform = Platform::Shoptet;

#[derive(Debug, Clone, Deserialize)]
pub struct InstallQuery {
    #[serde(default)]
    pub shop_id: Option<String>,
    /// The e-shop domain the add-on is installed for, supplied on the install redirect. It is
    /// stored as the install's OAuth server URL so the callback can mint the short-lived API
    /// token before the first `api.myshoptet.com` call; the callback overwrites it with the
    /// authoritative domain Shoptet returns in the shop info.
    #[serde(default)]
    pub eshop_domain: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CallbackQuery {
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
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

fn encryption_key() -> ApiResult<[u8; 32]> {
    sc_db::crypto::encryption_key_from_env()
        .map_err(|error| ApiError::internal("read the connector token key", error))
}

pub(crate) fn shoptet_client(state: &AppState) -> ApiResult<ShoptetClient> {
    if state.config.app_env.eq_ignore_ascii_case("production")
        && sc_shoptet::client::loopback_enabled()
    {
        return Err(ApiError::internal(
            "configure the Shoptet client",
            anyhow::anyhow!(
                "{} is forbidden when APP_ENV=production",
                sc_shoptet::client::LOOPBACK_ENV
            ),
        ));
    }
    let config = ShoptetClientConfig::from_env()
        .map_err(|error| ApiError::internal("configure the Shoptet client", error))?;
    ShoptetClient::new(config)
        .map_err(|error| ApiError::internal("build the Shoptet client", error))
}

/// The shared token manager every Shoptet API call in this process goes through: short-lived
/// token reuse, single-flight renewal and the per-token concurrency bound.
pub(crate) fn shoptet_token_manager(state: &AppState) -> ApiResult<ShoptetTokenManager> {
    Ok(ShoptetTokenManager::new(
        state.pool.clone(),
        shoptet_client(state)?,
    ))
}

fn bad_gateway(context: &str, error: impl std::fmt::Display) -> ApiError {
    tracing::warn!(error = %error, context, "shoptet upstream call failed");
    ApiError::new(StatusCode::BAD_GATEWAY, "shoptet rejected the request")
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

pub async fn shoptet_install(
    State(state): State<AppState>,
    ctx: AuthContext,
    Query(query): Query<InstallQuery>,
) -> ApiResult<Response> {
    require_install_role(&ctx)?;
    let shop_id = parse_shop_id(query.shop_id.as_deref())?;
    let rows = shops_for(&state, ctx.tenant_id).await?;
    require_shop(&rows, shop_id)?;

    let client = shoptet_client(&state)?;
    let install =
        connectors::upsert_pending_install(&state.pool, ctx.tenant_id, shop_id, SHOPTET_PLATFORM)
            .await
            .map_err(|error| ApiError::internal("start the Shoptet install", error))?;

    // The e-shop domain supplied on the install redirect becomes the install's OAuth server URL,
    // so the callback can mint the short-lived API token before the first API call.
    if let Some(domain) = query
        .eshop_domain
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let url = sc_shoptet::client::oauth_server_url_for_domain(domain)
            .map_err(|_| ApiError::bad_request("eshop_domain must be a bare host name"))?;
        oauth::store_oauth_server_url(&state.pool, ctx.tenant_id, shop_id, &url)
            .await
            .map_err(|error| ApiError::internal("store the Shoptet OAuth server URL", error))?;
    }
    tracing::info!(
        install_state = %install.state,
        shop_id,
        "starting the Shoptet OAuth consent flow"
    );

    let sealed = oauth::seal_install_state(
        &encryption_key()?,
        InstallBinding {
            tenant_id: ctx.tenant_id.as_i64(),
            shop_id,
        },
    )
    .map_err(|error| ApiError::internal("seal the Shoptet OAuth state", error))?;

    let authorize_url = client
        .authorize_url(&sealed)
        .map_err(|error| ApiError::internal("build the Shoptet authorize URL", error))?;

    let mut response = Redirect::to(&authorize_url).into_response();
    set_cookie(
        &mut response,
        &oauth::install_cookie(&sealed, state.secure_cookies()),
    );
    Ok(response)
}

pub async fn shoptet_callback(
    State(state): State<AppState>,
    ctx: AuthContext,
    headers: HeaderMap,
    Query(query): Query<CallbackQuery>,
) -> ApiResult<Response> {
    require_install_role(&ctx)?;

    let code = query
        .code
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ApiError::bad_request("code is required"))?
        .to_string();
    let provided_state = query
        .state
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ApiError::bad_request("state is required"))?;

    let raw_cookie = headers
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let sealed = oauth::install_state_from_cookie(raw_cookie)
        .ok_or_else(|| ApiError::bad_request("the OAuth state cookie is missing"))?;
    if !oauth::state_matches(&sealed, provided_state) {
        return Err(ApiError::bad_request("OAuth state mismatch"));
    }

    let binding = oauth::open_install_state(&encryption_key()?, &sealed, Utc::now())
        .map_err(|_| ApiError::bad_request("the OAuth state is invalid or expired"))?;
    if binding.tenant_id != ctx.tenant_id.as_i64() {
        return Err(forbidden());
    }
    let rows = shops_for(&state, ctx.tenant_id).await?;
    let target_shop = rows
        .iter()
        .find(|shop| shop.id == binding.shop_id)
        .ok_or_else(|| ApiError::not_found("shop not found"))?;

    let client = shoptet_client(&state)?;
    let token = match client.exchange_code(&code).await {
        Ok(token) => token,
        Err(error) => {
            return Ok(error_with_cleared_cookie(
                bad_gateway("exchange the Shoptet authorisation code", error),
                state.secure_cookies(),
            ));
        }
    };

    let encrypted = sc_db::crypto::encrypt_with_env_key(token.access_token.as_bytes())
        .map_err(|error| ApiError::internal("encrypt the Shoptet token", error))?;
    let mut install_state = connectors::store_encrypted_token_and_transition(
        &state.pool,
        ctx.tenant_id,
        binding.shop_id,
        SHOPTET_PLATFORM,
        &encrypted,
        token.expires_at,
        &ctx.role,
    )
    .await
    .map_err(|error| ApiError::internal("store the Shoptet token", error))?;

    if install_state == ConnectorInstallState::Installed {
        let (_, next) = connectors::transition_install_state(
            &state.pool,
            ctx.tenant_id,
            binding.shop_id,
            SHOPTET_PLATFORM,
            ConnectorInstallEvent::StartInitialSync,
            &ctx.role,
            None,
        )
        .await
        .map_err(|error| ApiError::internal("start the Shoptet initial sync", error))?;
        install_state = next;
    } else if !matches!(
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

    // Forget any cached short-lived API token from a prior install so the new add-on credential is
    // exchanged fresh on the first API call below.
    oauth::wipe_cached_api_token(&state.pool, ctx.tenant_id, binding.shop_id)
        .await
        .map_err(|error| ApiError::internal("wipe the cached Shoptet API token", error))?;

    let shop_info = match call_install_api(
        &state,
        &ctx,
        binding.shop_id,
        install_state,
        "read the Shoptet shop info",
        |client, api_token| async move { client.fetch_shop_info(&api_token).await },
    )
    .await
    {
        Ok(info) => info,
        Err(response) => return Ok(response),
    };

    let expected_eshop = target_shop.external_id.trim();
    let returned_eshop = shop_info.eshop_id.trim();
    if !expected_eshop.is_empty() && returned_eshop != expected_eshop {
        tracing::warn!(
            shop_id = binding.shop_id,
            expected = expected_eshop,
            returned = returned_eshop,
            "shoptet OAuth returned a different eshopId than the target shop"
        );
        degrade(&state, &ctx, binding.shop_id, install_state).await;
        return Ok(error_with_cleared_cookie(
            ApiError::bad_request("the authorised Shoptet store does not match the selected shop"),
            state.secure_cookies(),
        ));
    }

    let domains = vec![(
        shop_info.domain.clone(),
        shop_info.languages.first().cloned(),
    )];
    connectors::upsert_shop_metadata_and_domains(
        &state.pool,
        ctx.tenant_id,
        binding.shop_id,
        shop_info.template.as_deref(),
        &shop_info.time_zone,
        &shop_info.currency,
        &domains,
    )
    .await
    .map_err(|error| ApiError::internal("save the Shoptet shop metadata", error))?;

    // The domain Shoptet itself returned is the authoritative OAuth server host: store it so
    // every later process mints short-lived API tokens against the shop's own OAuth server.
    let oauth_server_url = match sc_shoptet::client::oauth_server_url_for_domain(&shop_info.domain)
    {
        Ok(url) => url,
        Err(error) => {
            degrade(&state, &ctx, binding.shop_id, install_state).await;
            return Ok(error_with_cleared_cookie(
                ApiError::internal("derive the Shoptet OAuth server URL", error),
                state.secure_cookies(),
            ));
        }
    };
    oauth::store_oauth_server_url(
        &state.pool,
        ctx.tenant_id,
        binding.shop_id,
        &oauth_server_url,
    )
    .await
    .map_err(|error| ApiError::internal("store the Shoptet OAuth server URL", error))?;

    let callback_url = match oauth::webhook_callback_url(&client.config().redirect_uri) {
        Ok(url) => url,
        Err(error) => {
            degrade(&state, &ctx, binding.shop_id, install_state).await;
            return Ok(error_with_cleared_cookie(
                ApiError::internal("derive the Shoptet webhook URL", error),
                state.secure_cookies(),
            ));
        }
    };

    // The signature key is per install and only Shoptet knows it, so a renewed key is stored before
    // any delivery can arrive: without it every `Shoptet-Webhook-Signature` would be refused.
    let signature_key = match call_install_api(
        &state,
        &ctx,
        binding.shop_id,
        install_state,
        "renew the Shoptet webhook signature key",
        |client, api_token| async move { client.renew_webhook_signature_key(&api_token).await },
    )
    .await
    {
        Ok(key) => key,
        Err(response) => return Ok(response),
    };
    let encrypted_key = sc_db::crypto::encrypt_with_env_key(signature_key.as_bytes())
        .map_err(|error| ApiError::internal("encrypt the Shoptet signature key", error))?;
    oauth::store_encrypted_signature_key(
        &state.pool,
        ctx.tenant_id,
        binding.shop_id,
        &shop_info.domain,
        &encrypted_key,
    )
    .await
    .map_err(|error| ApiError::internal("store the Shoptet signature key", error))?;

    let registration = call_install_api(
        &state,
        &ctx,
        binding.shop_id,
        install_state,
        "register the Shoptet webhooks",
        |client, api_token| {
            let callback_url = callback_url.clone();
            async move {
                client
                    .register_webhooks(&api_token, &callback_url, &oauth::WEBHOOK_SPECS)
                    .await
            }
        },
    )
    .await;
    if let Err(response) = registration {
        return Ok(response);
    }

    let final_event = match install_state {
        ConnectorInstallState::Syncing => Some(ConnectorInstallEvent::SyncCompleted),
        ConnectorInstallState::Degraded => Some(ConnectorInstallEvent::Recovered),
        _ => None,
    };
    if let Some(event) = final_event {
        connectors::transition_install_state(
            &state.pool,
            ctx.tenant_id,
            binding.shop_id,
            SHOPTET_PLATFORM,
            event,
            &ctx.role,
            None,
        )
        .await
        .map_err(|error| ApiError::internal("activate the Shoptet install", error))?;
    }

    let mut response = Redirect::to("/shops").into_response();
    set_cookie(
        &mut response,
        &oauth::cleared_install_cookie(state.secure_cookies()),
    );
    Ok(response)
}

/// Moves `Syncing`/`Active` → `Degraded` on an upstream failure: the merchant keeps the last good
/// setup, the install is visibly unhealthy, and `04g` alerts on it. Already-degraded installs stay
/// `Degraded` without logging a spurious illegal-transition warning.
async fn degrade(
    state: &AppState,
    ctx: &AuthContext,
    shop_id: i64,
    current_state: ConnectorInstallState,
) {
    if !matches!(
        current_state,
        ConnectorInstallState::Syncing | ConnectorInstallState::Active
    ) {
        return;
    }
    if let Err(error) = connectors::transition_install_state(
        &state.pool,
        ctx.tenant_id,
        shop_id,
        SHOPTET_PLATFORM,
        ConnectorInstallEvent::ApiError,
        &ctx.role,
        Some("shoptet api error during install"),
    )
    .await
    {
        tracing::warn!(error = %error, shop_id, "could not mark the Shoptet install degraded");
    }
}

/// The explicit reconnect response for an install whose durable credential is gone or rejected:
/// the merchant must reconnect the add-on instead of hitting a silent upstream failure.
fn reconnect_response(state: &AppState) -> Response {
    error_with_cleared_cookie(
        ApiError::bad_request(
            "the Shoptet add-on credential is missing, expired or revoked; reconnect the add-on",
        ),
        state.secure_cookies(),
    )
}

/// Runs one install-callback API call through the shared token manager, mapping the outcome to
/// the callback's early-return responses: an explicit reconnect on a dead credential, a bad
/// gateway on an upstream failure, and an internal error when the install row vanished mid-flow.
/// Every call carries the short-lived API token, never the durable add-on token.
async fn call_install_api<T, F, Fut>(
    state: &AppState,
    ctx: &AuthContext,
    shop_id: i64,
    install_state: ConnectorInstallState,
    context: &'static str,
    call: F,
) -> Result<T, Response>
where
    T: Send,
    F: Fn(Arc<ShoptetClient>, String) -> Fut + Send,
    Fut: std::future::Future<Output = anyhow::Result<T>> + Send,
{
    let manager = match shoptet_token_manager(state) {
        Ok(manager) => manager,
        Err(error) => return Err(error.into_response()),
    };
    match manager.call_api(ctx.tenant_id, shop_id, call).await {
        Ok(Some(value)) => Ok(value),
        Ok(None) => {
            degrade(state, ctx, shop_id, install_state).await;
            Err(error_with_cleared_cookie(
                ApiError::internal(
                    context,
                    anyhow::anyhow!("the Shoptet install credential disappeared"),
                ),
                state.secure_cookies(),
            ))
        }
        Err(error) if sc_shoptet::client::is_reconnect_required(&error) => {
            degrade(state, ctx, shop_id, install_state).await;
            Err(reconnect_response(state))
        }
        Err(error) => {
            degrade(state, ctx, shop_id, install_state).await;
            Err(error_with_cleared_cookie(
                bad_gateway(context, error),
                state.secure_cookies(),
            ))
        }
    }
}

/// `addon:uninstall` teardown: wipe the token, raise the kill switch and request an immediate
/// publish so the storefront stops serving the dead shop. Idempotent on duplicate deliveries.
pub(crate) async fn uninstall(
    state: &AppState,
    tenant_id: TenantId,
    shop_id: i64,
) -> ApiResult<()> {
    let existing = connectors::get_install(&state.pool, tenant_id, shop_id, SHOPTET_PLATFORM)
        .await
        .map_err(|error| ApiError::internal("read the Shoptet install", error))?;

    match existing {
        Some(row) if matches!(row.state.as_str(), "uninstalled" | "purged") => {
            return Ok(());
        }
        Some(row) if matches!(row.state.as_str(), "active" | "degraded") => {
            connectors::transition_install_state(
                &state.pool,
                tenant_id,
                shop_id,
                SHOPTET_PLATFORM,
                ConnectorInstallEvent::UninstallWebhook,
                "shoptet:uninstall",
                Some("addon:uninstall webhook"),
            )
            .await
            .map_err(|error| ApiError::internal("uninstall the Shoptet connector", error))?;
        }
        Some(_) => {
            connectors::wipe_token_and_raise_kill_switch(
                &state.pool,
                tenant_id,
                shop_id,
                SHOPTET_PLATFORM,
            )
            .await
            .map_err(|error| ApiError::internal("tear down the Shoptet connector", error))?;
        }
        None => {
            shops::set_kill_switch(&state.pool, tenant_id, shop_id, true)
                .await
                .map_err(|error| ApiError::internal("raise the kill switch", error))?;
        }
    }

    // The durable credential is wiped by the state machine above; the cached short-lived API
    // token is this route's to forget so no process keeps using it after the uninstall.
    oauth::wipe_cached_api_token(&state.pool, tenant_id, shop_id)
        .await
        .map_err(|error| ApiError::internal("wipe the cached Shoptet API token", error))?;

    let shop = shops::get_shop(&state.pool, tenant_id, shop_id)
        .await
        .map_err(|error| ApiError::internal("load the uninstalled shop", error))?;

    if let Some(shop) = shop {
        let request = json!({
            "schema": 3,
            "reason": "shoptet_uninstall",
            "shop_id": shop.id,
            "platform": shop.platform,
            "currency": shop.currency,
            "time_zone": shop.time_zone,
            "kill": true,
        });
        publishes::request_publish(
            &state.pool,
            tenant_id,
            shop_id,
            &request,
            "shoptet:uninstall",
        )
        .await
        .map_err(|error| ApiError::internal("request a publish after uninstall", error))?;

        let mut tx = sc_db::begin_tenant_tx(&state.pool, tenant_id)
            .await
            .map_err(|error| ApiError::internal("begin the uninstall audit tx", error))?;
        audit::record_audit_event(
            &mut tx,
            tenant_id,
            Some(shop_id),
            "shoptet:uninstall",
            "connector.uninstalled",
            &json!({ "shop_id": shop_id, "platform": "shoptet" }),
        )
        .await
        .map_err(|error| ApiError::internal("record the uninstall audit event", error))?;
        tx.commit()
            .await
            .map_err(|error| ApiError::internal("commit the uninstall audit event", error))?;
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
        assert_eq!(
            parse_shop_id(Some("  ")).err().map(|error| error.status),
            Some(StatusCode::BAD_REQUEST)
        );
    }

    #[test]
    fn upstream_failures_are_reported_as_bad_gateway() {
        assert_eq!(
            bad_gateway("test", "upstream exploded").status,
            StatusCode::BAD_GATEWAY
        );
    }
}
