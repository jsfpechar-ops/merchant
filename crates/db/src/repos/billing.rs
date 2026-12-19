//! Immutable daily billing close (`AGENTS.md` §4: frozen billing records are immutable).
//!
//! `usage_snapshots` rows are written once and never updated or deleted. Every post-invoice
//! correction is a new append-only `billing_ledger` entry. Money is always integer minor units.

use anyhow::Context;
use chrono::{DateTime, NaiveDate, Utc};
use sc_core::TenantId;
use sqlx::PgPool;

#[derive(Debug, Clone)]
pub struct CloseSponsorDayInput {
    pub shop_id: i64,
    pub sponsor_id: i64,
    pub billing_day: NaiveDate,
    pub valid_renders: i64,
    pub valid_viewables: i64,
    pub confirmed_clicks: i64,
    pub spend_minor: i64,
    pub currency: String,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct UsageSnapshotRow {
    pub id: i64,
    pub tenant_id: i64,
    pub shop_id: i64,
    pub sponsor_id: i64,
    pub billing_day: NaiveDate,
    pub valid_renders: i64,
    pub valid_viewables: i64,
    pub confirmed_clicks: i64,
    pub spend_minor: i64,
    pub currency: String,
    /// When the day was frozen. A SIVT label created after this instant is a *late* finding, and
    /// the only legal correction for it is an append-only credit (`05d`).
    pub frozen_at: DateTime<Utc>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct LedgerRow {
    pub id: i64,
    pub tenant_id: i64,
    pub shop_id: i64,
    pub sponsor_id: Option<i64>,
    pub entry_type: String,
    pub amount_minor: i64,
    pub currency: String,
    pub reference_id: String,
    pub note: String,
}

/// One sponsor campaign the close loop must price, read across tenants through
/// `sc_billing_close_targets()` because `campaigns` keeps `FORCE ROW LEVEL SECURITY`.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct BillingCloseTarget {
    pub tenant_id: i64,
    pub shop_id: i64,
    pub time_zone: String,
    pub sponsor_id: i64,
    pub campaign_id: i64,
    pub pricing_model: String,
    pub unit_rate_minor: i64,
    pub currency: String,
}

/// Every sponsor campaign with billable history, for every tenant, without a tenant context.
pub async fn load_billing_close_targets(pool: &PgPool) -> anyhow::Result<Vec<BillingCloseTarget>> {
    sqlx::query_as::<_, BillingCloseTarget>(
        "SELECT tenant_id, shop_id, time_zone, sponsor_id, campaign_id, pricing_model, \
         unit_rate_minor, currency FROM sc_billing_close_targets()",
    )
    .fetch_all(pool)
    .await
    .context("load billing close targets")
}

fn reference_for(input: &CloseSponsorDayInput) -> String {
    format!(
        "usage:{}-{}-{}",
        input.shop_id,
        input.sponsor_id,
        input.billing_day.format("%Y-%m-%d")
    )
}

/// Atomically freezes a daily `usage_snapshots` row (`ON CONFLICT DO NOTHING`, so a re-run can
/// never overwrite history) and appends the matching `charge` entry when `spend_minor > 0`.
///
/// Returns `Ok(true)` when this call froze the day, `Ok(false)` when it was already closed.
pub async fn freeze_daily_usage_snapshot(
    pool: &PgPool,
    tenant_id: TenantId,
    input: &CloseSponsorDayInput,
) -> anyhow::Result<bool> {
    if input.valid_renders < 0 || input.valid_viewables < 0 || input.confirmed_clicks < 0 {
        anyhow::bail!("usage counters cannot be negative");
    }
    if input.spend_minor < 0 {
        anyhow::bail!("spend cannot be negative; post-invoice corrections are credit entries");
    }
    let currency = input.currency.trim().to_uppercase();
    if currency.len() != 3 {
        anyhow::bail!("currency must be a 3-letter ISO-4217 code");
    }

    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;

    let inserted: Option<i64> = sqlx::query_scalar(
        "INSERT INTO usage_snapshots \
         (tenant_id, shop_id, sponsor_id, billing_day, valid_renders, valid_viewables, \
          confirmed_clicks, spend_minor, currency) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
         ON CONFLICT (shop_id, sponsor_id, billing_day) DO NOTHING \
         RETURNING id",
    )
    .bind(tenant_id.as_i64())
    .bind(input.shop_id)
    .bind(input.sponsor_id)
    .bind(input.billing_day)
    .bind(input.valid_renders)
    .bind(input.valid_viewables)
    .bind(input.confirmed_clicks)
    .bind(input.spend_minor)
    .bind(&currency)
    .fetch_optional(&mut *tx)
    .await
    .context("freeze daily usage snapshot")?;

    let snapshot_id = match inserted {
        Some(id) => id,
        None => {
            tx.commit()
                .await
                .context("commit idempotent billing close")?;
            return Ok(false);
        }
    };

    if input.spend_minor > 0 {
        sqlx::query(
            "INSERT INTO billing_ledger \
             (tenant_id, shop_id, sponsor_id, entry_type, amount_minor, currency, reference_id, note) \
             VALUES ($1, $2, $3, 'charge', $4, $5, $6, $7)",
        )
        .bind(tenant_id.as_i64())
        .bind(input.shop_id)
        .bind(input.sponsor_id)
        .bind(input.spend_minor)
        .bind(&currency)
        .bind(reference_for(input))
        .bind(format!("usage snapshot {snapshot_id}"))
        .execute(&mut *tx)
        .await
        .context("append billing ledger charge")?;
    }

    tx.commit().await.context("commit billing close")?;
    Ok(true)
}

/// The deterministic reference of a late-IVT credit for one frozen sponsor-day.
///
/// Re-running the SIVT rules can discover the same late finding again; the reference (and the
/// `billing_ledger_credit_reference_once` index from `0013_`) is what makes a second run a no-op
/// instead of a second refund.
pub fn late_ivt_reference(
    shop_id: i64,
    sponsor_id: i64,
    billing_day: NaiveDate,
    rule_version: u32,
) -> String {
    format!(
        "late-ivt:{shop_id}-{sponsor_id}-{}-v{rule_version}",
        billing_day.format("%Y-%m-%d")
    )
}

/// Appends an append-only `credit` entry; `usage_snapshots` is never touched.
///
/// Idempotent on `(tenant_id, reference_id)`: a re-run returns the id of the credit that already
/// exists, so a worker restart can never double-credit a sponsor.
// The argument list is fixed by the 03e contract (one ledger entry is described by all of it).
#[allow(clippy::too_many_arguments)]
pub async fn append_ledger_credit(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    sponsor_id: i64,
    amount_minor: i64,
    currency: &str,
    reference_id: &str,
    note: &str,
) -> anyhow::Result<i64> {
    if amount_minor <= 0 {
        anyhow::bail!("a credit must be a positive amount in minor units");
    }
    let currency = currency.trim().to_uppercase();
    if currency.len() != 3 {
        anyhow::bail!("currency must be a 3-letter ISO-4217 code");
    }
    if reference_id.trim().is_empty() {
        anyhow::bail!("reference_id is required for every ledger entry");
    }

    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let inserted: Option<i64> = sqlx::query_scalar(
        "INSERT INTO billing_ledger \
         (tenant_id, shop_id, sponsor_id, entry_type, amount_minor, currency, reference_id, note) \
         VALUES ($1, $2, $3, 'credit', $4, $5, $6, $7) \
         ON CONFLICT (tenant_id, reference_id) WHERE entry_type = 'credit' DO NOTHING \
         RETURNING id",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(sponsor_id)
    .bind(amount_minor)
    .bind(&currency)
    .bind(reference_id)
    .bind(note)
    .fetch_optional(&mut *tx)
    .await
    .context("append billing ledger credit")?;

    let id = match inserted {
        Some(id) => id,
        None => sqlx::query_scalar(
            "SELECT id FROM billing_ledger \
             WHERE tenant_id = $1 AND reference_id = $2 AND entry_type = 'credit'",
        )
        .bind(tenant_id.as_i64())
        .bind(reference_id)
        .fetch_one(&mut *tx)
        .await
        .context("read the credit that already exists for this reference")?,
    };
    tx.commit().await.context("commit ledger credit")?;
    Ok(id)
}

/// Spend already frozen for one sponsor on one shop, across every day (`i64` minor units).
///
/// This is the "prior billed" term of the budget cap. It reads `usage_snapshots`, which is
/// append-only, so it is exactly the amount that has already been billed.
pub async fn prior_billed_spend_minor(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    sponsor_id: i64,
) -> anyhow::Result<i64> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let total: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(spend_minor), 0)::BIGINT FROM usage_snapshots \
         WHERE tenant_id = $1 AND shop_id = $2 AND sponsor_id = $3",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(sponsor_id)
    .fetch_one(&mut *tx)
    .await
    .context("sum prior billed spend")?;
    tx.commit().await.context("commit prior billed spend")?;
    Ok(total)
}

/// Sum of the sponsor's campaign budgets on one shop, or `0` when no budget is set.
///
/// `0` means "uncapped": a campaign without an agreed budget must still bill its measured usage.
pub async fn sponsor_budget_minor(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    sponsor_id: i64,
) -> anyhow::Result<i64> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let total: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(budget_minor), 0)::BIGINT FROM campaigns \
         WHERE tenant_id = $1 AND shop_id = $2 AND sponsor_id = $3 AND budget_minor > 0",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(sponsor_id)
    .fetch_one(&mut *tx)
    .await
    .context("sum the sponsor budget")?;
    tx.commit().await.context("commit sponsor budget")?;
    Ok(total)
}

/// Clamps one day's raw spend to the sponsor's remaining budget.
///
/// Over-delivery is always free (`docs/AD-SERVING.md` §1): a campaign that served more than it
/// bought is billed for the budget and no more. `budget_minor <= 0` is uncapped.
pub fn clamp_day_spend(raw_spend_minor: i64, budget_minor: i64, prior_billed_minor: i64) -> i64 {
    if budget_minor <= 0 {
        return raw_spend_minor.max(0);
    }
    let remaining = budget_minor.saturating_sub(prior_billed_minor).max(0);
    raw_spend_minor.max(0).min(remaining)
}

pub async fn get_usage_snapshot(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    sponsor_id: i64,
    billing_day: NaiveDate,
) -> anyhow::Result<Option<UsageSnapshotRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let row = sqlx::query_as::<_, UsageSnapshotRow>(
        "SELECT id, tenant_id, shop_id, sponsor_id, billing_day, valid_renders, valid_viewables, \
         confirmed_clicks, spend_minor, currency, frozen_at FROM usage_snapshots \
         WHERE tenant_id = $1 AND shop_id = $2 AND sponsor_id = $3 AND billing_day = $4",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(sponsor_id)
    .bind(billing_day)
    .fetch_optional(&mut *tx)
    .await
    .context("get usage snapshot")?;
    tx.commit().await.context("commit get usage snapshot")?;
    Ok(row)
}

pub async fn list_ledger_entries(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
) -> anyhow::Result<Vec<LedgerRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let rows = sqlx::query_as::<_, LedgerRow>(
        "SELECT id, tenant_id, shop_id, sponsor_id, entry_type, amount_minor, currency, \
         reference_id, note FROM billing_ledger \
         WHERE tenant_id = $1 AND shop_id = $2 ORDER BY id",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .fetch_all(&mut *tx)
    .await
    .context("list billing ledger entries")?;
    tx.commit().await.context("commit list ledger")?;
    Ok(rows)
}

/// Integer CPM spend in minor units: `viewables * rate / 1000`, widened to `i128` so the
/// intermediate product can never overflow and never touches a float.
pub fn cpm_spend_minor(valid_viewables: i64, cpm_rate_minor: i64) -> anyhow::Result<i64> {
    if valid_viewables < 0 || cpm_rate_minor < 0 {
        anyhow::bail!("viewables and rates cannot be negative");
    }
    let widened = i128::from(valid_viewables) * i128::from(cpm_rate_minor) / 1_000;
    i64::try_from(widened).context("CPM spend overflows i64 minor units")
}

/// Integer CPC spend in minor units.
pub fn cpc_spend_minor(confirmed_clicks: i64, unit_rate_minor: i64) -> anyhow::Result<i64> {
    if confirmed_clicks < 0 || unit_rate_minor < 0 {
        anyhow::bail!("clicks and rates cannot be negative");
    }
    confirmed_clicks
        .checked_mul(unit_rate_minor)
        .context("CPC spend overflows i64 minor units")
}

/// Spend for one campaign-day at that campaign's own `unit_rate_minor`.
///
/// `flat` fees are invoiced on the contract schedule and `cpa` awaits verified order attribution,
/// so neither adds to a daily usage snapshot. The rate always comes from the campaign row: deriving
/// it from `budget_minor / overall_goal` would invent a price the sponsor never agreed to.
pub fn campaign_spend_minor(
    pricing_model: &str,
    valid_viewables: i64,
    confirmed_clicks: i64,
    unit_rate_minor: i64,
) -> anyhow::Result<i64> {
    match pricing_model {
        "cpc" => cpc_spend_minor(confirmed_clicks, unit_rate_minor),
        "cpm" => cpm_spend_minor(valid_viewables, unit_rate_minor),
        "flat" | "cpa" => Ok(0),
        other => anyhow::bail!("unsupported pricing model {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    #[test]
    fn over_delivery_is_free_and_the_budget_caps_the_day() {
        assert_eq!(
            clamp_day_spend(2_250, 1_000, 0),
            1_000,
            "5 clicks at 450 is 2,250 but the budget is 1,000"
        );
        assert_eq!(
            clamp_day_spend(400, 1_000, 900),
            100,
            "only the remaining 100 may still bill"
        );
        assert_eq!(
            clamp_day_spend(400, 1_000, 1_000),
            0,
            "an exhausted budget bills nothing more"
        );
        assert_eq!(
            clamp_day_spend(400, 1_000, 5_000),
            0,
            "a prior over-billing is never repaid by billing more"
        );
    }

    #[test]
    fn a_campaign_without_a_budget_is_uncapped() {
        assert_eq!(clamp_day_spend(2_250, 0, 0), 2_250);
        assert_eq!(clamp_day_spend(2_250, 0, 10_000), 2_250);
        assert_eq!(clamp_day_spend(0, 1_000, 0), 0);
    }

    #[test]
    fn a_late_ivt_reference_is_deterministic_and_versioned() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 14).expect("date");
        let first = late_ivt_reference(2, 3, day, 1);
        assert_eq!(first, "late-ivt:2-3-2026-12-14-v1");
        assert_eq!(first, late_ivt_reference(2, 3, day, 1));
        assert_ne!(first, late_ivt_reference(2, 3, day, 2));
        assert_ne!(first, late_ivt_reference(2, 4, day, 1));
    }

    #[test]
    fn cpm_spend_is_exact_integer_arithmetic() {
        assert_eq!(cpm_spend_minor(1_000, 50_000).expect("cpm"), 50_000);
        assert_eq!(cpm_spend_minor(1, 1_000).expect("cpm"), 1);
        assert_eq!(cpm_spend_minor(0, 12_345).expect("cpm"), 0);
        assert_eq!(cpm_spend_minor(999, 1_000).expect("cpm"), 999);
        assert!(cpm_spend_minor(-1, 1_000).is_err());
        assert!(cpm_spend_minor(1, -1_000).is_err());
    }

    #[test]
    fn cpc_spend_rejects_overflow_and_negatives() {
        assert_eq!(cpc_spend_minor(10, 2_500).expect("cpc"), 25_000);
        assert!(cpc_spend_minor(i64::MAX, 2).is_err());
        assert!(cpc_spend_minor(-3, 100).is_err());
    }

    #[test]
    fn campaign_spend_prices_each_model_from_its_own_rate() {
        let cpc = campaign_spend_minor("cpc", 0, 10, 450).expect("cpc");
        let cpm = campaign_spend_minor("cpm", 1_500, 0, 2_500).expect("cpm");
        assert_eq!(
            cpc.checked_add(cpm).expect("sum"),
            8_250,
            "10 clicks at 450 plus 1,500 viewables at 2,500 per 1,000"
        );
        assert_eq!(
            campaign_spend_minor("flat", 900, 9, 5_000).expect("flat"),
            0,
            "a flat fee is invoiced on the contract schedule, never per usage day"
        );
        assert_eq!(
            campaign_spend_minor("cpa", 900, 9, 5_000).expect("cpa"),
            0,
            "CPA needs verified order attribution before it can bill"
        );
        assert!(campaign_spend_minor("cpcv", 0, 1, 100).is_err());
    }

    #[test]
    fn ledger_references_are_deterministic() {
        let input = CloseSponsorDayInput {
            shop_id: 7,
            sponsor_id: 3,
            billing_day: NaiveDate::from_ymd_opt(2026, 12, 14).expect("date"),
            valid_renders: 10,
            valid_viewables: 5,
            confirmed_clicks: 1,
            spend_minor: 250,
            currency: "CZK".to_string(),
        };
        assert_eq!(reference_for(&input), "usage:7-3-2026-12-14");
    }
}
