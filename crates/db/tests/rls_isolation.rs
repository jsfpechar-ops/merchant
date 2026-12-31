//! Live-Postgres tenant isolation, optimistic locking and publish versioning.
//!
//! Run by the CI `integration` job: `cargo test -p sc-db -- --ignored`.

use chrono::Utc;
use sc_core::state_machines::{CampaignEvent, CampaignState, ConnectorInstallEvent};
use sc_core::{Platform, TenantId};
use sc_db::repos::{campaigns, connectors, publishes, shops, subscriptions};
use serde_json::json;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use std::str::FromStr;

async fn pool() -> anyhow::Result<sqlx::PgPool> {
    let url = std::env::var("DATABASE_URL")?;
    let pool = sc_db::connect(&url, 4).await?;
    sc_db::run_migrations(&pool).await?;
    Ok(pool)
}

async fn create_org(pool: &sqlx::PgPool, label: &str) -> anyhow::Result<i64> {
    let suffix = uuid::Uuid::new_v4();
    let id: i64 = sqlx::query_scalar("INSERT INTO orgs (name, slug) VALUES ($1, $2) RETURNING id")
        .bind(label)
        .bind(format!("{label}-{suffix}"))
        .fetch_one(pool)
        .await?;
    Ok(id)
}

async fn create_user(pool: &sqlx::PgPool) -> anyhow::Result<i64> {
    let suffix = uuid::Uuid::new_v4();
    let id: i64 = sqlx::query_scalar("INSERT INTO users (email) VALUES ($1) RETURNING id")
        .bind(format!("owner-{suffix}@example.eu"))
        .fetch_one(pool)
        .await?;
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

async fn visible_as(pool: &sqlx::PgPool, tenant: i64, sql: &'static str) -> anyhow::Result<i64> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL ROLE sc_rls_tester")
        .execute(&mut *tx)
        .await?;
    sqlx::query("SELECT set_config('app.tenant_id', $1, true)")
        .bind(tenant.to_string())
        .execute(&mut *tx)
        .await?;
    let count: i64 = sqlx::query_scalar(sql).fetch_one(&mut *tx).await?;
    tx.rollback().await?;
    Ok(count)
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn tenant_b_cannot_see_tenant_a_rows() -> anyhow::Result<()> {
    let pool = pool().await?;
    grant_rls_tester(&pool).await?;

    let tenant_a = create_org(&pool, "Org A").await?;
    let tenant_b = create_org(&pool, "Org B").await?;
    let a = TenantId(tenant_a);
    let b = TenantId(tenant_b);

    let a_shop = shops::create_shop(
        &pool,
        a,
        &shops::NewShop {
            platform: "shoptet".to_string(),
            external_id: format!("shop-a-{}", uuid::Uuid::new_v4()),
            time_zone: "Europe/Prague".to_string(),
            currency: "CZK".to_string(),
        },
    )
    .await?;

    let a_campaign = campaigns::create_campaign(
        &pool,
        a,
        &campaigns::NewCampaign {
            shop_id: a_shop,
            sponsor_id: None,
            name: "Spring house".to_string(),
            kind: "house".to_string(),
            pricing_model: "flat".to_string(),
            budget_minor: 500_000,
            unit_rate_minor: 0,
            currency: "CZK".to_string(),
            overall_goal: None,
            daily_goal: None,
            paced: false,
        },
    )
    .await?;

    let (_, version_one) =
        publishes::request_publish(&pool, a, a_shop, &json!({ "schema": 3 }), "test").await?;
    assert_eq!(version_one, 1, "first publish is version 1");

    let mut tx = sc_db::begin_tenant_tx(&pool, a).await?;
    sc_db::repos::audit::record_audit_event(
        &mut tx,
        a,
        Some(a_shop),
        "test",
        "shop.created",
        &json!({ "shop_id": a_shop }),
    )
    .await?;
    tx.commit().await?;

    // Tenant A sees its own rows.
    assert_eq!(shops::list_shops(&pool, a).await?.len(), 1);
    assert_eq!(campaigns::list_campaigns(&pool, a).await?.len(), 1);
    assert_eq!(publishes::list_publishes(&pool, a, a_shop).await?.len(), 1);
    assert_eq!(
        sc_db::repos::audit::list_audit_events(&pool, a, 50)
            .await?
            .len(),
        1
    );

    // Tenant B sees nothing, even with the non-superuser role that FORCE RLS still applies to.
    assert_eq!(shops::list_shops(&pool, b).await?.len(), 0);
    assert_eq!(campaigns::list_campaigns(&pool, b).await?.len(), 0);
    assert_eq!(publishes::list_publishes(&pool, b, a_shop).await?.len(), 0);
    assert_eq!(
        sc_db::repos::audit::list_audit_events(&pool, b, 50)
            .await?
            .len(),
        0
    );
    assert_eq!(
        visible_as(&pool, tenant_b, "SELECT COUNT(*) FROM shops").await?,
        0
    );
    assert_eq!(
        visible_as(&pool, tenant_b, "SELECT COUNT(*) FROM campaigns").await?,
        0
    );
    assert_eq!(
        visible_as(&pool, tenant_b, "SELECT COUNT(*) FROM publishes").await?,
        0
    );
    assert_eq!(
        visible_as(&pool, tenant_b, "SELECT COUNT(*) FROM audit_log").await?,
        0
    );
    assert_eq!(
        visible_as(&pool, tenant_b, "SELECT COUNT(*) FROM state_transitions").await?,
        0
    );

    let _ = a_campaign;
    Ok(())
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn campaign_transition_uses_optimistic_lock_and_records_history() -> anyhow::Result<()> {
    let pool = pool().await?;
    let tenant = TenantId(create_org(&pool, "Org Lock").await?);

    let shop = shops::create_shop(
        &pool,
        tenant,
        &shops::NewShop {
            platform: "shoptet".to_string(),
            external_id: format!("shop-lock-{}", uuid::Uuid::new_v4()),
            time_zone: "Europe/Prague".to_string(),
            currency: "CZK".to_string(),
        },
    )
    .await?;

    let campaign = campaigns::create_campaign(
        &pool,
        tenant,
        &campaigns::NewCampaign {
            shop_id: shop,
            sponsor_id: None,
            name: "Lifecycle".to_string(),
            kind: "house".to_string(),
            pricing_model: "cpm".to_string(),
            budget_minor: 100_000,
            unit_rate_minor: 0,
            currency: "CZK".to_string(),
            overall_goal: None,
            daily_goal: None,
            paced: false,
        },
    )
    .await?;

    let (from, to) = campaigns::transition_campaign_state(
        &pool,
        tenant,
        campaign,
        CampaignEvent::Submit,
        "test",
    )
    .await?;
    assert_eq!(from, CampaignState::Draft);
    assert_eq!(to, CampaignState::InReview);

    let rows = sc_db::repos::audit::list_audit_events(&pool, tenant, 10).await?;
    assert!(rows.is_empty(), "state transitions are not audit rows");

    let recorded: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM state_transitions WHERE tenant_id = $1 AND entity_type = 'campaign'",
    )
    .bind(tenant.as_i64())
    .fetch_one(&pool)
    .await?;
    assert_eq!(recorded, 1, "one immutable transition row");

    // A stale state_version must be rejected.
    let mut tx = sc_db::begin_tenant_tx(&pool, tenant).await?;
    let changed = sqlx::query(
        "UPDATE campaigns SET state = 'live', state_version = state_version + 1 \
         WHERE id = $1 AND tenant_id = $2 AND state_version = 1",
    )
    .bind(campaign)
    .bind(tenant.as_i64())
    .execute(&mut *tx)
    .await?
    .rows_affected();
    tx.rollback().await?;
    assert_eq!(changed, 0, "stale state_version must not match");

    Ok(())
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn request_publish_increments_version_and_enqueues_outbox() -> anyhow::Result<()> {
    let pool = pool().await?;
    let tenant = TenantId(create_org(&pool, "Org Publish").await?);

    let shop = shops::create_shop(
        &pool,
        tenant,
        &shops::NewShop {
            platform: "web_embed".to_string(),
            external_id: format!("shop-pub-{}", uuid::Uuid::new_v4()),
            time_zone: "Europe/Prague".to_string(),
            currency: "EUR".to_string(),
        },
    )
    .await?;

    let mut versions = Vec::new();
    for _ in 0..3 {
        let (_, version) =
            publishes::request_publish(&pool, tenant, shop, &json!({ "schema": 3 }), "test")
                .await?;
        versions.push(version);
    }
    assert_eq!(versions, vec![1, 2, 3], "versions increase monotonically");

    let outbox: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM outbox WHERE tenant_id = $1 AND topic = 'publishes.v1.requested'",
    )
    .bind(tenant.as_i64())
    .fetch_one(&pool)
    .await?;
    assert_eq!(outbox, 3, "one outbox row per publish request");

    Ok(())
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn sessions_are_tenant_scoped_and_expire() -> anyhow::Result<()> {
    let pool = pool().await?;
    let tenant = TenantId(create_org(&pool, "Org Auth").await?);
    let user = create_user(&pool).await?;
    let hash = format!("session-{}", uuid::Uuid::new_v4()).into_bytes();

    let mut tx = sc_db::begin_tenant_tx(&pool, tenant).await?;
    sqlx::query("INSERT INTO memberships (tenant_id, user_id, role) VALUES ($1, $2, 'owner')")
        .bind(tenant.as_i64())
        .bind(user)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    sc_db::repos::auth::create_session(
        &pool,
        tenant,
        user,
        &hash,
        chrono::Utc::now() + chrono::Duration::hours(1),
    )
    .await?;
    assert!(sc_db::repos::auth::lookup_session(&pool, tenant, &hash)
        .await?
        .is_some());

    let expired = format!("expired-{}", uuid::Uuid::new_v4()).into_bytes();
    sc_db::repos::auth::create_session(
        &pool,
        tenant,
        user,
        &expired,
        chrono::Utc::now() - chrono::Duration::hours(1),
    )
    .await?;
    assert!(
        sc_db::repos::auth::lookup_session(&pool, tenant, &expired)
            .await?
            .is_none(),
        "expired sessions must not resolve"
    );

    let other = TenantId(create_org(&pool, "Org Auth Other").await?);
    assert!(
        sc_db::repos::auth::lookup_session(&pool, other, &hash)
            .await?
            .is_none(),
        "sessions are tenant scoped"
    );

    // Opaque cookie resolution works without a pre-known tenant_id, even under non-superuser RLS.
    grant_rls_tester(&pool).await?;
    sqlx::query("GRANT EXECUTE ON FUNCTION sc_resolve_session(BYTEA) TO sc_rls_tester")
        .execute(&pool)
        .await?;

    let resolved = resolve_as_rls_tester(&pool, &hash).await?;
    let resolved = resolved.expect("active session resolves by opaque hash");
    assert_eq!(resolved.1, tenant.as_i64());
    assert_eq!(resolved.2, user);
    assert_eq!(resolved.4, "owner");
    assert_eq!(
        resolved.5, None,
        "a merchant membership never binds a sponsor"
    );

    assert!(
        resolve_as_rls_tester(&pool, &expired).await?.is_none(),
        "expired session must not resolve"
    );

    // Revoking the membership locks the session out at once, even though the session row and its
    // unexpired cookie still exist: the resolver inner-joins `memberships`.
    let mut tx = sc_db::begin_tenant_tx(&pool, tenant).await?;
    sqlx::query("DELETE FROM memberships WHERE tenant_id = $1 AND user_id = $2")
        .bind(tenant.as_i64())
        .bind(user)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    assert!(
        resolve_as_rls_tester(&pool, &hash).await?.is_none(),
        "a removed membership must lock the session out immediately"
    );

    // An unbound sponsor membership cannot exist, so the resolver's sponsor predicate is
    // defence-in-depth: a sponsor session can never widen to every sponsor of the tenant.
    let unbound_sponsor = sqlx::query(
        "INSERT INTO memberships (tenant_id, user_id, role) VALUES ($1, $2, 'sponsor')",
    )
    .bind(tenant.as_i64())
    .bind(create_user(&pool).await?)
    .execute(&pool)
    .await;
    assert!(
        unbound_sponsor.is_err(),
        "an unbound sponsor membership must be rejected"
    );

    Ok(())
}

/// Runs `sc_resolve_session` as the non-superuser `sc_rls_tester` role, which is how a live
/// request resolves its cookie before any tenant is known.
async fn resolve_as_rls_tester(
    pool: &sqlx::PgPool,
    token_hash: &[u8],
) -> anyhow::Result<
    Option<(
        uuid::Uuid,
        i64,
        i64,
        chrono::DateTime<Utc>,
        String,
        Option<i64>,
    )>,
> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL ROLE sc_rls_tester")
        .execute(&mut *tx)
        .await?;
    let row = sqlx::query_as(
        "SELECT id, tenant_id, user_id, expires_at, role, sponsor_id \
         FROM sc_resolve_session($1)",
    )
    .bind(token_hash)
    .fetch_optional(&mut *tx)
    .await?;
    tx.rollback().await?;
    Ok(row)
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn connector_installs_and_domains_are_invisible_across_tenants() -> anyhow::Result<()> {
    let pool = pool().await?;
    grant_rls_tester(&pool).await?;

    let tenant_a = TenantId(create_org(&pool, "Org Install A").await?);
    let tenant_b = TenantId(create_org(&pool, "Org Install B").await?);
    let a_shop = shops::create_shop(
        &pool,
        tenant_a,
        &shops::NewShop {
            platform: "shoptet".to_string(),
            external_id: format!("shop-install-{}", uuid::Uuid::new_v4()),
            time_zone: "Europe/Prague".to_string(),
            currency: "CZK".to_string(),
        },
    )
    .await?;

    let pending =
        connectors::upsert_pending_install(&pool, tenant_a, a_shop, Platform::Shoptet).await?;
    assert_eq!(pending.state, "pending_auth");
    let encrypted = sc_db::crypto::encrypt_secret(&[13u8; 32], b"tenant-a-token")?;
    connectors::store_encrypted_token_and_transition(
        &pool,
        tenant_a,
        a_shop,
        Platform::Shoptet,
        &encrypted,
        Utc::now() + chrono::Duration::hours(1),
        "test",
    )
    .await?;

    let domain = format!("tenant-a-{}.example.cz", uuid::Uuid::new_v4().simple());
    connectors::upsert_shop_metadata_and_domains(
        &pool,
        tenant_a,
        a_shop,
        Some("#TEMPLATE#"),
        "Europe/Prague",
        "CZK",
        &[(domain.clone(), Some("cs".to_string()))],
    )
    .await?;

    assert!(
        connectors::get_install(&pool, tenant_a, a_shop, Platform::Shoptet)
            .await?
            .is_some()
    );
    assert!(
        connectors::get_install(&pool, tenant_b, a_shop, Platform::Shoptet)
            .await?
            .is_none(),
        "tenant B must not read tenant A's install row"
    );

    // Every mutating helper is refused for the foreign shop, and nothing is written.
    assert!(connectors::transition_install_state(
        &pool,
        tenant_b,
        a_shop,
        Platform::Shoptet,
        ConnectorInstallEvent::ApiError,
        "test",
        None,
    )
    .await
    .is_err());
    assert!(connectors::store_encrypted_token_and_transition(
        &pool,
        tenant_b,
        a_shop,
        Platform::Shoptet,
        &encrypted,
        Utc::now() + chrono::Duration::hours(1),
        "test",
    )
    .await
    .is_err());
    assert!(connectors::upsert_shop_metadata_and_domains(
        &pool,
        tenant_b,
        a_shop,
        Some("stolen"),
        "UTC",
        "EUR",
        &[(domain.clone(), Some("en".to_string()))],
    )
    .await
    .is_err());
    assert!(
        connectors::upsert_pending_install(&pool, tenant_b, a_shop, Platform::Shopify)
            .await
            .is_err()
    );

    // A cross-tenant domain claim cannot steal tenant A's domain either: RLS either hides the
    // conflicting row (no update) or refuses the statement, so the claim is never recorded.
    let b_shop = shops::create_shop(
        &pool,
        tenant_b,
        &shops::NewShop {
            platform: "shoptet".to_string(),
            external_id: format!("shop-b-{}", uuid::Uuid::new_v4()),
            time_zone: "Europe/Prague".to_string(),
            currency: "CZK".to_string(),
        },
    )
    .await?;
    let _ = connectors::upsert_shop_metadata_and_domains(
        &pool,
        tenant_b,
        b_shop,
        None,
        "Europe/Prague",
        "CZK",
        &[(domain.clone(), Some("en".to_string()))],
    )
    .await;

    let owner_lang: Option<String> = {
        let mut tx = sc_db::begin_tenant_tx(&pool, tenant_a).await?;
        let lang = sqlx::query_scalar::<_, Option<String>>(
            "SELECT lang FROM shop_domains WHERE tenant_id = $1 AND domain = $2",
        )
        .bind(tenant_a.as_i64())
        .bind(&domain)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        lang
    };
    assert_eq!(
        owner_lang.as_deref(),
        Some("cs"),
        "tenant B never rewrites tenant A's domain row"
    );

    assert_eq!(
        visible_as(
            &pool,
            tenant_a.as_i64(),
            "SELECT COUNT(*) FROM shop_domains"
        )
        .await?,
        1
    );
    assert_eq!(
        visible_as(
            &pool,
            tenant_b.as_i64(),
            "SELECT COUNT(*) FROM shop_domains"
        )
        .await?,
        0
    );
    assert_eq!(
        visible_as(
            &pool,
            tenant_a.as_i64(),
            "SELECT COUNT(*) FROM connector_installs"
        )
        .await?,
        1
    );
    assert_eq!(
        visible_as(
            &pool,
            tenant_b.as_i64(),
            "SELECT COUNT(*) FROM connector_installs"
        )
        .await?,
        0
    );

    Ok(())
}

/// The action log, the AI budget ledger, the MCP confirmation tokens, the experiments and the
/// bandit snapshots are the tables Autopilot, the Advisor and MCP write to. Every one of them must
/// carry both `ENABLE` and `FORCE ROW LEVEL SECURITY` plus a tenant policy, so no query can read
/// another tenant's rows even when the connection owns the table (`0015_`, `0016_`).
#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn the_agentic_tables_force_row_level_security() -> anyhow::Result<()> {
    let pool = pool().await?;
    let tables = [
        "shop_autonomy_configs",
        "action_executions",
        "ai_usage_ledger",
        "mcp_confirmation_tokens",
        "experiments",
        "bandit_snapshots",
        "share_links",
    ];
    for table in tables {
        let (enabled, forced): (bool, bool) = sqlx::query_as(
            "SELECT relrowsecurity, relforcerowsecurity FROM pg_class
             WHERE relname = $1 AND relkind = 'r' AND relnamespace = 'public'::regnamespace",
        )
        .bind(table)
        .fetch_one(&pool)
        .await?;
        assert!(enabled, "{table} must ENABLE ROW LEVEL SECURITY");
        assert!(forced, "{table} must FORCE ROW LEVEL SECURITY");

        let policies: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_policies WHERE schemaname = 'public' AND tablename = $1",
        )
        .bind(table)
        .fetch_one(&pool)
        .await?;
        assert!(
            policies >= 1,
            "{table} must carry a tenant isolation policy"
        );
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn share_links_resolve_only_while_active_and_inside_one_tenant() -> anyhow::Result<()> {
    let pool = pool().await?;
    let tenant_a = TenantId(create_org(&pool, "Org Share A").await?);
    let tenant_b = TenantId(create_org(&pool, "Org Share B").await?);
    let shop_a = shops::create_shop(
        &pool,
        tenant_a,
        &shops::NewShop {
            platform: "shoptet".to_string(),
            external_id: format!("shop-share-{}", uuid::Uuid::new_v4()),
            time_zone: "Europe/Prague".to_string(),
            currency: "CZK".to_string(),
        },
    )
    .await?;
    let sponsor_a: i64 = sqlx::query_scalar(
        "INSERT INTO sponsors (tenant_id, shop_id, name, advertiser_name, payer_name) \
         VALUES ($1, $2, 'Share Beta', 'Share Beta s.r.o.', 'Share Beta s.r.o.') RETURNING id",
    )
    .bind(tenant_a.as_i64())
    .bind(shop_a)
    .fetch_one(&pool)
    .await?;

    let token = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let token_hash = sc_db::repos::sponsors::hash_share_token(&token);
    let date_from = chrono::NaiveDate::from_ymd_opt(2026, 1, 1).expect("valid date");
    let date_to = chrono::NaiveDate::from_ymd_opt(2026, 1, 31).expect("valid date");
    let link = sc_db::repos::sponsors::create_share_link(
        &pool,
        tenant_a,
        &sc_db::repos::sponsors::NewShareLink {
            shop_id: shop_a,
            sponsor_id: sponsor_a,
            campaign_id: None,
            token_hash: token_hash.clone(),
            date_from,
            date_to,
            expires_at: Utc::now() + chrono::Duration::days(30),
            created_by: "owner@example.eu".to_string(),
        },
    )
    .await?;

    let resolved = sc_db::repos::sponsors::resolve_share_link(&pool, &token_hash)
        .await?
        .expect("an active token resolves");
    assert_eq!(resolved.tenant_id, tenant_a.as_i64());
    assert_eq!(resolved.sponsor_id, sponsor_a);
    assert_eq!((resolved.date_from, resolved.date_to), (date_from, date_to));

    assert!(
        sc_db::repos::sponsors::list_share_links(&pool, tenant_b, sponsor_a)
            .await?
            .is_empty(),
        "share links are tenant scoped"
    );

    // The opaque token is the only credential, so resolution must also work under non-superuser RLS.
    grant_rls_tester(&pool).await?;
    sqlx::query("GRANT EXECUTE ON FUNCTION sc_resolve_share_link(BYTEA) TO sc_rls_tester")
        .execute(&pool)
        .await?;
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL ROLE sc_rls_tester")
        .execute(&mut *tx)
        .await?;
    let opaque: Option<sc_db::repos::sponsors::ResolvedShareLink> = sqlx::query_as(
        "SELECT id, tenant_id, shop_id, sponsor_id, campaign_id, date_from, date_to \
         FROM sc_resolve_share_link($1)",
    )
    .bind(&token_hash)
    .fetch_optional(&mut *tx)
    .await?;
    assert_eq!(
        opaque.map(|row| row.campaign_id),
        Some(None),
        "a share token resolves for an anonymous reader"
    );
    tx.rollback().await?;

    assert!(
        sc_db::repos::sponsors::revoke_share_link(&pool, tenant_a, link).await?,
        "revocation reports the link it revoked"
    );
    assert!(
        sc_db::repos::sponsors::resolve_share_link(&pool, &token_hash)
            .await?
            .is_none(),
        "a revoked token must not resolve"
    );
    assert!(
        sc_db::repos::sponsors::revoke_share_link(&pool, tenant_a, link).await?,
        "revocation is idempotent"
    );

    let expired_token = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let expired_hash = sc_db::repos::sponsors::hash_share_token(&expired_token);
    let expired = sc_db::repos::sponsors::create_share_link(
        &pool,
        tenant_a,
        &sc_db::repos::sponsors::NewShareLink {
            shop_id: shop_a,
            sponsor_id: sponsor_a,
            campaign_id: None,
            token_hash: expired_hash.clone(),
            date_from,
            date_to,
            expires_at: Utc::now() + chrono::Duration::days(1),
            created_by: "owner@example.eu".to_string(),
        },
    )
    .await?;
    sqlx::query("UPDATE share_links SET expires_at = NOW() - INTERVAL '1 hour' WHERE id = $1")
        .bind(expired)
        .execute(&pool)
        .await?;
    assert!(
        sc_db::repos::sponsors::resolve_share_link(&pool, &expired_hash)
            .await?
            .is_none(),
        "an expired token must not resolve"
    );

    Ok(())
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn ivt_allowlists_and_sivt_runs_are_isolated_between_tenants() -> anyhow::Result<()> {
    let pool = pool().await?;
    grant_rls_tester(&pool).await?;

    let tenant_a = TenantId(create_org(&pool, "Org IVT A").await?);
    let tenant_b = TenantId(create_org(&pool, "Org IVT B").await?);

    let shop_a = shops::create_shop(
        &pool,
        tenant_a,
        &shops::NewShop {
            platform: "shoptet".to_string(),
            external_id: format!("shop-ivt-a-{}", uuid::Uuid::new_v4()),
            time_zone: "Europe/Prague".to_string(),
            currency: "CZK".to_string(),
        },
    )
    .await?;
    let shop_b = shops::create_shop(
        &pool,
        tenant_b,
        &shops::NewShop {
            platform: "shoptet".to_string(),
            external_id: format!("shop-ivt-b-{}", uuid::Uuid::new_v4()),
            time_zone: "Europe/Prague".to_string(),
            currency: "CZK".to_string(),
        },
    )
    .await?;

    let key = [11u8; 32];
    let digest = sc_db::repos::traffic_quality::hash_ip_entry(&key, "203.0.113.42")?;
    let entry_id = sc_db::repos::traffic_quality::insert_allowlist_entry(
        &pool,
        tenant_a,
        shop_a,
        sc_db::repos::traffic_quality::ENTRY_KIND_IP_HASH,
        &digest,
        "office",
        "owner",
    )
    .await?;

    let day = chrono::NaiveDate::from_ymd_opt(2026, 12, 14).expect("date");
    assert!(
        sc_db::repos::traffic_quality::record_sivt_run_complete(
            &pool, tenant_a, shop_a, day, 1_000, 25
        )
        .await?,
        "the first completion for a shop-day is recorded"
    );
    assert!(
        !sc_db::repos::traffic_quality::record_sivt_run_complete(
            &pool, tenant_a, shop_a, day, 9_999, 9_999
        )
        .await?,
        "a re-run never rewrites the first completion"
    );

    assert_eq!(
        sc_db::repos::traffic_quality::list_allowlist_entries(&pool, tenant_a, shop_a)
            .await?
            .len(),
        1
    );
    assert!(
        sc_db::repos::traffic_quality::is_sivt_complete_for_day(&pool, tenant_a, shop_a, day)
            .await?
    );
    let run = sc_db::repos::traffic_quality::get_sivt_run(&pool, tenant_a, shop_a, day)
        .await?
        .expect("the run row exists");
    assert_eq!(run.events_scored, 1_000, "the first counters are kept");

    assert!(
        sc_db::repos::traffic_quality::list_allowlist_entries(&pool, tenant_b, shop_b)
            .await?
            .is_empty(),
        "tenant B sees no tenant A allow-list entry"
    );
    assert!(
        !sc_db::repos::traffic_quality::is_sivt_complete_for_day(&pool, tenant_b, shop_b, day)
            .await?,
        "tenant B never inherits tenant A's completion"
    );
    assert!(
        !sc_db::repos::traffic_quality::is_sivt_complete_for_day(&pool, tenant_b, shop_a, day)
            .await?,
        "one tenant cannot probe another tenant's shop-day"
    );
    assert!(
        !sc_db::repos::traffic_quality::delete_allowlist_entry(&pool, tenant_b, shop_b, entry_id)
            .await?,
        "a foreign entry id is not deletable"
    );
    // The raw address must appear nowhere in the row, and the store keeps only the digest.
    let stored: String = sqlx::query_scalar("SELECT entry_hash FROM ivt_allowlists WHERE id = $1")
        .bind(entry_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(stored, digest);
    assert!(!stored.contains("203.0.113.42"));

    assert!(
        sc_db::repos::traffic_quality::delete_allowlist_entry(&pool, tenant_a, shop_a, entry_id)
            .await?,
        "the owner removes its own entry"
    );

    assert_eq!(
        visible_as(
            &pool,
            tenant_b.as_i64(),
            "SELECT COUNT(*) FROM ivt_allowlists"
        )
        .await?,
        0
    );
    assert_eq!(
        visible_as(&pool, tenant_b.as_i64(), "SELECT COUNT(*) FROM sivt_runs").await?,
        0
    );

    Ok(())
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn invoices_are_immutable_and_isolated_between_tenants_and_sponsors() -> anyhow::Result<()> {
    let pool = pool().await?;
    grant_rls_tester(&pool).await?;

    let tenant_a = TenantId(create_org(&pool, "Org Inv A").await?);
    let tenant_b = TenantId(create_org(&pool, "Org Inv B").await?);

    let shop_a = shops::create_shop(
        &pool,
        tenant_a,
        &shops::NewShop {
            platform: "shoptet".to_string(),
            external_id: format!("shop-inv-a-{}", uuid::Uuid::new_v4()),
            time_zone: "Europe/Prague".to_string(),
            currency: "CZK".to_string(),
        },
    )
    .await?;
    let shop_b = shops::create_shop(
        &pool,
        tenant_b,
        &shops::NewShop {
            platform: "shoptet".to_string(),
            external_id: format!("shop-inv-b-{}", uuid::Uuid::new_v4()),
            time_zone: "Europe/Prague".to_string(),
            currency: "CZK".to_string(),
        },
    )
    .await?;

    let mut tx = sc_db::begin_tenant_tx(&pool, tenant_a).await?;
    let sponsor_one: i64 = sqlx::query_scalar(
        "INSERT INTO sponsors (tenant_id, shop_id, name, advertiser_name, payer_name) \
         VALUES ($1, $2, 'One', 'One s.r.o.', 'One s.r.o.') RETURNING id",
    )
    .bind(tenant_a.as_i64())
    .bind(shop_a)
    .fetch_one(&mut *tx)
    .await?;
    let sponsor_two: i64 = sqlx::query_scalar(
        "INSERT INTO sponsors (tenant_id, shop_id, name, advertiser_name, payer_name) \
         VALUES ($1, $2, 'Two', 'Two s.r.o.', 'Two s.r.o.') RETURNING id",
    )
    .bind(tenant_a.as_i64())
    .bind(shop_a)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;

    let start = chrono::NaiveDate::from_ymd_opt(2026, 11, 1).expect("date");
    let end = chrono::NaiveDate::from_ymd_opt(2026, 11, 30).expect("date");

    let invoice_id = sc_db::repos::invoices::create_invoice(
        &pool,
        tenant_a,
        &sc_db::repos::invoices::NewInvoice {
            shop_id: shop_a,
            sponsor_id: sponsor_one,
            invoice_number: sc_db::repos::invoices::invoice_number(shop_a, sponsor_one, start, end),
            period_start: start,
            period_end: end,
            subtotal_minor: 900,
            credits_minor: 450,
            total_minor: 450,
            currency: "CZK".to_string(),
            lines: vec![sc_db::repos::invoices::NewInvoiceLine {
                line_kind: "credit".to_string(),
                reference_id: "late-ivt:test".to_string(),
                description: "late SIVT".to_string(),
                amount_minor: 450,
                currency: "CZK".to_string(),
                campaign_id: None,
                billing_day: None,
            }],
        },
    )
    .await?
    .expect("the first generation writes the invoice");

    let duplicate = sc_db::repos::invoices::create_invoice(
        &pool,
        tenant_a,
        &sc_db::repos::invoices::NewInvoice {
            shop_id: shop_a,
            sponsor_id: sponsor_one,
            invoice_number: sc_db::repos::invoices::invoice_number(shop_a, sponsor_one, start, end),
            period_start: start,
            period_end: end,
            subtotal_minor: 9_999,
            credits_minor: 0,
            total_minor: 9_999,
            currency: "CZK".to_string(),
            lines: Vec::new(),
        },
    )
    .await?;
    assert!(
        duplicate.is_none(),
        "re-generating a period is a no-op, never a second charge"
    );

    let stored =
        sc_db::repos::invoices::get_invoice(&pool, tenant_a, invoice_id, Some(sponsor_one))
            .await?
            .expect("the sponsor reads its own invoice");
    assert_eq!(stored.subtotal_minor, 900, "the first invoice is immutable");
    assert_eq!(stored.total_minor, 450);
    assert_eq!(stored.credits_minor, 450);

    assert!(
        sc_db::repos::invoices::get_invoice(&pool, tenant_a, invoice_id, Some(sponsor_two))
            .await?
            .is_none(),
        "sponsor B never sees sponsor A's invoice"
    );
    assert!(
        sc_db::repos::invoices::get_invoice(&pool, tenant_b, invoice_id, None)
            .await?
            .is_none(),
        "another tenant never sees the invoice even without a sponsor filter"
    );
    assert_eq!(
        sc_db::repos::invoices::list_invoices(&pool, tenant_a, shop_a, Some(sponsor_two))
            .await?
            .len(),
        0
    );
    assert_eq!(
        sc_db::repos::invoices::list_invoices(&pool, tenant_a, shop_a, Some(sponsor_one))
            .await?
            .len(),
        1
    );
    assert!(
        sc_db::repos::invoices::list_invoice_lines(&pool, tenant_b, invoice_id)
            .await?
            .is_empty(),
        "invoice lines inherit the invoice's isolation"
    );

    let closure = sc_db::repos::invoices::record_billing_day_closure(
        &pool,
        tenant_a,
        shop_a,
        sponsor_one,
        chrono::NaiveDate::from_ymd_opt(2026, 11, 30).expect("date"),
        "closing",
        "frozen",
        "freeze_snapshot",
    )
    .await?;
    assert!(closure > 0);
    assert_eq!(
        visible_as(&pool, tenant_b.as_i64(), "SELECT COUNT(*) FROM invoices").await?,
        0
    );
    assert_eq!(
        visible_as(
            &pool,
            tenant_b.as_i64(),
            "SELECT COUNT(*) FROM invoice_lines"
        )
        .await?,
        0
    );
    assert_eq!(
        visible_as(
            &pool,
            tenant_b.as_i64(),
            "SELECT COUNT(*) FROM billing_day_closures"
        )
        .await?,
        0
    );
    let _ = shop_b;

    Ok(())
}

#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn merchant_subscriptions_are_rls_isolated_and_resolve_signed_webhook_targets(
) -> anyhow::Result<()> {
    let pool = pool().await?;
    grant_rls_tester(&pool).await?;
    let tenant_a = TenantId(create_org(&pool, "Org Subscription A").await?);
    let tenant_b = TenantId(create_org(&pool, "Org Subscription B").await?);
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let customer = format!("cus_{suffix}");
    let external_subscription = format!("sub_{suffix}");
    let input = subscriptions::MerchantSubscriptionInput {
        provider: "stripe".to_string(),
        external_customer_id: Some(customer.clone()),
        external_subscription_id: Some(external_subscription.clone()),
        plan_code: "pro".to_string(),
        status: "trialing".to_string(),
        current_period_end: Some(Utc::now() + chrono::Duration::days(30)),
    };
    let inserted = subscriptions::upsert_subscription(&pool, tenant_a, &input).await?;
    assert_eq!(inserted.tenant_id, tenant_a.as_i64());
    assert_eq!(inserted.status, "trialing");

    let updated = subscriptions::upsert_subscription(
        &pool,
        tenant_a,
        &subscriptions::MerchantSubscriptionInput {
            status: "active".to_string(),
            ..input.clone()
        },
    )
    .await?;
    assert_eq!(updated.id, inserted.id, "retries upsert the same row");
    assert_eq!(updated.status, "active");
    assert_eq!(
        subscriptions::list_subscriptions(&pool, tenant_a)
            .await?
            .len(),
        1
    );
    assert!(subscriptions::get_subscription(&pool, tenant_b, "stripe")
        .await?
        .is_none());
    assert!(subscriptions::list_subscriptions(&pool, tenant_b)
        .await?
        .is_empty());
    assert_eq!(
        visible_as(
            &pool,
            tenant_a.as_i64(),
            "SELECT COUNT(*) FROM merchant_subscriptions"
        )
        .await?,
        1
    );
    assert_eq!(
        visible_as(
            &pool,
            tenant_b.as_i64(),
            "SELECT COUNT(*) FROM merchant_subscriptions"
        )
        .await?,
        0
    );

    let (enabled, forced): (bool, bool) = sqlx::query_as(
        "SELECT relrowsecurity, relforcerowsecurity FROM pg_class
         WHERE relname = 'merchant_subscriptions' AND relkind = 'r'
           AND relnamespace = 'public'::regnamespace",
    )
    .fetch_one(&pool)
    .await?;
    assert!(enabled);
    assert!(forced);

    let resolved =
        subscriptions::lookup_by_external_ids(&pool, Some(&customer), Some(&external_subscription))
            .await?
            .expect("external ids resolve the subscription");
    assert_eq!(resolved.tenant_id, tenant_a.as_i64());
    assert!(
        subscriptions::lookup_by_external_ids(&pool, Some(&customer), Some("sub_wrong"))
            .await?
            .is_none()
    );

    sqlx::query(
        "GRANT EXECUTE ON FUNCTION sc_resolve_stripe_subscription(TEXT, TEXT) TO sc_rls_tester",
    )
    .execute(&pool)
    .await?;
    let mut resolve_tx = pool.begin().await?;
    sqlx::query("SET LOCAL ROLE sc_rls_tester")
        .execute(&mut *resolve_tx)
        .await?;
    let opaque: Option<(i64, String)> =
        sqlx::query_as("SELECT tenant_id, provider FROM sc_resolve_stripe_subscription($1, $2)")
            .bind(&customer)
            .bind(&external_subscription)
            .fetch_optional(&mut *resolve_tx)
            .await?;
    assert_eq!(opaque, Some((tenant_a.as_i64(), "stripe".to_string())));
    resolve_tx.rollback().await?;

    let mut write_tx = pool.begin().await?;
    sqlx::query("SET LOCAL ROLE sc_rls_tester")
        .execute(&mut *write_tx)
        .await?;
    sqlx::query("SELECT set_config('app.tenant_id', $1, true)")
        .bind(tenant_b.as_i64().to_string())
        .execute(&mut *write_tx)
        .await?;
    let cross_tenant_write = sqlx::query(
        "INSERT INTO merchant_subscriptions (tenant_id, provider, plan_code, status)
         VALUES ($1, 'stripe', 'pro', 'active')",
    )
    .bind(tenant_a.as_i64())
    .execute(&mut *write_tx)
    .await;
    assert!(
        cross_tenant_write.is_err(),
        "tenant B must not insert a row owned by tenant A"
    );
    write_tx.rollback().await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// P0-01: production role separation (migration/owner vs runtime).
// ---------------------------------------------------------------------------

/// Advisory lock key for serializing role provisioning across parallel tests.
/// Shares the same key as `RLS_GRANT_LOCK` because both run GRANTs on the same
/// `pg_class` rows; different keys would allow concurrent GRANTs to collide with
/// "tuple concurrently updated".
const ROLE_PROVISION_LOCK: i64 = RLS_GRANT_LOCK;

const SC_APP_PASSWORD: &str = "sc-app-test-password";

/// Provisions the production role shape: `sc_owner` (BYPASSRLS, owns schema objects,
/// runs migrations) and `sc_app` (NOBYPASSRLS, runtime only). Applies the same grants
/// as migration `0020_role_separation.sql` so the test is independent of whether the
/// roles existed when migrations last ran.
async fn provision_p0_01_roles(admin: &sqlx::PgPool) -> anyhow::Result<()> {
    let mut tx = admin.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(ROLE_PROVISION_LOCK)
        .execute(&mut *tx)
        .await?;

    sqlx::query(
        "DO $$ BEGIN
            CREATE ROLE sc_owner LOGIN NOSUPERUSER BYPASSRLS NOCREATEDB NOCREATEROLE
                PASSWORD 'sc-owner-test-password';
        EXCEPTION WHEN duplicate_object THEN
            ALTER ROLE sc_owner WITH LOGIN NOSUPERUSER BYPASSRLS NOCREATEDB NOCREATEROLE
                PASSWORD 'sc-owner-test-password';
        END $$",
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "DO $$ BEGIN
            CREATE ROLE sc_app LOGIN NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE
                PASSWORD 'sc-app-test-password';
        EXCEPTION WHEN duplicate_object THEN
            ALTER ROLE sc_app WITH LOGIN NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE
                PASSWORD 'sc-app-test-password';
        END $$",
    )
    .execute(&mut *tx)
    .await?;

    // Mirror the grants from 0020_role_separation.sql.
    sqlx::query("GRANT USAGE ON SCHEMA public TO sc_app")
        .execute(&mut *tx)
        .await?;
    sqlx::query("GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO sc_app")
        .execute(&mut *tx)
        .await?;
    sqlx::query("GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA public TO sc_app")
        .execute(&mut *tx)
        .await?;
    sqlx::query("REVOKE CREATE ON SCHEMA public FROM sc_app")
        .execute(&mut *tx)
        .await?;

    for function_sql in [
        "GRANT EXECUTE ON FUNCTION sc_resolve_session(BYTEA) TO sc_app",
        "GRANT EXECUTE ON FUNCTION sc_lookup_login(TEXT) TO sc_app",
        "GRANT EXECUTE ON FUNCTION sc_resolve_api_key(BYTEA) TO sc_app",
        "GRANT EXECUTE ON FUNCTION sc_resolve_share_link(BYTEA) TO sc_app",
        "GRANT EXECUTE ON FUNCTION sc_resolve_stripe_subscription(TEXT, TEXT) TO sc_app",
        "GRANT EXECUTE ON FUNCTION sc_resolve_shop_webhook_target(TEXT, TEXT) TO sc_app",
        "GRANT EXECUTE ON FUNCTION sc_resolve_web_embed_order_target(BIGINT) TO sc_app",
        "GRANT EXECUTE ON FUNCTION sc_claim_outbox_rows(INTERVAL, INTERVAL, INTEGER) TO sc_app",
        "GRANT EXECUTE ON FUNCTION sc_mark_outbox_published(UUID) TO sc_app",
        "GRANT EXECUTE ON FUNCTION sc_absorb_catalog_dirty(BIGINT, BIGINT) TO sc_app",
        "GRANT EXECUTE ON FUNCTION sc_due_catalog_feeds(INTERVAL, INTEGER) TO sc_app",
        "GRANT EXECUTE ON FUNCTION sc_pacing_targets() TO sc_app",
        "GRANT EXECUTE ON FUNCTION sc_billing_close_targets() TO sc_app",
        "GRANT EXECUTE ON FUNCTION sc_pending_orders_for_attribution(INTEGER) TO sc_app",
        "GRANT EXECUTE ON FUNCTION sc_due_scheduled_reports(INTEGER) TO sc_app",
        "GRANT EXECUTE ON FUNCTION sc_sivt_shops() TO sc_app",
        "GRANT EXECUTE ON FUNCTION sc_autopilot_targets() TO sc_app",
    ] {
        sqlx::query(function_sql).execute(&mut *tx).await?;
    }

    tx.commit().await?;
    Ok(())
}

/// Builds a connection pool authenticated as `sc_app` (the production runtime role),
/// derived from the admin `DATABASE_URL` so host/port/database stay in sync with CI.
async fn sc_app_pool(admin_url: &str) -> anyhow::Result<sqlx::PgPool> {
    let options = PgConnectOptions::from_str(admin_url)?
        .username("sc_app")
        .password(SC_APP_PASSWORD);
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .acquire_timeout(std::time::Duration::from_secs(10))
        .connect_with(options)
        .await?;
    Ok(pool)
}

/// P0-01 verification matrix, all executed through a connection authenticated as the
/// runtime `sc_app` role (NOBYPASSRLS), never as the migration/owner role:
///
/// 1. Role attributes: `sc_owner` holds BYPASSRLS; `sc_app` does not.
/// 2. Active membership resolves its session via `sc_resolve_session`.
/// 3. Revoked membership resolves no session.
/// 4. A background outbox poll finds an eligible row via `sc_claim_outbox_rows`.
/// 5. Tenant A cannot see tenant B in a tenant transaction.
/// 6. The runtime role cannot alter tables or functions.
#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn p0_01_runtime_role_resolves_sessions_claims_outbox_and_cannot_bypass_rls(
) -> anyhow::Result<()> {
    let admin_url = std::env::var("DATABASE_URL")?;
    let admin_pool = sc_db::connect(&admin_url, 4).await?;
    sc_db::run_migrations(&admin_pool).await?;
    provision_p0_01_roles(&admin_pool).await?;

    // --- Matrix row 1: role attributes match the production design. ---
    let (owner_bypass, app_bypass): (bool, bool) = sqlx::query_as(
        "SELECT
            (SELECT rolbypassrls FROM pg_roles WHERE rolname = 'sc_owner'),
            (SELECT rolbypassrls FROM pg_roles WHERE rolname = 'sc_app')",
    )
    .fetch_one(&admin_pool)
    .await?;
    assert!(owner_bypass, "sc_owner must hold BYPASSRLS so SECURITY DEFINER functions owned by it resolve rows under FORCE RLS");
    assert!(!app_bypass, "sc_app must be NOBYPASSRLS");

    let (owner_super, app_super): (bool, bool) = sqlx::query_as(
        "SELECT
            (SELECT rolsuper FROM pg_roles WHERE rolname = 'sc_owner'),
            (SELECT rolsuper FROM pg_roles WHERE rolname = 'sc_app')",
    )
    .fetch_one(&admin_pool)
    .await?;
    assert!(!owner_super, "sc_owner must not be a superuser");
    assert!(!app_super, "sc_app must not be a superuser");

    // --- Seed data as the admin (migration) connection. ---
    let tenant_a = TenantId(create_org(&admin_pool, "Org P001 A").await?);
    let tenant_b = TenantId(create_org(&admin_pool, "Org P001 B").await?);
    let user_a = create_user(&admin_pool).await?;
    let session_hash = format!("p001-session-{}", uuid::Uuid::new_v4()).into_bytes();

    let mut seed_tx = sc_db::begin_tenant_tx(&admin_pool, tenant_a).await?;
    sqlx::query("INSERT INTO memberships (tenant_id, user_id, role) VALUES ($1, $2, 'owner')")
        .bind(tenant_a.as_i64())
        .bind(user_a)
        .execute(&mut *seed_tx)
        .await?;
    seed_tx.commit().await?;

    sc_db::repos::auth::create_session(
        &admin_pool,
        tenant_a,
        user_a,
        &session_hash,
        Utc::now() + chrono::Duration::hours(1),
    )
    .await?;

    let shop_a = shops::create_shop(
        &admin_pool,
        tenant_a,
        &shops::NewShop {
            platform: "shoptet".to_string(),
            external_id: format!("shop-p001-{}", uuid::Uuid::new_v4()),
            time_zone: "Europe/Prague".to_string(),
            currency: "CZK".to_string(),
        },
    )
    .await?;

    // Enqueue an outbox row old enough to be claimable (created_at is NOW(), so we
    // backdate it past the debounce window the claim call will use).
    let outbox_id = uuid::Uuid::now_v7();
    let mut outbox_tx = sc_db::begin_tenant_tx(&admin_pool, tenant_a).await?;
    sqlx::query(
        "INSERT INTO outbox (id, tenant_id, topic, idempotency_key, payload, created_at)
         VALUES ($1, $2, 'publishes.v1.requested', $3, $4, NOW() - INTERVAL '120 seconds')",
    )
    .bind(outbox_id)
    .bind(tenant_a.as_i64())
    .bind(format!("p001:{}", uuid::Uuid::new_v4()))
    .bind(json!({ "shop_id": shop_a }))
    .execute(&mut *outbox_tx)
    .await?;
    outbox_tx.commit().await?;

    // Every assertion below runs through the sc_app connection pool.
    let app_pool = sc_app_pool(&admin_url).await?;

    // Verify we are actually connected as sc_app, not the admin role.
    let current_user: String = sqlx::query_scalar("SELECT current_user")
        .fetch_one(&app_pool)
        .await?;
    assert_eq!(
        current_user, "sc_app",
        "runtime pool must authenticate as sc_app"
    );

    // --- Matrix row 2: active membership resolves its session. ---
    let resolved = sc_db::repos::auth::resolve_session(&app_pool, &session_hash).await?;
    let resolved = resolved.expect("active session must resolve via sc_resolve_session as sc_app");
    assert_eq!(resolved.tenant_id, tenant_a.as_i64());
    assert_eq!(resolved.user_id, user_a);
    assert_eq!(resolved.role, "owner");

    // --- Matrix row 3: revoked membership resolves no session. ---
    let mut revoke_tx = sc_db::begin_tenant_tx(&admin_pool, tenant_a).await?;
    sqlx::query("DELETE FROM memberships WHERE tenant_id = $1 AND user_id = $2")
        .bind(tenant_a.as_i64())
        .bind(user_a)
        .execute(&mut *revoke_tx)
        .await?;
    revoke_tx.commit().await?;

    assert!(
        sc_db::repos::auth::resolve_session(&app_pool, &session_hash)
            .await?
            .is_none(),
        "revoked membership must resolve no session even through the definer function"
    );

    // --- Matrix row 4: a background outbox poll finds an eligible row. ---
    let mut claim_tx = app_pool.begin().await?;
    let claimed = sc_db::repos::outbox::claim_due_rows(
        &mut claim_tx,
        std::time::Duration::from_secs(30),
        std::time::Duration::from_secs(30),
        10,
    )
    .await?;
    assert!(
        claimed.iter().any(|row| row.id == outbox_id),
        "sc_claim_outbox_rows must return the eligible row when called as sc_app"
    );
    claim_tx.rollback().await?;

    // --- Matrix row 5: tenant A cannot see tenant B in a tenant transaction. ---
    // Seed a shop for tenant B, then read shops as sc_app scoped to tenant A.
    let shop_b = shops::create_shop(
        &admin_pool,
        tenant_b,
        &shops::NewShop {
            platform: "shoptet".to_string(),
            external_id: format!("shop-p001-b-{}", uuid::Uuid::new_v4()),
            time_zone: "Europe/Prague".to_string(),
            currency: "CZK".to_string(),
        },
    )
    .await?;
    let _ = shop_b;

    let mut tenant_a_tx = sc_db::begin_tenant_tx(&app_pool, tenant_a).await?;
    let visible_to_a: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM shops")
        .fetch_one(&mut *tenant_a_tx)
        .await?;
    tenant_a_tx.rollback().await?;
    assert_eq!(
        visible_to_a, 1,
        "tenant A sees exactly its own shop through the sc_app runtime role"
    );

    let mut tenant_b_tx = sc_db::begin_tenant_tx(&app_pool, tenant_b).await?;
    let visible_to_b: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM shops")
        .fetch_one(&mut *tenant_b_tx)
        .await?;
    tenant_b_tx.rollback().await?;
    assert_eq!(
        visible_to_b, 1,
        "tenant B sees exactly its own shop through the sc_app runtime role"
    );

    // Cross-tenant direct read with no tenant context: FORCE RLS hides everything.
    let no_context_visible: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM shops")
        .fetch_one(&app_pool)
        .await?;
    assert_eq!(
        no_context_visible, 0,
        "sc_app with no app.tenant_id set must see zero tenant rows (FORCE RLS)"
    );

    // Tenant A transaction must not see tenant B's shop even with an explicit
    // cross-tenant WHERE clause: RLS is the containment, not the filter.
    let mut cross_tx = sc_db::begin_tenant_tx(&app_pool, tenant_a).await?;
    let cross_visible: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM shops WHERE tenant_id = $1")
        .bind(tenant_b.as_i64())
        .fetch_one(&mut *cross_tx)
        .await?;
    cross_tx.rollback().await?;
    assert_eq!(
        cross_visible, 0,
        "tenant A cannot read tenant B's rows even with an explicit cross-tenant filter"
    );

    // --- Matrix row 6: the runtime role cannot alter tables or functions. ---
    let alter_table = sqlx::query("ALTER TABLE shops ADD COLUMN p001_evil TEXT")
        .execute(&app_pool)
        .await;
    assert!(
        alter_table.is_err(),
        "sc_app must not be able to ALTER TABLE (owns no schema objects)"
    );

    let alter_function = sqlx::query(
        "CREATE OR REPLACE FUNCTION sc_resolve_session(token BYTEA)
         RETURNS TABLE (id UUID, tenant_id BIGINT, user_id BIGINT, expires_at TIMESTAMPTZ, role TEXT, sponsor_id BIGINT)
         LANGUAGE sql SECURITY DEFINER SET search_path = public, pg_temp AS $$
             SELECT s.id, s.tenant_id, s.user_id, s.expires_at, 'owner', NULL
             FROM sessions s WHERE s.expires_at > NOW() LIMIT 1;
         $$",
    )
    .execute(&app_pool)
    .await;
    assert!(
        alter_function.is_err(),
        "sc_app must not be able to replace a SECURITY DEFINER function"
    );

    let create_table = sqlx::query("CREATE TABLE p001_evil (id INT)")
        .execute(&app_pool)
        .await;
    assert!(
        create_table.is_err(),
        "sc_app must not hold CREATE on schema public"
    );

    let drop_table = sqlx::query("DROP TABLE shops").execute(&app_pool).await;
    assert!(
        drop_table.is_err(),
        "sc_app must not be able to DROP tables it does not own"
    );

    Ok(())
}

/// Verifies that a SECURITY DEFINER function owned by a NOBYPASSRLS non-superuser role
/// cannot resolve rows under FORCE RLS — the exact failure mode P0-01 fixes by moving
/// ownership to `sc_owner` (BYPASSRLS). This is the negative control for the matrix above.
#[tokio::test]
#[ignore = "requires live Postgres with DATABASE_URL set"]
async fn p0_01_negative_control_no_bypass_owner_resolves_zero_rows() -> anyhow::Result<()> {
    let admin_url = std::env::var("DATABASE_URL")?;
    let admin_pool = sc_db::connect(&admin_url, 4).await?;
    sc_db::run_migrations(&admin_pool).await?;
    provision_p0_01_roles(&admin_pool).await?;

    // A NOBYPASSRLS non-superuser role that owns a definer function: the pre-P0-01 shape
    // where sc_app both owned and ran everything.
    let mut tx = admin_pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(ROLE_PROVISION_LOCK)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "DO $$ BEGIN
            CREATE ROLE sc_no_bypass_owner NOLOGIN NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE;
        EXCEPTION WHEN duplicate_object THEN NULL;
        END $$",
    )
    .execute(&mut *tx)
    .await?;
    // The probe function must be owned by sc_no_bypass_owner, so it needs CREATE on
    // the schema to create it and SELECT on the tables it queries. This mirrors the
    // pre-P0-01 shape where sc_app owned the schema objects it also ran as.
    sqlx::query("GRANT USAGE, CREATE ON SCHEMA public TO sc_no_bypass_owner")
        .execute(&mut *tx)
        .await?;
    sqlx::query("GRANT SELECT ON ALL TABLES IN SCHEMA public TO sc_no_bypass_owner")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    let tenant = TenantId(create_org(&admin_pool, "Org P001 Neg").await?);
    let user = create_user(&admin_pool).await?;
    let session_hash = format!("p001-neg-{}", uuid::Uuid::new_v4()).into_bytes();

    let mut seed_tx = sc_db::begin_tenant_tx(&admin_pool, tenant).await?;
    sqlx::query("INSERT INTO memberships (tenant_id, user_id, role) VALUES ($1, $2, 'owner')")
        .bind(tenant.as_i64())
        .bind(user)
        .execute(&mut *seed_tx)
        .await?;
    seed_tx.commit().await?;

    sc_db::repos::auth::create_session(
        &admin_pool,
        tenant,
        user,
        &session_hash,
        Utc::now() + chrono::Duration::hours(1),
    )
    .await?;

    // Create a definer function owned by the NOBYPASSRLS role that mirrors
    // sc_resolve_session's lookup. Under FORCE RLS the owner is subject to the policy,
    // and with no app.tenant_id set the policy matches nothing.
    let mut func_tx = admin_pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(ROLE_PROVISION_LOCK)
        .execute(&mut *func_tx)
        .await?;
    sqlx::query("SET LOCAL ROLE sc_no_bypass_owner")
        .execute(&mut *func_tx)
        .await?;
    sqlx::query(
        "CREATE OR REPLACE FUNCTION public.sc_p001_no_bypass_probe(token BYTEA)
         RETURNS TABLE (id UUID, tenant_id BIGINT)
         LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public, pg_temp AS $$
             SELECT s.id, s.tenant_id FROM sessions s
             WHERE s.token_hash = token AND s.expires_at > NOW() LIMIT 1;
         $$",
    )
    .execute(&mut *func_tx)
    .await?;
    func_tx.commit().await?;

    // Grant execute to sc_app so the runtime role can call the probe.
    let mut grant_tx = admin_pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(ROLE_PROVISION_LOCK)
        .execute(&mut *grant_tx)
        .await?;
    sqlx::query("GRANT EXECUTE ON FUNCTION public.sc_p001_no_bypass_probe(BYTEA) TO sc_app")
        .execute(&mut *grant_tx)
        .await?;
    grant_tx.commit().await?;

    let app_pool = sc_app_pool(&admin_url).await?;

    // The probe owned by a NOBYPASSRLS role returns zero rows: FORCE RLS applies to the
    // function owner and no app.tenant_id is set inside the definer context.
    let probe_rows: Vec<(uuid::Uuid, i64)> =
        sqlx::query_as("SELECT id, tenant_id FROM public.sc_p001_no_bypass_probe($1)")
            .bind(&session_hash)
            .fetch_all(&app_pool)
            .await?;
    assert!(
        probe_rows.is_empty(),
        "a SECURITY DEFINER function owned by a NOBYPASSRLS role must see zero rows under FORCE RLS — this is the P0-01 failure mode"
    );

    // The real sc_resolve_session (owned by the migration role, which in CI is the
    // superuser and in production is sc_owner with BYPASSRLS) resolves the same token.
    let resolved = sc_db::repos::auth::resolve_session(&app_pool, &session_hash).await?;
    assert!(
        resolved.is_some(),
        "sc_resolve_session owned by a BYPASSRLS role must resolve the same token"
    );

    // Clean up the probe function.
    let mut cleanup_tx = admin_pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(ROLE_PROVISION_LOCK)
        .execute(&mut *cleanup_tx)
        .await?;
    sqlx::query("DROP FUNCTION IF EXISTS public.sc_p001_no_bypass_probe(BYTEA)")
        .execute(&mut *cleanup_tx)
        .await?;
    cleanup_tx.commit().await?;

    Ok(())
}
