//! Live RBAC and privacy verification of the Bot Shield dashboard (`05c` §5).
//!
//! Run with: `cargo test -p sc-api --test traffic_quality -- --ignored` (CI `integration` job).
//!
//! The two invariants under test are the ones a review cannot see from the handler: a `sponsor`
//! session never reads a shop's traffic composition, and an address submitted by an owner is
//! stored only as a keyed digest.

use axum::body::{to_bytes, Body};
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::Router;
use chrono::{Duration, Utc};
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
    owner_cookie: String,
    viewer_cookie: String,
    editor_cookie: String,
    sponsor_cookie: String,
    shop_id: i64,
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

async fn seed_user(pool: &PgPool, tenant_id: i64, email: &str, role: &str) -> i64 {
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
        "INSERT INTO memberships (tenant_id, user_id, role) VALUES ($1, $2, $3) \
         ON CONFLICT (tenant_id, user_id) DO UPDATE SET role = EXCLUDED.role",
    )
    .bind(tenant_id)
    .bind(user_id)
    .bind(role)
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
            .join(format!("sc-api-tq-{}", uuid::Uuid::new_v4()))
            .to_string_lossy()
            .to_string(),
    );
    let app = build_router(AppState::new(
        pool.clone(),
        config.clickhouse.client(),
        config,
    ));

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let tenant = seed_tenant(&pool, &format!("tq-{suffix}")).await;
    let owner = seed_user(
        &pool,
        tenant,
        &format!("owner-{suffix}@example.eu"),
        "owner",
    )
    .await;
    let viewer = seed_user(
        &pool,
        tenant,
        &format!("viewer-{suffix}@example.eu"),
        "viewer",
    )
    .await;
    let editor = seed_user(
        &pool,
        tenant,
        &format!("editor-{suffix}@example.eu"),
        "editor",
    )
    .await;

    let mut tx = sc_db::begin_tenant_tx(&pool, TenantId(tenant))
        .await
        .expect("tenant tx");
    let shop_id: i64 = sqlx::query_scalar(
        "INSERT INTO shops (tenant_id, platform, external_id, time_zone, currency) \
         VALUES ($1, 'shoptet', $2, 'Europe/Prague', 'CZK') RETURNING id",
    )
    .bind(tenant)
    .bind(format!("eshop-tq-{suffix}"))
    .fetch_one(&mut *tx)
    .await
    .expect("seed shop");
    let sponsor_id: i64 = sqlx::query_scalar(
        "INSERT INTO sponsors (tenant_id, shop_id, name, advertiser_name, payer_name) \
         VALUES ($1, $2, 'Brand', 'Brand s.r.o.', 'Brand s.r.o.') RETURNING id",
    )
    .bind(tenant)
    .bind(shop_id)
    .fetch_one(&mut *tx)
    .await
    .expect("seed sponsor");
    tx.commit().await.expect("commit seed");

    let sponsor_user = sqlx::query_scalar::<_, i64>(
        "INSERT INTO users (email) VALUES ($1) \
         ON CONFLICT (email) DO UPDATE SET email = EXCLUDED.email RETURNING id",
    )
    .bind(format!("sponsor-{suffix}@example.eu"))
    .fetch_one(&pool)
    .await
    .expect("seed sponsor user");
    let mut tx = sc_db::begin_tenant_tx(&pool, TenantId(tenant))
        .await
        .expect("tenant tx");
    sqlx::query(
        "INSERT INTO memberships (tenant_id, user_id, role, sponsor_id) VALUES ($1, $2, 'sponsor', $3) \
         ON CONFLICT (tenant_id, user_id) DO UPDATE SET role = 'sponsor', sponsor_id = $3",
    )
    .bind(tenant)
    .bind(sponsor_user)
    .bind(sponsor_id)
    .execute(&mut *tx)
    .await
    .expect("seed sponsor membership");
    tx.commit().await.expect("commit sponsor membership");

    Harness {
        app,
        owner_cookie: cookie(&pool, tenant, owner, &format!("tq-owner-{suffix}")).await,
        viewer_cookie: cookie(&pool, tenant, viewer, &format!("tq-viewer-{suffix}")).await,
        editor_cookie: cookie(&pool, tenant, editor, &format!("tq-editor-{suffix}")).await,
        sponsor_cookie: cookie(&pool, tenant, sponsor_user, &format!("tq-sponsor-{suffix}")).await,
        pool,
        tenant,
        shop_id,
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

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL/CLICKHOUSE_* set"]
async fn a_sponsor_is_refused_and_merchants_read_the_dashboard() {
    let h = harness().await;

    let (status, _, _) = call(
        &h.app,
        Method::GET,
        "/traffic-quality",
        &h.sponsor_cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a sponsor never reads it");

    for cookie in [&h.owner_cookie, &h.viewer_cookie, &h.editor_cookie] {
        let (status, _, body) = call(&h.app, Method::GET, "/traffic-quality", cookie, None).await;
        assert_eq!(status, StatusCode::OK, "merchant roles read the dashboard");
        assert!(
            body.contains("Bot Shield"),
            "the dashboard renders its heading"
        );
    }

    let (status, _, _) = call(
        &h.app,
        Method::GET,
        "/traffic-quality?days=999",
        &h.owner_cookie,
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "an out-of-range window is refused"
    );
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL/CLICKHOUSE_* set"]
async fn only_owner_and_admin_may_change_the_allow_list_and_no_raw_address_is_stored() {
    let h = harness().await;
    let address = "203.0.113.42";
    let form = format!(
        "shop_id={}&entry_kind=ip_hash&entry={}&label=office",
        h.shop_id, address
    );

    for cookie in [&h.viewer_cookie, &h.editor_cookie, &h.sponsor_cookie] {
        let (status, _, _) = call(
            &h.app,
            Method::POST,
            "/traffic-quality/allowlist",
            cookie,
            Some(&form),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "only owner and admin may widen traffic filters"
        );
    }

    let (status, headers, _) = call(
        &h.app,
        Method::POST,
        "/traffic-quality/allowlist",
        &h.owner_cookie,
        Some(&form),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "an owner adds the entry");
    assert_eq!(
        headers
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok()),
        Some(format!("/traffic-quality?shop_id={}", h.shop_id).as_str())
    );

    let entries = sc_db::repos::traffic_quality::list_allowlist_entries(
        &h.pool,
        TenantId(h.tenant),
        h.shop_id,
    )
    .await
    .expect("list allow-list entries");
    assert_eq!(entries.len(), 1, "the entry is stored once");
    assert_eq!(entries[0].entry_kind, "ip_hash");
    assert_eq!(entries[0].entry_hash.len(), 64);
    assert!(
        !entries[0].entry_hash.contains(address),
        "the raw address is never stored"
    );

    let body: String = sqlx::query_scalar(
        "SELECT COALESCE(string_agg(entry_hash || label, '|'), '') FROM ivt_allowlists \
         WHERE tenant_id = $1",
    )
    .bind(h.tenant)
    .fetch_one(&h.pool)
    .await
    .expect("read the stored rows");
    assert!(
        !body.contains(address),
        "no column of ivt_allowlists may carry a raw address"
    );

    let (status, _, _) = call(
        &h.app,
        Method::POST,
        "/traffic-quality/allowlist",
        &h.owner_cookie,
        Some(&format!(
            "shop_id={}&entry_kind=cidr&entry=10.0.0.0/8",
            h.shop_id
        )),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "an unknown entry kind is refused"
    );

    let (status, _, _) = call(
        &h.app,
        Method::POST,
        &format!("/traffic-quality/allowlist/{}/delete", entries[0].id),
        &h.owner_cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "an owner removes the entry");

    let (status, _, _) = call(
        &h.app,
        Method::POST,
        &format!("/traffic-quality/allowlist/{}/delete", entries[0].id),
        &h.editor_cookie,
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "removal is owner/admin only as well"
    );
}
