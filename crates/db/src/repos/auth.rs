//! Authentication repositories: magic links and sessions.
//!
//! `magic_links` is deliberately global (a shopper-less owner logs in by email before any
//! tenant is known), so it cannot carry a tenant policy. Sessions and everything downstream
//! are tenant-scoped and RLS-enforced.

use anyhow::Context;
use chrono::{DateTime, Utc};
use sc_core::TenantId;
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ResolvedSession {
    pub id: Uuid,
    pub tenant_id: i64,
    pub user_id: i64,
    pub expires_at: DateTime<Utc>,
    pub role: String,
    /// Set only for `role = 'sponsor'`; the sponsor portal filters every query by it.
    pub sponsor_id: Option<i64>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct SessionRow {
    pub id: Uuid,
    pub tenant_id: i64,
    pub user_id: i64,
    pub expires_at: DateTime<Utc>,
}

pub async fn create_magic_link(
    pool: &PgPool,
    email: &str,
    token_hash: &[u8],
    expires_at: DateTime<Utc>,
) -> anyhow::Result<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO magic_links (id, email, token_hash, expires_at) VALUES ($1, $2, $3, $4)",
    )
    .bind(id)
    .bind(email)
    .bind(token_hash)
    .bind(expires_at)
    .execute(pool)
    .await
    .context("create magic link")?;
    Ok(id)
}

/// Consumes a magic link once: it must exist, be unexpired and unused.
pub async fn consume_magic_link(
    pool: &PgPool,
    token_hash: &[u8],
) -> anyhow::Result<Option<(Uuid, String)>> {
    let row: Option<(Uuid, String)> = sqlx::query_as(
        "UPDATE magic_links SET used_at = NOW() \
         WHERE token_hash = $1 AND used_at IS NULL AND expires_at > NOW() RETURNING id, email",
    )
    .bind(token_hash)
    .fetch_optional(pool)
    .await
    .context("consume magic link")?;
    Ok(row)
}

pub async fn create_session(
    pool: &PgPool,
    tenant_id: TenantId,
    user_id: i64,
    token_hash: &[u8],
    expires_at: DateTime<Utc>,
) -> anyhow::Result<Uuid> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO sessions (id, tenant_id, user_id, token_hash, expires_at) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(id)
    .bind(tenant_id.as_i64())
    .bind(user_id)
    .bind(token_hash)
    .bind(expires_at)
    .execute(&mut *tx)
    .await
    .context("create session")?;
    tx.commit().await.context("commit create session")?;
    Ok(id)
}

/// Resolves a session cookie hash to an unexpired session. RLS still scopes the row.
pub async fn lookup_session(
    pool: &PgPool,
    tenant_id: TenantId,
    token_hash: &[u8],
) -> anyhow::Result<Option<SessionRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let row = sqlx::query_as::<_, SessionRow>(
        "SELECT id, tenant_id, user_id, expires_at FROM sessions \
         WHERE tenant_id = $1 AND token_hash = $2 AND expires_at > NOW()",
    )
    .bind(tenant_id.as_i64())
    .bind(token_hash)
    .fetch_optional(&mut *tx)
    .await
    .context("lookup session")?;
    tx.commit().await.context("commit lookup session")?;
    Ok(row)
}

/// Resolves an opaque session token hash to its tenant, user and role.
///
/// The lookup happens in `sc_resolve_session`, a `SECURITY DEFINER` function, because the
/// `sessions` table keeps `FORCE ROW LEVEL SECURITY`: the login path must find the row before
/// it knows which tenant to scope to. No caller ever supplies a `tenant_id` here.
pub async fn resolve_session(
    pool: &PgPool,
    token_hash: &[u8],
) -> anyhow::Result<Option<ResolvedSession>> {
    let row = sqlx::query_as::<_, ResolvedSession>(
        "SELECT id, tenant_id, user_id, expires_at, role, sponsor_id \
         FROM sc_resolve_session($1)",
    )
    .bind(token_hash)
    .fetch_optional(pool)
    .await
    .context("resolve session")?;
    Ok(row)
}
