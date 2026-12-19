//! Creative repositories.

use anyhow::Context;
use chrono::Utc;
use sc_core::state_machines::{CreativeEvent, CreativeState, StateTransitionRecord};
use sc_core::TenantId;
use serde_json::Value;
use sqlx::PgPool;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct CreativeRow {
    pub id: i64,
    pub tenant_id: i64,
    pub line_item_id: i64,
    pub kind: String,
    pub content_hash: String,
    pub asset_urls: Value,
    pub href: Option<String>,
    pub alt_text: String,
    pub state: String,
    pub state_version: i64,
}

#[derive(Debug, Clone)]
pub struct NewCreative {
    pub line_item_id: i64,
    pub kind: String,
    pub content_hash: String,
    pub asset_urls: Value,
    pub href: Option<String>,
    pub alt_text: String,
}

pub fn parse_creative_state(raw: &str) -> anyhow::Result<CreativeState> {
    Ok(match raw {
        "uploaded" => CreativeState::Uploaded,
        "processing" => CreativeState::Processing,
        "needs_attention" => CreativeState::NeedsAttention,
        "ready" => CreativeState::Ready,
        "approved" => CreativeState::Approved,
        "in_use" => CreativeState::InUse,
        "retired" => CreativeState::Retired,
        other => anyhow::bail!("unknown creative state `{other}`"),
    })
}

pub async fn create_creative(
    pool: &PgPool,
    tenant_id: TenantId,
    new_creative: &NewCreative,
) -> anyhow::Result<i64> {
    if let Some(href) = new_creative.href.as_deref() {
        sc_core::ad_rules::validate_safe_href(href)?;
    }
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO creatives \
         (tenant_id, line_item_id, kind, content_hash, asset_urls, href, alt_text) \
         VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING id",
    )
    .bind(tenant_id.as_i64())
    .bind(new_creative.line_item_id)
    .bind(&new_creative.kind)
    .bind(&new_creative.content_hash)
    .bind(&new_creative.asset_urls)
    .bind(new_creative.href.as_deref())
    .bind(&new_creative.alt_text)
    .fetch_one(&mut *tx)
    .await
    .context("create creative")?;
    tx.commit().await.context("commit create creative")?;
    Ok(id)
}

pub async fn list_creatives_for_line_item(
    pool: &PgPool,
    tenant_id: TenantId,
    line_item_id: i64,
) -> anyhow::Result<Vec<CreativeRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let rows = sqlx::query_as::<_, CreativeRow>(
        "SELECT id, tenant_id, line_item_id, kind, content_hash, asset_urls, href, alt_text, \
         state, state_version FROM creatives \
         WHERE tenant_id = $1 AND line_item_id = $2 ORDER BY id",
    )
    .bind(tenant_id.as_i64())
    .bind(line_item_id)
    .fetch_all(&mut *tx)
    .await
    .context("list creatives")?;
    tx.commit().await.context("commit list creatives")?;
    Ok(rows)
}

pub async fn transition_creative_state(
    pool: &PgPool,
    tenant_id: TenantId,
    creative_id: i64,
    event: CreativeEvent,
    actor: &str,
) -> anyhow::Result<CreativeState> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let current: Option<(String, i64)> = sqlx::query_as(
        "SELECT state, state_version FROM creatives WHERE tenant_id = $1 AND id = $2",
    )
    .bind(tenant_id.as_i64())
    .bind(creative_id)
    .fetch_optional(&mut *tx)
    .await
    .context("load creative state")?;

    let (state_text, version) =
        current.ok_or_else(|| anyhow::anyhow!("creative {creative_id} not found"))?;
    let from = parse_creative_state(&state_text)?;
    let to = from.transition(event)?;

    let changed = sqlx::query(
        "UPDATE creatives SET state = $3, state_version = state_version + 1, \
         state_changed_at = NOW() WHERE id = $1 AND tenant_id = $2 AND state_version = $4",
    )
    .bind(creative_id)
    .bind(tenant_id.as_i64())
    .bind(to.as_str())
    .bind(version)
    .execute(&mut *tx)
    .await
    .context("update creative state")?
    .rows_affected();

    if changed == 0 {
        anyhow::bail!("creative {creative_id} was modified concurrently (stale state_version)");
    }

    crate::repos::write_state_transition(
        &mut tx,
        tenant_id,
        &StateTransitionRecord {
            entity_type: "creative".to_string(),
            entity_id: creative_id.to_string(),
            from_state: from.as_str().to_string(),
            to_state: to.as_str().to_string(),
            event: event.as_str().to_string(),
            actor: actor.to_string(),
            reason: None,
            at: Utc::now(),
        },
    )
    .await?;
    tx.commit().await.context("commit creative transition")?;
    Ok(to)
}
