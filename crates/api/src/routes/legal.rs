//! Public legal pages (`/legal/privacy`, `/legal/terms`, `/legal/dpa`) and the authenticated
//! merchant help center (`/help`, `POST /help/support`) (`11e`).
//!
//! The legal pages are deliberately unauthenticated: Shoptet & Shopify app reviewers and
//! merchants must be able to open them without signing in. They render only static text plus
//! the env-configurable entity/contact names — no tenant data, no session, no cookies.

use crate::auth::AuthContext;
use crate::routes::{nav, record_audit, require_merchant, shops_for};
use crate::templates::{HelpTemplate, LegalTemplate};
use crate::{render, ApiError, ApiResult, AppState};
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::Form;
use sc_core::ad_rules::validate_safe_href;
use serde::Deserialize;
use serde_json::json;

#[derive(Debug, Deserialize)]
pub struct HelpQuery {
    pub lang: Option<String>,
    pub submitted: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SupportForm {
    #[serde(default)]
    pub shop_url: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub lang: Option<String>,
}

/// Normalizes a `?lang=` value to `en` | `cs` | `sk`; anything unrecognised falls back to `en`.
fn normalize_lang(raw: Option<&str>) -> &'static str {
    match raw.map(str::trim).unwrap_or_default() {
        "cs" => "cs",
        "sk" => "sk",
        _ => "en",
    }
}

fn legal_template(state: &AppState, page: &'static str, title: &'static str) -> LegalTemplate {
    LegalTemplate {
        page: page.to_string(),
        title: title.to_string(),
        entity_name: state.config.legal_entity_name.clone(),
        support_email: state.config.legal_support_email.clone(),
        dpo_email: state.config.legal_dpo_email.clone(),
    }
}

/// `GET /legal/privacy` — public, no `AuthContext` extractor.
pub async fn legal_privacy(State(state): State<AppState>) -> ApiResult<Response> {
    render(legal_template(&state, "privacy", "Privacy Policy"))
}

/// `GET /legal/terms` — public, no `AuthContext` extractor.
pub async fn legal_terms(State(state): State<AppState>) -> ApiResult<Response> {
    render(legal_template(&state, "terms", "Terms of Service"))
}

/// `GET /legal/dpa` — public, no `AuthContext` extractor.
pub async fn legal_dpa(State(state): State<AppState>) -> ApiResult<Response> {
    render(legal_template(&state, "dpa", "Data Processing Agreement"))
}

/// `GET /help?lang=en|cs|sk` — authenticated merchant help center.
pub async fn help_page(
    State(state): State<AppState>,
    ctx: AuthContext,
    Query(query): Query<HelpQuery>,
) -> ApiResult<Response> {
    require_merchant(&ctx)?;
    let shops = shops_for(&state, ctx.tenant_id).await?;
    let lang = normalize_lang(query.lang.as_deref());
    let submitted = query.submitted.as_deref() == Some("1");
    render(HelpTemplate {
        nav: nav(&ctx, &shops, "help"),
        lang: lang.to_string(),
        submitted,
        support_email: state.config.legal_support_email.clone(),
        error: String::new(),
    })
}

/// `POST /help/support` — validates the shop URL (`https://` only) and note length, records an
/// audit event, and redirects back to `/help?submitted=1`.
pub async fn help_support(
    State(state): State<AppState>,
    ctx: AuthContext,
    Form(form): Form<SupportForm>,
) -> ApiResult<Response> {
    require_merchant(&ctx)?;
    let lang = normalize_lang(form.lang.as_deref());

    let shop_url = form.shop_url.unwrap_or_default().trim().to_string();
    // Links are https:// only — javascript:, http://, data: and empty values are rejected.
    if shop_url.is_empty() || !shop_url.starts_with("https://") {
        return Err(ApiError::bad_request("shop_url must be an https:// URL"));
    }
    validate_safe_href(&shop_url)
        .map_err(|_| ApiError::bad_request("shop_url must be a valid https:// URL"))?;

    let note = form.note.unwrap_or_default().trim().to_string();
    if note.chars().count() > 1000 {
        return Err(ApiError::bad_request(
            "note must be at most 1000 characters",
        ));
    }

    record_audit(
        &state,
        &ctx,
        None,
        "support.shop_link_submitted",
        &json!({
            "shop_url": shop_url,
            "note_length": note.chars().count(),
            "lang": lang,
        }),
    )
    .await?;

    Ok(Redirect::to(&format!("/help?lang={lang}&submitted=1")).into_response())
}
