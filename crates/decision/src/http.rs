//! Axum HTTP surface of `sc-decision`: `POST /v1/decide`, `GET /healthz` and `GET /readyz`.
//!
//! Browsers call `/v1/decide` cross-origin, so CORS mirrors `sc-collector`. Every failure answers
//! with a small JSON error body and never echoes the request, which may carry a visitor id.

use crate::caps::{CounterStore, StoreError};
use crate::catalog::{DecisionCatalog, PlacementKey};
use crate::config::{DECIDE_MAX_BODY_BYTES, DECISION_TTL_SECS, MAX_TARGETING_TEXT_BYTES};
use crate::select::{select, DecisionInput};
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::header::{
    ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
    ACCESS_CONTROL_MAX_AGE, VARY,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use sc_core::event::{ConsentState, DecisionSource, DeviceClass, PageType};
use sc_telemetry::PipelineMetrics;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;

#[derive(Clone)]
pub struct DecisionState {
    pub store: Arc<dyn CounterStore>,
    pub catalog: Arc<DecisionCatalog>,
    pub valkey_timeout: Duration,
    pub metrics: PipelineMetrics,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecideRequest {
    pub tenant_id: u64,
    pub shop_id: u64,
    pub placement_id: u64,
    pub page_type: PageType,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub search_term: Option<String>,
    pub device_class: DeviceClass,
    pub consent_state: ConsentState,
    pub personal_data_allowed: bool,
    #[serde(default)]
    pub visitor_id: Option<String>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct DecideResponse {
    pub creative_id: u64,
    pub line_item_id: u64,
    pub campaign_id: u64,
    pub propensity: f32,
    pub decision_source: DecisionSource,
    pub expires_in_secs: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecideError {
    InvalidRequest,
    NoCandidate,
    Unavailable,
}

impl DecideError {
    fn status(self) -> StatusCode {
        match self {
            Self::InvalidRequest => StatusCode::BAD_REQUEST,
            Self::NoCandidate => StatusCode::NOT_FOUND,
            Self::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    fn code(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::NoCandidate => "no_candidate",
            Self::Unavailable => "decision_unavailable",
        }
    }
}

#[derive(Serialize)]
struct ErrorBody {
    error: &'static str,
}

impl IntoResponse for DecideError {
    fn into_response(self) -> Response {
        (self.status(), Json(ErrorBody { error: self.code() })).into_response()
    }
}

#[derive(Serialize)]
struct ReadyResponse {
    status: &'static str,
}

pub fn router(state: DecisionState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/v1/decide", post(decide).options(preflight_decide))
        .layer(DefaultBodyLimit::max(DECIDE_MAX_BODY_BYTES))
        .with_state(state)
}

async fn healthz() -> &'static str {
    "ok"
}

async fn readyz(State(state): State<DecisionState>) -> Response {
    let answered = tokio::time::timeout(state.valkey_timeout, state.store.ping()).await;
    if matches!(answered, Ok(Ok(()))) {
        (StatusCode::OK, Json(ReadyResponse { status: "ready" })).into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ReadyResponse {
                status: "unavailable",
            }),
        )
            .into_response()
    }
}

#[tracing::instrument(
    name = "decision.decide",
    skip_all,
    fields(
        placement_id = tracing::field::Empty,
        device_class = tracing::field::Empty,
        outcome = tracing::field::Empty,
    )
)]
async fn decide(State(state): State<DecisionState>, headers: HeaderMap, body: Bytes) -> Response {
    let started = Instant::now();
    let mut response = match decide_inner(&state, &headers, &body).await {
        Ok(answer) => {
            tracing::Span::current().record("outcome", "decision");
            Json(answer).into_response()
        }
        Err(err) => {
            tracing::Span::current().record("outcome", err.code());
            err.into_response()
        }
    };
    state.metrics.record_http_request(
        "/v1/decide",
        response.status().as_u16(),
        started.elapsed().as_secs_f64(),
    );
    apply_cors_headers(response.headers_mut(), &headers);
    response
}

pub fn normalize_country_header(raw: Option<&str>) -> Option<String> {
    let code = raw?;
    if code.len() != 2 || !code.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        return None;
    }
    let normalized = code.to_ascii_uppercase();
    if normalized == "XX" || normalized == "T1" {
        None
    } else {
        Some(normalized)
    }
}

async fn decide_inner(
    state: &DecisionState,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<DecideResponse, DecideError> {
    let request: DecideRequest =
        serde_json::from_slice(body).map_err(|_| DecideError::InvalidRequest)?;
    validate(&request)?;
    {
        let span = tracing::Span::current();
        span.record("placement_id", request.placement_id);
        span.record("device_class", request.device_class.as_str());
    }

    let visitor = consented_visitor(&request)?;
    let country = normalize_country_header(
        headers
            .get("cf-ipcountry")
            .and_then(|value| value.to_str().ok()),
    );
    let key = PlacementKey {
        tenant_id: request.tenant_id,
        shop_id: request.shop_id,
        placement_id: request.placement_id,
    };
    let candidates = state
        .catalog
        .candidates(key)
        .ok_or(DecideError::NoCandidate)?;

    let input = DecisionInput {
        tenant_id: request.tenant_id,
        shop_id: request.shop_id,
        page_type: request.page_type,
        category: request.category.as_deref(),
        country: country.as_deref(),
        visitor,
        holdout_subject: visitor.unwrap_or_else(Uuid::new_v4),
    };
    let selection = tokio::time::timeout(
        state.valkey_timeout,
        select(state.store.as_ref(), candidates, &input),
    )
    .await
    .map_err(|_| {
        tracing::warn!("decision counters did not answer inside the latency budget");
        DecideError::Unavailable
    })?
    .map_err(|err: StoreError| {
        tracing::warn!(error = %err, "decision counters unavailable");
        DecideError::Unavailable
    })?
    .ok_or(DecideError::NoCandidate)?;

    Ok(DecideResponse {
        creative_id: selection.creative_id,
        line_item_id: selection.line_item_id,
        campaign_id: selection.campaign_id,
        propensity: 1.0,
        decision_source: selection.decision_source,
        expires_in_secs: DECISION_TTL_SECS,
    })
}

fn validate(request: &DecideRequest) -> Result<(), DecideError> {
    if request.tenant_id == 0 || request.shop_id == 0 || request.placement_id == 0 {
        return Err(DecideError::InvalidRequest);
    }
    let too_long = |text: &Option<String>| {
        text.as_deref()
            .is_some_and(|value| value.len() > MAX_TARGETING_TEXT_BYTES)
    };
    if too_long(&request.category) || too_long(&request.search_term) {
        return Err(DecideError::InvalidRequest);
    }
    Ok(())
}

/// Consent is checked before the identifier is looked at. Without `personal_data_allowed` and
/// `consent_state = granted`, `visitor_id` is ignored entirely, so a malformed one is not an
/// error for such a request either.
fn consented_visitor(request: &DecideRequest) -> Result<Option<Uuid>, DecideError> {
    if !(request.personal_data_allowed && request.consent_state == ConsentState::Granted) {
        return Ok(None);
    }
    match request.visitor_id.as_deref() {
        None => Ok(None),
        Some(raw) => Uuid::parse_str(raw)
            .map(Some)
            .map_err(|_| DecideError::InvalidRequest),
    }
}

/// Longest syntactically plausible `Origin` we reflect back (`RFC 6454` serialized origin limit).
const MAX_CORS_ORIGIN_LEN: usize = 253;

/// Reflects only `https:` and loopback `Origin`s; anything else falls back to `*` so a hostile
/// header cannot inject CRLF or a non-navigable scheme into the response.
fn reflected_origin(headers: &HeaderMap) -> Option<String> {
    let origin = headers.get("origin")?.to_str().ok()?;
    if origin.is_empty() || origin.len() > MAX_CORS_ORIGIN_LEN {
        return None;
    }
    if origin
        .bytes()
        .any(|b| b.is_ascii_whitespace() || b == b'\r' || b == b'\n')
    {
        return None;
    }
    let loopback = origin == "http://localhost"
        || origin.starts_with("http://localhost:")
        || origin == "http://127.0.0.1"
        || origin.starts_with("http://127.0.0.1:");
    let allowed = origin.starts_with("https://") || loopback;
    allowed.then(|| origin.to_string())
}

fn apply_cors_headers(response_headers: &mut HeaderMap, request_headers: &HeaderMap) {
    let value = reflected_origin(request_headers)
        .and_then(|origin| HeaderValue::from_str(&origin).ok())
        .unwrap_or_else(|| HeaderValue::from_static("*"));
    response_headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, value);
    response_headers.insert(VARY, HeaderValue::from_static("Origin"));
}

async fn preflight_decide(headers: HeaderMap) -> Response {
    let mut response = StatusCode::NO_CONTENT.into_response();
    let out = response.headers_mut();
    apply_cors_headers(out, &headers);
    out.insert(
        ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("POST, OPTIONS"),
    );
    out.insert(
        ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("content-type"),
    );
    out.insert(ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("86400"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caps::testing::MemoryCounterStore;
    use crate::caps::{spend_key, FrequencyCaps};
    use crate::catalog::{Candidate, PlacementConfig};
    use axum::body::{to_bytes, Body};
    use axum::http::Request;
    use tower::ServiceExt;

    const VISITOR: &str = "0193c8a4-b211-7000-8000-000000000001";

    fn catalog_with_budget(budget_minor: i64) -> Arc<DecisionCatalog> {
        catalog_with(budget_minor, Vec::new())
    }

    fn catalog_with_countries(countries: Vec<String>) -> Arc<DecisionCatalog> {
        catalog_with(0, countries)
    }

    fn catalog_with(budget_minor: i64, countries: Vec<String>) -> Arc<DecisionCatalog> {
        let paid = Candidate {
            campaign_id: 200,
            line_item_id: 300,
            creative_id: 400,
            sponsor_id: 9,
            budget_minor,
            freq_cap: FrequencyCaps {
                per_day: Some(2),
                ..FrequencyCaps::default()
            },
            pacing_per_minute: None,
            brand_cap_per_day: None,
            strict_cap: true,
            holdout_experiment_id: 0,
            holdout_bp: 0,
            is_house_fallback: false,
            page_types: vec![],
            categories: vec![],
            countries,
        };
        let house = Candidate {
            campaign_id: 0,
            line_item_id: 0,
            creative_id: 401,
            sponsor_id: 0,
            budget_minor: 0,
            freq_cap: FrequencyCaps::default(),
            pacing_per_minute: None,
            brand_cap_per_day: None,
            strict_cap: false,
            holdout_experiment_id: 0,
            holdout_bp: 0,
            is_house_fallback: true,
            page_types: vec![],
            categories: vec![],
            countries: vec![],
        };
        let catalog = DecisionCatalog::from_placements(vec![PlacementConfig {
            tenant_id: 10,
            shop_id: 20,
            placement_id: 1,
            candidates: vec![paid, house],
        }])
        .expect("catalog");
        Arc::new(catalog)
    }

    fn catalog() -> Arc<DecisionCatalog> {
        catalog_with_budget(0)
    }

    fn app(store: Arc<MemoryCounterStore>, timeout: Duration) -> Router {
        router(DecisionState {
            store,
            catalog: catalog(),
            valkey_timeout: timeout,
            metrics: PipelineMetrics::new("sc-decision-test"),
        })
    }

    fn default_app() -> (Router, Arc<MemoryCounterStore>) {
        let store = Arc::new(MemoryCounterStore::default());
        (app(store.clone(), Duration::from_millis(40)), store)
    }

    fn body(overrides: serde_json::Value) -> String {
        let mut base = serde_json::json!({
            "tenant_id": 10,
            "shop_id": 20,
            "placement_id": 1,
            "page_type": "category",
            "category": "running-shoes",
            "search_term": null,
            "device_class": "desktop",
            "consent_state": "granted",
            "personal_data_allowed": true,
            "visitor_id": VISITOR,
        });
        if let (Some(base_obj), Some(over)) = (base.as_object_mut(), overrides.as_object()) {
            for (key, value) in over {
                base_obj.insert(key.clone(), value.clone());
            }
        }
        base.to_string()
    }

    async fn post_decide(
        app: Router,
        payload: String,
    ) -> (StatusCode, HeaderMap, serde_json::Value) {
        post_decide_with_country(app, payload, None).await
    }

    async fn post_decide_with_country(
        app: Router,
        payload: String,
        country: Option<&str>,
    ) -> (StatusCode, HeaderMap, serde_json::Value) {
        let mut builder = Request::builder()
            .method("POST")
            .uri("/v1/decide")
            .header("content-type", "application/json")
            .header("origin", "https://shop.example");
        if let Some(country) = country {
            builder = builder.header("cf-ipcountry", country);
        }
        let request = builder.body(Body::from(payload)).expect("request");
        let response = app.oneshot(request).await.expect("response");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("body");
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, headers, json)
    }

    #[test]
    fn country_headers_are_normalized_and_sanitized() {
        assert_eq!(normalize_country_header(Some("cz")).as_deref(), Some("CZ"));
        assert_eq!(normalize_country_header(Some("SK")).as_deref(), Some("SK"));
        for raw in [
            None,
            Some(""),
            Some("XX"),
            Some("xx"),
            Some("T1"),
            Some("t1"),
            Some("CZE"),
            Some("C1"),
            Some(" CZ"),
            Some("CŻ"),
        ] {
            assert_eq!(normalize_country_header(raw), None, "input: {raw:?}");
        }
    }

    #[tokio::test]
    async fn country_header_controls_paid_and_house_selection() {
        let store = Arc::new(MemoryCounterStore::default());
        let app = router(DecisionState {
            store,
            catalog: catalog_with_countries(vec!["CZ".into(), "SK".into()]),
            valkey_timeout: Duration::from_millis(40),
            metrics: PipelineMetrics::new("sc-decision-test"),
        });

        for (country, expected_creative) in [
            (Some("cz"), 400),
            (Some("DE"), 401),
            (None, 401),
            (Some("XX"), 401),
            (Some("T1"), 401),
            (Some("CZE"), 401),
        ] {
            let (status, _, json) =
                post_decide_with_country(app.clone(), body(serde_json::json!({})), country).await;
            assert_eq!(status, StatusCode::OK, "country: {country:?}");
            assert_eq!(
                json["creative_id"], expected_creative,
                "country: {country:?}"
            );
        }

        let (untargeted_app, _store) = default_app();
        let (status, _, json) =
            post_decide_with_country(untargeted_app, body(serde_json::json!({})), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["creative_id"], 400);
    }

    #[tokio::test]
    async fn consented_visitor_gets_the_paid_creative_with_wire_fields() {
        let (app, _store) = default_app();
        let (status, headers, json) = post_decide(app, body(serde_json::json!({}))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["creative_id"], 400);
        assert_eq!(json["line_item_id"], 300);
        assert_eq!(json["campaign_id"], 200);
        assert_eq!(json["propensity"], 1.0);
        assert_eq!(json["decision_source"], "decision");
        assert_eq!(json["expires_in_secs"], DECISION_TTL_SECS);
        assert_eq!(
            headers
                .get(ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some("https://shop.example")
        );
    }

    #[tokio::test]
    async fn response_never_echoes_the_visitor_id() {
        let (app, _store) = default_app();
        let (_, _, json) = post_decide(app, body(serde_json::json!({}))).await;
        assert!(!json.to_string().contains(VISITOR));
    }

    #[tokio::test]
    async fn third_visitor_request_falls_back_to_house_creative() {
        let (app, _store) = default_app();
        for _ in 0..2 {
            let (_, _, json) = post_decide(app.clone(), body(serde_json::json!({}))).await;
            assert_eq!(json["decision_source"], "decision");
        }
        let (status, _, json) = post_decide(app, body(serde_json::json!({}))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["creative_id"], 401);
        assert_eq!(json["decision_source"], "fallback");
    }

    #[tokio::test]
    async fn unconsented_request_ignores_visitor_id_and_writes_no_visitor_keys() {
        let (app, store) = default_app();
        let payload = body(serde_json::json!({
            "personal_data_allowed": false,
            "consent_state": "denied",
            "visitor_id": VISITOR,
        }));
        let (status, _, json) = post_decide(app, payload).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            json["creative_id"], 401,
            "strict cap excludes the paid line item"
        );
        assert!(store.written_keys().is_empty());
    }

    #[tokio::test]
    async fn malformed_visitor_id_is_ignored_without_consent() {
        let (app, _store) = default_app();
        let payload = body(serde_json::json!({
            "personal_data_allowed": false,
            "visitor_id": "not-a-uuid",
        }));
        let (status, _, _) = post_decide(app, payload).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn malformed_visitor_id_is_rejected_when_consented() {
        let (app, _store) = default_app();
        let (status, _, json) =
            post_decide(app, body(serde_json::json!({"visitor_id": "not-a-uuid"}))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(json["error"], "invalid_request");
    }

    #[tokio::test]
    async fn unknown_fields_and_zero_ids_are_bad_requests() {
        let (app, _store) = default_app();
        let (status, _, _) =
            post_decide(app.clone(), body(serde_json::json!({"surprise": 1}))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, _, _) = post_decide(app, body(serde_json::json!({"shop_id": 0}))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn oversized_body_is_rejected_before_parsing() {
        let (app, _store) = default_app();
        let padding = "x".repeat(DECIDE_MAX_BODY_BYTES);
        let (status, _, _) =
            post_decide(app, body(serde_json::json!({"search_term": padding}))).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn unknown_placement_is_not_found() {
        let (app, _store) = default_app();
        let (status, _, json) =
            post_decide(app, body(serde_json::json!({"placement_id": 99}))).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(json["error"], "no_candidate");
    }

    #[tokio::test]
    async fn store_outage_answers_503_immediately() {
        let store = Arc::new(MemoryCounterStore::default());
        store.set_fail(true);
        let (status, _, json) = post_decide(
            app(store, Duration::from_millis(40)),
            body(serde_json::json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(json["error"], "decision_unavailable");
    }

    #[tokio::test]
    async fn slow_store_is_cut_off_at_the_latency_budget() {
        let store = Arc::new(MemoryCounterStore::default());
        store.set_delay(Duration::from_millis(500));
        let started = std::time::Instant::now();
        let (status, _, _) = post_decide(
            app(store, Duration::from_millis(20)),
            body(serde_json::json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(started.elapsed() < Duration::from_millis(200));
    }

    #[tokio::test]
    async fn exhausted_budget_serves_house_creative() {
        let store = Arc::new(MemoryCounterStore::default());
        store.set_minor(&spend_key(10, 200), 1_000_000);
        let router = router(DecisionState {
            store,
            catalog: catalog_with_budget(1_000_000),
            valkey_timeout: Duration::from_millis(40),
            metrics: PipelineMetrics::new("sc-decision-test"),
        });
        let (status, _, json) = post_decide(router, body(serde_json::json!({}))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["creative_id"], 401);
        assert_eq!(json["decision_source"], "fallback");
    }

    #[tokio::test]
    async fn health_and_readiness_track_the_counter_store() {
        let (app, _store) = default_app();
        let healthz = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .expect("req"),
            )
            .await
            .expect("healthz");
        assert_eq!(healthz.status(), StatusCode::OK);

        let ready = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/readyz")
                    .body(Body::empty())
                    .expect("req"),
            )
            .await
            .expect("readyz");
        assert_eq!(ready.status(), StatusCode::OK);

        let store = Arc::new(MemoryCounterStore::default());
        store.set_fail(true);
        let down = app_with(store)
            .oneshot(
                Request::builder()
                    .uri("/readyz")
                    .body(Body::empty())
                    .expect("req"),
            )
            .await
            .expect("readyz");
        assert_eq!(down.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    fn app_with(store: Arc<MemoryCounterStore>) -> Router {
        app(store, Duration::from_millis(40))
    }

    #[tokio::test]
    async fn preflight_allows_post_and_content_type_from_https_origins() {
        let (app, _store) = default_app();
        let request = Request::builder()
            .method("OPTIONS")
            .uri("/v1/decide")
            .header("origin", "https://shop.example")
            .body(Body::empty())
            .expect("req");
        let response = app.oneshot(request).await.expect("preflight");
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            response
                .headers()
                .get(ACCESS_CONTROL_ALLOW_METHODS)
                .and_then(|v| v.to_str().ok()),
            Some("POST, OPTIONS")
        );
        assert_eq!(
            response
                .headers()
                .get(ACCESS_CONTROL_ALLOW_HEADERS)
                .and_then(|v| v.to_str().ok()),
            Some("content-type")
        );
    }

    #[test]
    fn hostile_origins_fall_back_to_wildcard() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "origin",
            HeaderValue::from_static("http://localhost.evil.example"),
        );
        assert_eq!(reflected_origin(&headers), None);
        headers.insert("origin", HeaderValue::from_static("http://localhost:3000"));
        assert_eq!(
            reflected_origin(&headers).as_deref(),
            Some("http://localhost:3000")
        );
        headers.insert("origin", HeaderValue::from_static("http://shop.example"));
        assert_eq!(reflected_origin(&headers), None);
    }
}
