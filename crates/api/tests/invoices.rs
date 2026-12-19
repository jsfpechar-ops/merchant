//! Live RBAC and sponsor-isolation verification of the invoice routes (`05d` §5).
//!
//! Run with: `cargo test -p sc-api --test invoices -- --ignored` (CI `integration` job).

use axum::body::{to_bytes, Body};
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::Router;
use chrono::{Duration, NaiveDate, Utc};
use sc_api::auth::hash_token;
use sc_api::config::AppConfig;
use sc_api::{build_router, AppState};
use sc_core::TenantId;
use sqlx::PgPool;
use tower::ServiceExt;

struct Harness {
    app: Router,
    pool: PgPool,
    tenant: i64,
    shop_id: i64,
    sponsor_one: i64,
    sponsor_two: i64,
    owner_cookie: String,
    viewer_cookie: String,
    sponsor_one_cookie: String,
}

async fn seed_tenant(pool: &PgPool, slug: &str) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO orgs (name, slug) VALUES ($1, $1) \
         ON CONFLICT (slug) DO UPDATE SET name = EXCLUDED.name RETURNING id",
    )
    .bind(slug)
    .fetch_one(pool)
    .await
    .expect("seed org")
}

async fn seed_member(
    pool: &PgPool,
    tenant_id: i64,
    email: &str,
    role: &str,
    sponsor_id: Option<i64>,
) -> i64 {
    let user_id: i64 = sqlx::query_scalar(
        "INSERT INTO users (email) VALUES ($1) \
         ON CONFLICT (email) DO UPDATE SET email = EXCLUDED.email RETURNING id",
    )
    .bind(email)
    .fetch_one(pool)
    .await
    .expect("seed user");

    let mut tx = sc_db::begin_tenant_tx(pool, TenantId(tenant_id))
        .await
        .expect("tenant tx");
    sqlx::query(
        "INSERT INTO memberships (tenant_id, user_id, role, sponsor_id) VALUES ($1, $2, $3, $4) \
         ON CONFLICT (tenant_id, user_id) DO UPDATE SET role = EXCLUDED.role, \
         sponsor_id = EXCLUDED.sponsor_id",
    )
    .bind(tenant_id)
    .bind(user_id)
    .bind(role)
    .bind(sponsor_id)
    .execute(&mut *tx)
    .await
    .expect("seed membership");
    tx.commit().await.expect("commit membership");
    user_id
}

async fn cookie(pool: &PgPool, tenant_id: i64, user_id: i64, token: &str) -> String {
    sc_db::repos::auth::create_session(
        pool,
        TenantId(tenant_id),
        user_id,
        &hash_token(token),
        Utc::now() + Duration::days(1),
    )
    .await
    .expect("create session");
    format!("sc_session={token}")
}

async fn harness() -> Harness {
    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let pool = sc_db::connect(&database_url, 4).await.expect("connect");
    sc_db::run_migrations(&pool).await.expect("migrations");

    let config = AppConfig::for_tests(
        "127.0.0.1:0",
        database_url,
        sc_analytics::ClickHouseConfig::from_env(),
        std::env::temp_dir()
            .join(format!("sc-api-inv-{}", uuid::Uuid::new_v4()))
            .to_string_lossy()
            .to_string(),
    );
    let app = build_router(AppState::new(
        pool.clone(),
        config.clickhouse.client(),
        config,
    ));

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let tenant = seed_tenant(&pool, &format!("inv-{suffix}")).await;

    let mut tx = sc_db::begin_tenant_tx(&pool, TenantId(tenant))
        .await
        .expect("tenant tx");
    let shop_id: i64 = sqlx::query_scalar(
        "INSERT INTO shops (tenant_id, platform, external_id, time_zone, currency) \
         VALUES ($1, 'shoptet', $2, 'Europe/Prague', 'CZK') RETURNING id",
    )
    .bind(tenant)
    .bind(format!("eshop-inv-{suffix}"))
    .fetch_one(&mut *tx)
    .await
    .expect("seed shop");
    let mut sponsor_ids = Vec::new();
    for index in 0..2 {
        let sponsor_id: i64 = sqlx::query_scalar(
            "INSERT INTO sponsors (tenant_id, shop_id, name, advertiser_name, payer_name) \
             VALUES ($1, $2, $3, $3, $3) RETURNING id",
        )
        .bind(tenant)
        .bind(shop_id)
        .bind(format!("Brand {index}"))
        .fetch_one(&mut *tx)
        .await
        .expect("seed sponsor");
        sponsor_ids.push(sponsor_id);
    }
    tx.commit().await.expect("commit seed");

    let owner = seed_member(
        &pool,
        tenant,
        &format!("owner-{suffix}@example.eu"),
        "owner",
        None,
    )
    .await;
    let viewer = seed_member(
        &pool,
        tenant,
        &format!("viewer-{suffix}@example.eu"),
        "viewer",
        None,
    )
    .await;
    let sponsor_user = seed_member(
        &pool,
        tenant,
        &format!("sponsor-{suffix}@example.eu"),
        "sponsor",
        Some(sponsor_ids[0]),
    )
    .await;

    Harness {
        app,
        owner_cookie: cookie(&pool, tenant, owner, &format!("inv-owner-{suffix}")).await,
        viewer_cookie: cookie(&pool, tenant, viewer, &format!("inv-viewer-{suffix}")).await,
        sponsor_one_cookie: cookie(&pool, tenant, sponsor_user, &format!("inv-sp-{suffix}")).await,
        pool,
        tenant,
        shop_id,
        sponsor_one: sponsor_ids[0],
        sponsor_two: sponsor_ids[1],
    }
}

async fn call(
    app: &Router,
    method: Method,
    uri: &str,
    cookie: &str,
    form: Option<&str>,
) -> (StatusCode, HeaderMap, String) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::COOKIE, cookie);
    if form.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    }
    let request = builder
        .body(Body::from(form.unwrap_or_default().to_string()))
        .expect("build request");
    let response = app.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("read body");
    (status, headers, String::from_utf8_lossy(&bytes).to_string())
}

async fn seed_ledger(pool: &PgPool, tenant: i64, shop_id: i64, sponsor_id: i64) {
    let mut tx = sc_db::begin_tenant_tx(pool, TenantId(tenant))
        .await
        .expect("tenant tx");
    sqlx::query(
        "INSERT INTO billing_ledger \
         (tenant_id, shop_id, sponsor_id, entry_type, amount_minor, currency, reference_id, note) \
         VALUES ($1, $2, $3, 'charge', 900, 'CZK', $4, 'usage')",
    )
    .bind(tenant)
    .bind(shop_id)
    .bind(sponsor_id)
    .bind(format!("usage:test-{sponsor_id}"))
    .execute(&mut *tx)
    .await
    .expect("seed charge");
    sqlx::query(
        "INSERT INTO billing_ledger \
         (tenant_id, shop_id, sponsor_id, entry_type, amount_minor, currency, reference_id, note) \
         VALUES ($1, $2, $3, 'credit', 450, 'CZK', $4, 'late SIVT')",
    )
    .bind(tenant)
    .bind(shop_id)
    .bind(sponsor_id)
    .bind(format!("late-ivt:test-{sponsor_id}"))
    .execute(&mut *tx)
    .await
    .expect("seed credit");
    tx.commit().await.expect("commit ledger");
}

fn period() -> (NaiveDate, NaiveDate) {
    let end = Utc::now().date_naive();
    (end - Duration::days(30), end)
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL/CLICKHOUSE_* set"]
async fn only_owner_and_admin_generate_and_a_sponsor_sees_only_its_own_invoice() {
    let h = harness().await;
    let (start, end) = period();
    seed_ledger(&h.pool, h.tenant, h.shop_id, h.sponsor_one).await;

    let form = format!(
        "shop_id={}&sponsor_id={}&period_start={}&period_end={}",
        h.shop_id, h.sponsor_one, start, end
    );

    for cookie in [&h.viewer_cookie, &h.sponsor_one_cookie] {
        let (status, _, _) = call(
            &h.app,
            Method::POST,
            "/invoices/generate",
            cookie,
            Some(&form),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "only owner and admin may issue a bill"
        );
    }

    let (status, _, _) = call(
        &h.app,
        Method::POST,
        "/invoices/generate",
        &h.owner_cookie,
        Some(&format!(
            "shop_id={}&sponsor_id={}&period_start={}&period_end={}",
            h.shop_id, h.sponsor_one, end, start
        )),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a reversed period is refused"
    );

    let (status, headers, _) = call(
        &h.app,
        Method::POST,
        "/invoices/generate",
        &h.owner_cookie,
        Some(&form),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::SEE_OTHER,
        "the owner issues the invoice"
    );
    let location = headers
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .expect("a redirect location")
        .to_string();
    assert!(location.starts_with("/invoices/"), "{location}");

    let invoices =
        sc_db::repos::invoices::list_invoices(&h.pool, TenantId(h.tenant), h.shop_id, None)
            .await
            .expect("list invoices");
    assert_eq!(invoices.len(), 1);
    assert_eq!(invoices[0].subtotal_minor, 900, "the charge line");
    assert_eq!(invoices[0].credits_minor, 450, "the credit line");
    assert_eq!(invoices[0].total_minor, 450, "the net total");

    let uri = format!("/invoices/{}", invoices[0].id);
    let (status, _, body) = call(&h.app, Method::GET, &uri, &h.sponsor_one_cookie, None).await;
    assert_eq!(status, StatusCode::OK, "the sponsor reads its own invoice");
    assert!(
        body.contains("4,50 CZK"),
        "the net total is rendered: {body}"
    );

    let (status, _, _) = call(&h.app, Method::GET, &uri, &h.viewer_cookie, None).await;
    assert_eq!(status, StatusCode::OK, "every merchant role reads invoices");

    let csv_uri = format!("{uri}/export.csv");
    let (status, headers, body) =
        call(&h.app, Method::GET, &csv_uri, &h.sponsor_one_cookie, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/csv; charset=utf-8")
    );
    assert!(body.contains("late-ivt"), "{body}");

    // Sponsor two never sees sponsor one's invoice, and the other tenant sees nothing at all.
    let sponsor_two_user = seed_member(
        &h.pool,
        h.tenant,
        &format!("sponsor-two-{}@example.eu", uuid::Uuid::new_v4()),
        "sponsor",
        Some(h.sponsor_two),
    )
    .await;
    let sponsor_two_cookie = cookie(
        &h.pool,
        h.tenant,
        sponsor_two_user,
        &format!("inv-sp2-{}", uuid::Uuid::new_v4()),
    )
    .await;
    let (status, _, _) = call(&h.app, Method::GET, &uri, &sponsor_two_cookie, None).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a foreign invoice must not even reveal its existence"
    );
    let (status, _, _) = call(&h.app, Method::GET, &csv_uri, &sponsor_two_cookie, None).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the CSV export shares the same isolation"
    );

    let other_tenant = seed_tenant(&h.pool, &format!("inv-other-{}", uuid::Uuid::new_v4())).await;
    let other_user = seed_member(
        &h.pool,
        other_tenant,
        &format!("other-{}@example.eu", uuid::Uuid::new_v4()),
        "owner",
        None,
    )
    .await;
    let other_cookie = cookie(
        &h.pool,
        other_tenant,
        other_user,
        &format!("inv-other-{}", uuid::Uuid::new_v4()),
    )
    .await;
    let (status, _, _) = call(&h.app, Method::GET, &uri, &other_cookie, None).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "another tenant never reaches this invoice"
    );

    let (status, _, _) = call(
        &h.app,
        Method::POST,
        "/invoices/generate",
        &h.owner_cookie,
        Some(&form),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::SEE_OTHER,
        "re-generating the same period is idempotent"
    );
    let after = sc_db::repos::invoices::list_invoices(&h.pool, TenantId(h.tenant), h.shop_id, None)
        .await
        .expect("list invoices");
    assert_eq!(after.len(), 1, "and never creates a second invoice");
    assert_eq!(after[0].total_minor, 450);
    let _ = &h.pool;
}
