//! Handler and router tests for the Advisor and Autopilot dashboard pages (`11a` §5).
//!
//! Two tiers:
//!
//! - **Handler-level tests (no database).** These construct `AppState` with a
//!   `MemoryActionStore` and a lazy, never-connected pool, then call handlers directly. Every
//!   validation and RBAC path that fails *before* the first database call is covered here, so
//!   the `rust` CI job (which has no Postgres) still verifies them.
//! - **Full HTTP round-trips (`#[ignore]`).** These need live Postgres/ClickHouse and run in the
//!   `integration` CI job, covering the paths that read shops or write audit rows.

use axum::extract::{Form, Path, Query, State};
use axum::http::StatusCode;
use chrono::Utc;
use sc_actions::ActionStore;
use sc_api::auth::AuthContext;
use sc_api::config::AppConfig;
use sc_api::routes::autopilot::{
    advisor_ask, advisor_page, approve_execution, autopilot_config, autopilot_page, undo_execution,
    AdvisorAskForm, AutopilotConfigForm, ExecutionForm, ShopQuery,
};
use sc_api::AppState;
use sc_core::TenantId;
use std::sync::Arc;

/// An `AppState` whose action layer is fully in-memory and whose pool never connects. Handlers
/// that fail validation or RBAC before their first query are testable against this state.
fn test_state() -> AppState {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://user:pass@127.0.0.1:1/db")
        .expect("lazy pool");
    let config = AppConfig::for_tests(
        "127.0.0.1:0",
        "postgres://user:pass@127.0.0.1:1/db",
        sc_analytics::ClickHouseConfig::from_env(),
        "/tmp/sc-api-autopilot-ui-test",
    );
    let ch = config.clickhouse.client();
    let cdn_dir = config.cdn_dir.clone();
    let cdn_base_url = config.cdn_base_url.clone().unwrap_or_default();
    let store_actions: Arc<dyn sc_actions::ActionStore> =
        Arc::new(sc_actions::MemoryActionStore::new(Utc::now()));
    let actions = Arc::new(sc_actions::ActionLayer::new(
        store_actions,
        Arc::new(sc_actions::MemoryDomainStore::new()),
        Arc::new(sc_actions::SystemClock),
    ));
    AppState {
        pool,
        ch,
        config: Arc::new(config),
        actions,
        ai: None,
        store: Arc::new(sc_storage::LocalObjectStore::new(cdn_dir, cdn_base_url)),
    }
}

fn ctx(role: &str) -> AuthContext {
    AuthContext::new(1, TenantId(1), role, None)
}

fn sponsor_ctx() -> AuthContext {
    AuthContext::new(1, TenantId(1), "sponsor", Some(41))
}

fn config_form(level: &str, max_daily: &str, budget: &str, currency: &str) -> AutopilotConfigForm {
    AutopilotConfigForm {
        shop_id: Some("1".to_string()),
        autonomy_level: Some(level.to_string()),
        max_daily_medium_changes: Some(max_daily.to_string()),
        monthly_ai_budget_minor: Some(budget.to_string()),
        currency: Some(currency.to_string()),
    }
}

fn execution_form() -> ExecutionForm {
    ExecutionForm {
        shop_id: Some("1".to_string()),
    }
}

fn ask_form(question: &str) -> AdvisorAskForm {
    AdvisorAskForm {
        shop_id: Some("1".to_string()),
        question: Some(question.to_string()),
    }
}

fn no_shop_query() -> Query<ShopQuery> {
    Query(ShopQuery { shop_id: None })
}

// ---------------------------------------------------------------------------
// Mandatory Test Matrix — sponsor RBAC block (handler level, no database)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sponsor_is_forbidden_from_every_advisor_and_autopilot_route() {
    let state = test_state();
    let sponsor = sponsor_ctx();

    let result = advisor_page(State(state.clone()), sponsor.clone(), no_shop_query()).await;
    assert_eq!(
        result.expect_err("sponsor GET /advisor").status,
        StatusCode::FORBIDDEN
    );

    let result = autopilot_page(State(state.clone()), sponsor.clone(), no_shop_query()).await;
    assert_eq!(
        result.expect_err("sponsor GET /autopilot").status,
        StatusCode::FORBIDDEN
    );

    let result = advisor_ask(
        State(state.clone()),
        sponsor.clone(),
        Form(ask_form("why?")),
    )
    .await;
    assert_eq!(
        result.expect_err("sponsor POST /advisor/ask").status,
        StatusCode::FORBIDDEN
    );

    let result = autopilot_config(
        State(state.clone()),
        sponsor.clone(),
        Form(config_form("copilot", "5", "0", "EUR")),
    )
    .await;
    assert_eq!(
        result.expect_err("sponsor POST /autopilot/config").status,
        StatusCode::FORBIDDEN
    );

    let result = approve_execution(
        State(state.clone()),
        sponsor.clone(),
        Path(1),
        Form(execution_form()),
    )
    .await;
    assert_eq!(
        result.expect_err("sponsor approve").status,
        StatusCode::FORBIDDEN
    );

    let result = undo_execution(
        State(state.clone()),
        sponsor.clone(),
        Path(1),
        Form(execution_form()),
    )
    .await;
    assert_eq!(
        result.expect_err("sponsor undo").status,
        StatusCode::FORBIDDEN
    );
}

// ---------------------------------------------------------------------------
// Mandatory Test Matrix — viewer write block (handler level, no database)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn viewer_is_forbidden_from_every_write_route() {
    let state = test_state();
    let viewer = ctx("viewer");

    let result = autopilot_config(
        State(state.clone()),
        viewer.clone(),
        Form(config_form("copilot", "5", "0", "EUR")),
    )
    .await;
    assert_eq!(
        result.expect_err("viewer POST /autopilot/config").status,
        StatusCode::FORBIDDEN
    );

    let result = approve_execution(
        State(state.clone()),
        viewer.clone(),
        Path(1),
        Form(execution_form()),
    )
    .await;
    assert_eq!(
        result.expect_err("viewer approve").status,
        StatusCode::FORBIDDEN
    );

    let result = undo_execution(
        State(state.clone()),
        viewer.clone(),
        Path(1),
        Form(execution_form()),
    )
    .await;
    assert_eq!(
        result.expect_err("viewer undo").status,
        StatusCode::FORBIDDEN
    );
}

// ---------------------------------------------------------------------------
// Mandatory Test Matrix — invalid autonomy level / config values (handler level)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn invalid_autonomy_level_is_a_bad_request() {
    let state = test_state();
    let owner = ctx("owner");

    for level in ["off", "", "ON", "full"] {
        let result = autopilot_config(
            State(state.clone()),
            owner.clone(),
            Form(config_form(level, "5", "0", "EUR")),
        )
        .await;
        assert_eq!(
            result.expect_err(level).status,
            StatusCode::BAD_REQUEST,
            "autonomy_level={level:?} must be rejected with 400"
        );
    }
}

#[tokio::test]
async fn out_of_range_config_values_are_a_bad_request() {
    let state = test_state();
    let owner = ctx("owner");

    let result = autopilot_config(
        State(state.clone()),
        owner.clone(),
        Form(config_form("copilot", "99", "0", "EUR")),
    )
    .await;
    assert_eq!(
        result.expect_err("max_daily=99").status,
        StatusCode::BAD_REQUEST
    );

    let result = autopilot_config(
        State(state.clone()),
        owner.clone(),
        Form(config_form("copilot", "5", "-1", "EUR")),
    )
    .await;
    assert_eq!(
        result.expect_err("negative budget").status,
        StatusCode::BAD_REQUEST
    );

    let result = autopilot_config(
        State(state.clone()),
        owner.clone(),
        Form(config_form("copilot", "5", "0", "EURO")),
    )
    .await;
    assert_eq!(
        result.expect_err("bad currency").status,
        StatusCode::BAD_REQUEST
    );

    let result = autopilot_config(
        State(state.clone()),
        owner.clone(),
        Form(config_form("copilot", "5", "0", "")),
    )
    .await;
    assert_eq!(
        result.expect_err("empty currency").status,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn empty_advisor_question_is_a_bad_request() {
    let state = test_state();
    let owner = ctx("owner");

    let result = advisor_ask(State(state.clone()), owner.clone(), Form(ask_form("   "))).await;
    assert_eq!(
        result.expect_err("empty question").status,
        StatusCode::BAD_REQUEST
    );

    let mut missing = ask_form("why?");
    missing.shop_id = None;
    let result = advisor_ask(State(state.clone()), owner.clone(), Form(missing)).await;
    assert_eq!(
        result.expect_err("missing shop_id").status,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn missing_shop_id_on_write_routes_is_a_bad_request() {
    let state = test_state();
    let owner = ctx("owner");

    let mut form = config_form("copilot", "5", "0", "EUR");
    form.shop_id = None;
    let result = autopilot_config(State(state.clone()), owner.clone(), Form(form)).await;
    assert_eq!(
        result.expect_err("missing shop_id on config").status,
        StatusCode::BAD_REQUEST
    );

    let mut form = execution_form();
    form.shop_id = None;
    let result = approve_execution(State(state.clone()), owner.clone(), Path(1), Form(form)).await;
    assert_eq!(
        result.expect_err("missing shop_id on approve").status,
        StatusCode::BAD_REQUEST
    );
}

// ---------------------------------------------------------------------------
// Full HTTP round-trips — require live Postgres/ClickHouse (integration job)
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL/CLICKHOUSE_* set"]
async fn advisor_and_autopilot_pages_render_for_merchants_and_refuse_sponsors() {
    use axum::body::{to_bytes, Body};
    use axum::http::{header, Method, Request};
    use sc_api::auth::hash_token;
    use sc_api::build_router;
    use tower::ServiceExt;

    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let pool = sc_db::connect(&database_url, 4).await.expect("connect");
    sc_db::run_migrations(&pool).await.expect("migrations");

    let config = AppConfig::for_tests(
        "127.0.0.1:0",
        database_url,
        sc_analytics::ClickHouseConfig::from_env(),
        std::env::temp_dir()
            .join(format!("sc-api-autopilot-{}", uuid::Uuid::new_v4()))
            .to_string_lossy()
            .to_string(),
    );
    let app = build_router(AppState::new(
        pool.clone(),
        config.clickhouse.client(),
        config,
    ));

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let tenant: i64 = sqlx::query_scalar(
        "INSERT INTO orgs (name, slug) VALUES ($1, $1) \
         ON CONFLICT (slug) DO UPDATE SET name = EXCLUDED.name RETURNING id",
    )
    .bind(format!("ap-{suffix}"))
    .fetch_one(&pool)
    .await
    .expect("seed org");

    async fn seed_user(pool: &sqlx::PgPool, tenant: i64, email: &str, role: &str) -> i64 {
        let user_id: i64 = sqlx::query_scalar(
            "INSERT INTO users (email) VALUES ($1) \
             ON CONFLICT (email) DO UPDATE SET email = EXCLUDED.email RETURNING id",
        )
        .bind(email)
        .fetch_one(pool)
        .await
        .expect("seed user");
        let mut tx = sc_db::begin_tenant_tx(pool, TenantId(tenant))
            .await
            .expect("tenant tx");
        sqlx::query(
            "INSERT INTO memberships (tenant_id, user_id, role) VALUES ($1, $2, $3) \
             ON CONFLICT (tenant_id, user_id) DO UPDATE SET role = EXCLUDED.role",
        )
        .bind(tenant)
        .bind(user_id)
        .bind(role)
        .execute(&mut *tx)
        .await
        .expect("seed membership");
        tx.commit().await.expect("commit membership");
        user_id
    }

    async fn cookie(pool: &sqlx::PgPool, tenant: i64, user_id: i64, token: &str) -> String {
        sc_db::repos::auth::create_session(
            pool,
            TenantId(tenant),
            user_id,
            &hash_token(token),
            Utc::now() + chrono::Duration::days(1),
        )
        .await
        .expect("create session");
        format!("sc_session={token}")
    }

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

    let mut tx = sc_db::begin_tenant_tx(&pool, TenantId(tenant))
        .await
        .expect("tenant tx");
    let shop_id: i64 = sqlx::query_scalar(
        "INSERT INTO shops (tenant_id, platform, external_id, time_zone, currency) \
         VALUES ($1, 'shoptet', $2, 'Europe/Prague', 'CZK') RETURNING id",
    )
    .bind(tenant)
    .bind(format!("eshop-ap-{suffix}"))
    .fetch_one(&mut *tx)
    .await
    .expect("seed shop");
    tx.commit().await.expect("commit shop");

    let owner_cookie = cookie(&pool, tenant, owner, &format!("ap-owner-{suffix}")).await;
    let viewer_cookie = cookie(&pool, tenant, viewer, &format!("ap-viewer-{suffix}")).await;

    async fn call(
        app: &axum::Router,
        method: Method,
        uri: &str,
        cookie: &str,
        form: Option<&str>,
    ) -> (StatusCode, axum::http::HeaderMap, String) {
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

    // GET pages render for merchant roles.
    for cookie in [&owner_cookie, &viewer_cookie] {
        let (status, _, body) = call(&app, Method::GET, "/advisor", cookie, None).await;
        assert_eq!(status, StatusCode::OK, "GET /advisor: {body}");
        assert!(body.contains("Grounded Advisor"));

        let (status, _, body) = call(&app, Method::GET, "/autopilot", cookie, None).await;
        assert_eq!(status, StatusCode::OK, "GET /autopilot: {body}");
        assert!(body.contains("Autopilot Control Center"));
    }

    // Degraded advisor: no AI provider is configured in the test deployment.
    let (status, _, body) = call(&app, Method::GET, "/advisor", &owner_cookie, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("not configured"),
        "degraded banner renders without AI"
    );

    let (status, _, body) = call(
        &app,
        Method::POST,
        "/advisor/ask",
        &owner_cookie,
        Some(&format!("shop_id={shop_id}&question=why")),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "POST /advisor/ask degrades cleanly without AI: {body}"
    );

    // Viewer cannot write.
    let (status, _, _) = call(
        &app,
        Method::POST,
        "/autopilot/config",
        &viewer_cookie,
        Some(&format!(
            "shop_id={shop_id}&autonomy_level=copilot&max_daily_medium_changes=5&monthly_ai_budget_minor=0&currency=EUR"
        )),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "viewer cannot save config");

    // Owner saves a valid config.
    let (status, headers, _) = call(
        &app,
        Method::POST,
        "/autopilot/config",
        &owner_cookie,
        Some(&format!(
            "shop_id={shop_id}&autonomy_level=autopilot&max_daily_medium_changes=10&monthly_ai_budget_minor=5000&currency=EUR"
        )),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "owner saves config");
    assert_eq!(
        headers
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok()),
        Some(format!("/autopilot?shop_id={shop_id}").as_str())
    );

    let config = sc_actions::PostgresActionStore::new(pool.clone())
        .autonomy_config(TenantId(tenant), shop_id)
        .await
        .expect("load config");
    assert_eq!(config.level, sc_actions::AutonomyLevel::Autopilot);
    assert_eq!(config.max_daily_medium_changes, 10);
    assert_eq!(config.monthly_ai_budget_minor, 5000);

    // Invalid autonomy level is refused.
    let (status, _, _) = call(
        &app,
        Method::POST,
        "/autopilot/config",
        &owner_cookie,
        Some(&format!(
            "shop_id={shop_id}&autonomy_level=off&max_daily_medium_changes=5&monthly_ai_budget_minor=0&currency=EUR"
        )),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "'off' is never valid");

    // Cross-tenant shop is not found.
    let (status, _, _) = call(
        &app,
        Method::POST,
        "/autopilot/config",
        &owner_cookie,
        Some(
            "shop_id=999999&autonomy_level=copilot&max_daily_medium_changes=5&monthly_ai_budget_minor=0&currency=EUR",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "cross-tenant shop is 404");

    // Approve on a non-awaiting execution is a conflict.
    let (status, _, _) = call(
        &app,
        Method::POST,
        "/autopilot/executions/1/approve",
        &owner_cookie,
        Some(&format!("shop_id={shop_id}")),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "approving a non-existent execution is 409"
    );

    // Undo on a non-undoable execution is a conflict.
    let (status, _, _) = call(
        &app,
        Method::POST,
        "/autopilot/executions/1/undo",
        &owner_cookie,
        Some(&format!("shop_id={shop_id}")),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "undoing a non-existent execution is 409"
    );
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL/CLICKHOUSE_* set"]
async fn zero_shop_tenant_gets_a_helpful_empty_state() {
    use axum::body::{to_bytes, Body};
    use axum::http::{header, Method, Request};
    use sc_api::auth::hash_token;
    use sc_api::build_router;
    use tower::ServiceExt;

    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let pool = sc_db::connect(&database_url, 4).await.expect("connect");
    sc_db::run_migrations(&pool).await.expect("migrations");

    let config = AppConfig::for_tests(
        "127.0.0.1:0",
        database_url,
        sc_analytics::ClickHouseConfig::from_env(),
        std::env::temp_dir()
            .join(format!("sc-api-autopilot-empty-{}", uuid::Uuid::new_v4()))
            .to_string_lossy()
            .to_string(),
    );
    let app = build_router(AppState::new(
        pool.clone(),
        config.clickhouse.client(),
        config,
    ));

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let tenant: i64 = sqlx::query_scalar(
        "INSERT INTO orgs (name, slug) VALUES ($1, $1) \
         ON CONFLICT (slug) DO UPDATE SET name = EXCLUDED.name RETURNING id",
    )
    .bind(format!("ap-empty-{suffix}"))
    .fetch_one(&pool)
    .await
    .expect("seed org");
    let user_id: i64 = sqlx::query_scalar(
        "INSERT INTO users (email) VALUES ($1) \
         ON CONFLICT (email) DO UPDATE SET email = EXCLUDED.email RETURNING id",
    )
    .bind(format!("owner-{suffix}@example.eu"))
    .fetch_one(&pool)
    .await
    .expect("seed user");
    let mut tx = sc_db::begin_tenant_tx(&pool, TenantId(tenant))
        .await
        .expect("tenant tx");
    sqlx::query(
        "INSERT INTO memberships (tenant_id, user_id, role) VALUES ($1, $2, 'owner') \
         ON CONFLICT (tenant_id, user_id) DO NOTHING",
    )
    .bind(tenant)
    .bind(user_id)
    .execute(&mut *tx)
    .await
    .expect("seed membership");
    tx.commit().await.expect("commit membership");

    sc_db::repos::auth::create_session(
        &pool,
        TenantId(tenant),
        user_id,
        &hash_token(&format!("ap-empty-{suffix}")),
        Utc::now() + chrono::Duration::days(1),
    )
    .await
    .expect("create session");
    let cookie = format!("sc_session=ap-empty-{suffix}");

    for path in ["/advisor", "/autopilot"] {
        let request = Request::builder()
            .method(Method::GET)
            .uri(path)
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .expect("build request");
        let response = app.clone().oneshot(request).await.expect("response");
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "{path} renders empty state"
        );
        let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
            .await
            .expect("read body");
        let body = String::from_utf8_lossy(&bytes);
        assert!(
            body.contains("/shops"),
            "{path} empty state points to /shops"
        );
    }
}
