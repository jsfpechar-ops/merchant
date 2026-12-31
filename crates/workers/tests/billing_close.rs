//! Live-Postgres verification of the daily billing close window.
//!
//! Run with: `cargo test -p sc-workers --test billing_close -- --ignored` (CI `integration` job).

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use sc_core::event::{
    ConsentState, ConsentStringStatus, DecisionSource, DeviceClass, Event, EventType, Format,
    GdprApplies, PageType, TrafficClass,
};
use sc_core::limits::BILLING_DAY_CLOSE_DELAY;
use sc_core::TenantId;
use sc_db::repos::billing::{
    freeze_daily_usage_snapshot, get_usage_snapshot, list_campaign_usage_snapshots_for_campaign,
    list_campaign_usage_snapshots_for_day, list_ledger_entries, CloseSponsorDayInput,
};
use sc_workers::billing::{
    close_due_days_at, close_due_days_with, due_shop_days, issue_late_ivt_credits_at,
    BillingCloseOptions,
};
use sqlx::PgPool;
use uuid::Uuid;

async fn connect() -> PgPool {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let pool = sc_db::connect(&url, 4).await.expect("connect");
    sc_db::run_migrations(&pool).await.expect("migrations");
    pool
}

/// A shop with one live sponsor campaign, because the close window is derived from
/// `sc_billing_close_targets()` and a shop without a billable campaign never appears there.
async fn seeded_shop(pool: &PgPool, time_zone: &str) -> (TenantId, i64) {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let tenant_id: i64 =
        sqlx::query_scalar("INSERT INTO orgs (name, slug) VALUES ($1, $1) RETURNING id")
            .bind(format!("billing-{suffix}"))
            .fetch_one(pool)
            .await
            .expect("seed org");
    let tenant = TenantId(tenant_id);

    let mut tx = sc_db::begin_tenant_tx(pool, tenant)
        .await
        .expect("tenant tx");
    let shop_id: i64 = sqlx::query_scalar(
        "INSERT INTO shops (tenant_id, platform, external_id, time_zone, currency) \
         VALUES ($1, 'shoptet', $2, $3, 'CZK') RETURNING id",
    )
    .bind(tenant_id)
    .bind(format!("eshop-{suffix}"))
    .bind(time_zone)
    .fetch_one(&mut *tx)
    .await
    .expect("seed shop");
    let sponsor_id: i64 = sqlx::query_scalar(
        "INSERT INTO sponsors (tenant_id, shop_id, name, advertiser_name, payer_name) \
         VALUES ($1, $2, 'Brand X', 'Brand X s.r.o.', 'Brand X s.r.o.') RETURNING id",
    )
    .bind(tenant_id)
    .bind(shop_id)
    .fetch_one(&mut *tx)
    .await
    .expect("seed sponsor");
    sqlx::query(
        "INSERT INTO campaigns (tenant_id, shop_id, sponsor_id, name, kind, pricing_model, \
         unit_rate_minor, state) VALUES ($1, $2, $3, 'Sponsor CPC', 'sponsor', 'cpc', 450, 'live')",
    )
    .bind(tenant_id)
    .bind(shop_id)
    .bind(sponsor_id)
    .execute(&mut *tx)
    .await
    .expect("seed campaign");
    tx.commit().await.expect("commit seed");
    (tenant, shop_id)
}

async fn due_state(pool: &PgPool, shop_id: i64, at: DateTime<Utc>) -> (NaiveDate, bool) {
    let shops = due_shop_days(pool, at, BILLING_DAY_CLOSE_DELAY)
        .await
        .expect("load due shop-days");
    shops
        .into_iter()
        .find(|shop| shop.shop_id == shop_id)
        .map(|shop| (shop.billing_day, shop.due))
        .expect("the seeded shop is listed")
}

fn at(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(year, month, day, hour, minute, 0)
        .single()
        .expect("a valid instant")
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn a_shop_day_closes_at_six_local_time_not_a_moment_earlier() {
    let pool = connect().await;
    let (_tenant, shop_id) = seeded_shop(&pool, "Europe/Prague").await;
    let yesterday = NaiveDate::from_ymd_opt(2026, 1, 9).expect("a valid date");

    let (day, due) = due_state(&pool, shop_id, at(2026, 1, 9, 23, 30)).await;
    assert_eq!(
        day, yesterday,
        "00:30 Europe/Prague still bills the previous local day"
    );
    assert!(!due, "00:30 local time is 5.5 h before the 06:00 close");

    let (day, due) = due_state(&pool, shop_id, at(2026, 1, 10, 4, 59)).await;
    assert_eq!(day, yesterday);
    assert!(!due, "05:59 local time is one minute short of the close");

    let (day, due) = due_state(&pool, shop_id, at(2026, 1, 10, 5, 5)).await;
    assert_eq!(day, yesterday);
    assert!(due, "06:05 local time closes the previous shop-day");
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn the_close_window_follows_daylight_saving_time() {
    let pool = connect().await;
    let (_tenant, shop_id) = seeded_shop(&pool, "Europe/Prague").await;
    let yesterday = NaiveDate::from_ymd_opt(2026, 6, 9).expect("a valid date");

    let (day, due) = due_state(&pool, shop_id, at(2026, 6, 9, 22, 30)).await;
    assert_eq!(day, yesterday);
    assert!(
        !due,
        "00:30 CEST is 5.5 h before the 06:00 close, so the UTC offset cannot leak in"
    );

    let (day, due) = due_state(&pool, shop_id, at(2026, 6, 10, 4, 5)).await;
    assert_eq!(day, yesterday);
    assert!(due, "06:05 CEST closes the previous shop-day");
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn a_shop_without_a_billable_campaign_is_never_closed() {
    let pool = connect().await;
    let (tenant, shop_id) = seeded_shop(&pool, "Europe/Prague").await;

    let mut tx = sc_db::begin_tenant_tx(&pool, tenant)
        .await
        .expect("tenant tx");
    sqlx::query("UPDATE campaigns SET state = 'draft' WHERE shop_id = $1")
        .bind(shop_id)
        .execute(&mut *tx)
        .await
        .expect("retire the campaign");
    tx.commit().await.expect("commit");

    let shops = due_shop_days(&pool, at(2026, 1, 10, 5, 5), BILLING_DAY_CLOSE_DELAY)
        .await
        .expect("load due shop-days");
    assert!(
        shops.iter().all(|shop| shop.shop_id != shop_id),
        "a draft campaign has no agreed rate to bill, so its shop-day is skipped"
    );
}

async fn seed_sponsor(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    tenant_id: i64,
    shop_id: i64,
    name: &str,
) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO sponsors (tenant_id, shop_id, name, advertiser_name, payer_name) \
         VALUES ($1, $2, $3, $3, $3) RETURNING id",
    )
    .bind(tenant_id)
    .bind(shop_id)
    .bind(name)
    .fetch_one(&mut **tx)
    .await
    .expect("seed sponsor")
}

#[allow(clippy::too_many_arguments)]
async fn seed_campaign(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    tenant_id: i64,
    shop_id: i64,
    sponsor_id: i64,
    name: &str,
    model: &str,
    rate: i64,
    currency: &str,
    state: &str,
) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO campaigns (tenant_id, shop_id, sponsor_id, name, kind, pricing_model, \
         unit_rate_minor, currency, state) \
         VALUES ($1, $2, $3, $4, 'sponsor', $5, $6, $7, $8) RETURNING id",
    )
    .bind(tenant_id)
    .bind(shop_id)
    .bind(sponsor_id)
    .bind(name)
    .bind(model)
    .bind(rate)
    .bind(currency)
    .bind(state)
    .fetch_one(&mut **tx)
    .await
    .expect("seed campaign")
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

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL and CLICKHOUSE_URL set"]
async fn close_due_days_prices_per_sponsor_currency_and_skips_idle_and_conflicting_sponsors() {
    let pool = connect().await;
    let ch = sc_analytics::ClickHouseConfig::from_env().client();

    let suffix = Uuid::new_v4().simple().to_string();
    let tenant_id: i64 =
        sqlx::query_scalar("INSERT INTO orgs (name, slug) VALUES ($1, $1) RETURNING id")
            .bind(format!("billing-e2e-{suffix}"))
            .fetch_one(&pool)
            .await
            .expect("seed org");
    let tenant = TenantId(tenant_id);

    let mut tx = sc_db::begin_tenant_tx(&pool, tenant)
        .await
        .expect("tenant tx");
    let shop_id: i64 = sqlx::query_scalar(
        "INSERT INTO shops (tenant_id, platform, external_id, time_zone, currency) \
         VALUES ($1, 'shoptet', $2, 'Europe/Prague', 'CZK') RETURNING id",
    )
    .bind(tenant_id)
    .bind(format!("eshop-e2e-{suffix}"))
    .fetch_one(&mut *tx)
    .await
    .expect("seed shop");

    let sponsor_czk = seed_sponsor(&mut tx, tenant_id, shop_id, "Sponsor CZK").await;
    let sponsor_eur = seed_sponsor(&mut tx, tenant_id, shop_id, "Sponsor EUR").await;
    let sponsor_idle = seed_sponsor(&mut tx, tenant_id, shop_id, "Sponsor Idle").await;
    let sponsor_conflict = seed_sponsor(&mut tx, tenant_id, shop_id, "Sponsor Conflict").await;

    let cpc_czk = seed_campaign(
        &mut tx,
        tenant_id,
        shop_id,
        sponsor_czk,
        "CZK CPC",
        "cpc",
        450,
        "CZK",
        "live",
    )
    .await;
    let cpm_czk = seed_campaign(
        &mut tx,
        tenant_id,
        shop_id,
        sponsor_czk,
        "CZK CPM",
        "cpm",
        2_500,
        "CZK",
        "live",
    )
    .await;
    let cpc_eur = seed_campaign(
        &mut tx,
        tenant_id,
        shop_id,
        sponsor_eur,
        "EUR CPC",
        "cpc",
        300,
        "EUR",
        "live",
    )
    .await;
    let _idle_cmp = seed_campaign(
        &mut tx,
        tenant_id,
        shop_id,
        sponsor_idle,
        "Done",
        "cpc",
        500,
        "CZK",
        "completed",
    )
    .await;
    let conflict_czk = seed_campaign(
        &mut tx,
        tenant_id,
        shop_id,
        sponsor_conflict,
        "Mix CZK",
        "cpc",
        100,
        "CZK",
        "live",
    )
    .await;
    let _conflict_eur = seed_campaign(
        &mut tx,
        tenant_id,
        shop_id,
        sponsor_conflict,
        "Mix EUR",
        "cpc",
        100,
        "EUR",
        "live",
    )
    .await;
    tx.commit().await.expect("commit seed");

    let billing_day = Utc::now().date_naive() - chrono::Duration::days(3);
    let event_at = Utc.from_utc_datetime(
        &billing_day
            .and_hms_opt(12, 0, 0)
            .expect("valid noon timestamp"),
    );
    let close_at = Utc.from_utc_datetime(
        &(billing_day + chrono::Duration::days(1))
            .and_hms_opt(8, 0, 0)
            .expect("valid close timestamp"),
    );

    let tenant_u64 = u64::try_from(tenant_id).expect("tenant u64");
    let shop_u64 = u64::try_from(shop_id).expect("shop u64");
    let mut events: Vec<Event> = Vec::new();

    // Sponsor CZK: 2 confirmed clicks @ 450 = 900 + 400 viewables @ 2,500/1000 = 1,000 -> 1,900 CZK
    for _ in 0..2 {
        let imp = Uuid::now_v7();
        events.push(billing_event(
            tenant_u64,
            shop_u64,
            u64::try_from(sponsor_czk).expect("u64"),
            u64::try_from(cpc_czk).expect("u64"),
            imp,
            EventType::Click,
            event_at,
        ));
        events.push(billing_event(
            tenant_u64,
            shop_u64,
            0,
            0,
            imp,
            EventType::Landing,
            event_at + chrono::Duration::seconds(5),
        ));
    }
    for _ in 0..400 {
        events.push(billing_event(
            tenant_u64,
            shop_u64,
            u64::try_from(sponsor_czk).expect("u64"),
            u64::try_from(cpm_czk).expect("u64"),
            Uuid::now_v7(),
            EventType::Viewable,
            event_at,
        ));
    }

    // Sponsor EUR: 3 confirmed clicks @ 300 = 900 EUR
    for _ in 0..3 {
        let imp = Uuid::now_v7();
        events.push(billing_event(
            tenant_u64,
            shop_u64,
            u64::try_from(sponsor_eur).expect("u64"),
            u64::try_from(cpc_eur).expect("u64"),
            imp,
            EventType::Click,
            event_at,
        ));
        events.push(billing_event(
            tenant_u64,
            shop_u64,
            0,
            0,
            imp,
            EventType::Landing,
            event_at + chrono::Duration::seconds(3),
        ));
    }

    // Sponsor Conflict: 1 confirmed click, but campaigns disagree on currency so must be skipped
    let imp = Uuid::now_v7();
    events.push(billing_event(
        tenant_u64,
        shop_u64,
        u64::try_from(sponsor_conflict).expect("u64"),
        u64::try_from(conflict_czk).expect("u64"),
        imp,
        EventType::Click,
        event_at,
    ));
    events.push(billing_event(
        tenant_u64,
        shop_u64,
        0,
        0,
        imp,
        EventType::Landing,
        event_at + chrono::Duration::seconds(2),
    ));

    let dedup = format!("billing-close-e2e-{}", Uuid::now_v7());
    sc_analytics::insert_events_batch(&ch, &events, &dedup)
        .await
        .expect("insert events");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    // The window, currency and idempotency guarantees are what this case asserts, so the SIVT gate
    // is stood down explicitly; `the_sivt_gate_holds_a_day_back` proves the gate itself.
    close_due_days_with(
        &pool,
        &ch,
        close_at,
        BillingCloseOptions {
            require_sivt_complete: false,
        },
    )
    .await
    .expect("first billing close");

    let czk_snap = get_usage_snapshot(&pool, tenant, shop_id, sponsor_czk, billing_day)
        .await
        .expect("get czk snapshot")
        .expect("czk sponsor closed");
    assert_eq!(czk_snap.confirmed_clicks, 2);
    assert_eq!(czk_snap.valid_viewables, 400);
    assert_eq!(czk_snap.spend_minor, 1_900);
    assert_eq!(czk_snap.currency.trim(), "CZK");

    let eur_snap = get_usage_snapshot(&pool, tenant, shop_id, sponsor_eur, billing_day)
        .await
        .expect("get eur snapshot")
        .expect("eur sponsor closed independently on the same shop");
    assert_eq!(eur_snap.confirmed_clicks, 3);
    assert_eq!(eur_snap.spend_minor, 900);
    assert_eq!(eur_snap.currency.trim(), "EUR");

    assert!(
        get_usage_snapshot(&pool, tenant, shop_id, sponsor_idle, billing_day)
            .await
            .expect("get idle snapshot")
            .is_none(),
        "a sponsor with zero verified events must not bloat usage_snapshots with empty rows"
    );
    assert!(
        get_usage_snapshot(&pool, tenant, shop_id, sponsor_conflict, billing_day)
            .await
            .expect("get conflict snapshot")
            .is_none(),
        "a sponsor whose campaigns disagree on currency is skipped without blocking other sponsors"
    );

    let ledger = list_ledger_entries(&pool, tenant, shop_id)
        .await
        .expect("list ledger");
    let mut charges: Vec<(Option<i64>, i64)> = ledger
        .iter()
        .map(|entry| (entry.campaign_id, entry.amount_minor))
        .collect();
    charges.sort_unstable();
    let mut expected = vec![
        (Some(cpc_czk), 900),
        (Some(cpm_czk), 1_000),
        (Some(cpc_eur), 900),
    ];
    expected.sort_unstable();
    assert_eq!(
        charges, expected,
        "one charge per billed campaign: CZK 900 + 1,000 and EUR 900"
    );

    // Re-running the close is idempotent and writes no duplicate charges.
    close_due_days_with(
        &pool,
        &ch,
        close_at,
        BillingCloseOptions {
            require_sivt_complete: false,
        },
    )
    .await
    .expect("second billing close");
    let ledger_after = list_ledger_entries(&pool, tenant, shop_id)
        .await
        .expect("list ledger after rerun");
    assert_eq!(ledger_after.len(), 3);
}

#[derive(Debug, clickhouse::Row, serde::Deserialize)]
struct CandidateClick {
    #[serde(with = "clickhouse::serde::uuid")]
    event_id: Uuid,
    #[serde(with = "clickhouse::serde::chrono::datetime64::millis")]
    event_time: chrono::DateTime<Utc>,
}

/// One shop with one sponsor CPC campaign, plus the day it would close.
async fn seeded_cpc_shop(
    pool: &PgPool,
    budget_minor: i64,
    rate_minor: i64,
    days_ago: i64,
) -> (
    TenantId,
    i64,
    i64,
    i64,
    NaiveDate,
    chrono::DateTime<Utc>,
    chrono::DateTime<Utc>,
) {
    let suffix = Uuid::new_v4().simple().to_string();
    let tenant_id: i64 =
        sqlx::query_scalar("INSERT INTO orgs (name, slug) VALUES ($1, $1) RETURNING id")
            .bind(format!("billing-cap-{suffix}"))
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
    .bind(format!("eshop-cap-{suffix}"))
    .fetch_one(&mut *tx)
    .await
    .expect("seed shop");
    let sponsor_id = seed_sponsor(&mut tx, tenant_id, shop_id, "Cap Sponsor").await;
    let campaign_id = sqlx::query_scalar(
        "INSERT INTO campaigns (tenant_id, shop_id, sponsor_id, name, kind, pricing_model, \
         unit_rate_minor, budget_minor, currency, state) \
         VALUES ($1, $2, $3, 'Cap CPC', 'sponsor', 'cpc', $4, $5, 'CZK', 'live') RETURNING id",
    )
    .bind(tenant_id)
    .bind(shop_id)
    .bind(sponsor_id)
    .bind(rate_minor)
    .bind(budget_minor)
    .fetch_one(&mut *tx)
    .await
    .expect("seed campaign");
    tx.commit().await.expect("commit seed");

    let billing_day = Utc::now().date_naive() - chrono::Duration::days(days_ago);
    let event_at = Utc.from_utc_datetime(
        &billing_day
            .and_hms_opt(12, 0, 0)
            .expect("valid noon timestamp"),
    );
    let close_at = Utc.from_utc_datetime(
        &(billing_day + chrono::Duration::days(1))
            .and_hms_opt(8, 0, 0)
            .expect("valid close timestamp"),
    );
    (
        tenant,
        shop_id,
        sponsor_id,
        campaign_id,
        billing_day,
        event_at,
        close_at,
    )
}

async fn publish_confirmed_clicks(
    ch: &clickhouse::Client,
    tenant_id: i64,
    shop_id: i64,
    sponsor_id: i64,
    campaign_id: i64,
    event_at: chrono::DateTime<Utc>,
    count: usize,
) {
    let tenant_u64 = u64::try_from(tenant_id).expect("tenant u64");
    let shop_u64 = u64::try_from(shop_id).expect("shop u64");
    let mut events: Vec<Event> = Vec::new();
    for _ in 0..count {
        let impression = Uuid::now_v7();
        events.push(billing_event(
            tenant_u64,
            shop_u64,
            u64::try_from(sponsor_id).expect("u64"),
            u64::try_from(campaign_id).expect("u64"),
            impression,
            EventType::Click,
            event_at,
        ));
        events.push(billing_event(
            tenant_u64,
            shop_u64,
            0,
            0,
            impression,
            EventType::Landing,
            event_at + chrono::Duration::seconds(4),
        ));
    }
    sc_analytics::insert_events_batch(ch, &events, &format!("cap-{}", Uuid::now_v7()))
        .await
        .expect("insert events");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL and CLICKHOUSE_URL set"]
async fn the_sivt_gate_holds_a_day_back_until_nightly_scoring_completes() {
    let pool = connect().await;
    let ch = sc_analytics::ClickHouseConfig::from_env().client();
    let (tenant, shop_id, sponsor_id, campaign_id, billing_day, event_at, close_at) =
        seeded_cpc_shop(&pool, 0, 450, 4).await;
    publish_confirmed_clicks(
        &ch,
        tenant.as_i64(),
        shop_id,
        sponsor_id,
        campaign_id,
        event_at,
        2,
    )
    .await;

    close_due_days_at(&pool, &ch, close_at)
        .await
        .expect("first billing close");
    assert!(
        get_usage_snapshot(&pool, tenant, shop_id, sponsor_id, billing_day)
            .await
            .expect("get snapshot")
            .is_none(),
        "a day whose nightly SIVT pass has not completed is never invoiced"
    );

    sc_db::repos::traffic_quality::record_sivt_run_complete(
        &pool,
        tenant,
        shop_id,
        billing_day,
        100,
        0,
    )
    .await
    .expect("record SIVT completion");

    close_due_days_at(&pool, &ch, close_at)
        .await
        .expect("second billing close");
    let snapshot = get_usage_snapshot(&pool, tenant, shop_id, sponsor_id, billing_day)
        .await
        .expect("get snapshot")
        .expect("the day closes once SIVT is complete");
    assert_eq!(snapshot.spend_minor, 900, "2 confirmed clicks at 450");
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL and CLICKHOUSE_URL set"]
async fn over_delivery_is_free_so_the_frozen_day_never_exceeds_the_budget() {
    let pool = connect().await;
    let ch = sc_analytics::ClickHouseConfig::from_env().client();
    let (tenant, shop_id, sponsor_id, campaign_id, billing_day, event_at, close_at) =
        seeded_cpc_shop(&pool, 1_000, 450, 4).await;
    publish_confirmed_clicks(
        &ch,
        tenant.as_i64(),
        shop_id,
        sponsor_id,
        campaign_id,
        event_at,
        5,
    )
    .await;

    close_due_days_with(
        &pool,
        &ch,
        close_at,
        BillingCloseOptions {
            require_sivt_complete: false,
        },
    )
    .await
    .expect("billing close");

    let snapshot = get_usage_snapshot(&pool, tenant, shop_id, sponsor_id, billing_day)
        .await
        .expect("get snapshot")
        .expect("the day closes");
    assert_eq!(
        snapshot.spend_minor, 1_000,
        "5 confirmed clicks at 450 is 2,250 raw, capped at the 1,000 budget"
    );
    assert_eq!(
        snapshot.confirmed_clicks, 5,
        "the measured counters stay honest even though the spend is capped"
    );
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL and CLICKHOUSE_URL set"]
async fn a_late_sivt_finding_credits_without_touching_the_frozen_snapshot() {
    let pool = connect().await;
    let ch = sc_analytics::ClickHouseConfig::from_env().client();
    let (tenant, shop_id, sponsor_id, campaign_id, billing_day, event_at, close_at) =
        seeded_cpc_shop(&pool, 0, 450, 4).await;
    publish_confirmed_clicks(
        &ch,
        tenant.as_i64(),
        shop_id,
        sponsor_id,
        campaign_id,
        event_at,
        2,
    )
    .await;

    close_due_days_with(
        &pool,
        &ch,
        close_at,
        BillingCloseOptions {
            require_sivt_complete: false,
        },
    )
    .await
    .expect("billing close");
    let frozen = get_usage_snapshot(&pool, tenant, shop_id, sponsor_id, billing_day)
        .await
        .expect("get snapshot")
        .expect("the day closes");
    assert_eq!(frozen.spend_minor, 900);

    let click: CandidateClick = ch
        .query(
            "SELECT event_id, event_time FROM events FINAL \
             WHERE tenant_id = ? AND shop_id = ? AND event_type = 'click' LIMIT 1",
        )
        .bind(u64::try_from(tenant.as_i64()).expect("tenant u64"))
        .bind(u64::try_from(shop_id).expect("shop u64"))
        .fetch_one()
        .await
        .expect("read the confirmed click");

    sc_analytics::traffic_quality::insert_sivt_labels(
        &ch,
        tenant,
        shop_id,
        &[sc_analytics::traffic_quality::SivtFindingRow {
            event_id: click.event_id,
            event_time: click.event_time,
            sivt_reason: "fast_click".to_string(),
        }],
        sc_workers::sivt::RULE_VERSION,
    )
    .await
    .expect("label the late finding");

    let tick = issue_late_ivt_credits_at(&pool, &ch, close_at, 3)
        .await
        .expect("late-IVT credit pass");
    assert!(
        tick.credits_issued >= 1,
        "at least this shop-day's credit is issued"
    );
    assert!(
        tick.credited_minor >= 450,
        "at least this shop-day's click at 450 is refunded"
    );

    let after = get_usage_snapshot(&pool, tenant, shop_id, sponsor_id, billing_day)
        .await
        .expect("get snapshot")
        .expect("the snapshot still exists");
    assert_eq!(
        after.spend_minor, 900,
        "a late finding never rewrites the frozen snapshot"
    );

    let ledger = list_ledger_entries(&pool, tenant, shop_id)
        .await
        .expect("list ledger");
    let credits: Vec<_> = ledger
        .iter()
        .filter(|entry| entry.entry_type == "credit")
        .collect();
    assert_eq!(credits.len(), 1);
    assert_eq!(
        credits[0].reference_id,
        sc_db::repos::billing::campaign_late_ivt_reference(
            shop_id,
            sponsor_id,
            campaign_id,
            billing_day,
            sc_workers::sivt::RULE_VERSION
        )
    );
    assert_eq!(credits[0].campaign_id, Some(campaign_id));
    assert_eq!(credits[0].billing_day, Some(billing_day));
    assert_eq!(credits[0].amount_minor, 450);

    let rerun = issue_late_ivt_credits_at(&pool, &ch, close_at, 3)
        .await
        .expect("second late-IVT credit pass");
    assert!(
        rerun.credits_issued >= 1,
        "the re-run resolves the same credit idempotently"
    );
    let ledger_after = list_ledger_entries(&pool, tenant, shop_id)
        .await
        .expect("list ledger after rerun");
    assert_eq!(
        ledger_after
            .iter()
            .filter(|entry| entry.entry_type == "credit")
            .count(),
        1,
        "a re-run never double-credits the sponsor"
    );
}

fn billing_day_ago(days_ago: i64) -> NaiveDate {
    Utc::now().date_naive() - chrono::Duration::days(days_ago)
}

fn noon_on(day: NaiveDate) -> DateTime<Utc> {
    Utc.from_utc_datetime(&day.and_hms_opt(12, 0, 0).expect("valid noon timestamp"))
}

fn close_instant_for(day: NaiveDate) -> DateTime<Utc> {
    Utc.from_utc_datetime(
        &(day + chrono::Duration::days(1))
            .and_hms_opt(8, 0, 0)
            .expect("valid close timestamp"),
    )
}

fn without_sivt_gate() -> BillingCloseOptions {
    BillingCloseOptions {
        require_sivt_complete: false,
    }
}

/// One shop with one CZK sponsor and one campaign per `(pricing model, unit rate, budget)` spec, in
/// creation order.
async fn seeded_sponsor_campaigns(
    pool: &PgPool,
    specs: &[(&str, i64, i64)],
) -> (TenantId, i64, i64, Vec<i64>) {
    let suffix = Uuid::new_v4().simple().to_string();
    let tenant_id: i64 =
        sqlx::query_scalar("INSERT INTO orgs (name, slug) VALUES ($1, $1) RETURNING id")
            .bind(format!("billing-capped-{suffix}"))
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
    .bind(format!("eshop-capped-{suffix}"))
    .fetch_one(&mut *tx)
    .await
    .expect("seed shop");
    let sponsor_id = seed_sponsor(&mut tx, tenant_id, shop_id, "Capped Sponsor").await;

    let mut campaign_ids = Vec::with_capacity(specs.len());
    for (index, (model, rate, budget)) in specs.iter().enumerate() {
        let campaign_id: i64 = sqlx::query_scalar(
            "INSERT INTO campaigns (tenant_id, shop_id, sponsor_id, name, kind, pricing_model, \
             unit_rate_minor, budget_minor, currency, state) \
             VALUES ($1, $2, $3, $4, 'sponsor', $5, $6, $7, 'CZK', 'live') RETURNING id",
        )
        .bind(tenant_id)
        .bind(shop_id)
        .bind(sponsor_id)
        .bind(format!("Campaign {index}"))
        .bind(*model)
        .bind(*rate)
        .bind(*budget)
        .fetch_one(&mut *tx)
        .await
        .expect("seed capped campaign");
        campaign_ids.push(campaign_id);
    }
    tx.commit().await.expect("commit seed");
    (tenant, shop_id, sponsor_id, campaign_ids)
}

async fn publish_valid_viewables(
    ch: &clickhouse::Client,
    tenant_id: i64,
    shop_id: i64,
    sponsor_id: i64,
    campaign_id: i64,
    event_at: DateTime<Utc>,
    count: usize,
) {
    let events: Vec<Event> = (0..count)
        .map(|_| {
            billing_event(
                u64::try_from(tenant_id).expect("tenant u64"),
                u64::try_from(shop_id).expect("shop u64"),
                u64::try_from(sponsor_id).expect("sponsor u64"),
                u64::try_from(campaign_id).expect("campaign u64"),
                Uuid::now_v7(),
                EventType::Viewable,
                event_at,
            )
        })
        .collect();
    sc_analytics::insert_events_batch(ch, &events, &format!("cap-view-{}", Uuid::now_v7()))
        .await
        .expect("insert viewables");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
}

fn campaign_row(
    rows: &[sc_db::repos::billing::CampaignUsageSnapshotRow],
    campaign_id: i64,
) -> &sc_db::repos::billing::CampaignUsageSnapshotRow {
    rows.iter()
        .find(|row| row.campaign_id == campaign_id)
        .expect("the campaign has a frozen row for this day")
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL and CLICKHOUSE_URL set"]
async fn a_campaign_is_capped_by_its_own_budget_and_its_idle_sibling_bills_nothing() {
    let pool = connect().await;
    let ch = sc_analytics::ClickHouseConfig::from_env().client();
    let (tenant, shop_id, sponsor_id, campaigns) =
        seeded_sponsor_campaigns(&pool, &[("cpm", 15_000, 10_000), ("cpm", 15_000, 100_000)]).await;
    let (campaign_a, campaign_b) = (campaigns[0], campaigns[1]);

    let day_one = billing_day_ago(5);
    publish_valid_viewables(
        &ch,
        tenant.as_i64(),
        shop_id,
        sponsor_id,
        campaign_a,
        noon_on(day_one),
        1_000,
    )
    .await;
    close_due_days_with(&pool, &ch, close_instant_for(day_one), without_sivt_gate())
        .await
        .expect("day one billing close");

    let day_one_rows =
        list_campaign_usage_snapshots_for_day(&pool, tenant, shop_id, sponsor_id, day_one)
            .await
            .expect("campaign rows for day one");
    assert_eq!(day_one_rows.len(), 2, "both campaigns have a frozen row");
    let a = campaign_row(&day_one_rows, campaign_a);
    assert_eq!(a.verified_gross_minor, 15_000);
    assert_eq!(
        a.billed_gross_minor, 10_000,
        "A is capped at its own 10,000 budget"
    );
    assert_eq!(a.valid_viewables, 1_000);
    let b = campaign_row(&day_one_rows, campaign_b);
    assert_eq!(b.verified_gross_minor, 0);
    assert_eq!(b.billed_gross_minor, 0);
    assert_eq!(b.valid_viewables, 0);

    let snapshot = get_usage_snapshot(&pool, tenant, shop_id, sponsor_id, day_one)
        .await
        .expect("get day one snapshot")
        .expect("day one closes");
    assert_eq!(snapshot.spend_minor, 10_000);
    assert_eq!(snapshot.valid_viewables, 1_000);
    let ledger = list_ledger_entries(&pool, tenant, shop_id)
        .await
        .expect("list ledger");
    assert_eq!(ledger.len(), 1, "a single charge for the capped day");
    assert_eq!(ledger[0].entry_type, "charge");
    assert_eq!(ledger[0].amount_minor, 10_000);

    let day_two = billing_day_ago(4);
    publish_valid_viewables(
        &ch,
        tenant.as_i64(),
        shop_id,
        sponsor_id,
        campaign_a,
        noon_on(day_two),
        1_000,
    )
    .await;
    close_due_days_with(&pool, &ch, close_instant_for(day_two), without_sivt_gate())
        .await
        .expect("day two billing close");

    let day_two_rows =
        list_campaign_usage_snapshots_for_day(&pool, tenant, shop_id, sponsor_id, day_two)
            .await
            .expect("campaign rows for day two");
    let a_day_two = campaign_row(&day_two_rows, campaign_a);
    assert_eq!(
        a_day_two.valid_viewables, 1_000,
        "delivery is still recorded"
    );
    assert_eq!(a_day_two.verified_gross_minor, 15_000);
    assert_eq!(a_day_two.billed_gross_minor, 0, "the cap is already spent");

    let snapshot_two = get_usage_snapshot(&pool, tenant, shop_id, sponsor_id, day_two)
        .await
        .expect("get day two snapshot")
        .expect("day two closes");
    assert_eq!(snapshot_two.spend_minor, 0);
    assert_eq!(snapshot_two.valid_viewables, 1_000);
    let ledger_after = list_ledger_entries(&pool, tenant, shop_id)
        .await
        .expect("list ledger after day two");
    assert_eq!(
        ledger_after.len(),
        1,
        "no new charge is written for a day that bills nothing"
    );

    let history = list_campaign_usage_snapshots_for_campaign(&pool, tenant, shop_id, campaign_a)
        .await
        .expect("campaign A history");
    assert_eq!(
        history
            .iter()
            .map(|row| row.billed_gross_minor)
            .collect::<Vec<_>>(),
        vec![10_000, 0],
        "A's history is ordered by day and sums to its budget"
    );
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL and CLICKHOUSE_URL set"]
async fn concurrent_and_retried_closes_of_one_capped_day_reconcile_exactly_once() {
    let pool = connect().await;
    let ch = sc_analytics::ClickHouseConfig::from_env().client();
    let (tenant, shop_id, sponsor_id, campaigns) =
        seeded_sponsor_campaigns(&pool, &[("cpm", 15_000, 10_000), ("cpm", 15_000, 100_000)]).await;
    let (campaign_a, campaign_b) = (campaigns[0], campaigns[1]);

    let day = billing_day_ago(6);
    publish_valid_viewables(
        &ch,
        tenant.as_i64(),
        shop_id,
        sponsor_id,
        campaign_a,
        noon_on(day),
        1_000,
    )
    .await;

    let close_at = close_instant_for(day);
    let (first, second) = tokio::join!(
        close_due_days_with(&pool, &ch, close_at, without_sivt_gate()),
        close_due_days_with(&pool, &ch, close_at, without_sivt_gate()),
    );
    first.expect("first concurrent close");
    second.expect("second concurrent close");
    close_due_days_with(&pool, &ch, close_at, without_sivt_gate())
        .await
        .expect("sequential retry");

    let rows = list_campaign_usage_snapshots_for_day(&pool, tenant, shop_id, sponsor_id, day)
        .await
        .expect("campaign rows");
    assert_eq!(rows.len(), 2, "exactly one frozen row per campaign");
    assert_eq!(campaign_row(&rows, campaign_a).billed_gross_minor, 10_000);
    assert_eq!(campaign_row(&rows, campaign_b).billed_gross_minor, 0);

    let snapshot = get_usage_snapshot(&pool, tenant, shop_id, sponsor_id, day)
        .await
        .expect("get snapshot")
        .expect("the day closed");
    assert_eq!(snapshot.spend_minor, 10_000);
    assert_eq!(snapshot.valid_viewables, 1_000);

    let ledger = list_ledger_entries(&pool, tenant, shop_id)
        .await
        .expect("list ledger");
    assert_eq!(
        ledger.len(),
        1,
        "one charge despite two racing closes and a retry"
    );
    assert_eq!(ledger[0].amount_minor, 10_000);
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL and CLICKHOUSE_URL set"]
async fn a_legacy_frozen_sponsor_day_keeps_its_snapshot_and_has_no_campaign_detail() {
    let pool = connect().await;
    let ch = sc_analytics::ClickHouseConfig::from_env().client();
    let (tenant, shop_id, sponsor_id, campaigns) =
        seeded_sponsor_campaigns(&pool, &[("cpm", 15_000, 10_000)]).await;

    let day = billing_day_ago(5);
    assert!(freeze_daily_usage_snapshot(
        &pool,
        tenant,
        &CloseSponsorDayInput {
            shop_id,
            sponsor_id,
            billing_day: day,
            valid_renders: 3,
            valid_viewables: 500,
            confirmed_clicks: 0,
            spend_minor: 4_000,
            currency: "CZK".to_string(),
        },
    )
    .await
    .expect("pre-seed the legacy sponsor-day"));
    let legacy_before = get_usage_snapshot(&pool, tenant, shop_id, sponsor_id, day)
        .await
        .expect("get legacy snapshot")
        .expect("legacy day exists");

    publish_valid_viewables(
        &ch,
        tenant.as_i64(),
        shop_id,
        sponsor_id,
        campaigns[0],
        noon_on(day),
        1_000,
    )
    .await;
    let tick = close_due_days_with(&pool, &ch, close_instant_for(day), without_sivt_gate())
        .await
        .expect("billing close over a legacy day");
    assert!(tick.sponsors_already_closed >= 1);

    let legacy_after = get_usage_snapshot(&pool, tenant, shop_id, sponsor_id, day)
        .await
        .expect("get legacy snapshot after close")
        .expect("legacy day still exists");
    assert_eq!(legacy_after.id, legacy_before.id);
    assert_eq!(legacy_after.frozen_at, legacy_before.frozen_at);
    assert_eq!(
        legacy_after.spend_minor, 4_000,
        "the legacy total is untouched"
    );
    assert_eq!(legacy_after.valid_viewables, 500);

    let detail = list_campaign_usage_snapshots_for_day(&pool, tenant, shop_id, sponsor_id, day)
        .await
        .expect("campaign rows for the legacy day");
    assert!(detail.is_empty(), "a legacy day has no campaign detail");

    let ledger = list_ledger_entries(&pool, tenant, shop_id)
        .await
        .expect("list ledger");
    assert_eq!(ledger.len(), 1, "only the legacy charge exists");
    assert_eq!(ledger[0].amount_minor, 4_000);
}

#[derive(Debug, clickhouse::Row, serde::Deserialize)]
struct LabelCandidate {
    #[serde(with = "clickhouse::serde::uuid")]
    event_id: Uuid,
    #[serde(with = "clickhouse::serde::chrono::datetime64::millis")]
    event_time: DateTime<Utc>,
}

/// Labels the first `limit` `event_type` events of one campaign as SIVT, so the next late-IVT pass
/// sees them as findings that arrived after the day froze.
async fn label_late_findings(
    ch: &clickhouse::Client,
    tenant: TenantId,
    shop_id: i64,
    campaign_id: i64,
    event_type: &str,
    limit: usize,
) {
    let candidates: Vec<LabelCandidate> = ch
        .query(&format!(
            "SELECT event_id, event_time FROM events FINAL \
             WHERE tenant_id = ? AND shop_id = ? AND campaign_id = ? AND event_type = ? \
             ORDER BY event_id LIMIT {limit}"
        ))
        .bind(u64::try_from(tenant.as_i64()).expect("tenant u64"))
        .bind(u64::try_from(shop_id).expect("shop u64"))
        .bind(u64::try_from(campaign_id).expect("campaign u64"))
        .bind(event_type)
        .fetch_all()
        .await
        .expect("read the candidate events");
    assert_eq!(
        candidates.len(),
        limit,
        "the fixture published enough events"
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

fn credits_of(
    ledger: &[sc_db::repos::billing::LedgerRow],
) -> Vec<&sc_db::repos::billing::LedgerRow> {
    ledger
        .iter()
        .filter(|entry| entry.entry_type == "credit")
        .collect()
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL and CLICKHOUSE_URL set"]
async fn a_frozen_day_writes_one_charge_per_billed_campaign_that_sums_to_spend() {
    let pool = connect().await;
    let ch = sc_analytics::ClickHouseConfig::from_env().client();
    let (tenant, shop_id, sponsor_id, campaigns) = seeded_sponsor_campaigns(
        &pool,
        &[
            ("cpm", 15_000, 10_000),
            ("cpm", 15_000, 100_000),
            ("cpc", 450, 0),
        ],
    )
    .await;
    let (capped, idle, cpc) = (campaigns[0], campaigns[1], campaigns[2]);

    let day = billing_day_ago(5);
    publish_valid_viewables(
        &ch,
        tenant.as_i64(),
        shop_id,
        sponsor_id,
        capped,
        noon_on(day),
        1_000,
    )
    .await;
    publish_confirmed_clicks(
        &ch,
        tenant.as_i64(),
        shop_id,
        sponsor_id,
        cpc,
        noon_on(day),
        2,
    )
    .await;
    close_due_days_with(&pool, &ch, close_instant_for(day), without_sivt_gate())
        .await
        .expect("billing close");

    let snapshot = get_usage_snapshot(&pool, tenant, shop_id, sponsor_id, day)
        .await
        .expect("get snapshot")
        .expect("the day closes");
    assert_eq!(
        snapshot.spend_minor, 10_900,
        "10,000 capped plus 2 clicks at 450"
    );

    let ledger = list_ledger_entries(&pool, tenant, shop_id)
        .await
        .expect("list ledger");
    let charges: Vec<_> = ledger
        .iter()
        .filter(|entry| entry.entry_type == "charge")
        .collect();
    assert_eq!(charges.len(), 2, "the idle campaign writes no charge");
    assert_eq!(
        charges
            .iter()
            .map(|charge| charge.amount_minor)
            .sum::<i64>(),
        snapshot.spend_minor,
        "the campaign charges reconcile to the frozen sponsor-day"
    );
    assert!(
        charges.iter().all(|charge| charge.billing_day == Some(day)),
        "every campaign charge carries its frozen billing day"
    );

    let capped_charge = charges
        .iter()
        .find(|charge| charge.campaign_id == Some(capped))
        .expect("the capped campaign is charged");
    assert_eq!(capped_charge.amount_minor, 10_000);
    assert_eq!(
        capped_charge.reference_id,
        sc_db::repos::billing::campaign_usage_reference(shop_id, sponsor_id, capped, day)
    );
    let cpc_charge = charges
        .iter()
        .find(|charge| charge.campaign_id == Some(cpc))
        .expect("the CPC campaign is charged");
    assert_eq!(cpc_charge.amount_minor, 900);
    assert!(
        charges
            .iter()
            .all(|charge| charge.campaign_id != Some(idle)),
        "a campaign with no delivery writes no zero-amount charge"
    );
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL and CLICKHOUSE_URL set"]
async fn a_late_sivt_credit_is_capped_at_its_own_campaigns_billed_gross() {
    let pool = connect().await;
    let ch = sc_analytics::ClickHouseConfig::from_env().client();
    let (tenant, shop_id, sponsor_id, campaigns) =
        seeded_sponsor_campaigns(&pool, &[("cpm", 150_000, 10_000), ("cpm", 50_000, 0)]).await;
    let (capped, sibling) = (campaigns[0], campaigns[1]);

    let day = billing_day_ago(5);
    publish_valid_viewables(
        &ch,
        tenant.as_i64(),
        shop_id,
        sponsor_id,
        capped,
        noon_on(day),
        100,
    )
    .await;
    publish_valid_viewables(
        &ch,
        tenant.as_i64(),
        shop_id,
        sponsor_id,
        sibling,
        noon_on(day),
        100,
    )
    .await;
    close_due_days_with(&pool, &ch, close_instant_for(day), without_sivt_gate())
        .await
        .expect("billing close");

    let frozen = list_campaign_usage_snapshots_for_day(&pool, tenant, shop_id, sponsor_id, day)
        .await
        .expect("campaign rows");
    assert_eq!(campaign_row(&frozen, capped).billed_gross_minor, 10_000);
    assert_eq!(campaign_row(&frozen, sibling).billed_gross_minor, 5_000);

    label_late_findings(&ch, tenant, shop_id, capped, "viewable", 100).await;
    issue_late_ivt_credits_at(&pool, &ch, close_instant_for(day), 3)
        .await
        .expect("late-IVT credit pass");

    let ledger = list_ledger_entries(&pool, tenant, shop_id)
        .await
        .expect("list ledger");
    let credits = credits_of(&ledger);
    assert_eq!(credits.len(), 1);
    assert_eq!(credits[0].campaign_id, Some(capped));
    assert_eq!(credits[0].billing_day, Some(day));
    assert_eq!(
        credits[0].amount_minor, 10_000,
        "100 late viewables are worth 15,000 raw, but A only billed 10,000"
    );
    assert_eq!(
        credits[0].reference_id,
        sc_db::repos::billing::campaign_late_ivt_reference(
            shop_id,
            sponsor_id,
            capped,
            day,
            sc_workers::sivt::RULE_VERSION
        )
    );

    let snapshot = get_usage_snapshot(&pool, tenant, shop_id, sponsor_id, day)
        .await
        .expect("get snapshot")
        .expect("the day stays frozen");
    assert_eq!(
        snapshot.spend_minor, 15_000,
        "the frozen day is never rewritten"
    );
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL and CLICKHOUSE_URL set"]
async fn a_late_campaign_credit_is_issued_exactly_once_under_retry() {
    let pool = connect().await;
    let ch = sc_analytics::ClickHouseConfig::from_env().client();
    let (tenant, shop_id, sponsor_id, campaigns) =
        seeded_sponsor_campaigns(&pool, &[("cpc", 1_000, 0)]).await;
    let campaign = campaigns[0];

    let day = billing_day_ago(5);
    publish_confirmed_clicks(
        &ch,
        tenant.as_i64(),
        shop_id,
        sponsor_id,
        campaign,
        noon_on(day),
        10,
    )
    .await;
    close_due_days_with(&pool, &ch, close_instant_for(day), without_sivt_gate())
        .await
        .expect("billing close");
    let frozen = get_usage_snapshot(&pool, tenant, shop_id, sponsor_id, day)
        .await
        .expect("get snapshot")
        .expect("the day closes");
    assert_eq!(frozen.spend_minor, 10_000, "10 clicks at 1,000");

    label_late_findings(&ch, tenant, shop_id, campaign, "click", 2).await;
    for pass in 0..2 {
        issue_late_ivt_credits_at(&pool, &ch, close_instant_for(day), 3)
            .await
            .unwrap_or_else(|error| panic!("late-IVT pass {pass} failed: {error}"));
    }

    let ledger = list_ledger_entries(&pool, tenant, shop_id)
        .await
        .expect("list ledger");
    let credits = credits_of(&ledger);
    assert_eq!(credits.len(), 1, "the retry never adds a second credit");
    assert_eq!(
        credits[0].amount_minor, 2_000,
        "2 late clicks at 1,000 on a 10,000 charge"
    );
    assert_eq!(credits[0].campaign_id, Some(campaign));
    assert_eq!(credits[0].billing_day, Some(day));
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL and CLICKHOUSE_URL set"]
async fn a_legacy_sponsor_day_late_credit_is_capped_at_the_sponsor_spend() {
    let pool = connect().await;
    let ch = sc_analytics::ClickHouseConfig::from_env().client();
    let (tenant, shop_id, sponsor_id, campaigns) =
        seeded_sponsor_campaigns(&pool, &[("cpc", 450, 0)]).await;
    let campaign = campaigns[0];

    let day = billing_day_ago(5);
    assert!(freeze_daily_usage_snapshot(
        &pool,
        tenant,
        &CloseSponsorDayInput {
            shop_id,
            sponsor_id,
            billing_day: day,
            valid_renders: 0,
            valid_viewables: 0,
            confirmed_clicks: 2,
            spend_minor: 300,
            currency: "CZK".to_string(),
        },
    )
    .await
    .expect("freeze the legacy sponsor-day"));

    publish_confirmed_clicks(
        &ch,
        tenant.as_i64(),
        shop_id,
        sponsor_id,
        campaign,
        noon_on(day),
        2,
    )
    .await;
    label_late_findings(&ch, tenant, shop_id, campaign, "click", 1).await;

    issue_late_ivt_credits_at(&pool, &ch, close_instant_for(day), 3)
        .await
        .expect("late-IVT credit pass");

    let ledger = list_ledger_entries(&pool, tenant, shop_id)
        .await
        .expect("list ledger");
    let credits = credits_of(&ledger);
    assert_eq!(credits.len(), 1);
    assert_eq!(
        credits[0].amount_minor, 300,
        "one late click is worth 450 but the legacy day only billed 300"
    );
    assert_eq!(
        credits[0].reference_id,
        sc_db::repos::billing::late_ivt_reference(
            shop_id,
            sponsor_id,
            day,
            sc_workers::sivt::RULE_VERSION
        )
    );
    assert_eq!(
        credits[0].campaign_id, None,
        "legacy credits stay sponsor-level"
    );
    assert_eq!(credits[0].billing_day, None);
}
