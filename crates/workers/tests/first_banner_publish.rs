//! First-banner publish through the real compile/push pipeline against live Postgres (Brief 13d2).
//!
//! Run with: `DATABASE_URL=... cargo test -p sc-workers --test first_banner_publish -- --ignored --test-threads=1`.

use async_trait::async_trait;
use sc_core::state_machines::{CampaignEvent, CreativeEvent};
use sc_core::TenantId;
use sc_db::repos::{campaigns, creatives, line_items, placements, publishes, shops, sponsors};
use sc_workers::publisher::{compile_and_publish, CdnTarget, LocalFileCdnTarget, PublishOutcome};
use sqlx::PgPool;
use std::path::PathBuf;

const PAID_HREF: &str = "https://example.cz/kategorie/psi/";

struct Shop {
    pool: PgPool,
    tenant: TenantId,
    shop_id: i64,
    placement_id: i64,
    house_campaign_id: i64,
    cdn_root: PathBuf,
}

struct AlwaysFailingCdn;

#[async_trait]
impl CdnTarget for AlwaysFailingCdn {
    async fn put_setup(&self, _shop_id: i64, _bytes: &[u8]) -> anyhow::Result<()> {
        anyhow::bail!("simulated CDN outage")
    }

    async fn verify_setup_readable(
        &self,
        _shop_id: i64,
        _expected_version: u64,
    ) -> anyhow::Result<()> {
        anyhow::bail!("simulated CDN outage")
    }

    async fn put_version(&self, _shop_id: i64, _bytes: &[u8]) -> anyhow::Result<()> {
        anyhow::bail!("simulated CDN outage")
    }
}

async fn seed_tenant(pool: &PgPool) -> TenantId {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let tenant_id: i64 =
        sqlx::query_scalar("INSERT INTO orgs (name, slug) VALUES ($1, $1) RETURNING id")
            .bind(format!("first-banner-publish-{suffix}"))
            .fetch_one(pool)
            .await
            .expect("insert org");
    TenantId(tenant_id)
}

fn cdn_root(suffix: &str) -> PathBuf {
    std::env::temp_dir().join(format!("sc-cdn-first-banner-{suffix}"))
}

async fn seed_shop(pool: &PgPool) -> Shop {
    let tenant = seed_tenant(pool).await;
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let shop_id = shops::create_shop(
        pool,
        tenant,
        &shops::NewShop {
            platform: "shoptet".to_string(),
            external_id: format!("first-banner-{suffix}"),
            time_zone: "Europe/Prague".to_string(),
            currency: "CZK".to_string(),
        },
    )
    .await
    .expect("create shop");

    let placement_id = placements::create_placement(
        pool,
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

    let house_campaign_id = campaigns::create_campaign(
        pool,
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
            overall_goal: Some(1_000),
            daily_goal: None,
            paced: true,
        },
    )
    .await
    .expect("create house campaign");
    for event in [CampaignEvent::Submit, CampaignEvent::ChecksPassedNow] {
        campaigns::transition_campaign_state(pool, tenant, house_campaign_id, event, "test")
            .await
            .expect("house campaign transition");
    }
    attach_approved_creative(pool, tenant, house_campaign_id, placement_id).await;

    Shop {
        pool: pool.clone(),
        tenant,
        shop_id,
        placement_id,
        house_campaign_id,
        cdn_root: cdn_root(&suffix),
    }
}

async fn attach_approved_creative(
    pool: &PgPool,
    tenant: TenantId,
    campaign_id: i64,
    placement_id: i64,
) {
    let line_item_id = line_items::create_line_item(
        pool,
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
        pool,
        tenant,
        &creatives::NewCreative {
            line_item_id,
            kind: "banner_image".to_string(),
            content_hash: uuid::Uuid::new_v4().simple().to_string(),
            asset_urls: serde_json::json!({
                "desktop": "/media/first-banner",
                "mobile": "/media/first-banner",
            }),
            href: Some(PAID_HREF.to_string()),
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
        creatives::transition_creative_state(pool, tenant, creative_id, event, "test")
            .await
            .expect("creative transition");
    }
}

/// A paid campaign walked through `events` from draft, with an approved creative on the shop's
/// placement. Returns its campaign id.
async fn add_paid_campaign(shop: &Shop, name: &str, events: &[CampaignEvent]) -> i64 {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let created = campaigns::create_campaign_with_new_sponsor(
        &shop.pool,
        shop.tenant,
        &sponsors::NewSponsor {
            shop_id: shop.shop_id,
            name: format!("{name} {suffix}"),
            advertiser_name: "Acme".to_string(),
            payer_name: "Acme Media".to_string(),
        },
        &campaigns::NewCampaign {
            shop_id: shop.shop_id,
            sponsor_id: None,
            name: name.to_string(),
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
    .expect("create paid campaign");
    for event in events {
        campaigns::transition_campaign_state(
            &shop.pool,
            shop.tenant,
            created.campaign_id,
            *event,
            "test",
        )
        .await
        .expect("paid campaign transition");
    }
    attach_approved_creative(
        &shop.pool,
        shop.tenant,
        created.campaign_id,
        shop.placement_id,
    )
    .await;
    created.campaign_id
}

async fn request(shop: &Shop) -> (i64, i64) {
    publishes::request_publish(
        &shop.pool,
        shop.tenant,
        shop.shop_id,
        &serde_json::json!({ "schema": 3, "reason": "first banner test" }),
        "test",
    )
    .await
    .expect("request publish")
}

fn read_setup(cdn: &LocalFileCdnTarget, shop_id: i64) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(cdn.setup_path(shop_id)).expect("read setup"))
        .expect("parse setup")
}

fn candidate_campaign_ids(setup: &serde_json::Value) -> Vec<i64> {
    let mut ids: Vec<i64> = setup["placements"][0]["candidates"]
        .as_array()
        .expect("candidates")
        .iter()
        .filter_map(|candidate| candidate["campaign_id"].as_i64())
        .collect();
    ids.sort_unstable();
    ids
}

async fn publish_state(pool: &PgPool, publish_id: i64) -> String {
    sqlx::query_scalar("SELECT state FROM publishes WHERE id = $1")
        .bind(publish_id)
        .fetch_one(pool)
        .await
        .expect("publish state")
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn paid_and_house_banner_compiles_and_goes_live_on_the_cdn() {
    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let pool = sc_db::connect(&database_url, 4).await.expect("connect");
    sc_db::run_migrations(&pool).await.expect("migrations");

    let shop = seed_shop(&pool).await;
    let paid_id = add_paid_campaign(
        &shop,
        "Paid spring",
        &[CampaignEvent::Submit, CampaignEvent::ChecksPassedNow],
    )
    .await;
    let (publish_id, version) = request(&shop).await;
    let cdn = LocalFileCdnTarget::new(&shop.cdn_root);

    let outcome = compile_and_publish(&pool, &cdn, shop.tenant, publish_id)
        .await
        .expect("compile and publish");
    assert_eq!(outcome, PublishOutcome::Live);
    assert_eq!(publish_state(&pool, publish_id).await, "live");

    let setup = read_setup(&cdn, shop.shop_id);
    assert_eq!(setup["version"], version);
    let mut expected = vec![shop.house_campaign_id, paid_id];
    expected.sort_unstable();
    assert_eq!(
        candidate_campaign_ids(&setup),
        expected,
        "a live paid banner is served next to the House fallback"
    );
    assert!(
        cdn.version_path(shop.shop_id).exists(),
        "version file written"
    );
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn failing_cdn_marks_publish_failed_and_a_retry_goes_live_with_a_higher_version() {
    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let pool = sc_db::connect(&database_url, 4).await.expect("connect");
    sc_db::run_migrations(&pool).await.expect("migrations");

    let shop = seed_shop(&pool).await;
    let (first_id, first_version) = request(&shop).await;

    let outcome = compile_and_publish(&pool, &AlwaysFailingCdn, shop.tenant, first_id)
        .await
        .expect("failed push is a terminal outcome, not an error");
    assert_eq!(outcome, PublishOutcome::Failed);
    assert_eq!(publish_state(&pool, first_id).await, "failed");

    let (second_id, second_version) = request(&shop).await;
    assert!(
        second_version > first_version,
        "a retry is the next monotonic version, never a reuse"
    );
    let cdn = LocalFileCdnTarget::new(&shop.cdn_root);
    let outcome = compile_and_publish(&pool, &cdn, shop.tenant, second_id)
        .await
        .expect("retry compile and publish");
    assert_eq!(outcome, PublishOutcome::Live);
    assert_eq!(publish_state(&pool, second_id).await, "live");
    assert_eq!(
        publish_state(&pool, first_id).await,
        "failed",
        "the failed attempt is kept for the audit trail"
    );
    assert_eq!(read_setup(&cdn, shop.shop_id)["version"], second_version);
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn paused_in_review_and_completed_paid_campaigns_stay_out_of_the_setup() {
    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let pool = sc_db::connect(&database_url, 4).await.expect("connect");
    sc_db::run_migrations(&pool).await.expect("migrations");

    let shop = seed_shop(&pool).await;
    let live_paid = add_paid_campaign(
        &shop,
        "Live paid",
        &[CampaignEvent::Submit, CampaignEvent::ChecksPassedNow],
    )
    .await;
    let paused = add_paid_campaign(
        &shop,
        "Paused paid",
        &[
            CampaignEvent::Submit,
            CampaignEvent::ChecksPassedNow,
            CampaignEvent::Pause,
        ],
    )
    .await;
    let in_review = add_paid_campaign(&shop, "In review paid", &[CampaignEvent::Submit]).await;
    let completed = add_paid_campaign(
        &shop,
        "Completed paid",
        &[
            CampaignEvent::Submit,
            CampaignEvent::ChecksPassedNow,
            CampaignEvent::EndTimeReached,
        ],
    )
    .await;

    let (publish_id, _) = request(&shop).await;
    let cdn = LocalFileCdnTarget::new(&shop.cdn_root);
    let outcome = compile_and_publish(&pool, &cdn, shop.tenant, publish_id)
        .await
        .expect("compile and publish");
    assert_eq!(outcome, PublishOutcome::Live);

    let served = candidate_campaign_ids(&read_setup(&cdn, shop.shop_id));
    let mut expected = vec![shop.house_campaign_id, live_paid];
    expected.sort_unstable();
    assert_eq!(served, expected, "only live campaigns are served");
    for excluded in [paused, in_review, completed] {
        assert!(
            !served.contains(&excluded),
            "campaign {excluded} must not be served"
        );
    }
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn rollback_restores_the_earlier_setup_as_the_next_monotonic_version() {
    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let pool = sc_db::connect(&database_url, 4).await.expect("connect");
    sc_db::run_migrations(&pool).await.expect("migrations");

    let shop = seed_shop(&pool).await;
    let cdn = LocalFileCdnTarget::new(&shop.cdn_root);

    let (first_id, first_version) = request(&shop).await;
    assert_eq!(
        compile_and_publish(&pool, &cdn, shop.tenant, first_id)
            .await
            .expect("first publish"),
        PublishOutcome::Live
    );

    let paid_id = add_paid_campaign(
        &shop,
        "Paid spring",
        &[CampaignEvent::Submit, CampaignEvent::ChecksPassedNow],
    )
    .await;
    let (second_id, second_version) = request(&shop).await;
    assert_eq!(
        compile_and_publish(&pool, &cdn, shop.tenant, second_id)
            .await
            .expect("second publish"),
        PublishOutcome::Live
    );
    assert!(candidate_campaign_ids(&read_setup(&cdn, shop.shop_id)).contains(&paid_id));

    let (_, rollback_id, rollback_version) =
        publishes::rollback_and_republish(&pool, shop.tenant, second_id, "test")
            .await
            .expect("rollback");
    assert_eq!(publish_state(&pool, second_id).await, "rolled_back");
    assert!(rollback_version > second_version);
    assert!(rollback_version > first_version);

    assert_eq!(
        compile_and_publish(&pool, &cdn, shop.tenant, rollback_id)
            .await
            .expect("rollback publish"),
        PublishOutcome::Live
    );
    let restored = read_setup(&cdn, shop.shop_id);
    assert_eq!(restored["version"], rollback_version);
    assert_eq!(
        candidate_campaign_ids(&restored),
        vec![shop.house_campaign_id],
        "the restored setup is the House-only version the merchant had before the paid banner"
    );
    assert_eq!(publish_state(&pool, rollback_id).await, "live");
}
