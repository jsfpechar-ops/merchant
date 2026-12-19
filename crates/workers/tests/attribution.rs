//! Live-Postgres + ClickHouse verification of verified-order attribution (`04f` §5).
//!
//! Run with: `cargo test -p sc-workers --test attribution -- --ignored` (CI `integration` job).
//!
//! Every case is asserted against `attributed_orders FINAL` and the Postgres `orders` row, because
//! those are the two places a double-attributed or IVT-attributed order would show up.

use chrono::{DateTime, Duration, Utc};
use sc_core::event::{
    ConsentState, ConsentStringStatus, DecisionSource, DeviceClass, Event, EventType, Format,
    GdprApplies, PageType, TrafficClass,
};
use sc_core::limits::{CLICK_ATTRIBUTION_WINDOW, LANDING_CONFIRMATION_WINDOW};
use sc_core::state_machines::AttributionState;
use sc_core::TenantId;
use sc_db::repos::orders::{self, VerifiedOrderInput};
use sc_workers::attribution::attribute_once;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

async fn connect() -> PgPool {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let pool = sc_db::connect(&url, 4).await.expect("connect");
    sc_db::run_migrations(&pool).await.expect("migrations");
    pool
}

async fn seeded_shop(pool: &PgPool) -> (TenantId, i64) {
    let suffix = Uuid::new_v4().simple().to_string();
    let tenant_id: i64 =
        sqlx::query_scalar("INSERT INTO orgs (name, slug) VALUES ($1, $1) RETURNING id")
            .bind(format!("attribution-{suffix}"))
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
    .bind(format!("eshop-attr-{suffix}"))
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
    event_type: EventType,
    product_id: &str,
    at_time: DateTime<Utc>,
    traffic_class: TrafficClass,
    ivt_flags: u32,
    personal_data_allowed: bool,
    visitor_id: Option<Uuid>,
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
        campaign_id: 11,
        line_item_id: 12,
        creative_id: 13,
        sponsor_id: 14,
        product_id: product_id.to_string(),
        slot_index: 0,
        impression_id: impression,
        page_type: PageType::Product,
        page_path: "/produkt/bezecke-boty".to_string(),
        device_class: DeviceClass::Desktop,
        viewport_w: 1440,
        country: "CZ".to_string(),
        traffic_source: "direct".to_string(),
        consent_state: if personal_data_allowed {
            ConsentState::Granted
        } else {
            ConsentState::Denied
        },
        gdpr_applies: GdprApplies::Yes,
        consent_string_status: ConsentStringStatus::None,
        cmp_id: 0,
        personal_data_allowed,
        visitor_id,
        session_id: None,
        ivt_flags,
        traffic_class,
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

/// A confirmed click: `click` plus the `landing` that confirms it inside 60 s.
fn confirmed_click(
    tenant: u64,
    shop: u64,
    product_id: &str,
    at_time: DateTime<Utc>,
    traffic_class: TrafficClass,
) -> Vec<Event> {
    let impression = Uuid::now_v7();
    let landing_at = at_time + LANDING_CONFIRMATION_WINDOW / 2;
    vec![
        event(
            tenant,
            shop,
            impression,
            EventType::Click,
            product_id,
            at_time,
            traffic_class,
            0,
            false,
            None,
        ),
        event(
            tenant,
            shop,
            impression,
            EventType::Landing,
            product_id,
            landing_at,
            TrafficClass::Valid,
            0,
            false,
            None,
        ),
    ]
}

#[derive(Debug, clickhouse::Row, serde::Deserialize)]
struct AttributionRow {
    model: String,
    match_kind: String,
    reversed: u8,
    version: u64,
}

async fn attributed_rows(
    ch: &clickhouse::Client,
    tenant: i64,
    shop: i64,
    order_id: &str,
) -> Vec<AttributionRow> {
    ch.query(
        "SELECT model, match_kind, reversed, version FROM attributed_orders FINAL \
         WHERE tenant_id = ? AND shop_id = ? AND order_id = ? ORDER BY model",
    )
    .bind(u64::try_from(tenant).expect("tenant"))
    .bind(u64::try_from(shop).expect("shop"))
    .bind(order_id)
    .fetch_all::<AttributionRow>()
    .await
    .expect("read attributed rows")
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL and CLICKHOUSE_URL set"]
async fn attribution_matches_same_product_and_halo_orders_at_most_once() {
    let pool = connect().await;
    let ch = sc_analytics::ClickHouseConfig::from_env().client();
    let (tenant, shop_id) = seeded_shop(&pool).await;
    let tenant_u64 = u64::try_from(tenant.as_i64()).expect("tenant");
    let shop_u64 = u64::try_from(shop_id).expect("shop");
    let now = Utc::now();

    let order_a = "2026004001";
    let order_b = "2026004002";
    // Order A lands at -90m (after the -2h SKU-1 click, before the -1h SKU-9 click), while
    // Order B lands at `now` (after the -1h SKU-9 click).
    let order_a_time = now - Duration::minutes(90);
    orders::upsert_verified_order(
        &pool,
        tenant,
        &VerifiedOrderInput::new(
            shop_id,
            order_a,
            129_950,
            "CZK",
            json!([{ "product_id": "SKU-1", "quantity": 1, "price_minor": 129_950 }]),
            order_a_time,
        ),
    )
    .await
    .expect("order a");
    orders::upsert_verified_order(
        &pool,
        tenant,
        &VerifiedOrderInput::new(
            shop_id,
            order_b,
            59_900,
            "CZK",
            json!([{ "product_id": "SKU-1", "quantity": 1, "price_minor": 59_900 }]),
            now,
        ),
    )
    .await
    .expect("order b");

    // Order A was preceded by a click on its own product; order B by a click on another product.
    let mut events = confirmed_click(
        tenant_u64,
        shop_u64,
        "SKU-1",
        now - Duration::hours(2),
        TrafficClass::Valid,
    );
    events.extend(confirmed_click(
        tenant_u64,
        shop_u64,
        "SKU-9",
        now - Duration::hours(1),
        TrafficClass::Valid,
    ));
    // A click eight days before the order is outside the 7-day window.
    events.extend(confirmed_click(
        tenant_u64,
        shop_u64,
        "SKU-1",
        now - CLICK_ATTRIBUTION_WINDOW - Duration::days(1),
        TrafficClass::Valid,
    ));
    let dedup = format!("attribution-{order_a}-{}", Uuid::now_v7());
    sc_analytics::insert_events_batch(&ch, &events, &dedup)
        .await
        .expect("insert events");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    let report = attribute_once(&pool, &ch, now).await.expect("first pass");
    assert!(report.claimed >= 2);
    assert!(report.attributed >= 2);

    // Same-product for A (ordered at -90m, so its last click is the -2h SKU-1 click),
    // halo for B (ordered at `now`, so its nearest clean click is the -1h SKU-9 click).
    let rows_a = attributed_rows(&ch, tenant.as_i64(), shop_id, order_a).await;
    assert_eq!(rows_a.len(), 1, "one row per model");
    assert_eq!(rows_a[0].model, "click_7d");
    assert_eq!(rows_a[0].match_kind, "same_product");
    assert_eq!(rows_a[0].reversed, 0);

    let rows_b = attributed_rows(&ch, tenant.as_i64(), shop_id, order_b).await;
    assert_eq!(rows_b.len(), 1);
    assert_eq!(rows_b[0].match_kind, "halo");

    // Re-running the worker must not attribute either order again or add a second row per model.
    let again = attribute_once(&pool, &ch, now).await.expect("second pass");
    assert_eq!(
        again.attributed, 0,
        "an attributed order leaves the pending set"
    );
    assert_eq!(
        attributed_rows(&ch, tenant.as_i64(), shop_id, order_a)
            .await
            .len(),
        1
    );

    let stored = orders::get_order(&pool, tenant, shop_id, order_a)
        .await
        .expect("read order")
        .expect("order a exists");
    assert_eq!(stored.state, AttributionState::Attributed);
    assert!(!stored.attribution_pending);
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL and CLICKHOUSE_URL set"]
async fn a_cancelled_order_is_reversed_and_an_ivt_click_never_attributes() {
    let pool = connect().await;
    let ch = sc_analytics::ClickHouseConfig::from_env().client();
    let (tenant, shop_id) = seeded_shop(&pool).await;
    let (ivt_tenant, ivt_shop_id) = seeded_shop(&pool).await;
    let tenant_u64 = u64::try_from(tenant.as_i64()).expect("tenant");
    let shop_u64 = u64::try_from(shop_id).expect("shop");
    let ivt_tenant_u64 = u64::try_from(ivt_tenant.as_i64()).expect("ivt tenant");
    let ivt_shop_u64 = u64::try_from(ivt_shop_id).expect("ivt shop");
    let now = Utc::now();

    let attributed_order = "2026005001";
    let ivt_order = "2026005002";
    orders::upsert_verified_order(
        &pool,
        tenant,
        &VerifiedOrderInput::new(
            shop_id,
            attributed_order,
            99_900,
            "CZK",
            json!([{ "product_id": "SKU-7", "quantity": 1, "price_minor": 99_900 }]),
            now,
        ),
    )
    .await
    .expect("attributed order");
    orders::upsert_verified_order(
        &pool,
        ivt_tenant,
        &VerifiedOrderInput::new(
            ivt_shop_id,
            ivt_order,
            49_900,
            "CZK",
            json!([{ "product_id": "SKU-7", "quantity": 1, "price_minor": 49_900 }]),
            now,
        ),
    )
    .await
    .expect("ivt order");

    let mut events = confirmed_click(
        tenant_u64,
        shop_u64,
        "SKU-7",
        now - Duration::hours(3),
        TrafficClass::Valid,
    );
    // Isolated on its own shop with zero valid clicks so only the GIVT click could match.
    events.extend(confirmed_click(
        ivt_tenant_u64,
        ivt_shop_u64,
        "SKU-7",
        now - Duration::minutes(30),
        TrafficClass::Givt,
    ));
    sc_analytics::insert_events_batch(
        &ch,
        &events,
        &format!("attribution-reversal-{attributed_order}-{}", Uuid::now_v7()),
    )
    .await
    .expect("insert events");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    let report = attribute_once(&pool, &ch, now).await.expect("pass");
    assert!(report.attributed >= 1);

    let rows = attributed_rows(&ch, tenant.as_i64(), shop_id, attributed_order).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].reversed, 0, "not reversed yet");

    // The IVT order must not be attributed to the GIVT click.
    assert!(
        attributed_rows(&ch, ivt_tenant.as_i64(), ivt_shop_id, ivt_order)
            .await
            .is_empty(),
        "a givt click never attributes an order"
    );

    let reversal = orders::reverse_verified_order(&pool, tenant, shop_id, attributed_order, None)
        .await
        .expect("reverse")
        .expect("the order exists");
    assert_eq!(reversal.previous, AttributionState::Attributed);
    assert_eq!(reversal.current, AttributionState::Reversed);

    let reverse_report = attribute_once(&pool, &ch, now)
        .await
        .expect("reversal pass");
    assert_eq!(reverse_report.reversed, 1);

    let rows = attributed_rows(&ch, tenant.as_i64(), shop_id, attributed_order).await;
    assert_eq!(rows.len(), 1, "still one row per model");
    assert_eq!(rows[0].reversed, 1, "reversed = 1");
    assert!(rows[0].version > 1, "the reversal carries a higher version");

    let stored = orders::get_order(&pool, tenant, shop_id, attributed_order)
        .await
        .expect("read order")
        .expect("order exists");
    assert_eq!(stored.state, AttributionState::Reversed);
    assert!(!stored.attribution_pending);

    let transitions: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM state_transitions \
         WHERE tenant_id = $1 AND entity_type = 'order' AND entity_id = $2 \
           AND from_state = 'attributed' AND to_state = 'reversed'",
    )
    .bind(tenant.as_i64())
    .bind(stored.id.to_string())
    .fetch_one(&pool)
    .await
    .expect("count transitions");
    assert_eq!(transitions, 1, "attributed -> reversed is logged once");
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL and CLICKHOUSE_URL set"]
async fn a_duplicate_order_delivery_keeps_exactly_one_row_and_one_attribution() {
    let pool = connect().await;
    let ch = sc_analytics::ClickHouseConfig::from_env().client();
    let (tenant, shop_id) = seeded_shop(&pool).await;
    let now = Utc::now();

    let external_id = "2026006001";
    for _ in 0..2 {
        orders::upsert_verified_order(
            &pool,
            tenant,
            &VerifiedOrderInput::new(
                shop_id,
                external_id,
                19_900,
                "CZK",
                json!([{ "product_id": "SKU-3", "quantity": 1, "price_minor": 19_900 }]),
                now,
            ),
        )
        .await
        .expect("duplicate delivery");
    }

    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM orders WHERE shop_id = $1 AND external_id = $2")
            .bind(shop_id)
            .bind(external_id)
            .fetch_one(&pool)
            .await
            .expect("count orders");
    assert_eq!(count, 1, "UNIQUE (shop_id, external_id) keeps one row");

    let tenant_u64 = u64::try_from(tenant.as_i64()).expect("tenant");
    let shop_u64 = u64::try_from(shop_id).expect("shop");
    let events = confirmed_click(
        tenant_u64,
        shop_u64,
        "SKU-3",
        now - Duration::hours(5),
        TrafficClass::Valid,
    );
    sc_analytics::insert_events_batch(
        &ch,
        &events,
        &format!("attribution-dup-{external_id}-{}", Uuid::now_v7()),
    )
    .await
    .expect("insert events");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    attribute_once(&pool, &ch, now).await.expect("first pass");
    attribute_once(&pool, &ch, now).await.expect("second pass");

    let rows = attributed_rows(&ch, tenant.as_i64(), shop_id, external_id).await;
    assert_eq!(rows.len(), 1, "exactly one row per model after two passes");
    assert_eq!(rows[0].reversed, 0);
}
