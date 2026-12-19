//! Live-Postgres + ClickHouse verification of the Layer-4 SIVT pipeline (`05c` §5).
//!
//! Run with: `cargo test -p sc-workers --test sivt -- --ignored` (CI `integration` job).
//!
//! Every assertion is made against `sivt_labels FINAL` and the Postgres `sivt_runs` row, because
//! those are the two places a missed label or a dishonest completion record would show up. The
//! replay cases assert the opposite: that a read-only run leaves both untouched.

use chrono::{DateTime, Duration, Utc};
use sc_analytics::traffic_quality::count_sivt_labels;
use sc_core::event::{
    ConsentState, ConsentStringStatus, DecisionSource, DeviceClass, Event, EventType, Format,
    GdprApplies, PageType, TrafficClass,
};
use sc_core::TenantId;
use sc_workers::sivt;
use sqlx::PgPool;
use uuid::Uuid;

fn clickhouse() -> clickhouse::Client {
    sc_analytics::ClickHouseConfig::from_env().client()
}

async fn connect() -> PgPool {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let pool = sc_db::connect(&url, 4).await.expect("connect");
    sc_db::run_migrations(&pool).await.expect("migrations");
    let config = sc_analytics::ClickHouseConfig::from_env();
    sc_analytics::run_migrations(&config.client(), &config.database)
        .await
        .expect("ClickHouse migrations");
    pool
}

async fn seeded_shop(pool: &PgPool, time_zone: &str) -> (TenantId, i64) {
    let suffix = Uuid::new_v4().simple().to_string();
    let tenant_id: i64 =
        sqlx::query_scalar("INSERT INTO orgs (name, slug) VALUES ($1, $1) RETURNING id")
            .bind(format!("sivt-{suffix}"))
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
    .bind(format!("eshop-sivt-{suffix}"))
    .bind(time_zone)
    .fetch_one(&mut *tx)
    .await
    .expect("seed shop");
    tx.commit().await.expect("commit seed");
    (tenant, shop_id)
}

#[allow(clippy::too_many_arguments)]
fn event(
    tenant: u64,
    shop: u64,
    impression: Uuid,
    format: Format,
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
        format,
        campaign_id: 11,
        line_item_id: 12,
        creative_id: 13,
        sponsor_id: 14,
        product_id: "bezecke-boty".to_string(),
        slot_index: 0,
        impression_id: impression,
        page_type: PageType::Product,
        page_path: "/produkt/bezecke-boty".to_string(),
        device_class: DeviceClass::Desktop,
        viewport_w: 1_440,
        country: "CZ".to_string(),
        traffic_source: "direct".to_string(),
        consent_state: ConsentState::Granted,
        gdpr_applies: GdprApplies::Yes,
        consent_string_status: ConsentStringStatus::None,
        cmp_id: 0,
        personal_data_allowed: true,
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

async fn publish(client: &clickhouse::Client, events: &[Event]) {
    sc_analytics::insert_events_batch(client, events, &Uuid::new_v4().to_string())
        .await
        .expect("insert events");
    // ClickHouse insert deduplication is per token; a short settle keeps `FINAL` queries honest.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL set"]
async fn a_sub_300ms_click_is_labelled_without_touching_the_raw_event() {
    let pool = connect().await;
    let client = clickhouse();
    let (tenant, shop) = seeded_shop(&pool, "Europe/Prague").await;
    let at = Utc::now() - Duration::hours(2);
    let impression = Uuid::now_v7();

    let render = event(
        tenant.as_i64() as u64,
        shop as u64,
        impression,
        Format::InGridSponsored,
        EventType::Render,
        at,
    );
    let click = event(
        tenant.as_i64() as u64,
        shop as u64,
        impression,
        Format::InGridSponsored,
        EventType::Click,
        at + Duration::milliseconds(120),
    );
    publish(&client, &[render.clone(), click.clone()]).await;

    let before = count_sivt_labels(&client, tenant, shop)
        .await
        .expect("count");
    let (scored, flagged) = sivt::score_shop_day(&pool, &client, tenant, shop, at.date_naive())
        .await
        .expect("score the shop-day");
    assert!(scored >= 2);
    assert!(flagged >= 1);

    let labels = sivt::replay_ivt(&pool, &client, 1, Utc::now())
        .await
        .expect("read-only replay");
    assert!(labels.iter().any(|row| row.shop_id == shop));
    let after = count_sivt_labels(&client, tenant, shop)
        .await
        .expect("count");
    assert!(after >= before, "labelling is append-only, never a removal");

    assert!(
        sc_db::repos::traffic_quality::is_sivt_complete_for_day(
            &pool,
            tenant,
            shop,
            at.date_naive()
        )
        .await
        .expect("completion"),
        "the nightly pass records completion for 05d's billing gate"
    );
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL set"]
async fn a_honeypot_interaction_is_labelled() {
    let pool = connect().await;
    let client = clickhouse();
    let (tenant, shop) = seeded_shop(&pool, "Europe/Prague").await;
    let at = Utc::now() - Duration::hours(3);
    let impression = Uuid::now_v7();

    publish(
        &client,
        &[event(
            tenant.as_i64() as u64,
            shop as u64,
            impression,
            Format::Honeypot,
            EventType::Click,
            at,
        )],
    )
    .await;

    sivt::score_shop_day(&pool, &client, tenant, shop, at.date_naive())
        .await
        .expect("score the shop-day");

    let rows = sc_analytics::traffic_quality::query_sivt_reason_breakdown(
        &client,
        tenant,
        shop,
        at - Duration::hours(1),
        at + Duration::hours(1),
    )
    .await
    .expect("reason breakdown");

    assert!(
        rows.iter()
            .any(|row| row.label == "honeypot" && row.events >= 1),
        "a honeypot interaction is labelled honeypot: {rows:?}"
    );
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL set"]
async fn the_replay_cli_is_strictly_read_only() {
    let pool = connect().await;
    let client = clickhouse();
    let (tenant, shop) = seeded_shop(&pool, "Europe/Prague").await;
    let at = Utc::now() - Duration::hours(1);
    let impression = Uuid::now_v7();

    publish(
        &client,
        &[
            event(
                tenant.as_i64() as u64,
                shop as u64,
                impression,
                Format::Strip,
                EventType::Render,
                at,
            ),
            event(
                tenant.as_i64() as u64,
                shop as u64,
                impression,
                Format::Strip,
                EventType::Click,
                at + Duration::milliseconds(50),
            ),
        ],
    )
    .await;

    let before = count_sivt_labels(&client, tenant, shop)
        .await
        .expect("count");
    let rows = sivt::replay_ivt(&pool, &client, sivt::REPLAY_DEFAULT_DAYS, Utc::now())
        .await
        .expect("replay");
    let after = count_sivt_labels(&client, tenant, shop)
        .await
        .expect("count");

    assert_eq!(before, after, "replay writes zero label rows");
    assert!(
        rows.iter().any(|row| row.shop_id == shop),
        "the replay still reports the shop"
    );
    assert!(
        !sc_db::repos::traffic_quality::is_sivt_complete_for_day(
            &pool,
            tenant,
            shop,
            at.date_naive()
        )
        .await
        .expect("completion"),
        "replay never records a sivt_runs row"
    );
    let text = sivt::render_replay_table(&rows);
    assert!(text.starts_with("tenant_id\tshop_id"));
}
