//! Session authentication, the `AuthContext` extractor and security headers.
//!
//! The tenant is *only* ever derived from a resolved opaque session cookie. No handler reads a
//! tenant from a query string, path segment or form body.

use crate::AppState;
use axum::extract::FromRequestParts;
use axum::http::{header, request::Parts, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use sc_core::TenantId;
use sha2::{Digest, Sha256};

pub const SESSION_COOKIE: &str = "sc_session";

/// Thirty days, matching `routes::session::SESSION_TTL_DAYS`: the cookie must not outlive the row
/// it points at, and it must survive a browser restart so a merchant is not signed out daily.
pub const SESSION_MAX_AGE_SECS: i64 = 30 * 24 * 60 * 60;

/// Scope a Reporting API key needs for every `/api/v1/reports/*` read.
pub const REPORTS_READ_SCOPE: &str = "reports:read";

pub fn hash_token(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

/// Reads our opaque `sc_session` cookie out of the request headers.
pub fn session_token(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    raw.split(';').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        if name.trim() == SESSION_COOKIE {
            let token = value.trim();
            if token.is_empty() {
                None
            } else {
                Some(token.to_string())
            }
        } else {
            None
        }
    })
}

/// A resolved bearer key. It never carries a role: a key can only read reports.
#[derive(Debug, Clone)]
pub struct ApiKeyContext {
    pub key_id: i64,
    pub tenant_id: TenantId,
    pub scopes: serde_json::Value,
}

impl ApiKeyContext {
    pub fn allows(&self, scope: &str) -> bool {
        sc_db::repos::reports::has_scope(&self.scopes, scope)
    }
}

/// Who is calling a reporting endpoint: a dashboard session or a scoped API key.
#[derive(Debug, Clone)]
pub enum ReportAuth {
    Session(AuthContext),
    ApiKey(ApiKeyContext),
}

impl ReportAuth {
    pub fn tenant_id(&self) -> TenantId {
        match self {
            Self::Session(context) => context.tenant_id,
            Self::ApiKey(context) => context.tenant_id,
        }
    }

    pub fn session(&self) -> Option<&AuthContext> {
        match self {
            Self::Session(context) => Some(context),
            Self::ApiKey(_) => None,
        }
    }

    pub fn allows_reports_read(&self) -> bool {
        match self {
            Self::Session(_) => true,
            Self::ApiKey(context) => context.allows(REPORTS_READ_SCOPE),
        }
    }

    /// The sponsor a `sponsor` session is bound to. An API key never carries a sponsor scope.
    pub fn sponsor_scope(&self) -> Option<i64> {
        match self {
            Self::Session(context) => context.sponsor_scope(),
            Self::ApiKey(_) => None,
        }
    }

    /// The role recorded in the audit log: `api_key` for a machine caller.
    pub fn actor_role(&self) -> &str {
        match self {
            Self::Session(context) => context.role.as_str(),
            Self::ApiKey(_) => "api_key",
        }
    }
}

/// Roles that may read every shop in the tenant. A `sponsor` is not one of them.
pub const MERCHANT_READ_ROLES: [&str; 5] = ["owner", "admin", "editor", "viewer", "agency"];

#[derive(Debug, Clone)]
pub struct AuthContext {
    pub user_id: i64,
    pub tenant_id: TenantId,
    pub role: String,
    /// Bound sponsor for `role = "sponsor"`, `None` for every merchant role.
    pub sponsor_id: Option<i64>,
}

impl AuthContext {
    pub fn new(
        user_id: i64,
        tenant_id: TenantId,
        role: impl Into<String>,
        sponsor_id: Option<i64>,
    ) -> Self {
        Self {
            user_id,
            tenant_id,
            role: role.into(),
            sponsor_id,
        }
    }

    /// Campaign and placement writes: `owner`, `admin`, `editor` and `agency`. A `viewer` and a
    /// `sponsor` never write (`05b` RBAC matrix).
    pub fn can_write(&self) -> bool {
        matches!(self.role.as_str(), "owner" | "admin" | "editor" | "agency")
    }

    /// Reading the audit trail: `owner`, `admin`, `editor` and `agency` (`05b` RBAC matrix).
    /// `viewer` and `sponsor` are denied (`403`).
    pub fn can_read_audit(&self) -> bool {
        matches!(self.role.as_str(), "owner" | "admin" | "editor" | "agency")
    }

    /// Creating, listing and revoking Reporting API keys: `owner` and `admin` only.
    pub fn can_manage_api_keys(&self) -> bool {
        matches!(self.role.as_str(), "owner" | "admin")
    }

    /// The sponsor whose data this session may read, if any. When `Some`, every report query must
    /// carry `sponsor_id = <that id>` and a caller-supplied filter may never override it.
    pub fn sponsor_scope(&self) -> Option<i64> {
        match self.role.as_str() {
            "sponsor" => self.sponsor_id,
            _ => None,
        }
    }

    /// Merchant screens (`/shops`, `/placements`, `/creatives`, `/publishes`, the Advisor) are for
    /// tenant roles only: a sponsor sees its own proof report and nothing else.
    pub fn is_merchant(&self) -> bool {
        MERCHANT_READ_ROLES.contains(&self.role.as_str())
    }

    /// The actor written to `audit_log` and `state_transitions`. The user id makes two people with
    /// the same role distinguishable; the role keeps the existing greps working.
    pub fn audit_actor(&self) -> String {
        format!("user:{}:{}", self.user_id, self.role)
    }
}

#[derive(Debug)]
pub enum AuthError {
    /// HTML navigation: send the browser to the login page.
    Login,
    /// API call: never redirect a machine client.
    Unauthorized,
}

impl IntoResponse for AuthError {
    fn into_response(self) -> Response {
        match self {
            Self::Login => Redirect::to("/login").into_response(),
            Self::Unauthorized => {
                (StatusCode::UNAUTHORIZED, "authentication required").into_response()
            }
        }
    }
}

impl FromRequestParts<AppState> for AuthContext {
    type Rejection = AuthError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let is_api = parts.uri.path().starts_with("/api/");
        let reject = || {
            if is_api {
                AuthError::Unauthorized
            } else {
                AuthError::Login
            }
        };

        context_from_headers(state, &parts.headers)
            .await
            .ok_or_else(reject)
    }
}

/// Reads a `Bearer <token>` credential out of the `Authorization` header.
pub fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, token) = raw.split_once(char::is_whitespace)?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
    }
}

impl FromRequestParts<AppState> for ReportAuth {
    type Rejection = AuthError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        if parts.headers.contains_key(header::AUTHORIZATION) {
            let token = bearer_token(&parts.headers).ok_or(AuthError::Unauthorized)?;
            let resolved = sc_db::repos::reports::resolve_api_key(&state.pool, &hash_token(&token))
                .await
                .ok()
                .flatten()
                .ok_or(AuthError::Unauthorized)?;
            let tenant_id = TenantId(resolved.tenant_id);
            let _ = sc_db::repos::reports::touch_api_key(&state.pool, tenant_id, resolved.id).await;
            return Ok(ReportAuth::ApiKey(ApiKeyContext {
                key_id: resolved.id,
                tenant_id,
                scopes: resolved.scopes,
            }));
        }

        context_from_headers(state, &parts.headers)
            .await
            .map(ReportAuth::Session)
            .ok_or(AuthError::Unauthorized)
    }
}

/// Resolves the session for handlers that must render even without authentication
/// (`/login`). Returns `None` for a missing, unknown or expired session.
pub async fn context_from_headers(state: &AppState, headers: &HeaderMap) -> Option<AuthContext> {
    let token = session_token(headers)?;
    let resolved = sc_db::repos::auth::resolve_session(&state.pool, &hash_token(&token))
        .await
        .ok()??;
    if !session_identity_allowed(&resolved.role, resolved.sponsor_id) {
        return None;
    }
    Some(AuthContext::new(
        resolved.user_id,
        TenantId(resolved.tenant_id),
        resolved.role,
        resolved.sponsor_id,
    ))
}

/// A resolved row is only usable when its membership still grants a real actor: a merchant role,
/// or a sponsor bound to exactly one sponsor. Anything else is treated as no session at all.
fn session_identity_allowed(role: &str, sponsor_id: Option<i64>) -> bool {
    if role == "sponsor" {
        sponsor_id.is_some()
    } else {
        MERCHANT_READ_ROLES.contains(&role)
    }
}

pub fn session_cookie(token: &str, secure: bool) -> String {
    let mut value = format!(
        "{SESSION_COOKIE}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={SESSION_MAX_AGE_SECS}"
    );
    if secure {
        value.push_str("; Secure");
    }
    value
}

pub fn cleared_cookie(secure: bool) -> String {
    let mut value = format!("{SESSION_COOKIE}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0");
    if secure {
        value.push_str("; Secure");
    }
    value
}

/// Every inline `<script>` in the Askama templates is pinned here by the SHA-256 of its exact
/// bytes between `<script>` and `</script>`; `every_inline_script_hash_is_pinned_in_the_csp`
/// fails the build when a template script changes without its hash being updated. `unsafe-inline`
/// is never allowed for `script-src`.
const CSP: &str = "default-src 'self'; img-src 'self' https:; style-src 'self' 'unsafe-inline'; \
                   script-src 'self' 'sha256-zxKdR/Bhp6L6An289IG/xgZWZTm5H6/R52TCNSnWnQU=' \
                   'sha256-Om2PImDRi6uJt81b75/4RH5Q+sUCTJEjfNkvDOHw5I0='; \
                   base-uri 'self'; form-action 'self'; frame-ancestors 'none'";

const HSTS: &str = "max-age=31536000; includeSubDomains";

/// Endpoints called by another server (HMAC-signed webhooks, the order ingest, the MCP transport)
/// carry no browser origin, so the browser CSRF gate must never judge them.
const CSRF_EXEMPT_PREFIXES: [&str; 3] = ["/v1/webhooks/", "/v1/orders", "/api/v1/mcp"];

/// Cross-site state change gate. A browser sends `Sec-Fetch-Site` and `Origin`; a non-browser
/// client (an integration test, a CLI) sends neither, so absence is *not* a rejection reason.
/// When `require_https` is `true` (every deployment outside `dev`), an `http://` origin is also
/// rejected so a downgraded origin can never submit to an HTTPS host.
pub fn csrf_violation(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    require_https: bool,
) -> bool {
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return false;
    }
    if CSRF_EXEMPT_PREFIXES
        .iter()
        .any(|prefix| path.starts_with(prefix))
    {
        return false;
    }
    if let Some(site) = headers
        .get("sec-fetch-site")
        .and_then(|value| value.to_str().ok())
    {
        let site = site.trim();
        if !site.eq_ignore_ascii_case("same-origin") && !site.eq_ignore_ascii_case("none") {
            return true;
        }
    }
    if let (Some(origin), Some(host)) = (
        headers
            .get(header::ORIGIN)
            .and_then(|value| value.to_str().ok()),
        headers
            .get(header::HOST)
            .and_then(|value| value.to_str().ok()),
    ) {
        let origin = origin.trim();
        let origin_host = if require_https {
            origin.strip_prefix("https://")
        } else {
            origin
                .strip_prefix("https://")
                .or_else(|| origin.strip_prefix("http://"))
        };
        match origin_host {
            Some(origin_host) if origin_host.eq_ignore_ascii_case(host.trim()) => {}
            _ => return true,
        }
    }
    false
}

pub async fn security_headers(
    axum::extract::State(state): axum::extract::State<AppState>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    let path = request.uri().path().to_string();
    if csrf_violation(
        request.method(),
        &path,
        request.headers(),
        state.secure_cookies(),
    ) {
        return (StatusCode::FORBIDDEN, "request rejected: cross-site origin").into_response();
    }

    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("strict-origin-when-cross-origin"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    );
    if state.secure_cookies() {
        headers.insert(
            header::STRICT_TRANSPORT_SECURITY,
            HeaderValue::from_static(HSTS),
        );
    }
    // An authenticated page must never be replayed by an intermediary; media keeps its own
    // `Cache-Control` because its body is content-addressed and immutable.
    if !path.starts_with("/static/") && !headers.contains_key(header::CACHE_CONTROL) {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    response
}

/// A fresh opaque session token. Only its SHA-256 is ever stored.
pub fn new_session_token() -> String {
    uuid::Uuid::now_v7().simple().to_string() + &uuid::Uuid::new_v4().simple().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;

    fn headers_with_cookie(cookie: &str) -> HeaderMap {
        let request = Request::builder()
            .uri("/")
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .expect("request");
        request.into_parts().0.headers
    }

    #[test]
    fn reads_only_the_session_cookie() {
        let headers = headers_with_cookie("other=1; sc_session=abc123; x=2");
        assert_eq!(session_token(&headers).as_deref(), Some("abc123"));

        let missing = headers_with_cookie("other=1");
        assert_eq!(session_token(&missing), None);

        let empty = headers_with_cookie("sc_session=");
        assert_eq!(session_token(&empty), None);
    }

    #[test]
    fn reads_only_valid_bearer_authorization_headers() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer sc_token_123"),
        );
        assert_eq!(bearer_token(&headers).as_deref(), Some("sc_token_123"));

        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Basic dXNlcjpwYXNz"),
        );
        assert_eq!(bearer_token(&headers), None);

        headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer   "));
        assert_eq!(bearer_token(&headers), None);
    }

    #[test]
    fn token_hash_is_sha256_and_not_reversible() {
        let hash = hash_token("abc123");
        assert_eq!(hash.len(), 32);
        assert_ne!(hash, hash_token("abc124"));
        assert_eq!(hash, hash_token("abc123"));
    }

    #[test]
    fn cookie_attributes_follow_the_environment() {
        let dev = session_cookie("t", false);
        assert!(dev.contains("HttpOnly"));
        assert!(dev.contains("SameSite=Lax"));
        assert!(!dev.contains("Secure"));
        assert!(dev.ends_with(&format!("Max-Age={SESSION_MAX_AGE_SECS}")));

        let prod = session_cookie("t", true);
        assert!(prod.contains("Secure"));
        assert!(prod.contains("Max-Age=2592000"));
        assert!(cleared_cookie(true).contains("Max-Age=0"));
    }

    #[test]
    fn the_security_headers_are_locked_down() {
        for directive in [
            "default-src 'self'",
            "base-uri 'self'",
            "form-action 'self'",
            "frame-ancestors 'none'",
        ] {
            assert!(CSP.contains(directive), "{directive}");
        }
        assert!(
            !CSP.contains("  "),
            "the line continuation must not leave double spaces"
        );
        assert_eq!(HSTS, "max-age=31536000; includeSubDomains");
    }

    /// Standard base64 with padding, the encoding CSP hash sources use.
    fn base64(bytes: &[u8]) -> String {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
        for chunk in bytes.chunks(3) {
            let triple = (u32::from(chunk[0]) << 16)
                | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
                | u32::from(*chunk.get(2).unwrap_or(&0));
            out.push(ALPHABET[((triple >> 18) & 63) as usize] as char);
            out.push(ALPHABET[((triple >> 12) & 63) as usize] as char);
            out.push(if chunk.len() > 1 {
                ALPHABET[((triple >> 6) & 63) as usize] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                ALPHABET[(triple & 63) as usize] as char
            } else {
                '='
            });
        }
        out
    }

    /// The CSP hash source of every inline `<script>` in a template: the SHA-256 of the exact
    /// bytes between `<script>` and `</script>`, which is what the browser hashes.
    fn inline_script_csp_sources(template: &str) -> Vec<String> {
        let mut sources = Vec::new();
        let mut rest = template;
        while let Some(start) = rest.find("<script>") {
            let after_open = &rest[start + "<script>".len()..];
            let end = after_open
                .find("</script>")
                .expect("inline script must be closed");
            let digest = Sha256::digest(&after_open.as_bytes()[..end]);
            sources.push(format!("'sha256-{}'", base64(&digest)));
            rest = &after_open[end + "</script>".len()..];
        }
        sources
    }

    /// `10a` matrix row: the inline `<script>` bytes of every template must match a pinned
    /// `'sha256-...'` source in the CSP byte-for-byte, and `script-src` never allows
    /// `'unsafe-inline'`.
    #[test]
    fn every_inline_script_hash_is_pinned_in_the_csp() {
        let script_directive = CSP
            .split(';')
            .map(str::trim)
            .find(|part| part.starts_with("script-src"))
            .expect("script-src directive");
        assert!(
            !script_directive.contains("unsafe-inline"),
            "script-src must never allow 'unsafe-inline'"
        );
        for template in [
            include_str!("../templates/embed.html"),
            include_str!("../templates/banner_builder.html"),
        ] {
            let sources = inline_script_csp_sources(template);
            assert!(
                !sources.is_empty(),
                "template must contain an inline script"
            );
            for source in sources {
                assert!(
                    CSP.contains(&source),
                    "CSP is missing {source}; pin the new script hash in auth.rs"
                );
            }
        }
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(
                header::HeaderName::from_bytes(name.as_bytes()).expect("header name"),
                HeaderValue::from_str(value).expect("header value"),
            );
        }
        headers
    }

    #[test]
    fn same_origin_state_changes_are_allowed_and_cross_site_ones_are_refused() {
        let post = Method::POST;
        assert!(!csrf_violation(&post, "/shops", &HeaderMap::new(), true));
        assert!(!csrf_violation(
            &post,
            "/shops",
            &headers(&[("sec-fetch-site", "same-origin")]),
            true
        ));
        assert!(!csrf_violation(
            &post,
            "/shops",
            &headers(&[("sec-fetch-site", "none")]),
            true
        ));
        assert!(!csrf_violation(
            &post,
            "/shops",
            &headers(&[
                ("origin", "https://Admin.Merchant.Example.EU"),
                ("host", "admin.merchant.example.eu"),
            ]),
            true
        ));
        assert!(!csrf_violation(
            &post,
            "/shops",
            &headers(&[
                ("origin", "http://127.0.0.1:8080"),
                ("host", "127.0.0.1:8080"),
            ]),
            false
        ));

        assert!(
            csrf_violation(
                &post,
                "/shops",
                &headers(&[
                    ("origin", "http://admin.merchant.example.eu"),
                    ("host", "admin.merchant.example.eu"),
                ]),
                true
            ),
            "downgraded http:// origin must be rejected when HTTPS is required"
        );
        assert!(csrf_violation(
            &post,
            "/shops",
            &headers(&[("sec-fetch-site", "cross-site")]),
            true
        ));
        assert!(csrf_violation(
            &post,
            "/shops",
            &headers(&[
                ("origin", "https://evil.example"),
                ("host", "admin.merchant.example.eu"),
            ]),
            true
        ));
    }

    #[test]
    fn reads_and_server_to_server_endpoints_are_exempt_from_the_csrf_gate() {
        let cross_site = headers(&[
            ("sec-fetch-site", "cross-site"),
            ("origin", "https://evil.example"),
            ("host", "admin.merchant.example.eu"),
        ]);
        for method in [Method::GET, Method::HEAD, Method::OPTIONS] {
            assert!(
                !csrf_violation(&method, "/shops", &cross_site, true),
                "{method}"
            );
        }
        for path in ["/v1/webhooks/shoptet", "/v1/orders", "/api/v1/mcp"] {
            assert!(
                !csrf_violation(&Method::POST, path, &cross_site, true),
                "{path} is called by another server"
            );
        }
        assert!(csrf_violation(
            &Method::POST,
            "/publishes",
            &cross_site,
            true
        ));
    }

    #[test]
    fn only_merchant_roles_reach_merchant_screens() {
        for role in ["owner", "admin", "editor", "viewer", "agency"] {
            assert!(ctx(role).is_merchant(), "{role}");
        }
        assert!(!ctx("sponsor").is_merchant());
        assert!(!AuthContext::new(1, TenantId(1), "auditor", None).is_merchant());
    }

    #[test]
    fn the_audit_actor_names_the_user_and_the_role() {
        assert_eq!(ctx("owner").audit_actor(), "user:1:owner");
        assert_eq!(
            AuthContext::new(42, TenantId(7), "viewer", None).audit_actor(),
            "user:42:viewer"
        );
    }

    #[test]
    fn a_session_row_is_usable_only_for_a_real_actor() {
        for role in ["owner", "admin", "editor", "viewer", "agency"] {
            assert!(session_identity_allowed(role, None), "{role}");
            assert!(session_identity_allowed(role, Some(9)), "{role}");
        }
        assert!(session_identity_allowed("sponsor", Some(9)));
        assert!(
            !session_identity_allowed("sponsor", None),
            "an unbound sponsor must never fall back to every sponsor"
        );
        assert!(!session_identity_allowed("auditor", None));
    }

    fn ctx(role: &str) -> AuthContext {
        AuthContext::new(1, TenantId(1), role, None)
    }

    #[test]
    fn only_editor_roles_may_write() {
        assert!(ctx("owner").can_write());
        assert!(ctx("admin").can_write());
        assert!(ctx("editor").can_write());
        assert!(ctx("agency").can_write());
        assert!(!ctx("viewer").can_write());
        assert!(!ctx("sponsor").can_write());
    }

    #[test]
    fn audit_reads_are_open_to_editor_roles_but_never_to_viewer_or_sponsor() {
        for role in ["owner", "admin", "editor", "agency"] {
            assert!(ctx(role).can_read_audit(), "{role}");
        }
        assert!(!ctx("viewer").can_read_audit());
        assert!(!ctx("sponsor").can_read_audit());
    }

    #[test]
    fn api_keys_stay_with_owner_and_admin() {
        assert!(ctx("owner").can_manage_api_keys());
        assert!(ctx("admin").can_manage_api_keys());
        for role in ["editor", "agency", "viewer", "sponsor"] {
            assert!(!ctx(role).can_manage_api_keys(), "{role}");
        }
    }

    #[test]
    fn a_sponsor_session_only_ever_sees_its_own_sponsor() {
        let sponsor = AuthContext::new(9, TenantId(1), "sponsor", Some(41));
        assert_eq!(sponsor.sponsor_scope(), Some(41));
        assert_eq!(sponsor.sponsor_id, Some(41));
        let owner = ctx("owner");
        assert_eq!(owner.sponsor_scope(), None);
        let unbound = AuthContext::new(9, TenantId(1), "sponsor", None);
        assert_eq!(
            unbound.sponsor_scope(),
            None,
            "an unbound sponsor session reads nothing and never falls back to all sponsors"
        );
    }
}
