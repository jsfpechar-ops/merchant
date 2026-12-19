//! Live `POST /v1/orders`: a valid signature is verified, a registered origin is reported, and a bad
//! signature is a `401`. Requires real Postgres (CI `integration` job).
//!
//! Run with: `cargo test -p sc-api --test web_embed_orders -- --ignored`.

use axum::body::{to_bytes, Body};
use axum::http::{header, Request, StatusCode};
use axum::Router;
use sc_api::config::AppConfig;
use sc_api::{build_router, AppState};
use sc_core::TenantId;
use sc_db::repos::orders;
use sc_db::repos::products;
use sc_db::repos::shops::{self, NewShop};
use sqlx::PgPool;
use tower::ServiceExt;

const KEY_HEX: &str = "9f2c1d3e4b5a69788796a5b4c3d2e1f09f2c1d3e4b5a69788796a5b4c3d2e1f0";
const SECRET: &[u8] = b"web-embed-order-secret";

struct Harness {
    app: Router,
    pool: PgPool,
    tenant: TenantId,
    shop_id: i64,
    domain: String,
}

async fn harness() -> Harness {
    std::env::set_var(sc_db::crypto::ENV_KEY, KEY_HEX);
    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let pool = sc_db::connect(&database_url, 4).await.expect("connect");
    sc_db::run_migrations(&pool).await.expect("migrations");
    let config = AppConfig::for_tests(
        "127.0.0.1:0".to_string(),
        database_url,
        sc_analytics::ClickHouseConfig::from_env(),
        std::env::temp_dir()
            .join(format!("sc-api-orders-{}", uuid::Uuid::new_v4()))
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
            .bind(format!("orders-{suffix}"))
            .fetch_one(&pool)
            .await
            .expect("seed org");
    let tenant = TenantId(tenant_id);
    let shop_id = shops::create_shop(
        &pool,
        tenant,
        &NewShop {
            platform: "web_embed".to_string(),
            external_id: format!("shop-{suffix}"),
            time_zone: "UTC".to_string(),
            currency: "CZK".to_string(),
        },
    )
    .await
    .expect("seed shop");

    let encrypted =
        sc_db::crypto::encrypt_secret(&sc_db::crypto::parse_key_hex(KEY_HEX).expect("key"), SECRET)
            .expect("encrypt");
    products::upsert_catalog_feed(
        &pool,
        tenant,
        shop_id,
        "https://feeds.example.cz/feed.xml",
        "cs",
        Some(&encrypted),
    )
    .await
    .expect("seed feed");

    let domain = format!("shop-{suffix}.example.cz");
    {
        let mut tx = sc_db::begin_tenant_tx(&pool, tenant).await.expect("tx");
        sqlx::query("INSERT INTO shop_domains (tenant_id, shop_id, domain) VALUES ($1, $2, $3)")
            .bind(tenant_id)
            .bind(shop_id)
            .bind(&domain)
            .execute(&mut *tx)
            .await
            .expect("seed domain");
        tx.commit().await.expect("commit");
    }

    Harness {
        app,
        pool,
        tenant,
        shop_id,
        domain,
    }
}

fn body(shop_id: i64, external_id: &str) -> String {
    format!(
        r#"{{"shop_id":{shop_id},"external_id":"{external_id}","revenue_minor":249900,"currency":"CZK","items":[{{"product_id":"SKU-1"}}]}}"#
    )
}

async fn post(
    app: &Router,
    payload: String,
    signature: Option<String>,
    origin: Option<&str>,
) -> StatusCode {
    let mut request = Request::builder()
        .method("POST")
        .uri("/v1/orders")
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(signature) = signature {
        request = request.header("x-sc-signature", signature);
    }
    if let Some(origin) = origin {
        request = request.header(header::ORIGIN, origin);
    }
    let request = request.body(Body::from(payload)).expect("build request");
    let response = app.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let _ = to_bytes(response.into_body(), 64 * 1024).await;
    status
}

#[tokio::test]
#[ignore = "requires live Postgres"]
async fn signed_reported_and_bad_signature_orders() {
    let harness = harness().await;
    let signed = body(harness.shop_id, "ORD-SIGNED");
    let digest = sc_core::hmac::sign_hmac_sha256(SECRET, signed.as_bytes()).expect("sign");
    let status = post(
        &harness.app,
        signed,
        Some(sc_core::hmac::to_hex(&digest)),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "a valid signature is accepted");
    let stored = orders::get_order(&harness.pool, harness.tenant, harness.shop_id, "ORD-SIGNED")
        .await
        .expect("get order")
        .expect("stored");
    assert!(stored.verified, "a signed order is verified");

    let reported = body(harness.shop_id, "ORD-REPORTED");
    let origin = format!("https://{}", harness.domain);
    let status = post(&harness.app, reported, None, Some(&origin)).await;
    assert_eq!(status, StatusCode::OK, "a registered origin is accepted");
    let stored = orders::get_order(
        &harness.pool,
        harness.tenant,
        harness.shop_id,
        "ORD-REPORTED",
    )
    .await
    .expect("get order")
    .expect("stored");
    assert!(
        !stored.verified,
        "a site-reported order is never verified and never billed as CPA"
    );

    let hostile = body(harness.shop_id, "ORD-HOSTILE");
    let status = post(
        &harness.app,
        hostile.clone(),
        Some(sc_core::hmac::to_hex(
            &sc_core::hmac::sign_hmac_sha256(b"wrong", hostile.as_bytes()).expect("sign"),
        )),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "a bad signature is a 401");

    let status = post(
        &harness.app,
        body(harness.shop_id, "ORD-NO-ORIGIN"),
        None,
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unsigned order with no registered origin is refused"
    );

    let status = post(
        &harness.app,
        body(harness.shop_id, "ORD-WRONG-DOMAIN"),
        None,
        Some("https://evil.test"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}
