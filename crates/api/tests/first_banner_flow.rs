//! Live guided first-banner flow against real Postgres (CI `integration` job).
//!
//! Run with: `DATABASE_URL=... cargo test -p sc-api --test first_banner_flow -- --ignored`.

use axum::body::{to_bytes, Body};
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::Router;
use chrono::{Duration, Utc};
use sc_api::auth::hash_token;
use sc_api::config::AppConfig;
use sc_api::{build_router, AppState};
use sc_core::state_machines::{CampaignEvent, CreativeEvent, PublishEvent};
use sc_core::TenantId;
use sc_db::repos::first_banner_drafts::{self, FirstBannerDraftRow};
use sc_db::repos::publishes::PublishRow;
use sc_db::repos::{campaigns, creatives, line_items, placements, publishes, shops, sponsors};
use sqlx::PgPool;
use tower::ServiceExt;

const DRAFT_KEY: &str = "first-banner";
const PNG_SIGNATURE: [u8; 8] = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn adler32(bytes: &[u8]) -> u32 {
    let mut low: u32 = 1;
    let mut high: u32 = 0;
    for byte in bytes {
        low = (low + u32::from(*byte)) % 65_521;
        high = (high + low) % 65_521;
    }
    (high << 16) | low
}

fn push_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc_input = Vec::with_capacity(kind.len() + data.len());
    crc_input.extend_from_slice(kind);
    crc_input.extend_from_slice(data);
    out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
}

fn zlib_stored(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + raw.len() / 65_535 * 5 + 16);
    out.extend_from_slice(&[0x78, 0x01]);
    let mut blocks = raw.chunks(65_535).peekable();
    while let Some(block) = blocks.next() {
        out.push(u8::from(blocks.peek().is_none()));
        let length = block.len() as u16;
        out.extend_from_slice(&length.to_le_bytes());
        out.extend_from_slice(&(!length).to_le_bytes());
        out.extend_from_slice(block);
    }
    out.extend_from_slice(&adler32(raw).to_be_bytes());
    out
}

/// A real RGB PNG generated at test time, so the upload pipeline decodes actual pixels.
fn png_banner(width: u32, height: u32) -> Vec<u8> {
    let mut raw = Vec::with_capacity((height * (1 + width * 3)) as usize);
    for y in 0..height {
        raw.push(0);
        for x in 0..width {
            let inside = (height / 3..2 * height / 3).contains(&y)
                && (width / 3..2 * width / 3).contains(&x);
            let value: u8 = if inside { 240 } else { 32 };
            raw.extend_from_slice(&[value, value, value]);
        }
    }
    let mut bytes = Vec::from(PNG_SIGNATURE);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    push_chunk(&mut bytes, b"IHDR", &ihdr);
    push_chunk(&mut bytes, b"IDAT", &zlib_stored(&raw));
    push_chunk(&mut bytes, b"IEND", &[]);
    bytes
}

type Fields = Vec<(&'static str, String)>;

fn base_fields(shop_id: i64) -> Fields {
    vec![
        ("shop_id", shop_id.to_string()),
        ("draft_key", DRAFT_KEY.to_string()),
        ("campaign_name", "Spring launch".to_string()),
        ("sponsor_id", String::new()),
        ("sponsor_name", "Acme Media".to_string()),
        ("placement_preset", "hero_carousel".to_string()),
        ("placement_id", String::new()),
        ("focal_x", "0.5".to_string()),
        ("focal_y", "0.5".to_string()),
        ("flight_start_local", "2027-01-10T00:00".to_string()),
        ("flight_end_local", "2027-02-10T00:00".to_string()),
        ("cpm_display", "150.00".to_string()),
        ("budget_display", "50000.00".to_string()),
        ("href", "https://example.cz/jaro".to_string()),
        ("alt_text", "Jarni banner".to_string()),
    ]
}

fn with(mut fields: Fields, name: &'static str, value: impl Into<String>) -> Fields {
    fields.retain(|(key, _)| *key != name);
    fields.push((name, value.into()));
    fields
}

fn draft_body(fields: &Fields, image: Option<&[u8]>) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend_from_slice(
            format!("--B\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")
                .as_bytes(),
        );
    }
    if let Some(bytes) = image {
        body.extend_from_slice(
            b"--B\r\nContent-Disposition: form-data; name=\"image\"; filename=\"banner.png\"\r\n\
              Content-Type: image/png\r\n\r\n",
        );
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(b"--B--\r\n");
    body
}

struct Harness {
    app: Router,
    pool: PgPool,
    cookie_a: String,
    cookie_b: String,
    tenant_a: i64,
    tenant_b: i64,
}

async fn seed_tenant(pool: &PgPool, slug: &str, email: &str) -> (i64, i64) {
    let tenant_id: i64 = sqlx::query_scalar(
        "INSERT INTO orgs (name, slug) VALUES ($1, $1) \
         ON CONFLICT (slug) DO UPDATE SET name = EXCLUDED.name RETURNING id",
    )
    .bind(slug)
    .fetch_one(pool)
    .await
    .expect("seed org");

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

async fn session_cookie(pool: &PgPool, tenant_id: i64, user_id: i64, token: &str) -> String {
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
            .join(format!("sc-api-first-banner-{}", uuid::Uuid::new_v4()))
            .to_string_lossy()
            .to_string(),
    );
    let app = build_router(AppState::new(
        pool.clone(),
        config.clickhouse.client(),
        config,
    ));

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let (tenant_a, user_a) = seed_tenant(
        &pool,
        &format!("fb-a-{suffix}"),
        &format!("fb-a-{suffix}@example.com"),
    )
    .await;
    let (tenant_b, user_b) = seed_tenant(
        &pool,
        &format!("fb-b-{suffix}"),
        &format!("fb-b-{suffix}@example.com"),
    )
    .await;
    let cookie_a = session_cookie(&pool, tenant_a, user_a, &format!("token-fb-a-{suffix}")).await;
    let cookie_b = session_cookie(&pool, tenant_b, user_b, &format!("token-fb-b-{suffix}")).await;

    Harness {
        app,
        pool,
        cookie_a,
        cookie_b,
        tenant_a,
        tenant_b,
    }
}

async fn seed_member(pool: &PgPool, tenant_id: i64, role: &str, sponsor_id: Option<i64>) -> String {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let user_id: i64 = sqlx::query_scalar("INSERT INTO users (email) VALUES ($1) RETURNING id")
        .bind(format!("{role}-{suffix}@example.com"))
        .fetch_one(pool)
        .await
        .expect("seed member user");
    let mut tx = sc_db::begin_tenant_tx(pool, TenantId(tenant_id))
        .await
        .expect("tenant tx");
    sqlx::query(
        "INSERT INTO memberships (tenant_id, user_id, role, sponsor_id) VALUES ($1, $2, $3, $4)",
    )
    .bind(tenant_id)
    .bind(user_id)
    .bind(role)
    .bind(sponsor_id)
    .execute(&mut *tx)
    .await
    .expect("seed membership");
    tx.commit().await.expect("commit membership");
    session_cookie(pool, tenant_id, user_id, &format!("token-{role}-{suffix}")).await
}

async fn create_shop_for(pool: &PgPool, tenant: i64, label: &str) -> i64 {
    shops::create_shop(
        pool,
        TenantId(tenant),
        &shops::NewShop {
            platform: "shoptet".to_string(),
            external_id: format!("{label}-{}", uuid::Uuid::new_v4().simple()),
            time_zone: "Europe/Prague".to_string(),
            currency: "CZK".to_string(),
        },
    )
    .await
    .expect("create shop")
}

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, HeaderMap, String) {
    let response = app.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("read body");
    (status, headers, String::from_utf8_lossy(&bytes).to_string())
}

async fn call(app: &Router, uri: &str, cookie: &str) -> (StatusCode, HeaderMap, String) {
    let request = Request::builder()
        .method(Method::GET)
        .uri(uri)
        .header(header::COOKIE, cookie)
        .body(Body::empty())
        .expect("build request");
    send(app, request).await
}

async fn post_draft(
    app: &Router,
    cookie: &str,
    fields: &Fields,
    image: Option<&[u8]>,
) -> (StatusCode, HeaderMap, String) {
    let request = Request::builder()
        .method(Method::POST)
        .uri("/first-banner")
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "multipart/form-data; boundary=B")
        .body(Body::from(draft_body(fields, image)))
        .expect("build request");
    send(app, request).await
}

async fn draft_row(pool: &PgPool, tenant: i64, shop_id: i64) -> Option<FirstBannerDraftRow> {
    first_banner_drafts::get_first_banner_draft(pool, TenantId(tenant), shop_id, DRAFT_KEY)
        .await
        .expect("load draft")
}

/// Tenant-wide row counts for everything a draft creates, in the order placements, sponsors,
/// campaigns, line items, creatives.
async fn counts(pool: &PgPool, tenant: i64) -> [i64; 5] {
    let mut tx = sc_db::begin_tenant_tx(pool, TenantId(tenant))
        .await
        .expect("tenant tx");
    let placements: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM placements WHERE tenant_id = $1")
            .bind(tenant)
            .fetch_one(&mut *tx)
            .await
            .expect("count placements");
    let sponsors: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sponsors WHERE tenant_id = $1")
        .bind(tenant)
        .fetch_one(&mut *tx)
        .await
        .expect("count sponsors");
    let campaigns: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM campaigns WHERE tenant_id = $1")
        .bind(tenant)
        .fetch_one(&mut *tx)
        .await
        .expect("count campaigns");
    let line_items: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM line_items WHERE tenant_id = $1")
            .bind(tenant)
            .fetch_one(&mut *tx)
            .await
            .expect("count line items");
    let creatives: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM creatives WHERE tenant_id = $1")
        .bind(tenant)
        .fetch_one(&mut *tx)
        .await
        .expect("count creatives");
    tx.commit().await.expect("commit counts");
    [placements, sponsors, campaigns, line_items, creatives]
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn happy_path_resumes_and_duplicate_submits_create_nothing_new() {
    let h = harness().await;
    let shop_id = create_shop_for(&h.pool, h.tenant_a, "first-banner-happy").await;
    let fields = base_fields(shop_id);
    let image = png_banner(600, 600);

    let (status, headers, _) = post_draft(&h.app, &h.cookie_a, &fields, Some(&image)).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let location = headers[header::LOCATION].to_str().expect("location");
    assert!(
        location.contains("saved=1"),
        "unexpected redirect {location}"
    );

    let first = draft_row(&h.pool, h.tenant_a, shop_id)
        .await
        .expect("draft saved");
    assert_eq!(first.status, "ready_to_publish");
    assert!(first.placement_id.is_some());
    assert!(first.campaign_id.is_some());
    assert!(first.line_item_id.is_some());
    assert!(first.creative_id.is_some());
    assert!(!first.desktop_url.is_empty());
    let after_first = counts(&h.pool, h.tenant_a).await;
    assert_eq!(after_first, [1, 1, 1, 1, 1]);

    let (a, b) = tokio::join!(
        post_draft(&h.app, &h.cookie_a, &fields, Some(&image)),
        post_draft(&h.app, &h.cookie_a, &fields, Some(&image)),
    );
    assert_eq!(a.0, StatusCode::SEE_OTHER, "first duplicate submit");
    assert_eq!(b.0, StatusCode::SEE_OTHER, "second duplicate submit");
    assert_eq!(counts(&h.pool, h.tenant_a).await, after_first);
    let duplicated = draft_row(&h.pool, h.tenant_a, shop_id)
        .await
        .expect("draft still present");
    assert_eq!(duplicated.id, first.id);
    assert_eq!(duplicated.placement_id, first.placement_id);
    assert_eq!(duplicated.sponsor_id, first.sponsor_id);
    assert_eq!(duplicated.campaign_id, first.campaign_id);
    assert_eq!(duplicated.line_item_id, first.line_item_id);
    assert_eq!(duplicated.creative_id, first.creative_id);

    let page = format!("/first-banner?shop_id={shop_id}&draft_key={DRAFT_KEY}");
    let (status, _, body) = call(&h.app, &page, &h.cookie_a).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Spring launch"), "campaign name prefilled");
    assert!(body.contains("Acme Media"), "sponsor name prefilled");
    assert!(body.contains("https://example.cz/jaro"), "href prefilled");
    assert!(body.contains("Ready to publish"), "ready badge shown");
    assert!(body.contains(&first.desktop_url), "desktop preview shown");

    let resumed_fields = with(fields.clone(), "campaign_name", "Spring launch v2");
    let (status, _, _) = post_draft(&h.app, &h.cookie_a, &resumed_fields, None).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "resume without re-upload");
    assert_eq!(counts(&h.pool, h.tenant_a).await, after_first);
    let resumed = draft_row(&h.pool, h.tenant_a, shop_id)
        .await
        .expect("draft resumed");
    assert_eq!(resumed.id, first.id);
    assert_eq!(resumed.campaign_name, "Spring launch v2");
    assert_eq!(resumed.status, "ready_to_publish");
    assert_eq!(resumed.desktop_url, first.desktop_url, "image kept");
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn failed_upload_leaves_resumable_draft() {
    let h = harness().await;
    let shop_id = create_shop_for(&h.pool, h.tenant_a, "first-banner-upload").await;
    let fields = base_fields(shop_id);

    let (status, _, body) =
        post_draft(&h.app, &h.cookie_a, &fields, Some(b"definitely not a png")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        body.contains("href=\"#f-image\""),
        "image field error shown"
    );

    let draft = draft_row(&h.pool, h.tenant_a, shop_id)
        .await
        .expect("draft row kept after failed upload");
    assert_eq!(draft.status, "draft");
    assert!(draft.desktop_url.is_empty());
    assert_eq!(draft.campaign_name, "Spring launch");

    let page = format!("/first-banner?shop_id={shop_id}&draft_key={DRAFT_KEY}");
    let (status, _, body) = call(&h.app, &page, &h.cookie_a).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("Spring launch"),
        "draft resumes after failure"
    );
    assert!(body.contains("Draft: finish"), "draft badge shown");

    let image = png_banner(600, 600);
    let (status, _, _) = post_draft(&h.app, &h.cookie_a, &fields, Some(&image)).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "retry with a valid image");
    let ready = draft_row(&h.pool, h.tenant_a, shop_id)
        .await
        .expect("draft ready");
    assert_eq!(ready.id, draft.id);
    assert_eq!(ready.status, "ready_to_publish");
    assert_eq!(counts(&h.pool, h.tenant_a).await, [1, 1, 1, 1, 1]);
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn invalid_submissions_return_422_and_persist_nothing() {
    let h = harness().await;
    let shop_id = create_shop_for(&h.pool, h.tenant_a, "first-banner-invalid").await;
    let other_shop = create_shop_for(&h.pool, h.tenant_a, "first-banner-other").await;
    let other_placement = placements::create_placement(
        &h.pool,
        TenantId(h.tenant_a),
        &placements::NewPlacement {
            shop_id: other_shop,
            format: "strip".to_string(),
            page_types: serde_json::json!(["home"]),
            anchor: serde_json::json!({ "preset": "shoptet.step.home.top" }),
            rules: serde_json::json!({}),
        },
    )
    .await
    .expect("create other-shop placement");
    let other_sponsor = sponsors::create_sponsor(
        &h.pool,
        TenantId(h.tenant_a),
        &sponsors::NewSponsor {
            shop_id: other_shop,
            name: "Other sponsor".to_string(),
            advertiser_name: "Other sponsor".to_string(),
            payer_name: "Other sponsor".to_string(),
        },
    )
    .await
    .expect("create other-shop sponsor");
    let before = counts(&h.pool, h.tenant_a).await;
    let image = png_banner(600, 600);
    let base = base_fields(shop_id);

    let cases: Vec<(&str, Fields, &str)> = vec![
        (
            "http href",
            with(base.clone(), "href", "http://example.cz"),
            "href",
        ),
        (
            "javascript href",
            with(base.clone(), "href", "javascript:alert(1)"),
            "href",
        ),
        (
            "zero cpm",
            with(base.clone(), "cpm_display", "0"),
            "cpm_display",
        ),
        (
            "negative cpm",
            with(base.clone(), "cpm_display", "-5"),
            "cpm_display",
        ),
        (
            "zero budget",
            with(base.clone(), "budget_display", "0"),
            "budget_display",
        ),
        (
            "negative budget",
            with(base.clone(), "budget_display", "-1"),
            "budget_display",
        ),
        (
            "reversed flight",
            with(
                with(base.clone(), "flight_start_local", "2027-03-01T00:00"),
                "flight_end_local",
                "2027-02-01T00:00",
            ),
            "flight_end_local",
        ),
        (
            "malformed flight",
            with(base.clone(), "flight_start_local", "10.01.2027"),
            "flight_start_local",
        ),
        (
            "preset without opt-in",
            with(base.clone(), "placement_preset", "strip"),
            "advanced_override",
        ),
        (
            "focal without opt-in",
            with(base.clone(), "focal_x", "0.3"),
            "advanced_override",
        ),
        (
            "other-shop placement",
            with(
                with(base.clone(), "placement_id", other_placement.to_string()),
                "advanced_override",
                "1",
            ),
            "placement_id",
        ),
        (
            "other-shop sponsor",
            with(base.clone(), "sponsor_id", other_sponsor.to_string()),
            "sponsor_id",
        ),
        (
            "sponsor without name",
            with(base.clone(), "sponsor_name", ""),
            "sponsor_name",
        ),
        (
            "blank alt text",
            with(base.clone(), "alt_text", ""),
            "alt_text",
        ),
        (
            "blank campaign name",
            with(base.clone(), "campaign_name", "  "),
            "campaign_name",
        ),
    ];

    for (label, fields, field) in cases {
        let (status, _, body) = post_draft(&h.app, &h.cookie_a, &fields, Some(&image)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{label}");
        assert!(
            body.contains(&format!("href=\"#f-{field}\"")),
            "{label}: expected a field error for {field}"
        );
    }

    assert_eq!(counts(&h.pool, h.tenant_a).await, before, "no rows written");
    assert!(draft_row(&h.pool, h.tenant_a, shop_id).await.is_none());
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn roles_and_tenants_cannot_cross_the_draft_boundary() {
    let h = harness().await;
    let shop_a = create_shop_for(&h.pool, h.tenant_a, "first-banner-roles").await;
    let sponsor_a = sponsors::create_sponsor(
        &h.pool,
        TenantId(h.tenant_a),
        &sponsors::NewSponsor {
            shop_id: shop_a,
            name: "Sponsor A".to_string(),
            advertiser_name: "Sponsor A".to_string(),
            payer_name: "Sponsor A".to_string(),
        },
    )
    .await
    .expect("create sponsor");
    let sponsor_cookie = seed_member(&h.pool, h.tenant_a, "sponsor", Some(sponsor_a)).await;
    let viewer_cookie = seed_member(&h.pool, h.tenant_a, "viewer", None).await;

    let image = png_banner(600, 600);
    let fields = base_fields(shop_a);
    let (status, _, _) = post_draft(&h.app, &h.cookie_a, &fields, Some(&image)).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "owner saves the draft");
    let saved = draft_row(&h.pool, h.tenant_a, shop_a)
        .await
        .expect("draft saved");
    let before = counts(&h.pool, h.tenant_a).await;
    let page = format!("/first-banner?shop_id={shop_a}&draft_key={DRAFT_KEY}");

    let (status, _, _) = call(&h.app, &page, &sponsor_cookie).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "sponsor cannot open the page"
    );
    let (status, _, _) = post_draft(&h.app, &sponsor_cookie, &fields, Some(&image)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "sponsor cannot save");

    let (status, _, body) = call(&h.app, &page, &viewer_cookie).await;
    assert_eq!(status, StatusCode::OK, "viewer can read the draft");
    assert!(
        body.contains("cannot change it"),
        "viewer sees read-only notice"
    );
    let (status, _, _) = post_draft(&h.app, &viewer_cookie, &fields, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "viewer cannot save");

    let shop_b = create_shop_for(&h.pool, h.tenant_b, "first-banner-tenant-b").await;
    let foreign_page = format!("/first-banner?shop_id={shop_a}&draft_key={DRAFT_KEY}");
    let (status, _, _) = call(&h.app, &foreign_page, &h.cookie_b).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "tenant B cannot open A's shop"
    );
    let (status, _, _) = post_draft(&h.app, &h.cookie_b, &fields, Some(&image)).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "tenant B cannot save into A's shop"
    );

    let custom_placement_a = placements::create_placement(
        &h.pool,
        TenantId(h.tenant_a),
        &placements::NewPlacement {
            shop_id: shop_a,
            format: "strip".to_string(),
            page_types: serde_json::json!(["home"]),
            anchor: serde_json::json!({ "preset": "shoptet.step.home.top" }),
            rules: serde_json::json!({}),
        },
    )
    .await
    .expect("create tenant A placement");
    let b_with_a_placement = with(
        with(
            base_fields(shop_b),
            "placement_id",
            custom_placement_a.to_string(),
        ),
        "advanced_override",
        "1",
    );
    let (status, _, body) =
        post_draft(&h.app, &h.cookie_b, &b_with_a_placement, Some(&image)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("href=\"#f-placement_id\""));

    let b_with_a_sponsor = with(base_fields(shop_b), "sponsor_id", sponsor_a.to_string());
    let (status, _, body) = post_draft(&h.app, &h.cookie_b, &b_with_a_sponsor, Some(&image)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("href=\"#f-sponsor_id\""));

    assert_eq!(counts(&h.pool, h.tenant_a).await[0], before[0] + 1);
    assert_eq!(counts(&h.pool, h.tenant_a).await[1..], before[1..]);
    assert_eq!(counts(&h.pool, h.tenant_b).await, [0, 0, 0, 0, 0]);
    assert!(draft_row(&h.pool, h.tenant_b, shop_b).await.is_none());

    let unchanged = draft_row(&h.pool, h.tenant_a, shop_a)
        .await
        .expect("tenant A draft still present");
    assert_eq!(unchanged.id, saved.id);
    assert_eq!(unchanged.campaign_id, saved.campaign_id);
    assert_eq!(unchanged.status, "ready_to_publish");
}

const PUBLISH: &str = "/first-banner/publish";
const PAUSE: &str = "/first-banner/pause";
const ROLLBACK: &str = "/first-banner/rollback";

async fn post_action(
    app: &Router,
    uri: &str,
    cookie: &str,
    shop_id: i64,
) -> (StatusCode, HeaderMap, String) {
    let request = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(format!(
            "shop_id={shop_id}&draft_key={DRAFT_KEY}"
        )))
        .expect("build request");
    send(app, request).await
}

async fn saved_ready_draft(h: &Harness, label: &str) -> (i64, FirstBannerDraftRow) {
    let shop_id = create_shop_for(&h.pool, h.tenant_a, label).await;
    let image = png_banner(600, 600);
    let (status, _, _) = post_draft(&h.app, &h.cookie_a, &base_fields(shop_id), Some(&image)).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "draft saved");
    let draft = draft_row(&h.pool, h.tenant_a, shop_id)
        .await
        .expect("draft row");
    (shop_id, draft)
}

/// A live House campaign with an approved creative on the placement, so the readiness check finds
/// the fallback the compile rule needs.
async fn seed_house_fallback(pool: &PgPool, tenant: i64, shop_id: i64, placement_id: i64) {
    let tenant_id = TenantId(tenant);
    let campaign_id = campaigns::create_campaign(
        pool,
        tenant_id,
        &campaigns::NewCampaign {
            shop_id,
            sponsor_id: None,
            name: "House fallback".to_string(),
            kind: "house".to_string(),
            pricing_model: "flat".to_string(),
            budget_minor: 0,
            unit_rate_minor: 0,
            currency: "CZK".to_string(),
            overall_goal: Some(1_000),
            daily_goal: None,
            paced: true,
        },
    )
    .await
    .expect("create house campaign");
    for event in [CampaignEvent::Submit, CampaignEvent::ChecksPassedNow] {
        campaigns::transition_campaign_state(pool, tenant_id, campaign_id, event, "test")
            .await
            .expect("house campaign transition");
    }
    let line_item_id = line_items::create_line_item(
        pool,
        tenant_id,
        &line_items::NewLineItem {
            campaign_id,
            placement_id,
            tier: 2,
            weight: 100,
            targeting: serde_json::json!({}),
            frequency_cap: None,
            uses_visitor_data: false,
        },
    )
    .await
    .expect("create house line item");
    let creative_id = creatives::create_creative(
        pool,
        tenant_id,
        &creatives::NewCreative {
            line_item_id,
            kind: "banner_image".to_string(),
            content_hash: uuid::Uuid::new_v4().simple().to_string(),
            asset_urls: serde_json::json!({ "desktop": "/media/house", "mobile": "/media/house" }),
            href: Some("/kategorie/psi/".to_string()),
            alt_text: "House banner".to_string(),
        },
    )
    .await
    .expect("create house creative");
    for event in [
        CreativeEvent::StartProcessing,
        CreativeEvent::ChecksPassed,
        CreativeEvent::Approve,
    ] {
        creatives::transition_creative_state(pool, tenant_id, creative_id, event, "test")
            .await
            .expect("house creative transition");
    }
}

async fn publishes_for(pool: &PgPool, tenant: i64, shop_id: i64) -> Vec<PublishRow> {
    publishes::list_publishes(pool, TenantId(tenant), shop_id)
        .await
        .expect("list publishes")
}

async fn campaign_state_of(pool: &PgPool, tenant: i64, campaign_id: i64) -> String {
    campaigns::get_campaign(pool, TenantId(tenant), campaign_id)
        .await
        .expect("load campaign")
        .expect("campaign exists")
        .state
}

async fn creative_state_of(pool: &PgPool, tenant: i64, creative_id: i64) -> String {
    let mut tx = sc_db::begin_tenant_tx(pool, TenantId(tenant))
        .await
        .expect("tenant tx");
    let state: String =
        sqlx::query_scalar("SELECT state FROM creatives WHERE tenant_id = $1 AND id = $2")
            .bind(tenant)
            .bind(creative_id)
            .fetch_one(&mut *tx)
            .await
            .expect("load creative state");
    tx.commit().await.expect("commit creative state");
    state
}

async fn set_kill_switch(pool: &PgPool, tenant: i64, shop_id: i64) {
    let mut tx = sc_db::begin_tenant_tx(pool, TenantId(tenant))
        .await
        .expect("tenant tx");
    sqlx::query("UPDATE shops SET kill_switch = TRUE WHERE tenant_id = $1 AND id = $2")
        .bind(tenant)
        .bind(shop_id)
        .execute(&mut *tx)
        .await
        .expect("enable kill switch");
    tx.commit().await.expect("commit kill switch");
}

async fn mark_live(pool: &PgPool, tenant: i64, publish_id: i64) {
    for event in [
        PublishEvent::StartCompile,
        PublishEvent::Compiled,
        PublishEvent::AllTargetsAcked,
    ] {
        publishes::transition_publish_state(pool, TenantId(tenant), publish_id, event, "test")
            .await
            .expect("publish transition");
    }
}

fn location(headers: &HeaderMap) -> String {
    headers[header::LOCATION]
        .to_str()
        .expect("location")
        .to_string()
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn publish_without_a_house_fallback_is_refused_and_writes_nothing() {
    let h = harness().await;
    let (shop_id, draft) = saved_ready_draft(&h, "first-banner-no-fallback").await;
    let campaign_id = draft.campaign_id.expect("campaign");
    let creative_id = draft.creative_id.expect("creative");
    let creative_before = creative_state_of(&h.pool, h.tenant_a, creative_id).await;
    let counts_before = counts(&h.pool, h.tenant_a).await;

    let (status, _, body) = post_action(&h.app, PUBLISH, &h.cookie_a, shop_id).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        body.contains("House fallback"),
        "fallback requirement listed"
    );
    assert!(body.contains("Publishing did not start"), "refusal shown");

    assert!(publishes_for(&h.pool, h.tenant_a, shop_id).await.is_empty());
    assert_eq!(counts(&h.pool, h.tenant_a).await, counts_before);
    assert_eq!(
        campaign_state_of(&h.pool, h.tenant_a, campaign_id).await,
        "draft"
    );
    assert_eq!(
        creative_state_of(&h.pool, h.tenant_a, creative_id).await,
        creative_before
    );
    let after = draft_row(&h.pool, h.tenant_a, shop_id)
        .await
        .expect("draft");
    assert_eq!(after.status, "ready_to_publish");
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn kill_switch_refuses_publish_with_422() {
    let h = harness().await;
    let (shop_id, draft) = saved_ready_draft(&h, "first-banner-kill-switch").await;
    seed_house_fallback(
        &h.pool,
        h.tenant_a,
        shop_id,
        draft.placement_id.expect("placement"),
    )
    .await;
    set_kill_switch(&h.pool, h.tenant_a, shop_id).await;

    let (status, _, body) = post_action(&h.app, PUBLISH, &h.cookie_a, shop_id).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("kill switch"), "kill switch explained");
    assert!(publishes_for(&h.pool, h.tenant_a, shop_id).await.is_empty());
    assert_eq!(
        campaign_state_of(&h.pool, h.tenant_a, draft.campaign_id.expect("campaign")).await,
        "draft"
    );
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn publish_is_idempotent_while_in_flight_and_links_the_storefront_preview() {
    let h = harness().await;
    let (shop_id, draft) = saved_ready_draft(&h, "first-banner-publish").await;
    seed_house_fallback(
        &h.pool,
        h.tenant_a,
        shop_id,
        draft.placement_id.expect("placement"),
    )
    .await;
    shops::add_shop_domain(
        &h.pool,
        TenantId(h.tenant_a),
        shop_id,
        "shop.example.cz",
        Some("cs"),
    )
    .await
    .expect("add shop domain");

    let (status, headers, _) = post_action(&h.app, PUBLISH, &h.cookie_a, shop_id).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(location(&headers).contains("published=1"));

    let rows = publishes_for(&h.pool, h.tenant_a, shop_id).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].version, 1);
    assert_eq!(rows[0].state, "requested");
    let campaign_id = draft.campaign_id.expect("campaign");
    let creative_id = draft.creative_id.expect("creative");
    assert_eq!(
        campaign_state_of(&h.pool, h.tenant_a, campaign_id).await,
        "live"
    );
    assert_eq!(
        creative_state_of(&h.pool, h.tenant_a, creative_id).await,
        "approved"
    );

    let (status, _, _) = post_action(&h.app, PUBLISH, &h.cookie_a, shop_id).await;
    assert_eq!(
        status,
        StatusCode::SEE_OTHER,
        "a double click is not an error"
    );
    assert_eq!(
        publishes_for(&h.pool, h.tenant_a, shop_id).await.len(),
        1,
        "no second version while the first is in flight"
    );

    let page = format!("/first-banner?shop_id={shop_id}&draft_key={DRAFT_KEY}&published=1");
    let (status, _, body) = call(&h.app, &page, &h.cookie_a).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Publish requested"), "publish notice shown");
    assert!(body.contains("Queued for publish (v1)"), "status shown");
    assert!(body.contains("sc_preview=1"), "preview link shown");
    assert!(
        body.contains("https://shop.example.cz/"),
        "https preview host"
    );
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn failed_publish_retries_with_the_next_monotonic_version() {
    let h = harness().await;
    let (shop_id, draft) = saved_ready_draft(&h, "first-banner-retry").await;
    seed_house_fallback(
        &h.pool,
        h.tenant_a,
        shop_id,
        draft.placement_id.expect("placement"),
    )
    .await;

    let (status, _, _) = post_action(&h.app, PUBLISH, &h.cookie_a, shop_id).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let first = publishes_for(&h.pool, h.tenant_a, shop_id).await;
    assert_eq!(first[0].version, 1);
    publishes::transition_publish_state(
        &h.pool,
        TenantId(h.tenant_a),
        first[0].id,
        PublishEvent::StartCompile,
        "test",
    )
    .await
    .expect("start compile");
    publishes::exhaust_publish_retries(
        &h.pool,
        TenantId(h.tenant_a),
        first[0].id,
        "test",
        Some("CDN unreachable"),
    )
    .await
    .expect("exhaust retries");

    let page = format!("/first-banner?shop_id={shop_id}&draft_key={DRAFT_KEY}");
    let (_, _, body) = call(&h.app, &page, &h.cookie_a).await;
    assert!(
        body.contains("safe to retry"),
        "failed publish offers a retry"
    );
    assert!(body.contains("Retry publish"), "retry button labelled");

    let (status, _, _) = post_action(&h.app, PUBLISH, &h.cookie_a, shop_id).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let retried = publishes_for(&h.pool, h.tenant_a, shop_id).await;
    assert_eq!(retried.len(), 2);
    assert_eq!(retried[0].version, 2, "the retry is the next version");
    assert_eq!(retried[0].state, "requested");
    assert_eq!(retried[1].state, "failed", "the failed attempt is kept");

    let (status, _, _) = post_action(&h.app, PUBLISH, &h.cookie_a, shop_id).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        publishes_for(&h.pool, h.tenant_a, shop_id).await.len(),
        2,
        "a double-clicked retry enqueues nothing extra"
    );
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn pause_takes_the_live_campaign_out_and_enqueues_the_next_version() {
    let h = harness().await;
    let (unpublished_shop, _) = saved_ready_draft(&h, "first-banner-pause-draft").await;
    let (status, _, body) = post_action(&h.app, PAUSE, &h.cookie_a, unpublished_shop).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("Only a live campaign can be paused"));

    let (shop_id, draft) = saved_ready_draft(&h, "first-banner-pause").await;
    seed_house_fallback(
        &h.pool,
        h.tenant_a,
        shop_id,
        draft.placement_id.expect("placement"),
    )
    .await;
    let (status, _, _) = post_action(&h.app, PUBLISH, &h.cookie_a, shop_id).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let campaign_id = draft.campaign_id.expect("campaign");

    let (status, headers, _) = post_action(&h.app, PAUSE, &h.cookie_a, shop_id).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(location(&headers).contains("paused=1"));
    assert_eq!(
        campaign_state_of(&h.pool, h.tenant_a, campaign_id).await,
        "paused"
    );
    let rows = publishes_for(&h.pool, h.tenant_a, shop_id).await;
    assert_eq!(rows.len(), 2, "pause republishes the storefront");
    assert_eq!(rows[0].version, 2);

    let (status, _, body) = post_action(&h.app, PAUSE, &h.cookie_a, shop_id).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "already paused");
    assert!(body.contains("paused"));
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn rollback_restores_the_previous_setup_as_the_next_version() {
    let h = harness().await;
    let (shop_id, draft) = saved_ready_draft(&h, "first-banner-rollback").await;
    seed_house_fallback(
        &h.pool,
        h.tenant_a,
        shop_id,
        draft.placement_id.expect("placement"),
    )
    .await;

    let (status, _, _) = post_action(&h.app, ROLLBACK, &h.cookie_a, shop_id).await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "nothing live to roll back"
    );

    let (status, _, _) = post_action(&h.app, PUBLISH, &h.cookie_a, shop_id).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let first = publishes_for(&h.pool, h.tenant_a, shop_id).await;
    mark_live(&h.pool, h.tenant_a, first[0].id).await;

    let (status, headers, _) = post_action(&h.app, ROLLBACK, &h.cookie_a, shop_id).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(location(&headers).contains("rolled_back=1"));
    let rows = publishes_for(&h.pool, h.tenant_a, shop_id).await;
    assert_eq!(rows[0].version, 2, "rollback is the next monotonic version");
    assert_eq!(rows[0].state, "requested");
    assert_eq!(rows[1].state, "rolled_back");
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn rollback_is_refused_when_the_restored_setup_names_a_paused_campaign() {
    let h = harness().await;
    let (shop_id, draft) = saved_ready_draft(&h, "first-banner-rollback-guard").await;
    let placement_id = draft.placement_id.expect("placement");
    seed_house_fallback(&h.pool, h.tenant_a, shop_id, placement_id).await;
    let campaign_id = draft.campaign_id.expect("campaign");

    let previous_setup = serde_json::json!({
        "schema": 3,
        "placements": [{ "candidates": [{ "campaign_id": campaign_id }] }],
    });
    let (older_id, _) = publishes::request_publish(
        &h.pool,
        TenantId(h.tenant_a),
        shop_id,
        &previous_setup,
        "test",
    )
    .await
    .expect("request older publish");
    mark_live(&h.pool, h.tenant_a, older_id).await;

    let (status, _, _) = post_action(&h.app, PUBLISH, &h.cookie_a, shop_id).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let newest = publishes_for(&h.pool, h.tenant_a, shop_id).await;
    mark_live(&h.pool, h.tenant_a, newest[0].id).await;

    let (status, _, _) = post_action(&h.app, PAUSE, &h.cookie_a, shop_id).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let before = publishes_for(&h.pool, h.tenant_a, shop_id).await;

    let (status, _, body) = post_action(&h.app, ROLLBACK, &h.cookie_a, shop_id).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("which is paused"), "guard names the state");
    let after = publishes_for(&h.pool, h.tenant_a, shop_id).await;
    assert_eq!(
        after.len(),
        before.len(),
        "refused rollback enqueues nothing"
    );
    assert_eq!(after[0].state, before[0].state);
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn publish_actions_are_limited_to_merchant_editors_within_their_tenant() {
    let h = harness().await;
    let (shop_id, draft) = saved_ready_draft(&h, "first-banner-publish-roles").await;
    seed_house_fallback(
        &h.pool,
        h.tenant_a,
        shop_id,
        draft.placement_id.expect("placement"),
    )
    .await;
    let sponsor_a = sponsors::create_sponsor(
        &h.pool,
        TenantId(h.tenant_a),
        &sponsors::NewSponsor {
            shop_id,
            name: "Sponsor A".to_string(),
            advertiser_name: "Sponsor A".to_string(),
            payer_name: "Sponsor A".to_string(),
        },
    )
    .await
    .expect("create sponsor");
    let sponsor_cookie = seed_member(&h.pool, h.tenant_a, "sponsor", Some(sponsor_a)).await;
    let viewer_cookie = seed_member(&h.pool, h.tenant_a, "viewer", None).await;

    for uri in [PUBLISH, PAUSE, ROLLBACK] {
        let (status, _, _) = post_action(&h.app, uri, &sponsor_cookie, shop_id).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "sponsor on {uri}");
        let (status, _, _) = post_action(&h.app, uri, &viewer_cookie, shop_id).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "viewer on {uri}");
        let (status, _, _) = post_action(&h.app, uri, &h.cookie_b, shop_id).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "tenant B on {uri}");
    }

    assert!(publishes_for(&h.pool, h.tenant_a, shop_id).await.is_empty());
    assert_eq!(
        campaign_state_of(&h.pool, h.tenant_a, draft.campaign_id.expect("campaign")).await,
        "draft",
        "no transition ran for a refused caller"
    );
}
