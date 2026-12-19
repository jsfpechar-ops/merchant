//! GDPR request audit rows (`data_requests`).
//!
//! The table records that a request was received and answered, not the shopper it was about: this
//! app stores zero customer PII, so `request_type` plus `status = 'completed'` *is* the whole
//! answer to a `customers/data_request` or a `customers/redact`. Nothing here accepts an email,
//! a name or an address, because there is nothing to store them in.

use anyhow::Context;
use sc_core::TenantId;
use sqlx::PgPool;

pub const ENTITY_TYPE: &str = "data_request";
pub const ACCESS: &str = "access";
pub const ERASURE: &str = "erasure";
pub const COMPLETED: &str = "completed";

/// The `data_requests.request_type` values from the check constraint in `0001_init.sql`.
pub const REQUEST_TYPES: [&str; 4] = ["access", "export", "erasure", "rectification"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataRequestRow {
    pub id: i64,
    pub request_type: String,
    pub status: String,
}

fn validate(request_type: &str, status: &str) -> anyhow::Result<()> {
    if !REQUEST_TYPES.contains(&request_type) {
        anyhow::bail!("unknown data request type {request_type:?}");
    }
    if !matches!(status, "open" | "in_progress" | "completed" | "rejected") {
        anyhow::bail!("unknown data request status {status:?}");
    }
    Ok(())
}

/// Records one privacy webhook as a completed request. `shop_id` is `None` for a `shop/redact`
/// whose shop row is already gone, which the schema allows.
pub async fn record_data_request(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: Option<i64>,
    request_type: &str,
    status: &str,
) -> anyhow::Result<i64> {
    validate(request_type, status)?;
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO data_requests (tenant_id, shop_id, request_type, status) \
         VALUES ($1, $2, $3, $4) RETURNING id",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(request_type)
    .bind(status)
    .fetch_one(&mut *tx)
    .await
    .context("record the data request")?;
    tx.commit().await.context("commit the data request")?;
    Ok(id)
}

/// The requests recorded for one tenant, newest last. Used by the audit view and the live tests
/// that prove a GDPR topic wrote exactly one row.
pub async fn list_data_requests(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: Option<i64>,
) -> anyhow::Result<Vec<DataRequestRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let rows = sqlx::query_as::<_, (i64, String, String)>(
        "SELECT id, request_type, status FROM data_requests \
         WHERE tenant_id = $1 AND ($2::BIGINT IS NULL OR shop_id = $2) \
         ORDER BY id",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .fetch_all(&mut *tx)
    .await
    .context("list data requests")?;
    tx.commit().await.context("commit list data requests")?;
    Ok(rows
        .into_iter()
        .map(|(id, request_type, status)| DataRequestRow {
            id,
            request_type,
            status,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_check_constraint_values_are_accepted() {
        assert!(validate(ACCESS, COMPLETED).is_ok());
        assert!(validate(ERASURE, COMPLETED).is_ok());
        assert!(validate("export", "open").is_ok());
        assert!(validate("rectification", "in_progress").is_ok());
        assert!(validate("deletion", COMPLETED).is_err());
        assert!(validate(ACCESS, "done").is_err());
        assert!(validate("", "").is_err());
    }

    #[test]
    fn the_request_types_match_the_migration() {
        let migration = include_str!("../../migrations/0001_init.sql");
        assert!(
            migration.contains("request_type IN ('access', 'export', 'erasure', 'rectification')")
        );
        assert!(migration.contains("status IN ('open', 'in_progress', 'completed', 'rejected')"));
    }
}
