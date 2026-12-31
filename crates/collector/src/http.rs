//! Axum HTTP router for `sc-collector`: `POST /v1/e`, `GET /healthz`, `GET /readyz`.

use crate::ivt::{derive_device_class, IvtClassifier};
use crate::publisher::EventPublisher;
use crate::rate_limit::{RateDecision, SaltedIpRateLimiter};
use axum::body::{to_bytes, Body};
use axum::extract::{ConnectInfo, State};
use axum::http::header::{
    ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
    ACCESS_CONTROL_MAX_AGE, RETRY_AFTER, VARY,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use chrono::Utc;
use sc_core::event::{ivt_flags, EventValidationError, IncomingEventBatch, TrafficClass};
use sc_core::limits::{MAX_CLIENT_CLOCK_SKEW, MAX_EVENT_BATCH_BYTES};
use sc_telemetry::PipelineMetrics;
use serde::Serialize;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::RwLock;

#[derive(Clone)]
pub struct CollectorState {
    pub publisher: EventPublisher,
    pub ivt: Arc<RwLock<IvtClassifier>>,
    pub metrics: PipelineMetrics,
    pub rate_limiter: Arc<Mutex<SaltedIpRateLimiter>>,
    /// Set only when port 8081 is reachable exclusively from the Cloudflare edge.
    pub trust_proxy_headers: bool,
}

#[derive(Serialize)]
struct ReadyResponse {
    status: &'static str,
    nats_connected: bool,
}

pub fn router(state: CollectorState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/v1/e", post(ingest_events).options(preflight_events))
        .with_state(state)
}

/// Longest syntactically plausible `Origin` we reflect back (`RFC 6454` serialized origin limit).
const MAX_CORS_ORIGIN_LEN: usize = 253;

/// Reflects only syntactically safe `https:`/loopback `Origin`s; anything else falls back to `*`
/// so a hostile header can never smuggle CRLF or non-navigable schemes into the response.
///
/// The loopback forms are matched on a host/port boundary, so `http://localhost.evil.example`
/// is rejected while `http://localhost:3000` is reflected for local development.
fn reflected_origin(headers: &HeaderMap) -> Option<String> {
    let origin = header_str(headers, "origin")?;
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
    // A reflectable origin that still fails header parsing must degrade to `*`, never to a
    // response without `Access-Control-Allow-Origin`.
    let value = reflected_origin(request_headers)
        .and_then(|origin| HeaderValue::from_str(&origin).ok())
        .unwrap_or_else(|| HeaderValue::from_static("*"));
    response_headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, value);
    response_headers.insert(VARY, HeaderValue::from_static("Origin"));
}

async fn preflight_events(headers: HeaderMap) -> Response {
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

async fn healthz() -> &'static str {
    "ok"
}

async fn readyz(State(state): State<CollectorState>) -> (StatusCode, Json<ReadyResponse>) {
    let nats_connected = state.publisher.is_nats_connected().await;
    // Collector stays ready even if NATS is briefly unavailable because durable local spooling is active.
    let body = ReadyResponse {
        status: if nats_connected { "ready" } else { "spooling" },
        nats_connected,
    };
    (StatusCode::OK, Json(body))
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok()
}

fn forwarded_client_ip(headers: &HeaderMap) -> Option<IpAddr> {
    if let Some(cf_ip) = header_str(headers, "cf-connecting-ip") {
        if let Ok(ip) = cf_ip.trim().parse::<IpAddr>() {
            return Some(ip);
        }
    }
    if let Some(xff) = header_str(headers, "x-forwarded-for") {
        if let Some(first) = xff.split(',').next() {
            if let Ok(ip) = first.trim().parse::<IpAddr>() {
                return Some(ip);
            }
        }
    }
    None
}

/// Forwarded headers are believed only when the socket peer proves the request reached us through
/// our own edge: no peer at all (in-process tests), a loopback/private/link-local hop, or the
/// explicit `COLLECTOR_TRUST_PROXY_HEADERS=true` opt-in for a firewall-locked deployment.
fn forwarded_headers_are_trusted(peer_ip: Option<IpAddr>, trust_proxy_headers: bool) -> bool {
    match peer_ip {
        None => true,
        Some(ip) => trust_proxy_headers || is_local_or_private_ip(&ip),
    }
}

fn is_local_or_private_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback() || v4.is_private() || v4.is_link_local() || is_cgnat_shared(*v4)
        }
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_local_or_private_ip(&IpAddr::V4(v4)),
            None => v6.is_loopback() || v6.is_unicast_link_local() || is_unique_local_ipv6(*v6),
        },
    }
}

/// Carrier-grade NAT (`100.64.0.0/10`) peers are never public clients.
fn is_cgnat_shared(ip: Ipv4Addr) -> bool {
    let [first, second, ..] = ip.octets();
    first == 100 && (64..=127).contains(&second)
}

/// IPv6 unique local addresses (`fc00::/7`).
fn is_unique_local_ipv6(ip: Ipv6Addr) -> bool {
    ip.octets()[0] & 0xfe == 0xfc
}

/// Resolves the in-memory IP used for rate limiting and IVT classification.
///
/// A client that reaches the collector directly can set `CF-Connecting-IP`/`X-Forwarded-For`
/// itself, so those headers only count from a trusted hop; otherwise they are ignored and the
/// socket peer is used, which keeps `SaltedIpRateLimiter` unbypassable. Without any forwarded
/// header we always fall back to the peer. The address is never stored or logged.
fn client_ip_for_limits(
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
    trust_proxy_headers: bool,
) -> Option<IpAddr> {
    if forwarded_headers_are_trusted(peer_ip, trust_proxy_headers) {
        if let Some(ip) = forwarded_client_ip(headers) {
            return Some(ip);
        }
    }
    peer_ip
}

fn socket_peer_ip(peer: Option<Extension<ConnectInfo<SocketAddr>>>) -> Option<IpAddr> {
    peer.map(|Extension(ConnectInfo(addr))| addr.ip())
}

fn extract_client_asn(headers: &HeaderMap) -> Option<u32> {
    header_str(headers, "cf-connecting-asn")
        .or_else(|| header_str(headers, "x-asn"))
        .and_then(|v| v.trim().parse::<u32>().ok())
}

#[tracing::instrument(name = "collector.ingest", skip_all)]
async fn ingest_events(
    State(state): State<CollectorState>,
    headers: HeaderMap,
    // Optional on purpose: `Router::oneshot` (unit tests) has no socket peer, and axum 0.8 has no
    // `OptionalFromRequestParts` for `ConnectInfo`, so the peer is read from the extensions.
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    body: Body,
) -> Response {
    let started = Instant::now();
    let status = match to_bytes(body, MAX_EVENT_BATCH_BYTES).await {
        Ok(bytes) => handle_ingest(&state, &headers, &bytes, socket_peer_ip(peer)).await,
        Err(err) => {
            // Reading aborts at the 16 KiB cap, so an oversized stream never outgrows one buffer.
            // How far past the cap the body ran is unknowable here, so only the reason is recorded.
            tracing::debug!(error = %err, "rejected oversized request body");
            state.metrics.record_rejected_event(
                EventValidationError::PayloadTooLarge {
                    size: MAX_EVENT_BATCH_BYTES + 1,
                    limit: MAX_EVENT_BATCH_BYTES,
                }
                .reason_label(),
            );
            StatusCode::PAYLOAD_TOO_LARGE
        }
    };
    state
        .metrics
        .record_http_request("/v1/e", status.as_u16(), started.elapsed().as_secs_f64());

    let mut response = status.into_response();
    let out = response.headers_mut();
    apply_cors_headers(out, &headers);
    if status == StatusCode::TOO_MANY_REQUESTS {
        out.insert(RETRY_AFTER, HeaderValue::from_static("60"));
    }
    response
}

fn rate_decision(state: &CollectorState, client_ip: Option<IpAddr>) -> RateDecision {
    let Some(ip) = client_ip else {
        return RateDecision::Allow;
    };
    // The salted-hash lookup is pure CPU work: the guard is dropped before any `.await`.
    match state.rate_limiter.lock() {
        Ok(mut limiter) => limiter.check(ip),
        Err(poisoned) => poisoned.into_inner().check(ip),
    }
}

async fn handle_ingest(
    state: &CollectorState,
    headers: &HeaderMap,
    body: &[u8],
    peer_ip: Option<IpAddr>,
) -> StatusCode {
    let client_ip = client_ip_for_limits(headers, peer_ip, state.trust_proxy_headers);
    let decision = rate_decision(state, client_ip);
    if decision == RateDecision::FloodReject {
        state.metrics.record_rejected_event("ip_flood_hard_cap");
        return StatusCode::TOO_MANY_REQUESTS;
    }

    let batch = match IncomingEventBatch::parse_and_validate(body) {
        Ok(b) => b,
        Err(err) => {
            state.metrics.record_rejected_event(err.reason_label());
            return match err {
                EventValidationError::PayloadTooLarge { .. } => StatusCode::PAYLOAD_TOO_LARGE,
                _ => StatusCode::BAD_REQUEST,
            };
        }
    };

    let server_now = Utc::now();
    let user_agent = header_str(headers, "user-agent");
    // Country derived from Cloudflare edge header; IP is used strictly in memory and never stored.
    let country = header_str(headers, "cf-ipcountry")
        .unwrap_or("XX")
        .to_string();
    let client_asn = extract_client_asn(headers);
    let max_skew_secs = MAX_CLIENT_CLOCK_SKEW.as_secs() as i64;

    let ivt_classifier = state.ivt.read().await;
    let mut enriched = Vec::with_capacity(batch.events.len());
    for ev in batch.events {
        let clock_skewed = (server_now - ev.client_time).num_seconds().abs() > max_skew_secs;
        let ivt = ivt_classifier.classify(
            user_agent,
            client_ip,
            client_asn,
            clock_skewed,
            ev.client_signals,
        );
        let device_class = derive_device_class(user_agent, ev.viewport_w, ivt.flags);
        let quota_sampled = decision == RateDecision::QuotaSampled;
        let flags = if quota_sampled {
            ivt.flags | ivt_flags::QUOTA_SAMPLED
        } else {
            ivt.flags
        };
        let traffic_class = if quota_sampled {
            TrafficClass::Givt
        } else {
            ivt.traffic_class
        };

        enriched.push(ev.enrich(
            batch.schema_version,
            batch.tenant_id,
            batch.shop_id,
            batch.sdk_version.clone(),
            server_now,
            device_class,
            country.clone(),
            flags,
            traffic_class,
        ));
    }
    drop(ivt_classifier);

    if let Err(err) = state.publisher.publish_or_spool(&enriched).await {
        tracing::error!(error = %err, "failed to publish or spool event batch");
        return StatusCode::INTERNAL_SERVER_ERROR;
    }

    StatusCode::NO_CONTENT
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spool::DiskSpool;
    use axum::body::Body;
    use axum::http::{Request, StatusCode as TestStatus};
    use sc_core::event::*;
    use sc_core::limits::MAX_EVENT_BATCH_BYTES;
    use std::time::Duration;
    use tower::ServiceExt;
    use uuid::Uuid;

    async fn offline_test_app_with_limiter(
        limiter: SaltedIpRateLimiter,
    ) -> (Router, Arc<RwLock<IvtClassifier>>, std::path::PathBuf) {
        offline_test_app_with(limiter, false).await
    }

    async fn offline_test_app_with(
        limiter: SaltedIpRateLimiter,
        trust_proxy_headers: bool,
    ) -> (Router, Arc<RwLock<IvtClassifier>>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("sc-collector-http-{}", Uuid::now_v7()));
        let spool = DiskSpool::new(dir.clone()).expect("spool dir");
        let metrics = PipelineMetrics::new("sc-collector-test");
        let publisher = EventPublisher::new(
            "nats://127.0.0.1:1".to_string(),
            "EVENTS_V1".to_string(),
            spool,
            metrics.clone(),
        )
        .await;
        let ivt = Arc::new(RwLock::new(IvtClassifier::default()));
        let state = CollectorState {
            publisher,
            ivt: Arc::clone(&ivt),
            metrics,
            rate_limiter: Arc::new(Mutex::new(limiter)),
            trust_proxy_headers,
        };
        (router(state), ivt, dir)
    }

    async fn offline_test_app() -> (Router, Arc<RwLock<IvtClassifier>>, std::path::PathBuf) {
        offline_test_app_with_limiter(SaltedIpRateLimiter::from_defaults()).await
    }

    fn sample_batch() -> IncomingEventBatch {
        IncomingEventBatch {
            schema_version: EVENT_SCHEMA_V1,
            tenant_id: 10,
            shop_id: 20,
            seq: 1,
            dropped_n: 0,
            sdk_version: "0.1.0".to_string(),
            events: vec![IncomingEvent {
                event_id: Uuid::now_v7(),
                client_time: Utc::now(),
                event_type: EventType::Render,
                placement_id: 1,
                format: Format::HeroCarousel,
                campaign_id: 2,
                line_item_id: 3,
                creative_id: 4,
                sponsor_id: 0,
                product_id: String::new(),
                slot_index: 0,
                impression_id: Uuid::now_v7(),
                page_type: PageType::Home,
                page_path: "/".to_string(),
                viewport_w: 1440,
                client_signals: 0,
                traffic_source: "direct".to_string(),
                consent_state: ConsentState::Aggregate,
                gdpr_applies: GdprApplies::Yes,
                consent_string_status: ConsentStringStatus::None,
                cmp_id: 0,
                personal_data_allowed: false,
                visitor_id: None,
                session_id: None,
                decision_source: DecisionSource::Static,
                order_id: String::new(),
                revenue_minor: 0,
                currency: "CZK".to_string(),
                verified: false,
                setup_version: 1,
                creative_hash: "h1".to_string(),
                propensity: 1.0,
            }],
        }
    }

    #[tokio::test]
    async fn endpoint_validates_and_spools_when_nats_offline() {
        let (app, _ivt, dir) = offline_test_app().await;

        let req_413 = Request::builder()
            .method("POST")
            .uri("/v1/e")
            .header("content-type", "text/plain")
            .body(Body::from(vec![b'a'; MAX_EVENT_BATCH_BYTES + 1]))
            .expect("req");
        let resp = app.clone().oneshot(req_413).await.expect("resp");
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

        let req_400 = Request::builder()
            .method("POST")
            .uri("/v1/e")
            .header("content-type", "text/plain")
            .body(Body::from("{\"bad\":true}"))
            .expect("req");
        let resp = app.clone().oneshot(req_400).await.expect("resp");
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let batch = sample_batch();

        let req_204 = Request::builder()
            .method("POST")
            .uri("/v1/e")
            .header("content-type", "text/plain")
            .header("cf-ipcountry", "cz")
            .header("user-agent", "Mozilla/5.0 (compatible; Googlebot/2.1)")
            .body(Body::from(serde_json::to_vec(&batch).expect("json")))
            .expect("req");
        let resp = app.clone().oneshot(req_204).await.expect("resp");
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);

        let spool = DiskSpool::new(dir.clone()).expect("spool");
        let files = spool.list_pending().await.expect("pending");
        assert_eq!(files.len(), 1);
        let events = DiskSpool::read_file(&files[0]).await.expect("read");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].country, "CZ");
        assert_eq!(events[0].traffic_class, TrafficClass::Givt);
        assert_eq!(events[0].device_class, DeviceClass::Bot);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn hot_givt_reload_applies_new_datacenter_asn_without_restart() {
        let (app, ivt, dir) = offline_test_app().await;
        let asn_file = std::env::temp_dir().join(format!("sc-asn-reload-{}.txt", Uuid::now_v7()));
        std::fs::write(&asn_file, "# initial empty list\n").expect("write initial asn file");

        // Load initial empty list so ASN 24940 is not yet classified as datacenter.
        *ivt.write().await = IvtClassifier::from_paths(None, Some(&asn_file), None).expect("init");

        let req_before = Request::builder()
            .method("POST")
            .uri("/v1/e")
            .header("content-type", "text/plain")
            .header("user-agent", "Mozilla/5.0 Chrome/130")
            .header("x-asn", "24940")
            .body(Body::from(
                serde_json::to_vec(&sample_batch()).expect("json"),
            ))
            .expect("req");
        let resp = app.clone().oneshot(req_before).await.expect("resp");
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);

        // Update the external ASN file and trigger a hot reload via DATACENTER_ASN_LIST_PATH.
        std::fs::write(&asn_file, "24940 # Hetzner\n").expect("update asn file");
        let prev = std::env::var("DATACENTER_ASN_LIST_PATH").ok();
        std::env::set_var("DATACENTER_ASN_LIST_PATH", &asn_file);
        let reload_res = IvtClassifier::reload_from_env(&ivt).await;
        match prev {
            Some(v) => std::env::set_var("DATACENTER_ASN_LIST_PATH", v),
            None => std::env::remove_var("DATACENTER_ASN_LIST_PATH"),
        }
        reload_res.expect("hot reload succeeds");

        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let req_after = Request::builder()
            .method("POST")
            .uri("/v1/e")
            .header("content-type", "text/plain")
            .header("user-agent", "Mozilla/5.0 Chrome/130")
            .header("x-asn", "24940")
            .body(Body::from(
                serde_json::to_vec(&sample_batch()).expect("json"),
            ))
            .expect("req");
        let resp = app.clone().oneshot(req_after).await.expect("resp");
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);

        let spool = DiskSpool::new(dir.clone()).expect("spool");
        let files = spool.list_pending().await.expect("pending");
        assert_eq!(files.len(), 2);

        let before = DiskSpool::read_file(&files[0]).await.expect("read before");
        assert_eq!(before[0].traffic_class, TrafficClass::Valid);
        assert_eq!(before[0].ivt_flags & ivt_flags::DATACENTER_ASN, 0);

        let after = DiskSpool::read_file(&files[1]).await.expect("read after");
        assert_eq!(after[0].traffic_class, TrafficClass::Suspect);
        assert_ne!(after[0].ivt_flags & ivt_flags::DATACENTER_ASN, 0);

        let _ = std::fs::remove_file(&asn_file);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn test_limiter(max_buckets: usize, quota: u32, flood_cap: u32) -> SaltedIpRateLimiter {
        SaltedIpRateLimiter::with_config(
            max_buckets,
            Duration::from_secs(60),
            Duration::from_secs(3600),
            quota,
            flood_cap,
        )
    }

    fn post_with_ip(ip: &str, origin: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder()
            .method("POST")
            .uri("/v1/e")
            .header("content-type", "text/plain")
            .header("cf-connecting-ip", ip)
            .header("user-agent", "Mozilla/5.0 Chrome/130");
        if let Some(origin) = origin {
            builder = builder.header("origin", origin);
        }
        builder
            .body(Body::from(
                serde_json::to_vec(&sample_batch()).expect("json"),
            ))
            .expect("req")
    }

    fn post_with_peer(peer: &str, extra_headers: &[(&str, &str)]) -> Request<Body> {
        let addr: SocketAddr = format!("{peer}:1234").parse().expect("peer socket addr");
        let mut builder = Request::builder()
            .method("POST")
            .uri("/v1/e")
            .header("content-type", "text/plain")
            .header("user-agent", "Mozilla/5.0 Chrome/130");
        for (name, value) in extra_headers {
            builder = builder.header(*name, *value);
        }
        let mut request = builder
            .body(Body::from(
                serde_json::to_vec(&sample_batch()).expect("json"),
            ))
            .expect("req");
        request.extensions_mut().insert(ConnectInfo(addr));
        request
    }

    #[tokio::test]
    async fn oversized_stream_returns_413_with_cors_headers() {
        let (app, _ivt, dir) = offline_test_app().await;
        let request = Request::builder()
            .method("POST")
            .uri("/v1/e")
            .header("content-type", "text/plain")
            .header("origin", "https://shop.example.cz")
            .body(Body::from(vec![b'a'; 64 * 1024]))
            .expect("req");

        let response = app.oneshot(request).await.expect("resp");
        assert_eq!(response.status(), TestStatus::PAYLOAD_TOO_LARGE);
        assert_eq!(
            response
                .headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("https://shop.example.cz"),
            "a browser must still read the 413 as an allowed CORS response"
        );
        assert_eq!(
            response.headers().get("vary").and_then(|v| v.to_str().ok()),
            Some("Origin")
        );

        let spool = DiskSpool::new(dir.clone()).expect("spool");
        assert!(spool.list_pending().await.expect("pending").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn direct_socket_ip_is_rate_limited_without_proxy_headers() {
        let (app, _ivt, dir) = offline_test_app_with_limiter(test_limiter(64, 1, 2)).await;

        for _ in 0..2 {
            let response = app
                .clone()
                .oneshot(post_with_peer("203.0.113.5", &[]))
                .await
                .expect("resp");
            assert_eq!(response.status(), TestStatus::NO_CONTENT);
        }

        let response = app
            .oneshot(post_with_peer("203.0.113.5", &[]))
            .await
            .expect("resp");
        assert_eq!(
            response.status(),
            TestStatus::TOO_MANY_REQUESTS,
            "the socket peer must be counted by SaltedIpRateLimiter"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn spoofed_forwarded_headers_from_a_public_peer_are_ignored() {
        let (app, _ivt, dir) = offline_test_app_with_limiter(test_limiter(64, 100, 2)).await;

        for spoofed in ["1.2.3.4", "5.6.7.8"] {
            let response = app
                .clone()
                .oneshot(post_with_peer(
                    "203.0.113.5",
                    &[("cf-connecting-ip", spoofed)],
                ))
                .await
                .expect("resp");
            assert_eq!(response.status(), TestStatus::NO_CONTENT);
        }

        let response = app
            .oneshot(post_with_peer(
                "203.0.113.5",
                &[("cf-connecting-ip", "9.10.11.12")],
            ))
            .await
            .expect("resp");
        assert_eq!(
            response.status(),
            TestStatus::TOO_MANY_REQUESTS,
            "a forged CF-Connecting-IP must not buy a fresh rate-limit bucket"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn loopback_peer_uses_the_forwarded_client_ip_attribute() {
        let (app, _ivt, dir) = offline_test_app_with_limiter(test_limiter(64, 100, 2)).await;

        for forwarded in ["1.2.3.4", "5.6.7.8", "9.10.11.12"] {
            let response = app
                .clone()
                .oneshot(post_with_peer(
                    "127.0.0.1",
                    &[("cf-connecting-ip", forwarded)],
                ))
                .await
                .expect("resp");
            assert_eq!(
                response.status(),
                TestStatus::NO_CONTENT,
                "requests behind the trusted loopback hop get their own buckets"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn explicit_proxy_trust_flag_accepts_forwarded_headers_from_any_peer() {
        let (app, _ivt, dir) = offline_test_app_with(test_limiter(64, 100, 1), true).await;

        for forwarded in ["1.2.3.4", "5.6.7.8"] {
            let response = app
                .clone()
                .oneshot(post_with_peer(
                    "203.0.113.5",
                    &[("cf-connecting-ip", forwarded)],
                ))
                .await
                .expect("resp");
            assert_eq!(response.status(), TestStatus::NO_CONTENT);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn missing_and_headless_user_agents_are_labelled_givt_not_dropped() {
        let (app, _ivt, dir) = offline_test_app().await;

        let without_ua = Request::builder()
            .method("POST")
            .uri("/v1/e")
            .header("content-type", "text/plain")
            .body(Body::from(
                serde_json::to_vec(&sample_batch()).expect("json"),
            ))
            .expect("req");
        let response = app.clone().oneshot(without_ua).await.expect("resp");
        assert_eq!(response.status(), TestStatus::NO_CONTENT);

        let headless = Request::builder()
            .method("POST")
            .uri("/v1/e")
            .header("content-type", "text/plain")
            .header("user-agent", "Mozilla/5.0 HeadlessChrome/120.0.0.0")
            .body(Body::from(
                serde_json::to_vec(&sample_batch()).expect("json"),
            ))
            .expect("req");
        let response = app.oneshot(headless).await.expect("resp");
        assert_eq!(response.status(), TestStatus::NO_CONTENT);

        let spool = DiskSpool::new(dir.clone()).expect("spool");
        let files = spool.list_pending().await.expect("pending");
        assert_eq!(
            files.len(),
            2,
            "both batches must be retained, never dropped"
        );
        for path in files {
            let events = DiskSpool::read_file(&path).await.expect("read");
            assert_ne!(events[0].ivt_flags & ivt_flags::HEADLESS_SIGNAL, 0);
            assert_eq!(events[0].traffic_class, TrafficClass::Givt);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn client_signals_are_labelled_and_never_dropped() {
        let (app, _ivt, dir) = offline_test_app().await;
        let chrome = "Mozilla/5.0 (Windows NT 10.0) Chrome/130";

        for signals in [
            client_signals::WEBDRIVER,
            client_signals::ZERO_VIEWPORT | client_signals::HIDDEN_AT_RENDER,
            client_signals::HIDDEN_AT_RENDER,
        ] {
            let mut batch = sample_batch();
            batch.events[0].client_signals = signals;
            let request = Request::builder()
                .method("POST")
                .uri("/v1/e")
                .header("content-type", "text/plain")
                .header("user-agent", chrome)
                .body(Body::from(serde_json::to_vec(&batch).expect("json")))
                .expect("req");
            let response = app.clone().oneshot(request).await.expect("resp");
            assert_eq!(
                response.status(),
                TestStatus::NO_CONTENT,
                "signals={signals}"
            );
        }

        // A legacy SDK payload that omits the additive field entirely is still accepted.
        let mut legacy = serde_json::to_value(sample_batch()).expect("to value");
        legacy["events"][0]
            .as_object_mut()
            .expect("obj")
            .remove("client_signals");
        let request = Request::builder()
            .method("POST")
            .uri("/v1/e")
            .header("content-type", "text/plain")
            .header("user-agent", chrome)
            .body(Body::from(serde_json::to_vec(&legacy).expect("json")))
            .expect("req");
        let response = app.clone().oneshot(request).await.expect("resp");
        assert_eq!(response.status(), TestStatus::NO_CONTENT);

        let spool = DiskSpool::new(dir.clone()).expect("spool");
        let files = spool.list_pending().await.expect("pending");
        assert_eq!(files.len(), 4, "every batch is retained, never dropped");
        let mut seen = Vec::new();
        for path in &files {
            let events = DiskSpool::read_file(path).await.expect("read");
            seen.push((events[0].ivt_flags, events[0].traffic_class));
        }
        assert_ne!(seen[0].0 & ivt_flags::HEADLESS_SIGNAL, 0);
        assert_eq!(seen[0].1, TrafficClass::Givt);
        assert_ne!(seen[1].0 & ivt_flags::HEADLESS_SIGNAL, 0);
        assert_eq!(seen[1].1, TrafficClass::Suspect);
        assert_eq!(seen[2].0 & ivt_flags::HEADLESS_SIGNAL, 0);
        assert_eq!(seen[2].1, TrafficClass::Valid);
        assert_eq!(seen[3].0 & ivt_flags::HEADLESS_SIGNAL, 0);
        assert_eq!(seen[3].1, TrafficClass::Valid);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn preflight_options_returns_cors_contract() {
        let (app, _ivt, dir) = offline_test_app().await;
        let req = Request::builder()
            .method("OPTIONS")
            .uri("/v1/e")
            .header("origin", "https://shop.example.cz")
            .header("access-control-request-method", "POST")
            .body(Body::empty())
            .expect("req");
        let resp = app.oneshot(req).await.expect("resp");
        assert_eq!(resp.status(), TestStatus::NO_CONTENT);
        let headers = resp.headers();
        assert_eq!(
            headers
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("https://shop.example.cz")
        );
        assert_eq!(
            headers.get("vary").and_then(|v| v.to_str().ok()),
            Some("Origin")
        );
        assert_eq!(
            headers
                .get("access-control-allow-methods")
                .and_then(|v| v.to_str().ok()),
            Some("POST, OPTIONS")
        );
        assert_eq!(
            headers
                .get("access-control-allow-headers")
                .and_then(|v| v.to_str().ok()),
            Some("content-type")
        );
        assert_eq!(
            headers
                .get("access-control-max-age")
                .and_then(|v| v.to_str().ok()),
            Some("86400")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn post_response_carries_reflected_origin_and_vary() {
        let (app, _ivt, dir) = offline_test_app().await;
        let resp = app
            .clone()
            .oneshot(post_with_ip("203.0.113.5", Some("https://shop.example.cz")))
            .await
            .expect("resp");
        assert_eq!(resp.status(), TestStatus::NO_CONTENT);
        let headers = resp.headers();
        assert_eq!(
            headers
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("https://shop.example.cz")
        );
        assert_eq!(
            headers.get("vary").and_then(|v| v.to_str().ok()),
            Some("Origin")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn unsafe_origin_falls_back_to_wildcard() {
        let (app, _ivt, dir) = offline_test_app().await;
        let resp = app
            .oneshot(post_with_ip("203.0.113.6", Some("http://evil.example")))
            .await
            .expect("resp");
        let headers = resp.headers();
        assert_eq!(
            headers
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("*")
        );
        assert_eq!(
            headers.get("vary").and_then(|v| v.to_str().ok()),
            Some("Origin")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn loopback_origins_match_on_a_host_boundary() {
        let (app, _ivt, dir) = offline_test_app().await;

        for origin in [
            "http://localhost:3000",
            "http://localhost",
            "http://127.0.0.1:8080",
        ] {
            let resp = app
                .clone()
                .oneshot(post_with_ip("203.0.113.20", Some(origin)))
                .await
                .expect("resp");
            assert_eq!(
                resp.headers()
                    .get("access-control-allow-origin")
                    .and_then(|v| v.to_str().ok()),
                Some(origin),
                "{origin} must be reflected"
            );
        }

        for origin in [
            "http://localhost.evil.example",
            "http://127.0.0.1.evil.example",
        ] {
            let resp = app
                .clone()
                .oneshot(post_with_ip("203.0.113.21", Some(origin)))
                .await
                .expect("resp");
            assert_eq!(
                resp.headers()
                    .get("access-control-allow-origin")
                    .and_then(|v| v.to_str().ok()),
                Some("*"),
                "{origin} must fall back to a wildcard"
            );
            assert_eq!(
                resp.headers().get("vary").and_then(|v| v.to_str().ok()),
                Some("Origin")
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn access_control_allow_origin_is_never_dropped() {
        let mut request = HeaderMap::new();
        request.insert(
            "origin",
            HeaderValue::from_static("https://shop.example.cz"),
        );
        let mut response = HeaderMap::new();
        apply_cors_headers(&mut response, &request);
        assert_eq!(
            response
                .get(ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some("https://shop.example.cz")
        );

        let empty_request = HeaderMap::new();
        let mut empty_response = HeaderMap::new();
        apply_cors_headers(&mut empty_response, &empty_request);
        assert_eq!(
            empty_response
                .get(ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some("*")
        );
        assert_eq!(
            empty_response.get(VARY).and_then(|v| v.to_str().ok()),
            Some("Origin")
        );
    }

    #[tokio::test]
    async fn quota_sampled_events_are_retained_and_labelled() {
        let (app, _ivt, dir) = offline_test_app_with_limiter(test_limiter(64, 1, 4)).await;
        let first = app
            .clone()
            .oneshot(post_with_ip("198.51.100.7", None))
            .await
            .expect("resp");
        assert_eq!(first.status(), TestStatus::NO_CONTENT);

        for _ in 0..2 {
            let resp = app
                .clone()
                .oneshot(post_with_ip("198.51.100.7", None))
                .await
                .expect("resp");
            assert_eq!(resp.status(), TestStatus::NO_CONTENT);
        }

        let spool = DiskSpool::new(dir.clone()).expect("spool");
        let files = spool.list_pending().await.expect("pending");
        assert_eq!(files.len(), 3);
        let sampled = DiskSpool::read_file(&files[2]).await.expect("read");
        assert_ne!(sampled[0].ivt_flags & ivt_flags::QUOTA_SAMPLED, 0);
        assert_eq!(sampled[0].traffic_class, TrafficClass::Givt);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn volumetric_flood_returns_429_without_writes() {
        let (app, _ivt, dir) = offline_test_app_with_limiter(test_limiter(64, 1, 2)).await;
        for _ in 0..2 {
            let resp = app
                .clone()
                .oneshot(post_with_ip(
                    "198.51.100.9",
                    Some("https://shop.example.cz"),
                ))
                .await
                .expect("resp");
            assert_eq!(resp.status(), TestStatus::NO_CONTENT);
        }

        let resp = app
            .oneshot(post_with_ip(
                "198.51.100.9",
                Some("https://shop.example.cz"),
            ))
            .await
            .expect("resp");
        assert_eq!(resp.status(), TestStatus::TOO_MANY_REQUESTS);
        let headers = resp.headers();
        assert_eq!(
            headers.get("retry-after").and_then(|v| v.to_str().ok()),
            Some("60")
        );
        assert_eq!(
            headers
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("https://shop.example.cz")
        );
        assert_eq!(
            headers.get("vary").and_then(|v| v.to_str().ok()),
            Some("Origin")
        );

        let spool = DiskSpool::new(dir.clone()).expect("spool");
        let files = spool.list_pending().await.expect("pending");
        assert_eq!(files.len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
