//! Connector install lifecycle: OAuth token storage, the `ConnectorInstallState` machine and
//! shop metadata discovered from the platform (`docs/RUNTIME-PROTOCOL.md` §5.7).
//!
//! Every mutation runs inside [`crate::begin_tenant_tx`], repeats `tenant_id = $1`, and moves the
//! state machine only through [`ConnectorInstallState::transition`] guarded by the optimistic
//! `state_version` — the append-only `state_transitions` row is written in the same transaction,
//! so a lost race leaves no history behind.

use anyhow::Context;
use chrono::{DateTime, Utc};
use sc_core::state_machines::{
    ConnectorInstallEvent, ConnectorInstallState, StateTransitionRecord,
};
use sc_core::{Platform, TenantId};
use sqlx::{PgPool, Postgres, Transaction};

pub const ENTITY_TYPE: &str = "connector_install";

/// Audit event for the audited restart of a finished install (see [`upsert_pending_install`]).
pub const RESTART_EVENT: &str = "oauth_restarted";

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ConnectorInstallRow {
    pub id: i64,
    pub tenant_id: i64,
    pub shop_id: i64,
    pub platform: String,
    pub encrypted_token: Option<Vec<u8>>,
    pub token_expires_at: Option<DateTime<Utc>>,
    pub state: String,
    pub state_version: i64,
}

/// Maps the platform-neutral enum onto the `connector_installs.platform` check constraint.
pub fn platform_str(platform: Platform) -> &'static str {
    match platform {
        Platform::Shoptet => "shoptet",
        Platform::Shopify => "shopify",
        Platform::WebEmbed => "web_embed",
    }
}

pub fn parse_install_state(raw: &str) -> anyhow::Result<ConnectorInstallState> {
    Ok(match raw {
        "pending_auth" => ConnectorInstallState::PendingAuth,
        "abandoned" => ConnectorInstallState::Abandoned,
        "installed" => ConnectorInstallState::Installed,
        "syncing" => ConnectorInstallState::Syncing,
        "active" => ConnectorInstallState::Active,
        "degraded" => ConnectorInstallState::Degraded,
        "uninstalled" => ConnectorInstallState::Uninstalled,
        "purged" => ConnectorInstallState::Purged,
        other => anyhow::bail!("unknown connector install state `{other}`"),
    })
}

/// The install is addressed by `(shop_id, platform)`, which is unique per shop.
fn entity_id(shop_id: i64, platform: Platform) -> String {
    format!("{shop_id}:{}", platform_str(platform))
}

/// RLS only checks `connector_installs.tenant_id`, so a foreign `shop_id` would still pass the
/// policy: the shop's own tenant-scoped row is therefore required before an install is created.
async fn require_owned_shop(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: TenantId,
    shop_id: i64,
) -> anyhow::Result<()> {
    let found: Option<i64> =
        sqlx::query_scalar("SELECT 1::BIGINT FROM shops WHERE tenant_id = $1 AND id = $2")
            .bind(tenant_id.as_i64())
            .bind(shop_id)
            .fetch_optional(&mut **tx)
            .await
            .context("check shop ownership")?;
    if found.is_none() {
        anyhow::bail!("shop {shop_id} does not belong to tenant {tenant_id}");
    }
    Ok(())
}

async fn lock_install(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: TenantId,
    shop_id: i64,
    platform: Platform,
) -> anyhow::Result<ConnectorInstallRow> {
    sqlx::query_as::<_, ConnectorInstallRow>(
        "SELECT id, tenant_id, shop_id, platform, encrypted_token, token_expires_at, state, \
         state_version FROM connector_installs \
         WHERE tenant_id = $1 AND shop_id = $2 AND platform = $3 FOR UPDATE",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(platform_str(platform))
    .fetch_optional(&mut **tx)
    .await
    .context("lock connector install")?
    .ok_or_else(|| {
        anyhow::anyhow!(
            "no connector install for shop {shop_id} on {}",
            platform_str(platform)
        )
    })
}

/// Creates the `PendingAuth` row for an OAuth install, or fetches the existing one.
///
/// A shop that already holds a credential keeps it: the row is returned untouched, so starting the
/// consent screen twice never destroys a working install. A shop whose previous install ended in
/// `Abandoned`, `Uninstalled` or `Purged` has no usable credential left, so the row is restarted as
/// `PendingAuth`. `ConnectorInstallState::transition` has no edge back to `PendingAuth`, so the
/// restart bumps `state_version` and appends an audit row under its own `oauth_restarted` event
/// instead of pretending to be a machine step.
pub async fn upsert_pending_install(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    platform: Platform,
) -> anyhow::Result<ConnectorInstallRow> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    require_owned_shop(&mut tx, tenant_id, shop_id).await?;
    let inserted = sqlx::query_as::<_, ConnectorInstallRow>(
        "INSERT INTO connector_installs (tenant_id, shop_id, platform, state) \
         VALUES ($1, $2, $3, 'pending_auth') \
         ON CONFLICT (shop_id, platform) DO NOTHING \
         RETURNING id, tenant_id, shop_id, platform, encrypted_token, token_expires_at, state, \
         state_version",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(platform_str(platform))
    .fetch_optional(&mut *tx)
    .await
    .context("insert pending connector install")?;

    let row = match inserted {
        Some(row) => row,
        None => {
            let current = lock_install(&mut tx, tenant_id, shop_id, platform).await?;
            let from = parse_install_state(&current.state)?;
            let restartable = matches!(
                from,
                ConnectorInstallState::Abandoned
                    | ConnectorInstallState::Uninstalled
                    | ConnectorInstallState::Purged
            );
            if !restartable {
                current
            } else {
                let row = sqlx::query_as::<_, ConnectorInstallRow>(
                    "UPDATE connector_installs SET state = 'pending_auth', \
                     state_version = state_version + 1, state_changed_at = NOW(), \
                     encrypted_token = NULL, token_expires_at = NULL \
                     WHERE tenant_id = $1 AND shop_id = $2 AND platform = $3 \
                     AND state_version = $4 \
                     RETURNING id, tenant_id, shop_id, platform, encrypted_token, \
                     token_expires_at, state, state_version",
                )
                .bind(tenant_id.as_i64())
                .bind(shop_id)
                .bind(platform_str(platform))
                .bind(current.state_version)
                .fetch_optional(&mut *tx)
                .await
                .context("restart the connector install")?
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "connector install for shop {shop_id} was modified concurrently \
                             (stale state_version)"
                    )
                })?;

                crate::repos::write_state_transition(
                    &mut tx,
                    tenant_id,
                    &StateTransitionRecord {
                        entity_type: ENTITY_TYPE.to_string(),
                        entity_id: entity_id(shop_id, platform),
                        from_state: from.as_str().to_string(),
                        to_state: ConnectorInstallState::PendingAuth.as_str().to_string(),
                        event: RESTART_EVENT.to_string(),
                        actor: "oauth".to_string(),
                        reason: Some("re-authorisation of a finished install".to_string()),
                        at: Utc::now(),
                    },
                )
                .await?;
                row
            }
        }
    };

    tx.commit()
        .await
        .context("commit pending connector install")?;
    Ok(row)
}

/// Stores the AEAD-encrypted OAuth token and moves `PendingAuth → Installed`.
///
/// A repeated callback for an install that already left `PendingAuth` only refreshes the token:
/// the state machine has no way back to `Installed`, and refusing the retry would strand a
/// merchant whose first callback reached Postgres but not the browser.
pub async fn store_encrypted_token_and_transition(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    platform: Platform,
    encrypted_token: &[u8],
    expires_at: DateTime<Utc>,
    actor: &str,
) -> anyhow::Result<ConnectorInstallState> {
    if encrypted_token.is_empty() {
        anyhow::bail!("the encrypted connector token must not be empty");
    }

    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let current = lock_install(&mut tx, tenant_id, shop_id, platform).await?;
    let from = parse_install_state(&current.state)?;

    let next = match from.transition(ConnectorInstallEvent::OAuthCompleted) {
        Ok(next) => Some(next),
        Err(_) if from != ConnectorInstallState::PendingAuth => None,
        Err(error) => return Err(error.into()),
    };

    let affected = match next {
        Some(to) => {
            let changed = sqlx::query(
                "UPDATE connector_installs SET encrypted_token = $5, token_expires_at = $6, \
                 state = $7, state_version = state_version + 1, state_changed_at = NOW() \
                 WHERE tenant_id = $1 AND shop_id = $2 AND platform = $3 AND state_version = $4",
            )
            .bind(tenant_id.as_i64())
            .bind(shop_id)
            .bind(platform_str(platform))
            .bind(current.state_version)
            .bind(encrypted_token)
            .bind(expires_at)
            .bind(to.as_str())
            .execute(&mut *tx)
            .await
            .context("store connector token and start the install")?
            .rows_affected();

            crate::repos::write_state_transition(
                &mut tx,
                tenant_id,
                &StateTransitionRecord {
                    entity_type: ENTITY_TYPE.to_string(),
                    entity_id: entity_id(shop_id, platform),
                    from_state: from.as_str().to_string(),
                    to_state: to.as_str().to_string(),
                    event: ConnectorInstallEvent::OAuthCompleted.as_str().to_string(),
                    actor: actor.to_string(),
                    reason: None,
                    at: Utc::now(),
                },
            )
            .await?;
            changed
        }
        None => sqlx::query(
            "UPDATE connector_installs SET encrypted_token = $5, token_expires_at = $6 \
             WHERE tenant_id = $1 AND shop_id = $2 AND platform = $3 AND state_version = $4",
        )
        .bind(tenant_id.as_i64())
        .bind(shop_id)
        .bind(platform_str(platform))
        .bind(current.state_version)
        .bind(encrypted_token)
        .bind(expires_at)
        .execute(&mut *tx)
        .await
        .context("refresh the connector token")?
        .rows_affected(),
    };

    if affected == 0 {
        anyhow::bail!(
            "connector install for shop {shop_id} was modified concurrently (stale state_version)"
        );
    }

    tx.commit().await.context("commit connector token")?;
    let resolved = match next {
        Some(to) => to,
        None => from,
    };
    Ok(resolved)
}

/// Applies one state-machine event under optimistic locking and appends the audit row.
///
/// `UninstallWebhook` additionally wipes the token and raises the shop kill switch in the same
/// transaction: an uninstalled add-on must never keep a usable credential or keep serving.
pub async fn transition_install_state(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    platform: Platform,
    event: ConnectorInstallEvent,
    actor: &str,
    reason: Option<&str>,
) -> anyhow::Result<(ConnectorInstallState, ConnectorInstallState)> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let current = lock_install(&mut tx, tenant_id, shop_id, platform).await?;
    let from = parse_install_state(&current.state)?;
    let to = from.transition(event)?;

    let changed = if event == ConnectorInstallEvent::UninstallWebhook {
        let changed = sqlx::query(
            "UPDATE connector_installs SET state = $5, state_version = state_version + 1, \
             state_changed_at = NOW(), encrypted_token = NULL, token_expires_at = NULL \
             WHERE tenant_id = $1 AND shop_id = $2 AND platform = $3 AND state_version = $4",
        )
        .bind(tenant_id.as_i64())
        .bind(shop_id)
        .bind(platform_str(platform))
        .bind(current.state_version)
        .bind(to.as_str())
        .execute(&mut *tx)
        .await
        .context("uninstall the connector")?
        .rows_affected();

        sqlx::query("UPDATE shops SET kill_switch = TRUE WHERE tenant_id = $1 AND id = $2")
            .bind(tenant_id.as_i64())
            .bind(shop_id)
            .execute(&mut *tx)
            .await
            .context("raise the kill switch for the uninstalled shop")?;
        changed
    } else {
        sqlx::query(
            "UPDATE connector_installs SET state = $5, state_version = state_version + 1, \
             state_changed_at = NOW() \
             WHERE tenant_id = $1 AND shop_id = $2 AND platform = $3 AND state_version = $4",
        )
        .bind(tenant_id.as_i64())
        .bind(shop_id)
        .bind(platform_str(platform))
        .bind(current.state_version)
        .bind(to.as_str())
        .execute(&mut *tx)
        .await
        .context("transition the connector install")?
        .rows_affected()
    };

    if changed == 0 {
        anyhow::bail!(
            "connector install for shop {shop_id} was modified concurrently (stale state_version)"
        );
    }

    crate::repos::write_state_transition(
        &mut tx,
        tenant_id,
        &StateTransitionRecord {
            entity_type: ENTITY_TYPE.to_string(),
            entity_id: entity_id(shop_id, platform),
            from_state: from.as_str().to_string(),
            to_state: to.as_str().to_string(),
            event: event.as_str().to_string(),
            actor: actor.to_string(),
            reason: reason.map(str::to_string),
            at: Utc::now(),
        },
    )
    .await?;

    tx.commit().await.context("commit connector transition")?;
    Ok((from, to))
}

/// Copies the shop template, time zone, currency and domains reported by the platform.
///
/// A domain that already belongs to another tenant is left untouched instead of raising a unique
/// violation, so a merchant can never take over another shop's storefront domain by installing.
pub async fn upsert_shop_metadata_and_domains(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    template: Option<&str>,
    time_zone: &str,
    currency: &str,
    domains: &[(String, Option<String>)],
) -> anyhow::Result<()> {
    let time_zone = time_zone.trim();
    if time_zone.is_empty() {
        anyhow::bail!("a shop time zone is required");
    }
    let currency = currency.trim().to_ascii_uppercase();
    if currency.len() != 3 || !currency.chars().all(|ch| ch.is_ascii_alphabetic()) {
        anyhow::bail!("currency must be a 3-letter ISO-4217 code");
    }

    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let updated = sqlx::query(
        "UPDATE shops SET template = COALESCE($3, template), time_zone = $4, currency = $5 \
         WHERE tenant_id = $1 AND id = $2",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(template)
    .bind(time_zone)
    .bind(&currency)
    .execute(&mut *tx)
    .await
    .context("update shop metadata")?
    .rows_affected();

    if updated == 0 {
        anyhow::bail!("shop {shop_id} does not belong to tenant {tenant_id}");
    }

    for (domain, lang) in domains {
        let domain = domain.trim();
        if domain.is_empty() {
            continue;
        }
        sqlx::query(
            "INSERT INTO shop_domains (tenant_id, shop_id, domain, lang) VALUES ($1, $2, $3, $4) \
             ON CONFLICT (domain) DO UPDATE SET lang = COALESCE(EXCLUDED.lang, shop_domains.lang) \
             WHERE shop_domains.tenant_id = $1 AND shop_domains.shop_id = $2",
        )
        .bind(tenant_id.as_i64())
        .bind(shop_id)
        .bind(domain)
        .bind(lang.as_deref())
        .execute(&mut *tx)
        .await
        .context("upsert shop domain")?;
    }

    tx.commit().await.context("commit shop metadata")?;
    Ok(())
}

/// Wipes any stored token and raises `shops.kill_switch` when an uninstall webhook arrives
/// before the install ever reached `Active`/`Degraded` (so no `UninstallWebhook` edge exists).
pub async fn wipe_token_and_raise_kill_switch(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    platform: Platform,
) -> anyhow::Result<()> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    sqlx::query(
        "UPDATE connector_installs SET encrypted_token = NULL, token_expires_at = NULL \
         WHERE tenant_id = $1 AND shop_id = $2 AND platform = $3",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(platform_str(platform))
    .execute(&mut *tx)
    .await
    .context("wipe connector token on pre-activation uninstall")?;

    sqlx::query("UPDATE shops SET kill_switch = TRUE WHERE tenant_id = $1 AND id = $2")
        .bind(tenant_id.as_i64())
        .bind(shop_id)
        .execute(&mut *tx)
        .await
        .context("raise kill switch on pre-activation uninstall")?;

    tx.commit()
        .await
        .context("commit pre-activation uninstall teardown")?;
    Ok(())
}

pub async fn get_install(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    platform: Platform,
) -> anyhow::Result<Option<ConnectorInstallRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let row = sqlx::query_as::<_, ConnectorInstallRow>(
        "SELECT id, tenant_id, shop_id, platform, encrypted_token, token_expires_at, state, \
         state_version FROM connector_installs \
         WHERE tenant_id = $1 AND shop_id = $2 AND platform = $3",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(platform_str(platform))
    .fetch_optional(&mut *tx)
    .await
    .context("get connector install")?;
    tx.commit().await.context("commit get connector install")?;
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_platform_names_match_the_check_constraint() {
        assert_eq!(platform_str(Platform::Shoptet), "shoptet");
        assert_eq!(platform_str(Platform::Shopify), "shopify");
        assert_eq!(platform_str(Platform::WebEmbed), "web_embed");
    }

    #[test]
    fn every_install_state_round_trips_and_unknown_ones_fail() {
        for state in [
            ConnectorInstallState::PendingAuth,
            ConnectorInstallState::Abandoned,
            ConnectorInstallState::Installed,
            ConnectorInstallState::Syncing,
            ConnectorInstallState::Active,
            ConnectorInstallState::Degraded,
            ConnectorInstallState::Uninstalled,
            ConnectorInstallState::Purged,
        ] {
            assert_eq!(
                parse_install_state(state.as_str()).ok(),
                Some(state),
                "{}",
                state.as_str()
            );
        }
        assert!(parse_install_state("uninstalling").is_err());
        assert!(parse_install_state("").is_err());
    }

    #[test]
    fn install_entities_are_addressed_per_shop_and_platform() {
        assert_eq!(entity_id(7, Platform::Shoptet), "7:shoptet");
        assert_ne!(
            entity_id(7, Platform::Shoptet),
            entity_id(7, Platform::Shopify)
        );
    }
}
