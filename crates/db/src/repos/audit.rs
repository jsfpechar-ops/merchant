//! Audit log repository. Every export and every state change is recorded.

use anyhow::Context;
use chrono::{DateTime, Utc};
use sc_core::TenantId;
use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct AuditRow {
    pub id: i64,
    pub tenant_id: i64,
    pub shop_id: Option<i64>,
    pub actor: String,
    pub action: String,
    pub detail: Value,
    pub created_at: DateTime<Utc>,
}

/// Writes an audit row inside the caller's transaction so it commits with the change it records.
pub async fn record_audit_event(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: TenantId,
    shop_id: Option<i64>,
    actor: &str,
    action: &str,
    detail: &Value,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO audit_log (tenant_id, shop_id, actor, action, detail) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(actor)
    .bind(action)
    .bind(detail)
    .execute(&mut **tx)
    .await
    .context("record audit event")?;
    Ok(())
}

pub async fn list_audit_events(
    pool: &PgPool,
    tenant_id: TenantId,
    limit: i64,
) -> anyhow::Result<Vec<AuditRow>> {
    let bounded = limit.clamp(1, 500);
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let rows = sqlx::query_as::<_, AuditRow>(
        "SELECT id, tenant_id, shop_id, actor, action, detail, created_at FROM audit_log \
         WHERE tenant_id = $1 ORDER BY created_at DESC, id DESC LIMIT $2",
    )
    .bind(tenant_id.as_i64())
    .bind(bounded)
    .fetch_all(&mut *tx)
    .await
    .context("list audit events")?;
    tx.commit().await.context("commit list audit events")?;
    Ok(rows)
}
