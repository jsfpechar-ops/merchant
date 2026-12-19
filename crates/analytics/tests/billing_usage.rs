//! Live ClickHouse verification of the verified-clean-traffic billing aggregation.
//!
//! Run by the CI `integration` job: `cargo test -p sc-analytics --test billing_usage -- --ignored`.

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use sc_analytics::billing_query::query_verified_sponsor_usage;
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
fn event(
    tenant: u64,
    shop: u64,
    sponsor: u64,
    impression: Uuid,
    event_type: EventType,
    at: DateTime<Utc>,
    traffic: TrafficClass,
    ivt_flags: u32,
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
        campaign_id: 10,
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
        ivt_flags,
        traffic_class: traffic,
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

struct Fixture {
    tenant: u64,
    shop: u64,
    day: NaiveDate,
}

async fn seed(client: &clickhouse::Client) -> anyhow::Result<Fixture> {
    let tenant = 900_000 + (Uuid::new_v4().as_u128() % 1_000) as u64;
    let shop = 800_000 + (Uuid::new_v4().as_u128() % 1_000) as u64;
    let day = Utc::now().date_naive() - chrono::Duration::days(1);
    let base = Utc.from_utc_datetime(
        &day.and_hms_opt(12, 0, 0)
            .ok_or_else(|| anyhow::anyhow!("midnight"))?,
    );

    let mut events: Vec<Event> = Vec::new();

    // Ten clean render + viewable impressions with a confirmed click each.
    for _ in 0..10 {
        let impression = Uuid::now_v7();
        events.push(event(
            tenant,
            shop,
            7,
            impression,
            EventType::Render,
            base,
            TrafficClass::Valid,
            0,
        ));
        events.push(event(
            tenant,
            shop,
            7,
            impression,
            EventType::Viewable,
            base,
            TrafficClass::Valid,
            0,
        ));
        events.push(event(
            tenant,
            shop,
            7,
            impression,
            EventType::Click,
            base,
            TrafficClass::Valid,
            0,
        ));
        events.push(event(
            tenant,
            shop,
            0,
            impression,
            EventType::Landing,
            base + chrono::Duration::seconds(5),
            TrafficClass::Valid,
            0,
        ));
    }

    // An unconfirmed click (no landing at all).
    let unconfirmed = Uuid::now_v7();
    events.push(event(
        tenant,
        shop,
        7,
        unconfirmed,
        EventType::Click,
        base,
        TrafficClass::Valid,
        0,
    ));

    // A landing that arrives 65 s later is outside the 60 s window.
    let late = Uuid::now_v7();
    events.push(event(
        tenant,
        shop,
        7,
        late,
        EventType::Click,
        base,
        TrafficClass::Valid,
        0,
    ));
    events.push(event(
        tenant,
        shop,
        0,
        late,
        EventType::Landing,
        base + chrono::Duration::seconds(65),
        TrafficClass::Valid,
        0,
    ));

    // Five givt and three stale clicks + landings must never be billed.
    for _ in 0..5 {
        let impression = Uuid::now_v7();
        events.push(event(
            tenant,
            shop,
            7,
            impression,
            EventType::Click,
            base,
            TrafficClass::Givt,
            0,
        ));
        events.push(event(
            tenant,
            shop,
            0,
            impression,
            EventType::Landing,
            base + chrono::Duration::seconds(3),
            TrafficClass::Valid,
            0,
        ));
    }
    for _ in 0..3 {
        let impression = Uuid::now_v7();
        events.push(event(
            tenant,
            shop,
            7,
            impression,
            EventType::Click,
            base,
            TrafficClass::Valid,
            1 << 8,
        ));
        events.push(event(
            tenant,
            shop,
            0,
            impression,
            EventType::Landing,
            base + chrono::Duration::seconds(3),
            TrafficClass::Valid,
            0,
        ));
    }

    // A click at 23:59:40 local confirmed at 00:00:15 the next day still belongs to this day.
    let midnight = Utc.from_utc_datetime(
        &day.and_hms_opt(23, 59, 40)
            .ok_or_else(|| anyhow::anyhow!("late"))?,
    );
    let crossing = Uuid::now_v7();
    events.push(event(
        tenant,
        shop,
        7,
        crossing,
        EventType::Click,
        midnight,
        TrafficClass::Valid,
        0,
    ));
    events.push(event(
        tenant,
        shop,
        0,
        crossing,
        EventType::Landing,
        midnight + chrono::Duration::seconds(35),
        TrafficClass::Valid,
        0,
    ));

    let dedup = format!("billing-test-{}", Uuid::now_v7());
    sc_analytics::insert_events_batch(client, &events, &dedup).await?;
    // ReplacingMergeTree merges asynchronously; FINAL makes the read exact either way.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    Ok(Fixture { tenant, shop, day })
}

#[tokio::test]
#[ignore = "requires live ClickHouse with CLICKHOUSE_URL set"]
async fn billing_counts_only_confirmed_clean_clicks() -> anyhow::Result<()> {
    let client = client();
    let fixture = seed(&client).await?;

    let usage = query_verified_sponsor_usage(
        &client,
        TenantId(fixture.tenant as i64),
        fixture.shop as i64,
        "UTC",
        fixture.day,
    )
    .await?;

    let row = usage
        .iter()
        .find(|row| row.sponsor_id == 7)
        .ok_or_else(|| anyhow::anyhow!("sponsor 7 has usage"))?;

    assert_eq!(row.valid_renders, 10, "only clean renders are billable");
    assert_eq!(row.valid_viewables, 10);
    assert_eq!(
        row.confirmed_clicks, 11,
        "10 clean clicks plus the midnight-crossing click; unconfirmed, late, givt and stale excluded"
    );
    assert_eq!(
        row.campaign_id, 10,
        "every fixture event belongs to campaign 10, so its counters stay on their own row"
    );
    assert_eq!(row.billing_day, fixture.day);

    // Another tenant sees nothing at all.
    let foreign = query_verified_sponsor_usage(
        &client,
        TenantId((fixture.tenant + 1_000_000) as i64),
        fixture.shop as i64,
        "UTC",
        fixture.day,
    )
    .await?;
    assert!(foreign.is_empty(), "no cross-tenant leakage");

    Ok(())
}

/// The UTC instant of local midnight for `day` in `time_zone`, read from ClickHouse so the test
/// never re-derives the offset (and its daylight-saving shifts) in Rust.
async fn local_midnight_utc(
    client: &clickhouse::Client,
    day: NaiveDate,
    time_zone: &str,
) -> anyhow::Result<DateTime<Utc>> {
    let day = day.format("%Y-%m-%d").to_string();
    let unix: i64 = client
        .query("SELECT toInt64(toUnixTimestamp(toDateTime(?, ?)))")
        .bind(day.as_str())
        .bind(time_zone)
        .fetch_one()
        .await?;
    Utc.timestamp_opt(unix, 0)
        .single()
        .ok_or_else(|| anyhow::anyhow!("local midnight is a valid instant"))
}

#[tokio::test]
#[ignore = "requires live ClickHouse with CLICKHOUSE_URL set"]
async fn a_landing_just_after_local_midnight_confirms_its_own_shop_day() -> anyhow::Result<()> {
    let client = client();
    let tenant = 950_000 + (Uuid::new_v4().as_u128() % 1_000) as u64;
    let shop = 850_000 + (Uuid::new_v4().as_u128() % 1_000) as u64;
    let time_zone = "Europe/Prague";
    let day = Utc::now().date_naive() - chrono::Duration::days(2);

    // `Europe/Prague` is UTC+1 or UTC+2, so 00:15 local time is still the previous UTC date: a
    // window bounded by `toDate(?)` in UTC would silently drop this confirmed click.
    let midnight = local_midnight_utc(&client, day, time_zone).await?;
    let render_at = midnight + chrono::Duration::minutes(5);
    let click_at = midnight + chrono::Duration::minutes(15);
    let landing_at = click_at + chrono::Duration::seconds(5);
    assert_ne!(
        click_at.date_naive(),
        day,
        "the regression needs a local-midnight click that is still the previous UTC date"
    );

    let impression = Uuid::now_v7();
    let events = vec![
        event(
            tenant,
            shop,
            7,
            impression,
            EventType::Render,
            render_at,
            TrafficClass::Valid,
            0,
        ),
        event(
            tenant,
            shop,
            7,
            impression,
            EventType::Click,
            click_at,
            TrafficClass::Valid,
            0,
        ),
        event(
            tenant,
            shop,
            0,
            impression,
            EventType::Landing,
            landing_at,
            TrafficClass::Valid,
            0,
        ),
    ];

    let dedup = format!("billing-local-midnight-{}", Uuid::now_v7());
    sc_analytics::insert_events_batch(&client, &events, &dedup).await?;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    let usage = query_verified_sponsor_usage(
        &client,
        TenantId(tenant as i64),
        shop as i64,
        time_zone,
        day,
    )
    .await?;

    let row = usage
        .iter()
        .find(|row| row.sponsor_id == 7)
        .ok_or_else(|| anyhow::anyhow!("sponsor 7 has usage on its local day"))?;
    assert_eq!(
        row.valid_renders, 1,
        "a 00:05 local render belongs to its local day"
    );
    assert_eq!(
        row.confirmed_clicks, 1,
        "a 00:15 local click confirmed at 00:15:05 is billed to that local day"
    );
    assert_eq!(row.billing_day, day);

    Ok(())
}

#[tokio::test]
#[ignore = "requires live ClickHouse with CLICKHOUSE_URL set"]
async fn suspect_traffic_is_retained_but_never_billed() -> anyhow::Result<()> {
    let client = client();
    let tenant = 960_000 + (Uuid::new_v4().as_u128() % 1_000) as u64;
    let shop = 860_000 + (Uuid::new_v4().as_u128() % 1_000) as u64;
    let day = Utc::now().date_naive() - chrono::Duration::days(3);
    let base = Utc.from_utc_datetime(
        &day.and_hms_opt(12, 0, 0)
            .ok_or_else(|| anyhow::anyhow!("midnight"))?,
    );

    let mut events: Vec<Event> = Vec::new();

    // One billable impression, so the sponsor still appears in the aggregation.
    let clean = Uuid::now_v7();
    events.push(event(
        tenant,
        shop,
        7,
        clean,
        EventType::Render,
        base,
        TrafficClass::Valid,
        0,
    ));
    events.push(event(
        tenant,
        shop,
        7,
        clean,
        EventType::Click,
        base,
        TrafficClass::Valid,
        0,
    ));
    events.push(event(
        tenant,
        shop,
        0,
        clean,
        EventType::Landing,
        base + chrono::Duration::seconds(5),
        TrafficClass::Valid,
        0,
    ));

    // Four datacenter/VPN impressions: retained for owner reports, never billed to the sponsor.
    for _ in 0..4 {
        let impression = Uuid::now_v7();
        for event_type in [EventType::Render, EventType::Viewable, EventType::Click] {
            events.push(event(
                tenant,
                shop,
                7,
                impression,
                event_type,
                base,
                TrafficClass::Suspect,
                0,
            ));
        }
        events.push(event(
            tenant,
            shop,
            0,
            impression,
            EventType::Landing,
            base + chrono::Duration::seconds(5),
            TrafficClass::Suspect,
            0,
        ));
    }

    let dedup = format!("billing-suspect-{}", Uuid::now_v7());
    sc_analytics::insert_events_batch(&client, &events, &dedup).await?;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    let usage =
        query_verified_sponsor_usage(&client, TenantId(tenant as i64), shop as i64, "UTC", day)
            .await?;

    let row = usage
        .iter()
        .find(|row| row.sponsor_id == 7)
        .ok_or_else(|| anyhow::anyhow!("sponsor 7 has the one valid impression"))?;
    assert_eq!(row.valid_renders, 1, "suspect renders are never billed");
    assert_eq!(row.valid_viewables, 0, "suspect viewables are never billed");
    assert_eq!(row.confirmed_clicks, 1, "suspect clicks are never billed");

    let retained: u64 = client
        .query("SELECT count() FROM events FINAL WHERE tenant_id = ? AND shop_id = ?")
        .bind(tenant)
        .bind(shop)
        .fetch_one()
        .await?;
    assert_eq!(
        retained, 19,
        "16 suspect events plus the 3 valid ones are all stored for audit"
    );

    Ok(())
}

/// One sponsor can run two campaigns at two agreed rates, so usage must never be merged across
/// campaigns or the wrong `unit_rate_minor` would be applied to the counters.
#[tokio::test]
#[ignore = "requires live ClickHouse with CLICKHOUSE_URL set"]
async fn usage_is_split_per_campaign_not_merged_per_sponsor() -> anyhow::Result<()> {
    let client = client();
    let tenant = 970_000 + (Uuid::new_v4().as_u128() % 1_000) as u64;
    let shop = 870_000 + (Uuid::new_v4().as_u128() % 1_000) as u64;
    let day = Utc::now().date_naive() - chrono::Duration::days(4);
    let base = Utc.from_utc_datetime(
        &day.and_hms_opt(12, 0, 0)
            .ok_or_else(|| anyhow::anyhow!("midnight"))?,
    );

    let cpm_campaign: i64 = 21;
    let cpc_campaign: i64 = 22;
    let cpm_id = u64::try_from(cpm_campaign)?;
    let cpc_id = u64::try_from(cpc_campaign)?;
    let mut events: Vec<Event> = Vec::new();

    for _ in 0..3 {
        let impression = Uuid::now_v7();
        let mut render = event(
            tenant,
            shop,
            7,
            impression,
            EventType::Render,
            base,
            TrafficClass::Valid,
            0,
        );
        render.campaign_id = cpm_id;
        let mut viewable = render.clone();
        events.push(render);
        viewable.event_type = EventType::Viewable;
        viewable.event_id = Uuid::now_v7();
        events.push(viewable);
    }

    let clicked = Uuid::now_v7();
    let mut render = event(
        tenant,
        shop,
        7,
        clicked,
        EventType::Render,
        base,
        TrafficClass::Valid,
        0,
    );
    render.campaign_id = cpc_id;
    let mut click = render.clone();
    events.push(render);
    click.event_type = EventType::Click;
    click.event_id = Uuid::now_v7();
    events.push(click);
    let mut landing = event(
        tenant,
        shop,
        0,
        clicked,
        EventType::Landing,
        base + chrono::Duration::seconds(4),
        TrafficClass::Valid,
        0,
    );
    landing.campaign_id = 0;
    events.push(landing);

    let dedup = format!("billing-per-campaign-{}", Uuid::now_v7());
    sc_analytics::insert_events_batch(&client, &events, &dedup).await?;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    let usage =
        query_verified_sponsor_usage(&client, TenantId(tenant as i64), shop as i64, "UTC", day)
            .await?;

    let cpm = usage
        .iter()
        .find(|row| row.campaign_id == cpm_campaign)
        .ok_or_else(|| anyhow::anyhow!("the CPM campaign has its own row"))?;
    assert_eq!(cpm.sponsor_id, 7);
    assert_eq!(cpm.valid_renders, 3);
    assert_eq!(cpm.valid_viewables, 3);
    assert_eq!(cpm.confirmed_clicks, 0);

    let cpc = usage
        .iter()
        .find(|row| row.campaign_id == cpc_campaign)
        .ok_or_else(|| anyhow::anyhow!("the CPC campaign has its own row"))?;
    assert_eq!(cpc.valid_renders, 1);
    assert_eq!(cpc.valid_viewables, 0);
    assert_eq!(
        cpc.confirmed_clicks, 1,
        "the landing carries sponsor 0 and campaign 0 and still confirms its click"
    );

    Ok(())
}
