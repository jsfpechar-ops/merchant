//! Live `POST /v1/webhooks/shopify` flow against real Postgres (CI `integration` job).
//!
//! Run with: `cargo test -p sc-api --test shopify_webhook -- --ignored`.

use axum::body::{to_bytes, Body};
use axum::http::{header, Request, StatusCode};
use axum::Router;
use sc_api::config::AppConfig;
use sc_api::{build_router, AppState};
use sc_core::TenantId;
use sc_db::repos::products::{self, UpsertProduct};
use sc_db::repos::shops::{self, NewShop};
use sc_shopify::webhooks::{sign_body, HMAC_HEADER, SHOP_DOMAIN_HEADER, TOPIC_HEADER};
use sqlx::PgPool;
use tower::ServiceExt;

const KEY_HEX: &str = "1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f809";
const SECRET: &[u8] = b"shopify-webhook-test-key";
const ADVERTISED_ID: &str = "8912345678901";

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
            .join(format!("sc-api-shopify-{}", uuid::Uuid::new_v4()))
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
            .bind(format!("shopify-{suffix}"))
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
            currency: "USD".to_string(),
        },
    )
    .await
    .expect("seed shop");

    let encrypted = sc_db::crypto::encrypt_secret(&encryption_key(), SECRET).expect("encrypt");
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
        let mut tx = sc_db::begin_tenant_tx(&pool, tenant)
            .await
            .expect("tenant tx");
        let id = sqlx::query_scalar(
            "INSERT INTO placements (tenant_id, shop_id, format) VALUES ($1, $2, 'tile') RETURNING id",
        )
        .bind(tenant_id)
        .bind(shop_id)
        .fetch_one(&mut *tx)
        .await
        .expect("seed placement");
        tx.commit().await.expect("commit placement");
        id
    };
    let campaign_id: i64 = {
        let mut tx = sc_db::begin_tenant_tx(&pool, tenant)
            .await
            .expect("tenant tx");
        let id = sqlx::query_scalar(
            "INSERT INTO campaigns (tenant_id, shop_id, name, kind, pricing_model, budget_minor, currency) \
             VALUES ($1, $2, 'shopify hook', 'house', 'cpc', 100000, 'USD') RETURNING id",
        )
        .bind(tenant_id)
        .bind(shop_id)
        .fetch_one(&mut *tx)
        .await
        .expect("seed campaign");
        tx.commit().await.expect("commit campaign");
        id
    };
    let line_item_id: i64 = {
        let mut tx = sc_db::begin_tenant_tx(&pool, tenant)
            .await
            .expect("tenant tx");
        let id = sqlx::query_scalar(
            "INSERT INTO line_items (tenant_id, campaign_id, placement_id, tier, weight) \
             VALUES ($1, $2, $3, 1, 100) RETURNING id",
        )
        .bind(tenant_id)
        .bind(campaign_id)
        .bind(placement_id)
        .fetch_one(&mut *tx)
        .await
        .expect("seed line item");
        tx.commit().await.expect("commit line item");
        id
    };

    products::sync_advertised_products(
        &pool,
        tenant,
        shop_id,
        &[(ADVERTISED_ID.to_string(), line_item_id)],
    )
    .await
    .expect("seed advertised products");

    products::upsert_products_batch(
        &pool,
        tenant,
        shop_id,
        "en",
        &[UpsertProduct {
            shop_id,
            ext_id: ADVERTISED_ID.to_string(),
            lang: "en".to_string(),
            title: "Boots".to_string(),
            url: format!("https://{shop_domain}/products/boots"),
            image_url: None,
            price_minor: 129_900,
            was_price_minor: None,
            currency: "USD".to_string(),
            in_stock: true,
        }],
        false,
    )
    .await
    .expect("seed products");

    Harness {
        app,
        pool,
        tenant_id,
        shop_id,
        shop_domain,
    }
}

fn sold_out_payload(id: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "id": id.parse::<i64>().unwrap_or(0),
        "status": "active",
        "variants": [{
            "id": 45123456789012_i64,
            "price": "1299.00",
            "compare_at_price": null,
            "inventory_quantity": 0,
            "inventory_policy": "deny"
        }]
    }))
    .expect("payload")
}

async fn post(
    h: &Harness,
    topic: &str,
    body: Vec<u8>,
    signature: Option<&str>,
) -> (StatusCode, String) {
    let mut builder = Request::builder()
        .method("POST")
        .uri("/v1/webhooks/shopify")
        .header(header::CONTENT_TYPE, "application/json")
        .header(TOPIC_HEADER, topic)
        .header(SHOP_DOMAIN_HEADER, h.shop_domain.clone());
    if let Some(value) = signature {
        builder = builder.header(HMAC_HEADER, value);
    }
    let request = builder.body(Body::from(body)).expect("build request");
    let response = h.app.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("drain body");
    (status, String::from_utf8_lossy(&bytes).to_string())
}

async fn outbox_rows(h: &Harness) -> i64 {
    let mut tx = sc_db::begin_tenant_tx(&h.pool, TenantId(h.tenant_id))
        .await
        .expect("tenant tx");
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM outbox WHERE tenant_id = $1")
        .bind(h.tenant_id)
        .fetch_one(&mut *tx)
        .await
        .expect("count outbox");
    tx.commit().await.expect("commit count");
    count
}

async fn in_stock(h: &Harness, ext_id: &str) -> bool {
    products::list_products(&h.pool, TenantId(h.tenant_id), h.shop_id)
        .await
        .expect("list products")
        .into_iter()
        .find(|row| row.ext_id == ext_id)
        .map(|row| row.in_stock)
        .expect("seeded product")
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn an_invalid_base64_signature_is_rejected_without_writes() {
    let h = harness().await;
    let body = sold_out_payload(ADVERTISED_ID);

    assert_eq!(
        post(&h, "products/update", body.clone(), None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post(&h, "products/update", body.clone(), Some("not base64!!"))
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post(
            &h,
            "products/update",
            body,
            Some(&sign_body(b"wrong-key", b"x").expect("sign"))
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(outbox_rows(&h).await, 0);
    assert!(in_stock(&h, ADVERTISED_ID).await);
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn inventory_level_topics_are_ignored_with_zero_graphql_cost() {
    let h = harness().await;
    let body = sold_out_payload(ADVERTISED_ID);
    let signature = sign_body(SECRET, &body).expect("sign");
    let (status, text) = post(&h, "inventory_levels/update", body, Some(&signature)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(text.contains("ignored"), "body was {text}");
    assert_eq!(outbox_rows(&h).await, 0);
    assert!(in_stock(&h, ADVERTISED_ID).await);
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn an_unadvertised_product_shorts_circuits() {
    let h = harness().await;
    let body = sold_out_payload("999");
    let signature = sign_body(SECRET, &body).expect("sign");
    assert_eq!(
        post(&h, "products/update", body, Some(&signature)).await.0,
        StatusCode::OK
    );
    assert_eq!(outbox_rows(&h).await, 0);
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn an_advertised_product_with_no_buyable_variant_goes_out_of_stock() {
    let h = harness().await;
    let body = sold_out_payload(ADVERTISED_ID);
    let signature = sign_body(SECRET, &body).expect("sign");
    assert_eq!(
        post(&h, "products/update", body, Some(&signature)).await.0,
        StatusCode::OK
    );
    assert!(!in_stock(&h, ADVERTISED_ID).await);
    assert_eq!(
        outbox_rows(&h).await,
        1,
        "one bucketed catalog.v1.dirty row"
    );
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn a_product_delete_marks_the_sku_out_of_stock() {
    let h = harness().await;
    let body = serde_json::to_vec(&serde_json::json!({
        "id": ADVERTISED_ID.parse::<i64>().unwrap_or(0)
    }))
    .expect("payload");
    let signature = sign_body(SECRET, &body).expect("sign");
    assert_eq!(
        post(&h, "products/delete", body, Some(&signature)).await.0,
        StatusCode::OK
    );
    assert!(!in_stock(&h, ADVERTISED_ID).await);
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn unknown_domains_and_malformed_bodies_are_rejected() {
    let h = harness().await;
    let body = sold_out_payload(ADVERTISED_ID);
    let signature = sign_body(SECRET, &body).expect("sign");

    let request = Request::builder()
        .method("POST")
        .uri("/v1/webhooks/shopify")
        .header(header::CONTENT_TYPE, "application/json")
        .header(TOPIC_HEADER, "products/update")
        .header(SHOP_DOMAIN_HEADER, "unknown.myshopify.com")
        .header(HMAC_HEADER, &signature)
        .body(Body::from(body.clone()))
        .expect("build request");
    let response = h.app.clone().oneshot(request).await.expect("response");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let malformed = b"{\"id\":".to_vec();
    let malformed_signature = sign_body(SECRET, &malformed).expect("sign");
    assert_eq!(
        post(&h, "products/update", malformed, Some(&malformed_signature))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn an_ignored_topic_still_requires_a_valid_signature() {
    let h = harness().await;
    let body = sold_out_payload(ADVERTISED_ID);
    let wrong = sign_body(b"wrong-key", &body).expect("sign");

    assert_eq!(
        post(&h, "inventory_levels/update", body.clone(), Some(&wrong))
            .await
            .0,
        StatusCode::UNAUTHORIZED,
        "ignored topics are verified before they short-circuit"
    );
    assert_eq!(
        post(&h, "inventory_levels/update", body.clone(), None)
            .await
            .0,
        StatusCode::UNAUTHORIZED,
        "a missing signature is never an ignored topic"
    );
    assert_eq!(
        post(
            &h,
            "inventory_levels/update",
            br#"{"inventory_item_id":"#.to_vec(),
            Some(&wrong)
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED,
        "the digest is checked before the JSON body is parsed"
    );
    assert_eq!(outbox_rows(&h).await, 0);
    assert!(in_stock(&h, ADVERTISED_ID).await);
}
