//! Streamable HTTP wiring: the `rmcp` tower service plus the OAuth 2.1 gate in front of it
//! (`docs/AGENTIC.md` §6 "Implementation").
//!
//! The gate runs before the service, so an unauthorised request never reaches a tool. The
//! verified [`AuthorizedCall`] travels in the request extensions, where `rmcp` hands it to the
//! tool through [`rmcp::service::RequestContext`].

use crate::auth::{AuthorizedCall, McpAuthorizer, McpRejection};
use crate::server::ScMcpServer;
use crate::writes::McpWriteService;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::any_service;
use axum::Router;
use rmcp::transport::streamable_http_server::{
    session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
};
use sc_actions::ReadDataSource;
use std::sync::Arc;

/// Largest MCP request body accepted, in bytes (tool arguments only, never uploads).
pub const MAX_MCP_BODY_BYTES: usize = 256 * 1024;

/// Everything the endpoint needs: the authorizer, the read-only data source and transport tuning.
#[derive(Clone)]
pub struct McpHttpState {
    pub authorizer: Arc<McpAuthorizer>,
    pub source: Arc<dyn ReadDataSource>,
    pub writes: Option<Arc<McpWriteService>>,
    pub config: StreamableHttpServerConfig,
}

impl McpHttpState {
    pub fn new(authorizer: Arc<McpAuthorizer>, source: Arc<dyn ReadDataSource>) -> Self {
        let mut config = StreamableHttpServerConfig::default();
        config.json_response = true;
        Self {
            authorizer,
            source,
            writes: None,
            config,
        }
    }

    /// Enables the write tools; the endpoint stays read-only without it.
    pub fn with_writes(mut self, writes: Arc<McpWriteService>) -> Self {
        self.writes = Some(writes);
        self
    }

    pub fn with_allowed_hosts(mut self, hosts: Vec<String>) -> Self {
        self.config.allowed_hosts = hosts;
        self
    }
}

/// The `rmcp` streamable HTTP service: MCP `2026-07-28` is served statelessly, `2025-11-25` keeps
/// the legacy session behaviour.
pub fn streamable_service(
    state: &McpHttpState,
) -> StreamableHttpService<ScMcpServer, LocalSessionManager> {
    let source = Arc::clone(&state.source);
    let writes = state.writes.clone();
    StreamableHttpService::new(
        move || {
            let server = ScMcpServer::new(Arc::clone(&source));
            Ok(match &writes {
                Some(writes) => server.with_writes(Arc::clone(writes)),
                None => server,
            })
        },
        Arc::new(LocalSessionManager::default()),
        state.config.clone(),
    )
}

/// A router with the authenticated MCP endpoint mounted at `/mcp`.
pub fn router(state: McpHttpState) -> Router {
    let service = streamable_service(&state);
    Router::new()
        .route("/mcp", any_service(service))
        .layer(axum::middleware::from_fn_with_state(state, authorize))
}

/// The OAuth 2.1 gate. `POST` bodies are parsed to learn which tool is being called, so the scope
/// check happens before the tool runs; `GET`/`DELETE` only need a valid token.
pub async fn authorize(
    State(state): State<McpHttpState>,
    request: Request,
    next: Next,
) -> Response {
    let (mut parts, body) = request.into_parts();
    let is_post = parts.method == Method::POST;

    let authorized = if is_post {
        let bytes = match axum::body::to_bytes(body, MAX_MCP_BODY_BYTES).await {
            Ok(bytes) => bytes,
            Err(_) => {
                return (
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "MCP request body is too large",
                )
                    .into_response()
            }
        };
        match state.authorizer.authorize(&parts.headers, &bytes) {
            Ok(authorized) => {
                parts.extensions.insert(authorized.clone());
                log_call(&parts, &authorized);
                (authorized, Body::from(bytes))
            }
            Err(rejection) => return rejection.into_response(),
        }
    } else {
        match state.authorizer.authorize_stream_request(&parts.headers) {
            Ok(authorized) => {
                parts.extensions.insert(authorized.clone());
                (authorized, body)
            }
            Err(rejection) => return rejection.into_response(),
        }
    };

    let (_authorized, body) = authorized;
    next.run(Request::from_parts(parts, body)).await
}

fn log_call(parts: &axum::http::request::Parts, authorized: &AuthorizedCall) {
    let trace_parent = parts
        .headers
        .get("traceparent")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    tracing::info!(
        mcp_client = %authorized.claims.client_name,
        tenant_id = authorized.claims.tenant_id,
        method = %authorized.method,
        tool = authorized.tool.as_deref().unwrap_or_default(),
        scope = authorized.scope.map(|scope| scope.as_str()).unwrap_or_default(),
        trace_parent,
        "mcp tool call"
    );
}

impl IntoResponse for McpRejection {
    fn into_response(self) -> Response {
        let mut response = (self.status, axum::Json(self.body)).into_response();
        if let Some(challenge) = self.www_authenticate {
            if let Ok(value) = header::HeaderValue::from_str(&challenge) {
                response
                    .headers_mut()
                    .insert(header::WWW_AUTHENTICATE, value);
            }
        }
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{Scope, ScopeSet, StaticTokenVerifier, TokenClaims};
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use chrono::Utc;
    use serde_json::{json, Value};
    use tower::ServiceExt;

    fn claims(scopes: Vec<Scope>) -> TokenClaims {
        TokenClaims {
            client_id: "cl_1".to_string(),
            client_name: "Claude".to_string(),
            issuer: "https://auth.merchant.example.eu".to_string(),
            scopes: ScopeSet::of(scopes),
            expires_at: Utc::now() + chrono::Duration::hours(1),
            tenant_id: 3,
            shop_ids: vec![5],
        }
    }

    fn state(scopes: Vec<Scope>) -> McpHttpState {
        let verifier = StaticTokenVerifier::new().with_token("tok", claims(scopes));
        let authorizer = Arc::new(McpAuthorizer::authorizer_for_tests(
            Arc::new(verifier),
            Utc::now(),
        ));
        let source: Arc<dyn ReadDataSource> =
            Arc::new(sc_actions::read::DemoReadDataSource::default());
        McpHttpState::new(authorizer, source)
    }

    /// The per-request `_meta` a `2026-07-28` client must send (SEP-2243 / stateless transport).
    fn stateless_meta() -> Value {
        json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {}
        })
    }

    fn rpc_body(tool: &str) -> String {
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": tool, "arguments": { "shop_id": 5 }, "_meta": stateless_meta() }
        })
        .to_string()
    }

    /// Posts one JSON-RPC message the way a `2026-07-28` client does: stateless, with the
    /// protocol version header the spec requires.
    async fn call(
        state_for_call: McpHttpState,
        bearer: Option<&str>,
        body: String,
    ) -> (StatusCode, Value) {
        call_with_version(state_for_call, bearer, body, Some("2026-07-28")).await
    }

    async fn call_with_version(
        state_for_call: McpHttpState,
        bearer: Option<&str>,
        body: String,
        protocol_version: Option<&str>,
    ) -> (StatusCode, Value) {
        let mcp_router = router(state_for_call);
        let mut request = HttpRequest::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header(header::HOST, "localhost");
        if let Some(bearer) = bearer {
            request = request.header(header::AUTHORIZATION, format!("Bearer {bearer}"));
        }
        if let Some(version) = protocol_version {
            request = request.header("MCP-Protocol-Version", version);
        }
        if let Ok(envelope) = serde_json::from_str::<Value>(&body) {
            if let Some(method) = envelope.get("method").and_then(Value::as_str) {
                request = request.header("Mcp-Method", method);
            }
            if let Some(name) = envelope
                .get("params")
                .and_then(|params| params.get("name"))
                .and_then(Value::as_str)
            {
                request = request.header("Mcp-Name", name);
            }
        }
        let request = request.body(Body::from(body)).expect("build request");
        let response = ServiceExt::oneshot(mcp_router, request)
            .await
            .unwrap_or_else(|_| {
                axum::http::Response::builder()
                    .status(StatusCode::INTERNAL_SERVER_ERROR)
                    .body(Body::empty())
                    .unwrap_or_default()
            });
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap_or_default();
        let value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::from(String::from_utf8_lossy(&bytes).to_string()));
        (status, value)
    }

    #[tokio::test]
    async fn a_request_without_a_token_is_401() {
        let (status, body) = call(
            state(vec![Scope::ReportsRead]),
            None,
            rpc_body("run_report"),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(body.get("rows").is_none());
    }

    #[tokio::test]
    async fn a_request_without_the_scope_is_403() {
        let (status, body) = call(
            state(vec![Scope::CatalogRead]),
            Some("tok"),
            rpc_body("run_report"),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], Value::from("insufficient_scope"));
        assert!(body.get("rows").is_none());
    }

    #[tokio::test]
    async fn a_malformed_body_with_a_valid_token_is_400_without_a_challenge() {
        let mcp_router = router(state(vec![Scope::ReportsRead]));
        let request = HttpRequest::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header(header::HOST, "localhost")
            .header(header::AUTHORIZATION, "Bearer tok")
            .header("MCP-Protocol-Version", "2026-07-28")
            .body(Body::from("{not-json"))
            .expect("build request");
        let response = ServiceExt::oneshot(mcp_router, request)
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(
            response.headers().get(header::WWW_AUTHENTICATE).is_none(),
            "a 400 syntax error must not tell the client its token was invalid"
        );
    }

    #[tokio::test]
    async fn a_shop_outside_the_token_grant_is_403_at_the_gate() {
        let state = state(vec![Scope::CampaignsWriteDraft]).with_writes(write_service(Utc::now()));
        let body = json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": {
                "name": "pause_line_item",
                "arguments": { "shop_id": 6, "line_item_id": 7 },
                "_meta": stateless_meta()
            }
        })
        .to_string();
        let (status, body) = call(state, Some("tok"), body).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body["error_description"]
            .as_str()
            .unwrap_or_default()
            .contains("shop 6"));
    }

    #[tokio::test]
    async fn the_rmcp_service_answers_tools_list_over_streamable_http() {
        let (status, body) = call(
            state(vec![Scope::ReportsRead]),
            Some("tok"),
            json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/list",
                "params": { "_meta": stateless_meta() }
            })
            .to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let tools = body["result"]["tools"]
            .as_array()
            .unwrap_or_else(|| panic!("no tools in {body}"));
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        let expected: Vec<&str> = sc_actions::ActionRegistry::read_names()
            .into_iter()
            .filter(|name| *name != "propose_publish")
            .collect();
        assert_eq!(names, expected);
    }

    #[tokio::test]
    async fn a_read_only_token_never_sees_the_write_tools() {
        let state = state(vec![Scope::ReportsRead]).with_writes(write_service(Utc::now()));
        let (status, body) = call(
            state,
            Some("tok"),
            json!({
                "jsonrpc": "2.0",
                "id": 11,
                "method": "tools/list",
                "params": { "_meta": stateless_meta() }
            })
            .to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let names: Vec<&str> = body["result"]["tools"]
            .as_array()
            .unwrap_or_else(|| panic!("no tools in {body}"))
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        let expected: Vec<&str> = sc_actions::ActionRegistry::read_names()
            .into_iter()
            .filter(|name| *name != "propose_publish")
            .collect();
        assert_eq!(names, expected);
        for write_tool in sc_actions::ActionRegistry::write_actions() {
            assert!(
                !names.contains(&write_tool.name),
                "read-only token must not see {}",
                write_tool.name
            );
        }
    }

    fn write_service(started_at: chrono::DateTime<Utc>) -> Arc<McpWriteService> {
        let store = Arc::new(sc_actions::MemoryActionStore::new(started_at));
        let layer = sc_actions::ActionLayer::memory(store, started_at);
        Arc::new(McpWriteService::new(
            layer,
            Arc::new(crate::writes::MemoryConfirmationStore::new()),
        ))
    }

    #[tokio::test]
    async fn a_write_enabled_endpoint_lists_the_write_tools() {
        let state = state(vec![Scope::CampaignsPublish]).with_writes(write_service(Utc::now()));
        let (status, body) = call(
            state,
            Some("tok"),
            json!({
                "jsonrpc": "2.0",
                "id": 9,
                "method": "tools/list",
                "params": { "_meta": stateless_meta() }
            })
            .to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let names: Vec<&str> = body["result"]["tools"]
            .as_array()
            .unwrap_or_else(|| panic!("no tools in {body}"))
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert_eq!(names, sc_actions::ActionRegistry::names());
    }

    #[tokio::test]
    async fn a_high_risk_call_is_refused_before_it_reaches_the_layer() {
        let state = state(vec![Scope::SponsorsWrite]).with_writes(write_service(Utc::now()));
        let body = json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "adjust_sponsor_budget",
                "arguments": { "shop_id": 5, "campaign_id": 21, "budget_minor": 5000 },
                "_meta": stateless_meta()
            }
        })
        .to_string();
        let (status, body) = call(state, Some("tok"), body).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(body["result"]["isError"], Value::from(true));
        assert_eq!(
            body["result"]["structuredContent"]["error"],
            Value::from("tool.owner_approval_required")
        );
    }

    #[tokio::test]
    async fn a_tool_call_reaches_the_data_source_with_the_token_context() {
        let (status, body) = call(
            state(vec![Scope::ReportsRead]),
            Some("tok"),
            rpc_body("get_shop_overview"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(
            body["result"]["structuredContent"]["clicks"],
            Value::from(312)
        );
        assert_eq!(body["result"]["isError"], Value::from(false));
    }

    #[tokio::test]
    async fn the_rmcp_service_answers_a_stateless_discover() {
        let (status, body) = call(
            state(vec![Scope::ReportsRead]),
            Some("tok"),
            json!({
                "jsonrpc": "2.0",
                "id": 8,
                "method": "server/discover",
                "params": { "_meta": stateless_meta() }
            })
            .to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert!(
            body["result"]["protocolVersion"].as_str() == Some("2026-07-28")
                || body["result"]["supportedVersions"]
                    .as_array()
                    .is_some_and(|versions| versions.iter().any(|v| v == "2026-07-28")),
            "discover must advertise 2026-07-28: {body}"
        );
    }

    #[tokio::test]
    async fn a_bad_issuer_is_401_at_the_gate() {
        let mut claims = claims(vec![Scope::ReportsRead]);
        claims.issuer = "https://evil.example".to_string();
        let verifier = StaticTokenVerifier::new().with_token("tok", claims);
        let authorizer = Arc::new(McpAuthorizer::authorizer_for_tests(
            Arc::new(verifier),
            Utc::now(),
        ));
        let source: Arc<dyn ReadDataSource> =
            Arc::new(sc_actions::read::DemoReadDataSource::default());
        let (status, _) = call(
            McpHttpState::new(authorizer, source),
            Some("tok"),
            rpc_body("run_report"),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
}
