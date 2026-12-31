//! Immutable daily billing close (`AGENTS.md` §4: frozen billing records are immutable).
//!
//! `usage_snapshots` rows are written once and never updated or deleted. Every post-invoice
//! correction is a new append-only `billing_ledger` entry. Money is always integer minor units.

use anyhow::Context;
use chrono::{DateTime, NaiveDate, Utc};
use sc_core::TenantId;
use sqlx::PgPool;
use std::collections::{HashMap, HashSet};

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

/// One campaign's frozen day. Immutable like `usage_snapshots`; `billed_gross_minor` is the part of
/// `verified_gross_minor` that counted against the campaign's own `budget_minor`.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct CampaignUsageSnapshotRow {
    pub id: i64,
    pub tenant_id: i64,
    pub shop_id: i64,
    pub sponsor_id: i64,
    pub campaign_id: i64,
    pub billing_day: NaiveDate,
    pub valid_renders: i64,
    pub valid_viewables: i64,
    pub confirmed_clicks: i64,
    pub verified_gross_minor: i64,
    pub billed_gross_minor: i64,
    pub currency: String,
    pub frozen_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct CampaignDayCloseInput {
    pub campaign_id: i64,
    pub valid_renders: i64,
    pub valid_viewables: i64,
    pub confirmed_clicks: i64,
    pub verified_gross_minor: i64,
    pub currency: String,
}

#[derive(Debug, Clone)]
pub struct CloseSponsorDayWithCampaignsInput {
    pub shop_id: i64,
    pub sponsor_id: i64,
    pub billing_day: NaiveDate,
    pub currency: String,
    pub campaigns: Vec<CampaignDayCloseInput>,
    /// Unpriced counts attributed to campaigns no longer in `sc_billing_close_targets()`.
    /// Recorded in the sponsor-day `usage_snapshots` rollup for auditability; never priced.
    pub unpriced_renders: i64,
    pub unpriced_viewables: i64,
    pub unpriced_clicks: i64,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct LedgerRow {
    pub id: i64,
    pub tenant_id: i64,
    pub shop_id: i64,
    pub sponsor_id: Option<i64>,
    /// `NULL` for legacy sponsor-level entries written before `0025_`.
    pub campaign_id: Option<i64>,
    /// `NULL` for legacy sponsor-level entries written before `0025_`.
    pub billing_day: Option<NaiveDate>,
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

fn usage_reference(shop_id: i64, sponsor_id: i64, billing_day: NaiveDate) -> String {
    format!(
        "usage:{}-{}-{}",
        shop_id,
        sponsor_id,
        billing_day.format("%Y-%m-%d")
    )
}

fn reference_for(input: &CloseSponsorDayInput) -> String {
    usage_reference(input.shop_id, input.sponsor_id, input.billing_day)
}

/// The deterministic reference of one campaign's charge for one frozen day.
///
/// Unique per `(shop, sponsor, campaign, day)`, which is what `billing_ledger_charge_reference_once`
/// (`0025_`) relies on to make a repeated freeze unable to bill the same campaign-day twice.
pub fn campaign_usage_reference(
    shop_id: i64,
    sponsor_id: i64,
    campaign_id: i64,
    billing_day: NaiveDate,
) -> String {
    format!(
        "usage:{shop_id}-{sponsor_id}-c{campaign_id}-{}",
        billing_day.format("%Y-%m-%d")
    )
}

/// The deterministic reference of a late-IVT credit for one campaign's frozen day.
pub fn campaign_late_ivt_reference(
    shop_id: i64,
    sponsor_id: i64,
    campaign_id: i64,
    billing_day: NaiveDate,
    rule_version: u32,
) -> String {
    format!(
        "late-ivt:{shop_id}-{sponsor_id}-c{campaign_id}-{}-v{rule_version}",
        billing_day.format("%Y-%m-%d")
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

fn normalize_currency(raw: &str) -> anyhow::Result<String> {
    let currency = raw.trim().to_uppercase();
    if currency.len() != 3 || !currency.bytes().all(|byte| byte.is_ascii_uppercase()) {
        anyhow::bail!("currency must be a 3-letter ISO-4217 code");
    }
    Ok(currency)
}

/// Rejects malformed per-campaign closes before any row is locked, and returns the sponsor-day
/// currency every campaign must share.
fn validate_sponsor_day_close(input: &CloseSponsorDayWithCampaignsInput) -> anyhow::Result<String> {
    let currency = normalize_currency(&input.currency)?;
    if input.unpriced_renders < 0 || input.unpriced_viewables < 0 || input.unpriced_clicks < 0 {
        anyhow::bail!("unpriced usage counters cannot be negative");
    }
    let mut seen = HashSet::with_capacity(input.campaigns.len());
    for campaign in &input.campaigns {
        if !seen.insert(campaign.campaign_id) {
            anyhow::bail!(
                "campaign {} appears twice in one sponsor-day close",
                campaign.campaign_id
            );
        }
        if campaign.valid_renders < 0
            || campaign.valid_viewables < 0
            || campaign.confirmed_clicks < 0
            || campaign.verified_gross_minor < 0
        {
            anyhow::bail!(
                "campaign {} counters and verified gross cannot be negative",
                campaign.campaign_id
            );
        }
        if normalize_currency(&campaign.currency)? != currency {
            anyhow::bail!(
                "campaign {} is priced in a different currency than its sponsor-day",
                campaign.campaign_id
            );
        }
    }
    Ok(currency)
}

/// Freezes one sponsor-day with per-campaign detail, capping every campaign at its own budget.
///
/// All campaigns of `(tenant, shop, sponsor)` are locked in ID order before anything is read, so
/// concurrent closes that draw on the same caps serialize instead of both reading the same prior
/// billed total. A sponsor-day that already has a `usage_snapshots` row (including legacy days with
/// no campaign detail) is left untouched and reported as `Ok(false)`.
///
/// Returns `Ok(true)` when this call froze the day, `Ok(false)` when it was already closed.
pub async fn freeze_sponsor_day_with_campaigns(
    pool: &PgPool,
    tenant_id: TenantId,
    input: &CloseSponsorDayWithCampaignsInput,
) -> anyhow::Result<bool> {
    let currency = validate_sponsor_day_close(input)?;
    let mut campaigns: Vec<&CampaignDayCloseInput> = input.campaigns.iter().collect();
    campaigns.sort_by_key(|campaign| campaign.campaign_id);

    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;

    let locked: Vec<(i64, i64, String)> = sqlx::query_as(
        "SELECT id, budget_minor, TRIM(currency) AS currency \
         FROM campaigns \
         WHERE tenant_id = $1 AND shop_id = $2 AND sponsor_id = $3 \
         ORDER BY id \
         FOR UPDATE",
    )
    .bind(tenant_id.as_i64())
    .bind(input.shop_id)
    .bind(input.sponsor_id)
    .fetch_all(&mut *tx)
    .await
    .context("lock the sponsor's campaigns for the day close")?;
    let contracts: HashMap<i64, (i64, String)> = locked
        .into_iter()
        .map(|(id, budget_minor, currency)| (id, (budget_minor, currency)))
        .collect();

    let already_frozen: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM usage_snapshots \
         WHERE tenant_id = $1 AND shop_id = $2 AND sponsor_id = $3 AND billing_day = $4",
    )
    .bind(tenant_id.as_i64())
    .bind(input.shop_id)
    .bind(input.sponsor_id)
    .bind(input.billing_day)
    .fetch_optional(&mut *tx)
    .await
    .context("check for an existing sponsor-day snapshot")?;
    if already_frozen.is_some() {
        tx.commit()
            .await
            .context("commit idempotent sponsor-day close")?;
        return Ok(false);
    }

    let prior_rows: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT campaign_id, COALESCE(SUM(billed_gross_minor), 0)::BIGINT \
         FROM campaign_usage_snapshots \
         WHERE tenant_id = $1 AND shop_id = $2 AND sponsor_id = $3 \
         GROUP BY campaign_id",
    )
    .bind(tenant_id.as_i64())
    .bind(input.shop_id)
    .bind(input.sponsor_id)
    .fetch_all(&mut *tx)
    .await
    .context("sum prior billed spend per campaign")?;
    let prior_billed: HashMap<i64, i64> = prior_rows.into_iter().collect();

    let mut renders_total = input.unpriced_renders;
    let mut viewables_total = input.unpriced_viewables;
    let mut clicks_total = input.unpriced_clicks;
    let mut spend_total: i64 = 0;
    let mut billed_charges: Vec<(i64, i64)> = Vec::new();

    for campaign in campaigns {
        let (budget_minor, persisted_currency) =
            contracts.get(&campaign.campaign_id).ok_or_else(|| {
                anyhow::anyhow!(
                    "campaign {} is not a campaign of this sponsor on this shop",
                    campaign.campaign_id
                )
            })?;
        if !persisted_currency.eq_ignore_ascii_case(campaign.currency.trim()) {
            anyhow::bail!(
                "campaign {} changed currency since its close input was built",
                campaign.campaign_id
            );
        }
        let contract_currency = persisted_currency.to_uppercase();
        if contract_currency != currency {
            anyhow::bail!(
                "campaign {} is priced in {contract_currency}, not the sponsor-day currency {currency}",
                campaign.campaign_id
            );
        }

        let prior_billed_minor = prior_billed
            .get(&campaign.campaign_id)
            .copied()
            .unwrap_or(0);
        let billed_gross_minor = clamp_day_spend(
            campaign.verified_gross_minor,
            *budget_minor,
            prior_billed_minor,
        );

        let inserted = sqlx::query(
            "INSERT INTO campaign_usage_snapshots \
             (tenant_id, shop_id, sponsor_id, campaign_id, billing_day, valid_renders, \
              valid_viewables, confirmed_clicks, verified_gross_minor, billed_gross_minor, currency) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) \
             ON CONFLICT (tenant_id, shop_id, campaign_id, billing_day) DO NOTHING",
        )
        .bind(tenant_id.as_i64())
        .bind(input.shop_id)
        .bind(input.sponsor_id)
        .bind(campaign.campaign_id)
        .bind(input.billing_day)
        .bind(campaign.valid_renders)
        .bind(campaign.valid_viewables)
        .bind(campaign.confirmed_clicks)
        .bind(campaign.verified_gross_minor)
        .bind(billed_gross_minor)
        .bind(&contract_currency)
        .execute(&mut *tx)
        .await
        .context("freeze campaign usage snapshot")?;
        if inserted.rows_affected() != 1 {
            anyhow::bail!(
                "campaign {} already has a frozen campaign day for {}",
                campaign.campaign_id,
                input.billing_day
            );
        }

        renders_total = renders_total
            .checked_add(campaign.valid_renders)
            .context("sponsor-day renders overflow i64")?;
        viewables_total = viewables_total
            .checked_add(campaign.valid_viewables)
            .context("sponsor-day viewables overflow i64")?;
        clicks_total = clicks_total
            .checked_add(campaign.confirmed_clicks)
            .context("sponsor-day clicks overflow i64")?;
        spend_total = spend_total
            .checked_add(billed_gross_minor)
            .context("sponsor-day spend overflows i64 minor units")?;
        if billed_gross_minor > 0 {
            billed_charges.push((campaign.campaign_id, billed_gross_minor));
        }
    }

    let snapshot_id: Option<i64> = sqlx::query_scalar(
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
    .bind(renders_total)
    .bind(viewables_total)
    .bind(clicks_total)
    .bind(spend_total)
    .bind(&currency)
    .fetch_optional(&mut *tx)
    .await
    .context("freeze sponsor-day usage snapshot")?;
    let Some(snapshot_id) = snapshot_id else {
        anyhow::bail!("sponsor-day snapshot appeared while its campaigns were locked");
    };

    for (campaign_id, billed_gross_minor) in billed_charges {
        sqlx::query(
            "INSERT INTO billing_ledger \
             (tenant_id, shop_id, sponsor_id, campaign_id, billing_day, entry_type, amount_minor, \
              currency, reference_id, note) \
             VALUES ($1, $2, $3, $4, $5, 'charge', $6, $7, $8, $9)",
        )
        .bind(tenant_id.as_i64())
        .bind(input.shop_id)
        .bind(input.sponsor_id)
        .bind(campaign_id)
        .bind(input.billing_day)
        .bind(billed_gross_minor)
        .bind(&currency)
        .bind(campaign_usage_reference(
            input.shop_id,
            input.sponsor_id,
            campaign_id,
            input.billing_day,
        ))
        .bind(format!(
            "campaign {campaign_id} usage on {} (snapshot {snapshot_id})",
            input.billing_day
        ))
        .execute(&mut *tx)
        .await
        .context("append a campaign billing ledger charge")?;
    }

    tx.commit()
        .await
        .context("commit sponsor-day close with campaign detail")?;
    Ok(true)
}

/// Per-campaign detail of one frozen sponsor-day, ordered by `campaign_id`. Empty for legacy days
/// frozen before `0024_` (their sponsor-level `usage_snapshots` row is the only record).
pub async fn list_campaign_usage_snapshots_for_day(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    sponsor_id: i64,
    billing_day: NaiveDate,
) -> anyhow::Result<Vec<CampaignUsageSnapshotRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let rows = sqlx::query_as::<_, CampaignUsageSnapshotRow>(
        "SELECT id, tenant_id, shop_id, sponsor_id, campaign_id, billing_day, valid_renders, \
         valid_viewables, confirmed_clicks, verified_gross_minor, billed_gross_minor, currency, \
         frozen_at FROM campaign_usage_snapshots \
         WHERE tenant_id = $1 AND shop_id = $2 AND sponsor_id = $3 AND billing_day = $4 \
         ORDER BY campaign_id",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(sponsor_id)
    .bind(billing_day)
    .fetch_all(&mut *tx)
    .await
    .context("list campaign usage snapshots for a sponsor-day")?;
    tx.commit()
        .await
        .context("commit campaign usage snapshot read")?;
    Ok(rows)
}

/// Every frozen day of one campaign on one shop, ordered by `billing_day`.
pub async fn list_campaign_usage_snapshots_for_campaign(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    campaign_id: i64,
) -> anyhow::Result<Vec<CampaignUsageSnapshotRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let rows = sqlx::query_as::<_, CampaignUsageSnapshotRow>(
        "SELECT id, tenant_id, shop_id, sponsor_id, campaign_id, billing_day, valid_renders, \
         valid_viewables, confirmed_clicks, verified_gross_minor, billed_gross_minor, currency, \
         frozen_at FROM campaign_usage_snapshots \
         WHERE tenant_id = $1 AND shop_id = $2 AND campaign_id = $3 \
         ORDER BY billing_day",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(campaign_id)
    .fetch_all(&mut *tx)
    .await
    .context("list campaign usage snapshots for a campaign")?;
    tx.commit()
        .await
        .context("commit campaign usage snapshot read")?;
    Ok(rows)
}

/// One frozen campaign-day with its net billed spend, the exact source of `billing_spend_daily`.
///
/// `net_spend_minor` is `billed_gross_minor` less the campaign's own late-IVT credits for that day,
/// floored at zero. `updated_at_ms` is the newest of the freeze and any credit, so a later correction
/// always carries a higher ClickHouse `version` than the copy it replaces.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct CampaignBillingSpendRow {
    pub tenant_id: i64,
    pub shop_id: i64,
    pub sponsor_id: i64,
    pub campaign_id: i64,
    pub billing_day: NaiveDate,
    pub currency: String,
    pub gross_minor: i64,
    pub credits_minor: i64,
    pub net_spend_minor: i64,
    pub updated_at_ms: i64,
}

/// Every frozen campaign-day of one shop from `since_day` onwards, with its exact net billed spend.
///
/// Per-campaign rows only: a sponsor-day total is never split across campaigns, so no row is ever
/// prorated. Credits are summed per `(campaign, day)` before the join, so one campaign-day yields one
/// row however many late-IVT entries it has.
pub async fn list_campaign_billing_spend_for_shop(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    since_day: NaiveDate,
) -> anyhow::Result<Vec<CampaignBillingSpendRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let rows = sqlx::query_as::<_, CampaignBillingSpendRow>(
        "SELECT s.tenant_id, s.shop_id, s.sponsor_id, s.campaign_id, s.billing_day, \
         s.currency, \
         s.billed_gross_minor AS gross_minor, \
         COALESCE(cr.credits_minor, 0)::BIGINT AS credits_minor, \
         GREATEST(0::BIGINT, s.billed_gross_minor - COALESCE(cr.credits_minor, 0)::BIGINT) \
             AS net_spend_minor, \
         (EXTRACT(EPOCH FROM GREATEST(s.frozen_at, COALESCE(cr.last_credit_at, s.frozen_at))) \
             * 1000)::BIGINT AS updated_at_ms \
         FROM campaign_usage_snapshots s \
         LEFT JOIN ( \
             SELECT tenant_id, shop_id, campaign_id, billing_day, \
                    COALESCE(SUM(amount_minor), 0)::BIGINT AS credits_minor, \
                    MAX(created_at) AS last_credit_at \
             FROM billing_ledger \
             WHERE tenant_id = $1 \
               AND shop_id = $2 \
               AND entry_type = 'credit' \
               AND campaign_id IS NOT NULL \
               AND billing_day IS NOT NULL \
               AND billing_day >= $3 \
             GROUP BY tenant_id, shop_id, campaign_id, billing_day \
         ) cr ON cr.tenant_id = s.tenant_id \
             AND cr.shop_id = s.shop_id \
             AND cr.campaign_id = s.campaign_id \
             AND cr.billing_day = s.billing_day \
         WHERE s.tenant_id = $1 AND s.shop_id = $2 AND s.billing_day >= $3 \
         ORDER BY s.billing_day ASC, s.campaign_id ASC",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(since_day)
    .fetch_all(&mut *tx)
    .await
    .context("list campaign billing spend for a shop")?;
    tx.commit()
        .await
        .context("commit campaign billing spend read")?;
    Ok(rows)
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
    append_credit_entry(
        pool,
        tenant_id,
        shop_id,
        sponsor_id,
        None,
        None,
        amount_minor,
        currency,
        reference_id,
        note,
    )
    .await
}

/// Appends a campaign-level `credit` for one campaign's frozen day, so the correction is capped and
/// itemised against the campaign that was actually billed. Idempotent exactly like
/// [`append_ledger_credit`].
#[allow(clippy::too_many_arguments)]
pub async fn append_campaign_ledger_credit(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    sponsor_id: i64,
    campaign_id: i64,
    billing_day: NaiveDate,
    amount_minor: i64,
    currency: &str,
    reference_id: &str,
    note: &str,
) -> anyhow::Result<i64> {
    append_credit_entry(
        pool,
        tenant_id,
        shop_id,
        sponsor_id,
        Some(campaign_id),
        Some(billing_day),
        amount_minor,
        currency,
        reference_id,
        note,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn append_credit_entry(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    sponsor_id: i64,
    campaign_id: Option<i64>,
    billing_day: Option<NaiveDate>,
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
         (tenant_id, shop_id, sponsor_id, campaign_id, billing_day, entry_type, amount_minor, \
          currency, reference_id, note) \
         VALUES ($1, $2, $3, $4, $5, 'credit', $6, $7, $8, $9) \
         ON CONFLICT (tenant_id, reference_id) WHERE entry_type = 'credit' DO NOTHING \
         RETURNING id",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(sponsor_id)
    .bind(campaign_id)
    .bind(billing_day)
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
        "SELECT id, tenant_id, shop_id, sponsor_id, campaign_id, billing_day, entry_type, \
         amount_minor, currency, reference_id, note FROM billing_ledger \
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

/// Charges and credits of one sponsor whose billing day falls in `[period_start, period_end]`.
///
/// Legacy rows without a `billing_day` are placed by their UTC creation date, so a period never
/// misses or double-counts a pre-`0025_` entry. Ordered by day then id so an invoice's lines are
/// stable across re-renders.
pub async fn list_ledger_entries_for_period(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    sponsor_id: i64,
    period_start: NaiveDate,
    period_end: NaiveDate,
) -> anyhow::Result<Vec<LedgerRow>> {
    if period_end < period_start {
        anyhow::bail!("a ledger period must end on or after it starts");
    }
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let rows = sqlx::query_as::<_, LedgerRow>(
        "SELECT id, tenant_id, shop_id, sponsor_id, campaign_id, billing_day, entry_type, \
         amount_minor, currency, reference_id, note \
         FROM billing_ledger \
         WHERE tenant_id = $1 \
           AND shop_id = $2 \
           AND sponsor_id = $3 \
           AND entry_type IN ('charge', 'credit') \
           AND COALESCE(billing_day, (created_at AT TIME ZONE 'UTC')::date) >= $4 \
           AND COALESCE(billing_day, (created_at AT TIME ZONE 'UTC')::date) <= $5 \
         ORDER BY COALESCE(billing_day, (created_at AT TIME ZONE 'UTC')::date), id",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(sponsor_id)
    .bind(period_start)
    .bind(period_end)
    .fetch_all(&mut *tx)
    .await
    .context("list billing ledger entries for a period")?;
    tx.commit().await.context("commit ledger period read")?;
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
    fn campaign_references_are_deterministic_and_unique_per_campaign_day() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 14).expect("date");
        let charge = campaign_usage_reference(2, 3, 10, day);
        assert_eq!(charge, "usage:2-3-c10-2026-12-14");
        assert_eq!(charge, campaign_usage_reference(2, 3, 10, day));
        assert_ne!(charge, campaign_usage_reference(2, 3, 11, day));
        assert_ne!(
            charge,
            campaign_usage_reference(2, 3, 10, day.succ_opt().expect("next"))
        );
        assert_ne!(
            charge,
            usage_reference(2, 3, day),
            "a campaign charge never collides with the legacy sponsor-day charge"
        );

        let late = campaign_late_ivt_reference(2, 3, 10, day, 1);
        assert_eq!(late, "late-ivt:2-3-c10-2026-12-14-v1");
        assert_eq!(late, campaign_late_ivt_reference(2, 3, 10, day, 1));
        assert_ne!(late, campaign_late_ivt_reference(2, 3, 10, day, 2));
        assert_ne!(late, campaign_late_ivt_reference(2, 3, 11, day, 1));
        assert_ne!(late, late_ivt_reference(2, 3, day, 1));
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
    fn each_campaign_cap_binds_on_its_own_budget_and_never_goes_negative() {
        assert_eq!(
            clamp_day_spend(15_000, 10_000, 0),
            10_000,
            "a positive cap binds on the first day"
        );
        assert_eq!(
            clamp_day_spend(15_000, 10_000, 4_000),
            6_000,
            "only the budget still unbilled may bill"
        );
        assert_eq!(
            clamp_day_spend(15_000, 10_000, 10_000),
            0,
            "an exhausted campaign bills nothing while its usage is still recorded"
        );
        assert_eq!(
            clamp_day_spend(15_000, 10_000, 12_000),
            0,
            "an over-billed prior total cannot produce a negative charge"
        );
        assert_eq!(
            clamp_day_spend(15_000, 0, 999_999),
            15_000,
            "a zero budget is the legacy uncapped behaviour"
        );
        assert_eq!(clamp_day_spend(0, 10_000, 0), 0);
    }

    fn close_input(campaigns: Vec<CampaignDayCloseInput>) -> CloseSponsorDayWithCampaignsInput {
        CloseSponsorDayWithCampaignsInput {
            shop_id: 7,
            sponsor_id: 3,
            billing_day: NaiveDate::from_ymd_opt(2026, 12, 14).expect("date"),
            currency: "CZK".to_string(),
            campaigns,
            unpriced_renders: 0,
            unpriced_viewables: 0,
            unpriced_clicks: 0,
        }
    }

    fn campaign_close(campaign_id: i64, currency: &str) -> CampaignDayCloseInput {
        CampaignDayCloseInput {
            campaign_id,
            valid_renders: 10,
            valid_viewables: 1_000,
            confirmed_clicks: 2,
            verified_gross_minor: 15_000,
            currency: currency.to_string(),
        }
    }

    #[test]
    fn currency_is_a_three_letter_iso_code_after_trimming_and_uppercasing() {
        assert_eq!(normalize_currency(" czk ").expect("czk"), "CZK");
        assert!(normalize_currency("CZ").is_err());
        assert!(normalize_currency("CZKK").is_err());
        assert!(normalize_currency("C1K").is_err());
    }

    #[test]
    fn a_sponsor_day_close_rejects_duplicates_negatives_and_mixed_currencies() {
        assert_eq!(
            validate_sponsor_day_close(&close_input(vec![
                campaign_close(10, "CZK"),
                campaign_close(11, "czk"),
            ]))
            .expect("valid close"),
            "CZK"
        );

        assert!(
            validate_sponsor_day_close(&close_input(vec![
                campaign_close(10, "CZK"),
                campaign_close(10, "CZK"),
            ]))
            .is_err(),
            "a campaign may appear only once per sponsor-day"
        );

        let mut negative = campaign_close(10, "CZK");
        negative.verified_gross_minor = -1;
        assert!(validate_sponsor_day_close(&close_input(vec![negative])).is_err());

        assert!(
            validate_sponsor_day_close(&close_input(vec![campaign_close(10, "EUR")])).is_err(),
            "a campaign priced in another currency cannot join this sponsor-day"
        );

        let mut negative_unpriced = close_input(vec![]);
        negative_unpriced.unpriced_clicks = -1;
        assert!(validate_sponsor_day_close(&negative_unpriced).is_err());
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
