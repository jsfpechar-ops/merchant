//! Placement repositories.

use anyhow::Context;
use sc_core::TenantId;
use serde_json::Value;
use sqlx::PgPool;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct PlacementRow {
    pub id: i64,
    pub tenant_id: i64,
    pub shop_id: i64,
    pub format: String,
    pub page_types: Value,
    pub anchor: Value,
    pub rules: Value,
    pub active: bool,
}

#[derive(Debug, Clone)]
pub struct NewPlacement {
    pub shop_id: i64,
    pub format: String,
    pub page_types: Value,
    pub anchor: Value,
    pub rules: Value,
}

pub async fn create_placement(
    pool: &PgPool,
    tenant_id: TenantId,
    new_placement: &NewPlacement,
) -> anyhow::Result<i64> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO placements (tenant_id, shop_id, format, page_types, anchor, rules) \
         VALUES ($1, $2, $3, $4, $5, $6) RETURNING id",
    )
    .bind(tenant_id.as_i64())
    .bind(new_placement.shop_id)
    .bind(&new_placement.format)
    .bind(&new_placement.page_types)
    .bind(&new_placement.anchor)
    .bind(&new_placement.rules)
    .fetch_one(&mut *tx)
    .await
    .context("create placement")?;
    tx.commit().await.context("commit create placement")?;
    Ok(id)
}

pub async fn list_placements(
    pool: &PgPool,
    tenant_id: TenantId,
) -> anyhow::Result<Vec<PlacementRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let rows = sqlx::query_as::<_, PlacementRow>(
        "SELECT id, tenant_id, shop_id, format, page_types, anchor, rules, active \
         FROM placements WHERE tenant_id = $1 ORDER BY id",
    )
    .bind(tenant_id.as_i64())
    .fetch_all(&mut *tx)
    .await
    .context("list placements")?;
    tx.commit().await.context("commit list placements")?;
    Ok(rows)
}

pub async fn get_placement(
    pool: &PgPool,
    tenant_id: TenantId,
    placement_id: i64,
) -> anyhow::Result<Option<PlacementRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let row = sqlx::query_as::<_, PlacementRow>(
        "SELECT id, tenant_id, shop_id, format, page_types, anchor, rules, active \
         FROM placements WHERE tenant_id = $1 AND id = $2",
    )
    .bind(tenant_id.as_i64())
    .bind(placement_id)
    .fetch_optional(&mut *tx)
    .await
    .context("get placement")?;
    tx.commit().await.context("commit get placement")?;
    Ok(row)
}
