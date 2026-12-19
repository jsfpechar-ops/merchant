//! Magic-link sign-in, the development quick-login and logout.
//!
//! Only the SHA-256 of a token is ever stored, and the tenant for a new session comes from
//! the email's membership — never from the request body.

use crate::auth::{
    cleared_cookie, context_from_headers, hash_token, new_session_token, session_cookie,
    AuthContext,
};
use crate::forms::{MagicLinkForm, MagicLinkQuery};
use crate::templates::{LoginTemplate, MagicConfirmTemplate};
use crate::{render, ApiError, ApiResult, AppState};
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::Form;
use chrono::{Duration, Utc};
use sc_core::TenantId;
use serde::Deserialize;
use std::time::Duration as StdDuration;

pub const MAGIC_LINK_TTL_MINUTES: i64 = 15;
pub const SESSION_TTL_DAYS: i64 = 30;
pub const DEV_ACCOUNT_EMAIL: &str = "dev@merchant.local";
/// At most this many links may be requested per address inside the cooldown window.
pub const MAGIC_LINK_MAX_PER_WINDOW: i64 = 3;
pub const MAGIC_LINK_COOLDOWN_MINUTES: i64 = 15;
/// The query parameter name lives here once, so no handler can hand-assemble a sign-in URL.
pub const MAGIC_LINK_TOKEN_PARAM: &str = "token";

const RESEND_ENDPOINT: &str = "https://api.resend.com/emails";
const RESEND_CONNECT_TIMEOUT: StdDuration = StdDuration::from_secs(3);
const RESEND_REQUEST_TIMEOUT: StdDuration = StdDuration::from_secs(5);

/// `POST /auth/magic/consume` body. The token travels in the confirm form, never in a redirect.
#[derive(Debug, Clone, Deserialize)]
pub struct MagicLinkConsumeForm {
    pub token: String,
}

pub async fn login_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<MagicLinkQuery>,
) -> ApiResult<Response> {
    if context_from_headers(&state, &headers).await.is_some() {
        return Ok(Redirect::to("/").into_response());
    }

    let error = if query.sent.as_deref() == Some("1") {
        "Check your inbox for the sign-in link.".to_string()
    } else {
        String::new()
    };

    render(LoginTemplate {
        error,
        dev_bypass: state.config.dev_auth_bypass,
        app_env: state.config.app_env.clone(),
    })
}

/// `GET /auth/magic` renders the confirmation form and deliberately does not touch the
/// database: mailbox security scanners pre-fetch links, and a token burned by a scanner would lock
/// the merchant out. `POST /auth/magic/consume` is the only consumer.
pub async fn magic_link(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<MagicLinkQuery>,
) -> ApiResult<Response> {
    if context_from_headers(&state, &headers).await.is_some() {
        return Ok(Redirect::to("/").into_response());
    }

    let token = match query.token.as_deref().map(str::trim) {
        Some(token) if !token.is_empty() => token.to_string(),
        _ => {
            if state.config.dev_auth_bypass {
                return dev_login(&state).await;
            }
            return Ok(Redirect::to("/login").into_response());
        }
    };

    render(MagicConfirmTemplate { token })
}

/// `POST /auth/magic/consume` burns the single-use row and starts the session.
pub async fn consume_magic_link_post(
    State(state): State<AppState>,
    Form(form): Form<MagicLinkConsumeForm>,
) -> ApiResult<Response> {
    let token = form.token.trim();
    if token.is_empty() {
        return Ok(Redirect::to("/login").into_response());
    }

    let consumed = sc_db::repos::auth::consume_magic_link(&state.pool, &hash_token(token))
        .await
        .map_err(|error| ApiError::internal("consume magic link", error))?;

    let email = match consumed {
        Some((_, email)) => email,
        None => return Ok(Redirect::to("/login").into_response()),
    };

    start_session(&state, &email).await
}

pub async fn send_magic_link(
    State(state): State<AppState>,
    Form(form): Form<MagicLinkForm>,
) -> ApiResult<Response> {
    let email = form.email.unwrap_or_default().trim().to_ascii_lowercase();
    if email.is_empty() || !email.contains('@') {
        return render_with_error(&state, "Enter a valid email address.");
    }

    if state.config.dev_auth_bypass {
        return dev_login(&state).await;
    }

    let dev_log_only =
        state.config.app_env.eq_ignore_ascii_case("dev") && state.config.resend_api_key.is_none();
    if !dev_log_only && state.config.resend_api_key.is_none() {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "email delivery is not configured",
        ));
    }

    // An unknown address and an address over its send budget answer exactly like a delivered
    // link: neither account existence nor cooldown state is observable from the outside.
    if !known_email(&state, &email).await?
        || recent_magic_links(&state, &email).await? >= MAGIC_LINK_MAX_PER_WINDOW
    {
        return Ok(Redirect::to("/login?sent=1").into_response());
    }

    let token = new_session_token();
    let expires_at = Utc::now() + Duration::minutes(MAGIC_LINK_TTL_MINUTES);
    sc_db::repos::auth::create_magic_link(&state.pool, &email, &hash_token(&token), expires_at)
        .await
        .map_err(|error| ApiError::internal("create magic link", error))?;

    let link = magic_link_url(&state, &token);
    if dev_log_only {
        tracing::info!(
            email = %email,
            link = %link,
            "development sign-in link (no mail transport is configured in dev)"
        );
    } else {
        deliver_magic_link(&state, &email, &link).await?;
    }

    Ok(Redirect::to("/login?sent=1").into_response())
}

pub async fn logout(
    State(state): State<AppState>,
    headers: HeaderMap,
    ctx: AuthContext,
) -> ApiResult<Response> {
    if let Some(token) = crate::auth::session_token(&headers) {
        let token_hash = hash_token(&token);
        let mut tx = sc_db::begin_tenant_tx(&state.pool, ctx.tenant_id)
            .await
            .map_err(|error| ApiError::internal("begin logout tx", error))?;
        sqlx::query("DELETE FROM sessions WHERE tenant_id = $1 AND token_hash = $2")
            .bind(ctx.tenant_id.as_i64())
            .bind(token_hash)
            .execute(&mut *tx)
            .await
            .map_err(|error| ApiError::internal("delete session", error))?;
        tx.commit()
            .await
            .map_err(|error| ApiError::internal("commit logout", error))?;
    }

    let cookie = HeaderValue::from_str(&cleared_cookie(state.secure_cookies()))
        .map_err(|error| ApiError::internal("clear cookie header", error))?;
    let mut response = Redirect::to("/login").into_response();
    response.headers_mut().insert(header::SET_COOKIE, cookie);
    Ok(response)
}

/// Development-only shortcut: sign in as the local operator account without a mail round trip.
/// `AppConfig::from_env` refuses to start when this is enabled outside `APP_ENV=dev`.
async fn dev_login(state: &AppState) -> ApiResult<Response> {
    if !state.config.dev_auth_bypass {
        return Err(ApiError::new(
            axum::http::StatusCode::FORBIDDEN,
            "development login is disabled",
        ));
    }
    ensure_dev_account(state).await?;
    start_session(state, DEV_ACCOUNT_EMAIL).await
}

async fn ensure_dev_account(state: &AppState) -> ApiResult<()> {
    let user_id: i64 = sqlx::query_scalar(
        "INSERT INTO users (email, display_name) VALUES ($1, 'Dev Owner') \
         ON CONFLICT (email) DO UPDATE SET email = EXCLUDED.email RETURNING id",
    )
    .bind(DEV_ACCOUNT_EMAIL)
    .fetch_one(&state.pool)
    .await
    .map_err(|error| ApiError::internal("ensure dev user", error))?;

    let tenant_id: i64 = sqlx::query_scalar(
        "INSERT INTO orgs (name, slug) VALUES ('Development', 'dev') \
         ON CONFLICT (slug) DO UPDATE SET name = EXCLUDED.name RETURNING id",
    )
    .fetch_one(&state.pool)
    .await
    .map_err(|error| ApiError::internal("ensure dev org", error))?;

    let mut tx = sc_db::begin_tenant_tx(&state.pool, TenantId(tenant_id))
        .await
        .map_err(|error| ApiError::internal("begin dev membership tx", error))?;
    sqlx::query(
        "INSERT INTO memberships (tenant_id, user_id, role) VALUES ($1, $2, 'owner') \
         ON CONFLICT (tenant_id, user_id) DO NOTHING",
    )
    .bind(tenant_id)
    .bind(user_id)
    .execute(&mut *tx)
    .await
    .map_err(|error| ApiError::internal("ensure dev membership", error))?;
    tx.commit()
        .await
        .map_err(|error| ApiError::internal("commit dev membership", error))?;
    Ok(())
}

/// The one place a sign-in URL is built. Nothing outside `dev` may log it.
fn magic_link_url(state: &AppState, token: &str) -> String {
    format!(
        "{}/auth/magic?{MAGIC_LINK_TOKEN_PARAM}={token}",
        state.config.public_base_url
    )
}

/// Asks the same `SECURITY DEFINER` helper the session start uses, so no magic-link row is
/// created for an address that has no workspace.
async fn known_email(state: &AppState, email: &str) -> ApiResult<bool> {
    let login: Option<(i64, i64, String)> =
        sqlx::query_as("SELECT user_id, tenant_id, role FROM sc_lookup_login($1)")
            .bind(email)
            .fetch_optional(&state.pool)
            .await
            .map_err(|error| ApiError::internal("lookup login", error))?;
    Ok(login.is_some())
}

/// Links requested by this address inside the cooldown window, used links included: the budget
/// protects the mailbox (and our sending reputation), not just the outstanding tokens.
async fn recent_magic_links(state: &AppState, email: &str) -> ApiResult<i64> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM magic_links WHERE email = $1 \
         AND created_at > NOW() - INTERVAL '15 minutes'",
    )
    .bind(email)
    .fetch_one(&state.pool)
    .await
    .map_err(|error| ApiError::internal("count magic links", error))
}

/// Delivers the sign-in link through Resend. Without a configured key a non-dev deployment cannot
/// deliver anything, so it answers `503` instead of pretending the mail went out.
async fn deliver_magic_link(state: &AppState, email: &str, link: &str) -> ApiResult<()> {
    let Some(api_key) = state.config.resend_api_key.as_deref() else {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "email delivery is not configured",
        ));
    };

    let client = reqwest::Client::builder()
        .connect_timeout(RESEND_CONNECT_TIMEOUT)
        .timeout(RESEND_REQUEST_TIMEOUT)
        .build()
        .map_err(|error| ApiError::internal("build the mail client", error))?;

    let payload = serde_json::json!({
        "from": state.config.mail_from,
        "to": [email],
        "subject": "Your merchant sign-in link",
        "text": format!(
            "Sign in to merchant: {link}\n\nThe link can be used once and expires in \
             {MAGIC_LINK_TTL_MINUTES} minutes. If you did not ask for it, ignore this email."
        ),
    });

    let response = client
        .post(RESEND_ENDPOINT)
        .bearer_auth(api_key)
        .json(&payload)
        .send()
        .await
        .map_err(|error| ApiError::internal("send the sign-in email", error))?;

    if !response.status().is_success() {
        return Err(ApiError::internal(
            "send the sign-in email",
            anyhow::anyhow!("resend answered {}", response.status()),
        ));
    }
    Ok(())
}

async fn start_session(state: &AppState, email: &str) -> ApiResult<Response> {
    let login: Option<(i64, i64, String)> =
        sqlx::query_as("SELECT user_id, tenant_id, role FROM sc_lookup_login($1)")
            .bind(email)
            .fetch_optional(&state.pool)
            .await
            .map_err(|error| ApiError::internal("lookup login", error))?;

    let (user_id, tenant_id, _role) = match login {
        Some(row) => row,
        None => {
            return render_with_error(
                state,
                "That email has no workspace. Ask an owner to invite you.",
            );
        }
    };

    let token = new_session_token();
    let expires_at = Utc::now() + Duration::days(SESSION_TTL_DAYS);
    sc_db::repos::auth::create_session(
        &state.pool,
        TenantId(tenant_id),
        user_id,
        &hash_token(&token),
        expires_at,
    )
    .await
    .map_err(|error| ApiError::internal("create session", error))?;

    let cookie = HeaderValue::from_str(&session_cookie(&token, state.secure_cookies()))
        .map_err(|error| ApiError::internal("session cookie header", error))?;
    let mut response = Redirect::to("/").into_response();
    response.headers_mut().insert(header::SET_COOKIE, cookie);
    Ok(response)
}

fn render_with_error(state: &AppState, message: &str) -> ApiResult<Response> {
    render(LoginTemplate {
        error: message.to_string(),
        dev_bypass: state.config.dev_auth_bypass,
        app_env: state.config.app_env.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use askama::Template;

    #[test]
    fn magic_link_and_session_lifetimes_are_bounded() {
        const { assert!(MAGIC_LINK_TTL_MINUTES <= 30) };
        const { assert!(SESSION_TTL_DAYS <= 30) };
        const { assert!(MAGIC_LINK_COOLDOWN_MINUTES <= 15) };
        assert_eq!(MAGIC_LINK_MAX_PER_WINDOW, 3);
    }

    #[test]
    fn dev_account_email_is_not_a_real_domain() {
        assert!(DEV_ACCOUNT_EMAIL.ends_with(".local"));
    }

    #[test]
    fn the_confirm_form_posts_to_the_consume_route() {
        let rendered = MagicConfirmTemplate {
            token: "abc123".to_string(),
        }
        .render()
        .expect("render the confirm form");
        assert!(rendered.contains("method=\"post\""));
        assert!(rendered.contains("action=\"/auth/magic/consume\""));
        assert!(rendered.contains("name=\"token\" value=\"abc123\""));
    }

    #[test]
    fn the_resend_client_keeps_its_documented_timeouts() {
        assert_eq!(RESEND_CONNECT_TIMEOUT, StdDuration::from_secs(3));
        assert_eq!(RESEND_REQUEST_TIMEOUT, StdDuration::from_secs(5));
        assert_eq!(RESEND_ENDPOINT, "https://api.resend.com/emails");
    }

    #[test]
    fn the_sign_in_url_is_built_from_one_parameter_constant() {
        assert_eq!(MAGIC_LINK_TOKEN_PARAM, "token");
        assert!(!MAGIC_LINK_TOKEN_PARAM.contains('='));
    }

    #[tokio::test]
    async fn a_non_dev_deployment_without_a_mail_key_refuses_to_send() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://user:pass@127.0.0.1:1/db")
            .expect("lazy pool");
        let config = crate::config::AppConfig::for_tests(
            "127.0.0.1:0",
            "postgres://user:pass@127.0.0.1:1/db",
            sc_analytics::ClickHouseConfig::from_env(),
            "/tmp/sc-api-magic-link-test",
        );
        let state = AppState::new(pool, config.clickhouse.client(), config);
        let error = deliver_magic_link(&state, "owner@example.eu", "http://127.0.0.1:8080/x")
            .await
            .expect_err("no key means no delivery");
        assert_eq!(error.status, StatusCode::SERVICE_UNAVAILABLE);
    }
}
