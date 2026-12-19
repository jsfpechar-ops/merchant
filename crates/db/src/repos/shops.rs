//! Shop and shop-domain repositories.

use anyhow::Context;
use sc_core::TenantId;
use sqlx::PgPool;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ShopRow {
    pub id: i64,
    pub tenant_id: i64,
    pub platform: String,
    pub external_id: String,
    pub time_zone: String,
    pub currency: String,
    pub kill_switch: bool,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ShopDomainRow {
    pub domain: String,
}

#[derive(Debug, Clone)]
pub struct NewShop {
    pub platform: String,
    pub external_id: String,
    pub time_zone: String,
    pub currency: String,
}

pub async fn create_shop(
    pool: &PgPool,
    tenant_id: TenantId,
    new_shop: &NewShop,
) -> anyhow::Result<i64> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO shops (tenant_id, platform, external_id, time_zone, currency) \
         VALUES ($1, $2, $3, $4, $5) RETURNING id",
    )
    .bind(tenant_id.as_i64())
    .bind(&new_shop.platform)
    .bind(&new_shop.external_id)
    .bind(&new_shop.time_zone)
    .bind(&new_shop.currency)
    .fetch_one(&mut *tx)
    .await
    .context("create shop")?;
    tx.commit().await.context("commit create shop")?;
    Ok(id)
}

pub async fn get_shop(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
) -> anyhow::Result<Option<ShopRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let row = sqlx::query_as::<_, ShopRow>(
        "SELECT id, tenant_id, platform, external_id, time_zone, currency, kill_switch \
         FROM shops WHERE tenant_id = $1 AND id = $2",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .fetch_optional(&mut *tx)
    .await
    .context("get shop")?;
    tx.commit().await.context("commit get shop")?;
    Ok(row)
}

pub async fn list_shops(pool: &PgPool, tenant_id: TenantId) -> anyhow::Result<Vec<ShopRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let rows = sqlx::query_as::<_, ShopRow>(
        "SELECT id, tenant_id, platform, external_id, time_zone, currency, kill_switch \
         FROM shops WHERE tenant_id = $1 ORDER BY id",
    )
    .bind(tenant_id.as_i64())
    .fetch_all(&mut *tx)
    .await
    .context("list shops")?;
    tx.commit().await.context("commit list shops")?;
    Ok(rows)
}

/// Toggles the global kill switch; the caller requests a publish so the CDN notices.
pub async fn set_kill_switch(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    enabled: bool,
) -> anyhow::Result<bool> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let updated = sqlx::query("UPDATE shops SET kill_switch = $3 WHERE tenant_id = $1 AND id = $2")
        .bind(tenant_id.as_i64())
        .bind(shop_id)
        .bind(enabled)
        .execute(&mut *tx)
        .await
        .context("set kill switch")?
        .rows_affected();
    tx.commit().await.context("commit kill switch")?;
    Ok(updated > 0)
}

pub async fn list_shop_domains(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
) -> anyhow::Result<Vec<ShopDomainRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let rows = sqlx::query_as::<_, ShopDomainRow>(
        "SELECT domain FROM shop_domains WHERE tenant_id = $1 AND shop_id = $2 ORDER BY id",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .fetch_all(&mut *tx)
    .await
    .context("list shop domains")?;
    tx.commit().await.context("commit list shop domains")?;
    Ok(rows)
}

pub async fn add_shop_domain(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    domain: &str,
    lang: Option<&str>,
) -> anyhow::Result<i64> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO shop_domains (tenant_id, shop_id, domain, lang) \
         VALUES ($1, $2, $3, $4) RETURNING id",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(domain)
    .bind(lang)
    .fetch_one(&mut *tx)
    .await
    .context("add shop domain")?;
    tx.commit().await.context("commit add shop domain")?;
    Ok(id)
}
