//! Postgres 17 access with SQLx migrations and mandatory tenant-scoped Row-Level Security.
//!
//! Every tenant-scoped query function accepts `TenantId` explicitly and sets
//! `app.tenant_id` transaction-locally (`SET LOCAL`) via [`begin_tenant_tx`].

pub mod crypto;
pub mod repos;

use anyhow::Context;
use sc_core::TenantId;
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Postgres, Transaction};
use std::time::Duration;

pub async fn connect(database_url: &str, max_connections: u32) -> anyhow::Result<PgPool> {
    PgPoolOptions::new()
        .max_connections(max_connections)
        .acquire_timeout(Duration::from_secs(10))
        .connect(database_url)
        .await
        .context("connect to Postgres")
}

pub async fn run_migrations(pool: &PgPool) -> anyhow::Result<()> {
    sqlx::migrate!("./migrations")
        .run(pool)
        .await
        .context("apply Postgres SQLx migrations")
}

/// Applies migrations as the owner role. `MIGRATION_DATABASE_URL` carries the owner credentials
/// (`sc_owner`, BYPASSRLS); `DATABASE_URL` is the local-dev fallback where both roles are one
/// superuser. The runtime role never migrates, so the API and workers stay schema-neutral.
pub async fn run_migrations_from_env() -> anyhow::Result<()> {
    let database_url = std::env::var("MIGRATION_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .context("MIGRATION_DATABASE_URL (or DATABASE_URL) environment variable must be set")?;
    let pool = connect(&database_url, 4).await?;
    run_migrations(&pool).await?;
    tracing::info!("Postgres migrations applied successfully");
    Ok(())
}

/// Starts a Postgres transaction with `app.tenant_id` set locally so RLS policies apply.
pub async fn begin_tenant_tx(
    pool: &PgPool,
    tenant_id: TenantId,
) -> anyhow::Result<Transaction<'_, Postgres>> {
    let mut tx = pool.begin().await.context("begin Postgres transaction")?;
    sqlx::query("SELECT set_config('app.tenant_id', $1, true)")
        .bind(tenant_id.as_i64().to_string())
        .execute(&mut *tx)
        .await
        .context("set app.tenant_id for RLS")?;
    Ok(tx)
}

/// Minimal health check verifying connectivity to Postgres.
pub async fn health_check(pool: &PgPool) -> anyhow::Result<()> {
    sqlx::query_scalar::<_, i32>("SELECT 1")
        .fetch_one(pool)
        .await
        .context("Postgres health check failed")?;
    Ok(())
}

/// Counts shops visible to `tenant_id` (enforces both SQL filter and Postgres RLS).
pub async fn count_shops_for_tenant(pool: &PgPool, tenant_id: TenantId) -> anyhow::Result<i64> {
    let mut tx = begin_tenant_tx(pool, tenant_id).await?;
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM shops WHERE tenant_id = $1")
        .bind(tenant_id.as_i64())
        .fetch_one(&mut *tx)
        .await
        .context("count shops for tenant")?;
    tx.commit().await.context("commit tenant read tx")?;
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tenant_id_formats_for_rls_setting() {
        assert_eq!(TenantId(42).as_i64().to_string(), "42");
    }

    /// Cross-tenant RLS verification (runs in CI integration job with live Postgres).
    #[tokio::test]
    #[ignore = "requires live Postgres with DATABASE_URL set"]
    async fn rls_enforces_tenant_isolation_between_orgs() -> anyhow::Result<()> {
        let url = std::env::var("DATABASE_URL")?;
        let pool = connect(&url, 4).await?;
        run_migrations(&pool).await?;

        // Create a non-superuser role because Postgres superusers bypass FORCE ROW LEVEL SECURITY.
        // Serialize GRANTs under the same advisory lock as integration tests, and tolerate
        // `duplicate_object` on cluster-wide `CREATE ROLE`.
        let mut role_tx = pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(918273645)")
            .execute(&mut *role_tx)
            .await?;
        sqlx::query(
            "DO $$ BEGIN
                CREATE ROLE sc_rls_tester NOLOGIN NOSUPERUSER NOBYPASSRLS;
            EXCEPTION WHEN duplicate_object THEN NULL;
            END $$",
        )
        .execute(&mut *role_tx)
        .await?;
        sqlx::query("GRANT USAGE ON SCHEMA public TO sc_rls_tester")
            .execute(&mut *role_tx)
            .await?;
        sqlx::query(
            "GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO sc_rls_tester",
        )
        .execute(&mut *role_tx)
        .await?;
        sqlx::query("GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA public TO sc_rls_tester")
            .execute(&mut *role_tx)
            .await?;
        role_tx.commit().await?;

        let suffix = uuid::Uuid::new_v4();
        let tenant_a: i64 =
            sqlx::query_scalar("INSERT INTO orgs (name, slug) VALUES ($1, $2) RETURNING id")
                .bind("Org A")
                .bind(format!("org-a-{suffix}"))
                .fetch_one(&pool)
                .await?;
        let tenant_b: i64 =
            sqlx::query_scalar("INSERT INTO orgs (name, slug) VALUES ($1, $2) RETURNING id")
                .bind("Org B")
                .bind(format!("org-b-{suffix}"))
                .fetch_one(&pool)
                .await?;

        sqlx::query(
            "INSERT INTO shops (tenant_id, platform, external_id) VALUES ($1, 'shoptet', $2)",
        )
        .bind(tenant_a)
        .bind(format!("shop-a-{suffix}"))
        .execute(&pool)
        .await?;

        // Query as non-superuser under tenant B without any WHERE clause: RLS must hide tenant A's shop.
        let mut tx = pool.begin().await?;
        sqlx::query("SET LOCAL ROLE sc_rls_tester")
            .execute(&mut *tx)
            .await?;
        sqlx::query("SELECT set_config('app.tenant_id', $1, true)")
            .bind(tenant_b.to_string())
            .execute(&mut *tx)
            .await?;
        let visible_to_b: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM shops")
            .fetch_one(&mut *tx)
            .await?;
        assert_eq!(visible_to_b, 0, "tenant B must see zero rows from tenant A");
        tx.rollback().await?;

        // Query as non-superuser under tenant A: RLS must show exactly tenant A's shop.
        let mut tx_a = pool.begin().await?;
        sqlx::query("SET LOCAL ROLE sc_rls_tester")
            .execute(&mut *tx_a)
            .await?;
        sqlx::query("SELECT set_config('app.tenant_id', $1, true)")
            .bind(tenant_a.to_string())
            .execute(&mut *tx_a)
            .await?;
        let visible_to_a: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM shops")
            .fetch_one(&mut *tx_a)
            .await?;
        assert_eq!(visible_to_a, 1, "tenant A must see its own shop");
        tx_a.rollback().await?;

        Ok(())
    }
}
