//! Line item repositories.

use anyhow::Context;
use sc_core::TenantId;
use serde_json::Value;
use sqlx::PgPool;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct LineItemRow {
    pub id: i64,
    pub tenant_id: i64,
    pub campaign_id: i64,
    pub placement_id: i64,
    pub tier: i16,
    pub weight: i32,
    pub pacing_probability: f32,
    pub state: String,
    pub state_version: i64,
}

#[derive(Debug, Clone)]
pub struct NewLineItem {
    pub campaign_id: i64,
    pub placement_id: i64,
    pub tier: i16,
    pub weight: i32,
    pub targeting: Value,
    pub frequency_cap: Option<Value>,
    pub uses_visitor_data: bool,
}

pub async fn create_line_item(
    pool: &PgPool,
    tenant_id: TenantId,
    new_line_item: &NewLineItem,
) -> anyhow::Result<i64> {
    if !(1..=4).contains(&new_line_item.tier) {
        anyhow::bail!("line item tier must be between 1 and 4");
    }
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO line_items \
         (tenant_id, campaign_id, placement_id, tier, weight, targeting, frequency_cap, uses_visitor_data) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING id",
    )
    .bind(tenant_id.as_i64())
    .bind(new_line_item.campaign_id)
    .bind(new_line_item.placement_id)
    .bind(new_line_item.tier)
    .bind(new_line_item.weight)
    .bind(&new_line_item.targeting)
    .bind(new_line_item.frequency_cap.as_ref())
    .bind(new_line_item.uses_visitor_data)
    .fetch_one(&mut *tx)
    .await
    .context("create line item")?;
    tx.commit().await.context("commit create line item")?;
    Ok(id)
}

pub async fn list_line_items_for_shop(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
) -> anyhow::Result<Vec<LineItemRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let rows = sqlx::query_as::<_, LineItemRow>(
        "SELECT li.id, li.tenant_id, li.campaign_id, li.placement_id, li.tier, li.weight, \
         li.pacing_probability, li.state, li.state_version \
         FROM line_items li \
         JOIN placements p ON p.id = li.placement_id AND p.tenant_id = li.tenant_id \
         WHERE li.tenant_id = $1 AND p.shop_id = $2 ORDER BY li.id",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .fetch_all(&mut *tx)
    .await
    .context("list line items for shop")?;
    tx.commit().await.context("commit list line items")?;
    Ok(rows)
}

pub async fn update_pacing_probability(
    pool: &PgPool,
    tenant_id: TenantId,
    line_item_id: i64,
    pacing_probability: f32,
) -> anyhow::Result<bool> {
    let clamped = pacing_probability.clamp(0.0, 1.0);
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let changed = sqlx::query(
        "UPDATE line_items SET pacing_probability = $3 WHERE tenant_id = $1 AND id = $2",
    )
    .bind(tenant_id.as_i64())
    .bind(line_item_id)
    .bind(clamped)
    .execute(&mut *tx)
    .await
    .context("update pacing probability")?
    .rows_affected();
    tx.commit().await.context("commit pacing update")?;
    Ok(changed > 0)
}
