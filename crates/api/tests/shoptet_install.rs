//! Live Shoptet OAuth install, CSRF gate and `addon:uninstall` teardown against real Postgres
//! and scripted loopback HTTP servers (CI `integration` job).
//!
//! Run with: `cargo test -p sc-api --test shoptet_install -- --ignored`.
//!
//! The scripted server speaks plain HTTP on loopback, so `SHOPTET_ALLOW_LOOPBACK=1` is set while a
//! test runs. `SHOPTET_*` variables are process-global, so every test holds one lock for its whole
//! body instead of racing the other tests in this binary.

use axum::body::{to_bytes, Body};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use chrono::{Duration, Utc};
use sc_api::auth::hash_token;
use sc_api::config::AppConfig;
use sc_api::{build_router, AppState};
use sc_core::state_machines::{ConnectorInstallEvent, ConnectorInstallState};
use sc_core::{Platform, TenantId};
use sc_db::repos::{connectors, products, shops};
use sc_shoptet::oauth::{self, InstallBinding};
use sc_shoptet::webhooks::{encode_hex_signature, sign_body, SIGNATURE_HEADER};
use sqlx::PgPool;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use tokio::sync::Mutex;
use tower::ServiceExt;

const KEY_HEX: &str = "8f3a1c5d7e9b0a2c4d6f8e0b1c3a5d7f9e1b3c5d7a9f0e2c4b6d8f0a1c3e5b7d";
const WEBHOOK_SECRET: &[u8] = b"shoptet-webhook-test-key";
const ACCESS_TOKEN: &str = "shoptet-access-token-install-secret";
const TEMPLATE: &str = "#TEMPLATE#";

/// Serialises the tests that rewrite `SHOPTET_*`; an async mutex keeps the guard usable across
/// `await` points without blocking a test thread.
fn env_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn encryption_key() -> [u8; 32] {
    sc_db::crypto::parse_key_hex(KEY_HEX).expect("test key")
}

fn unique_suffix() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

struct MockShoptet {
    port: u16,
    hits: Arc<AtomicUsize>,
}

impl MockShoptet {
    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

fn spawn_mock(script: Vec<String>) -> MockShoptet {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("local addr").port();
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    std::thread::spawn(move || loop {
        let Ok((mut stream, _)) = listener.accept() else {
            break;
        };
        let mut buffer = [0u8; 16 * 1024];
        let _ = stream.read(&mut buffer);
        let index = counter.fetch_add(1, Ordering::SeqCst);
        let response = script
            .get(index)
            .cloned()
            .unwrap_or_else(|| json_response(StatusCode::INTERNAL_SERVER_ERROR, "{}"));
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
    });
    MockShoptet { port, hits }
}

fn json_response(status: StatusCode, body: &str) -> String {
    format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        status.as_u16(),
        status.canonical_reason().unwrap_or("Status"),
        body.len()
    )
}

fn retry_after_response(status: StatusCode, retry_after: &str) -> String {
    format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nRetry-After: {retry_after}\r\n\
         Content-Length: 2\r\nConnection: close\r\n\r\n{{}}",
        status.as_u16(),
        status.canonical_reason().unwrap_or("Status")
    )
}

fn token_response() -> String {
    json_response(
        StatusCode::OK,
        &format!(r#"{{"access_token":"{ACCESS_TOKEN}","expires_in":3600}}"#),
    )
}

fn api_token_response() -> String {
    json_response(
        StatusCode::OK,
        r#"{"access_token":"shoptet-api-token-30m","expires_in":1800}"#,
    )
}

/// `POST /api/webhooks/renew-signature-key`, which the callback always calls before registering.
fn signature_key_response() -> String {
    json_response(
        StatusCode::OK,
        r#"{"data":{"signatureKey":"61d1175f54c47dd67df14c17002a17b2"}}"#,
    )
}

fn shop_info_response(eshop_id: &str, domain: &str) -> String {
    json_response(
        StatusCode::OK,
        &format!(
            r##"{{"eshopId":"{eshop_id}","domain":"{domain}","template":"{TEMPLATE}","currency":"CZK","timeZone":"Europe/Prague","languages":["cs"]}}"##
        ),
    )
}

struct Harness {
    app: Router,
    pool: PgPool,
    tenant_id: i64,
    cookie: String,
    other_cookie: String,
    shop_id: i64,
    eshop_id: String,
    oauth_mock: MockShoptet,
}

fn configure_shoptet_env(mock: &MockShoptet) {
    std::env::set_var(sc_db::crypto::ENV_KEY, KEY_HEX);
    std::env::set_var(sc_shoptet::client::LOOPBACK_ENV, "1");
    std::env::set_var("SHOPTET_CLIENT_ID", "shoptet-client-id");
    std::env::set_var("SHOPTET_CLIENT_SECRET", "shoptet-client-secret");
    std::env::set_var("SHOPTET_API_BASE_URL", mock.base_url());
    std::env::set_var("SHOPTET_OAUTH_BASE_URL", mock.base_url());
    std::env::set_var(
        "SHOPTET_REDIRECT_URI",
        format!("{}/connectors/shoptet/callback", mock.base_url()),
    );
}

async fn seed_tenant(pool: &PgPool, suffix: &str, label: &str) -> (i64, i64) {
    let tenant_id: i64 =
        sqlx::query_scalar("INSERT INTO orgs (name, slug) VALUES ($1, $1) RETURNING id")
            .bind(format!("{label}-{suffix}"))
            .fetch_one(pool)
            .await
            .expect("seed org");
    let user_id: i64 = sqlx::query_scalar("INSERT INTO users (email) VALUES ($1) RETURNING id")
        .bind(format!("{label}-{suffix}@example.eu"))
        .fetch_one(pool)
        .await
        .expect("seed user");
    let mut tx = sc_db::begin_tenant_tx(pool, TenantId(tenant_id))
        .await
        .expect("tenant tx");
    sqlx::query(
        "INSERT INTO memberships (tenant_id, user_id, role) VALUES ($1, $2, 'owner') \
         ON CONFLICT (tenant_id, user_id) DO NOTHING",
    )
    .bind(tenant_id)
    .bind(user_id)
    .execute(&mut *tx)
    .await
    .expect("seed membership");
    tx.commit().await.expect("commit membership");
    (tenant_id, user_id)
}

async fn session_cookie(pool: &PgPool, tenant_id: i64, user_id: i64) -> String {
    let token = format!("install-{}", unique_suffix());
    sc_db::repos::auth::create_session(
        pool,
        TenantId(tenant_id),
        user_id,
        &hash_token(&token),
        Utc::now() + Duration::days(1),
    )
    .await
    .expect("create session");
    format!("sc_session={token}")
}

async fn harness(mock: &MockShoptet) -> Harness {
    let suffix = unique_suffix();
    harness_with_eshop(mock, format!("eshop-{suffix}")).await
}

async fn harness_with_eshop(mock: &MockShoptet, eshop_id: String) -> Harness {
    configure_shoptet_env(mock);
    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let pool = sc_db::connect(&database_url, 4).await.expect("connect");
    sc_db::run_migrations(&pool).await.expect("migrations");

    let config = AppConfig::for_tests(
        "127.0.0.1:0",
        database_url,
        sc_analytics::ClickHouseConfig::from_env(),
        std::env::temp_dir()
            .join(format!("sc-api-install-{}", unique_suffix()))
            .to_string_lossy()
            .to_string(),
    );
    let app = build_router(AppState::new(
        pool.clone(),
        config.clickhouse.client(),
        config,
    ));

    let suffix = unique_suffix();
    let (tenant_id, user_id) = seed_tenant(&pool, &suffix, "install").await;
    let (other_tenant_id, other_user_id) = seed_tenant(&pool, &suffix, "install-b").await;
    let cookie = session_cookie(&pool, tenant_id, user_id).await;
    let other_cookie = session_cookie(&pool, other_tenant_id, other_user_id).await;

    let shop_id = shops::create_shop(
        &pool,
        TenantId(tenant_id),
        &shops::NewShop {
            platform: "shoptet".to_string(),
            external_id: eshop_id.clone(),
            time_zone: "Europe/Prague".to_string(),
            currency: "CZK".to_string(),
        },
    )
    .await
    .expect("seed shop");

    let encrypted = sc_db::crypto::encrypt_secret(&encryption_key(), WEBHOOK_SECRET)
        .expect("encrypt webhook key");
    products::upsert_catalog_feed(
        &pool,
        TenantId(tenant_id),
        shop_id,
        "https://shop.example.cz/feed.xml",
        "cs",
        Some(&encrypted),
    )
    .await
    .expect("seed catalog feed");

    // Separate loopback server for the shop's own OAuthServer/getAccessToken exchange so
    // `same_authority(oauth_server, api_base_url)` is never violated and the durable Bearer
    // credential is proven to hit only the shop's OAuth server.
    let oauth_mock = spawn_mock(vec![
        api_token_response(),
        api_token_response(),
        api_token_response(),
        api_token_response(),
    ]);

    Harness {
        app,
        pool,
        tenant_id,
        cookie,
        other_cookie,
        shop_id,
        eshop_id,
        oauth_mock,
    }
}

impl Harness {
    fn tenant(&self) -> TenantId {
        TenantId(self.tenant_id)
    }

    fn sealed_state(&self) -> String {
        oauth::seal_install_state(
            &encryption_key(),
            InstallBinding {
                tenant_id: self.tenant_id,
                shop_id: self.shop_id,
            },
        )
        .expect("seal state")
    }

    fn state_cookie(&self, sealed: &str) -> String {
        format!("{}={sealed}", oauth::CSRF_COOKIE)
    }

    async fn get(&self, uri: &str, cookies: &[&str]) -> (StatusCode, HeaderMap) {
        let request = Request::builder()
            .method("GET")
            .uri(uri)
            .header(header::COOKIE, cookies.join("; "))
            .body(Body::empty())
            .expect("build request");
        self.send(request).await
    }

    /// Starts the real consent flow through the route and returns the sealed state that was set
    /// as the CSRF cookie, which is also what Shoptet echoes back as `state`.
    async fn begin_install(&self) -> String {
        let (status, headers) = self
            .get(
                &format!("/connectors/shoptet/install?shop_id={}", self.shop_id),
                &[&self.cookie],
            )
            .await;
        assert_eq!(
            status,
            StatusCode::SEE_OTHER,
            "the consent redirect is issued"
        );
        let cookie = headers
            .get(header::SET_COOKIE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let sealed = cookie
            .split(';')
            .next()
            .and_then(|pair| pair.split_once('='))
            .filter(|(name, _)| *name == oauth::CSRF_COOKIE)
            .map(|(_, value)| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .expect("the sealed state cookie is set");
        oauth::store_oauth_server_url(
            &self.pool,
            self.tenant(),
            self.shop_id,
            &self.oauth_mock.base_url(),
        )
        .await
        .expect("seed mock OAuth server URL");
        sealed
    }

    async fn callback(&self, sealed: &str) -> (StatusCode, HeaderMap) {
        let cookie = self.state_cookie(sealed);
        self.get(
            &format!("/connectors/shoptet/callback?code=abc&state={sealed}"),
            &[&self.cookie, &cookie],
        )
        .await
    }

    async fn post(&self, uri: &str, headers: &[(&str, &str)], body: Vec<u8>) -> StatusCode {
        let mut builder = Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json");
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let request = builder.body(Body::from(body)).expect("build request");
        self.send(request).await.0
    }

    async fn send(&self, request: Request<Body>) -> (StatusCode, HeaderMap) {
        let response = self
            .app
            .clone()
            .oneshot(request)
            .await
            .expect("router response");
        let status = response.status();
        let headers = response.headers().clone();
        to_bytes(response.into_body(), 256 * 1024)
            .await
            .expect("drain body");
        (status, headers)
    }

    async fn install(&self) -> Option<connectors::ConnectorInstallRow> {
        connectors::get_install(&self.pool, self.tenant(), self.shop_id, Platform::Shoptet)
            .await
            .expect("read install")
    }

    async fn install_count(&self) -> i64 {
        let mut tx = sc_db::begin_tenant_tx(&self.pool, self.tenant())
            .await
            .expect("tenant tx");
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM connector_installs WHERE tenant_id = $1 AND shop_id = $2",
        )
        .bind(self.tenant_id)
        .bind(self.shop_id)
        .fetch_one(&mut *tx)
        .await
        .expect("count installs");
        tx.commit().await.expect("commit count");
        count
    }

    async fn transition_chain(&self) -> Vec<(String, String)> {
        let mut tx = sc_db::begin_tenant_tx(&self.pool, self.tenant())
            .await
            .expect("tenant tx");
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT from_state, to_state FROM state_transitions \
             WHERE tenant_id = $1 AND entity_type = $2 AND entity_id = $3 ORDER BY id",
        )
        .bind(self.tenant_id)
        .bind(connectors::ENTITY_TYPE)
        .bind(format!("{}:shoptet", self.shop_id))
        .fetch_all(&mut *tx)
        .await
        .expect("read transitions");
        tx.commit().await.expect("commit read");
        rows
    }

    async fn outbox_topics(&self) -> Vec<String> {
        let mut tx = sc_db::begin_tenant_tx(&self.pool, self.tenant())
            .await
            .expect("tenant tx");
        let rows: Vec<String> =
            sqlx::query_scalar("SELECT topic FROM outbox WHERE tenant_id = $1 ORDER BY id")
                .bind(self.tenant_id)
                .fetch_all(&mut *tx)
                .await
                .expect("read outbox");
        tx.commit().await.expect("commit read");
        rows
    }

    async fn decrypted_token(&self) -> Option<String> {
        let install = self.install().await?;
        let envelope = install.encrypted_token?;
        let plaintext = sc_db::crypto::decrypt_with_env_key(&envelope).expect("decrypt token");
        Some(String::from_utf8(plaintext).expect("utf8 token"))
    }

    async fn shop_domains(&self) -> Vec<(String, Option<String>)> {
        let mut tx = sc_db::begin_tenant_tx(&self.pool, self.tenant())
            .await
            .expect("tenant tx");
        let rows = sqlx::query_as(
            "SELECT domain, lang FROM shop_domains WHERE tenant_id = $1 AND shop_id = $2",
        )
        .bind(self.tenant_id)
        .bind(self.shop_id)
        .fetch_all(&mut *tx)
        .await
        .expect("read domains");
        tx.commit().await.expect("commit read");
        rows
    }

    async fn seed_active_install(&self) {
        let token = sc_db::crypto::encrypt_with_env_key(ACCESS_TOKEN.as_bytes()).expect("encrypt");
        connectors::upsert_pending_install(
            &self.pool,
            self.tenant(),
            self.shop_id,
            Platform::Shoptet,
        )
        .await
        .expect("pending install");
        connectors::store_encrypted_token_and_transition(
            &self.pool,
            self.tenant(),
            self.shop_id,
            Platform::Shoptet,
            &token,
            Utc::now() + Duration::hours(1),
            "test",
        )
        .await
        .expect("store token");
        for event in [
            ConnectorInstallEvent::StartInitialSync,
            ConnectorInstallEvent::SyncCompleted,
        ] {
            connectors::transition_install_state(
                &self.pool,
                self.tenant(),
                self.shop_id,
                Platform::Shoptet,
                event,
                "test",
                None,
            )
            .await
            .expect("advance install");
        }
    }
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn a_forged_oauth_state_is_rejected_before_any_side_effect() {
    let _guard = env_lock().lock().await;
    let mock = spawn_mock(Vec::new());
    let h = harness(&mock).await;
    let sealed = h.sealed_state();
    let cookie = h.state_cookie(&sealed);

    let (status, _) = h
        .get(
            "/connectors/shoptet/callback?code=abc&state=wrong",
            &[&h.cookie, &cookie],
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(mock.hits(), 0, "no upstream call before the state check");
    assert_eq!(h.install_count().await, 0, "no install row was written");

    let (missing_cookie, _) = h
        .get(
            "/connectors/shoptet/callback?code=abc&state=wrong",
            &[&h.cookie],
        )
        .await;
    assert_eq!(missing_cookie, StatusCode::BAD_REQUEST);

    let (missing_state, _) = h
        .get(
            "/connectors/shoptet/callback?code=abc",
            &[&h.cookie, &cookie],
        )
        .await;
    assert_eq!(missing_state, StatusCode::BAD_REQUEST);

    let (missing_code, _) = h
        .get(
            &format!("/connectors/shoptet/callback?state={sealed}"),
            &[&h.cookie, &cookie],
        )
        .await;
    assert_eq!(missing_code, StatusCode::BAD_REQUEST);

    assert_eq!(mock.hits(), 0);
    assert_eq!(h.install_count().await, 0);

    // A genuine install start followed by a tampered `state` still writes nothing and keeps the
    // row waiting for the real callback.
    let sealed = h.begin_install().await;
    let (tampered, _) = h
        .get(
            &format!("/connectors/shoptet/callback?code=abc&state={sealed}x"),
            &[&h.cookie, &h.state_cookie(&sealed)],
        )
        .await;
    assert_eq!(tampered, StatusCode::BAD_REQUEST);
    assert_eq!(mock.hits(), 0);
    assert_eq!(
        h.install().await.map(|row| row.state),
        Some("pending_auth".to_string())
    );
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn a_happy_path_install_activates_the_connector_and_encrypts_the_token() {
    let _guard = env_lock().lock().await;
    let eshop_id = format!("eshop-{}", unique_suffix());
    let domain = format!("shop-{}.example.cz", unique_suffix());
    let mock = spawn_mock(vec![
        token_response(),
        shop_info_response(&eshop_id, &domain),
        signature_key_response(),
        json_response(StatusCode::OK, "{}"),
    ]);
    let h = harness_with_eshop(&mock, eshop_id).await;
    let sealed = h.begin_install().await;
    assert_eq!(
        h.install().await.map(|row| row.state),
        Some("pending_auth".to_string()),
        "the consent start creates the PendingAuth row"
    );

    let (status, headers) = h.callback(&sealed).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        headers.get(header::LOCATION).and_then(|v| v.to_str().ok()),
        Some("/shops")
    );
    let cleared = headers
        .get(header::SET_COOKIE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(cleared.contains("Max-Age=0"), "{cleared}");
    assert_eq!(
        mock.hits(),
        4,
        "the OAuth token, shop info, signature-key renewal and webhook registration calls were made once each"
    );
    assert_eq!(
        h.oauth_mock.hits(),
        1,
        "the short-lived API token was minted once from the shop's OAuth server"
    );

    let install = h.install().await.expect("install exists");
    assert_eq!(install.state, ConnectorInstallState::Active.as_str());
    assert_eq!(install.state_version, 4);
    assert!(install.token_expires_at.is_some());
    assert_eq!(
        h.decrypted_token().await.as_deref(),
        Some(ACCESS_TOKEN),
        "the column holds an AEAD envelope that decrypts to the access token"
    );
    let raw_envelope = install.encrypted_token.clone().expect("envelope");
    assert!(
        !raw_envelope
            .windows(ACCESS_TOKEN.len())
            .any(|window| window == ACCESS_TOKEN.as_bytes()),
        "the plaintext token is never stored"
    );

    let shop = shops::get_shop(&h.pool, h.tenant(), h.shop_id)
        .await
        .expect("load shop")
        .expect("shop exists");
    assert_eq!(shop.time_zone, "Europe/Prague");
    assert_eq!(shop.currency, "CZK");
    assert!(!shop.kill_switch);

    let template: Option<String> = {
        let mut tx = sc_db::begin_tenant_tx(&h.pool, h.tenant())
            .await
            .expect("tx");
        let row = sqlx::query_scalar("SELECT template FROM shops WHERE tenant_id = $1 AND id = $2")
            .bind(h.tenant_id)
            .bind(h.shop_id)
            .fetch_one(&mut *tx)
            .await
            .expect("read template");
        tx.commit().await.expect("commit");
        row
    };
    assert_eq!(template.as_deref(), Some(TEMPLATE));
    assert_eq!(
        h.shop_domains().await,
        vec![(domain, Some("cs".to_string()))]
    );

    assert_eq!(
        h.transition_chain().await,
        vec![
            ("pending_auth".to_string(), "installed".to_string()),
            ("installed".to_string(), "syncing".to_string()),
            ("syncing".to_string(), "active".to_string()),
        ]
    );
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn a_persistent_rate_limit_degrades_the_install() {
    let _guard = env_lock().lock().await;
    let eshop_id = format!("eshop-{}", unique_suffix());
    let domain = format!("shop-{}.example.cz", unique_suffix());
    let mut script: Vec<String> = vec![token_response(), shop_info_response(&eshop_id, &domain)];
    for _ in 0..=sc_shoptet::client::SHOPTET_MAX_RETRIES {
        script.push(retry_after_response(StatusCode::TOO_MANY_REQUESTS, "0"));
    }
    let mock = spawn_mock(script);
    let h = harness_with_eshop(&mock, eshop_id).await;
    let sealed = h.begin_install().await;

    let (status, headers) = h.callback(&sealed).await;
    assert_eq!(
        status,
        StatusCode::BAD_GATEWAY,
        "a refused webhook registration is an upstream failure"
    );
    let cleared = headers
        .get(header::SET_COOKIE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    assert!(
        cleared.contains("Max-Age=0"),
        "CSRF cookie cleared on failure: {cleared}"
    );
    assert_eq!(
        mock.hits() as u32,
        2 + 1 + sc_shoptet::client::SHOPTET_MAX_RETRIES,
        "one initial attempt plus the documented retry budget"
    );

    let install = h.install().await.expect("install exists");
    assert_eq!(install.state, ConnectorInstallState::Degraded.as_str());
    assert!(install.encrypted_token.is_some());
    assert_eq!(
        h.transition_chain().await.last().cloned(),
        Some(("syncing".to_string(), "degraded".to_string()))
    );
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn the_addon_uninstall_webhook_wipes_the_token_and_stops_the_shop() {
    let _guard = env_lock().lock().await;
    let mock = spawn_mock(Vec::new());
    let h = harness(&mock).await;
    h.seed_active_install().await;
    assert_eq!(
        h.install().await.map(|row| row.state),
        Some("active".to_string())
    );

    let body = serde_json::to_vec(&serde_json::json!({
        "eshopId": h.eshop_id,
        "event": "addon:uninstall",
        "eventInstance": "",
    }))
    .expect("payload");
    let signature = encode_hex_signature(&sign_body(WEBHOOK_SECRET, &body).expect("sign"));

    let status = h
        .post(
            "/v1/webhooks/shoptet",
            &[(SIGNATURE_HEADER, signature.as_str())],
            body.clone(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    let install = h.install().await.expect("install exists");
    assert_eq!(install.state, ConnectorInstallState::Uninstalled.as_str());
    assert!(install.encrypted_token.is_none(), "the token is wiped");
    assert!(install.token_expires_at.is_none());

    let shop = shops::get_shop(&h.pool, h.tenant(), h.shop_id)
        .await
        .expect("load shop")
        .expect("shop exists");
    assert!(shop.kill_switch, "an uninstalled shop must stop serving");

    let topics = h.outbox_topics().await;
    let publish_count_before = topics
        .iter()
        .filter(|topic| *topic == "publishes.v1.requested")
        .count();
    assert_eq!(
        publish_count_before, 1,
        "an immediate publish is requested once: {topics:?}"
    );

    // Duplicate `addon:uninstall` delivery must be an idempotent 200 OK with zero duplicate rows.
    let duplicate_status = h
        .post(
            "/v1/webhooks/shoptet",
            &[(SIGNATURE_HEADER, signature.as_str())],
            body.clone(),
        )
        .await;
    assert_eq!(duplicate_status, StatusCode::OK);
    assert_eq!(
        h.install().await.map(|row| row.state),
        Some(ConnectorInstallState::Uninstalled.as_str().to_string())
    );
    assert_eq!(
        h.outbox_topics()
            .await
            .iter()
            .filter(|topic| *topic == "publishes.v1.requested")
            .count(),
        1,
        "duplicate uninstall webhook must not enqueue a second publish"
    );

    let forged = encode_hex_signature(&sign_body(b"another-key", &body).expect("sign"));
    let rejected = h
        .post(
            "/v1/webhooks/shoptet",
            &[(SIGNATURE_HEADER, forged.as_str())],
            body,
        )
        .await;
    assert_eq!(rejected, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn another_tenant_cannot_start_an_install_for_a_foreign_shop() {
    let _guard = env_lock().lock().await;
    let mock = spawn_mock(Vec::new());
    let h = harness(&mock).await;

    let (status, _) = h
        .get(
            &format!("/connectors/shoptet/install?shop_id={}", h.shop_id),
            &[&h.other_cookie],
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(h.install_count().await, 0, "no row was modified");
    assert_eq!(mock.hits(), 0);

    let (missing, _) = h.get("/connectors/shoptet/install", &[&h.cookie]).await;
    assert_eq!(missing, StatusCode::BAD_REQUEST);

    let (own, headers) = h
        .get(
            &format!("/connectors/shoptet/install?shop_id={}", h.shop_id),
            &[&h.cookie],
        )
        .await;
    assert_eq!(own, StatusCode::SEE_OTHER);
    let location = headers
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(location.contains("/api/oauth/authorize?"), "{location}");
    assert!(
        headers.contains_key(header::SET_COOKIE),
        "the sealed CSRF state is set as a cookie"
    );
    assert_eq!(
        h.install().await.map(|row| row.state),
        Some("pending_auth".to_string())
    );
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn reauthorising_active_and_degraded_installs_succeeds_and_recovers() {
    let _guard = env_lock().lock().await;
    let eshop_id = format!("eshop-{}", unique_suffix());
    let domain = format!("reauth-{}.example.cz", unique_suffix());
    let mock = spawn_mock(vec![
        // Re-auth on Active install
        json_response(
            StatusCode::OK,
            r#"{"access_token":"refreshed-active-token","expires_in":3600}"#,
        ),
        shop_info_response(&eshop_id, &domain),
        signature_key_response(),
        json_response(StatusCode::OK, "{}"),
        // Recovery on Degraded install
        json_response(
            StatusCode::OK,
            r#"{"access_token":"recovered-degraded-token","expires_in":3600}"#,
        ),
        shop_info_response(&eshop_id, &domain),
        signature_key_response(),
        json_response(StatusCode::OK, "{}"),
    ]);
    let h = harness_with_eshop(&mock, eshop_id).await;
    h.seed_active_install().await;

    let sealed_active = h.begin_install().await;
    let (status_active, _) = h.callback(&sealed_active).await;
    assert_eq!(status_active, StatusCode::SEE_OTHER);
    assert_eq!(
        h.install().await.map(|row| row.state),
        Some(ConnectorInstallState::Active.as_str().to_string())
    );
    assert_eq!(
        h.decrypted_token().await.as_deref(),
        Some("refreshed-active-token")
    );

    connectors::transition_install_state(
        &h.pool,
        h.tenant(),
        h.shop_id,
        Platform::Shoptet,
        ConnectorInstallEvent::ApiError,
        "test",
        Some("transient error"),
    )
    .await
    .expect("degrade");
    assert_eq!(
        h.install().await.map(|row| row.state),
        Some(ConnectorInstallState::Degraded.as_str().to_string())
    );

    let sealed_degraded = h.begin_install().await;
    let (status_degraded, _) = h.callback(&sealed_degraded).await;
    assert_eq!(status_degraded, StatusCode::SEE_OTHER);
    assert_eq!(
        h.install().await.map(|row| row.state),
        Some(ConnectorInstallState::Active.as_str().to_string())
    );
    assert_eq!(
        h.decrypted_token().await.as_deref(),
        Some("recovered-degraded-token")
    );
    assert_eq!(
        h.transition_chain().await.last().cloned(),
        Some(("degraded".to_string(), "active".to_string()))
    );
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn callback_rejects_a_mismatched_shoptet_eshop_id() {
    let _guard = env_lock().lock().await;
    let eshop_id = format!("eshop-{}", unique_suffix());
    let foreign_domain = format!("wrong-store-{}.example.cz", unique_suffix());
    let mock = spawn_mock(vec![
        token_response(),
        shop_info_response("some-other-eshop-999", &foreign_domain),
    ]);
    let h = harness_with_eshop(&mock, eshop_id).await;
    let sealed = h.begin_install().await;

    let (status, headers) = h.callback(&sealed).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let cleared = headers
        .get(header::SET_COOKIE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    assert!(cleared.contains("Max-Age=0"), "{cleared}");
    assert_eq!(
        h.install().await.map(|row| row.state),
        Some(ConnectorInstallState::Degraded.as_str().to_string())
    );
    assert!(
        h.shop_domains().await.is_empty(),
        "a mismatched store must never overwrite the shop's domains"
    );
}
