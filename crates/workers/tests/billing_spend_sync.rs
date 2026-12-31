//! Live Postgres + ClickHouse reconciliation of billed spend across the close, the late-IVT credit,
//! the spend sync and the report.
//!
//! Run with: `cargo test -p sc-workers --test billing_spend_sync -- --ignored` (CI `integration` job).

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use sc_analytics::billing_spend::query_campaign_spend_minor;
use sc_analytics::compiler::{FilterOp, ReportFilter, ReportQuery};
use sc_analytics::reports::run_report_json;
use sc_core::event::{
    ConsentState, ConsentStringStatus, DecisionSource, DeviceClass, Event, EventType, Format,
    GdprApplies, PageType, TrafficClass,
};
use sc_core::TenantId;
use sc_db::repos::billing::{
    list_campaign_billing_spend_for_shop, list_campaign_usage_snapshots_for_day,
    list_ledger_entries,
};
use sc_workers::billing::{
    close_due_days_with, issue_late_ivt_credits_at, sync_billing_spend_for_shop,
    sync_recent_billing_spend, BillingCloseOptions, SPEND_SYNC_LOOKBACK_DAYS,
};
use serde_json::{Map, Value};
use sqlx::PgPool;
use uuid::Uuid;

async fn connect() -> PgPool {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let pool = sc_db::connect(&url, 4).await.expect("connect");
    sc_db::run_migrations(&pool).await.expect("migrations");
    pool
}

fn clickhouse() -> clickhouse::Client {
    sc_analytics::ClickHouseConfig::from_env().client()
}

fn without_sivt_gate() -> BillingCloseOptions {
    BillingCloseOptions {
        require_sivt_complete: false,
    }
}

fn billing_day_ago(days_ago: i64) -> NaiveDate {
    Utc::now().date_naive() - chrono::Duration::days(days_ago)
}

fn noon_on(day: NaiveDate) -> DateTime<Utc> {
    Utc.from_utc_datetime(&day.and_hms_opt(12, 0, 0).expect("noon"))
}

fn close_instant_for(day: NaiveDate) -> DateTime<Utc> {
    Utc.from_utc_datetime(
        &(day + chrono::Duration::days(1))
            .and_hms_opt(8, 0, 0)
            .expect("close instant"),
    )
}

/// One CZK shop with one sponsor and one live campaign per `(pricing model, unit rate)` spec.
async fn seeded_shop(pool: &PgPool, specs: &[(&str, i64)]) -> (TenantId, i64, i64, Vec<i64>) {
    let suffix = Uuid::new_v4().simple().to_string();
    let tenant_id: i64 =
        sqlx::query_scalar("INSERT INTO orgs (name, slug) VALUES ($1, $1) RETURNING id")
            .bind(format!("spend-sync-{suffix}"))
            .fetch_one(pool)
            .await
            .expect("seed org");
    let tenant = TenantId(tenant_id);
    let mut tx = sc_db::begin_tenant_tx(pool, tenant)
        .await
        .expect("tenant tx");
    let shop_id: i64 = sqlx::query_scalar(
        "INSERT INTO shops (tenant_id, platform, external_id, time_zone, currency) \
         VALUES ($1, 'shoptet', $2, 'Europe/Prague', 'CZK') RETURNING id",
    )
    .bind(tenant_id)
    .bind(format!("eshop-spend-{suffix}"))
    .fetch_one(&mut *tx)
    .await
    .expect("seed shop");
    let sponsor_id: i64 = sqlx::query_scalar(
        "INSERT INTO sponsors (tenant_id, shop_id, name, advertiser_name, payer_name) \
         VALUES ($1, $2, 'Spend Sponsor', 'Spend Sponsor s.r.o.', 'Spend Sponsor s.r.o.') \
         RETURNING id",
    )
    .bind(tenant_id)
    .bind(shop_id)
    .fetch_one(&mut *tx)
    .await
    .expect("seed sponsor");

    let mut campaigns = Vec::with_capacity(specs.len());
    for (index, (model, rate)) in specs.iter().enumerate() {
        let campaign_id: i64 = sqlx::query_scalar(
            "INSERT INTO campaigns (tenant_id, shop_id, sponsor_id, name, kind, pricing_model, \
             unit_rate_minor, currency, state) \
             VALUES ($1, $2, $3, $4, 'sponsor', $5, $6, 'CZK', 'live') RETURNING id",
        )
        .bind(tenant_id)
        .bind(shop_id)
        .bind(sponsor_id)
        .bind(format!("Campaign {index}"))
        .bind(*model)
        .bind(*rate)
        .fetch_one(&mut *tx)
        .await
        .expect("seed campaign");
        campaigns.push(campaign_id);
    }
    tx.commit().await.expect("commit seed");
    (tenant, shop_id, sponsor_id, campaigns)
}

#[allow(clippy::too_many_arguments)]
fn billing_event(
    tenant: u64,
    shop: u64,
    sponsor: u64,
    campaign: u64,
    impression: Uuid,
    event_type: EventType,
    at_time: DateTime<Utc>,
) -> Event {
    Event {
        schema_version: 1,
        event_id: Uuid::now_v7(),
        event_time: at_time,
        client_time: at_time,
        tenant_id: tenant,
        shop_id: shop,
        event_type,
        placement_id: 5,
        format: Format::InGridSponsored,
        campaign_id: campaign,
        line_item_id: 30,
        creative_id: 40,
        sponsor_id: sponsor,
        product_id: "guid-123".to_string(),
        slot_index: 0,
        impression_id: impression,
        page_type: PageType::Product,
        page_path: "/produkt/bezecke-boty".to_string(),
        device_class: DeviceClass::Desktop,
        viewport_w: 1440,
        country: "CZ".to_string(),
        traffic_source: "direct".to_string(),
        consent_state: ConsentState::Denied,
        gdpr_applies: GdprApplies::Yes,
        consent_string_status: ConsentStringStatus::None,
        cmp_id: 0,
        personal_data_allowed: false,
        visitor_id: None,
        session_id: None,
        ivt_flags: 0,
        traffic_class: TrafficClass::Valid,
        decision_source: DecisionSource::Static,
        order_id: String::new(),
        revenue_minor: 0,
        currency: "CZK".to_string(),
        verified: false,
        sdk_version: "0.1.0".to_string(),
        setup_version: 1,
        creative_hash: "sha256-abc123".to_string(),
        propensity: 1.0,
    }
}

async fn publish_viewables(
    ch: &clickhouse::Client,
    tenant: TenantId,
    shop_id: i64,
    sponsor_id: i64,
    campaign_id: i64,
    at: DateTime<Utc>,
    count: usize,
) {
    let tenant_u64 = u64::try_from(tenant.as_i64()).expect("tenant u64");
    let events: Vec<Event> = (0..count)
        .map(|_| {
            billing_event(
                tenant_u64,
                u64::try_from(shop_id).expect("shop u64"),
                u64::try_from(sponsor_id).expect("sponsor u64"),
                u64::try_from(campaign_id).expect("campaign u64"),
                Uuid::now_v7(),
                EventType::Viewable,
                at,
            )
        })
        .collect();
    sc_analytics::insert_events_batch(ch, &events, &format!("spend-view-{}", Uuid::now_v7()))
        .await
        .expect("insert viewables");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
}

async fn publish_confirmed_clicks(
    ch: &clickhouse::Client,
    tenant: TenantId,
    shop_id: i64,
    sponsor_id: i64,
    campaign_id: i64,
    at: DateTime<Utc>,
    count: usize,
) {
    let tenant_u64 = u64::try_from(tenant.as_i64()).expect("tenant u64");
    let shop_u64 = u64::try_from(shop_id).expect("shop u64");
    let mut events = Vec::with_capacity(count * 2);
    for _ in 0..count {
        let impression = Uuid::now_v7();
        events.push(billing_event(
            tenant_u64,
            shop_u64,
            u64::try_from(sponsor_id).expect("sponsor u64"),
            u64::try_from(campaign_id).expect("campaign u64"),
            impression,
            EventType::Click,
            at,
        ));
        // Landings from the same-tab handoff carry the campaign; direct `#sc=` landings do not,
        // which leaves per-campaign verified clicks undercounted (see the report's edge cases).
        events.push(billing_event(
            tenant_u64,
            shop_u64,
            u64::try_from(sponsor_id).expect("sponsor u64"),
            u64::try_from(campaign_id).expect("campaign u64"),
            impression,
            EventType::Landing,
            at + chrono::Duration::seconds(4),
        ));
    }
    sc_analytics::insert_events_batch(ch, &events, &format!("spend-click-{}", Uuid::now_v7()))
        .await
        .expect("insert clicks");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
}

#[derive(Debug, clickhouse::Row, serde::Deserialize)]
struct LabelCandidate {
    #[serde(with = "clickhouse::serde::uuid")]
    event_id: Uuid,
    #[serde(with = "clickhouse::serde::chrono::datetime64::millis")]
    event_time: DateTime<Utc>,
}

/// Labels the first `limit` `viewable` events of one campaign as SIVT after the freeze, so the next
/// late-IVT pass sees them as findings that arrived after the day closed.
async fn label_late_viewables(
    ch: &clickhouse::Client,
    tenant: TenantId,
    shop_id: i64,
    campaign_id: i64,
    limit: usize,
) {
    let candidates: Vec<LabelCandidate> = ch
        .query(&format!(
            "SELECT event_id, event_time FROM events FINAL \
             WHERE tenant_id = ? AND shop_id = ? AND campaign_id = ? AND event_type = 'viewable' \
             ORDER BY event_id LIMIT {limit}"
        ))
        .bind(u64::try_from(tenant.as_i64()).expect("tenant u64"))
        .bind(u64::try_from(shop_id).expect("shop u64"))
        .bind(u64::try_from(campaign_id).expect("campaign u64"))
        .fetch_all()
        .await
        .expect("read the candidate viewables");
    assert_eq!(
        candidates.len(),
        limit,
        "the fixture published enough viewables"
    );

    let findings: Vec<sc_analytics::traffic_quality::SivtFindingRow> = candidates
        .into_iter()
        .map(|candidate| sc_analytics::traffic_quality::SivtFindingRow {
            event_id: candidate.event_id,
            event_time: candidate.event_time,
            sivt_reason: "fast_click".to_string(),
        })
        .collect();
    sc_analytics::traffic_quality::insert_sivt_labels(
        ch,
        tenant,
        shop_id,
        &findings,
        sc_workers::sivt::RULE_VERSION,
    )
    .await
    .expect("label the late findings");
}

fn int(row: &Map<String, Value>, key: &str) -> Option<i64> {
    match row.get(key)? {
        Value::Null => None,
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text.parse().ok(),
        _ => None,
    }
}

fn campaign_day_query(day: NaiveDate, sponsor_id: i64, shop_id: i64) -> ReportQuery {
    let from = Utc.from_utc_datetime(&day.and_hms_opt(0, 0, 0).expect("midnight"));
    ReportQuery {
        metrics: vec!["spend_minor".to_string(), "cpc_minor".to_string()],
        dimensions: vec!["campaign_id".to_string()],
        filters: vec![
            ReportFilter {
                dimension: "sponsor_id".to_string(),
                op: FilterOp::Eq,
                values: vec![sponsor_id.to_string()],
            },
            ReportFilter {
                dimension: "shop_id".to_string(),
                op: FilterOp::Eq,
                values: vec![shop_id.to_string()],
            },
        ],
        from,
        to: from + chrono::Duration::days(1),
        time_zone: "UTC".to_string(),
        exclude_ivt: true,
        limit: 1_000,
        comparison: None,
    }
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL and CLICKHOUSE_URL set"]
async fn a_closed_day_with_a_late_credit_reconciles_postgres_clickhouse_and_the_report() {
    let pool = connect().await;
    let ch = clickhouse();
    let (cpm_model, cpc_model) = (("cpm", 15_000), ("cpc", 450));
    let (tenant, shop_id, sponsor_id, campaigns) =
        seeded_shop(&pool, &[cpm_model, cpc_model]).await;
    let (cpm_campaign, cpc_campaign) = (campaigns[0], campaigns[1]);
    let day = billing_day_ago(5);

    publish_viewables(
        &ch,
        tenant,
        shop_id,
        sponsor_id,
        cpm_campaign,
        noon_on(day),
        1_000,
    )
    .await;
    publish_confirmed_clicks(
        &ch,
        tenant,
        shop_id,
        sponsor_id,
        cpc_campaign,
        noon_on(day),
        10,
    )
    .await;

    close_due_days_with(&pool, &ch, close_instant_for(day), without_sivt_gate())
        .await
        .expect("billing close");

    let frozen = list_campaign_usage_snapshots_for_day(&pool, tenant, shop_id, sponsor_id, day)
        .await
        .expect("frozen campaign rows");
    let frozen_gross = |campaign: i64| {
        frozen
            .iter()
            .find(|row| row.campaign_id == campaign)
            .expect("the campaign froze for the day")
            .billed_gross_minor
    };
    assert_eq!(
        frozen_gross(cpm_campaign),
        15_000,
        "1,000 viewables at 15,000 per 1,000"
    );
    assert_eq!(
        frozen_gross(cpc_campaign),
        4_500,
        "10 confirmed clicks at 450"
    );

    assert_eq!(
        query_campaign_spend_minor(&ch, tenant, shop_id, cpm_campaign, day)
            .await
            .expect("read"),
        Some(15_000),
        "the close itself syncs the frozen day to ClickHouse"
    );

    label_late_viewables(&ch, tenant, shop_id, cpm_campaign, 100).await;
    issue_late_ivt_credits_at(&pool, &ch, close_instant_for(day), 3)
        .await
        .expect("late-IVT credit pass");

    let first = sync_billing_spend_for_shop(&pool, &ch, tenant, shop_id, day)
        .await
        .expect("first sync");
    let second = sync_billing_spend_for_shop(&pool, &ch, tenant, shop_id, day)
        .await
        .expect("second sync");
    assert_eq!(first, 2, "one row per frozen campaign-day");
    assert_eq!(second, first, "a repeated sync rewrites the same rows");
    sync_recent_billing_spend(&pool, &ch, close_instant_for(day), SPEND_SYNC_LOOKBACK_DAYS)
        .await
        .expect("periodic sync");

    let postgres = list_campaign_billing_spend_for_shop(&pool, tenant, shop_id, day)
        .await
        .expect("postgres spend");
    assert_eq!(postgres.len(), 2);
    let ledger = list_ledger_entries(&pool, tenant, shop_id)
        .await
        .expect("ledger");
    let credited_on = |campaign: i64| -> i64 {
        ledger
            .iter()
            .filter(|entry| {
                entry.entry_type == "credit"
                    && entry.campaign_id == Some(campaign)
                    && entry.billing_day == Some(day)
            })
            .map(|entry| entry.amount_minor)
            .sum()
    };

    let cpm_row = postgres
        .iter()
        .find(|row| row.campaign_id == cpm_campaign)
        .expect("cpm row");
    assert_eq!(cpm_row.gross_minor, 15_000);
    assert_eq!(
        cpm_row.credits_minor, 1_500,
        "100 late viewables at 15,000 per 1,000"
    );
    assert_eq!(cpm_row.credits_minor, credited_on(cpm_campaign));
    assert_eq!(cpm_row.net_spend_minor, 13_500);
    assert_eq!(
        cpm_row.net_spend_minor,
        cpm_row.gross_minor - credited_on(cpm_campaign)
    );

    let cpc_row = postgres
        .iter()
        .find(|row| row.campaign_id == cpc_campaign)
        .expect("cpc row");
    assert_eq!(cpc_row.credits_minor, 0);
    assert_eq!(cpc_row.net_spend_minor, 4_500);

    for row in &postgres {
        assert_eq!(
            query_campaign_spend_minor(&ch, tenant, shop_id, row.campaign_id, day)
                .await
                .expect("clickhouse spend"),
            Some(row.net_spend_minor),
            "ClickHouse holds exactly the Postgres net for campaign {}",
            row.campaign_id
        );
    }

    let result = run_report_json(&ch, tenant, &campaign_day_query(day, sponsor_id, shop_id))
        .await
        .expect("report");
    let spend_of = |campaign: i64| -> i64 {
        result
            .rows
            .iter()
            .find(|row| int(row, "campaign_id") == Some(campaign))
            .and_then(|row| int(row, "spend_minor"))
            .expect("the report carries the settled spend")
    };
    assert_eq!(spend_of(cpm_campaign), cpm_row.net_spend_minor);
    assert_eq!(spend_of(cpc_campaign), cpc_row.net_spend_minor);

    let cpc_report = result
        .rows
        .iter()
        .find(|row| int(row, "campaign_id") == Some(cpc_campaign))
        .expect("cpc report row");
    assert_eq!(
        int(cpc_report, "cpc_minor"),
        Some(450),
        "4,500 over 10 confirmed clicks"
    );
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL and CLICKHOUSE_URL set"]
async fn an_unsettled_campaign_day_is_absent_from_the_spend_table_and_reports_null() {
    let pool = connect().await;
    let ch = clickhouse();
    let (tenant, shop_id, sponsor_id, campaigns) = seeded_shop(&pool, &[("cpm", 15_000)]).await;
    let campaign = campaigns[0];
    let day = billing_day_ago(4);

    publish_viewables(
        &ch,
        tenant,
        shop_id,
        sponsor_id,
        campaign,
        noon_on(day),
        100,
    )
    .await;

    sync_recent_billing_spend(&pool, &ch, close_instant_for(day), SPEND_SYNC_LOOKBACK_DAYS)
        .await
        .expect("sync before any close");
    assert_eq!(
        query_campaign_spend_minor(&ch, tenant, shop_id, campaign, day)
            .await
            .expect("read"),
        None,
        "no frozen row means no settled spend, not zero"
    );

    let result = run_report_json(&ch, tenant, &campaign_day_query(day, sponsor_id, shop_id))
        .await
        .expect("report");
    let row = result
        .rows
        .iter()
        .find(|row| int(row, "campaign_id") == Some(campaign))
        .expect("the activity still shows the campaign-day");
    assert_eq!(int(row, "spend_minor"), None, "unsettled spend is NULL");
}
