//! Live `POST /v1/webhooks/shoptet` flow against real Postgres (CI `integration` job).
//!
//! Run with: `cargo test -p sc-api --test shoptet_webhook -- --ignored`.

use axum::body::{to_bytes, Body};
use axum::http::{header, Request, StatusCode};
use axum::Router;
use sc_api::config::AppConfig;
use sc_api::{build_router, AppState};
use sc_core::TenantId;
use sc_db::repos::orders as order_repo;
use sc_db::repos::products::{self, UpsertProduct};
use sc_db::repos::shops::{self, NewShop};
use sc_shoptet::webhooks::{encode_hex_signature, sign_body};
use sqlx::PgPool;
use tower::ServiceExt;

const KEY_HEX: &str = "8f3a1c5d7e9b0a2c4d6f8e0b1c3a5d7f9e1b3c5d7a9f0e2c4b6d8f0a1c3e5b7d";
const SECRET: &[u8] = b"shoptet-webhook-test-key";
const SKU: &str = "guid-a1b2c3";
const OTHER_SKU: &str = "guid-d4e5f6";

struct Harness {
    app: Router,
    pool: PgPool,
    tenant_id: i64,
    shop_id: i64,
    eshop_id: String,
}

fn encryption_key() -> [u8; 32] {
    sc_db::crypto::parse_key_hex(KEY_HEX).expect("test key")
}

fn sign(body: &[u8]) -> String {
    let digest = sign_body(SECRET, body).expect("sign");
    encode_hex_signature(&digest)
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
            .join(format!("sc-api-hooks-{}", uuid::Uuid::new_v4()))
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
            .bind(format!("hooks-{suffix}"))
            .fetch_one(&pool)
            .await
            .expect("seed org");
    let tenant = TenantId(tenant_id);
    let eshop_id = format!("eshop-{suffix}");

    let shop_id = shops::create_shop(
        &pool,
        tenant,
        &NewShop {
            platform: "shoptet".to_string(),
            external_id: eshop_id.clone(),
            time_zone: "Europe/Prague".to_string(),
            currency: "CZK".to_string(),
        },
    )
    .await
    .expect("seed shop");

    let encrypted = sc_db::crypto::encrypt_secret(&encryption_key(), SECRET).expect("encrypt");
    products::upsert_catalog_feed(
        &pool,
        tenant,
        shop_id,
        "https://shop.example.com/feed.xml",
        "cs",
        Some(&encrypted),
    )
    .await
    .expect("seed feed");

    let placement_id: i64 = {
        let mut tx = sc_db::begin_tenant_tx(&pool, tenant)
            .await
            .expect("tenant tx");
        let id = sqlx::query_scalar(
            "INSERT INTO placements (tenant_id, shop_id, format) VALUES ($1, $2, 'tile') \
             RETURNING id",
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
            "INSERT INTO campaigns (tenant_id, shop_id, name, kind, pricing_model, budget_minor, \
             currency) VALUES ($1, $2, 'hook test', 'house', 'cpc', 100000, 'CZK') \
             RETURNING id",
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
        &[
            (SKU.to_string(), line_item_id),
            (OTHER_SKU.to_string(), line_item_id),
        ],
    )
    .await
    .expect("seed advertised products");

    products::upsert_products_batch(
        &pool,
        tenant,
        shop_id,
        "cs",
        &[
            product(shop_id, SKU, 199_900),
            product(shop_id, OTHER_SKU, 149_900),
            product(shop_id, "guid-not-advertised", 99_900),
        ],
        false,
    )
    .await
    .expect("seed products");

    Harness {
        app,
        pool,
        tenant_id,
        shop_id,
        eshop_id,
    }
}

fn product(shop_id: i64, ext_id: &str, price_minor: i64) -> UpsertProduct {
    UpsertProduct {
        shop_id,
        ext_id: ext_id.to_string(),
        lang: "cs".to_string(),
        title: format!("Product {ext_id}"),
        url: format!("https://shop.example.com/p/{ext_id}"),
        image_url: None,
        price_minor,
        was_price_minor: None,
        currency: "CZK".to_string(),
        in_stock: true,
    }
}

fn payload(eshop_id: &str, event: &str, instance: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "eshopId": eshop_id,
        "event": event,
        "eventCreated": "2026-12-15T10:15:30+0100",
        "eventInstance": instance,
    }))
    .expect("payload")
}

/// An `order:create` / `order:cancel` body: the webhook envelope plus the Shoptet order fields.
fn order_payload(eshop_id: &str, event: &str, code: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "eshopId": eshop_id,
        "event": event,
        "eventCreated": "2026-12-15T10:15:30+0100",
        "eventInstance": code,
        "code": code,
        "currency": "CZK",
        "totalPrice": "119,50",
        "date": "2026-12-15 10:15:30",
        "items": [{ "code": format!("{SKU}|XL"), "quantity": 2, "price": "59,75" }],
    }))
    .expect("order payload")
}

async fn post(h: &Harness, body: Vec<u8>, signature: Option<&str>) -> StatusCode {
    let mut builder = Request::builder()
        .method("POST")
        .uri("/v1/webhooks/shoptet")
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(value) = signature {
        builder = builder.header("Shoptet-Webhook-Signature", value);
    }
    let request = builder.body(Body::from(body)).expect("build request");
    let response = h.app.clone().oneshot(request).await.expect("response");
    let status = response.status();
    to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("drain body");
    status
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

async fn product_in_stock(h: &Harness, ext_id: &str) -> bool {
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
async fn unsigned_and_malformed_signatures_are_rejected_without_writes() {
    let h = harness().await;
    let body = payload(&h.eshop_id, "stock:soldOut", SKU);

    assert_eq!(post(&h, body.clone(), None).await, StatusCode::UNAUTHORIZED);
    assert_eq!(
        post(&h, body.clone(), Some("not-hex")).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post(&h, body.clone(), Some(&sign(&body)[..62])).await,
        StatusCode::UNAUTHORIZED,
        "a truncated hex digest is malformed, not a mismatch"
    );
    assert_eq!(outbox_rows(&h).await, 0);
    assert!(product_in_stock(&h, SKU).await);
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn a_wrong_key_is_rejected_after_the_target_resolves() {
    let h = harness().await;
    let body = payload(&h.eshop_id, "stock:soldOut", SKU);
    let forged = encode_hex_signature(&sign_body(b"a-different-key", &body).expect("sign"));
    assert_eq!(
        post(&h, body, Some(&forged)).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(outbox_rows(&h).await, 0);
    assert!(product_in_stock(&h, SKU).await);
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn unknown_eshop_ids_and_malformed_bodies_are_rejected() {
    let h = harness().await;
    let unknown = payload("eshop-does-not-exist", "stock:soldOut", SKU);
    assert_eq!(
        post(&h, unknown.clone(), Some(&sign(&unknown))).await,
        StatusCode::NOT_FOUND
    );

    let malformed = b"{\"eshopId\":".to_vec();
    assert_eq!(
        post(&h, malformed.clone(), Some(&sign(&malformed))).await,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn new_events_are_acknowledged_without_touching_the_outbox() {
    let h = harness().await;
    let body = payload(&h.eshop_id, "newsletter:subscribe", SKU);
    assert_eq!(
        post(&h, body.clone(), Some(&sign(&body))).await,
        StatusCode::OK
    );
    assert_eq!(outbox_rows(&h).await, 0);
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn an_order_create_webhook_is_ingested_and_a_cancel_withdraws_it() {
    let h = harness().await;
    let created = order_payload(&h.eshop_id, "order:create", "2026007788");
    assert_eq!(
        post(&h, created.clone(), Some(&sign(&created))).await,
        StatusCode::OK
    );
    assert_eq!(
        outbox_rows(&h).await,
        0,
        "an order never enqueues catalogue work"
    );

    let tenant = TenantId(h.tenant_id);
    let order = order_repo::get_order(&h.pool, tenant, h.shop_id, "2026007788")
        .await
        .expect("read order")
        .expect("the verified order exists");
    assert!(order.verified, "only platform-verified orders are stored");
    assert_eq!(
        order.revenue_minor, 11_950,
        "integer minor units, no floats"
    );
    assert_eq!(order.currency, "CZK");
    assert!(order.attribution_pending);
    assert_eq!(
        order.product_ids(),
        vec![SKU.to_string()],
        "variant ids normalize to the base product a click carries"
    );

    // A duplicate delivery keeps exactly one row and stays attributable exactly once.
    assert_eq!(
        post(&h, created.clone(), Some(&sign(&created))).await,
        StatusCode::OK
    );
    let rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM orders WHERE shop_id = $1 AND external_id = $2")
            .bind(h.shop_id)
            .bind("2026007788")
            .fetch_one(&h.pool)
            .await
            .expect("count orders");
    assert_eq!(rows, 1, "UNIQUE (shop_id, external_id)");

    let cancelled = order_payload(&h.eshop_id, "order:cancel", "2026007788");
    assert_eq!(
        post(&h, cancelled.clone(), Some(&sign(&cancelled))).await,
        StatusCode::OK
    );
    let withdrawn = order_repo::get_order(&h.pool, tenant, h.shop_id, "2026007788")
        .await
        .expect("read order")
        .expect("order exists");
    assert!(
        withdrawn.reversed_at.is_some(),
        "the cancellation is recorded"
    );
    assert!(
        !withdrawn.attribution_pending,
        "an order cancelled before it was attributed must never claim a click"
    );
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn unadvertised_variants_short_circuit_without_an_outbox_row() {
    let h = harness().await;
    let body = payload(
        &h.eshop_id,
        "stock:soldOut",
        "guid-not-advertised|variant-XL",
    );
    assert_eq!(
        post(&h, body.clone(), Some(&sign(&body))).await,
        StatusCode::OK
    );
    assert_eq!(outbox_rows(&h).await, 0);
    assert!(product_in_stock(&h, "guid-not-advertised").await);
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn a_burst_of_advertised_webhooks_marks_products_out_of_stock_once() {
    let h = harness().await;
    let bucket_before = chrono::Utc::now().timestamp() / 30;

    for _ in 0..25 {
        for instance in [format!("{SKU}|variant-XL"), OTHER_SKU.to_string()] {
            let body = payload(&h.eshop_id, "stock:soldOut", &instance);
            assert_eq!(
                post(&h, body.clone(), Some(&sign(&body))).await,
                StatusCode::OK,
                "burst webhook for {instance}"
            );
        }
    }

    let bucket_after = chrono::Utc::now().timestamp() / 30;
    assert!(!product_in_stock(&h, SKU).await);
    assert!(!product_in_stock(&h, OTHER_SKU).await);
    // All 50 requests coalesce to 1 row when they share a 30s bucket, or at most 1 per bucket
    // spanned if wall-clock time crosses a 30s boundary between the first and last request.
    let max_rows = (bucket_after - bucket_before).max(0) + 1;
    let rows = outbox_rows(&h).await;
    assert!(
        (1..=max_rows).contains(&rows),
        "expected 1..={max_rows} coalesced catalog.v1.dirty row(s) across 30s bucket(s), got {rows}"
    );
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn a_back_in_stock_event_restores_the_sku() {
    let h = harness().await;
    let sold_out = payload(&h.eshop_id, "stock:soldOut", SKU);
    assert_eq!(
        post(&h, sold_out.clone(), Some(&sign(&sold_out))).await,
        StatusCode::OK
    );
    assert!(!product_in_stock(&h, SKU).await);

    let back = payload(&h.eshop_id, "stock:inStock", SKU);
    assert_eq!(
        post(&h, back.clone(), Some(&sign(&back))).await,
        StatusCode::OK
    );
    assert!(product_in_stock(&h, SKU).await);
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn price_updates_only_signal_a_refresh() {
    let h = harness().await;
    let body = payload(&h.eshop_id, "productVariantPrice:update", SKU);
    assert_eq!(
        post(&h, body.clone(), Some(&sign(&body))).await,
        StatusCode::OK
    );
    assert_eq!(outbox_rows(&h).await, 1);

    let mut tx = sc_db::begin_tenant_tx(&h.pool, TenantId(h.tenant_id))
        .await
        .expect("tenant tx");
    let needs_refresh: bool = sqlx::query_scalar(
        "SELECT (payload ->> 'needs_price_refresh')::BOOLEAN FROM outbox \
         WHERE tenant_id = $1 AND topic = 'catalog.v1.dirty'",
    )
    .bind(h.tenant_id)
    .fetch_one(&mut *tx)
    .await
    .expect("read payload");
    tx.commit().await.expect("commit read");
    assert!(needs_refresh, "the worker must re-read the feed item");
    assert!(
        product_in_stock(&h, SKU).await,
        "a price update never flips stock state"
    );
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn price_update_after_stock_webhook_upgrades_coalesced_outbox_row() {
    let h = harness().await;
    let bucket_before = chrono::Utc::now().timestamp() / 30;

    let sold_out = payload(&h.eshop_id, "stock:soldOut", SKU);
    assert_eq!(
        post(&h, sold_out.clone(), Some(&sign(&sold_out))).await,
        StatusCode::OK
    );
    let price_change = payload(&h.eshop_id, "productVariantPrice:update", SKU);
    assert_eq!(
        post(&h, price_change.clone(), Some(&sign(&price_change))).await,
        StatusCode::OK
    );

    let bucket_after = chrono::Utc::now().timestamp() / 30;
    let expected = if bucket_after == bucket_before { 1 } else { 2 };
    assert_eq!(outbox_rows(&h).await, expected);

    let mut tx = sc_db::begin_tenant_tx(&h.pool, TenantId(h.tenant_id))
        .await
        .expect("tenant tx");
    let needs_refresh: bool = sqlx::query_scalar(
        "SELECT COALESCE((payload ->> 'needs_price_refresh')::BOOLEAN, FALSE) \
         FROM outbox WHERE tenant_id = $1 AND topic = 'catalog.v1.dirty' \
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(h.tenant_id)
    .fetch_one(&mut *tx)
    .await
    .expect("read coalesced payload");
    tx.commit().await.expect("commit read");
    assert!(
        needs_refresh,
        "a price update in the same 30s bucket must upgrade needs_price_refresh on the coalesced row"
    );
}
