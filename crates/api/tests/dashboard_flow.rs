//! Live dashboard flow against real Postgres and ClickHouse (CI `integration` job).
//!
//! Run with: `cargo test -p sc-api -- --ignored`.

use axum::body::{to_bytes, Body};
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::Router;
use chrono::{Duration, Utc};
use sc_api::auth::hash_token;
use sc_api::config::AppConfig;
use sc_api::{build_router, AppState};
use sc_core::state_machines::{CampaignEvent, CreativeEvent};
use sc_core::TenantId;
use sc_db::repos::{
    audit, billing, campaigns, creatives, line_items, placements, publishes, shops, sponsors,
};
use sqlx::PgPool;
use tower::ServiceExt;

const PNG_SIGNATURE: [u8; 8] = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];

/// Bitwise CRC-32 (ISO-HDLC), the checksum every PNG chunk carries.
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

/// A zlib stream of stored (uncompressed) deflate blocks, the smallest writer that needs no
/// dependency: the fixture is generated at test time instead of checked in as a binary blob.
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

/// A real RGB PNG of `width` x `height` with a brighter centre band, so saliency and crop code paths
/// see actual pixels rather than a header stub.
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

/// A PNG whose header claims `width` x `height` and whose `IDAT` is two bytes: a decompression bomb
/// the validator must refuse on the header, before it can allocate pixel buffers.
fn png_header_claiming(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = Vec::from(PNG_SIGNATURE);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    push_chunk(&mut bytes, b"IHDR", &ihdr);
    push_chunk(&mut bytes, b"IDAT", &[0x78, 0x01]);
    push_chunk(&mut bytes, b"IEND", &[]);
    bytes
}

fn multipart_upload(
    line_item_id: i64,
    filename: &str,
    content_type: &str,
    bytes: &[u8],
) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--B\r\nContent-Disposition: form-data; name=\"line_item_id\"\r\n\r\n{line_item_id}\r\n\
             --B\r\nContent-Disposition: form-data; name=\"alt\"\r\n\r\nJarní banner\r\n\
             --B\r\nContent-Disposition: form-data; name=\"href\"\r\n\r\n/kategorie/psi/\r\n\
             --B\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n\
             Content-Type: {content_type}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(bytes);
    body.extend_from_slice(b"\r\n--B--\r\n");
    body
}

struct Harness {
    app: Router,
    pool: PgPool,
    cookie_a: String,
    cookie_b: String,
    tenant_a: i64,
    tenant_b: i64,
    cdn_dir: String,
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
    harness_with_cdn_base_url(None).await
}

async fn harness_with_cdn_base_url(cdn_base_url: Option<&str>) -> Harness {
    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let pool = sc_db::connect(&database_url, 4).await.expect("connect");
    sc_db::run_migrations(&pool).await.expect("migrations");

    let mut config = AppConfig::for_tests(
        "127.0.0.1:0",
        database_url,
        sc_analytics::ClickHouseConfig::from_env(),
        std::env::temp_dir()
            .join(format!("sc-api-media-{}", uuid::Uuid::new_v4()))
            .to_string_lossy()
            .to_string(),
    );
    config.cdn_base_url = cdn_base_url.map(str::to_string);
    let cdn_dir = config.cdn_dir.clone();
    let app = build_router(AppState::new(
        pool.clone(),
        config.clickhouse.client(),
        config,
    ));

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let (tenant_a, user_a) = seed_tenant(
        &pool,
        &format!("api-a-{suffix}"),
        &format!("a-{suffix}@example.com"),
    )
    .await;
    let (tenant_b, user_b) = seed_tenant(
        &pool,
        &format!("api-b-{suffix}"),
        &format!("b-{suffix}@example.com"),
    )
    .await;

    let cookie_a = session_cookie(&pool, tenant_a, user_a, &format!("token-a-{suffix}")).await;
    let cookie_b = session_cookie(&pool, tenant_b, user_b, &format!("token-b-{suffix}")).await;

    Harness {
        app,
        pool,
        cookie_a,
        cookie_b,
        tenant_a,
        tenant_b,
        cdn_dir,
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
async fn dashboard_flow_exports_and_tenant_isolation() {
    let h = harness().await;

    let (status, _, _) = call(&h.app, Method::GET, "/shops", &h.cookie_a.clone(), None).await;
    assert_eq!(status, StatusCode::OK, "shop list requires a session");

    let (status, _, _) = call(&h.app, Method::GET, "/shops", "", None).await;
    assert_eq!(
        status,
        StatusCode::SEE_OTHER,
        "unauthenticated HTML redirects"
    );

    let (status, _, _) = call(&h.app, Method::GET, "/api/v1/reports/overview", "", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "API requires a session");

    let (status, _, _) = call(
        &h.app,
        Method::POST,
        "/shops",
        &h.cookie_a.clone(),
        Some("platform=shoptet&external_id=api-shop&time_zone=Europe/Prague&currency=CZK"),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);

    let shop_rows = shops::list_shops(&h.pool, TenantId(h.tenant_a))
        .await
        .expect("list shops");
    let shop = shop_rows.first().expect("shop created over HTTP").clone();

    let placement_id = placements::create_placement(
        &h.pool,
        TenantId(h.tenant_a),
        &placements::NewPlacement {
            shop_id: shop.id,
            format: "hero_carousel".to_string(),
            page_types: serde_json::json!(["home"]),
            anchor: serde_json::json!({ "preset": "shoptet.step.home.top" }),
            rules: serde_json::json!({}),
        },
    )
    .await
    .expect("create placement");

    let (status, _, _) = call(
        &h.app,
        Method::POST,
        "/campaigns",
        &h.cookie_a.clone(),
        Some(&format!(
            "name=Spring&shop_id={}&kind=house&pricing_model=cpm&budget_minor=100000&currency=CZK&href=https://example.cz",
            shop.id
        )),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);

    let (status, _, _) = call(
        &h.app,
        Method::POST,
        "/campaigns",
        &h.cookie_a.clone(),
        Some(&format!(
            "name=Bad&shop_id={}&kind=house&pricing_model=cpm&currency=CZK&href=javascript:alert(1)",
            shop.id
        )),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "unsafe href must be rejected with 422"
    );

    let campaign_rows = campaigns::list_campaigns(&h.pool, TenantId(h.tenant_a))
        .await
        .expect("list campaigns");
    let campaign = campaign_rows.first().expect("campaign created").clone();

    campaigns::transition_campaign_state(
        &h.pool,
        TenantId(h.tenant_a),
        campaign.id,
        CampaignEvent::Submit,
        "owner",
    )
    .await
    .expect("submit");
    campaigns::transition_campaign_state(
        &h.pool,
        TenantId(h.tenant_a),
        campaign.id,
        CampaignEvent::ChecksPassedNow,
        "owner",
    )
    .await
    .expect("go live");

    let line_item_id = line_items::create_line_item(
        &h.pool,
        TenantId(h.tenant_a),
        &line_items::NewLineItem {
            campaign_id: campaign.id,
            placement_id,
            tier: 2,
            weight: 1,
            targeting: serde_json::json!({}),
            frequency_cap: None,
            uses_visitor_data: false,
        },
    )
    .await
    .expect("create line item");

    let creative_id = creatives::create_creative(
        &h.pool,
        TenantId(h.tenant_a),
        &creatives::NewCreative {
            line_item_id,
            kind: "banner_image".to_string(),
            content_hash: "a".repeat(32),
            asset_urls: serde_json::json!({ "desktop": "/media/aaaa" }),
            href: Some("https://example.cz".to_string()),
            alt_text: "Spring banner".to_string(),
        },
    )
    .await
    .expect("create creative");
    for event in [
        CreativeEvent::StartProcessing,
        CreativeEvent::ChecksPassed,
        CreativeEvent::Approve,
    ] {
        creatives::transition_creative_state(
            &h.pool,
            TenantId(h.tenant_a),
            creative_id,
            event,
            "owner",
        )
        .await
        .expect("creative transition");
    }

    let (status, _, _) = call(
        &h.app,
        Method::POST,
        &format!("/shops/{}/publish", shop.id),
        &h.cookie_a.clone(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);

    let publish_rows = publishes::list_publishes(&h.pool, TenantId(h.tenant_a), shop.id)
        .await
        .expect("list publishes");
    assert_eq!(publish_rows.len(), 1, "one publish requested");

    let (status, _, body) = call(
        &h.app,
        Method::GET,
        "/api/v1/reports/overview",
        &h.cookie_a.clone(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let parsed: serde_json::Value = serde_json::from_str(&body).expect("report JSON");
    assert!(parsed["columns"].is_array());

    let (status, headers, body) = call(
        &h.app,
        Method::GET,
        "/api/v1/exports/reports/overview?format=csv_cz_sk",
        &h.cookie_a.clone(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/csv; charset=utf-8")
    );
    assert!(
        body.starts_with('\u{feff}'),
        "Excel CZ/SK export keeps the BOM"
    );
    assert!(
        body.contains(';'),
        "Excel CZ/SK export uses a semicolon delimiter"
    );

    let audit_events = sc_db::repos::audit::list_audit_events(&h.pool, TenantId(h.tenant_a), 500)
        .await
        .expect("audit events");
    assert!(
        audit_events.iter().any(|row| row.action == "export.report"),
        "every export writes an audit row"
    );

    let (status, _, _) = call(
        &h.app,
        Method::POST,
        &format!("/shops/{}/kill-switch", shop.id),
        &h.cookie_b.clone(),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "tenant B cannot toggle tenant A's kill switch"
    );

    let (status, _, _) = call(
        &h.app,
        Method::POST,
        &format!("/campaigns/{}/transition", campaign.id),
        &h.cookie_b.clone(),
        Some("event=pause"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "tenant B cannot see tenant A's campaign"
    );

    let (status, _, _) = call(
        &h.app,
        Method::GET,
        &format!("/api/v1/reports/overview?shop_id={}", shop.id),
        &h.cookie_b.clone(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _, body) = call(
        &h.app,
        Method::GET,
        "/api/v1/reports/overview",
        &h.cookie_b.clone(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let parsed: serde_json::Value = serde_json::from_str(&body).expect("report JSON");
    assert_eq!(
        parsed["rows"].as_array().map(Vec::len),
        Some(0),
        "tenant B sees no tenant A rows"
    );

    let tenant_b_shops = sc_db::count_shops_for_tenant(&h.pool, TenantId(h.tenant_b))
        .await
        .expect("count tenant B shops");
    assert_eq!(tenant_b_shops, 0, "tenant B owns no shops");

    let kill_switch: bool = sqlx::query_scalar("SELECT kill_switch FROM shops WHERE id = $1")
        .bind(shop.id)
        .fetch_one(&h.pool)
        .await
        .expect("read kill switch");
    assert!(!kill_switch, "tenant B's rejected request changed nothing");
}

/// Creates a shop, placement, campaign and line item through the real repository layer, and returns
/// the line item every upload test posts to.
async fn seed_upload_target(h: &Harness) -> i64 {
    let shop_ext_id = format!("media-shop-{}", uuid::Uuid::new_v4().simple());
    let shop_form =
        format!("platform=shoptet&external_id={shop_ext_id}&time_zone=Europe/Prague&currency=CZK");
    let (status, _, _) = call(
        &h.app,
        Method::POST,
        "/shops",
        &h.cookie_a.clone(),
        Some(&shop_form),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);

    let shop = shops::list_shops(&h.pool, TenantId(h.tenant_a))
        .await
        .expect("list shops")
        .first()
        .expect("shop")
        .clone();

    let placement_id = placements::create_placement(
        &h.pool,
        TenantId(h.tenant_a),
        &placements::NewPlacement {
            shop_id: shop.id,
            format: "strip".to_string(),
            page_types: serde_json::json!(["home"]),
            anchor: serde_json::json!({ "preset": "shoptet.step.home.top" }),
            rules: serde_json::json!({}),
        },
    )
    .await
    .expect("placement");

    let campaign_id = campaigns::create_campaign(
        &h.pool,
        TenantId(h.tenant_a),
        &campaigns::NewCampaign {
            shop_id: shop.id,
            sponsor_id: None,
            name: "Media".to_string(),
            kind: "house".to_string(),
            pricing_model: "flat".to_string(),
            budget_minor: 0,
            unit_rate_minor: 0,
            currency: "CZK".to_string(),
            overall_goal: None,
            daily_goal: None,
            paced: false,
        },
    )
    .await
    .expect("campaign");

    line_items::create_line_item(
        &h.pool,
        TenantId(h.tenant_a),
        &line_items::NewLineItem {
            campaign_id,
            placement_id,
            tier: 3,
            weight: 1,
            targeting: serde_json::json!({}),
            frequency_cap: None,
            uses_visitor_data: false,
        },
    )
    .await
    .expect("line item")
}

async fn post_upload(h: &Harness, body: Vec<u8>) -> StatusCode {
    let request = Request::builder()
        .method(Method::POST)
        .uri("/media/upload")
        .header(header::COOKIE, h.cookie_a.clone())
        .header(header::CONTENT_TYPE, "multipart/form-data; boundary=B")
        .body(Body::from(body))
        .expect("request");
    h.app
        .clone()
        .oneshot(request)
        .await
        .expect("response")
        .status()
}

#[test]
fn the_media_fixtures_are_real_png_files() {
    let banner = png_banner(600, 600);
    let (image, report) = sc_creative::validate_upload(&banner, &sc_creative::PlacementFormat::ALL)
        .expect("the fixture must be a decodable png");
    assert_eq!((image.width, image.height), (600, 600));
    assert_eq!(report.format, sc_creative::ImageFormat::Png);

    assert!(matches!(
        sc_creative::validate_upload(
            &png_header_claiming(20_000, 20_000),
            &sc_creative::PlacementFormat::ALL
        ),
        Err(sc_creative::ImageError::TooBig { .. })
    ));
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL/CLICKHOUSE_* set"]
async fn media_upload_rejects_svg_and_accepts_png() {
    let h = harness().await;
    let line_item_id = seed_upload_target(&h).await;

    let svg_body = format!(
        "--B\r\nContent-Disposition: form-data; name=\"line_item_id\"\r\n\r\n{line_item_id}\r\n\
         --B\r\nContent-Disposition: form-data; name=\"alt\"\r\n\r\nBanner\r\n\
         --B\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.svg\"\r\n\
         Content-Type: image/svg+xml\r\n\r\n<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>\r\n--B--\r\n"
    );
    let request = Request::builder()
        .method(Method::POST)
        .uri("/media/upload")
        .header(header::COOKIE, h.cookie_a.clone())
        .header(header::CONTENT_TYPE, "multipart/form-data; boundary=B")
        .body(Body::from(svg_body))
        .expect("request");
    let response = h.app.clone().oneshot(request).await.expect("response");
    assert_eq!(
        response.status(),
        StatusCode::BAD_REQUEST,
        "SVG must never be accepted as a creative"
    );

    let status = post_upload(
        &h,
        multipart_upload(line_item_id, "a.png", "image/png", &png_banner(600, 600)),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let rows = creatives::list_creatives_for_line_item(&h.pool, TenantId(h.tenant_a), line_item_id)
        .await
        .expect("list creatives");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, "approved");
    assert_eq!(rows[0].href.as_deref(), Some("/kategorie/psi/"));
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL/CLICKHOUSE_* set"]
async fn media_upload_rejects_gifs_and_decompression_bombs() {
    let h = harness().await;
    let line_item_id = seed_upload_target(&h).await;

    let gif = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff";
    let status = post_upload(
        &h,
        multipart_upload(line_item_id, "a.gif", "image/gif", gif),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "GIF is not a banner format"
    );

    let status = post_upload(
        &h,
        multipart_upload(
            line_item_id,
            "bomb.png",
            "image/png",
            &png_header_claiming(20_000, 20_000),
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a 20 000 x 20 000 header must be refused before any allocation"
    );

    let rows = creatives::list_creatives_for_line_item(&h.pool, TenantId(h.tenant_a), line_item_id)
        .await
        .expect("list creatives");
    assert!(rows.is_empty(), "a refused upload never becomes a row");
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL/CLICKHOUSE_* set"]
async fn uploaded_banners_are_mirrored_to_the_public_cdn() {
    let h = harness_with_cdn_base_url(Some("https://cdn.merchant.example.eu")).await;
    let line_item_id = seed_upload_target(&h).await;

    let bytes = png_banner(600, 600);
    let status = post_upload(
        &h,
        multipart_upload(line_item_id, "banner.png", "image/png", &bytes),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let rows = creatives::list_creatives_for_line_item(&h.pool, TenantId(h.tenant_a), line_item_id)
        .await
        .expect("list creatives");
    let row = rows.first().expect("creative row");
    for slot in ["desktop", "tablet", "mobile"] {
        let url = row.asset_urls[slot]
            .as_str()
            .unwrap_or_else(|| panic!("{slot} asset URL must be a string"));
        let file_name = url
            .strip_prefix("https://cdn.merchant.example.eu/m/")
            .unwrap_or_else(|| panic!("{slot} URL must live on the public CDN: {url}"));
        assert!(file_name.ends_with(".png"), "{slot} file name: {file_name}");
        let mirrored = std::path::Path::new(&h.cdn_dir).join("m").join(file_name);
        let written = std::fs::read(&mirrored)
            .unwrap_or_else(|e| panic!("mirrored {slot} file missing at {mirrored:?}: {e}"));
        assert!(
            written.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]),
            "mirrored {slot} variant must be a valid PNG"
        );
    }
    assert_ne!(
        row.asset_urls["desktop"], row.asset_urls["mobile"],
        "Simple Mode must produce distinct desktop (21:9) and mobile (4:5) crops"
    );
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL/CLICKHOUSE_* set"]
async fn read_tools_refuse_a_shop_the_tenant_does_not_own() {
    use sc_actions::read::ReadDataSource;

    let h = harness().await;
    let source = sc_api::read_model::ApiReadDataSource::new(
        h.pool.clone(),
        sc_analytics::ClickHouseConfig::from_env().client(),
    );

    let error = source
        .call(
            TenantId(h.tenant_a),
            99_999,
            "get_shop_overview",
            &serde_json::json!({}),
        )
        .await
        .expect_err("a shop this tenant does not own is not readable");
    assert!(
        error.to_string().contains("shop 99999 not found"),
        "{error}"
    );

    let error = source
        .call(
            TenantId(h.tenant_a),
            99_999,
            "search_catalog",
            &serde_json::json!({ "query": "100%_off" }),
        )
        .await
        .expect_err("the same guard covers the catalogue search");
    assert!(
        error.to_string().contains("shop 99999 not found"),
        "{error}"
    );
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL/CLICKHOUSE_* set"]
async fn embed_page_renders_real_snippets_and_rejects_a_cross_tenant_shop() {
    let h = harness_with_cdn_base_url(Some("https://cdn.example.cz")).await;
    let shop_id = shops::create_shop(
        &h.pool,
        TenantId(h.tenant_a),
        &shops::NewShop {
            platform: "web_embed".to_string(),
            external_id: format!("shop-{}.example.cz", uuid::Uuid::new_v4().simple()),
            time_zone: "Europe/Prague".to_string(),
            currency: "CZK".to_string(),
        },
    )
    .await
    .expect("create embed shop");
    let domain = format!("shop-{shop_id}.example.cz");
    shops::add_shop_domain(&h.pool, TenantId(h.tenant_a), shop_id, &domain, None)
        .await
        .expect("register embed shop domain");

    for (format, anchor) in [
        ("strip", serde_json::json!({ "preset": "banner-long" })),
        (
            "hero_carousel",
            serde_json::json!({ "preset": "banner\"><script>alert(1)</script>&" }),
        ),
    ] {
        placements::create_placement(
            &h.pool,
            TenantId(h.tenant_a),
            &placements::NewPlacement {
                shop_id,
                format: format.to_string(),
                page_types: serde_json::json!(["home"]),
                anchor,
                rules: serde_json::json!({}),
            },
        )
        .await
        .expect("create embed placement");
    }

    let embed_path = format!("/dashboard/shops/{shop_id}/embed");
    let (status, _, body) = call(&h.app, Method::GET, &embed_path, &h.cookie_a, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains(&format!("GET https://cdn.example.cz/s/{shop_id}.json")));
    assert!(body.contains(&format!("GET https://cdn.example.cz/v/{shop_id}.json")));
    assert!(body.contains("https://collector.merchant.example.eu/v1/e"));
    assert!(body.contains(
        "&#60;div data-sc-preset=&#34;banner-long&#34; style=&#34;aspect-ratio:8 / 1;width:100%&#34;&#62;&#60;/div&#62;"
    ));
    assert!(body.contains("[sc_banner slot=&#34;banner-long&#34; aspect=&#34;8:1&#34;]"));
    assert!(body.contains(&format!("https://{domain}/?sc_picker=1")));
    assert!(body.contains("http://127.0.0.1:8080/v1/orders"));
    assert!(!body.contains("<script>alert(1)</script>"));
    assert!(body.contains("&#60;script&#62;alert(1)&#60;/script&#62;"));

    let placements_path = format!("/placements?shop_id={shop_id}");
    let (status, _, body) = call(&h.app, Method::GET, &placements_path, &h.cookie_a, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(&format!("href=\"{embed_path}\"")));

    let (status, _, body) = call(&h.app, Method::GET, &embed_path, &h.cookie_b, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(!body.contains("banner-long"));
    assert!(!body.contains(&format!("https://cdn.example.cz/s/{shop_id}.json")));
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

fn paid_campaign(shop_id: i64, name: &str, unit_rate_minor: i64) -> campaigns::NewCampaign {
    campaigns::NewCampaign {
        shop_id,
        sponsor_id: None,
        name: name.to_string(),
        kind: "sponsor".to_string(),
        pricing_model: "cpm".to_string(),
        budget_minor: 100_000,
        unit_rate_minor,
        currency: "CZK".to_string(),
        overall_goal: None,
        daily_goal: None,
        paced: false,
    }
}

async fn post_campaign(h: &Harness, cookie: &str, form: &str) -> (StatusCode, String) {
    let (status, _, body) = call(&h.app, Method::POST, "/campaigns", cookie, Some(form)).await;
    (status, body)
}

async fn campaign_and_sponsor_counts(pool: &PgPool, tenant: i64) -> (usize, usize) {
    let campaign_count = campaigns::list_campaigns(pool, TenantId(tenant))
        .await
        .expect("list campaigns")
        .len();
    let sponsor_count = sponsors::list_sponsors(pool, TenantId(tenant))
        .await
        .expect("list sponsors")
        .len();
    (campaign_count, sponsor_count)
}

async fn latest_audit_detail(pool: &PgPool, tenant: i64, action: &str) -> serde_json::Value {
    audit::list_audit_events(pool, TenantId(tenant), 50)
        .await
        .expect("list audit")
        .into_iter()
        .find(|row| row.action == action)
        .map(|row| row.detail)
        .expect("audit row for action")
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL/CLICKHOUSE_* set"]
async fn sponsor_campaign_creates_its_sponsor_and_links_them() {
    let h = harness().await;
    let shop_id = create_shop_for(&h.pool, h.tenant_a, "new-sponsor").await;

    let (status, body) = post_campaign(
        &h,
        &h.cookie_a,
        &format!(
            "name=Spring&shop_id={shop_id}&kind=sponsor&pricing_model=cpm&unit_rate_minor=15000\
             &currency=CZK&sponsor_id=&advertiser_name=%20Acme%20&payer_name=Acme%20Media"
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");

    let sponsor_rows = sponsors::list_sponsors(&h.pool, TenantId(h.tenant_a))
        .await
        .expect("list sponsors");
    assert_eq!(sponsor_rows.len(), 1, "exactly one sponsor is created");
    let sponsor = &sponsor_rows[0];
    assert_eq!(sponsor.name, "Acme");
    assert_eq!(sponsor.advertiser_name, "Acme");
    assert_eq!(sponsor.payer_name, "Acme Media");

    let campaign = campaigns::list_campaigns(&h.pool, TenantId(h.tenant_a))
        .await
        .expect("list campaigns")
        .into_iter()
        .next()
        .expect("campaign created");
    assert_eq!(campaign.sponsor_id, Some(sponsor.id));

    let detail = latest_audit_detail(&h.pool, h.tenant_a, "campaign.created").await;
    assert_eq!(detail["sponsor_id"], serde_json::json!(sponsor.id));
    assert_eq!(detail["advertiser_name"], "Acme");
    assert_eq!(detail["payer_name"], "Acme Media");
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL/CLICKHOUSE_* set"]
async fn selected_sponsor_keeps_its_saved_disclosure() {
    let h = harness().await;
    let shop_id = create_shop_for(&h.pool, h.tenant_a, "saved-sponsor").await;
    let sponsor_id = sponsors::create_sponsor(
        &h.pool,
        TenantId(h.tenant_a),
        &sponsors::NewSponsor {
            shop_id,
            name: "Saved".to_string(),
            advertiser_name: "Saved Adv".to_string(),
            payer_name: "Saved Payer".to_string(),
        },
    )
    .await
    .expect("create sponsor");

    let (status, body) = post_campaign(
        &h,
        &h.cookie_a,
        &format!(
            "name=Reuse&shop_id={shop_id}&kind=sponsor&pricing_model=cpm&unit_rate_minor=15000\
             &currency=CZK&sponsor_id={sponsor_id}&advertiser_name=Other&payer_name=Other%20Payer"
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");

    let stored = sponsors::get_sponsor(&h.pool, TenantId(h.tenant_a), sponsor_id)
        .await
        .expect("get sponsor")
        .expect("sponsor still exists");
    assert_eq!(stored.advertiser_name, "Saved Adv");
    assert_eq!(stored.payer_name, "Saved Payer");
    assert_eq!(
        campaign_and_sponsor_counts(&h.pool, h.tenant_a).await,
        (1, 1)
    );

    let campaign = campaigns::list_campaigns(&h.pool, TenantId(h.tenant_a))
        .await
        .expect("list campaigns")
        .into_iter()
        .next()
        .expect("campaign created");
    assert_eq!(campaign.sponsor_id, Some(sponsor_id));

    let detail = latest_audit_detail(&h.pool, h.tenant_a, "campaign.created").await;
    assert_eq!(detail["advertiser_name"], "Saved Adv");
    assert_eq!(detail["payer_name"], "Saved Payer");
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL/CLICKHOUSE_* set"]
async fn invalid_sponsor_requests_persist_nothing() {
    let h = harness().await;
    let shop_id = create_shop_for(&h.pool, h.tenant_a, "invalid-sponsor").await;
    let sponsor_id = sponsors::create_sponsor(
        &h.pool,
        TenantId(h.tenant_a),
        &sponsors::NewSponsor {
            shop_id,
            name: "Baseline".to_string(),
            advertiser_name: "Baseline".to_string(),
            payer_name: "Baseline Payer".to_string(),
        },
    )
    .await
    .expect("baseline sponsor");
    let before = campaign_and_sponsor_counts(&h.pool, h.tenant_a).await;

    let cases = [
        (
            format!("name=X&shop_id={shop_id}&kind=house&pricing_model=cpm&sponsor_id={sponsor_id}"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            format!("name=X&shop_id={shop_id}&kind=sponsor&pricing_model=cpm&sponsor_id=&advertiser_name=Acme"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            format!("name=X&shop_id={shop_id}&kind=sponsor&pricing_model=cpm&sponsor_id=&advertiser_name=%20%20&payer_name=Acme%20Media"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            format!("name=X&shop_id={shop_id}&kind=sponsor&pricing_model=cpm&sponsor_id=abc"),
            StatusCode::BAD_REQUEST,
        ),
        (
            format!("name=X&shop_id={shop_id}&kind=sponsor&pricing_model=cpm&sponsor_id=0"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            format!("name=X&shop_id={shop_id}&kind=sponsor&pricing_model=cpm&sponsor_id=-1"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ];
    for (form, expected) in cases {
        let (status, body) = post_campaign(&h, &h.cookie_a, &form).await;
        assert_eq!(status, expected, "{form}: {body}");
    }

    assert_eq!(
        campaign_and_sponsor_counts(&h.pool, h.tenant_a).await,
        before,
        "a refused request persists neither a campaign nor a sponsor"
    );
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL/CLICKHOUSE_* set"]
async fn unusable_sponsor_ids_all_answer_one_identical_404() {
    let h = harness().await;
    let shop_a = create_shop_for(&h.pool, h.tenant_a, "shop-a").await;
    let other_shop_a = create_shop_for(&h.pool, h.tenant_a, "other-shop-a").await;
    let shop_b = create_shop_for(&h.pool, h.tenant_b, "shop-b").await;

    let elsewhere = |shop_id: i64| sponsors::NewSponsor {
        shop_id,
        name: "Elsewhere".to_string(),
        advertiser_name: "Elsewhere".to_string(),
        payer_name: "Elsewhere Payer".to_string(),
    };
    let same_tenant_other_shop =
        sponsors::create_sponsor(&h.pool, TenantId(h.tenant_a), &elsewhere(other_shop_a))
            .await
            .expect("same-tenant sponsor on another shop");
    let other_tenant = sponsors::create_sponsor(&h.pool, TenantId(h.tenant_b), &elsewhere(shop_b))
        .await
        .expect("sponsor in another tenant");
    let missing = 999_999_999_i64;
    let before = campaign_and_sponsor_counts(&h.pool, h.tenant_a).await;

    let mut bodies = Vec::new();
    for sponsor_id in [same_tenant_other_shop, other_tenant, missing] {
        let (status, body) = post_campaign(
            &h,
            &h.cookie_a,
            &format!(
                "name=X&shop_id={shop_a}&kind=sponsor&pricing_model=cpm&sponsor_id={sponsor_id}"
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert!(body.contains("sponsor not found"));
        bodies.push(body);
    }

    assert!(
        bodies.windows(2).all(|pair| pair[0] == pair[1]),
        "wrong-shop, wrong-tenant and missing sponsors must look identical"
    );
    assert_eq!(
        campaign_and_sponsor_counts(&h.pool, h.tenant_a).await,
        before,
        "a refused sponsor link persists nothing"
    );
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL/CLICKHOUSE_* set"]
async fn sponsor_with_blank_stored_disclosure_is_refused() {
    let h = harness().await;
    let shop_id = create_shop_for(&h.pool, h.tenant_a, "blank-disclosure").await;
    let sponsor_id = sponsors::create_sponsor(
        &h.pool,
        TenantId(h.tenant_a),
        &sponsors::NewSponsor {
            shop_id,
            name: "Blank".to_string(),
            advertiser_name: "   ".to_string(),
            payer_name: "Acme Media".to_string(),
        },
    )
    .await
    .expect("create sponsor with blank advertiser");

    let (status, body) = post_campaign(
        &h,
        &h.cookie_a,
        &format!("name=X&shop_id={shop_id}&kind=sponsor&pricing_model=cpm&sponsor_id={sponsor_id}"),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        campaign_and_sponsor_counts(&h.pool, h.tenant_a).await,
        (0, 1)
    );
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL/CLICKHOUSE_* set"]
async fn viewers_cannot_write_and_sponsors_see_only_their_own_campaigns() {
    let h = harness().await;
    let shop_id = create_shop_for(&h.pool, h.tenant_a, "roles").await;
    let sponsor_a = sponsors::create_sponsor(
        &h.pool,
        TenantId(h.tenant_a),
        &sponsors::NewSponsor {
            shop_id,
            name: "Sponsor A".to_string(),
            advertiser_name: "Sponsor A".to_string(),
            payer_name: "Payer A".to_string(),
        },
    )
    .await
    .expect("sponsor a");
    let sponsor_b = sponsors::create_sponsor(
        &h.pool,
        TenantId(h.tenant_a),
        &sponsors::NewSponsor {
            shop_id,
            name: "Sponsor B".to_string(),
            advertiser_name: "Sponsor B".to_string(),
            payer_name: "Payer B".to_string(),
        },
    )
    .await
    .expect("sponsor b");
    for (sponsor_id, name) in [(sponsor_a, "Campaign for A"), (sponsor_b, "Campaign for B")] {
        campaigns::create_campaign_with_existing_sponsor(
            &h.pool,
            TenantId(h.tenant_a),
            sponsor_id,
            &paid_campaign(shop_id, name, 15_000),
        )
        .await
        .expect("link campaign to sponsor");
    }

    let viewer = seed_member(&h.pool, h.tenant_a, "viewer", None).await;
    let sponsor_session = seed_member(&h.pool, h.tenant_a, "sponsor", Some(sponsor_a)).await;
    let before = campaign_and_sponsor_counts(&h.pool, h.tenant_a).await;

    let (status, body) = post_campaign(
        &h,
        &viewer,
        &format!("name=V&shop_id={shop_id}&kind=house&pricing_model=cpm"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = post_campaign(
        &h,
        &sponsor_session,
        &format!("name=S&shop_id={shop_id}&kind=sponsor&pricing_model=cpm&sponsor_id={sponsor_a}"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        campaign_and_sponsor_counts(&h.pool, h.tenant_a).await,
        before
    );

    let (status, _, body) = call(&h.app, Method::GET, "/campaigns", &viewer, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !body.contains("action=\"/campaigns\""),
        "viewers get no create form"
    );
    assert!(!body.contains("name=\"sponsor_id\""));

    let (status, _, body) = call(&h.app, Method::GET, "/campaigns", &sponsor_session, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Campaign for A"));
    assert!(
        !body.contains("Campaign for B"),
        "a sponsor never sees another sponsor's campaign"
    );
    assert!(!body.contains("action=\"/campaigns\""));
    assert!(!body.contains("name=\"sponsor_id\""));
    assert!(
        !body.contains("Sponsor B"),
        "other sponsors are never listed to a sponsor session"
    );
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL/CLICKHOUSE_* set"]
async fn a_failed_sponsored_campaign_rolls_back_its_sponsor() {
    let h = harness().await;
    let shop_id = create_shop_for(&h.pool, h.tenant_a, "rollback").await;

    let result = campaigns::create_campaign_with_new_sponsor(
        &h.pool,
        TenantId(h.tenant_a),
        &sponsors::NewSponsor {
            shop_id,
            name: "Orphan".to_string(),
            advertiser_name: "Orphan".to_string(),
            payer_name: "Orphan Payer".to_string(),
        },
        &campaigns::NewCampaign {
            unit_rate_minor: -1,
            ..paid_campaign(shop_id, "Rejected", 0)
        },
    )
    .await;
    assert!(
        result.is_err(),
        "a negative unit rate violates a CHECK constraint"
    );
    assert_eq!(
        campaign_and_sponsor_counts(&h.pool, h.tenant_a).await,
        (0, 0),
        "the sponsor insert rolled back with the failed campaign"
    );
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL/CLICKHOUSE_* set"]
async fn a_live_linked_paid_campaign_is_a_billing_target() {
    let h = harness().await;
    let shop_id = create_shop_for(&h.pool, h.tenant_a, "billing").await;
    let created = campaigns::create_campaign_with_new_sponsor(
        &h.pool,
        TenantId(h.tenant_a),
        &sponsors::NewSponsor {
            shop_id,
            name: "Billed".to_string(),
            advertiser_name: "Billed".to_string(),
            payer_name: "Billed Payer".to_string(),
        },
        &paid_campaign(shop_id, "Billed CPM", 15_000),
    )
    .await
    .expect("create sponsored campaign");

    for event in [CampaignEvent::Submit, CampaignEvent::ChecksPassedNow] {
        campaigns::transition_campaign_state(
            &h.pool,
            TenantId(h.tenant_a),
            created.campaign_id,
            event,
            "owner",
        )
        .await
        .expect("take campaign live");
    }

    let targets = billing::load_billing_close_targets(&h.pool)
        .await
        .expect("load billing targets");
    let target = targets
        .iter()
        .find(|target| target.campaign_id == created.campaign_id)
        .expect("the live sponsored campaign is a billing target");
    assert_eq!(target.sponsor_id, created.sponsor.id);
    assert_eq!(target.pricing_model, "cpm");
    assert_eq!(target.unit_rate_minor, 15_000);
}
