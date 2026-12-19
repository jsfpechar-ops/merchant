//! OAuth 2.1 scopes, bearer tokens, RFC 9207 issuer validation and per-tool authorisation
//! (`docs/AGENTIC.md` §6).
//!
//! Authorisation happens *before* any MCP handler runs: a request without a valid token is
//! rejected with `401`, and a request for a tool the token's scopes do not cover is rejected with
//! `403`, in both cases with no shop data in the response.

use axum::http::{header, HeaderMap, StatusCode};
use chrono::{DateTime, Utc};
use sc_actions::ActionRegistry;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// The scopes from `docs/AGENTIC.md` §6. Defaults for a new client are read-only plus drafts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    ReportsRead,
    CatalogRead,
    CampaignsRead,
    CampaignsWriteDraft,
    CampaignsPublish,
    CreativesWrite,
    SettingsWrite,
    SponsorsRead,
    SponsorsWrite,
}

impl Scope {
    pub const ALL: [Scope; 9] = [
        Scope::ReportsRead,
        Scope::CatalogRead,
        Scope::CampaignsRead,
        Scope::CampaignsWriteDraft,
        Scope::CampaignsPublish,
        Scope::CreativesWrite,
        Scope::SettingsWrite,
        Scope::SponsorsRead,
        Scope::SponsorsWrite,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReportsRead => "reports:read",
            Self::CatalogRead => "catalog:read",
            Self::CampaignsRead => "campaigns:read",
            Self::CampaignsWriteDraft => "campaigns:write_draft",
            Self::CampaignsPublish => "campaigns:publish",
            Self::CreativesWrite => "creatives:write",
            Self::SettingsWrite => "settings:write",
            Self::SponsorsRead => "sponsors:read",
            Self::SponsorsWrite => "sponsors:write",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|scope| scope.as_str() == raw.trim())
    }

    /// The default scopes a newly registered client gets: read-only plus drafts.
    pub fn default_read_only() -> Vec<Scope> {
        vec![
            Scope::ReportsRead,
            Scope::CatalogRead,
            Scope::CampaignsRead,
            Scope::CampaignsWriteDraft,
        ]
    }
}

/// The scope a tool call needs. Read tools only ever need read scopes; every mutating tool
/// requires a non-read scope so a strictly read-only token can never write.
pub fn required_scope_for_tool(tool: &str) -> Option<Scope> {
    match tool {
        "get_shop_overview"
        | "run_report"
        | "explain_metric"
        | "export_csv"
        | "get_recommendations" => Some(Scope::ReportsRead),
        "search_catalog" => Some(Scope::CatalogRead),
        "list_placements" | "list_campaigns" | "get_campaign" | "preview" | "get_activity_log" => {
            Some(Scope::CampaignsRead)
        }
        "set_product_rule"
        | "swap_out_of_stock"
        | "propose_publish"
        | "pause"
        | "pause_line_item"
        | "undo_change"
        | "create_campaign_draft"
        | "update_campaign_draft"
        | "schedule_season" => Some(Scope::CampaignsWriteDraft),
        "publish" | "publish_campaign" | "rollback_publish" => Some(Scope::CampaignsPublish),
        "upload_creative" | "approve_creative_variant" => Some(Scope::CreativesWrite),
        "set_placement_enabled" | "run_experiment" => Some(Scope::SettingsWrite),
        "adjust_sponsor_budget" | "set_reserve_price" => Some(Scope::SponsorsWrite),
        _ => None,
    }
}

/// Granted scopes of one token.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ScopeSet(pub Vec<Scope>);

impl ScopeSet {
    pub fn parse(raw: &str) -> Self {
        let mut scopes: Vec<Scope> = raw.split_whitespace().filter_map(Scope::parse).collect();
        scopes.sort_unstable();
        scopes.dedup();
        Self(scopes)
    }

    pub fn of(scopes: impl IntoIterator<Item = Scope>) -> Self {
        let mut scopes: Vec<Scope> = scopes.into_iter().collect();
        scopes.sort_unstable();
        scopes.dedup();
        Self(scopes)
    }

    pub fn contains(&self, scope: Scope) -> bool {
        self.0.contains(&scope)
    }

    pub fn to_scope_string(&self) -> String {
        self.0
            .iter()
            .map(|scope| scope.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// `true` when the token can only read.
    pub fn is_read_only(&self) -> bool {
        self.0.iter().all(|scope| {
            matches!(
                scope,
                Scope::ReportsRead
                    | Scope::CatalogRead
                    | Scope::CampaignsRead
                    | Scope::SponsorsRead
            )
        })
    }
}

/// Claims of one verified access token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenClaims {
    pub client_id: String,
    pub client_name: String,
    /// RFC 9207: the authorization server that issued the token.
    pub issuer: String,
    pub scopes: ScopeSet,
    pub expires_at: DateTime<Utc>,
    pub tenant_id: i64,
    /// Shops this grant covers. Empty means every shop of the tenant.
    #[serde(default)]
    pub shop_ids: Vec<i64>,
}

impl TokenClaims {
    pub fn covers_shop(&self, shop_id: i64) -> bool {
        self.shop_ids.is_empty() || self.shop_ids.contains(&shop_id)
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum AuthError {
    #[error("the request has no OAuth 2.1 bearer token")]
    MissingToken,
    #[error("the access token is not valid")]
    InvalidToken,
    #[error("the access token expired")]
    Expired,
    #[error("the token issuer `{found}` is not the expected issuer `{expected}` (RFC 9207)")]
    WrongIssuer { found: String, expected: String },
    #[error("the token does not grant `{required}`")]
    InsufficientScope { required: String },
    #[error("shop {shop_id} is outside the token's grant")]
    ShopNotGranted { shop_id: i64 },
    #[error("malformed JSON-RPC request: {0}")]
    MalformedRpc(&'static str),
}

impl AuthError {
    pub fn status(&self) -> StatusCode {
        match self {
            Self::InsufficientScope { .. } | Self::ShopNotGranted { .. } => StatusCode::FORBIDDEN,
            Self::MalformedRpc(_) => StatusCode::BAD_REQUEST,
            Self::MissingToken | Self::InvalidToken | Self::Expired | Self::WrongIssuer { .. } => {
                StatusCode::UNAUTHORIZED
            }
        }
    }

    pub fn error_code(&self) -> &'static str {
        match self {
            Self::MissingToken => "invalid_token",
            Self::InvalidToken => "invalid_token",
            Self::Expired => "invalid_token",
            Self::WrongIssuer { .. } => "invalid_token",
            Self::InsufficientScope { .. } => "insufficient_scope",
            Self::ShopNotGranted { .. } => "insufficient_scope",
            Self::MalformedRpc(_) => "invalid_request",
        }
    }
}

/// Verifies a bearer token. Production verifies our authorization server's signature; tests use
/// [`StaticTokenVerifier`].
pub trait AccessTokenVerifier: Send + Sync {
    fn verify(&self, bearer: &str) -> Result<TokenClaims, AuthError>;
}

/// Test/demo verifier: SHA-256 digests of fixed tokens → claims. Raw bearer tokens are never
/// kept as heap keys, and verification compares every stored digest in constant time so lookup
/// does not short-circuit on a match.
#[derive(Debug, Default, Clone)]
pub struct StaticTokenVerifier {
    tokens: Vec<([u8; 32], TokenClaims)>,
}

impl StaticTokenVerifier {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_token(mut self, token: impl Into<String>, claims: TokenClaims) -> Self {
        let digest: [u8; 32] = Sha256::digest(token.into().as_bytes()).into();
        self.tokens.push((digest, claims));
        self
    }
}

impl AccessTokenVerifier for StaticTokenVerifier {
    fn verify(&self, bearer: &str) -> Result<TokenClaims, AuthError> {
        let digest: [u8; 32] = Sha256::digest(bearer.as_bytes()).into();
        let mut found = None;
        for (candidate, claims) in &self.tokens {
            if bool::from(digest.ct_eq(candidate)) {
                found = Some(claims.clone());
            }
        }
        found.ok_or(AuthError::InvalidToken)
    }
}

/// One JSON-RPC call as it arrives on the wire.
#[derive(Debug, Clone, PartialEq)]
pub struct RpcEnvelope {
    pub method: String,
    pub tool: Option<String>,
    pub request_id: Option<Value>,
    pub shop_id: Option<i64>,
}

impl RpcEnvelope {
    /// Parses a JSON-RPC 2.0 request. Batches are rejected: MCP streamable HTTP is one request
    /// per POST. Syntactically invalid bodies are a `400` client error, never a `401`, so an
    /// OAuth 2.1 client does not discard a valid bearer token over a syntax error.
    pub fn parse(body: &[u8]) -> Result<Self, AuthError> {
        let value: Value = serde_json::from_slice(body)
            .map_err(|_| AuthError::MalformedRpc("request body is not valid JSON"))?;
        let method = value
            .get("method")
            .and_then(Value::as_str)
            .ok_or(AuthError::MalformedRpc("JSON-RPC request has no `method`"))?
            .to_string();
        let tool = value
            .get("params")
            .and_then(|params| params.get("name"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let shop_id = value
            .get("params")
            .and_then(|params| params.get("arguments"))
            .and_then(|arguments| arguments.get("shop_id"))
            .and_then(Value::as_i64);
        Ok(Self {
            method,
            tool,
            request_id: value.get("id").cloned(),
            shop_id,
        })
    }
}

/// The result of a successful authorisation check.
#[derive(Debug, Clone, PartialEq)]
pub struct AuthorizedCall {
    pub claims: TokenClaims,
    pub method: String,
    pub tool: Option<String>,
    pub scope: Option<Scope>,
}

impl AuthorizedCall {
    pub fn tenant_id(&self) -> i64 {
        self.claims.tenant_id
    }
}

/// A rejected request: the status, the machine-readable body and the `WWW-Authenticate` challenge.
#[derive(Debug, Clone, PartialEq)]
pub struct McpRejection {
    pub status: StatusCode,
    pub body: Value,
    pub www_authenticate: Option<String>,
}

impl McpRejection {
    pub fn from_auth(error: &AuthError, resource_metadata: &str) -> Self {
        let resource_metadata = sanitize_header_value(resource_metadata);
        let challenge = match error {
            AuthError::MalformedRpc(_) => None,
            AuthError::MissingToken => {
                Some(format!("Bearer resource_metadata=\"{resource_metadata}\""))
            }
            _ => Some(format!(
                "Bearer error=\"{}\", resource_metadata=\"{resource_metadata}\"",
                error.error_code()
            )),
        };
        Self {
            status: error.status(),
            body: json!({
                "error": error.error_code(),
                "error_description": error.to_string(),
            }),
            www_authenticate: challenge,
        }
    }
}

/// Strips the characters that could break out of a quoted `WWW-Authenticate` parameter.
fn sanitize_header_value(raw: &str) -> String {
    raw.chars()
        .filter(|character| !matches!(character, '"' | '\\' | '\r' | '\n'))
        .collect()
}

/// Enforces OAuth 2.1 + scopes + RFC 9207 `iss` before a single tool runs.
#[derive(Clone)]
pub struct McpAuthorizer {
    verifier: std::sync::Arc<dyn AccessTokenVerifier>,
    expected_issuer: String,
    resource_metadata: String,
    clock: std::sync::Arc<dyn sc_actions::Clock>,
}

impl McpAuthorizer {
    pub fn new(
        verifier: std::sync::Arc<dyn AccessTokenVerifier>,
        expected_issuer: impl Into<String>,
        resource_metadata: impl Into<String>,
    ) -> Self {
        Self {
            verifier,
            expected_issuer: expected_issuer.into(),
            resource_metadata: resource_metadata.into(),
            clock: std::sync::Arc::new(sc_actions::SystemClock),
        }
    }

    /// Freezes the clock for deterministic tests.
    pub fn with_clock(mut self, clock: std::sync::Arc<dyn sc_actions::Clock>) -> Self {
        self.clock = clock;
        self
    }

    fn now(&self) -> DateTime<Utc> {
        self.clock.now()
    }

    pub fn expected_issuer(&self) -> &str {
        &self.expected_issuer
    }

    pub fn authorizer_for_tests(
        verifier: std::sync::Arc<dyn AccessTokenVerifier>,
        now: DateTime<Utc>,
    ) -> Self {
        Self::new(
            verifier,
            "https://auth.merchant.example.eu",
            "https://mcp.merchant.example.eu/.well-known/oauth-protected-resource",
        )
        .with_clock(std::sync::Arc::new(sc_actions::FixedClock(now)))
    }

    fn bearer(headers: &HeaderMap) -> Result<&str, AuthError> {
        let raw = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .ok_or(AuthError::MissingToken)?;
        let mut parts = raw.splitn(2, ' ');
        let scheme = parts.next().unwrap_or_default();
        let token = parts.next().unwrap_or_default().trim();
        if !scheme.eq_ignore_ascii_case("bearer") || token.is_empty() {
            return Err(AuthError::MissingToken);
        }
        Ok(token)
    }

    /// Verifies the token, its issuer and its scope for this JSON-RPC request.
    pub fn authorize(
        &self,
        headers: &HeaderMap,
        body: &[u8],
    ) -> Result<AuthorizedCall, McpRejection> {
        match self.check(headers, body) {
            Ok(call) => Ok(call),
            Err(error) => Err(McpRejection::from_auth(&error, &self.resource_metadata)),
        }
    }

    /// Verifies the bearer token for a request that carries no JSON-RPC body (GET/DELETE on the
    /// streamable HTTP endpoint still requires a valid, correctly issued, unexpired token).
    pub fn authorize_stream_request(
        &self,
        headers: &HeaderMap,
    ) -> Result<AuthorizedCall, McpRejection> {
        match self.verify_claims(headers) {
            Ok(claims) => Ok(AuthorizedCall {
                claims,
                method: String::new(),
                tool: None,
                scope: None,
            }),
            Err(error) => Err(McpRejection::from_auth(&error, &self.resource_metadata)),
        }
    }

    fn verify_claims(&self, headers: &HeaderMap) -> Result<TokenClaims, AuthError> {
        let bearer = Self::bearer(headers)?;
        let claims = self.verifier.verify(bearer)?;
        if claims.issuer != self.expected_issuer {
            return Err(AuthError::WrongIssuer {
                found: claims.issuer,
                expected: self.expected_issuer.clone(),
            });
        }
        if claims.expires_at <= self.now() {
            return Err(AuthError::Expired);
        }
        Ok(claims)
    }

    fn check(&self, headers: &HeaderMap, body: &[u8]) -> Result<AuthorizedCall, AuthError> {
        let claims = self.verify_claims(headers)?;
        let envelope = RpcEnvelope::parse(body)?;
        if envelope.method != "tools/call" {
            return Ok(AuthorizedCall {
                claims,
                method: envelope.method,
                tool: envelope.tool,
                scope: None,
            });
        }
        if let Some(shop_id) = envelope.shop_id {
            if !claims.covers_shop(shop_id) {
                return Err(AuthError::ShopNotGranted { shop_id });
            }
        }
        let tool = envelope
            .tool
            .ok_or(AuthError::MalformedRpc("`tools/call` has no tool `name`"))?;
        if ActionRegistry::get(&tool).is_none() {
            return Err(AuthError::MalformedRpc("unknown tool name"));
        }
        let scope = required_scope_for_tool(&tool)
            .ok_or(AuthError::MalformedRpc("tool has no required scope"))?;
        if !claims.scopes.contains(scope) {
            return Err(AuthError::InsufficientScope {
                required: scope.as_str().to_string(),
            });
        }
        Ok(AuthorizedCall {
            claims,
            method: envelope.method,
            tool: Some(tool),
            scope: Some(scope),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn claims(scopes: Vec<Scope>, issuer: &str, expires_in_secs: i64) -> TokenClaims {
        TokenClaims {
            client_id: "cl_1".to_string(),
            client_name: "Claude".to_string(),
            issuer: issuer.to_string(),
            scopes: ScopeSet::of(scopes),
            expires_at: Utc::now() + chrono::Duration::seconds(expires_in_secs),
            tenant_id: 4,
            shop_ids: vec![9],
        }
    }

    fn authorizer(scopes: Vec<Scope>, issuer: &str) -> McpAuthorizer {
        let verifier =
            StaticTokenVerifier::new().with_token("tok_ok", claims(scopes, issuer, 3_600));
        McpAuthorizer::authorizer_for_tests(std::sync::Arc::new(verifier), Utc::now())
    }

    fn headers(bearer: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(bearer) = bearer {
            if let Ok(value) = HeaderValue::from_str(&format!("Bearer {bearer}")) {
                headers.insert(header::AUTHORIZATION, value);
            }
        }
        headers
    }

    fn body(tool: &str) -> Vec<u8> {
        body_on_shop(tool, 9)
    }

    fn body_on_shop(tool: &str, shop_id: i64) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": tool, "arguments": { "shop_id": shop_id } }
        }))
        .expect("serialize rpc")
    }

    #[test]
    fn a_valid_token_with_the_right_scope_is_authorized() {
        let authorizer = authorizer(vec![Scope::ReportsRead], "https://auth.merchant.example.eu");
        let call = authorizer
            .authorize(&headers(Some("tok_ok")), &body("run_report"))
            .expect("authorized");
        assert_eq!(call.tool.as_deref(), Some("run_report"));
        assert_eq!(call.scope, Some(Scope::ReportsRead));
        assert_eq!(call.tenant_id(), 4);
    }

    #[test]
    fn a_missing_token_is_401_with_a_challenge() {
        let authorizer = authorizer(vec![Scope::ReportsRead], "https://auth.merchant.example.eu");
        let rejection = authorizer
            .authorize(&headers(None), &body("run_report"))
            .expect_err("no token");
        assert_eq!(rejection.status, StatusCode::UNAUTHORIZED);
        assert!(rejection
            .www_authenticate
            .as_deref()
            .is_some_and(|challenge| challenge.starts_with("Bearer resource_metadata=")));
        assert!(rejection.body.get("rows").is_none(), "no data may leak");
    }

    #[test]
    fn an_unknown_token_is_401() {
        let authorizer = authorizer(vec![Scope::ReportsRead], "https://auth.merchant.example.eu");
        let rejection = authorizer
            .authorize(&headers(Some("tok_wrong")), &body("run_report"))
            .expect_err("bad token");
        assert_eq!(rejection.status, StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn a_bad_issuer_is_401_even_with_a_good_scope() {
        let authorizer = authorizer(vec![Scope::ReportsRead], "https://evil.example");
        let rejection = authorizer
            .authorize(&headers(Some("tok_ok")), &body("run_report"))
            .expect_err("wrong issuer");
        assert_eq!(rejection.status, StatusCode::UNAUTHORIZED);
        assert!(rejection.body["error_description"]
            .as_str()
            .unwrap_or_default()
            .contains("RFC 9207"));
    }

    #[test]
    fn a_missing_scope_is_403_and_returns_no_data() {
        let authorizer = authorizer(vec![Scope::CatalogRead], "https://auth.merchant.example.eu");
        let rejection = authorizer
            .authorize(&headers(Some("tok_ok")), &body("run_report"))
            .expect_err("no reports:read");
        assert_eq!(rejection.status, StatusCode::FORBIDDEN);
        assert_eq!(rejection.body["error"], Value::from("insufficient_scope"));
        assert!(rejection.body.get("rows").is_none());
    }

    #[test]
    fn read_tools_never_require_a_write_scope() {
        for tool in ActionRegistry::read_names() {
            let scope = required_scope_for_tool(tool).expect("read tool has a scope");
            assert!(
                !matches!(
                    scope,
                    Scope::CampaignsPublish
                        | Scope::CreativesWrite
                        | Scope::SettingsWrite
                        | Scope::SponsorsWrite
                ),
                "{tool} must not need a write scope"
            );
        }
    }

    #[test]
    fn default_client_scopes_are_read_only_plus_drafts() {
        let scopes = ScopeSet::of(Scope::default_read_only());
        assert!(scopes.contains(Scope::ReportsRead));
        assert!(scopes.contains(Scope::CampaignsWriteDraft));
        assert!(!scopes.contains(Scope::CampaignsPublish));
        assert!(!scopes.contains(Scope::SponsorsWrite));
        assert_eq!(
            ScopeSet::parse("reports:read campaigns:read reports:read").to_scope_string(),
            "reports:read campaigns:read"
        );
    }

    #[test]
    fn unknown_tools_are_rejected_before_dispatch() {
        let authorizer = authorizer(vec![Scope::ReportsRead], "https://auth.merchant.example.eu");
        let rejection = authorizer
            .authorize(&headers(Some("tok_ok")), &body("rm_rf"))
            .expect_err("not a tool");
        assert_eq!(rejection.status, StatusCode::BAD_REQUEST);
        assert!(rejection.www_authenticate.is_none());
    }

    #[test]
    fn every_write_action_requires_a_non_read_scope() {
        for action in ActionRegistry::all()
            .iter()
            .filter(|action| !action.is_read)
        {
            let scope = required_scope_for_tool(action.name)
                .unwrap_or_else(|| panic!("{} has no required scope", action.name));
            assert!(
                !ScopeSet::of([scope]).is_read_only(),
                "{} must not be reachable with a read-only scope",
                action.name
            );
        }
    }

    #[test]
    fn a_read_only_token_is_blocked_from_write_tools() {
        let authorizer = authorizer(
            vec![Scope::CatalogRead, Scope::CampaignsRead, Scope::ReportsRead],
            "https://auth.merchant.example.eu",
        );
        for tool in ["set_product_rule", "swap_out_of_stock", "propose_publish"] {
            let rejection = authorizer
                .authorize(&headers(Some("tok_ok")), &body(tool))
                .expect_err("read-only token must not write");
            assert_eq!(rejection.status, StatusCode::FORBIDDEN, "{tool}");
            assert_eq!(rejection.body["error"], Value::from("insufficient_scope"));
        }
    }

    #[test]
    fn a_shop_outside_the_token_grant_is_403_at_the_gate() {
        let authorizer = authorizer(
            vec![Scope::CampaignsWriteDraft],
            "https://auth.merchant.example.eu",
        );
        let rejection = authorizer
            .authorize(
                &headers(Some("tok_ok")),
                &body_on_shop("pause_line_item", 10),
            )
            .expect_err("shop 10 is not in the grant");
        assert_eq!(rejection.status, StatusCode::FORBIDDEN);
        assert!(rejection.body["error_description"]
            .as_str()
            .unwrap_or_default()
            .contains("shop 10"));
    }

    #[test]
    fn a_malformed_json_rpc_body_is_400_without_a_challenge() {
        let authorizer = authorizer(vec![Scope::ReportsRead], "https://auth.merchant.example.eu");
        let rejection = authorizer
            .authorize(&headers(Some("tok_ok")), b"{not-json")
            .expect_err("malformed body");
        assert_eq!(rejection.status, StatusCode::BAD_REQUEST);
        assert!(rejection.www_authenticate.is_none());
        assert_eq!(rejection.body["error"], Value::from("invalid_request"));
    }

    #[test]
    fn the_static_verifier_accepts_only_the_exact_token() {
        let verifier = StaticTokenVerifier::new().with_token(
            "tok_ok",
            claims(
                vec![Scope::ReportsRead],
                "https://auth.merchant.example.eu",
                3_600,
            ),
        );
        assert!(verifier.verify("tok_ok").is_ok());
        assert_eq!(verifier.verify("tok_wrong"), Err(AuthError::InvalidToken));
        assert_eq!(verifier.verify("tok_ok "), Err(AuthError::InvalidToken));
    }

    #[test]
    fn the_challenge_sanitizes_the_resource_metadata() {
        let rejection = McpRejection::from_auth(
            &AuthError::MissingToken,
            "https://mcp.merchant.example.eu/\"\\\r\n.well-known/oauth-protected-resource",
        );
        assert_eq!(
            rejection.www_authenticate.as_deref(),
            Some(
                "Bearer resource_metadata=\"https://mcp.merchant.example.eu/.well-known/oauth-protected-resource\""
            )
        );
    }
}
