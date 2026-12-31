//! Live invoice generation, period scoping and reconciliation (`05d`, Brief 13b2).
//!
//! Run with: `cargo test -p sc-api --test invoices_flow -- --ignored` (CI `integration` job).

use axum::body::{to_bytes, Body};
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::Router;
use chrono::{Duration, NaiveDate, Utc};
use sc_api::auth::hash_token;
use sc_api::config::AppConfig;
use sc_api::{build_router, AppState};
use sc_core::TenantId;
use sc_db::repos::billing::{
    append_campaign_ledger_credit, campaign_late_ivt_reference, campaign_usage_reference,
    freeze_sponsor_day_with_campaigns, CampaignDayCloseInput, CloseSponsorDayWithCampaignsInput,
};
use sc_db::repos::invoices::{
    get_invoice, get_invoice_for_period, ledger_period_totals, list_invoice_lines, list_invoices,
};
use sqlx::PgPool;
use tower::ServiceExt;

struct Harness {
    app: Router,
    pool: PgPool,
    tenant: i64,
    shop_id: i64,
    sponsor_one: i64,
    owner_cookie: String,
    viewer_cookie: String,
    sponsor_one_cookie: String,
    sponsor_two_cookie: String,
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
            .join(format!("sc-api-invf-{}", uuid::Uuid::new_v4()))
            .to_string_lossy()
            .to_string(),
    );
    let app = build_router(AppState::new(
        pool.clone(),
        config.clickhouse.client(),
        config,
    ));

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let tenant = seed_tenant(&pool, &format!("invf-{suffix}")).await;

    let mut tx = sc_db::begin_tenant_tx(&pool, TenantId(tenant))
        .await
        .expect("tenant tx");
    let shop_id: i64 = sqlx::query_scalar(
        "INSERT INTO shops (tenant_id, platform, external_id, time_zone, currency) \
         VALUES ($1, 'shoptet', $2, 'Europe/Prague', 'CZK') RETURNING id",
    )
    .bind(tenant)
    .bind(format!("eshop-invf-{suffix}"))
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
        &format!("owner-invf-{suffix}@example.eu"),
        "owner",
        None,
    )
    .await;
    let viewer = seed_member(
        &pool,
        tenant,
        &format!("viewer-invf-{suffix}@example.eu"),
        "viewer",
        None,
    )
    .await;
    let sponsor_one_user = seed_member(
        &pool,
        tenant,
        &format!("sp1-invf-{suffix}@example.eu"),
        "sponsor",
        Some(sponsor_ids[0]),
    )
    .await;
    let sponsor_two_user = seed_member(
        &pool,
        tenant,
        &format!("sp2-invf-{suffix}@example.eu"),
        "sponsor",
        Some(sponsor_ids[1]),
    )
    .await;

    Harness {
        app,
        owner_cookie: cookie(&pool, tenant, owner, &format!("invf-owner-{suffix}")).await,
        viewer_cookie: cookie(&pool, tenant, viewer, &format!("invf-viewer-{suffix}")).await,
        sponsor_one_cookie: cookie(
            &pool,
            tenant,
            sponsor_one_user,
            &format!("invf-sp1-{suffix}"),
        )
        .await,
        sponsor_two_cookie: cookie(
            &pool,
            tenant,
            sponsor_two_user,
            &format!("invf-sp2-{suffix}"),
        )
        .await,
        pool,
        tenant,
        shop_id,
        sponsor_one: sponsor_ids[0],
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

async fn post_generate(
    h: &Harness,
    cookie: &str,
    sponsor_id: i64,
    start: &str,
    end: &str,
) -> (StatusCode, HeaderMap, String) {
    call(
        &h.app,
        Method::POST,
        "/invoices/generate",
        cookie,
        Some(&format!(
            "shop_id={}&sponsor_id={sponsor_id}&period_start={start}&period_end={end}",
            h.shop_id
        )),
    )
    .await
}

fn invoice_id_from(headers: &HeaderMap) -> i64 {
    headers
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|location| location.strip_prefix("/invoices/"))
        .and_then(|id| id.parse().ok())
        .expect("a redirect to the issued invoice")
}

async fn seed_campaign(
    pool: &PgPool,
    tenant: i64,
    shop_id: i64,
    sponsor_id: i64,
    name: &str,
    budget_minor: i64,
) -> i64 {
    let mut tx = sc_db::begin_tenant_tx(pool, TenantId(tenant))
        .await
        .expect("tenant tx");
    let campaign_id: i64 = sqlx::query_scalar(
        "INSERT INTO campaigns (tenant_id, shop_id, sponsor_id, name, kind, pricing_model, \
         unit_rate_minor, budget_minor, currency, state) \
         VALUES ($1, $2, $3, $4, 'sponsor', 'cpm', 15000, $5, 'CZK', 'live') RETURNING id",
    )
    .bind(tenant)
    .bind(shop_id)
    .bind(sponsor_id)
    .bind(name)
    .bind(budget_minor)
    .fetch_one(&mut *tx)
    .await
    .expect("seed campaign");
    tx.commit().await.expect("commit campaign");
    campaign_id
}

/// Freezes one sponsor-day through the production close path, one `(campaign, verified gross)`
/// pair per campaign, so the per-campaign charges and caps are the ones a real close writes.
async fn freeze_day(
    pool: &PgPool,
    tenant: i64,
    shop_id: i64,
    sponsor_id: i64,
    billing_day: NaiveDate,
    campaigns: &[(i64, i64)],
) {
    let input = CloseSponsorDayWithCampaignsInput {
        shop_id,
        sponsor_id,
        billing_day,
        currency: "CZK".to_string(),
        campaigns: campaigns
            .iter()
            .map(
                |&(campaign_id, verified_gross_minor)| CampaignDayCloseInput {
                    campaign_id,
                    valid_renders: 1,
                    valid_viewables: 1,
                    confirmed_clicks: 0,
                    verified_gross_minor,
                    currency: "CZK".to_string(),
                },
            )
            .collect(),
        unpriced_renders: 0,
        unpriced_viewables: 0,
        unpriced_clicks: 0,
    };
    assert!(
        freeze_sponsor_day_with_campaigns(pool, TenantId(tenant), &input)
            .await
            .expect("freeze the sponsor-day"),
        "the day froze"
    );
}

#[allow(clippy::too_many_arguments)]
async fn insert_ledger(
    pool: &PgPool,
    tenant: i64,
    shop_id: i64,
    sponsor_id: i64,
    campaign_id: Option<i64>,
    billing_day: Option<NaiveDate>,
    entry_type: &str,
    amount_minor: i64,
    currency: &str,
    reference_id: &str,
) {
    let mut tx = sc_db::begin_tenant_tx(pool, TenantId(tenant))
        .await
        .expect("tenant tx");
    sqlx::query(
        "INSERT INTO billing_ledger \
         (tenant_id, shop_id, sponsor_id, campaign_id, billing_day, entry_type, amount_minor, \
          currency, reference_id, note) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'fixture')",
    )
    .bind(tenant)
    .bind(shop_id)
    .bind(sponsor_id)
    .bind(campaign_id)
    .bind(billing_day)
    .bind(entry_type)
    .bind(amount_minor)
    .bind(currency)
    .bind(reference_id)
    .execute(&mut *tx)
    .await
    .expect("insert a ledger fixture");
    tx.commit().await.expect("commit ledger fixture");
}

fn day(text: &str) -> NaiveDate {
    NaiveDate::parse_from_str(text, "%Y-%m-%d").expect("date")
}

#[derive(Debug)]
struct CsvRow {
    line_kind: String,
    reference: String,
    amount_minor: i64,
}

fn parse_csv(body: &str) -> Vec<CsvRow> {
    body.lines()
        .skip(1)
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let cells: Vec<&str> = line.split(',').collect();
            CsvRow {
                line_kind: cells[4].trim_matches('"').to_string(),
                reference: cells[5].trim_matches('"').to_string(),
                amount_minor: cells[7]
                    .trim_matches('"')
                    .parse()
                    .expect("amount_minor is an integer"),
            }
        })
        .collect()
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL/CLICKHOUSE_* set"]
async fn a_multi_campaign_period_sums_its_own_campaign_lines_and_nothing_outside_it() {
    let h = harness().await;
    let capped = seed_campaign(
        &h.pool,
        h.tenant,
        h.shop_id,
        h.sponsor_one,
        "Capped",
        10_000,
    )
    .await;
    let uncapped = seed_campaign(&h.pool, h.tenant, h.shop_id, h.sponsor_one, "Uncapped", 0).await;
    let idle = seed_campaign(&h.pool, h.tenant, h.shop_id, h.sponsor_one, "Idle", 0).await;

    freeze_day(
        &h.pool,
        h.tenant,
        h.shop_id,
        h.sponsor_one,
        day("2026-10-10"),
        &[(capped, 15_000), (uncapped, 3_000), (idle, 0)],
    )
    .await;
    freeze_day(
        &h.pool,
        h.tenant,
        h.shop_id,
        h.sponsor_one,
        day("2026-09-30"),
        &[(uncapped, 7_000)],
    )
    .await;
    freeze_day(
        &h.pool,
        h.tenant,
        h.shop_id,
        h.sponsor_one,
        day("2026-11-01"),
        &[(uncapped, 4_000)],
    )
    .await;

    let (status, headers, _) = post_generate(
        &h,
        &h.owner_cookie,
        h.sponsor_one,
        "2026-10-01",
        "2026-10-31",
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let invoice_id = invoice_id_from(&headers);

    let invoice = get_invoice(&h.pool, TenantId(h.tenant), invoice_id, None)
        .await
        .expect("get invoice")
        .expect("the invoice exists");
    assert_eq!(
        invoice.subtotal_minor, 13_000,
        "10,000 capped plus 3,000 uncapped"
    );
    assert_eq!(invoice.credits_minor, 0);
    assert_eq!(invoice.total_minor, 13_000);

    let lines = list_invoice_lines(&h.pool, TenantId(h.tenant), invoice_id)
        .await
        .expect("list lines");
    assert_eq!(
        lines.len(),
        2,
        "only the in-period campaign days are invoiced"
    );
    assert!(lines.iter().all(|line| line.line_kind == "usage_charge"));
    let line_sum: i64 = lines.iter().map(|line| line.amount_minor).sum();
    assert_eq!(
        line_sum, invoice.subtotal_minor,
        "lines add up to the subtotal"
    );
    let mut campaigns: Vec<i64> = lines.iter().filter_map(|line| line.campaign_id).collect();
    campaigns.sort_unstable();
    assert_eq!(campaigns, vec![capped.min(uncapped), capped.max(uncapped)]);
    assert!(lines
        .iter()
        .all(|line| line.billing_day == Some(day("2026-10-10"))));
    assert!(
        lines
            .iter()
            .all(|line| !line.reference_id.contains("2026-09-30")
                && !line.reference_id.contains("2026-11-01")),
        "entries outside the period never reach the invoice"
    );

    let totals = ledger_period_totals(
        &h.pool,
        TenantId(h.tenant),
        h.shop_id,
        h.sponsor_one,
        day("2026-10-01"),
        day("2026-10-31"),
    )
    .await
    .expect("period totals");
    assert_eq!(
        totals.subtotal_minor, invoice.subtotal_minor,
        "ledger and invoice agree"
    );
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL/CLICKHOUSE_* set"]
async fn repeated_generation_keeps_the_issued_invoice_after_a_later_credit_arrives() {
    let h = harness().await;
    let uncapped = seed_campaign(&h.pool, h.tenant, h.shop_id, h.sponsor_one, "Uncapped", 0).await;
    freeze_day(
        &h.pool,
        h.tenant,
        h.shop_id,
        h.sponsor_one,
        day("2026-10-10"),
        &[(uncapped, 5_000)],
    )
    .await;

    let (status, headers, _) = post_generate(
        &h,
        &h.owner_cookie,
        h.sponsor_one,
        "2026-10-01",
        "2026-10-31",
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let issued_id = invoice_id_from(&headers);

    append_campaign_ledger_credit(
        &h.pool,
        TenantId(h.tenant),
        h.shop_id,
        h.sponsor_one,
        uncapped,
        day("2026-10-10"),
        2_000,
        "CZK",
        &campaign_late_ivt_reference(h.shop_id, h.sponsor_one, uncapped, day("2026-10-10"), 1),
        "late SIVT finding after the invoice was issued",
    )
    .await
    .expect("append a late credit");

    let (status, headers, _) = post_generate(
        &h,
        &h.owner_cookie,
        h.sponsor_one,
        "2026-10-01",
        "2026-10-31",
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        invoice_id_from(&headers),
        issued_id,
        "a repeat issue action returns the original invoice"
    );

    let invoices = list_invoices(&h.pool, TenantId(h.tenant), h.shop_id, None)
        .await
        .expect("list invoices");
    assert_eq!(invoices.len(), 1, "no second invoice for the period");
    assert_eq!(
        invoices[0].total_minor, 5_000,
        "the issued amount is unchanged"
    );
    assert_eq!(
        invoices[0].credits_minor, 0,
        "the late credit never edits the invoice"
    );
    let lines = list_invoice_lines(&h.pool, TenantId(h.tenant), issued_id)
        .await
        .expect("list lines");
    assert_eq!(lines.len(), 1);

    let ledger = ledger_period_totals(
        &h.pool,
        TenantId(h.tenant),
        h.shop_id,
        h.sponsor_one,
        day("2026-10-01"),
        day("2026-10-31"),
    )
    .await
    .expect("period totals");
    assert_eq!(
        ledger.credits_minor, 2_000,
        "the credit lives in the ledger for the next period"
    );
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL/CLICKHOUSE_* set"]
async fn a_pre_issue_credit_reconciles_across_database_html_and_csv() {
    let h = harness().await;
    let capped = seed_campaign(
        &h.pool,
        h.tenant,
        h.shop_id,
        h.sponsor_one,
        "Capped",
        10_000,
    )
    .await;
    let uncapped = seed_campaign(&h.pool, h.tenant, h.shop_id, h.sponsor_one, "Uncapped", 0).await;
    freeze_day(
        &h.pool,
        h.tenant,
        h.shop_id,
        h.sponsor_one,
        day("2026-10-10"),
        &[(capped, 15_000), (uncapped, 3_000)],
    )
    .await;
    append_campaign_ledger_credit(
        &h.pool,
        TenantId(h.tenant),
        h.shop_id,
        h.sponsor_one,
        capped,
        day("2026-10-10"),
        1_500,
        "CZK",
        &campaign_late_ivt_reference(h.shop_id, h.sponsor_one, capped, day("2026-10-10"), 1),
        "late SIVT finding before issue",
    )
    .await
    .expect("append a pre-issue credit");

    let (status, headers, _) = post_generate(
        &h,
        &h.owner_cookie,
        h.sponsor_one,
        "2026-10-01",
        "2026-10-31",
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let invoice_id = invoice_id_from(&headers);

    let invoice = get_invoice(&h.pool, TenantId(h.tenant), invoice_id, None)
        .await
        .expect("get invoice")
        .expect("exists");
    assert_eq!(invoice.subtotal_minor, 13_000);
    assert_eq!(invoice.credits_minor, 1_500);
    assert_eq!(invoice.total_minor, 11_500);
    assert_eq!(
        invoice.subtotal_minor - invoice.credits_minor,
        invoice.total_minor,
        "subtotal minus credits is the total"
    );

    let period = ledger_period_totals(
        &h.pool,
        TenantId(h.tenant),
        h.shop_id,
        h.sponsor_one,
        day("2026-10-01"),
        day("2026-10-31"),
    )
    .await
    .expect("period totals");
    assert_eq!(period.subtotal_minor, invoice.subtotal_minor);
    assert_eq!(period.credits_minor, invoice.credits_minor);
    assert_eq!(period.total_minor(), invoice.total_minor);

    let uri = format!("/invoices/{invoice_id}");
    let (status, _, html) = call(&h.app, Method::GET, &uri, &h.owner_cookie, None).await;
    assert_eq!(status, StatusCode::OK);
    for amount in [
        invoice.subtotal_minor,
        invoice.credits_minor,
        invoice.total_minor,
    ] {
        assert!(
            html.contains(&sc_api::format_money(amount, "CZK")),
            "the HTML shows {amount} minor units"
        );
    }

    let (status, _, csv) = call(
        &h.app,
        Method::GET,
        &format!("{uri}/export.csv?format=csv_rfc"),
        &h.owner_cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let rows = parse_csv(&csv);
    let usage_sum: i64 = rows
        .iter()
        .filter(|row| row.line_kind == "usage_charge")
        .map(|row| row.amount_minor)
        .sum();
    let credit_sum: i64 = rows
        .iter()
        .filter(|row| row.line_kind == "credit")
        .map(|row| row.amount_minor)
        .sum();
    let total_row = rows
        .iter()
        .find(|row| row.line_kind == "total")
        .expect("the CSV closes with a total row");
    assert_eq!(
        usage_sum, invoice.subtotal_minor,
        "CSV usage lines sum to the subtotal"
    );
    assert_eq!(
        credit_sum, invoice.credits_minor,
        "CSV credit lines sum to the credits"
    );
    assert_eq!(
        total_row.amount_minor, invoice.total_minor,
        "CSV total is the stored total"
    );
    assert!(
        rows.iter()
            .any(|row| row.reference.contains(&campaign_usage_reference(
                h.shop_id,
                h.sponsor_one,
                capped,
                day("2026-10-10")
            ))),
        "the capped campaign's charge is itemised by reference"
    );
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL/CLICKHOUSE_* set"]
async fn a_legacy_sponsor_only_entry_renders_as_a_sponsor_level_line() {
    let h = harness().await;
    let reference = format!("usage:legacy-{}", uuid::Uuid::new_v4().simple());
    insert_ledger(
        &h.pool,
        h.tenant,
        h.shop_id,
        h.sponsor_one,
        None,
        None,
        "charge",
        900,
        "CZK",
        &reference,
    )
    .await;

    let today = Utc::now().date_naive();
    let (status, headers, _) = post_generate(
        &h,
        &h.owner_cookie,
        h.sponsor_one,
        &(today - Duration::days(30)).to_string(),
        &(today + Duration::days(1)).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let invoice_id = invoice_id_from(&headers);

    let lines = list_invoice_lines(&h.pool, TenantId(h.tenant), invoice_id)
        .await
        .expect("list lines");
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].line_kind, "usage_charge");
    assert_eq!(lines[0].reference_id, reference);
    assert_eq!(lines[0].campaign_id, None, "a legacy line has no campaign");
    assert_eq!(
        lines[0].billing_day, None,
        "a legacy line has no billing day"
    );
    assert_eq!(lines[0].amount_minor, 900);

    let (status, _, html) = call(
        &h.app,
        Method::GET,
        &format!("/invoices/{invoice_id}"),
        &h.owner_cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains(&reference), "the legacy line is rendered");
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL/CLICKHOUSE_* set"]
async fn sponsor_sessions_are_scoped_and_bad_periods_are_refused() {
    let h = harness().await;
    let uncapped = seed_campaign(&h.pool, h.tenant, h.shop_id, h.sponsor_one, "Uncapped", 0).await;
    freeze_day(
        &h.pool,
        h.tenant,
        h.shop_id,
        h.sponsor_one,
        day("2026-10-10"),
        &[(uncapped, 3_000)],
    )
    .await;

    let (status, headers, _) = post_generate(
        &h,
        &h.owner_cookie,
        h.sponsor_one,
        "2026-10-01",
        "2026-10-31",
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let invoice_id = invoice_id_from(&headers);
    let uri = format!("/invoices/{invoice_id}");
    let csv_uri = format!("{uri}/export.csv");

    let (status, _, _) = call(&h.app, Method::GET, &uri, &h.sponsor_one_cookie, None).await;
    assert_eq!(status, StatusCode::OK, "a sponsor reads its own invoice");
    let (status, _, _) = call(&h.app, Method::GET, &csv_uri, &h.sponsor_one_cookie, None).await;
    assert_eq!(status, StatusCode::OK, "a sponsor exports its own invoice");

    let (status, _, _) = call(&h.app, Method::GET, &uri, &h.sponsor_two_cookie, None).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "another sponsor cannot see it"
    );
    let (status, _, _) = call(&h.app, Method::GET, &csv_uri, &h.sponsor_two_cookie, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "nor export it");

    for cookie in [&h.sponsor_one_cookie, &h.viewer_cookie] {
        let (status, _, _) =
            post_generate(&h, cookie, h.sponsor_one, "2026-10-01", "2026-10-31").await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "only owner and admin issue invoices"
        );
    }

    freeze_day(
        &h.pool,
        h.tenant,
        h.shop_id,
        h.sponsor_one,
        day("2026-12-05"),
        &[(uncapped, 1_000)],
    )
    .await;
    insert_ledger(
        &h.pool,
        h.tenant,
        h.shop_id,
        h.sponsor_one,
        Some(uncapped),
        Some(day("2026-12-06")),
        "charge",
        500,
        "EUR",
        &format!("usage:mixed-{}", uuid::Uuid::new_v4().simple()),
    )
    .await;
    let (status, _, _) = post_generate(
        &h,
        &h.owner_cookie,
        h.sponsor_one,
        "2026-12-01",
        "2026-12-31",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "mixed currencies are refused"
    );
    assert!(
        get_invoice_for_period(
            &h.pool,
            TenantId(h.tenant),
            h.shop_id,
            h.sponsor_one,
            day("2026-12-01"),
            day("2026-12-31"),
        )
        .await
        .expect("period lookup")
        .is_none(),
        "a refused period creates no invoice"
    );

    let (status, _, _) = post_generate(
        &h,
        &h.owner_cookie,
        h.sponsor_one,
        "2027-01-01",
        "2027-01-31",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "an empty period is refused"
    );
}
