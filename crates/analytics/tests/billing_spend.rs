use chrono::{NaiveDate, TimeZone, Utc};
use sc_analytics::billing_spend::{
    days_since_epoch, net_spend_minor, query_campaign_spend_minor, upsert_billing_spend_daily,
    BillingSpendDailyRow,
};
use sc_analytics::compiler::{compile_report, CompileError, ReportQuery};
use sc_analytics::reports::run_report_json;
use sc_core::event::{
    ConsentState, ConsentStringStatus, DecisionSource, DeviceClass, Event, EventType, Format,
    GdprApplies, PageType, TrafficClass,
};
use sc_core::TenantId;
use uuid::Uuid;

fn client() -> clickhouse::Client {
    sc_analytics::ClickHouseConfig::from_env().client()
}

#[allow(clippy::too_many_arguments)]
fn spend_row(
    tenant_id: u64,
    shop_id: u64,
    sponsor_id: u64,
    campaign_id: u64,
    billing_day: NaiveDate,
    gross_minor: i64,
    credits_minor: i64,
    version: u64,
) -> anyhow::Result<BillingSpendDailyRow> {
    Ok(BillingSpendDailyRow {
        tenant_id,
        shop_id,
        sponsor_id,
        campaign_id,
        billing_day: days_since_epoch(billing_day)?,
        currency: "CZK".to_string(),
        gross_minor,
        credits_minor,
        net_spend_minor: net_spend_minor(gross_minor, credits_minor),
        version,
    })
}

#[test]
fn spend_sql_binds_the_tenant_in_events_and_billing_spend() -> anyhow::Result<()> {
    let query = ReportQuery {
        metrics: [
            "revenue_minor",
            "spend_minor",
            "roas",
            "cpm_minor",
            "cpc_minor",
        ]
        .into_iter()
        .map(str::to_string)
        .collect(),
        dimensions: vec!["campaign_id".to_string()],
        ..ReportQuery::default()
    };

    let compiled = compile_report(TenantId(1), &query)?;
    assert!(compiled
        .sql
        .contains("FROM events FINAL WHERE tenant_id = ?"));
    assert!(compiled
        .sql
        .contains("FROM billing_spend_daily FINAL WHERE tenant_id = ?"));
    assert!(compiled.sql.contains("if(spend.net_spend_minor <= 0, 0.0"));
    assert_eq!(compiled.sql.matches("tenant_id = ?").count(), 2);
    assert_eq!(
        compiled
            .bindings
            .iter()
            .filter(|param| **param == sc_analytics::compiler::SqlParam::UInt64(1))
            .count(),
        2
    );
    Ok(())
}

#[test]
fn incompatible_spend_dimensions_are_a_typed_compile_error() {
    let query = ReportQuery {
        metrics: vec!["spend_minor".to_string()],
        dimensions: vec!["creative_id".to_string()],
        ..ReportQuery::default()
    };

    assert_eq!(
        compile_report(TenantId(1), &query),
        Err(CompileError::UnsupportedDimensionForMetric {
            dimension: "creative_id".to_string(),
            metric: "spend_minor".to_string(),
        })
    );
}

#[test]
fn late_credit_math_clamps_net_spend_at_zero() {
    assert_eq!(net_spend_minor(10_000, 2_500), 7_500);
    assert_eq!(net_spend_minor(2_500, 10_000), 0);
}

#[derive(Debug, clickhouse::Row, serde::Deserialize)]
struct StoredVersion {
    rows: u64,
    version: u64,
}

#[tokio::test]
#[ignore = "requires migrated live ClickHouse with CLICKHOUSE_URL set"]
async fn replacing_versions_apply_late_credits_without_cross_tenant_leaks() -> anyhow::Result<()> {
    let client = client();
    let tenant_a = 2_000_000_000 + (Uuid::new_v4().as_u128() % 1_000_000_000) as u64;
    let tenant_b = tenant_a + 2_000_000_000;
    let shop_id = 42;
    let sponsor_id = 7;
    let campaign_id = 10;
    let excess_campaign_id = 11;
    let billing_day = Utc::now().date_naive() - chrono::Duration::days(1);

    let initial = vec![
        spend_row(
            tenant_a,
            shop_id,
            sponsor_id,
            campaign_id,
            billing_day,
            10_000,
            0,
            1,
        )?,
        spend_row(
            tenant_a,
            shop_id,
            sponsor_id,
            excess_campaign_id,
            billing_day,
            5_000,
            6_000,
            1,
        )?,
        spend_row(
            tenant_b,
            shop_id,
            sponsor_id,
            campaign_id,
            billing_day,
            9_000,
            0,
            1,
        )?,
    ];
    assert_eq!(upsert_billing_spend_daily(&client, &initial).await?, 3);

    let credited = spend_row(
        tenant_a,
        shop_id,
        sponsor_id,
        campaign_id,
        billing_day,
        10_000,
        2_500,
        2,
    )?;
    upsert_billing_spend_daily(&client, &[credited]).await?;

    let tenant_a_id = TenantId(i64::try_from(tenant_a)?);
    let tenant_b_id = TenantId(i64::try_from(tenant_b)?);
    assert_eq!(
        query_campaign_spend_minor(
            &client,
            tenant_a_id,
            i64::try_from(shop_id)?,
            i64::try_from(campaign_id)?,
            billing_day,
        )
        .await?,
        7_500
    );
    assert_eq!(
        query_campaign_spend_minor(
            &client,
            tenant_a_id,
            i64::try_from(shop_id)?,
            i64::try_from(excess_campaign_id)?,
            billing_day,
        )
        .await?,
        0,
        "credits above gross clamp to zero"
    );
    assert_eq!(
        query_campaign_spend_minor(
            &client,
            tenant_b_id,
            i64::try_from(shop_id)?,
            i64::try_from(campaign_id)?,
            billing_day,
        )
        .await?,
        9_000,
        "tenant B keeps its own spend when tenant A is credited"
    );

    let stored: StoredVersion = client
        .query(
            "SELECT count() AS rows, max(version) AS version \
             FROM billing_spend_daily FINAL \
             WHERE tenant_id = ? AND shop_id = ? AND campaign_id = ? AND billing_day = toDate(?)",
        )
        .bind(tenant_a)
        .bind(shop_id)
        .bind(campaign_id)
        .bind(billing_day.format("%Y-%m-%d").to_string())
        .fetch_one()
        .await?;
    assert_eq!(stored.rows, 1, "FINAL exposes only the newest version");
    assert_eq!(stored.version, 2);
    Ok(())
}

fn json_i64(row: &serde_json::Map<String, serde_json::Value>, key: &str) -> Option<i64> {
    let value = row.get(key)?;
    value
        .as_i64()
        .or_else(|| value.as_str().and_then(|raw| raw.parse().ok()))
}

fn purchase_event(
    tenant_id: u64,
    shop_id: u64,
    sponsor_id: u64,
    campaign_id: u64,
    at: chrono::DateTime<Utc>,
    revenue_minor: i64,
) -> Event {
    Event {
        schema_version: 1,
        event_id: Uuid::now_v7(),
        event_time: at,
        client_time: at,
        tenant_id,
        shop_id,
        event_type: EventType::Purchase,
        placement_id: 5,
        format: Format::InGridSponsored,
        campaign_id,
        line_item_id: 30,
        creative_id: 40,
        sponsor_id,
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
        order_id: "verified-order-1".to_string(),
        revenue_minor,
        currency: "CZK".to_string(),
        verified: true,
        sdk_version: "0.1.0".to_string(),
        setup_version: 1,
        creative_hash: "sha256-abc123".to_string(),
        propensity: 1.0,
    }
}

#[tokio::test]
#[ignore = "requires migrated live ClickHouse with CLICKHOUSE_URL set"]
async fn zero_spend_roas_executes_as_zero_not_infinity() -> anyhow::Result<()> {
    let client = client();
    let tenant_id = 6_000_000_000 + (Uuid::new_v4().as_u128() % 1_000_000_000) as u64;
    let shop_id = 84;
    let sponsor_id = 7;
    let campaign_id = 10;
    let billing_day = Utc::now().date_naive() - chrono::Duration::days(1);

    let at = Utc.from_utc_datetime(
        &billing_day
            .and_hms_opt(12, 0, 0)
            .ok_or_else(|| anyhow::anyhow!("valid noon"))?,
    );
    let event = purchase_event(tenant_id, shop_id, sponsor_id, campaign_id, at, 50_000);
    sc_analytics::insert_events_batch(
        &client,
        &[event],
        &format!("zero-spend-roas-{}", Uuid::now_v7()),
    )
    .await?;

    let from = Utc.from_utc_datetime(
        &billing_day
            .and_hms_opt(0, 0, 0)
            .ok_or_else(|| anyhow::anyhow!("valid midnight"))?,
    );
    let query = ReportQuery {
        metrics: [
            "revenue_minor",
            "spend_minor",
            "roas",
            "cpm_minor",
            "cpc_minor",
            "cpa_minor",
        ]
        .into_iter()
        .map(str::to_string)
        .collect(),
        dimensions: vec!["campaign_id".to_string()],
        from,
        to: from + chrono::Duration::days(1),
        time_zone: "UTC".to_string(),
        exclude_ivt: true,
        limit: 100,
        comparison: None,
        filters: Vec::new(),
    };
    let result = run_report_json(&client, TenantId(i64::try_from(tenant_id)?), &query).await?;
    assert_eq!(result.rows.len(), 1);
    let row = &result.rows[0];
    assert_eq!(json_i64(row, "revenue_minor"), Some(50_000));
    assert_eq!(json_i64(row, "spend_minor"), Some(0));
    let roas = row
        .get("roas")
        .and_then(serde_json::Value::as_f64)
        .ok_or_else(|| anyhow::anyhow!("ROAS is a JSON number"))?;
    assert_eq!(roas, 0.0);
    assert!(roas.is_finite());
    for metric in ["cpm_minor", "cpc_minor", "cpa_minor"] {
        assert_eq!(
            json_i64(row, metric),
            Some(0),
            "{metric} is zero when spend is zero"
        );
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires migrated live ClickHouse with CLICKHOUSE_URL set"]
async fn nonzero_cost_metrics_use_net_spend_once_at_day_and_campaign_grain() -> anyhow::Result<()> {
    let client = client();
    let tenant_id = 8_000_000_000 + (Uuid::new_v4().as_u128() % 1_000_000_000) as u64;
    let shop_id = 84;
    let sponsor_id = 7;
    let campaign_id = 10;
    let billing_day = Utc::now().date_naive() - chrono::Duration::days(1);
    let spend = spend_row(
        tenant_id,
        shop_id,
        sponsor_id,
        campaign_id,
        billing_day,
        10_000,
        2_500,
        1,
    )?;
    upsert_billing_spend_daily(&client, &[spend]).await?;

    let at = Utc.from_utc_datetime(
        &billing_day
            .and_hms_opt(12, 0, 0)
            .ok_or_else(|| anyhow::anyhow!("valid noon"))?,
    );
    let purchase = purchase_event(tenant_id, shop_id, sponsor_id, campaign_id, at, 50_000);
    let mut events = vec![purchase.clone()];
    for _ in 0..2 {
        let mut viewable = purchase.clone();
        viewable.event_id = Uuid::now_v7();
        viewable.event_type = EventType::Viewable;
        viewable.impression_id = Uuid::now_v7();
        viewable.order_id.clear();
        viewable.revenue_minor = 0;
        viewable.verified = false;
        events.push(viewable);
    }
    let mut landing = purchase;
    landing.event_id = Uuid::now_v7();
    landing.event_type = EventType::Landing;
    landing.impression_id = Uuid::now_v7();
    landing.order_id.clear();
    landing.revenue_minor = 0;
    landing.verified = false;
    events.push(landing);
    sc_analytics::insert_events_batch(
        &client,
        &events,
        &format!("nonzero-spend-metrics-{}", Uuid::now_v7()),
    )
    .await?;

    let from = Utc.from_utc_datetime(
        &billing_day
            .and_hms_opt(0, 0, 0)
            .ok_or_else(|| anyhow::anyhow!("valid midnight"))?,
    );
    let query = ReportQuery {
        metrics: [
            "viewables",
            "confirmed_clicks",
            "revenue_minor",
            "spend_minor",
            "cpm_minor",
            "cpc_minor",
            "cpa_minor",
            "roas",
        ]
        .into_iter()
        .map(str::to_string)
        .collect(),
        dimensions: vec!["day".to_string(), "campaign_id".to_string()],
        from,
        to: from + chrono::Duration::days(1),
        time_zone: "UTC".to_string(),
        exclude_ivt: true,
        limit: 100,
        comparison: None,
        filters: Vec::new(),
    };
    let result = run_report_json(&client, TenantId(i64::try_from(tenant_id)?), &query).await?;
    assert_eq!(result.rows.len(), 1);
    let row = &result.rows[0];
    assert_eq!(json_i64(row, "viewables"), Some(2));
    assert_eq!(json_i64(row, "confirmed_clicks"), Some(1));
    assert_eq!(json_i64(row, "spend_minor"), Some(7_500));
    assert_eq!(json_i64(row, "cpm_minor"), Some(3_750_000));
    assert_eq!(json_i64(row, "cpc_minor"), Some(7_500));
    assert_eq!(json_i64(row, "cpa_minor"), Some(7_500));
    let roas = row
        .get("roas")
        .and_then(serde_json::Value::as_f64)
        .ok_or_else(|| anyhow::anyhow!("ROAS is a JSON number"))?;
    assert!((roas - 50_000.0 / 7_500.0).abs() < 1e-9);
    Ok(())
}
