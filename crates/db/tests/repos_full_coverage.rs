//! Live-Postgres coverage for **every** repository function.
//!
//! The workspace bans compile-time `sqlx::query!` macros because the `rust` CI job has no
//! database, which means a column typo or a wrong bind type can only fail at runtime. This suite
//! executes every runtime query in `crates/db/src/repos/*` against Postgres 17 so those bugs
//! surface here instead of in production.
//!
//! Run in the CI `integration` job: `cargo test -p sc-db --test repos_full_coverage -- --ignored`.

use chrono::{Duration, NaiveDate, Utc};
use sc_core::state_machines::{
    AttributionEvent, AttributionState, CampaignEvent, ConnectorInstallEvent,
    ConnectorInstallState, CreativeEvent, OutboxEntry, PublishEvent, StateTransitionRecord,
};
use sc_core::{Platform, TenantId};
use sc_db::repos::{
    audit, auth, billing, campaigns, connectors, creatives, line_items, orders, outbox, placements,
    products, publishes, shops,
};
use serde_json::json;

async fn pool() -> anyhow::Result<sqlx::PgPool> {
    let url = std::env::var("DATABASE_URL")?;
    let pool = sc_db::connect(&url, 8).await?;
    sc_db::run_migrations(&pool).await?;
    Ok(pool)
}

async fn create_org(pool: &sqlx::PgPool, label: &str) -> anyhow::Result<TenantId> {
    let suffix = uuid::Uuid::new_v4();
    let id: i64 = sqlx::query_scalar("INSERT INTO orgs (name, slug) VALUES ($1, $2) RETURNING id")
        .bind(label)
        .bind(format!("{label}-{suffix}"))
        .fetch_one(pool)
        .await?;
    Ok(TenantId(id))
}

async fn create_user(pool: &sqlx::PgPool) -> anyhow::Result<i64> {
    let suffix = uuid::Uuid::new_v4();
    let id: i64 = sqlx::query_scalar("INSERT INTO users (email) VALUES ($1) RETURNING id")
        .bind(format!("owner-{suffix}@example.eu"))
        .fetch_one(pool)
        .await?;
    Ok(id)
}

async fn create_sponsor(
    pool: &sqlx::PgPool,
    tenant: TenantId,
    shop_id: i64,
) -> anyhow::Result<i64> {
    let mut tx = sc_db::begin_tenant_tx(pool, tenant).await?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO sponsors (tenant_id, shop_id, name, advertiser_name, payer_name) \
         VALUES ($1, $2, 'Brand X', 'Brand X s.r.o.', 'Brand X s.r.o.') RETURNING id",
    )
    .bind(tenant.as_i64())
    .bind(shop_id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

/// Advisory lock key so the parallel integration tests never run `GRANT` concurrently: Postgres
/// raises "tuple concurrently updated" when two sessions grant on the same `pg_class` row.
const RLS_GRANT_LOCK: i64 = 918_273_645;

async fn grant_rls_tester(pool: &sqlx::PgPool) -> anyhow::Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(RLS_GRANT_LOCK)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "DO $$ BEGIN
            CREATE ROLE sc_rls_tester NOLOGIN NOSUPERUSER NOBYPASSRLS;
        EXCEPTION WHEN duplicate_object THEN NULL;
        END $$",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("GRANT USAGE ON SCHEMA public TO sc_rls_tester")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO sc_rls_tester",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA public TO sc_rls_tester")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

async fn visible_as(
    pool: &sqlx::PgPool,
    tenant: TenantId,
    sql: &'static str,
) -> anyhow::Result<i64> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL ROLE sc_rls_tester")
        .execute(&mut *tx)
        .await?;
    sqlx::query("SELECT set_config('app.tenant_id', $1, true)")
        .bind(tenant.as_i64().to_string())
        .execute(&mut *tx)
        .await?;
    let count: i64 = sqlx::query_scalar(sql).fetch_one(&mut *tx).await?;
    tx.rollback().await?;
    Ok(count)
}

/// A deterministic, opaque 32-byte session/magic token hash.
fn token_hash() -> Vec<u8> {
    let mut hash = Vec::with_capacity(32);
    hash.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    hash.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    hash
}

async fn seed_shop(pool: &sqlx::PgPool, tenant: TenantId) -> anyhow::Result<i64> {
    shops::create_shop(
        pool,
        tenant,
        &shops::NewShop {
            platform: "shoptet".to_string(),
            external_id: format!("shop-{}", uuid::Uuid::new_v4()),
            time_zone: "Europe/Prague".to_string(),
            currency: "CZK".to_string(),
        },
    )
    .await
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn every_domain_repository_function_round_trips() -> anyhow::Result<()> {
    let pool = pool().await?;
    let tenant = create_org(&pool, "Coverage").await?;

    let shop_id = seed_shop(&pool, tenant).await?;
    assert_eq!(shops::list_shops(&pool, tenant).await?.len(), 1);
    let shop = shops::get_shop(&pool, tenant, shop_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("shop missing"))?;
    assert!(!shop.kill_switch);
    assert!(shops::set_kill_switch(&pool, tenant, shop_id, true).await?);
    assert!(shops::get_shop(&pool, tenant, shop_id)
        .await?
        .map(|row| row.kill_switch)
        .unwrap_or(false));
    assert!(shops::set_kill_switch(&pool, tenant, shop_id, false).await?);
    assert!(shops::get_shop(&pool, tenant, shop_id + 10_000)
        .await?
        .is_none());
    // `shop_domains.domain` is UNIQUE, so the fixture must not collide with an earlier run.
    let domain = format!("sklep-{}.example.cz", uuid::Uuid::new_v4().simple());
    shops::add_shop_domain(&pool, tenant, shop_id, &domain, Some("cs")).await?;
    assert_eq!(
        sc_db::count_shops_for_tenant(&pool, tenant).await?,
        1,
        "tenant shop count query runs"
    );

    let placement_id = placements::create_placement(
        &pool,
        tenant,
        &placements::NewPlacement {
            shop_id,
            format: "hero_carousel".to_string(),
            page_types: json!(["home"]),
            anchor: json!({ "preset": "shoptet.step.home.top" }),
            rules: json!({}),
        },
    )
    .await?;
    assert_eq!(placements::list_placements(&pool, tenant).await?.len(), 1);
    assert!(placements::get_placement(&pool, tenant, placement_id)
        .await?
        .is_some());
    assert!(
        placements::get_placement(&pool, tenant, placement_id + 10_000)
            .await?
            .is_none()
    );

    let sponsor_id = create_sponsor(&pool, tenant, shop_id).await?;

    let campaign_id = campaigns::create_campaign(
        &pool,
        tenant,
        &campaigns::NewCampaign {
            shop_id,
            sponsor_id: Some(sponsor_id),
            name: "Coverage".to_string(),
            kind: "sponsor".to_string(),
            pricing_model: "cpc".to_string(),
            budget_minor: 250_000,
            unit_rate_minor: 450,
            currency: "CZK".to_string(),
            overall_goal: Some(5_000),
            daily_goal: Some(500),
            paced: true,
        },
    )
    .await?;
    assert_eq!(campaigns::list_campaigns(&pool, tenant).await?.len(), 1);
    let campaign = campaigns::get_campaign(&pool, tenant, campaign_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("campaign missing"))?;
    assert_eq!(campaign.unit_rate_minor, 450);
    assert_eq!(campaign.overall_goal, Some(5_000));
    assert!(campaign.paced);
    assert_eq!(
        campaigns::parse_campaign_state("in_review")?,
        sc_core::state_machines::CampaignState::InReview
    );
    assert!(campaigns::parse_campaign_state("nonsense").is_err());

    let (from, to) = campaigns::transition_campaign_state(
        &pool,
        tenant,
        campaign_id,
        CampaignEvent::Submit,
        "coverage",
    )
    .await?;
    assert_eq!(from, sc_core::state_machines::CampaignState::Draft);
    assert_eq!(to, sc_core::state_machines::CampaignState::InReview);
    let (_, live) = campaigns::transition_campaign_state(
        &pool,
        tenant,
        campaign_id,
        CampaignEvent::ChecksPassedNow,
        "coverage",
    )
    .await?;
    assert_eq!(live, sc_core::state_machines::CampaignState::Live);
    // A stale transition on an unrelated campaign id fails rather than panicking.
    assert!(campaigns::transition_campaign_state(
        &pool,
        tenant,
        campaign_id + 10_000,
        CampaignEvent::Pause,
        "coverage"
    )
    .await
    .is_err());

    let line_item_id = line_items::create_line_item(
        &pool,
        tenant,
        &line_items::NewLineItem {
            campaign_id,
            placement_id,
            tier: 2,
            weight: 100,
            targeting: json!({ "country": "CZ" }),
            frequency_cap: Some(json!({ "max": 3 })),
            uses_visitor_data: false,
        },
    )
    .await?;
    let listed = line_items::list_line_items_for_shop(&pool, tenant, shop_id).await?;
    assert_eq!(listed.len(), 1);
    assert!(line_items::update_pacing_probability(&pool, tenant, line_item_id, 0.4).await?);
    assert_eq!(
        line_items::list_line_items_for_shop(&pool, tenant, shop_id).await?[0].pacing_probability,
        0.4
    );
    // A tier outside 1..=4 is rejected before any SQL runs.
    assert!(line_items::create_line_item(
        &pool,
        tenant,
        &line_items::NewLineItem {
            campaign_id,
            placement_id,
            tier: 9,
            weight: 1,
            targeting: json!({}),
            frequency_cap: None,
            uses_visitor_data: false,
        }
    )
    .await
    .is_err());

    let creative_id = creatives::create_creative(
        &pool,
        tenant,
        &creatives::NewCreative {
            line_item_id,
            kind: "banner_image".to_string(),
            content_hash: "c".repeat(32),
            asset_urls: json!({ "desktop": "/media/cccc", "mobile": "/media/cccc" }),
            href: Some("https://brand.example/".to_string()),
            alt_text: "Coverage banner".to_string(),
        },
    )
    .await?;
    assert_eq!(
        creatives::list_creatives_for_line_item(&pool, tenant, line_item_id)
            .await?
            .len(),
        1
    );
    assert_eq!(
        creatives::parse_creative_state("approved")?,
        sc_core::state_machines::CreativeState::Approved
    );
    assert!(creatives::parse_creative_state("nope").is_err());
    for event in [
        CreativeEvent::StartProcessing,
        CreativeEvent::ChecksPassed,
        CreativeEvent::Approve,
    ] {
        creatives::transition_creative_state(&pool, tenant, creative_id, event, "coverage").await?;
    }
    // An unsafe href never reaches the database.
    assert!(creatives::create_creative(
        &pool,
        tenant,
        &creatives::NewCreative {
            line_item_id,
            kind: "banner_image".to_string(),
            content_hash: "d".repeat(32),
            asset_urls: json!({ "desktop": "/media/dddd" }),
            href: Some("javascript:alert(1)".to_string()),
            alt_text: "bad".to_string(),
        }
    )
    .await
    .is_err());

    let (publish_id, version) =
        publishes::request_publish(&pool, tenant, shop_id, &json!({ "schema": 3 }), "coverage")
            .await?;
    assert_eq!(version, 1);
    assert_eq!(
        publishes::list_publishes(&pool, tenant, shop_id)
            .await?
            .len(),
        1
    );
    assert_eq!(
        publishes::parse_publish_state("requested")?,
        sc_core::state_machines::PublishState::Requested
    );
    assert!(publishes::parse_publish_state("unknown").is_err());
    assert_eq!(
        publishes::transition_publish_state(
            &pool,
            tenant,
            publish_id,
            PublishEvent::StartCompile,
            "coverage"
        )
        .await?,
        sc_core::state_machines::PublishState::Compiling
    );
    assert_eq!(
        publishes::transition_publish_state(
            &pool,
            tenant,
            publish_id,
            PublishEvent::Compiled,
            "coverage"
        )
        .await?,
        sc_core::state_machines::PublishState::Pushing
    );
    assert_eq!(
        publishes::transition_publish_state(
            &pool,
            tenant,
            publish_id,
            PublishEvent::AllTargetsAcked,
            "coverage"
        )
        .await?,
        sc_core::state_machines::PublishState::Live
    );
    assert!(publishes::transition_publish_state(
        &pool,
        tenant,
        publish_id + 10_000,
        PublishEvent::Supersede,
        "coverage"
    )
    .await
    .is_err());

    let mut tx = sc_db::begin_tenant_tx(&pool, tenant).await?;
    audit::record_audit_event(
        &mut tx,
        tenant,
        Some(shop_id),
        "coverage",
        "coverage.run",
        &json!({ "ok": true }),
    )
    .await?;
    sc_db::repos::write_state_transition(
        &mut tx,
        tenant,
        &StateTransitionRecord {
            entity_type: "campaign".to_string(),
            entity_id: campaign_id.to_string(),
            from_state: "live".to_string(),
            to_state: "paused".to_string(),
            event: "pause".to_string(),
            actor: "coverage".to_string(),
            reason: Some("coverage".to_string()),
            at: Utc::now(),
        },
    )
    .await?;
    sc_db::repos::enqueue_outbox(
        &mut tx,
        tenant,
        &OutboxEntry {
            id: uuid::Uuid::now_v7(),
            tenant_id: tenant.as_i64(),
            topic: "publishes.v1.requested".to_string(),
            idempotency_key: format!("coverage:{campaign_id}"),
            payload: json!({ "tenant_id": tenant.as_i64(), "shop_id": shop_id }),
            created_at: Utc::now(),
        },
    )
    .await?;
    tx.commit().await?;

    let events = audit::list_audit_events(&pool, tenant, 50).await?;
    assert!(events.iter().any(|row| row.action == "coverage.run"));
    assert!(
        audit::list_audit_events(&pool, tenant, 10_000).await?.len() <= 500,
        "the audit limit is clamped, never unbounded"
    );

    Ok(())
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn billing_and_auth_repositories_round_trip_immutably() -> anyhow::Result<()> {
    let pool = pool().await?;
    let tenant = create_org(&pool, "Billing").await?;
    let shop_id = seed_shop(&pool, tenant).await?;
    let sponsor_id = create_sponsor(&pool, tenant, shop_id).await?;
    let day = NaiveDate::from_ymd_opt(2026, 12, 14).ok_or_else(|| anyhow::anyhow!("date"))?;

    let mut tx = sc_db::begin_tenant_tx(&pool, tenant).await?;
    let campaign_id: i64 = sqlx::query_scalar(
        "INSERT INTO campaigns (tenant_id, shop_id, sponsor_id, name, kind, pricing_model, \
         unit_rate_minor, state) \
         VALUES ($1, $2, $3, 'Billing', 'sponsor', 'cpc', 450, 'live') RETURNING id",
    )
    .bind(tenant.as_i64())
    .bind(shop_id)
    .bind(sponsor_id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;

    let targets = billing::load_billing_close_targets(&pool).await?;
    let target = targets
        .iter()
        .find(|target| target.campaign_id == campaign_id)
        .ok_or_else(|| anyhow::anyhow!("the live sponsor campaign is a close target"))?;
    assert_eq!(target.unit_rate_minor, 450);
    assert_eq!(target.pricing_model, "cpc");
    assert_eq!(target.sponsor_id, sponsor_id);
    assert_eq!(target.time_zone, "Europe/Prague");
    assert_eq!(target.currency.trim(), "CZK");

    let input = billing::CloseSponsorDayInput {
        shop_id,
        sponsor_id,
        billing_day: day,
        valid_renders: 1_000,
        valid_viewables: 400,
        confirmed_clicks: 10,
        spend_minor: 5_000,
        currency: "CZK".to_string(),
    };
    assert!(
        billing::freeze_daily_usage_snapshot(&pool, tenant, &input).await?,
        "first close freezes the day"
    );
    assert!(
        !billing::freeze_daily_usage_snapshot(&pool, tenant, &input).await?,
        "a second close is a no-op, never an overwrite"
    );
    let snapshot = billing::get_usage_snapshot(&pool, tenant, shop_id, sponsor_id, day)
        .await?
        .ok_or_else(|| anyhow::anyhow!("snapshot missing"))?;
    assert_eq!(snapshot.spend_minor, 5_000);
    assert_eq!(snapshot.confirmed_clicks, 10);

    let credit_id = billing::append_ledger_credit(
        &pool,
        tenant,
        shop_id,
        sponsor_id,
        5_000,
        "CZK",
        "inv-99",
        "sponsor dispute credit",
    )
    .await?;
    assert!(credit_id > 0);
    let ledger = billing::list_ledger_entries(&pool, tenant, shop_id).await?;
    assert_eq!(ledger.len(), 2, "one charge and one credit");
    assert_eq!(ledger[0].entry_type, "charge");
    assert_eq!(ledger[1].entry_type, "credit");
    let after = billing::get_usage_snapshot(&pool, tenant, shop_id, sponsor_id, day)
        .await?
        .ok_or_else(|| anyhow::anyhow!("snapshot missing"))?;
    assert_eq!(
        after.spend_minor, 5_000,
        "a credit never mutates the frozen snapshot"
    );

    assert!(billing::freeze_daily_usage_snapshot(
        &pool,
        tenant,
        &billing::CloseSponsorDayInput {
            spend_minor: -1,
            ..input.clone()
        }
    )
    .await
    .is_err());
    assert!(billing::append_ledger_credit(
        &pool, tenant, shop_id, sponsor_id, 0, "CZK", "inv-100", "zero"
    )
    .await
    .is_err());

    let user_id = create_user(&pool).await?;
    let mut tx = sc_db::begin_tenant_tx(&pool, tenant).await?;
    sqlx::query("INSERT INTO memberships (tenant_id, user_id, role) VALUES ($1, $2, 'owner')")
        .bind(tenant.as_i64())
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    let magic_hash = token_hash();
    let magic_id = auth::create_magic_link(
        &pool,
        "owner@example.eu",
        &magic_hash,
        Utc::now() + Duration::minutes(15),
    )
    .await?;
    assert!(magic_id != uuid::Uuid::nil());
    let consumed = auth::consume_magic_link(&pool, &magic_hash).await?;
    assert_eq!(
        consumed.map(|(_, email)| email).as_deref(),
        Some("owner@example.eu")
    );
    assert!(
        auth::consume_magic_link(&pool, &magic_hash)
            .await?
            .is_none(),
        "a magic link is single use"
    );

    let session_hash = token_hash();
    auth::create_session(
        &pool,
        tenant,
        user_id,
        &session_hash,
        Utc::now() + Duration::hours(1),
    )
    .await?;
    assert!(auth::lookup_session(&pool, tenant, &session_hash)
        .await?
        .is_some());
    let resolved = auth::resolve_session(&pool, &session_hash)
        .await?
        .ok_or_else(|| anyhow::anyhow!("session should resolve"))?;
    assert_eq!(resolved.tenant_id, tenant.as_i64());
    assert_eq!(resolved.role, "owner");
    let unknown_hash = token_hash();
    assert!(auth::resolve_session(&pool, &unknown_hash).await?.is_none());

    Ok(())
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn billing_tables_stay_isolated_and_immutable_across_tenants() -> anyhow::Result<()> {
    let pool = pool().await?;
    grant_rls_tester(&pool).await?;
    let tenant_a = create_org(&pool, "Immutability A").await?;
    let tenant_b = create_org(&pool, "Immutability B").await?;

    let shop_a = seed_shop(&pool, tenant_a).await?;
    let sponsor_a = create_sponsor(&pool, tenant_a, shop_a).await?;
    let day = NaiveDate::from_ymd_opt(2026, 12, 14).ok_or_else(|| anyhow::anyhow!("date"))?;
    billing::freeze_daily_usage_snapshot(
        &pool,
        tenant_a,
        &billing::CloseSponsorDayInput {
            shop_id: shop_a,
            sponsor_id: sponsor_a,
            billing_day: day,
            valid_renders: 10,
            valid_viewables: 5,
            confirmed_clicks: 1,
            spend_minor: 100,
            currency: "CZK".to_string(),
        },
    )
    .await?;

    assert_eq!(
        visible_as(&pool, tenant_a, "SELECT COUNT(*) FROM usage_snapshots").await?,
        1
    );
    assert_eq!(
        visible_as(&pool, tenant_a, "SELECT COUNT(*) FROM billing_ledger").await?,
        1
    );
    assert_eq!(
        visible_as(&pool, tenant_b, "SELECT COUNT(*) FROM usage_snapshots").await?,
        0,
        "tenant B cannot see tenant A usage snapshots"
    );
    assert_eq!(
        visible_as(&pool, tenant_b, "SELECT COUNT(*) FROM billing_ledger").await?,
        0,
        "tenant B cannot see tenant A ledger entries"
    );
    assert_eq!(
        billing::list_ledger_entries(&pool, tenant_b, shop_a)
            .await?
            .len(),
        0
    );

    Ok(())
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn campaign_usage_snapshots_stay_isolated_across_tenants() -> anyhow::Result<()> {
    let pool = pool().await?;
    grant_rls_tester(&pool).await?;
    let tenant_a = create_org(&pool, "Campaign Detail A").await?;
    let tenant_b = create_org(&pool, "Campaign Detail B").await?;

    let shop_a = seed_shop(&pool, tenant_a).await?;
    let sponsor_a = create_sponsor(&pool, tenant_a, shop_a).await?;
    let mut tx = sc_db::begin_tenant_tx(&pool, tenant_a).await?;
    let campaign_a: i64 = sqlx::query_scalar(
        "INSERT INTO campaigns (tenant_id, shop_id, sponsor_id, name, kind, pricing_model, \
         unit_rate_minor, budget_minor, state) \
         VALUES ($1, $2, $3, 'Detail', 'sponsor', 'cpc', 450, 1000, 'live') RETURNING id",
    )
    .bind(tenant_a.as_i64())
    .bind(shop_a)
    .bind(sponsor_a)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;

    let day = NaiveDate::from_ymd_opt(2026, 12, 14).ok_or_else(|| anyhow::anyhow!("date"))?;
    let frozen = billing::freeze_sponsor_day_with_campaigns(
        &pool,
        tenant_a,
        &billing::CloseSponsorDayWithCampaignsInput {
            shop_id: shop_a,
            sponsor_id: sponsor_a,
            billing_day: day,
            currency: "CZK".to_string(),
            campaigns: vec![billing::CampaignDayCloseInput {
                campaign_id: campaign_a,
                valid_renders: 10,
                valid_viewables: 0,
                confirmed_clicks: 5,
                verified_gross_minor: 2_250,
                currency: "CZK".to_string(),
            }],
            unpriced_renders: 0,
            unpriced_viewables: 0,
            unpriced_clicks: 0,
        },
    )
    .await?;
    assert!(frozen, "the sponsor-day freezes once");

    assert_eq!(
        visible_as(
            &pool,
            tenant_a,
            "SELECT COUNT(*) FROM campaign_usage_snapshots"
        )
        .await?,
        1
    );
    assert_eq!(
        visible_as(
            &pool,
            tenant_b,
            "SELECT COUNT(*) FROM campaign_usage_snapshots"
        )
        .await?,
        0,
        "tenant B cannot see tenant A campaign detail"
    );
    assert!(billing::list_campaign_usage_snapshots_for_day(
        &pool, tenant_b, shop_a, sponsor_a, day
    )
    .await?
    .is_empty());
    assert!(billing::list_campaign_usage_snapshots_for_campaign(
        &pool, tenant_b, shop_a, campaign_a
    )
    .await?
    .is_empty());

    let own =
        billing::list_campaign_usage_snapshots_for_campaign(&pool, tenant_a, shop_a, campaign_a)
            .await?;
    assert_eq!(own.len(), 1);
    assert_eq!(
        own[0].billed_gross_minor, 1_000,
        "the 2,250 gross is capped at the campaign's own 1,000 budget"
    );
    assert_eq!(own[0].verified_gross_minor, 2_250);

    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL ROLE sc_rls_tester")
        .execute(&mut *tx)
        .await?;
    sqlx::query("SELECT set_config('app.tenant_id', $1, true)")
        .bind(tenant_b.as_i64().to_string())
        .execute(&mut *tx)
        .await?;
    let forged = sqlx::query(
        "INSERT INTO campaign_usage_snapshots \
         (tenant_id, shop_id, sponsor_id, campaign_id, billing_day, valid_renders, \
          valid_viewables, confirmed_clicks, verified_gross_minor, billed_gross_minor, currency) \
         VALUES ($1, $2, $3, $4, '2026-12-15', 0, 0, 0, 0, 0, 'CZK')",
    )
    .bind(tenant_a.as_i64())
    .bind(shop_a)
    .bind(sponsor_a)
    .bind(campaign_a)
    .execute(&mut *tx)
    .await;
    assert!(
        forged.is_err(),
        "RLS WITH CHECK rejects a campaign row written under another tenant"
    );
    tx.rollback().await?;

    Ok(())
}

async fn seed_line_item(
    pool: &sqlx::PgPool,
    tenant: TenantId,
    shop_id: i64,
) -> anyhow::Result<i64> {
    let mut tx = sc_db::begin_tenant_tx(pool, tenant).await?;
    let placement_id: i64 = sqlx::query_scalar(
        "INSERT INTO placements (tenant_id, shop_id, format) VALUES ($1, $2, 'tile') RETURNING id",
    )
    .bind(tenant.as_i64())
    .bind(shop_id)
    .fetch_one(&mut *tx)
    .await?;
    let campaign_id: i64 = sqlx::query_scalar(
        "INSERT INTO campaigns (tenant_id, shop_id, name, kind, pricing_model, budget_minor, currency) \
         VALUES ($1, $2, 'catalog coverage', 'house', 'cpc', 500_000, 'CZK') RETURNING id",
    )
    .bind(tenant.as_i64())
    .bind(shop_id)
    .fetch_one(&mut *tx)
    .await?;
    let line_item_id: i64 = sqlx::query_scalar(
        "INSERT INTO line_items (tenant_id, campaign_id, placement_id, tier, weight) \
         VALUES ($1, $2, $3, 1, 100) RETURNING id",
    )
    .bind(tenant.as_i64())
    .bind(campaign_id)
    .bind(placement_id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(line_item_id)
}

fn catalog_product(
    shop_id: i64,
    ext_id: &str,
    price_minor: i64,
    was: Option<i64>,
) -> products::UpsertProduct {
    products::UpsertProduct {
        shop_id,
        ext_id: ext_id.to_string(),
        lang: "cs".to_string(),
        title: format!("Product {ext_id}"),
        url: format!("https://shop.example.cz/p/{ext_id}"),
        image_url: Some(format!("https://cdn.shop.example.cz/{ext_id}.jpg")),
        price_minor,
        was_price_minor: was,
        currency: "CZK".to_string(),
        in_stock: true,
    }
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn catalog_repositories_round_trip_and_stay_isolated() -> anyhow::Result<()> {
    let pool = pool().await?;
    grant_rls_tester(&pool).await?;
    let tenant_a = create_org(&pool, "Catalog A").await?;
    let tenant_b = create_org(&pool, "Catalog B").await?;
    let shop_a = seed_shop(&pool, tenant_a).await?;
    let external_id = shops::get_shop(&pool, tenant_a, shop_a)
        .await?
        .ok_or_else(|| anyhow::anyhow!("shop missing"))?
        .external_id;

    let key = sc_db::crypto::parse_key_hex(&"7f".repeat(32))?;
    let envelope = sc_db::crypto::encrypt_secret(&key, b"catalog-webhook-key")?;
    products::upsert_catalog_feed(
        &pool,
        tenant_a,
        shop_a,
        "https://shop.example.cz/feed.xml",
        "cs",
        Some(&envelope),
    )
    .await?;
    assert!(products::upsert_catalog_feed(
        &pool,
        tenant_a,
        shop_a,
        "http://shop.example.cz/feed.xml",
        "cs",
        None,
    )
    .await
    .is_err());

    let feed = products::get_catalog_feed(&pool, tenant_a, shop_a)
        .await?
        .ok_or_else(|| anyhow::anyhow!("feed missing"))?;
    assert_eq!(feed.lang, "cs");
    assert_eq!(
        feed.encrypted_hmac_key.as_deref(),
        Some(envelope.as_slice())
    );
    assert!(feed.etag.is_none());

    products::record_feed_sync(
        &pool,
        tenant_a,
        shop_a,
        Some("\"etag-1\""),
        Some("Mon, 05 Jan 2026 00:00:00 GMT"),
    )
    .await?;
    let feed = products::get_catalog_feed(&pool, tenant_a, shop_a)
        .await?
        .ok_or_else(|| anyhow::anyhow!("feed missing after sync"))?;
    assert_eq!(feed.etag.as_deref(), Some("\"etag-1\""));
    assert!(feed.last_synced_at.is_some());

    let line_item_id = seed_line_item(&pool, tenant_a, shop_a).await?;
    let advertised = products::sync_advertised_products(
        &pool,
        tenant_a,
        shop_a,
        &[
            ("sku-1".to_string(), line_item_id),
            ("sku-2".to_string(), line_item_id),
        ],
    )
    .await?;
    assert_eq!(advertised, 2);
    assert_eq!(
        products::list_advertised_products(&pool, tenant_a, shop_a)
            .await?
            .len(),
        2
    );
    assert_eq!(
        products::sync_advertised_products(&pool, tenant_a, shop_a, &[]).await?,
        0,
        "an empty set replaces the previous advertised SKUs"
    );

    products::sync_advertised_products(
        &pool,
        tenant_a,
        shop_a,
        &[("sku-1".to_string(), line_item_id)],
    )
    .await?;

    let batch = vec![
        catalog_product(shop_a, "sku-1", 129_900, Some(149_900)),
        catalog_product(shop_a, "sku-2", 99_900, Some(50_000)),
        catalog_product(shop_a, "sku-3", 5, None),
    ];
    let report =
        products::upsert_products_batch(&pool, tenant_a, shop_a, "cs", &batch, true).await?;
    assert_eq!(report.upserted, 3);
    let unchanged =
        products::upsert_products_batch(&pool, tenant_a, shop_a, "cs", &batch, true).await?;
    assert_eq!(unchanged.upserted, 0, "an identical batch writes nothing");

    let rows = products::list_products(&pool, tenant_a, shop_a).await?;
    assert_eq!(rows.len(), 3);
    let sku_two = rows
        .iter()
        .find(|row| row.ext_id == "sku-2")
        .ok_or_else(|| anyhow::anyhow!("sku-2 missing"))?;
    assert_eq!(
        sku_two.was_price_minor, None,
        "a reference price below the price is dropped (EU Omnibus)"
    );
    assert_eq!(
        rows.iter()
            .find(|row| row.ext_id == "sku-1")
            .and_then(|row| row.was_price_minor),
        Some(149_900)
    );
    assert_eq!(
        products::in_stock_products(&pool, tenant_a, shop_a, 2)
            .await?
            .len(),
        2,
        "the candidate query honours its cap"
    );

    let candidates = products::product_candidate_json(1, &rows, |minor, currency| {
        format!("{},{:02} {currency}", minor / 100, minor % 100)
    });
    assert_eq!(candidates["primary_count"], 1);
    assert_eq!(
        candidates["items"].as_array().map(|items| items.len()),
        Some(3)
    );
    assert_eq!(candidates["items"][0]["was_price_compliant"], true);
    assert_eq!(candidates["items"][1]["was_price_compliant"], false);

    let target = products::resolve_webhook_target(&pool, "shoptet", &external_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("webhook target missing"))?;
    assert_eq!(target.tenant_id, tenant_a.as_i64());
    assert_eq!(target.shop_id, shop_a);
    assert_eq!(target.currency.trim(), "CZK");
    assert!(
        products::resolve_webhook_target(&pool, "shoptet", "no-such-eshop")
            .await?
            .is_none()
    );

    assert!(
        products::apply_webhook_stock_delta(&pool, tenant_a, shop_a, "sku-1|variant-XL", false, 30)
            .await?,
        "an advertised variant enqueues one coalesced dirty row"
    );
    assert!(
        !products::apply_webhook_stock_delta(
            &pool,
            tenant_a,
            shop_a,
            "sku-1|variant-XL",
            false,
            30
        )
        .await?,
        "an unchanged stock state writes nothing"
    );
    assert!(
        !products::apply_webhook_stock_delta(
            &pool,
            tenant_a,
            shop_a,
            "sku-not-advertised",
            false,
            30
        )
        .await?,
        "the O(1) filter skips non-advertised SKUs"
    );
    assert!(
        products::apply_webhook_stock_delta(&pool, tenant_a, shop_a, "sku-1", true, 30).await?,
        "a restock flips the flag back in a new bucket"
    );
    assert!(
        products::enqueue_price_refresh(&pool, tenant_a, shop_a, "sku-1", 30).await?,
        "a price update inside a stock-only bucket upgrades the coalesced row with needs_price_refresh"
    );
    assert!(
        !products::enqueue_price_refresh(&pool, tenant_a, shop_a, "sku-1", 30).await?,
        "a repeat price update inside the same bucket coalesces without redundant writes"
    );
    assert!(
        products::enqueue_price_refresh(&pool, tenant_a, shop_a, "sku-1", 1).await?,
        "a price update in a fresh bucket signals a single-item refresh"
    );
    assert!(!products::enqueue_price_refresh(&pool, tenant_a, shop_a, "sku-nope", 1).await?);
    assert!(
        products::apply_webhook_stock_delta(&pool, tenant_a, shop_a, "sku-1", true, 0)
            .await
            .is_err()
    );

    assert_eq!(
        visible_as(&pool, tenant_a, "SELECT COUNT(*) FROM catalog_feeds").await?,
        1
    );
    assert_eq!(
        visible_as(&pool, tenant_b, "SELECT COUNT(*) FROM catalog_feeds").await?,
        0,
        "tenant B cannot see tenant A catalog feeds"
    );
    assert_eq!(
        visible_as(&pool, tenant_a, "SELECT COUNT(*) FROM advertised_products").await?,
        1
    );
    assert_eq!(
        visible_as(&pool, tenant_b, "SELECT COUNT(*) FROM advertised_products").await?,
        0,
        "tenant B cannot see tenant A advertised SKUs"
    );
    assert!(products::get_catalog_feed(&pool, tenant_b, shop_a)
        .await?
        .is_none());
    assert!(products::list_products(&pool, tenant_b, shop_a)
        .await?
        .is_empty());
    assert!(products::list_advertised_products(&pool, tenant_b, shop_a)
        .await?
        .is_empty());

    Ok(())
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn outbox_claim_helpers_evaluate_debounce_and_stagger_in_postgres() -> anyhow::Result<()> {
    let pool = pool().await?;
    let tenant = create_org(&pool, "Outbox claim").await?;
    let shop_id = seed_shop(&pool, tenant).await?;
    sc_db::repos::products::upsert_catalog_feed(
        &pool,
        tenant,
        shop_id,
        "https://shop.example.cz/feed.xml",
        "cs",
        None,
    )
    .await?;

    let publish_key = format!("publish:{}", uuid::Uuid::new_v4());
    let dirty_key = format!("catalog_dirty:{shop_id}:{}", uuid::Uuid::new_v4());
    let mut tx = sc_db::begin_tenant_tx(&pool, tenant).await?;
    for (topic, key) in [
        (outbox::PUBLISH_TOPIC, &publish_key),
        (outbox::CATALOG_DIRTY_TOPIC, &dirty_key),
    ] {
        sqlx::query(
            "INSERT INTO outbox (id, tenant_id, topic, idempotency_key, payload) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(uuid::Uuid::now_v7())
        .bind(tenant.as_i64())
        .bind(topic)
        .bind(key)
        .bind(serde_json::json!({ "tenant_id": tenant.as_i64(), "shop_id": shop_id }))
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;

    let mut claim = pool.begin().await?;
    let not_due = outbox::claim_due_rows(
        &mut claim,
        sc_core::limits::PUBLISH_DEBOUNCE,
        sc_core::limits::CATALOG_BURST_DEBOUNCE,
        outbox::OUTBOX_CLAIM_LIMIT,
    )
    .await?;
    assert!(
        !not_due
            .iter()
            .any(|row| row.idempotency_key == publish_key || row.idempotency_key == dirty_key),
        "fresh rows wait out the debounce windows"
    );

    let due = outbox::claim_due_rows(
        &mut claim,
        std::time::Duration::ZERO,
        std::time::Duration::ZERO,
        outbox::OUTBOX_CLAIM_LIMIT,
    )
    .await?;
    let claimed: Vec<&outbox::ClaimedOutboxRow> = due
        .iter()
        .filter(|row| row.idempotency_key == publish_key || row.idempotency_key == dirty_key)
        .collect();
    assert_eq!(claimed.len(), 2, "a zero debounce claims both rows");
    assert!(claimed.iter().any(|row| row.is_publish_request()));
    assert!(claimed.iter().any(|row| row.is_catalog_dirty()));

    let dirty_id = claimed
        .iter()
        .find(|row| row.is_catalog_dirty())
        .ok_or_else(|| anyhow::anyhow!("dirty row missing"))?
        .id;
    outbox::absorb_catalog_dirty(&mut claim, tenant, shop_id).await?;
    outbox::mark_published(&mut claim, dirty_id).await?;
    claim.commit().await?;

    let mut check = sc_db::begin_tenant_tx(&pool, tenant).await?;
    let unpublished: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM outbox WHERE tenant_id = $1 AND idempotency_key = $2 \
         AND published_at IS NULL",
    )
    .bind(tenant.as_i64())
    .bind(&dirty_key)
    .fetch_one(&mut *check)
    .await?;
    assert_eq!(unpublished, 0, "the absorbed row is marked published");
    check.commit().await?;

    let due_feeds =
        outbox::due_catalog_feeds(&pool, sc_core::limits::NIGHTLY_FEED_SYNC_INTERVAL, 25).await?;
    let expected: bool = sqlx::query_scalar(
        "SELECT (NOW() AT TIME ZONE $2) >= date_trunc('day', NOW() AT TIME ZONE $2) \
             + INTERVAL '1 hour' + make_interval(mins => ($1 % 240)::INTEGER)",
    )
    .bind(shop_id)
    .bind("Europe/Prague")
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        due_feeds.iter().any(|feed| feed.shop_id == shop_id),
        expected,
        "the nightly stagger is evaluated in the shop's own time zone"
    );
    if let Some(feed) = due_feeds.iter().find(|feed| feed.shop_id == shop_id) {
        assert_eq!(feed.platform, "shoptet");
        assert_eq!(feed.shop()?.id, shop_id);
    }

    Ok(())
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn the_connector_install_lifecycle_round_trips() -> anyhow::Result<()> {
    let pool = pool().await?;
    let tenant = create_org(&pool, "Connector install").await?;
    let shop_id = seed_shop(&pool, tenant).await?;
    let platform = Platform::Shoptet;

    let pending = connectors::upsert_pending_install(&pool, tenant, shop_id, platform).await?;
    assert_eq!(pending.state, ConnectorInstallState::PendingAuth.as_str());
    assert_eq!(pending.state_version, 1);
    assert!(pending.encrypted_token.is_none());
    assert_eq!(
        connectors::parse_install_state(&pending.state)?,
        ConnectorInstallState::PendingAuth
    );

    // A second consent start is idempotent: no new row, no version bump.
    let again = connectors::upsert_pending_install(&pool, tenant, shop_id, platform).await?;
    assert_eq!(again.id, pending.id);
    assert_eq!(again.state_version, 1);

    let encrypted = sc_db::crypto::encrypt_secret(&[11u8; 32], b"access-token")?;
    let expires_at = Utc::now() + Duration::hours(1);
    assert_eq!(
        connectors::store_encrypted_token_and_transition(
            &pool, tenant, shop_id, platform, &encrypted, expires_at, "coverage",
        )
        .await?,
        ConnectorInstallState::Installed
    );
    let stored = connectors::get_install(&pool, tenant, shop_id, platform)
        .await?
        .ok_or_else(|| anyhow::anyhow!("install missing"))?;
    assert_eq!(stored.state, "installed");
    assert_eq!(stored.state_version, 2);
    assert_eq!(
        sc_db::crypto::decrypt_secret(&[11u8; 32], &stored.encrypted_token.clone().unwrap())?,
        b"access-token"
    );

    // Repeating the callback on a live install refreshes the token without an illegal transition.
    let refreshed = sc_db::crypto::encrypt_secret(&[11u8; 32], b"access-token-2")?;
    assert_eq!(
        connectors::store_encrypted_token_and_transition(
            &pool, tenant, shop_id, platform, &refreshed, expires_at, "coverage",
        )
        .await?,
        ConnectorInstallState::Installed
    );
    assert_eq!(
        connectors::get_install(&pool, tenant, shop_id, platform)
            .await?
            .map(|row| row.state_version),
        Some(2),
        "an idempotent refresh never bumps the version"
    );

    assert!(connectors::store_encrypted_token_and_transition(
        &pool,
        tenant,
        shop_id,
        platform,
        &[],
        expires_at,
        "coverage",
    )
    .await
    .is_err());

    let (from, to) = connectors::transition_install_state(
        &pool,
        tenant,
        shop_id,
        platform,
        ConnectorInstallEvent::StartInitialSync,
        "coverage",
        None,
    )
    .await?;
    assert_eq!(from, ConnectorInstallState::Installed);
    assert_eq!(to, ConnectorInstallState::Syncing);

    let (_, active) = connectors::transition_install_state(
        &pool,
        tenant,
        shop_id,
        platform,
        ConnectorInstallEvent::SyncCompleted,
        "coverage",
        None,
    )
    .await?;
    assert_eq!(active, ConnectorInstallState::Active);

    // An event the machine cannot apply is refused instead of guessed at.
    assert!(connectors::transition_install_state(
        &pool,
        tenant,
        shop_id,
        platform,
        ConnectorInstallEvent::OAuthCompleted,
        "coverage",
        None
    )
    .await
    .is_err());
    assert!(connectors::transition_install_state(
        &pool,
        tenant,
        shop_id + 10_000,
        platform,
        ConnectorInstallEvent::ApiError,
        "coverage",
        None
    )
    .await
    .is_err());

    let domain = format!("install-{}.example.cz", uuid::Uuid::new_v4().simple());
    connectors::upsert_shop_metadata_and_domains(
        &pool,
        tenant,
        shop_id,
        Some("#TEMPLATE#"),
        "Europe/Prague",
        "czk",
        &[(domain.clone(), Some("cs".to_string()))],
    )
    .await?;
    let shop = shops::get_shop(&pool, tenant, shop_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("shop missing"))?;
    assert_eq!(shop.currency, "CZK");
    assert_eq!(shop.time_zone, "Europe/Prague");
    let template: Option<String> = {
        let mut tx = sc_db::begin_tenant_tx(&pool, tenant).await?;
        let value =
            sqlx::query_scalar("SELECT template FROM shops WHERE tenant_id = $1 AND id = $2")
                .bind(tenant.as_i64())
                .bind(shop_id)
                .fetch_one(&mut *tx)
                .await?;
        tx.commit().await?;
        value
    };
    assert_eq!(template.as_deref(), Some("#TEMPLATE#"));

    // The same domain upsert is idempotent rather than a unique violation.
    connectors::upsert_shop_metadata_and_domains(
        &pool,
        tenant,
        shop_id,
        None,
        "Europe/Prague",
        "CZK",
        &[
            (domain.clone(), Some("en".to_string())),
            ("".to_string(), None),
        ],
    )
    .await?;
    assert!(connectors::upsert_shop_metadata_and_domains(
        &pool,
        tenant,
        shop_id,
        None,
        "  ",
        "CZK",
        &[],
    )
    .await
    .is_err());
    assert!(connectors::upsert_shop_metadata_and_domains(
        &pool,
        tenant,
        shop_id,
        None,
        "Europe/Prague",
        "CZKX",
        &[],
    )
    .await
    .is_err());
    assert!(connectors::upsert_shop_metadata_and_domains(
        &pool,
        tenant,
        shop_id + 10_000,
        None,
        "Europe/Prague",
        "CZK",
        &[],
    )
    .await
    .is_err());

    let (_, uninstalled) = connectors::transition_install_state(
        &pool,
        tenant,
        shop_id,
        platform,
        ConnectorInstallEvent::UninstallWebhook,
        "coverage",
        Some("merchant removed the add-on"),
    )
    .await?;
    assert_eq!(uninstalled, ConnectorInstallState::Uninstalled);
    let wiped = connectors::get_install(&pool, tenant, shop_id, platform)
        .await?
        .ok_or_else(|| anyhow::anyhow!("install missing"))?;
    assert!(wiped.encrypted_token.is_none(), "the token is wiped");
    assert!(wiped.token_expires_at.is_none());
    assert!(
        shops::get_shop(&pool, tenant, shop_id)
            .await?
            .map(|row| row.kill_switch)
            .unwrap_or(false),
        "an uninstalled shop stops serving"
    );

    // A finished install restarts as PendingAuth and records the restart in the history.
    let restarted = connectors::upsert_pending_install(&pool, tenant, shop_id, platform).await?;
    assert_eq!(restarted.state, ConnectorInstallState::PendingAuth.as_str());
    assert_eq!(restarted.state_version, wiped.state_version + 1);

    let mut tx = sc_db::begin_tenant_tx(&pool, tenant).await?;
    let history: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT from_state, to_state, event FROM state_transitions \
         WHERE tenant_id = $1 AND entity_type = $2 AND entity_id = $3 ORDER BY id",
    )
    .bind(tenant.as_i64())
    .bind(connectors::ENTITY_TYPE)
    .bind(format!("{shop_id}:shoptet"))
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let events: Vec<&str> = history.iter().map(|(_, _, event)| event.as_str()).collect();
    assert_eq!(
        events,
        vec![
            "oauth_completed",
            "start_initial_sync",
            "sync_completed",
            "uninstall_webhook",
            connectors::RESTART_EVENT,
        ]
    );

    // A shopify install of the same shop is a separate row.
    let shopify =
        connectors::upsert_pending_install(&pool, tenant, shop_id, Platform::Shopify).await?;
    assert_eq!(shopify.platform, "shopify");
    assert_ne!(shopify.id, restarted.id);
    assert_eq!(
        connectors::get_install(&pool, tenant, shop_id, Platform::Shopify)
            .await?
            .map(|row| row.platform),
        Some("shopify".to_string())
    );

    Ok(())
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn order_attribution_repositories_round_trip_and_reverse_once() -> anyhow::Result<()> {
    let pool = pool().await?;
    let tenant = create_org(&pool, "Attribution").await?;
    let shop_id = seed_shop(&pool, tenant).await?;
    let now = Utc::now();

    let input = orders::VerifiedOrderInput::new(
        shop_id,
        "2026009001",
        129_950,
        "CZK",
        json!([{ "product_id": "SKU-1|XL", "quantity": 2, "price_minor": 59_975 }]),
        now,
    );
    let order_id = orders::upsert_verified_order(&pool, tenant, &input).await?;
    assert!(order_id > 0);

    // A duplicate delivery must not open the order for a second attribution.
    let duplicate = orders::upsert_verified_order(&pool, tenant, &input).await?;
    assert_eq!(duplicate, order_id, "UNIQUE (shop_id, external_id)");
    let stored = orders::get_order(&pool, tenant, shop_id, "2026009001")
        .await?
        .ok_or_else(|| anyhow::anyhow!("order missing"))?;
    assert!(stored.verified);
    assert_eq!(stored.state, AttributionState::Open);
    assert_eq!(stored.state_version, 1);
    assert!(stored.attribution_pending);
    assert_eq!(stored.product_ids(), vec!["SKU-1".to_string()]);

    let pending = orders::pending_orders_for_attribution(&pool, 500).await?;
    assert!(pending.iter().any(|order| order.id == order_id));

    assert!(
        orders::mark_attributed(
            &pool,
            tenant,
            order_id,
            stored.state_version,
            AttributionEvent::AttributeDirect,
            now,
        )
        .await?
    );
    // The same version can no longer be transitioned (optimistic locking).
    assert!(
        !orders::mark_attributed(
            &pool,
            tenant,
            order_id,
            stored.state_version,
            AttributionEvent::AttributeDirect,
            now,
        )
        .await?
    );

    let attributed = orders::get_order(&pool, tenant, shop_id, "2026009001")
        .await?
        .ok_or_else(|| anyhow::anyhow!("order missing"))?;
    assert_eq!(attributed.state, AttributionState::Attributed);
    assert_eq!(attributed.state_version, 2);
    assert!(!attributed.attribution_pending);
    assert!(!orders::pending_orders_for_attribution(&pool, 500)
        .await?
        .iter()
        .any(|order| order.id == order_id));

    let reversal = orders::reverse_verified_order(&pool, tenant, shop_id, "2026009001", Some(now))
        .await?
        .ok_or_else(|| anyhow::anyhow!("reversal missing"))?;
    assert_eq!(reversal.previous, AttributionState::Attributed);
    assert_eq!(reversal.current, AttributionState::Reversed);
    assert!(reversal.attribution_pending);

    let reversed = orders::get_order(&pool, tenant, shop_id, "2026009001")
        .await?
        .ok_or_else(|| anyhow::anyhow!("order missing"))?;
    assert_eq!(reversed.state, AttributionState::Reversed);
    assert_eq!(reversed.state_version, 3);
    assert!(reversed.reversed_at.is_some());
    assert!(reversed.attribution_pending);

    orders::clear_attribution_pending(&pool, tenant, order_id).await?;
    assert!(
        !orders::get_order(&pool, tenant, shop_id, "2026009001")
            .await?
            .ok_or_else(|| anyhow::anyhow!("order missing"))?
            .attribution_pending
    );

    // A second reversal is idempotent and never re-queues ClickHouse work.
    let again = orders::reverse_verified_order(&pool, tenant, shop_id, "2026009001", Some(now))
        .await?
        .ok_or_else(|| anyhow::anyhow!("reversal missing"))?;
    assert_eq!(again.current, AttributionState::Reversed);
    assert!(!again.attribution_pending);
    assert_eq!(again.state_version, 3);

    assert!(
        orders::reverse_verified_order(&pool, tenant, shop_id, "does-not-exist", None)
            .await?
            .is_none()
    );

    // An expired order stops being attributable.
    let second = orders::VerifiedOrderInput::new(
        shop_id,
        "2026009002",
        990,
        "CZK",
        json!([]),
        now - Duration::days(30),
    );
    let second_id = orders::upsert_verified_order(&pool, tenant, &second).await?;
    assert!(orders::mark_expired(&pool, tenant, second_id, 1, now).await?);
    let expired = orders::get_order(&pool, tenant, shop_id, "2026009002")
        .await?
        .ok_or_else(|| anyhow::anyhow!("order missing"))?;
    assert_eq!(expired.state, AttributionState::Expired);
    assert!(!expired.attribution_pending);

    let transitions: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM state_transitions \
         WHERE tenant_id = $1 AND entity_type = 'order' AND entity_id = $2",
    )
    .bind(tenant.as_i64())
    .bind(order_id.to_string())
    .fetch_one(&pool)
    .await?;
    assert_eq!(transitions, 2, "attributed and reversed are both logged");

    // Cross-tenant isolation: another tenant sees neither order.
    let other = create_org(&pool, "Attribution-Other").await?;
    assert_eq!(
        visible_as(&pool, other, "SELECT COUNT(*) FROM orders").await?,
        0
    );
    assert!(orders::get_order(&pool, other, shop_id, "2026009001")
        .await?
        .is_none());
    Ok(())
}
