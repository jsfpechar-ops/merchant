//! Publish repository: version allocation, the publish state machine and the outbox request.

use anyhow::Context;
use chrono::Utc;
use sc_core::state_machines::{OutboxEntry, PublishEvent, PublishState, StateTransitionRecord};
use sc_core::TenantId;
use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct PublishRow {
    pub id: i64,
    pub tenant_id: i64,
    pub shop_id: i64,
    pub version: i64,
    pub state: String,
    pub state_version: i64,
}

pub fn parse_publish_state(raw: &str) -> anyhow::Result<PublishState> {
    Ok(match raw {
        "requested" => PublishState::Requested,
        "compiling" => PublishState::Compiling,
        "invalid" => PublishState::Invalid,
        "pushing" => PublishState::Pushing,
        "partially_live" => PublishState::PartiallyLive,
        "live" => PublishState::Live,
        "superseded" => PublishState::Superseded,
        "rolled_back" => PublishState::RolledBack,
        "failed" => PublishState::Failed,
        other => anyhow::bail!("unknown publish state `{other}`"),
    })
}

/// Allocates the next monotonically increasing version for a shop and enqueues the compile
/// request, all inside one tenant transaction so the outbox row cannot be lost.
pub async fn request_publish(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    setup_json: &Value,
    actor: &str,
) -> anyhow::Result<(i64, i64)> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let result = request_publish_in_tx(&mut tx, tenant_id, shop_id, setup_json, actor).await?;
    tx.commit().await.context("commit publish request")?;
    Ok(result)
}

/// [`request_publish`] on a transaction the caller already holds, for workers whose claim
/// transaction must never reach for a second pooled connection.
pub async fn request_publish_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: TenantId,
    shop_id: i64,
    setup_json: &Value,
    actor: &str,
) -> anyhow::Result<(i64, i64)> {
    sqlx::query("SELECT set_config('app.tenant_id', $1, true)")
        .bind(tenant_id.as_i64().to_string())
        .execute(&mut **tx)
        .await
        .context("set app.tenant_id for RLS")?;

    let shop_exists: Option<i64> =
        sqlx::query_scalar("SELECT id FROM shops WHERE tenant_id = $1 AND id = $2 FOR UPDATE")
            .bind(tenant_id.as_i64())
            .bind(shop_id)
            .fetch_optional(&mut **tx)
            .await
            .context("lock shop for publish version allocation")?;
    if shop_exists.is_none() {
        anyhow::bail!("shop {shop_id} not found for tenant {tenant_id}");
    }

    let version: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(version), 0) + 1 FROM publishes WHERE tenant_id = $1 AND shop_id = $2",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .fetch_one(&mut **tx)
    .await
    .context("allocate publish version")?;

    let publish_id: i64 = sqlx::query_scalar(
        "INSERT INTO publishes (tenant_id, shop_id, version, setup_json) \
         VALUES ($1, $2, $3, $4) RETURNING id",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(version)
    .bind(setup_json)
    .fetch_one(&mut **tx)
    .await
    .context("insert publish request")?;

    let now = Utc::now();
    crate::repos::write_state_transition(
        &mut *tx,
        tenant_id,
        &StateTransitionRecord {
            entity_type: "publish".to_string(),
            entity_id: format!("{shop_id}:{version}"),
            from_state: "none".to_string(),
            to_state: PublishState::Requested.as_str().to_string(),
            event: "request".to_string(),
            actor: actor.to_string(),
            reason: None,
            at: now,
        },
    )
    .await?;

    crate::repos::enqueue_outbox(
        &mut *tx,
        tenant_id,
        &OutboxEntry {
            id: Uuid::now_v7(),
            tenant_id: tenant_id.as_i64(),
            topic: "publishes.v1.requested".to_string(),
            idempotency_key: format!("publish:{publish_id}:{version}"),
            payload: serde_json::json!({
                "tenant_id": tenant_id.as_i64(),
                "shop_id": shop_id,
                "publish_id": publish_id,
                "version": version,
            }),
            created_at: now,
        },
    )
    .await?;

    Ok((publish_id, version))
}

/// Stores the compiled setup document on the publish row once the compiler has produced it, so a
/// later rollback can republish the exact bytes that were live instead of a placeholder.
pub async fn save_compiled_setup(
    pool: &PgPool,
    tenant_id: TenantId,
    publish_id: i64,
    setup_json: &Value,
) -> anyhow::Result<()> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let updated =
        sqlx::query("UPDATE publishes SET setup_json = $3 WHERE tenant_id = $1 AND id = $2")
            .bind(tenant_id.as_i64())
            .bind(publish_id)
            .bind(setup_json)
            .execute(&mut *tx)
            .await
            .context("save compiled setup")?
            .rows_affected();
    if updated == 0 {
        anyhow::bail!("publish {publish_id} not found for tenant {tenant_id}");
    }
    tx.commit().await.context("commit compiled setup")?;
    Ok(())
}

/// Rolls a live publish back and enqueues the replacement version in **one** transaction: a rollback
/// can never leave the merchant with `rolled_back` and no live setup, nor a queued publish whose
/// state change was lost (see `docs/RUNTIME-PROTOCOL.md` §5.3).
pub async fn rollback_and_republish(
    pool: &PgPool,
    tenant_id: TenantId,
    publish_id: i64,
    actor: &str,
) -> anyhow::Result<(i64, i64, i64)> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;

    let target: Option<(i64, i64, String, i64)> = sqlx::query_as(
        "SELECT shop_id, version, state, state_version FROM publishes \
         WHERE tenant_id = $1 AND id = $2 FOR UPDATE",
    )
    .bind(tenant_id.as_i64())
    .bind(publish_id)
    .fetch_optional(&mut *tx)
    .await
    .context("lock publish for rollback")?;

    let (shop_id, version, state_text, state_version) =
        target.ok_or_else(|| anyhow::anyhow!("publish {publish_id} not found"))?;

    let from = parse_publish_state(&state_text)?;
    let to = from.transition(PublishEvent::Rollback)?;

    let changed = sqlx::query(
        "UPDATE publishes SET state = $3, state_version = state_version + 1, \
         state_changed_at = NOW() WHERE id = $1 AND tenant_id = $2 AND state_version = $4",
    )
    .bind(publish_id)
    .bind(tenant_id.as_i64())
    .bind(to.as_str())
    .bind(state_version)
    .execute(&mut *tx)
    .await
    .context("update publish state for rollback")?
    .rows_affected();

    if changed == 0 {
        anyhow::bail!("publish {publish_id} was modified concurrently (stale state_version)");
    }

    crate::repos::write_state_transition(
        &mut tx,
        tenant_id,
        &StateTransitionRecord {
            entity_type: "publish".to_string(),
            entity_id: publish_id.to_string(),
            from_state: from.as_str().to_string(),
            to_state: to.as_str().to_string(),
            event: PublishEvent::Rollback.as_str().to_string(),
            actor: actor.to_string(),
            reason: None,
            at: Utc::now(),
        },
    )
    .await?;

    let prior = prior_setup_in_tx(&mut tx, tenant_id, shop_id, version).await?;

    let restored_setup = prior.unwrap_or_else(
        || serde_json::json!({ "schema": 3, "reason": "rollback", "shop_id": shop_id }),
    );

    let (new_publish_id, new_version) =
        request_publish_in_tx(&mut tx, tenant_id, shop_id, &restored_setup, actor).await?;

    tx.commit().await.context("commit rollback and republish")?;

    Ok((shop_id, new_publish_id, new_version))
}

/// The compiled setup a rollback of the publish at `version` restores: the newest live or superseded
/// publish before it. `None` means there is nothing to restore and the rollback falls back to a
/// minimal request.
async fn prior_setup_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: TenantId,
    shop_id: i64,
    version: i64,
) -> anyhow::Result<Option<Value>> {
    sqlx::query_scalar(
        "SELECT setup_json FROM publishes WHERE tenant_id = $1 AND shop_id = $2 AND version < $3 \
         AND state IN ('live', 'superseded') ORDER BY version DESC LIMIT 1",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(version)
    .fetch_optional(&mut **tx)
    .await
    .context("load prior compiled setup for rollback")
}

/// What a rollback of the publish at `version` would put back on the storefront, so the dashboard
/// can refuse a rollback that would revive a banner the merchant has since paused or ended.
pub async fn restorable_setup_for_rollback(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    version: i64,
) -> anyhow::Result<Option<Value>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let prior = prior_setup_in_tx(&mut tx, tenant_id, shop_id, version).await?;
    tx.commit()
        .await
        .context("commit restorable setup lookup")?;
    Ok(prior)
}

pub async fn list_publishes(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
) -> anyhow::Result<Vec<PublishRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let rows = sqlx::query_as::<_, PublishRow>(
        "SELECT id, tenant_id, shop_id, version, state, state_version FROM publishes \
         WHERE tenant_id = $1 AND shop_id = $2 ORDER BY version DESC",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .fetch_all(&mut *tx)
    .await
    .context("list publishes")?;
    tx.commit().await.context("commit list publishes")?;
    Ok(rows)
}

pub async fn transition_publish_state(
    pool: &PgPool,
    tenant_id: TenantId,
    publish_id: i64,
    event: PublishEvent,
    actor: &str,
) -> anyhow::Result<PublishState> {
    transition_publish_state_with_reason(pool, tenant_id, publish_id, event, actor, None).await
}

/// Same transition, recording why it happened (validation failures need the reason on the audit
/// row so a merchant can see which href or fallback blocked the publish).
pub async fn transition_publish_state_with_reason(
    pool: &PgPool,
    tenant_id: TenantId,
    publish_id: i64,
    event: PublishEvent,
    actor: &str,
    reason: Option<&str>,
) -> anyhow::Result<PublishState> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let to = transition_publish_state_in_tx(&mut tx, tenant_id, publish_id, event, actor, reason)
        .await?;
    tx.commit().await.context("commit publish transition")?;
    Ok(to)
}

async fn transition_publish_state_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: TenantId,
    publish_id: i64,
    event: PublishEvent,
    actor: &str,
    reason: Option<&str>,
) -> anyhow::Result<PublishState> {
    let current: Option<(String, i64)> = sqlx::query_as(
        "SELECT state, state_version FROM publishes WHERE tenant_id = $1 AND id = $2 FOR UPDATE",
    )
    .bind(tenant_id.as_i64())
    .bind(publish_id)
    .fetch_optional(&mut **tx)
    .await
    .context("load publish state")?;

    let (state_text, version) =
        current.ok_or_else(|| anyhow::anyhow!("publish {publish_id} not found"))?;
    let from = parse_publish_state(&state_text)?;
    let to = from.transition(event)?;

    let changed = sqlx::query(
        "UPDATE publishes SET state = $3, state_version = state_version + 1, \
         state_changed_at = NOW() WHERE id = $1 AND tenant_id = $2 AND state_version = $4",
    )
    .bind(publish_id)
    .bind(tenant_id.as_i64())
    .bind(to.as_str())
    .bind(version)
    .execute(&mut **tx)
    .await
    .context("update publish state")?
    .rows_affected();

    if changed == 0 {
        anyhow::bail!("publish {publish_id} was modified concurrently (stale state_version)");
    }

    crate::repos::write_state_transition(
        &mut *tx,
        tenant_id,
        &StateTransitionRecord {
            entity_type: "publish".to_string(),
            entity_id: publish_id.to_string(),
            from_state: from.as_str().to_string(),
            to_state: to.as_str().to_string(),
            event: event.as_str().to_string(),
            actor: actor.to_string(),
            reason: reason.map(str::to_string),
            at: Utc::now(),
        },
    )
    .await?;
    Ok(to)
}

pub async fn exhaust_publish_retries(
    pool: &PgPool,
    tenant_id: TenantId,
    publish_id: i64,
    actor: &str,
    reason: Option<&str>,
) -> anyhow::Result<PublishState> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let current: Option<String> = sqlx::query_scalar(
        "SELECT state FROM publishes WHERE tenant_id = $1 AND id = $2 FOR UPDATE",
    )
    .bind(tenant_id.as_i64())
    .bind(publish_id)
    .fetch_optional(&mut *tx)
    .await
    .context("load publish state before retry exhaustion")?;
    let from = parse_publish_state(
        &current.ok_or_else(|| anyhow::anyhow!("publish {publish_id} not found"))?,
    )?;

    if from == PublishState::Failed {
        tx.commit()
            .await
            .context("commit idempotent retry exhaustion")?;
        return Ok(PublishState::Failed);
    }

    let events: &[PublishEvent] = match from {
        PublishState::Requested | PublishState::Compiling | PublishState::PartiallyLive => {
            &[PublishEvent::RetriesExhausted]
        }
        PublishState::Pushing => &[
            PublishEvent::SomeTargetsFailed,
            PublishEvent::RetriesExhausted,
        ],
        _ => anyhow::bail!("cannot exhaust publish retries from `{}`", from.as_str()),
    };
    for event in events {
        transition_publish_state_in_tx(&mut tx, tenant_id, publish_id, *event, actor, reason)
            .await?;
    }
    tx.commit()
        .await
        .context("commit publish retry exhaustion")?;
    Ok(PublishState::Failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_pool() -> anyhow::Result<PgPool> {
        let url = std::env::var("DATABASE_URL")?;
        let pool = crate::connect(&url, 8).await?;
        crate::run_migrations(&pool).await?;
        Ok(pool)
    }

    async fn tenant_with_shop(pool: &PgPool, label: &str) -> anyhow::Result<(TenantId, i64)> {
        let suffix = Uuid::new_v4();
        let org_id: i64 =
            sqlx::query_scalar("INSERT INTO orgs (name, slug) VALUES ($1, $2) RETURNING id")
                .bind(label)
                .bind(format!("{label}-{suffix}"))
                .fetch_one(pool)
                .await
                .context("insert org")?;
        let tenant_id = TenantId(org_id);

        let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
        let shop_id: i64 = sqlx::query_scalar(
            "INSERT INTO shops (tenant_id, platform, external_id) VALUES ($1, 'shoptet', $2) \
             RETURNING id",
        )
        .bind(org_id)
        .bind(format!("shop-{suffix}"))
        .fetch_one(&mut *tx)
        .await
        .context("insert shop")?;
        tx.commit().await.context("commit seeded shop")?;
        Ok((tenant_id, shop_id))
    }

    async fn seed_publish(
        pool: &PgPool,
        tenant_id: TenantId,
        shop_id: i64,
        version: i64,
        state: &str,
        setup_json: &Value,
    ) -> anyhow::Result<i64> {
        let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO publishes (tenant_id, shop_id, version, setup_json, state) \
             VALUES ($1, $2, $3, $4, $5) RETURNING id",
        )
        .bind(tenant_id.as_i64())
        .bind(shop_id)
        .bind(version)
        .bind(setup_json)
        .bind(state)
        .fetch_one(&mut *tx)
        .await
        .context("seed publish")?;
        tx.commit().await.context("commit seeded publish")?;
        Ok(id)
    }

    async fn setup_json_of(
        pool: &PgPool,
        tenant_id: TenantId,
        publish_id: i64,
    ) -> anyhow::Result<Value> {
        let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
        let value: Value =
            sqlx::query_scalar("SELECT setup_json FROM publishes WHERE tenant_id = $1 AND id = $2")
                .bind(tenant_id.as_i64())
                .bind(publish_id)
                .fetch_one(&mut *tx)
                .await
                .context("read setup_json")?;
        tx.commit().await.context("commit read setup_json")?;
        Ok(value)
    }

    #[test]
    fn publish_states_are_an_allow_list() {
        assert_eq!(
            parse_publish_state("rolled_back").ok(),
            Some(PublishState::RolledBack)
        );
        assert!(parse_publish_state("rm -rf").is_err());
        assert!(parse_publish_state("").is_err());
    }

    #[test]
    fn only_a_live_publish_can_be_rolled_back() {
        assert!(PublishState::Live
            .transition(PublishEvent::Rollback)
            .is_ok());
        assert!(PublishState::Compiling
            .transition(PublishEvent::Rollback)
            .is_err());
    }

    #[tokio::test]
    #[ignore = "requires live Postgres with DATABASE_URL set"]
    async fn concurrent_publish_requests_allocate_monotonic_versions() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let (tenant_id, shop_id) = tenant_with_shop(&pool, "publish-race").await?;
        let setup = serde_json::json!({ "schema": 3 });

        let (first, second) = tokio::join!(
            request_publish(&pool, tenant_id, shop_id, &setup, "owner"),
            request_publish(&pool, tenant_id, shop_id, &setup, "owner"),
        );
        let (first_id, first_version) = first.context("first concurrent publish")?;
        let (second_id, second_version) = second.context("second concurrent publish")?;

        assert_ne!(first_id, second_id, "each request owns its own row");
        let mut versions = [first_version, second_version];
        versions.sort_unstable();
        assert_eq!(versions, [1, 2], "the version lock serialises allocation");

        let rows = list_publishes(&pool, tenant_id, shop_id).await?;
        assert_eq!(rows.len(), 2);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires live Postgres with DATABASE_URL set"]
    async fn rollback_republishes_the_prior_setup_in_one_transaction() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let (tenant_id, shop_id) = tenant_with_shop(&pool, "publish-rollback").await?;

        let v1_setup = serde_json::json!({ "schema": 3, "marker": "v1" });
        seed_publish(&pool, tenant_id, shop_id, 1, "live", &v1_setup).await?;
        let v2 = seed_publish(
            &pool,
            tenant_id,
            shop_id,
            2,
            "live",
            &serde_json::json!({ "schema": 3, "marker": "v2" }),
        )
        .await?;

        let (rolled_shop, new_id, new_version) =
            rollback_and_republish(&pool, tenant_id, v2, "user:1:owner").await?;

        assert_eq!(rolled_shop, shop_id);
        assert_eq!(new_version, 3, "rollback enqueues the next version");

        let rows = list_publishes(&pool, tenant_id, shop_id).await?;
        let rolled = rows.iter().find(|row| row.id == v2).expect("v2 row");
        assert_eq!(rolled.state, "rolled_back");
        assert_eq!(rolled.state_version, 2, "one optimistic-locked step");

        let replacement = rows.iter().find(|row| row.id == new_id).expect("v3 row");
        assert_eq!(replacement.version, 3);
        assert_eq!(replacement.state, "requested");
        assert_eq!(
            setup_json_of(&pool, tenant_id, new_id).await?,
            v1_setup,
            "the replacement carries v1's compiled setup"
        );

        let transitions: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM state_transitions WHERE tenant_id = $1 AND entity_type = 'publish' \
             AND entity_id = $2 AND event = 'rollback'",
        )
        .bind(tenant_id.as_i64())
        .bind(v2.to_string())
        .fetch_one(&pool)
        .await
        .context("count rollback transitions")?;
        assert_eq!(transitions, 1);

        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires live Postgres with DATABASE_URL set"]
    async fn rollback_without_a_prior_setup_falls_back_to_a_minimal_request() -> anyhow::Result<()>
    {
        let pool = test_pool().await?;
        let (tenant_id, shop_id) = tenant_with_shop(&pool, "publish-rollback-empty").await?;
        let only = seed_publish(
            &pool,
            tenant_id,
            shop_id,
            1,
            "live",
            &serde_json::json!({ "schema": 3 }),
        )
        .await?;

        let (_, new_id, new_version) =
            rollback_and_republish(&pool, tenant_id, only, "user:1:owner").await?;
        assert_eq!(new_version, 2);
        assert_eq!(
            setup_json_of(&pool, tenant_id, new_id).await?,
            serde_json::json!({ "schema": 3, "reason": "rollback", "shop_id": shop_id })
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires live Postgres with DATABASE_URL set"]
    async fn a_compiled_setup_is_persisted_on_its_publish_row() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let (tenant_id, shop_id) = tenant_with_shop(&pool, "publish-compiled").await?;
        let publish_id = seed_publish(
            &pool,
            tenant_id,
            shop_id,
            1,
            "compiling",
            &serde_json::json!({ "schema": 3 }),
        )
        .await?;

        let compiled = serde_json::json!({ "schema": 3, "placements": [] });
        save_compiled_setup(&pool, tenant_id, publish_id, &compiled).await?;
        assert_eq!(setup_json_of(&pool, tenant_id, publish_id).await?, compiled);

        let missing = save_compiled_setup(&pool, tenant_id, publish_id + 1_000_000, &compiled)
            .await
            .expect_err("an unknown publish must fail loudly");
        assert!(missing.to_string().contains("not found"), "{missing}");

        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires live Postgres with DATABASE_URL set"]
    async fn retry_exhaustion_reaches_failed_through_audited_transitions() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let (tenant_id, shop_id) = tenant_with_shop(&pool, "publish-exhausted").await?;
        let mut pushing_id = 0;
        for (version, initial, expected_state_version) in [
            (1, "requested", 2),
            (2, "compiling", 2),
            (3, "partially_live", 2),
            (4, "pushing", 3),
        ] {
            let publish_id = seed_publish(
                &pool,
                tenant_id,
                shop_id,
                version,
                initial,
                &serde_json::json!({ "schema": 3 }),
            )
            .await?;
            if initial == "pushing" {
                pushing_id = publish_id;
            }
            assert_eq!(
                exhaust_publish_retries(
                    &pool,
                    tenant_id,
                    publish_id,
                    "test",
                    Some("CDN unavailable"),
                )
                .await?,
                PublishState::Failed
            );
            let rows = list_publishes(&pool, tenant_id, shop_id).await?;
            let row = rows
                .iter()
                .find(|row| row.id == publish_id)
                .expect("publish");
            assert_eq!(row.state, "failed");
            assert_eq!(row.state_version, expected_state_version);
        }

        let events: Vec<String> = sqlx::query_scalar(
            "SELECT event FROM state_transitions WHERE tenant_id = $1 \
             AND entity_type = 'publish' AND entity_id = $2 ORDER BY id",
        )
        .bind(tenant_id.as_i64())
        .bind(pushing_id.to_string())
        .fetch_all(&pool)
        .await?;
        assert_eq!(
            events,
            vec![
                "some_targets_failed".to_string(),
                "retries_exhausted".to_string(),
            ]
        );
        assert_eq!(
            exhaust_publish_retries(&pool, tenant_id, pushing_id, "test", None).await?,
            PublishState::Failed
        );
        let rows = list_publishes(&pool, tenant_id, shop_id).await?;
        assert_eq!(
            rows.iter()
                .find(|row| row.id == pushing_id)
                .expect("publish")
                .state_version,
            3
        );
        Ok(())
    }
}
