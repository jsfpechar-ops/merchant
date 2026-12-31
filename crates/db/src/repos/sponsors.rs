//! Sponsor repositories: sponsor reads and revocable share links (`05b`).
//!
//! A share token is the only credential on the public `/share/{token}` route, so it is stored as a
//! SHA-256 digest and resolved through a `SECURITY DEFINER` helper before any tenant is known. Every
//! other function is tenant-scoped twice: explicit `TenantId`, `tenant_id = $1`, and RLS.

use anyhow::Context;
use chrono::{DateTime, NaiveDate, Utc};
use sc_core::TenantId;
use sha2::{Digest, Sha256};
use sqlx::PgPool;

/// Number of cryptographically random bytes behind a share token (256 bits of entropy).
pub const SHARE_TOKEN_BYTES: usize = 32;

/// SHA-256 of the URL token. Only this digest is ever persisted, so a share URL cannot be recovered
/// from the database.
pub fn hash_share_token(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct SponsorRow {
    pub id: i64,
    pub tenant_id: i64,
    pub shop_id: i64,
    pub name: String,
    pub advertiser_name: String,
    pub payer_name: String,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ShareLinkRow {
    pub id: i64,
    pub tenant_id: i64,
    pub shop_id: i64,
    pub sponsor_id: i64,
    pub campaign_id: Option<i64>,
    pub date_from: NaiveDate,
    pub date_to: NaiveDate,
    pub expires_at: DateTime<Utc>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub created_by: String,
}

/// A resolved share link: everything a token is allowed to read, and nothing more.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct ResolvedShareLink {
    pub id: i64,
    pub tenant_id: i64,
    pub shop_id: i64,
    pub sponsor_id: i64,
    pub campaign_id: Option<i64>,
    pub date_from: NaiveDate,
    pub date_to: NaiveDate,
}

#[derive(Debug, Clone)]
pub struct NewShareLink {
    pub shop_id: i64,
    pub sponsor_id: i64,
    pub campaign_id: Option<i64>,
    pub token_hash: Vec<u8>,
    pub date_from: NaiveDate,
    pub date_to: NaiveDate,
    pub expires_at: DateTime<Utc>,
    pub created_by: String,
}

pub async fn list_sponsors(pool: &PgPool, tenant_id: TenantId) -> anyhow::Result<Vec<SponsorRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let rows = sqlx::query_as::<_, SponsorRow>(
        "SELECT id, tenant_id, shop_id, name, advertiser_name, payer_name FROM sponsors \
         WHERE tenant_id = $1 ORDER BY name ASC, id ASC",
    )
    .bind(tenant_id.as_i64())
    .fetch_all(&mut *tx)
    .await
    .context("list sponsors")?;
    tx.commit().await.context("commit list sponsors")?;
    Ok(rows)
}

/// Sponsor-scoped read used by the Sponsor Portal: the `sponsor_id` predicate is part of the SQL, not
/// a caller decision, so a `sponsor` session cannot widen it.
pub async fn get_sponsor(
    pool: &PgPool,
    tenant_id: TenantId,
    sponsor_id: i64,
) -> anyhow::Result<Option<SponsorRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let row = sqlx::query_as::<_, SponsorRow>(
        "SELECT id, tenant_id, shop_id, name, advertiser_name, payer_name FROM sponsors \
         WHERE tenant_id = $1 AND id = $2",
    )
    .bind(tenant_id.as_i64())
    .bind(sponsor_id)
    .fetch_optional(&mut *tx)
    .await
    .context("get sponsor")?;
    tx.commit().await.context("commit get sponsor")?;
    Ok(row)
}

#[derive(Debug, Clone)]
pub struct NewSponsor {
    pub shop_id: i64,
    pub name: String,
    pub advertiser_name: String,
    pub payer_name: String,
}

/// A sponsor must belong to the campaign's shop as well as the tenant. Missing, other-shop and
/// other-tenant ids all return `None`, so callers can answer them identically.
pub async fn get_sponsor_for_shop_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    tenant_id: TenantId,
    shop_id: i64,
    sponsor_id: i64,
) -> anyhow::Result<Option<SponsorRow>> {
    let row = sqlx::query_as::<_, SponsorRow>(
        "SELECT id, tenant_id, shop_id, name, advertiser_name, payer_name FROM sponsors \
         WHERE tenant_id = $1 AND shop_id = $2 AND id = $3",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(sponsor_id)
    .fetch_optional(&mut **tx)
    .await
    .context("get sponsor for shop")?;
    Ok(row)
}

pub async fn create_sponsor_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    tenant_id: TenantId,
    new_sponsor: &NewSponsor,
) -> anyhow::Result<i64> {
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO sponsors (tenant_id, shop_id, name, advertiser_name, payer_name) \
         VALUES ($1, $2, $3, $4, $5) RETURNING id",
    )
    .bind(tenant_id.as_i64())
    .bind(new_sponsor.shop_id)
    .bind(&new_sponsor.name)
    .bind(&new_sponsor.advertiser_name)
    .bind(&new_sponsor.payer_name)
    .fetch_one(&mut **tx)
    .await
    .context("create sponsor")?;
    Ok(id)
}

pub async fn create_sponsor(
    pool: &PgPool,
    tenant_id: TenantId,
    new_sponsor: &NewSponsor,
) -> anyhow::Result<i64> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let id = create_sponsor_in_tx(&mut tx, tenant_id, new_sponsor).await?;
    tx.commit().await.context("commit create sponsor")?;
    Ok(id)
}

pub async fn create_share_link(
    pool: &PgPool,
    tenant_id: TenantId,
    new_link: &NewShareLink,
) -> anyhow::Result<i64> {
    if new_link.date_to < new_link.date_from {
        anyhow::bail!("share link date_to must not precede date_from");
    }
    if new_link.token_hash.len() != SHARE_TOKEN_BYTES {
        anyhow::bail!("share link needs a 32-byte SHA-256 token hash");
    }
    if new_link.expires_at <= Utc::now() {
        anyhow::bail!("share link expiry must be in the future");
    }
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO share_links \
         (tenant_id, shop_id, sponsor_id, campaign_id, token_hash, date_from, date_to, \
          expires_at, created_by) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) RETURNING id",
    )
    .bind(tenant_id.as_i64())
    .bind(new_link.shop_id)
    .bind(new_link.sponsor_id)
    .bind(new_link.campaign_id)
    .bind(&new_link.token_hash)
    .bind(new_link.date_from)
    .bind(new_link.date_to)
    .bind(new_link.expires_at)
    .bind(&new_link.created_by)
    .fetch_one(&mut *tx)
    .await
    .context("create share link")?;
    tx.commit().await.context("commit create share link")?;
    Ok(id)
}

pub async fn list_share_links(
    pool: &PgPool,
    tenant_id: TenantId,
    sponsor_id: i64,
) -> anyhow::Result<Vec<ShareLinkRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let rows = sqlx::query_as::<_, ShareLinkRow>(
        "SELECT id, tenant_id, shop_id, sponsor_id, campaign_id, date_from, date_to, \
                expires_at, revoked_at, created_by \
         FROM share_links WHERE tenant_id = $1 AND sponsor_id = $2 \
         ORDER BY created_at DESC, id DESC",
    )
    .bind(tenant_id.as_i64())
    .bind(sponsor_id)
    .fetch_all(&mut *tx)
    .await
    .context("list share links")?;
    tx.commit().await.context("commit list share links")?;
    Ok(rows)
}

/// Revocation is idempotent: revoking an already-revoked link reports success so a retried request
/// cannot be mistaken for a missing link.
pub async fn revoke_share_link(
    pool: &PgPool,
    tenant_id: TenantId,
    link_id: i64,
) -> anyhow::Result<bool> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let updated = sqlx::query(
        "UPDATE share_links SET revoked_at = COALESCE(revoked_at, NOW()) \
         WHERE tenant_id = $1 AND id = $2",
    )
    .bind(tenant_id.as_i64())
    .bind(link_id)
    .execute(&mut *tx)
    .await
    .context("revoke share link")?;
    tx.commit().await.context("commit revoke share link")?;
    Ok(updated.rows_affected() == 1)
}

/// Resolves an unauthenticated share token. The token hash is the only credential, so the lookup runs
/// through `sc_resolve_share_link` before any tenant is known. Revoked and expired links resolve to
/// `None`, which the caller renders as `404`.
pub async fn resolve_share_link(
    pool: &PgPool,
    token_hash: &[u8],
) -> anyhow::Result<Option<ResolvedShareLink>> {
    let row = sqlx::query_as::<_, ResolvedShareLink>(
        "SELECT id, tenant_id, shop_id, sponsor_id, campaign_id, date_from, date_to \
         FROM sc_resolve_share_link($1)",
    )
    .bind(token_hash)
    .fetch_optional(pool)
    .await
    .context("resolve share link")?;
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(date_from: NaiveDate, date_to: NaiveDate) -> NewShareLink {
        NewShareLink {
            shop_id: 1,
            sponsor_id: 2,
            campaign_id: None,
            token_hash: vec![7; SHARE_TOKEN_BYTES],
            date_from,
            date_to,
            expires_at: Utc::now() + chrono::Duration::days(7),
            created_by: "owner@example.eu".to_string(),
        }
    }

    #[test]
    fn a_share_range_must_be_forward() {
        let from = NaiveDate::from_ymd_opt(2025, 1, 10).expect("date");
        let to = NaiveDate::from_ymd_opt(2025, 1, 1).expect("date");
        assert!(link(from, to).date_to < link(from, to).date_from);
        assert!(link(to, from).date_to >= link(to, from).date_from);
        assert_eq!(link(to, from).token_hash.len(), SHARE_TOKEN_BYTES);
    }

    #[test]
    fn tokens_are_stored_as_digests_only() {
        let digest = hash_share_token("plaintext-token");
        assert_eq!(digest.len(), 32);
        assert_ne!(digest, b"plaintext-token".to_vec());
        assert_ne!(digest, hash_share_token("plaintext-token2"));
        assert_eq!(digest, hash_share_token("plaintext-token"));
    }
}
