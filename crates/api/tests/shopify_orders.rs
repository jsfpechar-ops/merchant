//! Live `orders/create` + `orders/cancelled` flow on `/v1/webhooks/shopify` against real Postgres.
//!
//! Proves the minimal-PII contract: a payload carrying `customer.email`, `phone`,
//! `shipping_address` and `billing_address` stores only the order id, `revenue_minor`, the currency
//! and the product-id list, with `verified = TRUE`, and a cancellation reverses the attribution.
//! Run with: `cargo test -p sc-api --test shopify_orders -- --ignored`.

use axum::body::{to_bytes, Body};
use axum::http::{header, Request, StatusCode};
use axum::Router;
use sc_api::config::AppConfig;
use sc_api::{build_router, AppState};
use sc_core::state_machines::AttributionEvent;
use sc_core::TenantId;
use sc_db::repos::orders;
use sc_db::repos::products::{self, UpsertProduct};
use sc_db::repos::shops::{self, NewShop};
use sc_shopify::webhooks::{sign_body, HMAC_HEADER, SHOP_DOMAIN_HEADER, TOPIC_HEADER};
use sqlx::PgPool;
use tower::ServiceExt;

const KEY_HEX: &str = "1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f809";
const WEBHOOK_SECRET: &[u8] = b"shopify-order-webhook-key";
const PRODUCT_ID: &str = "7513621110448";
const ORDER_ID: &str = "8201234567890";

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
    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let pool = sc_db::connect(&database_url, 4).await.expect("connect");
    sc_db::run_migrations(&pool).await.expect("migrations");

    let config = AppConfig::for_tests(
        "127.0.0.1:0",
        database_url,
        sc_analytics::ClickHouseConfig::from_env(),
        std::env::temp_dir()
            .join(format!("sc-api-shopify-orders-{}", uuid::Uuid::new_v4()))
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
            .bind(format!("shopify-orders-{suffix}"))
            .fetch_one(&pool)
            .await
            .expect("seed org");
    let tenant = TenantId(tenant_id);
    let shop_domain = format!("orders-{suffix}.myshopify.com");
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

    let encrypted =
        sc_db::crypto::encrypt_secret(&encryption_key(), WEBHOOK_SECRET).expect("encrypt");
    products::upsert_catalog_feed(
        &pool,
        tenant,
        shop_id,
        "https://cdn.example.com/bulk.jsonl",
        "en",
        Some(&encrypted),
    )
    .await
    .expect("seed feed");

    let placement_id: i64 = {
        let mut tx = sc_db::begin_tenant_tx(&pool, tenant).await.expect("tx");
        let id = sqlx::query_scalar(
            "INSERT INTO placements (tenant_id, shop_id, format) VALUES ($1, $2, 'tile') RETURNING id",
        )
        .bind(tenant_id)
        .bind(shop_id)
        .fetch_one(&mut *tx)
        .await
        .expect("placement");
        tx.commit().await.expect("commit");
        id
    };
    let campaign_id: i64 = {
        let mut tx = sc_db::begin_tenant_tx(&pool, tenant).await.expect("tx");
        let id = sqlx::query_scalar(
            "INSERT INTO campaigns (tenant_id, shop_id, name, kind, pricing_model, budget_minor, currency) \
             VALUES ($1, $2, 'shopify orders', 'house', 'cpa', 100000, 'EUR') RETURNING id",
        )
        .bind(tenant_id)
        .bind(shop_id)
        .fetch_one(&mut *tx)
        .await
        .expect("campaign");
        tx.commit().await.expect("commit");
        id
    };
    let line_item_id: i64 = {
        let mut tx = sc_db::begin_tenant_tx(&pool, tenant).await.expect("tx");
        let id = sqlx::query_scalar(
            "INSERT INTO line_items (tenant_id, campaign_id, placement_id, tier, weight) \
             VALUES ($1, $2, $3, 1, 100) RETURNING id",
        )
        .bind(tenant_id)
        .bind(campaign_id)
        .bind(placement_id)
        .fetch_one(&mut *tx)
        .await
        .expect("line item");
        tx.commit().await.expect("commit");
        id
    };
    products::sync_advertised_products(
        &pool,
        tenant,
        shop_id,
        &[(PRODUCT_ID.to_string(), line_item_id)],
    )
    .await
    .expect("advertised products");
    products::upsert_products_batch(
        &pool,
        tenant,
        shop_id,
        "en",
        &[UpsertProduct {
            shop_id,
            ext_id: PRODUCT_ID.to_string(),
            lang: "en".to_string(),
            title: "Boots".to_string(),
            url: format!("https://{shop_domain}/products/boots"),
            image_url: None,
            price_minor: 4_990,
            was_price_minor: None,
            currency: "EUR".to_string(),
            in_stock: true,
        }],
        false,
    )
    .await
    .expect("products");

    Harness {
        app,
        pool,
        tenant_id,
        shop_id,
        shop_domain,
    }
}

fn order_payload() -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "id": ORDER_ID.parse::<i64>().unwrap_or(0),
        "email": "shopper@example.com",
        "current_total_price": "49.90",
        "total_price": "49.90",
        "currency": "EUR",
        "created_at": "2026-01-04T10:00:00Z",
        "customer": {
            "id": 191_167,
            "email": "shopper@example.com",
            "first_name": "Jane",
            "last_name": "Doe",
            "phone": "+420555111222"
        },
        "billing_address": {
            "name": "Jane Doe",
            "address1": "Vinohradska 12",
            "city": "Praha",
            "zip": "12000"
        },
        "shipping_address": {
            "name": "Jane Doe",
            "address1": "Vinohradska 12",
            "city": "Praha",
            "zip": "12000"
        },
        "line_items": [
            { "id": 1, "product_id": PRODUCT_ID.parse::<i64>().unwrap_or(0), "title": "Boots" }
        ]
    }))
    .expect("payload")
}

fn cancelled_payload() -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "id": ORDER_ID.parse::<i64>().unwrap_or(0),
        "email": "shopper@example.com",
        "customer": { "email": "shopper@example.com" },
        "cancelled_at": "2026-01-05T09:00:00Z"
    }))
    .expect("payload")
}

async fn post(h: &Harness, topic: &str, body: Vec<u8>) -> (StatusCode, String) {
    let signature = sign_body(WEBHOOK_SECRET, &body).expect("sign");
    let request = Request::builder()
        .method("POST")
        .uri("/v1/webhooks/shopify")
        .header(header::CONTENT_TYPE, "application/json")
        .header(TOPIC_HEADER, topic)
        .header(SHOP_DOMAIN_HEADER, h.shop_domain.clone())
        .header(HMAC_HEADER, signature)
        .body(Body::from(body))
        .expect("request");
    let response = h.app.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("drain");
    (status, String::from_utf8_lossy(&bytes).to_string())
}

#[tokio::test]
#[ignore = "requires a live Postgres (CI integration job)"]
async fn an_order_is_verified_with_integer_money_and_zero_pii() {
    let h = harness().await;
    let (status, payload) = post(&h, "orders/create", order_payload()).await;
    assert_eq!(status, StatusCode::OK, "{payload}");

    let row: (i64, String, bool, serde_json::Value) = sqlx::query_as(
        "SELECT revenue_minor, currency, verified, items_json FROM orders \
         WHERE tenant_id = $1 AND shop_id = $2 AND external_id = $3",
    )
    .bind(h.tenant_id)
    .bind(h.shop_id)
    .bind(ORDER_ID)
    .fetch_one(&h.pool)
    .await
    .expect("order row");
    assert_eq!(row.0, 4_990, "49.90 EUR is 4990 minor units");
    assert_eq!(row.1.trim(), "EUR");
    assert!(row.2, "a Shopify webhook is a verified order");
    assert_eq!(row.3, serde_json::json!([{ "product_id": PRODUCT_ID }]));

    let rendered = row.3.to_string();
    for hostile in [
        "shopper@example.com",
        "555111222",
        "Jane",
        "Vinohradska",
        "customer",
        "address",
    ] {
        assert!(
            !rendered.contains(hostile),
            "{hostile} must never be stored: {rendered}"
        );
    }
    assert_eq!(
        sc_db::repos::orders::product_ids_from_items(&row.3),
        vec![PRODUCT_ID.to_string()]
    );
}

#[tokio::test]
#[ignore = "requires a live Postgres (CI integration job)"]
async fn a_cancellation_reverses_the_order() {
    let h = harness().await;
    let (status, _) = post(&h, "orders/create", order_payload()).await;
    assert_eq!(status, StatusCode::OK);

    // Move the order through attribution first: `orders/cancelled` transitions an attributed order
    // into `reversed` and re-queues `attribution_pending` so ClickHouse receives the negative row.
    let created = orders::get_order(&h.pool, TenantId(h.tenant_id), h.shop_id, ORDER_ID)
        .await
        .expect("read order")
        .expect("stored order");
    assert!(
        orders::mark_attributed(
            &h.pool,
            TenantId(h.tenant_id),
            created.id,
            created.state_version,
            AttributionEvent::AttributeDirect,
            chrono::Utc::now(),
        )
        .await
        .expect("attribute order"),
        "open order transitions to attributed"
    );

    let (status, payload) = post(&h, "orders/cancelled", cancelled_payload()).await;
    assert_eq!(status, StatusCode::OK, "{payload}");

    let row: (Option<chrono::DateTime<chrono::Utc>>, bool, String) = sqlx::query_as(
        "SELECT reversed_at, attribution_pending, state FROM orders \
         WHERE tenant_id = $1 AND shop_id = $2 AND external_id = $3",
    )
    .bind(h.tenant_id)
    .bind(h.shop_id)
    .bind(ORDER_ID)
    .fetch_one(&h.pool)
    .await
    .expect("order row");
    assert!(row.0.is_some(), "reversed_at is stamped");
    assert!(row.1, "the reversal is queued for attribution");
    assert_eq!(
        row.2, "reversed",
        "attributed order transitions to reversed"
    );
}

#[tokio::test]
#[ignore = "requires a live Postgres (CI integration job)"]
async fn a_broken_signature_never_reaches_the_database() {
    let h = harness().await;
    let body = order_payload();
    let request = Request::builder()
        .method("POST")
        .uri("/v1/webhooks/shopify")
        .header(header::CONTENT_TYPE, "application/json")
        .header(TOPIC_HEADER, "orders/create")
        .header(SHOP_DOMAIN_HEADER, h.shop_domain.clone())
        .header(
            HMAC_HEADER,
            "bm90LWEtcmVhbC1zaWduYXR1cmUtYWJjZGVmZ2hpamtsbW5vcA==",
        )
        .body(Body::from(body))
        .expect("request");
    let response = h.app.clone().oneshot(request).await.expect("response");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM orders WHERE tenant_id = $1")
        .bind(h.tenant_id)
        .fetch_one(&h.pool)
        .await
        .expect("count");
    assert_eq!(count, 0);
}
