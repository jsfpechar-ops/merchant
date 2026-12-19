//! Live `0014_` behaviour: per-feed refresh intervals, the web-embed order target and reported orders.
//!
//! Run with: `cargo test -p sc-db --test web_embed_orders -- --ignored`.

use sc_core::TenantId;
use sc_db::repos::orders::{self, VerifiedOrderInput};
use sc_db::repos::outbox;
use sc_db::repos::products;
use sc_db::repos::shops::{self, NewShop};
use sqlx::PgPool;
use std::time::Duration;

async fn pool() -> PgPool {
    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let pool = sc_db::connect(&database_url, 4).await.expect("connect");
    sc_db::run_migrations(&pool).await.expect("migrations");
    pool
}

async fn seed(pool: &PgPool, platform: &str) -> (TenantId, i64) {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let tenant_id: i64 =
        sqlx::query_scalar("INSERT INTO orgs (name, slug) VALUES ($1, $1) RETURNING id")
            .bind(format!("web-embed-{suffix}"))
            .fetch_one(pool)
            .await
            .expect("seed org");
    let tenant = TenantId(tenant_id);
    let shop_id = shops::create_shop(
        pool,
        tenant,
        &NewShop {
            platform: platform.to_string(),
            external_id: format!("shop-{suffix}"),
            time_zone: "UTC".to_string(),
            currency: "CZK".to_string(),
        },
    )
    .await
    .expect("seed shop");
    (tenant, shop_id)
}

#[tokio::test]
#[ignore = "requires live Postgres"]
async fn a_feed_can_refresh_every_hour_but_never_more_often() -> anyhow::Result<()> {
    let pool = pool().await;
    let (tenant, shop_id) = seed(&pool, "web_embed").await;
    products::upsert_catalog_feed(
        &pool,
        tenant,
        shop_id,
        "https://feeds.example.cz/heureka.xml",
        "cs",
        None,
    )
    .await?;

    let set_interval = |secs: i32| {
        let pool = pool.clone();
        async move {
            let mut tx = sc_db::begin_tenant_tx(&pool, tenant).await?;
            let result = sqlx::query(
                "UPDATE catalog_feeds SET refresh_interval_secs = $3 \
                 WHERE tenant_id = $1 AND shop_id = $2",
            )
            .bind(tenant.as_i64())
            .bind(shop_id)
            .bind(secs)
            .execute(&mut *tx)
            .await;
            tx.commit().await?;
            result.map(|_| ()).map_err(anyhow::Error::from)
        }
    };

    // The 1-24 h window is enforced by the column's CHECK constraint.
    assert!(set_interval(3600).await.is_ok(), "1 h is allowed");
    assert!(set_interval(86_400).await.is_ok(), "24 h is allowed");
    assert!(set_interval(60).await.is_err(), "1 minute must be rejected");

    // Two hours after the last sync a 1 h feed is due, while the nightly sweep would not pick it up.
    let mut tx = sc_db::begin_tenant_tx(&pool, tenant).await?;
    sqlx::query(
        "UPDATE catalog_feeds SET refresh_interval_secs = 3600, \
         last_synced_at = NOW() - INTERVAL '2 hours' \
         WHERE tenant_id = $1 AND shop_id = $2",
    )
    .bind(tenant.as_i64())
    .bind(shop_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let due = outbox::due_catalog_feeds(&pool, Duration::from_secs(86_400), 100).await?;
    assert!(
        due.iter().any(|feed| feed.shop_id == shop_id),
        "a 1 h feed with a 2 h old sync is due"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires live Postgres"]
async fn the_order_target_resolves_only_web_embed_shops() -> anyhow::Result<()> {
    let pool = pool().await;
    let (tenant, shop_id) = seed(&pool, "web_embed").await;
    let (_, other_shop) = seed(&pool, "shoptet").await;

    let target = orders::resolve_web_embed_order_target(&pool, shop_id)
        .await?
        .expect("web-embed target");
    assert_eq!(target.tenant_id, tenant.as_i64());
    assert_eq!(target.shop_id, shop_id);
    assert_eq!(target.currency.trim(), "CZK");

    assert!(
        orders::resolve_web_embed_order_target(&pool, other_shop)
            .await?
            .is_none(),
        "a Shoptet shop must use its own webhook, never the generic endpoint"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires live Postgres"]
async fn a_reported_order_is_stored_unverified_and_an_origin_must_match() -> anyhow::Result<()> {
    let pool = pool().await;
    let (tenant, shop_id) = seed(&pool, "web_embed").await;
    let domain = format!("shop-{}.example.cz", uuid::Uuid::new_v4().simple());

    {
        let mut tx = sc_db::begin_tenant_tx(&pool, tenant).await?;
        sqlx::query("INSERT INTO shop_domains (tenant_id, shop_id, domain) VALUES ($1, $2, $3)")
            .bind(tenant.as_i64())
            .bind(shop_id)
            .bind(&domain)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
    }

    assert!(
        orders::shop_domain_matches(&pool, tenant, shop_id, &format!("https://{domain}")).await?,
        "the registered origin matches"
    );
    assert!(
        orders::shop_domain_matches(
            &pool,
            tenant,
            shop_id,
            &format!("https://WWW.{}:8443/x", domain.to_ascii_uppercase())
        )
        .await?,
        "case and port are normalised"
    );
    assert!(
        !orders::shop_domain_matches(
            &pool,
            tenant,
            shop_id,
            &format!("https://{domain}.evil.test")
        )
        .await?,
        "a suffix is not a match"
    );

    let input = VerifiedOrderInput::new(
        shop_id,
        "ORD-REPORTED-1",
        249_900,
        "CZK",
        serde_json::json!([{ "product_id": "SKU-1" }]),
        chrono::Utc::now(),
    );
    orders::upsert_reported_order(&pool, tenant, &input).await?;

    let row = orders::get_order(&pool, tenant, shop_id, "ORD-REPORTED-1")
        .await?
        .expect("stored order");
    assert!(!row.verified, "a site-reported order is never verified");

    // A later signed delivery upgrades the same order without duplicating it.
    orders::upsert_verified_order(&pool, tenant, &input).await?;
    let upgraded = orders::get_order(&pool, tenant, shop_id, "ORD-REPORTED-1")
        .await?
        .expect("stored order");
    assert!(upgraded.verified, "a signed delivery proves the order");
    Ok(())
}
