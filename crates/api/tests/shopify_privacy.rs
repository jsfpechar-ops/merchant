//! Live `POST /v1/webhooks/shopify/privacy` flow against real Postgres (CI `integration` job).
//!
//! Proves the three mandatory GDPR topics: a broken HMAC is a `401` with zero writes, a valid HMAC
//! records exactly one `data_requests` row, and `shop/redact` wipes the token and raises the kill
//! switch. Run with:
//! `cargo test -p sc-api --test shopify_privacy -- --ignored`.

use axum::body::{to_bytes, Body};
use axum::http::{header, Request, StatusCode};
use axum::Router;
use sc_api::config::AppConfig;
use sc_api::{build_router, AppState};
use sc_core::state_machines::ConnectorInstallState;
use sc_core::{Platform, TenantId};
use sc_db::repos::connectors;
use sc_db::repos::privacy;
use sc_db::repos::shops::{self, NewShop};
use sc_shopify::privacy::{GdprTopic, ACCESS_REQUEST_TYPE, COMPLETED_STATUS, ERASURE_REQUEST_TYPE};
use sc_shopify::webhooks::sign_body;
use sqlx::PgPool;
use tower::ServiceExt;

const KEY_HEX: &str = "1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f809";
const APP_SECRET: &str = "shopify-app-secret-for-privacy-tests";

struct Harness {
    app: Router,
    pool: PgPool,
    tenant_id: i64,
    shop_id: i64,
    shop_domain: String,
}

fn encryption_key() -> [u8; 32] {
    sc_db::crypto::parse_key_hex(KEY_HEX).expect("test key")
}

async fn harness() -> Harness {
    std::env::set_var(sc_db::crypto::ENV_KEY, KEY_HEX);
    std::env::set_var(sc_shopify::oauth::API_KEY_ENV, "app-key");
    std::env::set_var(sc_shopify::oauth::API_SECRET_ENV, APP_SECRET);
    std::env::set_var(
        sc_shopify::oauth::REDIRECT_URI_ENV,
        "https://app.example.com/connectors/shopify/callback",
    );

    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let pool = sc_db::connect(&database_url, 4).await.expect("connect");
    sc_db::run_migrations(&pool).await.expect("migrations");

    let config = AppConfig::for_tests(
        "127.0.0.1:0",
        database_url,
        sc_analytics::ClickHouseConfig::from_env(),
        std::env::temp_dir()
            .join(format!("sc-api-shopify-privacy-{}", uuid::Uuid::new_v4()))
            .to_string_lossy()
            .to_string(),
    );
    let app = build_router(AppState::new(
        pool.clone(),
        config.clickhouse.client(),
        config,
    ));

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let tenant_id: i64 =
        sqlx::query_scalar("INSERT INTO orgs (name, slug) VALUES ($1, $1) RETURNING id")
            .bind(format!("shopify-privacy-{suffix}"))
            .fetch_one(&pool)
            .await
            .expect("seed org");
    let tenant = TenantId(tenant_id);
    let shop_domain = format!("brand-{suffix}.myshopify.com");
    let shop_id = shops::create_shop(
        &pool,
        tenant,
        &NewShop {
            platform: "shopify".to_string(),
            external_id: shop_domain.clone(),
            time_zone: "UTC".to_string(),
            currency: "EUR".to_string(),
        },
    )
    .await
    .expect("seed shop");

    let install = connectors::upsert_pending_install(&pool, tenant, shop_id, Platform::Shopify)
        .await
        .expect("pending install");
    assert_eq!(install.state, "pending_auth");
    let encrypted =
        sc_db::crypto::encrypt_secret(&encryption_key(), b"shpat_live_token").expect("encrypt");
    connectors::store_encrypted_token_and_transition(
        &pool,
        tenant,
        shop_id,
        Platform::Shopify,
        &encrypted,
        chrono::Utc::now() + chrono::Duration::days(3650),
        "owner",
    )
    .await
    .expect("store token");
    connectors::transition_install_state(
        &pool,
        tenant,
        shop_id,
        Platform::Shopify,
        sc_core::state_machines::ConnectorInstallEvent::StartInitialSync,
        "owner",
        None,
    )
    .await
    .expect("start sync");
    connectors::transition_install_state(
        &pool,
        tenant,
        shop_id,
        Platform::Shopify,
        sc_core::state_machines::ConnectorInstallEvent::SyncCompleted,
        "owner",
        None,
    )
    .await
    .expect("activate");

    Harness {
        app,
        pool,
        tenant_id,
        shop_id,
        shop_domain,
    }
}

fn pii_body(h: &Harness) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "shop_id": 954_889,
        "shop_domain": h.shop_domain,
        "customer": {
            "id": 191_167,
            "email": "john@example.com",
            "phone": "555-625-1199",
            "first_name": "John",
            "last_name": "Doe"
        },
        "orders_requested": [299_938, 280_263],
        "data_request": { "id": 999 }
    }))
    .expect("body")
}

async fn post(
    h: &Harness,
    body: Vec<u8>,
    topic: Option<&str>,
    signature: Option<&str>,
    domain: Option<&str>,
) -> (StatusCode, String) {
    let mut builder = Request::builder()
        .method("POST")
        .uri(sc_shopify::privacy::PRIVACY_PATH)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(topic) = topic {
        builder = builder.header(sc_shopify::privacy::TOPIC_HEADER, topic);
    }
    if let Some(signature) = signature {
        builder = builder.header(sc_shopify::privacy::HMAC_HEADER, signature);
    }
    if let Some(domain) = domain {
        builder = builder.header(sc_shopify::privacy::SHOP_DOMAIN_HEADER, domain);
    }
    let response = h
        .app
        .clone()
        .oneshot(builder.body(Body::from(body)).expect("request"))
        .await
        .expect("response");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("drain");
    (status, String::from_utf8_lossy(&bytes).to_string())
}

async fn request_rows(h: &Harness) -> Vec<privacy::DataRequestRow> {
    privacy::list_data_requests(&h.pool, TenantId(h.tenant_id), Some(h.shop_id))
        .await
        .expect("list data requests")
}

#[tokio::test]
#[ignore = "requires a live Postgres (CI integration job)"]
async fn a_broken_signature_is_a_401_with_zero_writes() {
    let h = harness().await;
    let body = pii_body(&h);
    for topic in ["customers/data_request", "customers/redact", "shop/redact"] {
        let (status, _) = post(
            &h,
            body.clone(),
            Some(topic),
            Some("bm90LWEtcmVhbC1zaWduYXR1cmUtYWJjZGVmZ2hpamtsbW5vcA=="),
            Some(&h.shop_domain),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{topic} must be 401");

        let (status, _) = post(&h, body.clone(), Some(topic), None, Some(&h.shop_domain)).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "{topic} without a signature must be 401"
        );
    }
    assert!(request_rows(&h).await.is_empty(), "zero DB writes");
    let install =
        connectors::get_install(&h.pool, TenantId(h.tenant_id), h.shop_id, Platform::Shopify)
            .await
            .expect("install")
            .expect("row");
    assert!(
        install.encrypted_token.is_some(),
        "a forged request never wipes the token"
    );
}

#[tokio::test]
#[ignore = "requires a live Postgres (CI integration job)"]
async fn all_three_topics_are_accepted_and_redaction_wipes_the_install() {
    let h = harness().await;
    let body = pii_body(&h);
    let signature = sign_body(APP_SECRET.as_bytes(), &body).expect("sign");

    for topic in ["customers/data_request", "customers/redact"] {
        let (status, payload) = post(
            &h,
            body.clone(),
            Some(topic),
            Some(&signature),
            Some(&h.shop_domain),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{topic}: {payload}");
        assert!(payload.contains("accepted"));
    }

    let rows = request_rows(&h).await;
    assert_eq!(rows.len(), 2, "one audit row per accepted topic");
    assert_eq!(rows[0].request_type, ACCESS_REQUEST_TYPE);
    assert_eq!(rows[1].request_type, ERASURE_REQUEST_TYPE);
    assert!(rows.iter().all(|row| row.status == COMPLETED_STATUS));

    let (status, payload) = post(
        &h,
        body.clone(),
        Some("shop/redact"),
        Some(&signature),
        Some(&h.shop_domain),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{payload}");

    let rows = request_rows(&h).await;
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[2].request_type, ERASURE_REQUEST_TYPE);

    let tenant = TenantId(h.tenant_id);
    let install = connectors::get_install(&h.pool, tenant, h.shop_id, Platform::Shopify)
        .await
        .expect("install")
        .expect("row");
    assert!(install.encrypted_token.is_none(), "the token is wiped");
    assert_eq!(
        connectors::parse_install_state(&install.state).expect("state"),
        ConnectorInstallState::Uninstalled
    );
    let shop = shops::get_shop(&h.pool, tenant, h.shop_id)
        .await
        .expect("shop")
        .expect("row");
    assert!(shop.kill_switch, "shop/redact raises the kill switch");

    let stored: Vec<(String,)> =
        sqlx::query_as("SELECT request_type FROM data_requests WHERE tenant_id = $1 ORDER BY id")
            .bind(h.tenant_id)
            .fetch_all(&h.pool)
            .await
            .expect("read rows");
    assert_eq!(stored.len(), 3);
}

#[tokio::test]
#[ignore = "requires a live Postgres (CI integration job)"]
async fn no_shopper_pii_is_ever_written() {
    let h = harness().await;
    let body = pii_body(&h);
    let signature = sign_body(APP_SECRET.as_bytes(), &body).expect("sign");
    for topic in ["customers/data_request", "shop/redact"] {
        let (status, _) = post(
            &h,
            body.clone(),
            Some(topic),
            Some(&signature),
            Some(&h.shop_domain),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT request_type, status FROM data_requests WHERE tenant_id = $1")
            .bind(h.tenant_id)
            .fetch_all(&h.pool)
            .await
            .expect("read rows");
    assert_eq!(rows.len(), 2);
    for (request_type, status) in rows {
        for hostile in ["john@example.com", "555-625-1199", "Doe"] {
            assert!(!request_type.contains(hostile));
            assert!(!status.contains(hostile));
        }
    }

    assert_eq!(GdprTopic::ShopRedact.request_type(), ERASURE_REQUEST_TYPE);
}
