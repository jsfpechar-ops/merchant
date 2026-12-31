//! Live ClickHouse verification of the billed-spend report metrics (`0006_billing_spend_daily`).
//!
//! Run by the CI `integration` job: `cargo test -p sc-analytics --test billing_spend -- --ignored`.

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use sc_analytics::billing_spend::{
    net_spend_minor, query_campaign_spend_minor, query_spend_freshness, upsert_billing_spend_daily,
    BillingSpendDailyRow,
};
use sc_analytics::compiler::{FilterOp, ReportFilter, ReportQuery};
use sc_analytics::reports::run_report_json;
use sc_core::event::{
    ConsentState, ConsentStringStatus, DecisionSource, DeviceClass, Event, EventType, Format,
    GdprApplies, PageType, TrafficClass,
};
use sc_core::TenantId;
use serde_json::{Map, Value};
use uuid::Uuid;

fn client() -> clickhouse::Client {
    sc_analytics::ClickHouseConfig::from_env().client()
}

fn day_ago(days: i64) -> NaiveDate {
    Utc::now().date_naive() - chrono::Duration::days(days)
}

fn noon(day: NaiveDate) -> DateTime<Utc> {
    Utc.from_utc_datetime(&day.and_hms_opt(12, 0, 0).expect("noon"))
}

fn window(day: NaiveDate) -> (DateTime<Utc>, DateTime<Utc>) {
    let from = Utc.from_utc_datetime(&day.and_hms_opt(0, 0, 0).expect("midnight"));
    (from, from + chrono::Duration::days(1))
}

fn random_tenant() -> u64 {
    900_000 + (Uuid::new_v4().as_u128() % 90_000) as u64
}

fn event(
    tenant: u64,
    shop: u64,
    sponsor: u64,
    campaign: u64,
    event_type: EventType,
    at: DateTime<Utc>,
) -> Event {
    Event {
        schema_version: 1,
        event_id: Uuid::now_v7(),
        event_time: at,
        client_time: at,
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
        impression_id: Uuid::now_v7(),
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

fn purchase(
    tenant: u64,
    shop: u64,
    sponsor: u64,
    campaign: u64,
    at: DateTime<Utc>,
    order_id: &str,
    revenue_minor: i64,
) -> Event {
    let mut ev = event(tenant, shop, sponsor, campaign, EventType::Purchase, at);
    ev.order_id = order_id.to_string();
    ev.revenue_minor = revenue_minor;
    ev.verified = true;
    ev
}

async fn publish(client: &clickhouse::Client, events: &[Event]) {
    sc_analytics::insert_events_batch(client, events, &format!("spend-{}", Uuid::now_v7()))
        .await
        .expect("insert events");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
}

#[allow(clippy::too_many_arguments)]
fn spend_row(
    tenant: u64,
    shop: u64,
    sponsor: u64,
    campaign: u64,
    day: NaiveDate,
    gross: i64,
    credits: i64,
    version: u64,
) -> BillingSpendDailyRow {
    BillingSpendDailyRow {
        tenant_id: tenant,
        shop_id: shop,
        sponsor_id: sponsor,
        campaign_id: campaign,
        billing_day: sc_analytics::billing_spend::days_since_epoch(day).expect("days"),
        currency: "CZK".to_string(),
        gross_minor: gross,
        credits_minor: credits,
        net_spend_minor: net_spend_minor(gross, credits),
        version,
    }
}

fn report(
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    dimensions: &[&str],
    metrics: &[&str],
    filters: Vec<ReportFilter>,
) -> ReportQuery {
    ReportQuery {
        metrics: metrics.iter().map(|id| (*id).to_string()).collect(),
        dimensions: dimensions.iter().map(|id| (*id).to_string()).collect(),
        filters,
        from,
        to,
        time_zone: "UTC".to_string(),
        exclude_ivt: true,
        limit: 1_000,
        comparison: None,
    }
}

fn eq_filter(dimension: &str, value: u64) -> ReportFilter {
    ReportFilter {
        dimension: dimension.to_string(),
        op: FilterOp::Eq,
        values: vec![value.to_string()],
    }
}

fn int(row: &Map<String, Value>, key: &str) -> Option<i64> {
    match row.get(key)? {
        Value::Null => None,
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text.parse().ok(),
        _ => None,
    }
}

fn ratio(row: &Map<String, Value>, key: &str) -> Option<f64> {
    match row.get(key)? {
        Value::Null => None,
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.parse().ok(),
        _ => None,
    }
}

fn row_for<'a>(rows: &'a [Map<String, Value>], key: &str, id: u64) -> &'a Map<String, Value> {
    rows.iter()
        .find(|row| int(row, key) == Some(id as i64))
        .unwrap_or_else(|| panic!("no row for {key}={id}"))
}

#[tokio::test]
#[ignore = "requires live ClickHouse with CLICKHOUSE_URL set"]
async fn billed_spend_metrics_match_exact_verified_counts_and_net_spend() -> anyhow::Result<()> {
    let ch = client();
    let tenant = random_tenant();
    let shop = 1_000 + tenant % 1_000;
    let sponsor = 7;
    let (cpm_campaign, cpc_campaign) = (tenant * 10 + 1, tenant * 10 + 2);
    let day = day_ago(10);
    let (from, to) = window(day);

    let mut events = Vec::new();
    for _ in 0..1_000 {
        events.push(event(
            tenant,
            shop,
            sponsor,
            cpm_campaign,
            EventType::Viewable,
            noon(day),
        ));
    }
    for _ in 0..10 {
        events.push(event(
            tenant,
            shop,
            sponsor,
            cpc_campaign,
            EventType::Landing,
            noon(day),
        ));
    }
    for index in 0..5 {
        events.push(purchase(
            tenant,
            shop,
            sponsor,
            cpc_campaign,
            noon(day),
            &format!("order-{index}"),
            1_000,
        ));
    }
    publish(&ch, &events).await;

    upsert_billing_spend_daily(
        &ch,
        &[
            spend_row(tenant, shop, sponsor, cpm_campaign, day, 15_000, 0, 1),
            spend_row(tenant, shop, sponsor, cpc_campaign, day, 4_500, 0, 1),
        ],
    )
    .await?;

    let query = report(
        from,
        to,
        &["campaign_id"],
        &["spend_minor", "cpm_minor", "cpc_minor", "cpa_minor", "roas"],
        vec![eq_filter("sponsor_id", sponsor), eq_filter("shop_id", shop)],
    );
    let result = run_report_json(&ch, TenantId(tenant as i64), &query).await?;
    assert_eq!(result.rows.len(), 2);

    let cpm = row_for(&result.rows, "campaign_id", cpm_campaign);
    assert_eq!(int(cpm, "spend_minor"), Some(15_000));
    assert_eq!(
        int(cpm, "cpm_minor"),
        Some(15_000),
        "15,000 over 1,000 viewables"
    );
    assert_eq!(
        int(cpm, "cpc_minor"),
        None,
        "no confirmed click, so CPC is unknown"
    );
    assert_eq!(
        int(cpm, "cpa_minor"),
        None,
        "no verified purchase, so CPA is unknown"
    );
    assert_eq!(
        ratio(cpm, "roas"),
        Some(0.0),
        "settled spend with no revenue returns 0x"
    );

    let cpc = row_for(&result.rows, "campaign_id", cpc_campaign);
    assert_eq!(int(cpc, "spend_minor"), Some(4_500));
    assert_eq!(
        int(cpc, "cpm_minor"),
        None,
        "no viewable, so CPM is unknown"
    );
    assert_eq!(
        int(cpc, "cpc_minor"),
        Some(450),
        "4,500 over 10 confirmed clicks"
    );
    assert_eq!(
        int(cpc, "cpa_minor"),
        Some(900),
        "4,500 over 5 verified orders"
    );
    let roas = ratio(cpc, "roas").expect("roas is computable");
    assert!(
        (roas - 5_000.0 / 4_500.0).abs() < 1e-9,
        "5,000 revenue over 4,500 spend"
    );

    let stored = query_campaign_spend_minor(
        &ch,
        TenantId(tenant as i64),
        shop as i64,
        cpc_campaign as i64,
        day,
    )
    .await?;
    assert_eq!(stored, Some(4_500));
    Ok(())
}

#[tokio::test]
#[ignore = "requires live ClickHouse with CLICKHOUSE_URL set"]
async fn a_repeated_sync_is_idempotent_and_a_late_credit_converges_the_metrics(
) -> anyhow::Result<()> {
    let ch = client();
    let tenant = random_tenant();
    let shop = 1_000 + tenant % 1_000;
    let sponsor = 7;
    let campaign = tenant * 10 + 3;
    let day = day_ago(9);
    let (from, to) = window(day);

    let mut events = Vec::new();
    for _ in 0..10 {
        events.push(event(
            tenant,
            shop,
            sponsor,
            campaign,
            EventType::Landing,
            noon(day),
        ));
    }
    for index in 0..5 {
        events.push(purchase(
            tenant,
            shop,
            sponsor,
            campaign,
            noon(day),
            &format!("late-order-{index}"),
            1_000,
        ));
    }
    publish(&ch, &events).await;

    let initial = spend_row(tenant, shop, sponsor, campaign, day, 4_500, 0, 1_000);
    upsert_billing_spend_daily(&ch, std::slice::from_ref(&initial)).await?;
    upsert_billing_spend_daily(&ch, std::slice::from_ref(&initial)).await?;
    let tenant_id = TenantId(tenant as i64);
    assert_eq!(
        query_campaign_spend_minor(&ch, tenant_id, shop as i64, campaign as i64, day).await?,
        Some(4_500),
        "an identical re-sync does not change the settled value"
    );

    let before = run_report_json(
        &ch,
        tenant_id,
        &report(
            from,
            to,
            &["campaign_id"],
            &["spend_minor", "cpc_minor", "cpa_minor", "roas"],
            vec![],
        ),
    )
    .await?;
    let before_row = row_for(&before.rows, "campaign_id", campaign).clone();

    let credited = spend_row(tenant, shop, sponsor, campaign, day, 4_500, 500, 2_000);
    upsert_billing_spend_daily(&ch, std::slice::from_ref(&credited)).await?;
    let stale = spend_row(tenant, shop, sponsor, campaign, day, 4_500, 0, 1_000);
    upsert_billing_spend_daily(&ch, std::slice::from_ref(&stale)).await?;

    assert_eq!(
        query_campaign_spend_minor(&ch, tenant_id, shop as i64, campaign as i64, day).await?,
        Some(4_000),
        "the higher version wins even when a stale copy is written after it"
    );

    let after = run_report_json(
        &ch,
        tenant_id,
        &report(
            from,
            to,
            &["campaign_id"],
            &["spend_minor", "cpc_minor", "cpa_minor", "roas"],
            vec![],
        ),
    )
    .await?;
    let after_row = row_for(&after.rows, "campaign_id", campaign);
    assert_eq!(int(after_row, "spend_minor"), Some(4_000));
    assert!(int(after_row, "cpc_minor") < int(&before_row, "cpc_minor"));
    assert!(int(after_row, "cpa_minor") < int(&before_row, "cpa_minor"));
    assert!(ratio(after_row, "roas") > ratio(&before_row, "roas"));
    assert_eq!(int(after_row, "cpc_minor"), Some(400));
    assert_eq!(int(after_row, "cpa_minor"), Some(800));
    Ok(())
}

#[tokio::test]
#[ignore = "requires live ClickHouse with CLICKHOUSE_URL set"]
async fn a_settled_zero_is_zero_while_an_unsettled_campaign_day_is_null() -> anyhow::Result<()> {
    let ch = client();
    let tenant = random_tenant();
    let shop = 1_000 + tenant % 1_000;
    let sponsor = 7;
    let settled_zero = tenant * 10 + 4;
    let unsettled = tenant * 10 + 5;
    let day = day_ago(8);
    let (from, to) = window(day);

    let mut events = Vec::new();
    for campaign in [settled_zero, unsettled] {
        for _ in 0..50 {
            events.push(event(
                tenant,
                shop,
                sponsor,
                campaign,
                EventType::Viewable,
                noon(day),
            ));
        }
    }
    publish(&ch, &events).await;
    upsert_billing_spend_daily(
        &ch,
        &[spend_row(tenant, shop, sponsor, settled_zero, day, 0, 0, 1)],
    )
    .await?;

    let tenant_id = TenantId(tenant as i64);
    assert_eq!(
        query_campaign_spend_minor(&ch, tenant_id, shop as i64, settled_zero as i64, day).await?,
        Some(0),
        "a settled zero is Some(0), not absent"
    );
    assert_eq!(
        query_campaign_spend_minor(&ch, tenant_id, shop as i64, unsettled as i64, day).await?,
        None,
        "an unsettled campaign-day is None"
    );

    let result = run_report_json(
        &ch,
        tenant_id,
        &report(
            from,
            to,
            &["campaign_id"],
            &["spend_minor", "cpm_minor", "roas"],
            vec![],
        ),
    )
    .await?;
    let zero = row_for(&result.rows, "campaign_id", settled_zero);
    assert_eq!(int(zero, "spend_minor"), Some(0));
    assert_eq!(int(zero, "cpm_minor"), None, "a zero spend has no CPM");
    assert_eq!(ratio(zero, "roas"), None, "a zero spend has no ROAS");

    let open = row_for(&result.rows, "campaign_id", unsettled);
    assert_eq!(
        int(open, "spend_minor"),
        None,
        "unsettled spend is unknown, never zero"
    );
    assert_eq!(int(open, "cpm_minor"), None);
    assert_eq!(ratio(open, "roas"), None);
    Ok(())
}

#[tokio::test]
#[ignore = "requires live ClickHouse with CLICKHOUSE_URL set"]
async fn a_zero_denominator_returns_null_for_cpm_cpc_and_cpa() -> anyhow::Result<()> {
    let ch = client();
    let tenant = random_tenant();
    let shop = 1_000 + tenant % 1_000;
    let sponsor = 7;
    let campaign = tenant * 10 + 6;
    let day = day_ago(7);
    let (from, to) = window(day);

    publish(
        &ch,
        &[event(
            tenant,
            shop,
            sponsor,
            campaign,
            EventType::Render,
            noon(day),
        )],
    )
    .await;
    upsert_billing_spend_daily(
        &ch,
        &[spend_row(tenant, shop, sponsor, campaign, day, 900, 0, 1)],
    )
    .await?;

    let result = run_report_json(
        &ch,
        TenantId(tenant as i64),
        &report(
            from,
            to,
            &["campaign_id"],
            &["spend_minor", "cpm_minor", "cpc_minor", "cpa_minor"],
            vec![],
        ),
    )
    .await?;
    let row = row_for(&result.rows, "campaign_id", campaign);
    assert_eq!(int(row, "spend_minor"), Some(900));
    assert_eq!(int(row, "cpm_minor"), None, "zero viewables");
    assert_eq!(int(row, "cpc_minor"), None, "zero confirmed clicks");
    assert_eq!(int(row, "cpa_minor"), None, "zero verified orders");
    Ok(())
}

#[tokio::test]
#[ignore = "requires live ClickHouse with CLICKHOUSE_URL set"]
async fn billed_spend_never_crosses_tenants() -> anyhow::Result<()> {
    let ch = client();
    let (tenant_a, tenant_b) = (random_tenant(), random_tenant() + 100_000);
    let shared_campaign = 555_000_000 + (Uuid::new_v4().as_u128() % 1_000_000) as u64;
    let day = day_ago(6);
    let (from, to) = window(day);

    for tenant in [tenant_a, tenant_b] {
        publish(
            &ch,
            &[event(
                tenant,
                1,
                7,
                shared_campaign,
                EventType::Render,
                noon(day),
            )],
        )
        .await;
    }
    upsert_billing_spend_daily(
        &ch,
        &[
            spend_row(tenant_a, 1, 7, shared_campaign, day, 100, 0, 1),
            spend_row(tenant_b, 1, 7, shared_campaign, day, 9_999, 0, 1),
        ],
    )
    .await?;

    let query = report(from, to, &["campaign_id"], &["spend_minor"], vec![]);
    let mine = run_report_json(&ch, TenantId(tenant_a as i64), &query).await?;
    assert_eq!(mine.rows.len(), 1);
    assert_eq!(
        int(&mine.rows[0], "spend_minor"),
        Some(100),
        "A never sees B's 9,999"
    );

    let theirs = run_report_json(&ch, TenantId(tenant_b as i64), &query).await?;
    assert_eq!(int(&theirs.rows[0], "spend_minor"), Some(9_999));

    assert_eq!(
        query_campaign_spend_minor(
            &ch,
            TenantId(tenant_a as i64),
            1,
            shared_campaign as i64,
            day
        )
        .await?,
        Some(100)
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires live ClickHouse with CLICKHOUSE_URL set"]
async fn spend_freshness_is_the_latest_settled_day_per_tenant_and_shop() -> anyhow::Result<()> {
    let ch = client();
    let tenant = random_tenant();
    let (older, newer) = (day_ago(12), day_ago(4));
    let empty_tenant = tenant + 1;

    upsert_billing_spend_daily(
        &ch,
        &[
            spend_row(tenant, 11, 7, 1, older, 100, 0, 1),
            spend_row(tenant, 11, 7, 2, newer, 100, 0, 1),
            spend_row(tenant, 12, 7, 3, older, 100, 0, 1),
        ],
    )
    .await?;

    let tenant_id = TenantId(tenant as i64);
    assert_eq!(
        query_spend_freshness(&ch, tenant_id, None).await?,
        Some(newer)
    );
    assert_eq!(
        query_spend_freshness(&ch, tenant_id, Some(12)).await?,
        Some(older)
    );
    assert_eq!(
        query_spend_freshness(&ch, TenantId(empty_tenant as i64), None).await?,
        None,
        "a tenant with no settled spend has no freshness"
    );
    assert_eq!(
        query_spend_freshness(&ch, tenant_id, Some(99)).await?,
        None,
        "a shop with no settled spend has no freshness"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires live ClickHouse with CLICKHOUSE_URL set"]
async fn an_invalid_row_leaves_the_table_untouched() -> anyhow::Result<()> {
    let ch = client();
    let tenant = random_tenant();
    let day = day_ago(5);

    let mut bad = spend_row(tenant, 1, 7, 1, day, 100, 0, 1);
    bad.net_spend_minor = 999;
    let good = spend_row(tenant, 1, 7, 2, day, 100, 0, 1);

    assert!(upsert_billing_spend_daily(&ch, &[good, bad]).await.is_err());
    assert_eq!(
        query_spend_freshness(&ch, TenantId(tenant as i64), None).await?,
        None,
        "validation rejects the whole batch before any write"
    );
    Ok(())
}
