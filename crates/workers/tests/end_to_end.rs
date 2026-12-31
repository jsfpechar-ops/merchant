//! End-to-end worker flow: request → outbox → NATS JetStream → compile → CDN files.
//!
//! Run with: `cargo test -p sc-workers -- --ignored` (CI `integration` job).

use async_nats::jetstream::{self, consumer::pull};
use chrono::Utc;
use sc_core::limits::{CATALOG_BURST_DEBOUNCE, PUBLISH_DEBOUNCE};
use sc_core::setup::VersionCheckPayload;
use sc_core::state_machines::{CampaignEvent, CreativeEvent};
use sc_core::TenantId;
use sc_db::repos::{
    billing, campaigns, creatives, line_items, placements, publishes, shops, sponsors,
};
use sc_workers::outbox::{dispatch_outbox_once, ensure_worker_stream, handle_publish_message};
use sc_workers::publisher::{
    compile_and_publish, CdnTarget, LocalFileCdnTarget, PublishOutcome, SETUP_SCHEMA,
};
use sc_workers::{outbox as worker_outbox, pacing};
use sqlx::PgPool;
use std::path::PathBuf;
use std::time::Duration as StdDuration;

struct Seeded {
    pool: PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    publish_id: i64,
    version: i64,
    cdn_root: PathBuf,
}

async fn seed(pool: PgPool) -> Seeded {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let tenant_id: i64 =
        sqlx::query_scalar("INSERT INTO orgs (name, slug) VALUES ($1, $1) RETURNING id")
            .bind(format!("workers-{suffix}"))
            .fetch_one(&pool)
            .await
            .expect("insert org");
    let tenant = TenantId(tenant_id);

    let user_id: i64 = sqlx::query_scalar("INSERT INTO users (email) VALUES ($1) RETURNING id")
        .bind(format!("workers-{suffix}@example.com"))
        .fetch_one(&pool)
        .await
        .expect("insert user");
    let mut tx = sc_db::begin_tenant_tx(&pool, tenant)
        .await
        .expect("tenant tx");
    sqlx::query("INSERT INTO memberships (tenant_id, user_id, role) VALUES ($1, $2, 'owner')")
        .bind(tenant_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .expect("insert membership");
    tx.commit().await.expect("commit membership");

    let shop_id = shops::create_shop(
        &pool,
        tenant,
        &shops::NewShop {
            platform: "shoptet".to_string(),
            external_id: format!("shop-{suffix}"),
            time_zone: "Europe/Prague".to_string(),
            currency: "CZK".to_string(),
        },
    )
    .await
    .expect("create shop");

    let placement_id = placements::create_placement(
        &pool,
        tenant,
        &placements::NewPlacement {
            shop_id,
            format: "hero_carousel".to_string(),
            page_types: serde_json::json!(["home"]),
            anchor: serde_json::json!({ "preset": "shoptet.step.home.top" }),
            rules: serde_json::json!({}),
        },
    )
    .await
    .expect("create placement");

    let live_campaign = campaigns::create_campaign(
        &pool,
        tenant,
        &campaigns::NewCampaign {
            shop_id,
            sponsor_id: None,
            name: "House spring".to_string(),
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

    let draft_campaign = campaigns::create_campaign(
        &pool,
        tenant,
        &campaigns::NewCampaign {
            shop_id,
            sponsor_id: None,
            name: "Draft never ships".to_string(),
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
    .expect("create draft campaign");

    for event in [CampaignEvent::Submit, CampaignEvent::ChecksPassedNow] {
        campaigns::transition_campaign_state(&pool, tenant, live_campaign, event, "test")
            .await
            .expect("campaign transition");
    }

    let mut line_item_ids = Vec::new();
    for campaign_id in [live_campaign, draft_campaign] {
        let line_item_id = line_items::create_line_item(
            &pool,
            tenant,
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
        .expect("create line item");
        line_item_ids.push((line_item_id, campaign_id));

        let creative_id = creatives::create_creative(
            &pool,
            tenant,
            &creatives::NewCreative {
                line_item_id,
                kind: "banner_image".to_string(),
                content_hash: format!("{suffix:0>32}").chars().take(32).collect(),
                asset_urls: serde_json::json!({
                    "desktop": format!("/media/{suffix:0>32}"),
                    "mobile": format!("/media/{suffix:0>32}"),
                }),
                href: Some("/kategorie/psi/".to_string()),
                alt_text: "Jarní banner".to_string(),
            },
        )
        .await
        .expect("create creative");

        for event in [
            CreativeEvent::StartProcessing,
            CreativeEvent::ChecksPassed,
            CreativeEvent::Approve,
        ] {
            creatives::transition_creative_state(&pool, tenant, creative_id, event, "test")
                .await
                .expect("creative transition");
        }
    }

    let (publish_id, version) = publishes::request_publish(
        &pool,
        tenant,
        shop_id,
        &serde_json::json!({ "schema": 3, "reason": "tests" }),
        "test",
    )
    .await
    .expect("request publish");

    Seeded {
        pool,
        tenant_id: tenant,
        shop_id,
        publish_id,
        version,
        cdn_root: std::env::temp_dir().join(format!("sc-cdn-{suffix}")),
    }
}

#[tokio::test]
#[ignore = "requires live Postgres, ClickHouse and NATS with DATABASE_URL/CLICKHOUSE_*/NATS_URL set"]
async fn publish_request_travels_through_the_outbox_and_lands_on_the_cdn() {
    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let pool = sc_db::connect(&database_url, 4).await.expect("connect");
    sc_db::run_migrations(&pool).await.expect("migrations");

    let seeded = seed(pool).await;
    let cdn = LocalFileCdnTarget::new(&seeded.cdn_root);

    let nats_url =
        std::env::var("NATS_URL").unwrap_or_else(|_| "nats://127.0.0.1:4222".to_string());
    let jetstream = worker_outbox::connect(&nats_url).await.expect("NATS");
    let stream_name = std::env::var("WORKER_EVENTS_STREAM")
        .unwrap_or_else(|_| worker_outbox::DEFAULT_EVENTS_STREAM.to_string());
    let stream = ensure_worker_stream(&jetstream, &stream_name)
        .await
        .expect("ensure stream");

    let early = dispatch_outbox_once(&seeded.pool, &jetstream, 100)
        .await
        .expect("dispatch outbox");
    assert_eq!(
        early, 0,
        "a publish request waits for PUBLISH_DEBOUNCE before dispatch"
    );

    tokio::time::sleep(PUBLISH_DEBOUNCE + StdDuration::from_secs(1)).await;
    let dispatched = dispatch_outbox_once(&seeded.pool, &jetstream, 100)
        .await
        .expect("dispatch outbox");
    assert!(dispatched >= 1, "the publish request is dispatched");

    let key = format!("publish:{}:{}", seeded.publish_id, seeded.version);
    let published_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM outbox WHERE tenant_id = $1 AND idempotency_key = $2 AND published_at IS NOT NULL",
    )
    .bind(seeded.tenant_id.as_i64())
    .bind(&key)
    .fetch_one(&seeded.pool)
    .await
    .expect("check outbox row published");
    assert_eq!(published_count, 1, "our outbox row is marked published");

    let published_at_before = published_at(&seeded.pool, seeded.tenant_id, &key).await;
    dispatch_outbox_once(&seeded.pool, &jetstream, 100)
        .await
        .expect("second dispatch");
    assert_eq!(
        published_at(&seeded.pool, seeded.tenant_id, &key).await,
        published_at_before,
        "a dispatched row is never sent twice, whatever else is queued"
    );

    let consumer: jetstream::consumer::Consumer<pull::Config> = stream
        .get_or_create_consumer(
            worker_outbox::PUBLISH_CONSUMER,
            pull::Config {
                durable_name: Some(worker_outbox::PUBLISH_CONSUMER.to_string()),
                filter_subject: worker_outbox::PUBLISH_SUBJECT.to_string(),
                ack_policy: jetstream::consumer::AckPolicy::Explicit,
                ack_wait: StdDuration::from_secs(30),
                max_ack_pending: 16,
                ..Default::default()
            },
        )
        .await
        .expect("consumer");
    let mut messages = consumer.messages().await.expect("messages");

    let mut handled = None;
    for _ in 0..100 {
        let next = tokio::time::timeout(
            StdDuration::from_secs(10),
            futures::StreamExt::next(&mut messages),
        )
        .await
        .expect("message within timeout")
        .expect("stream item")
        .expect("message");
        let payload: serde_json::Value =
            serde_json::from_slice(&next.payload).expect("payload JSON");
        if payload
            .get("publish_id")
            .and_then(serde_json::Value::as_i64)
            == Some(seeded.publish_id)
        {
            let outcome = handle_publish_message(&seeded.pool, &cdn, &next.payload)
                .await
                .expect("handle publish");
            next.ack().await.expect("ack");
            handled = outcome;
            break;
        }
        next.ack().await.expect("ack unrelated message");
    }
    assert_eq!(
        handled,
        Some(PublishOutcome::Live),
        "the consumer drives the publish to Live"
    );

    let setup_path = seeded
        .cdn_root
        .join("s")
        .join(format!("{}.json", seeded.shop_id));
    let version_path = seeded
        .cdn_root
        .join("v")
        .join(format!("{}.json", seeded.shop_id));
    assert!(setup_path.exists(), "/s/{{shop}}.json is written");
    assert!(version_path.exists(), "/v/{{shop}}.json is written");

    let setup: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&setup_path).expect("read setup"))
            .expect("setup JSON");
    assert_eq!(setup["schema"], SETUP_SCHEMA);
    assert_eq!(setup["version"], seeded.version);
    assert_eq!(setup["shop_id"], seeded.shop_id);

    let version_payload: VersionCheckPayload =
        serde_json::from_slice(&std::fs::read(&version_path).expect("read version"))
            .expect("version JSON parses into the SDK contract");
    assert_eq!(version_payload.shop_id, seeded.shop_id);
    assert_eq!(version_payload.version as i64, seeded.version);

    let candidates = setup["placements"][0]["candidates"]
        .as_array()
        .expect("candidates");
    assert_eq!(candidates.len(), 1, "only the live campaign is published");
    assert_eq!(
        setup["placements"][0]["fallback"], candidates[0]["li"],
        "the live house line item is the fallback"
    );

    let state: String = sqlx::query_scalar("SELECT state FROM publishes WHERE id = $1")
        .bind(seeded.publish_id)
        .fetch_one(&seeded.pool)
        .await
        .expect("publish state");
    assert_eq!(state, "live");

    let second = compile_and_publish(&seeded.pool, &cdn, seeded.tenant_id, seeded.publish_id)
        .await
        .expect("second compile is a no-op");
    assert_eq!(
        second,
        PublishOutcome::Skipped,
        "a live publish is not recompiled"
    );

    let _: &dyn CdnTarget = &cdn;
}

#[tokio::test]
#[ignore = "requires live Postgres, ClickHouse and NATS with DATABASE_URL/CLICKHOUSE_*/NATS_URL set"]
async fn invalid_publish_never_overwrites_the_live_setup() {
    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let pool = sc_db::connect(&database_url, 4).await.expect("connect");
    sc_db::run_migrations(&pool).await.expect("migrations");

    let seeded = seed(pool).await;
    let cdn = LocalFileCdnTarget::new(&seeded.cdn_root);

    let first = compile_and_publish(&seeded.pool, &cdn, seeded.tenant_id, seeded.publish_id)
        .await
        .expect("first publish");
    assert_eq!(first, PublishOutcome::Live);

    let before = std::fs::read(
        seeded
            .cdn_root
            .join("s")
            .join(format!("{}.json", seeded.shop_id)),
    )
    .expect("read live setup");

    // Protocol-relative `//` passes Postgres's `LIKE '/%'` CHECK constraint while
    // `validate_safe_href` rejects it, letting us verify publish-time validation.
    let mut tx = sc_db::begin_tenant_tx(&seeded.pool, seeded.tenant_id)
        .await
        .expect("tenant tx");
    sqlx::query("UPDATE creatives SET href = '//unsafe.example/' WHERE tenant_id = $1")
        .bind(seeded.tenant_id.as_i64())
        .execute(&mut *tx)
        .await
        .expect("break a creative href");
    tx.commit().await.expect("commit");

    let (second_publish, second_version) = publishes::request_publish(
        &seeded.pool,
        seeded.tenant_id,
        seeded.shop_id,
        &serde_json::json!({ "schema": 3 }),
        "test",
    )
    .await
    .expect("request second publish");
    assert!(second_version > seeded.version);

    let outcome = compile_and_publish(&seeded.pool, &cdn, seeded.tenant_id, second_publish)
        .await
        .expect("second publish");
    assert_eq!(
        outcome,
        PublishOutcome::Invalid,
        "an unsafe href makes the publish invalid"
    );

    let after = std::fs::read(
        seeded
            .cdn_root
            .join("s")
            .join(format!("{}.json", seeded.shop_id)),
    )
    .expect("read live setup");
    assert_eq!(before, after, "the live setup is left untouched");

    let state: String = sqlx::query_scalar("SELECT state FROM publishes WHERE id = $1")
        .bind(second_publish)
        .fetch_one(&seeded.pool)
        .await
        .expect("publish state");
    assert_eq!(state, "invalid");

    let reason: Option<String> = sqlx::query_scalar(
        "SELECT COALESCE(reason, '') FROM state_transitions WHERE tenant_id = $1 \
         AND entity_type = 'publish' AND entity_id = $2 AND to_state = 'invalid' \
         ORDER BY id DESC LIMIT 1",
    )
    .bind(seeded.tenant_id.as_i64())
    .bind(second_publish.to_string())
    .fetch_optional(&seeded.pool)
    .await
    .expect("invalid transition reason");
    assert!(
        reason.unwrap_or_default().contains("href"),
        "the validation reason is recorded"
    );
}

#[tokio::test]
#[ignore = "requires live Postgres and ClickHouse with DATABASE_URL/CLICKHOUSE_* set"]
async fn pacing_reads_guaranteed_targets_across_tenants() {
    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let pool = sc_db::connect(&database_url, 4).await.expect("connect");
    sc_db::run_migrations(&pool).await.expect("migrations");
    let seeded = seed(pool.clone()).await;

    let targets = pacing::load_targets(&pool)
        .await
        .expect("load pacing targets");
    let target = targets
        .iter()
        .find(|target| target.shop_id == seeded.shop_id)
        .expect("the seeded guaranteed line item is a pacing target");
    assert_eq!(target.overall_goal, 1_000);
    assert!(target.campaign_id > 0);

    let client = sc_analytics::ClickHouseConfig::from_env().client();
    let mut debounce = pacing::PublishDebounce::default();
    let tick = pacing::pacing_tick(&pool, &client, &mut debounce)
        .await
        .expect("pacing tick");
    assert!(
        tick.evaluated >= 1,
        "the tick evaluated at least one target"
    );

    let elapsed = Utc::now().timestamp() as f64;
    let next = pacing::compute_pacing_probability(elapsed, elapsed * 2.0, 0, 1_000, 0.5);
    assert!((0.0..=1.0).contains(&next));
}

/// Inserts a `catalog.v1.dirty` row that is `age` old, so the debounce window can be exercised
/// without sleeping for the full 30 seconds.
async fn enqueue_catalog_dirty(
    pool: &PgPool,
    tenant: TenantId,
    shop_id: i64,
    age: StdDuration,
) -> String {
    let key = format!("catalog_dirty:{shop_id}:{}", uuid::Uuid::new_v4().simple());
    let mut tx = sc_db::begin_tenant_tx(pool, tenant)
        .await
        .expect("tenant tx");
    sqlx::query(
        "INSERT INTO outbox (id, tenant_id, topic, idempotency_key, payload, created_at) \
         VALUES ($1, $2, $3, $4, $5, NOW() - $6::interval)",
    )
    .bind(uuid::Uuid::now_v7())
    .bind(tenant.as_i64())
    .bind(sc_db::repos::outbox::CATALOG_DIRTY_TOPIC)
    .bind(&key)
    .bind(serde_json::json!({
        "tenant_id": tenant.as_i64(),
        "shop_id": shop_id,
        "in_stock": false,
    }))
    .bind(format!("{} seconds", age.as_secs()))
    .execute(&mut *tx)
    .await
    .expect("insert catalog dirty row");
    tx.commit().await.expect("commit catalog dirty row");
    key
}

async fn published_at(
    pool: &PgPool,
    tenant: TenantId,
    key: &str,
) -> Option<chrono::DateTime<chrono::Utc>> {
    let mut tx = sc_db::begin_tenant_tx(pool, tenant)
        .await
        .expect("tenant tx");
    let stamp: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar(
        "SELECT published_at FROM outbox WHERE tenant_id = $1 AND idempotency_key = $2",
    )
    .bind(tenant.as_i64())
    .bind(key)
    .fetch_optional(&mut *tx)
    .await
    .expect("read published_at");
    tx.commit().await.expect("commit read");
    stamp
}

async fn outbox_state(pool: &PgPool, tenant: TenantId, key: &str) -> bool {
    let mut tx = sc_db::begin_tenant_tx(pool, tenant)
        .await
        .expect("tenant tx");
    let published: Option<bool> = sqlx::query_scalar(
        "SELECT published_at IS NOT NULL FROM outbox WHERE tenant_id = $1 AND idempotency_key = $2",
    )
    .bind(tenant.as_i64())
    .bind(key)
    .fetch_optional(&mut *tx)
    .await
    .expect("read outbox row");
    tx.commit().await.expect("commit read");
    published.unwrap_or(false)
}

async fn publish_rows(pool: &PgPool, tenant: TenantId, shop_id: i64) -> i64 {
    let mut tx = sc_db::begin_tenant_tx(pool, tenant)
        .await
        .expect("tenant tx");
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM publishes WHERE tenant_id = $1 AND shop_id = $2")
            .bind(tenant.as_i64())
            .bind(shop_id)
            .fetch_one(&mut *tx)
            .await
            .expect("count publishes");
    tx.commit().await.expect("commit count");
    count
}

#[tokio::test]
#[ignore = "requires live Postgres and NATS with DATABASE_URL/NATS_URL set"]
async fn a_stock_burst_compiles_once_after_the_thirty_second_window() {
    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let pool = sc_db::connect(&database_url, 4).await.expect("connect");
    sc_db::run_migrations(&pool).await.expect("migrations");
    let seeded = seed(pool).await;

    let nats_url =
        std::env::var("NATS_URL").unwrap_or_else(|_| "nats://127.0.0.1:4222".to_string());
    let jetstream = worker_outbox::connect(&nats_url).await.expect("NATS");
    let stream_name = std::env::var("WORKER_EVENTS_STREAM")
        .unwrap_or_else(|_| worker_outbox::DEFAULT_EVENTS_STREAM.to_string());
    ensure_worker_stream(&jetstream, &stream_name)
        .await
        .expect("ensure stream");

    let fresh = enqueue_catalog_dirty(
        &seeded.pool,
        seeded.tenant_id,
        seeded.shop_id,
        StdDuration::from_secs(0),
    )
    .await;
    let publishes_before = publish_rows(&seeded.pool, seeded.tenant_id, seeded.shop_id).await;
    dispatch_outbox_once(&seeded.pool, &jetstream, 100)
        .await
        .expect("tick at t=0");
    assert!(
        !outbox_state(&seeded.pool, seeded.tenant_id, &fresh).await,
        "a fresh stock burst waits out CATALOG_BURST_DEBOUNCE"
    );
    assert_eq!(
        publish_rows(&seeded.pool, seeded.tenant_id, seeded.shop_id).await,
        publishes_before,
        "the waiting burst compiles nothing"
    );

    let mut tx = sc_db::begin_tenant_tx(&seeded.pool, seeded.tenant_id)
        .await
        .expect("tenant tx");
    sqlx::query("UPDATE outbox SET created_at = NOW() - $2::interval WHERE tenant_id = $1 AND idempotency_key = $3")
        .bind(seeded.tenant_id.as_i64())
        .bind(format!("{} seconds", CATALOG_BURST_DEBOUNCE.as_secs() + 1))
        .bind(&fresh)
        .execute(&mut *tx)
        .await
        .expect("age the dirty row");
    tx.commit().await.expect("commit ageing");

    dispatch_outbox_once(&seeded.pool, &jetstream, 100)
        .await
        .expect("tick after the window");
    assert!(
        outbox_state(&seeded.pool, seeded.tenant_id, &fresh).await,
        "the coalesced batch is marked published"
    );
    assert_eq!(
        publish_rows(&seeded.pool, seeded.tenant_id, seeded.shop_id).await,
        publishes_before + 1,
        "the batch became exactly one new publish request"
    );

    let mut tx = sc_db::begin_tenant_tx(&seeded.pool, seeded.tenant_id)
        .await
        .expect("tenant tx");
    let trigger: Option<String> = sqlx::query_scalar(
        "SELECT setup_json ->> 'trigger' FROM publishes \
         WHERE tenant_id = $1 AND shop_id = $2 ORDER BY id DESC LIMIT 1",
    )
    .bind(seeded.tenant_id.as_i64())
    .bind(seeded.shop_id)
    .fetch_optional(&mut *tx)
    .await
    .expect("read trigger");
    tx.commit().await.expect("commit trigger read");
    assert_eq!(
        trigger.as_deref(),
        Some(sc_db::repos::outbox::CATALOG_DIRTY_TOPIC)
    );
}

#[tokio::test]
#[ignore = "requires live Postgres and NATS with DATABASE_URL/NATS_URL set"]
async fn a_manual_edit_preempts_the_waiting_stock_timer() {
    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let pool = sc_db::connect(&database_url, 4).await.expect("connect");
    sc_db::run_migrations(&pool).await.expect("migrations");
    let seeded = seed(pool).await;

    let nats_url =
        std::env::var("NATS_URL").unwrap_or_else(|_| "nats://127.0.0.1:4222".to_string());
    let jetstream = worker_outbox::connect(&nats_url).await.expect("NATS");
    let stream_name = std::env::var("WORKER_EVENTS_STREAM")
        .unwrap_or_else(|_| worker_outbox::DEFAULT_EVENTS_STREAM.to_string());
    ensure_worker_stream(&jetstream, &stream_name)
        .await
        .expect("ensure stream");

    let waiting = enqueue_catalog_dirty(
        &seeded.pool,
        seeded.tenant_id,
        seeded.shop_id,
        StdDuration::from_secs(5),
    )
    .await;

    tokio::time::sleep(PUBLISH_DEBOUNCE + StdDuration::from_secs(1)).await;
    assert!(
        dispatch_outbox_once(&seeded.pool, &jetstream, 100)
            .await
            .expect("dispatch manual request")
            >= 1
    );

    assert!(
        outbox_state(&seeded.pool, seeded.tenant_id, &waiting).await,
        "the manual edit absorbs the waiting stock timer"
    );
    assert_eq!(
        publish_rows(&seeded.pool, seeded.tenant_id, seeded.shop_id).await,
        1,
        "no second publish request is created for the absorbed burst"
    );
}

#[tokio::test]
#[ignore = "requires live Postgres and NATS with DATABASE_URL/NATS_URL set"]
async fn a_coalesced_batch_never_needs_a_second_pooled_connection() {
    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let pool = sc_db::connect(&database_url, 1).await.expect("connect");
    sc_db::run_migrations(&pool).await.expect("migrations");
    let seeded = seed(pool).await;

    let nats_url =
        std::env::var("NATS_URL").unwrap_or_else(|_| "nats://127.0.0.1:4222".to_string());
    let jetstream = worker_outbox::connect(&nats_url).await.expect("NATS");
    let stream_name = std::env::var("WORKER_EVENTS_STREAM")
        .unwrap_or_else(|_| worker_outbox::DEFAULT_EVENTS_STREAM.to_string());
    ensure_worker_stream(&jetstream, &stream_name)
        .await
        .expect("ensure stream");

    let dirty = enqueue_catalog_dirty(
        &seeded.pool,
        seeded.tenant_id,
        seeded.shop_id,
        CATALOG_BURST_DEBOUNCE + StdDuration::from_secs(1),
    )
    .await;
    let publishes_before = publish_rows(&seeded.pool, seeded.tenant_id, seeded.shop_id).await;

    // The dispatch task holds a `FOR UPDATE SKIP LOCKED` claim on `outbox` for its whole run, so a
    // nested `pool.begin()` would time out on a single-connection pool instead of coalescing.
    dispatch_outbox_once(&seeded.pool, &jetstream, 100)
        .await
        .expect("a one-connection pool still dispatches the claim");

    assert!(
        outbox_state(&seeded.pool, seeded.tenant_id, &dirty).await,
        "the coalesced batch is marked published inside the claim transaction"
    );
    assert_eq!(
        publish_rows(&seeded.pool, seeded.tenant_id, seeded.shop_id).await,
        publishes_before + 1,
        "the batch became exactly one publish request"
    );
}

#[tokio::test]
#[ignore = "requires live Postgres, ClickHouse and NATS with DATABASE_URL/CLICKHOUSE_*/NATS_URL set"]
async fn a_linked_paid_campaign_publishes_its_sponsor_and_bills_at_its_rate() {
    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let pool = sc_db::connect(&database_url, 4).await.expect("connect");
    sc_db::run_migrations(&pool).await.expect("migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let tenant_id: i64 =
        sqlx::query_scalar("INSERT INTO orgs (name, slug) VALUES ($1, $1) RETURNING id")
            .bind(format!("sponsor-publish-{suffix}"))
            .fetch_one(&pool)
            .await
            .expect("insert org");
    let tenant = TenantId(tenant_id);

    let shop_id = shops::create_shop(
        &pool,
        tenant,
        &shops::NewShop {
            platform: "shoptet".to_string(),
            external_id: format!("sponsor-{suffix}"),
            time_zone: "Europe/Prague".to_string(),
            currency: "CZK".to_string(),
        },
    )
    .await
    .expect("create shop");

    let placement_id = placements::create_placement(
        &pool,
        tenant,
        &placements::NewPlacement {
            shop_id,
            format: "hero_carousel".to_string(),
            page_types: serde_json::json!(["home"]),
            anchor: serde_json::json!({ "preset": "shoptet.step.home.top" }),
            rules: serde_json::json!({}),
        },
    )
    .await
    .expect("create placement");

    let house_campaign = campaigns::create_campaign(
        &pool,
        tenant,
        &campaigns::NewCampaign {
            shop_id,
            sponsor_id: None,
            name: "House fallback".to_string(),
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
    .expect("create house campaign");

    let paid = campaigns::create_campaign_with_new_sponsor(
        &pool,
        tenant,
        &sponsors::NewSponsor {
            shop_id,
            name: "Acme".to_string(),
            advertiser_name: "Acme".to_string(),
            payer_name: "Acme Media".to_string(),
        },
        &campaigns::NewCampaign {
            shop_id,
            sponsor_id: None,
            name: "Paid spring".to_string(),
            kind: "sponsor".to_string(),
            pricing_model: "cpm".to_string(),
            budget_minor: 100_000,
            unit_rate_minor: 15_000,
            currency: "CZK".to_string(),
            overall_goal: None,
            daily_goal: None,
            paced: false,
        },
    )
    .await
    .expect("create linked paid campaign");

    for campaign_id in [house_campaign, paid.campaign_id] {
        for event in [CampaignEvent::Submit, CampaignEvent::ChecksPassedNow] {
            campaigns::transition_campaign_state(&pool, tenant, campaign_id, event, "test")
                .await
                .expect("campaign transition");
        }

        let line_item_id = line_items::create_line_item(
            &pool,
            tenant,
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
        .expect("create line item");

        let creative_id = creatives::create_creative(
            &pool,
            tenant,
            &creatives::NewCreative {
                line_item_id,
                kind: "banner_image".to_string(),
                content_hash: uuid::Uuid::new_v4().simple().to_string(),
                asset_urls: serde_json::json!({
                    "desktop": format!("/media/{suffix}"),
                    "mobile": format!("/media/{suffix}"),
                }),
                href: Some("https://example.cz/kategorie/psi/".to_string()),
                alt_text: "Jarní banner".to_string(),
            },
        )
        .await
        .expect("create creative");
        for event in [
            CreativeEvent::StartProcessing,
            CreativeEvent::ChecksPassed,
            CreativeEvent::Approve,
        ] {
            creatives::transition_creative_state(&pool, tenant, creative_id, event, "test")
                .await
                .expect("creative transition");
        }
    }

    let (publish_id, _) = publishes::request_publish(
        &pool,
        tenant,
        shop_id,
        &serde_json::json!({ "schema": 3, "reason": "sponsor test" }),
        "test",
    )
    .await
    .expect("request publish");

    let cdn =
        LocalFileCdnTarget::new(std::env::temp_dir().join(format!("sc-cdn-sponsor-{suffix}")));
    let outcome = compile_and_publish(&pool, &cdn, tenant, publish_id)
        .await
        .expect("compile and publish");
    assert_eq!(outcome, PublishOutcome::Live);

    let setup: serde_json::Value = serde_json::from_slice(
        &std::fs::read(cdn.setup_path(shop_id)).expect("read compiled setup"),
    )
    .expect("parse compiled setup");
    let candidates = setup["placements"][0]["candidates"]
        .as_array()
        .expect("placement candidates");
    let paid_candidate = candidates
        .iter()
        .find(|candidate| candidate["campaign_id"] == serde_json::json!(paid.campaign_id))
        .expect("the linked paid campaign is a candidate");
    assert_eq!(
        paid_candidate["sponsor"],
        serde_json::json!({ "advertiser": "Acme", "paid_by": "Acme Media" }),
        "the compiled disclosure comes from the persisted sponsor row"
    );
    assert_eq!(
        paid_candidate["sponsor_id"],
        serde_json::json!(paid.sponsor.id)
    );

    let targets = billing::load_billing_close_targets(&pool)
        .await
        .expect("load billing close targets");
    let target = targets
        .iter()
        .find(|target| target.campaign_id == paid.campaign_id)
        .expect("the live paid campaign is a billing target");
    assert_eq!(target.sponsor_id, paid.sponsor.id);
    assert_eq!(target.pricing_model, "cpm");
    assert_eq!(target.unit_rate_minor, 15_000);
}
