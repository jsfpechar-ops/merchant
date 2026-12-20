//! Daily billing close (`AGENTS.md` §4: billing uses verified clean traffic only).
//!
//! Each shop-day is frozen after `local_day_end + BILLING_DAY_CLOSE_DELAY`, so the 60-second
//! landing look-ahead has certainly arrived. Counts and spend are written once into
//! `usage_snapshots`; every later correction is an append-only `billing_ledger` entry.
//!
//! Rates come from each campaign's own `unit_rate_minor` (`0008_`) through
//! `sc_billing_close_targets()`, never from configuration: one shop can run a CPM campaign and a
//! CPC campaign for the same sponsor at different agreed prices.

use anyhow::Context;
use chrono::{DateTime, NaiveDate, Utc};
use clickhouse::Client;
use sc_analytics::billing_query::{
    query_late_sivt_delta, query_verified_sponsor_usage, LateSivtDelta, SponsorCampaignDailyUsage,
};
use sc_analytics::billing_spend::{
    days_since_epoch, net_spend_minor, upsert_billing_spend_daily, BillingSpendDailyRow,
};
use sc_core::limits::BILLING_DAY_CLOSE_DELAY;
use sc_core::state_machines::{BillingDayEvent, BillingDayState};
use sc_core::TenantId;
use sc_db::repos::billing::{
    append_ledger_credit, campaign_spend_minor, clamp_day_spend, freeze_daily_usage_snapshot,
    get_usage_snapshot, late_ivt_reference, load_billing_close_targets, prior_billed_spend_minor,
    sponsor_budget_minor, BillingCloseTarget, CloseSponsorDayInput,
};
use sc_db::repos::invoices::record_billing_day_closure;
use sc_db::repos::traffic_quality::is_sivt_complete_for_day;
use sqlx::PgPool;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::watch;

use crate::sivt::RULE_VERSION;

pub const DEFAULT_BILLING_INTERVAL_SECS: u64 = 60 * 60;

static LAST_SPEND_VERSION: AtomicU64 = AtomicU64::new(0);

/// How many closed shop-days the late-IVT credit pass re-examines on every tick.
///
/// A day can be re-scored by SIVT long after it froze (a nightly re-run with a newer rule set), so
/// the window is deliberately wider than one day; the deterministic `reference_id` makes a repeat
/// visit free.
pub const LATE_IVT_LOOKBACK_DAYS: i64 = 3;

/// Close-time switches. `Default` is the production behaviour; tests flip a switch instead of
/// weakening a guarantee for everyone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BillingCloseOptions {
    /// `true` in production: freeze a shop-day only after its nightly SIVT pass recorded completion
    /// (`sivt_runs`), so a late finding is caught before the sponsor is invoiced.
    pub require_sivt_complete: bool,
}

impl Default for BillingCloseOptions {
    fn default() -> Self {
        Self {
            require_sivt_complete: true,
        }
    }
}

/// The result of one late-IVT credit pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LateCreditTick {
    pub days_checked: usize,
    pub credits_issued: usize,
    pub credited_minor: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BillingTick {
    pub shops_due: usize,
    pub sponsors_closed: usize,
    pub sponsors_already_closed: usize,
    /// Shop-days held back because the nightly SIVT pass had not completed yet.
    pub shops_awaiting_sivt: usize,
}

/// One shop with at least one sponsor campaign, plus the day it would close and whether it is due.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct DueShop {
    pub tenant_id: i64,
    pub shop_id: i64,
    pub time_zone: String,
    pub billing_day: NaiveDate,
    pub due: bool,
}

/// Counters and spend for one sponsor-day, summed over that sponsor's campaigns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SponsorDayTotals {
    pub valid_renders: i64,
    pub valid_viewables: i64,
    pub confirmed_clicks: i64,
    pub spend_minor: i64,
}

/// How many completed local shop-days one billing pass re-checks.
///
/// A worker that was down for a night, or a night whose ClickHouse read failed, must catch up on its
/// own: the window is re-read every tick and days that already have a `usage_snapshots` row are
/// skipped, so a re-read is free.
pub const CATCH_UP_DAYS: i64 = 7;

/// Every shop-day in `sc_billing_close_targets()` for the catch-up window, newest day first.
///
/// Both values are evaluated in Postgres so the shop's IANA `time_zone` (DST included) is
/// authoritative. `(days.billing_day + 1)::timestamp` is local midnight at the end of
/// `billing_day`, so `(billing_day + 1) + BILLING_DAY_CLOSE_DELAY` is the earliest close instant:
/// a shop in Europe/Prague is due at 06:00 local time the next morning and not one second earlier.
///
/// Rows arrive newest-first so a single-day reader (the late-IVT lookback, operator tooling) starts
/// at yesterday; [`chronological_due_days`] then orders the close pass ascending.
pub async fn due_shop_days(
    pool: &PgPool,
    now_utc: DateTime<Utc>,
    close_delay: Duration,
) -> anyhow::Result<Vec<DueShop>> {
    let delay = format!("{} seconds", close_delay.as_secs());
    let shops = sqlx::query_as::<_, DueShop>(
        "WITH targets AS ( \
           SELECT tenant_id, shop_id, min(time_zone) AS time_zone \
           FROM sc_billing_close_targets() \
           GROUP BY tenant_id, shop_id \
         ) \
         SELECT targets.tenant_id, targets.shop_id, targets.time_zone, \
         days.billing_day, \
         $1::timestamptz >= (((days.billing_day + 1)::timestamp + $2::interval) \
                             AT TIME ZONE targets.time_zone) AS due \
         FROM targets \
         CROSS JOIN LATERAL ( \
           SELECT ((( $1::timestamptz AT TIME ZONE targets.time_zone)::date) - g)::date \
             AS billing_day \
           FROM generate_series(1, $3::int) AS g \
         ) AS days \
         ORDER BY targets.tenant_id, targets.shop_id, days.billing_day DESC",
    )
    .bind(now_utc)
    .bind(&delay)
    .bind(CATCH_UP_DAYS as i32)
    .fetch_all(pool)
    .await
    .context("load shop-days due for the billing close")?;
    Ok(shops)
}

/// The shop-days a close pass must process, in ascending (tenant, shop, billing-day) order.
///
/// The catch-up window lists up to [`CATCH_UP_DAYS`] days per shop; the early close of an older day
/// after a newer one would let an earlier day be invoiced with a late SIVT finding still pending, so
/// the pass is chronological and each shop-day appears exactly once.
pub fn chronological_due_days(days: Vec<DueShop>) -> Vec<DueShop> {
    let mut due: Vec<DueShop> = days.into_iter().filter(|day| day.due).collect();
    due.sort_by_key(|day| (day.tenant_id, day.shop_id, day.billing_day));
    due.dedup_by_key(|day| (day.tenant_id, day.shop_id, day.billing_day));
    due
}

/// The single currency a sponsor-day closes in, or `None` when its campaigns disagree.
///
/// A snapshot is booked per `(shop, sponsor, day)`, so one sponsor's campaigns priced in
/// different currencies cannot share one row, while two sponsors on the same shop may each close
/// in their own currency.
pub fn closing_currency(targets: &[BillingCloseTarget]) -> Option<String> {
    let mut currencies: Vec<&str> = targets
        .iter()
        .map(|target| target.currency.trim())
        .collect();
    currencies.sort_unstable();
    currencies.dedup();
    match currencies.as_slice() {
        [single] => Some((*single).to_string()),
        _ => None,
    }
}

/// Sponsor ids of `targets`, sorted and deduplicated so one sponsor closes once per shop-day.
pub fn sponsor_ids(targets: &[BillingCloseTarget]) -> Vec<i64> {
    let mut ids: Vec<i64> = targets.iter().map(|target| target.sponsor_id).collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// Sums one sponsor's verified usage across its campaigns, pricing each campaign at its own rate.
///
/// Usage attributed to a campaign that is no longer a close target is still recorded in the
/// snapshot (it happened and owners must be able to audit it) but adds no spend: an unknown
/// campaign has no agreed rate, and inventing one would over-bill the sponsor.
pub fn sponsor_day_totals(
    usage: &[SponsorCampaignDailyUsage],
    targets: &[BillingCloseTarget],
    sponsor_id: i64,
) -> anyhow::Result<SponsorDayTotals> {
    let rates: HashMap<i64, &BillingCloseTarget> = targets
        .iter()
        .filter(|target| target.sponsor_id == sponsor_id)
        .map(|target| (target.campaign_id, target))
        .collect();

    let mut totals = SponsorDayTotals::default();
    for row in usage.iter().filter(|row| row.sponsor_id == sponsor_id) {
        totals.valid_renders = totals
            .valid_renders
            .checked_add(row.valid_renders)
            .context("daily renders overflow i64")?;
        totals.valid_viewables = totals
            .valid_viewables
            .checked_add(row.valid_viewables)
            .context("daily viewables overflow i64")?;
        totals.confirmed_clicks = totals
            .confirmed_clicks
            .checked_add(row.confirmed_clicks)
            .context("daily clicks overflow i64")?;

        let Some(target) = rates.get(&row.campaign_id) else {
            continue;
        };
        let spend = campaign_spend_minor(
            &target.pricing_model,
            row.valid_viewables,
            row.confirmed_clicks,
            target.unit_rate_minor,
        )?;
        totals.spend_minor = totals
            .spend_minor
            .checked_add(spend)
            .context("daily spend overflows i64 minor units")?;
    }
    Ok(totals)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FrozenSponsorDay {
    tenant_id: TenantId,
    shop_id: i64,
    sponsor_id: i64,
    billing_day: NaiveDate,
    gross_minor: i64,
    currency: String,
}

fn allocate_pro_rata(total: i64, weights: &[i64]) -> anyhow::Result<Vec<i64>> {
    if total < 0 || weights.iter().any(|weight| *weight < 0) {
        anyhow::bail!("pro-rata allocations and weights cannot be negative");
    }
    if total == 0 {
        return Ok(vec![0; weights.len()]);
    }
    let weight_total = weights.iter().try_fold(0_i128, |sum, weight| {
        sum.checked_add(i128::from(*weight))
            .context("campaign spend weights overflow i128")
    })?;
    if weight_total == 0 || i128::from(total) > weight_total {
        anyhow::bail!("pro-rata total exceeds the available campaign spend weights");
    }

    let mut allocations = Vec::with_capacity(weights.len());
    let mut remainders = Vec::with_capacity(weights.len());
    for (index, weight) in weights.iter().enumerate() {
        let numerator = i128::from(total) * i128::from(*weight);
        allocations.push(i64::try_from(numerator / weight_total).context("allocation overflow")?);
        remainders.push((numerator % weight_total, index));
    }
    let allocated = allocations.iter().try_fold(0_i64, |sum, value| {
        sum.checked_add(*value)
            .context("allocated spend overflows i64")
    })?;
    let remainder = total
        .checked_sub(allocated)
        .context("pro-rata remainder underflow")?;
    remainders.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
    for (_, index) in remainders
        .into_iter()
        .take(usize::try_from(remainder).context("pro-rata remainder is negative")?)
    {
        let allocation = allocations
            .get_mut(index)
            .context("pro-rata allocation index is valid")?;
        *allocation = allocation
            .checked_add(1)
            .context("pro-rata allocation overflows i64")?;
    }
    Ok(allocations)
}

/// Postgres freezes sponsor-day totals, so pro-rata rate weights allocate those exact totals to
/// campaign rows without inventing additional gross or credits.
fn campaign_spend_rows(
    frozen: &FrozenSponsorDay,
    usage: &[SponsorCampaignDailyUsage],
    targets: &[BillingCloseTarget],
    credits_minor: i64,
    version: u64,
) -> anyhow::Result<Vec<BillingSpendDailyRow>> {
    if frozen.gross_minor < 0 || credits_minor < 0 {
        anyhow::bail!("gross spend and credits cannot be negative");
    }

    let mut campaign_weights: BTreeMap<i64, i64> = BTreeMap::new();
    for row in usage
        .iter()
        .filter(|row| row.sponsor_id == frozen.sponsor_id)
    {
        let weight = match targets
            .iter()
            .find(|target| target.campaign_id == row.campaign_id)
        {
            Some(target) => campaign_spend_minor(
                &target.pricing_model,
                row.valid_viewables,
                row.confirmed_clicks,
                target.unit_rate_minor,
            )?,
            None => 0,
        };
        let campaign_weight = campaign_weights.entry(row.campaign_id).or_insert(0);
        *campaign_weight = campaign_weight
            .checked_add(weight)
            .context("campaign spend weight overflows i64")?;
    }

    let campaign_ids: Vec<i64> = campaign_weights.keys().copied().collect();
    let weights: Vec<i64> = campaign_weights.values().copied().collect();
    let gross_values = allocate_pro_rata(frozen.gross_minor, &weights)?;
    let (credits_values, net_values) = if credits_minor >= frozen.gross_minor {
        let mut credits = gross_values.clone();
        let excess = credits_minor
            .checked_sub(frozen.gross_minor)
            .context("excess credits underflow")?;
        if excess > 0 {
            let first = credits
                .first_mut()
                .context("a credited sponsor-day needs a campaign row")?;
            *first = first
                .checked_add(excess)
                .context("campaign credits overflow i64")?;
        }
        (credits, vec![0; gross_values.len()])
    } else {
        let net = allocate_pro_rata(
            frozen
                .gross_minor
                .checked_sub(credits_minor)
                .context("net spend underflow")?,
            &gross_values,
        )?;
        let credits = gross_values
            .iter()
            .zip(&net)
            .map(|(gross, net)| {
                gross
                    .checked_sub(*net)
                    .context("campaign credits underflow")
            })
            .collect::<anyhow::Result<Vec<i64>>>()?;
        (credits, net)
    };

    let tenant_id =
        u64::try_from(frozen.tenant_id.as_i64()).context("tenant id must not be negative")?;
    let shop_id = u64::try_from(frozen.shop_id).context("shop id must not be negative")?;
    let sponsor_id = u64::try_from(frozen.sponsor_id).context("sponsor id must not be negative")?;
    let billing_day = days_since_epoch(frozen.billing_day)?;
    let mut rows = Vec::with_capacity(campaign_ids.len());
    for ((campaign_id, gross_minor), (credits_minor, expected_net)) in campaign_ids
        .into_iter()
        .zip(gross_values)
        .zip(credits_values.into_iter().zip(net_values))
    {
        let net_spend_minor = net_spend_minor(gross_minor, credits_minor);
        if net_spend_minor != expected_net {
            anyhow::bail!("campaign net spend allocation is inconsistent");
        }
        rows.push(BillingSpendDailyRow {
            tenant_id,
            shop_id,
            sponsor_id,
            campaign_id: u64::try_from(campaign_id).context("campaign id must not be negative")?,
            billing_day,
            currency: frozen.currency.clone(),
            gross_minor,
            credits_minor,
            net_spend_minor,
            version,
        });
    }
    Ok(rows)
}

async fn late_credits_minor(pool: &PgPool, frozen: &FrozenSponsorDay) -> anyhow::Result<i64> {
    let reference_pattern = format!(
        "late-ivt:{}-{}-{}-%",
        frozen.shop_id,
        frozen.sponsor_id,
        frozen.billing_day.format("%Y-%m-%d")
    );
    let mut tx = sc_db::begin_tenant_tx(pool, frozen.tenant_id).await?;
    let credits = sqlx::query_scalar(
        "SELECT COALESCE(SUM(amount_minor), 0)::BIGINT FROM billing_ledger \
         WHERE tenant_id = $1 AND shop_id = $2 AND sponsor_id = $3 \
           AND entry_type = 'credit' AND reference_id LIKE $4",
    )
    .bind(frozen.tenant_id.as_i64())
    .bind(frozen.shop_id)
    .bind(frozen.sponsor_id)
    .bind(reference_pattern)
    .fetch_one(&mut *tx)
    .await
    .context("sum late-IVT ledger credits")?;
    tx.commit().await.context("commit late-IVT credit read")?;
    Ok(credits)
}

fn next_spend_version() -> anyhow::Result<u64> {
    let now = u64::try_from(Utc::now().timestamp_millis())
        .context("Unix millisecond spend version must not be negative")?;
    let mut observed = LAST_SPEND_VERSION.load(Ordering::Relaxed);
    loop {
        let next = now.max(observed.saturating_add(1));
        match LAST_SPEND_VERSION.compare_exchange_weak(
            observed,
            next,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return Ok(next),
            Err(actual) => observed = actual,
        }
    }
}

async fn try_sync_frozen_spend(
    pool: &PgPool,
    client: &Client,
    frozen: &FrozenSponsorDay,
    usage: &[SponsorCampaignDailyUsage],
    targets: &[BillingCloseTarget],
) -> anyhow::Result<usize> {
    let credits_minor = late_credits_minor(pool, frozen).await?;
    let version = next_spend_version()?;
    let rows = campaign_spend_rows(frozen, usage, targets, credits_minor, version)?;
    upsert_billing_spend_daily(client, &rows).await
}

fn log_spend_sync_error(frozen: &FrozenSponsorDay, error: anyhow::Error) {
    tracing::warn!(
        %error,
        tenant_id = frozen.tenant_id.as_i64(),
        shop_id = frozen.shop_id,
        sponsor_id = frozen.sponsor_id,
        billing_day = %frozen.billing_day,
        "could not sync verified billing spend to ClickHouse; the frozen Postgres billing records are unchanged and the next tick will retry"
    );
}

async fn sync_frozen_spend(
    pool: &PgPool,
    client: &Client,
    frozen: &FrozenSponsorDay,
    usage: &[SponsorCampaignDailyUsage],
    targets: &[BillingCloseTarget],
) {
    if let Err(error) = try_sync_frozen_spend(pool, client, frozen, usage, targets).await {
        log_spend_sync_error(frozen, error);
    }
}

fn usage_before_late_findings(
    current: &[SponsorCampaignDailyUsage],
    deltas: &[LateSivtDelta],
    frozen: &FrozenSponsorDay,
) -> anyhow::Result<Vec<SponsorCampaignDailyUsage>> {
    let mut usage = current.to_vec();
    for delta in deltas
        .iter()
        .filter(|delta| delta.sponsor_id == frozen.sponsor_id)
    {
        if let Some(row) = usage
            .iter_mut()
            .find(|row| row.sponsor_id == delta.sponsor_id && row.campaign_id == delta.campaign_id)
        {
            row.valid_viewables = row
                .valid_viewables
                .checked_add(delta.late_viewables)
                .context("restored viewables overflow i64")?;
            row.confirmed_clicks = row
                .confirmed_clicks
                .checked_add(delta.late_clicks)
                .context("restored clicks overflow i64")?;
        } else {
            usage.push(SponsorCampaignDailyUsage {
                tenant_id: delta.tenant_id,
                shop_id: delta.shop_id,
                sponsor_id: delta.sponsor_id,
                campaign_id: delta.campaign_id,
                billing_day: frozen.billing_day,
                valid_renders: 0,
                valid_viewables: delta.late_viewables,
                confirmed_clicks: delta.late_clicks,
            });
        }
    }
    Ok(usage)
}

async fn sync_late_credit_spend(
    pool: &PgPool,
    client: &Client,
    frozen: &FrozenSponsorDay,
    shop_time_zone: &str,
    targets: &[BillingCloseTarget],
    deltas: &[LateSivtDelta],
) {
    let result = async {
        let current = query_verified_sponsor_usage(
            client,
            frozen.tenant_id,
            frozen.shop_id,
            shop_time_zone,
            frozen.billing_day,
        )
        .await?;
        let usage = usage_before_late_findings(&current, deltas, frozen)?;
        try_sync_frozen_spend(pool, client, frozen, &usage, targets).await?;
        Ok::<(), anyhow::Error>(())
    }
    .await;
    if let Err(error) = result {
        log_spend_sync_error(frozen, error);
    }
}

/// Freezes every shop-day whose local midnights (plus the close delay) have passed.
///
/// The targets, the shop time zones and the due state are read in Postgres, which is committed
/// before any ClickHouse call so no transaction is ever held across network I/O. Exactly one
/// usage read runs per due shop-day, however many sponsors it has; verified spend writes happen
/// only after the Postgres snapshot commits and are retried on later ticks after a failure.
pub async fn close_due_days(pool: &PgPool, client: &Client) -> anyhow::Result<BillingTick> {
    close_due_days_at(pool, client, Utc::now()).await
}

/// Time-injected form of [`close_due_days`] so live tests can exercise exact close instants.
pub async fn close_due_days_at(
    pool: &PgPool,
    client: &Client,
    now_utc: DateTime<Utc>,
) -> anyhow::Result<BillingTick> {
    close_due_days_with(pool, client, now_utc, BillingCloseOptions::default()).await
}

/// [`close_due_days_at`] with the SIVT gate made explicit, so a test can prove both the gated and
/// the ungated path without ever disabling the gate in production.
pub async fn close_due_days_with(
    pool: &PgPool,
    client: &Client,
    now_utc: DateTime<Utc>,
    options: BillingCloseOptions,
) -> anyhow::Result<BillingTick> {
    let targets = load_billing_close_targets(pool).await?;
    let mut tick = BillingTick::default();
    if targets.is_empty() {
        return Ok(tick);
    }

    let shops =
        chronological_due_days(due_shop_days(pool, now_utc, BILLING_DAY_CLOSE_DELAY).await?);

    for shop in &shops {
        let tenant_id = TenantId(shop.tenant_id);
        let shop_targets: Vec<BillingCloseTarget> = targets
            .iter()
            .filter(|target| target.tenant_id == shop.tenant_id && target.shop_id == shop.shop_id)
            .cloned()
            .collect();
        if shop_targets.is_empty() {
            continue;
        }
        tick.shops_due += 1;

        if options.require_sivt_complete
            && !is_sivt_complete_for_day(pool, tenant_id, shop.shop_id, shop.billing_day).await?
        {
            tracing::info!(
                tenant_id = shop.tenant_id,
                shop_id = shop.shop_id,
                billing_day = %shop.billing_day,
                "nightly SIVT has not completed for this shop-day; the billing close waits"
            );
            tick.shops_awaiting_sivt += 1;
            continue;
        }

        let mut pending: Vec<(i64, String)> = Vec::new();
        let mut closed: Vec<FrozenSponsorDay> = Vec::new();
        for sponsor_id in sponsor_ids(&shop_targets) {
            let already =
                get_usage_snapshot(pool, tenant_id, shop.shop_id, sponsor_id, shop.billing_day)
                    .await?;
            if let Some(snapshot) = already {
                tick.sponsors_already_closed += 1;
                closed.push(FrozenSponsorDay {
                    tenant_id,
                    shop_id: shop.shop_id,
                    sponsor_id,
                    billing_day: shop.billing_day,
                    gross_minor: snapshot.spend_minor,
                    currency: snapshot.currency,
                });
                continue;
            }

            let sponsor_targets: Vec<BillingCloseTarget> = shop_targets
                .iter()
                .filter(|target| target.sponsor_id == sponsor_id)
                .cloned()
                .collect();
            let Some(currency) = closing_currency(&sponsor_targets) else {
                tracing::error!(
                    shop_id = shop.shop_id,
                    tenant_id = shop.tenant_id,
                    sponsor_id,
                    "campaigns of one sponsor disagree on currency; skipping its billing close"
                );
                continue;
            };
            pending.push((sponsor_id, currency));
        }
        if pending.is_empty() && closed.is_empty() {
            continue;
        }

        let usage = query_verified_sponsor_usage(
            client,
            tenant_id,
            shop.shop_id,
            &shop.time_zone,
            shop.billing_day,
        )
        .await?;

        for frozen in &closed {
            sync_frozen_spend(pool, client, frozen, &usage, &shop_targets).await;
        }

        for (sponsor_id, currency) in pending {
            // Skip sponsors with no verified events for this day: `sc_billing_close_targets()`
            // includes paused/exhausted/completed campaigns, and freezing empty rows would bloat
            // `usage_snapshots` forever or permanently lock in zeros if `event-sink` lags.
            if !usage.iter().any(|row| row.sponsor_id == sponsor_id) {
                continue;
            }

            let totals = sponsor_day_totals(&usage, &shop_targets, sponsor_id)?;

            // Over-delivery is always free (`docs/AD-SERVING.md` §1): a campaign that served more
            // than it bought is billed for its budget and no more. Both terms are `i64` minor
            // units, and `clamp_day_spend` is pure integer arithmetic.
            let budget_minor =
                sponsor_budget_minor(pool, tenant_id, shop.shop_id, sponsor_id).await?;
            let prior_billed_minor =
                prior_billed_spend_minor(pool, tenant_id, shop.shop_id, sponsor_id).await?;
            let billable_spend_minor =
                clamp_day_spend(totals.spend_minor, budget_minor, prior_billed_minor);

            let frozen = freeze_daily_usage_snapshot(
                pool,
                tenant_id,
                &CloseSponsorDayInput {
                    shop_id: shop.shop_id,
                    sponsor_id,
                    billing_day: shop.billing_day,
                    valid_renders: totals.valid_renders,
                    valid_viewables: totals.valid_viewables,
                    confirmed_clicks: totals.confirmed_clicks,
                    spend_minor: billable_spend_minor,
                    currency: currency.clone(),
                },
            )
            .await?;
            if frozen {
                tick.sponsors_closed += 1;
                let transition = BillingDayState::Closing
                    .transition(BillingDayEvent::FreezeSnapshot)
                    .map_err(|error| anyhow::anyhow!(error.to_string()))?;
                record_billing_day_closure(
                    pool,
                    tenant_id,
                    shop.shop_id,
                    sponsor_id,
                    shop.billing_day,
                    BillingDayState::Closing.as_str(),
                    transition.as_str(),
                    BillingDayEvent::FreezeSnapshot.as_str(),
                )
                .await?;
            } else {
                tick.sponsors_already_closed += 1;
            }

            let snapshot =
                get_usage_snapshot(pool, tenant_id, shop.shop_id, sponsor_id, shop.billing_day)
                    .await?
                    .ok_or_else(|| {
                        anyhow::anyhow!("the frozen usage snapshot must exist after close")
                    })?;
            let frozen_day = FrozenSponsorDay {
                tenant_id,
                shop_id: shop.shop_id,
                sponsor_id,
                billing_day: shop.billing_day,
                gross_minor: snapshot.spend_minor,
                currency: snapshot.currency,
            };
            sync_frozen_spend(pool, client, &frozen_day, &usage, &shop_targets).await;
        }
    }

    Ok(tick)
}

/// Issues an append-only `billing_ledger` credit for SIVT findings discovered *after* a
/// sponsor-day was frozen.
///
/// `usage_snapshots` is never touched (`AGENTS.md` §4): the snapshot keeps the amount the sponsor
/// was billed, and the credit is the only correction. The reference is deterministic
/// (`late-ivt:{shop}-{sponsor}-{day}-v{rule_version}`) and `append_ledger_credit` is idempotent on
/// it, so a worker restart or a concurrent tick can never double-credit.
pub async fn issue_late_ivt_credits_at(
    pool: &PgPool,
    client: &Client,
    now_utc: DateTime<Utc>,
    lookback_days: i64,
) -> anyhow::Result<LateCreditTick> {
    let targets = load_billing_close_targets(pool).await?;
    if targets.is_empty() {
        return Ok(LateCreditTick::default());
    }
    let shops = due_shop_days(pool, now_utc, BILLING_DAY_CLOSE_DELAY).await?;
    // The lookback walks back from the newest completed local day, so one row per shop is enough;
    // the catch-up window would otherwise re-examine the same days up to `CATCH_UP_DAYS` times.
    let mut newest_per_shop: BTreeMap<(i64, i64), DueShop> = BTreeMap::new();
    for day in chronological_due_days(shops) {
        newest_per_shop.insert((day.tenant_id, day.shop_id), day);
    }
    let mut tick = LateCreditTick::default();

    for shop in newest_per_shop.into_values() {
        let shop_targets: Vec<BillingCloseTarget> = targets
            .iter()
            .filter(|target| target.tenant_id == shop.tenant_id && target.shop_id == shop.shop_id)
            .cloned()
            .collect();
        if shop_targets.is_empty() {
            continue;
        }
        let tenant_id = TenantId(shop.tenant_id);

        for offset in 0..lookback_days.max(1) {
            let Some(day) = shop
                .billing_day
                .checked_sub_signed(chrono::Duration::days(offset))
            else {
                continue;
            };
            let mut frozen_sponsors: Vec<(i64, i64, String, DateTime<Utc>)> = Vec::new();
            for sponsor_id in sponsor_ids(&shop_targets) {
                let Some(snapshot) =
                    get_usage_snapshot(pool, tenant_id, shop.shop_id, sponsor_id, day).await?
                else {
                    continue;
                };
                frozen_sponsors.push((
                    sponsor_id,
                    snapshot.spend_minor,
                    snapshot.currency,
                    snapshot.frozen_at,
                ));
            }
            if frozen_sponsors.is_empty() {
                continue;
            }
            tick.days_checked += 1;

            for (sponsor_id, frozen_spend_minor, currency, frozen_at) in frozen_sponsors {
                // Only labels created *after* the freeze are late findings: anything labelled
                // before it was already excluded from the frozen counters.
                let deltas = query_late_sivt_delta(
                    client,
                    tenant_id,
                    shop.shop_id,
                    &shop.time_zone,
                    day,
                    frozen_at,
                )
                .await?;
                if deltas.is_empty() {
                    continue;
                }

                let sponsor_targets: Vec<&BillingCloseTarget> = shop_targets
                    .iter()
                    .filter(|target| target.sponsor_id == sponsor_id)
                    .collect();
                let mut credit_minor: i64 = 0;
                for delta in deltas.iter().filter(|delta| delta.sponsor_id == sponsor_id) {
                    let Some(target) = sponsor_targets
                        .iter()
                        .find(|target| target.campaign_id == delta.campaign_id)
                    else {
                        continue;
                    };
                    let campaign_credit = campaign_spend_minor(
                        &target.pricing_model,
                        delta.late_viewables,
                        delta.late_clicks,
                        target.unit_rate_minor,
                    )?;
                    credit_minor = credit_minor
                        .checked_add(campaign_credit)
                        .context("late-IVT credit overflows i64 minor units")?;
                }

                // A credit can never refund more than the day actually billed: a budget-capped day
                // was already discounted, so the correction is bounded by the frozen spend.
                let credit_minor = credit_minor.min(frozen_spend_minor).max(0);
                if credit_minor == 0 {
                    continue;
                }

                let reference = late_ivt_reference(shop.shop_id, sponsor_id, day, RULE_VERSION);
                append_ledger_credit(
                    pool,
                    tenant_id,
                    shop.shop_id,
                    sponsor_id,
                    credit_minor,
                    &currency,
                    &reference,
                    &format!("late SIVT finding for {day} (rule v{RULE_VERSION})"),
                )
                .await?;
                // The ledger holds the money; the closure trail holds the state change, so an
                // auditor can see the day move Frozen -> Credited without reading the ledger.
                record_billing_day_closure(
                    pool,
                    tenant_id,
                    shop.shop_id,
                    sponsor_id,
                    day,
                    BillingDayState::Frozen.as_str(),
                    BillingDayState::Credited.as_str(),
                    BillingDayEvent::IssueLateCredit.as_str(),
                )
                .await?;
                tick.credits_issued += 1;
                tick.credited_minor = tick
                    .credited_minor
                    .checked_add(credit_minor)
                    .context("total late-IVT credit overflows i64 minor units")?;

                let frozen_day = FrozenSponsorDay {
                    tenant_id,
                    shop_id: shop.shop_id,
                    sponsor_id,
                    billing_day: day,
                    gross_minor: frozen_spend_minor,
                    currency,
                };
                sync_late_credit_spend(
                    pool,
                    client,
                    &frozen_day,
                    &shop.time_zone,
                    &shop_targets,
                    &deltas,
                )
                .await;
            }
        }
    }

    Ok(tick)
}

pub async fn run_billing_loop(
    pool: PgPool,
    client: Client,
    interval: Duration,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                match close_due_days(&pool, &client).await {
                    Ok(tick) => tracing::info!(
                        shops_due = tick.shops_due,
                        sponsors_closed = tick.sponsors_closed,
                        already_closed = tick.sponsors_already_closed,
                        awaiting_sivt = tick.shops_awaiting_sivt,
                        "billing close tick complete"
                    ),
                    Err(error) => tracing::error!(%error, "billing close tick failed"),
                }
                match issue_late_ivt_credits_at(&pool, &client, Utc::now(), LATE_IVT_LOOKBACK_DAYS)
                    .await
                {
                    Ok(tick) => tracing::info!(
                        days_checked = tick.days_checked,
                        credits_issued = tick.credits_issued,
                        credited_minor = tick.credited_minor,
                        "late-IVT credit tick complete"
                    ),
                    Err(error) => tracing::error!(%error, "late-IVT credit tick failed"),
                }
            }
            result = shutdown.changed() => {
                if result.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
    }
    tracing::info!("billing close loop stopped");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(campaign_id: i64, sponsor_id: i64, model: &str, rate: i64) -> BillingCloseTarget {
        BillingCloseTarget {
            tenant_id: 1,
            shop_id: 2,
            time_zone: "Europe/Prague".to_string(),
            sponsor_id,
            campaign_id,
            pricing_model: model.to_string(),
            unit_rate_minor: rate,
            currency: "CZK".to_string(),
        }
    }

    fn usage(
        sponsor_id: i64,
        campaign_id: i64,
        renders: i64,
        viewables: i64,
        clicks: i64,
    ) -> SponsorCampaignDailyUsage {
        SponsorCampaignDailyUsage {
            tenant_id: TenantId(1),
            shop_id: 2,
            sponsor_id,
            campaign_id,
            billing_day: NaiveDate::from_ymd_opt(2026, 12, 14).expect("date"),
            valid_renders: renders,
            valid_viewables: viewables,
            confirmed_clicks: clicks,
        }
    }

    #[test]
    fn the_close_delay_is_the_documented_six_hours() {
        assert_eq!(BILLING_DAY_CLOSE_DELAY.as_secs(), 6 * 60 * 60);
    }

    #[test]
    fn each_campaign_is_priced_at_its_own_rate_then_summed_per_sponsor_day() {
        let targets = [
            target(10, 3, "cpc", 450),
            target(11, 3, "cpm", 2_500),
            target(12, 4, "cpc", 100),
        ];
        let rows = [
            usage(3, 10, 8, 6, 10),
            usage(3, 11, 20, 1_500, 0),
            usage(4, 12, 5, 5, 99),
        ];

        let totals = sponsor_day_totals(&rows, &targets, 3).expect("totals");

        assert_eq!(totals.confirmed_clicks, 10);
        assert_eq!(totals.valid_viewables, 1_506);
        assert_eq!(totals.valid_renders, 28);
        assert_eq!(
            totals.spend_minor, 8_250,
            "10 clicks at 450 plus 1,500 viewables at 2,500 per 1,000, in integer minor units"
        );
    }

    #[test]
    fn usage_without_a_close_target_is_recorded_but_never_priced() {
        let targets = [target(10, 3, "cpc", 450)];
        let rows = [usage(3, 10, 1, 1, 2), usage(3, 99, 7, 5, 4)];

        let totals = sponsor_day_totals(&rows, &targets, 3).expect("totals");

        assert_eq!(
            totals.confirmed_clicks, 6,
            "the unknown campaign still happened"
        );
        assert_eq!(totals.valid_renders, 8);
        assert_eq!(
            totals.spend_minor, 900,
            "only the campaign with an agreed rate bills"
        );
    }

    #[test]
    fn each_sponsor_day_closes_in_its_own_single_currency() {
        let shared = [target(10, 3, "cpc", 450), target(11, 3, "cpm", 2_500)];
        assert_eq!(closing_currency(&shared), Some("CZK".to_string()));
        assert_eq!(closing_currency(&[]), None);

        let mut eur_same_sponsor = target(11, 3, "cpm", 2_500);
        eur_same_sponsor.currency = "EUR".to_string();
        assert_eq!(
            closing_currency(&[target(10, 3, "cpc", 450), eur_same_sponsor]),
            None,
            "one sponsor's campaigns priced in different currencies cannot share one snapshot row"
        );

        let mut eur_other_sponsor = target(12, 4, "cpc", 300);
        eur_other_sponsor.currency = "EUR".to_string();
        let shop_targets = [target(10, 3, "cpc", 450), eur_other_sponsor];
        let sponsor_3: Vec<_> = shop_targets
            .iter()
            .filter(|t| t.sponsor_id == 3)
            .cloned()
            .collect();
        let sponsor_4: Vec<_> = shop_targets
            .iter()
            .filter(|t| t.sponsor_id == 4)
            .cloned()
            .collect();
        assert_eq!(closing_currency(&sponsor_3), Some("CZK".to_string()));
        assert_eq!(closing_currency(&sponsor_4), Some("EUR".to_string()));
    }

    #[test]
    fn sponsor_ids_are_unique_per_shop_day() {
        let targets = [
            target(10, 3, "cpc", 450),
            target(11, 3, "cpm", 2_500),
            target(12, 4, "flat", 0),
        ];
        assert_eq!(sponsor_ids(&targets), vec![3, 4]);
    }

    fn due_day(shop_id: i64, billing_day: NaiveDate, due: bool) -> DueShop {
        DueShop {
            tenant_id: 1,
            shop_id,
            time_zone: "Europe/Prague".to_string(),
            billing_day,
            due,
        }
    }

    #[test]
    fn the_catch_up_window_closes_unclosed_days_in_ascending_order() {
        let three_days_ago = NaiveDate::from_ymd_opt(2026, 7, 7).expect("date");
        let yesterday = NaiveDate::from_ymd_opt(2026, 7, 9).expect("date");

        let pass = chronological_due_days(vec![
            due_day(2, yesterday, true),
            due_day(2, three_days_ago, true),
        ]);

        assert_eq!(
            pass.iter().map(|shop| shop.billing_day).collect::<Vec<_>>(),
            vec![three_days_ago, yesterday],
            "the older day is closed before the newer one"
        );
        assert_eq!(pass.len(), 2);
    }

    fn frozen(gross_minor: i64) -> FrozenSponsorDay {
        FrozenSponsorDay {
            tenant_id: TenantId(1),
            shop_id: 2,
            sponsor_id: 3,
            billing_day: NaiveDate::from_ymd_opt(2026, 12, 14).expect("date"),
            gross_minor,
            currency: "CZK".to_string(),
        }
    }

    #[test]
    fn spend_versions_are_strictly_monotonic_within_the_worker() {
        let first = next_spend_version().expect("first version");
        let second = next_spend_version().expect("second version");
        assert!(second > first);
    }

    #[test]
    fn late_ivt_credits_reduce_net_spend_and_excess_credits_clamp_to_zero() {
        let targets = [target(10, 3, "cpc", 500)];
        let usage = [usage(3, 10, 0, 0, 20)];

        let rows = campaign_spend_rows(&frozen(10_000), &usage, &targets, 2_500, 2)
            .expect("credited spend rows");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].gross_minor, 10_000);
        assert_eq!(rows[0].credits_minor, 2_500);
        assert_eq!(rows[0].net_spend_minor, 7_500);
        assert_eq!(rows[0].version, 2);

        let excess = campaign_spend_rows(&frozen(10_000), &usage, &targets, 12_500, 3)
            .expect("excess credit rows");
        assert_eq!(excess[0].credits_minor, 12_500);
        assert_eq!(excess[0].net_spend_minor, 0);
        assert!(excess[0].version > rows[0].version);
    }

    #[test]
    fn campaign_allocations_preserve_the_frozen_and_credited_sponsor_totals() {
        let targets = [target(10, 3, "cpc", 450), target(11, 3, "cpm", 2_500)];
        let usage = [usage(3, 10, 0, 0, 2), usage(3, 11, 0, 400, 0)];

        let rows = campaign_spend_rows(&frozen(1_000), &usage, &targets, 250, 4)
            .expect("allocated spend rows");

        assert_eq!(
            rows.iter().map(|row| row.gross_minor).sum::<i64>(),
            1_000,
            "the budget-capped snapshot remains the gross source of truth"
        );
        assert_eq!(rows.iter().map(|row| row.credits_minor).sum::<i64>(), 250);
        assert_eq!(rows.iter().map(|row| row.net_spend_minor).sum::<i64>(), 750);
        assert!(rows.iter().all(|row| row.version == 4));
        assert!(rows
            .iter()
            .all(|row| row.net_spend_minor == net_spend_minor(row.gross_minor, row.credits_minor)));
    }

    #[test]
    fn late_delta_restores_the_original_campaign_pricing_weights() {
        let current = [usage(3, 10, 0, 2, 1)];
        let deltas = [LateSivtDelta {
            tenant_id: TenantId(1),
            shop_id: 2,
            sponsor_id: 3,
            campaign_id: 10,
            late_viewables: 3,
            late_clicks: 2,
        }];

        let restored = usage_before_late_findings(&current, &deltas, &frozen(1_000))
            .expect("restore original usage");
        assert_eq!(restored[0].valid_viewables, 5);
        assert_eq!(restored[0].confirmed_clicks, 3);
    }

    #[test]
    fn the_catch_up_window_skips_days_that_are_not_due_and_repeats() {
        let day = NaiveDate::from_ymd_opt(2026, 7, 9).expect("date");
        let pass = chronological_due_days(vec![
            due_day(2, day, true),
            due_day(2, day, true),
            due_day(3, day, false),
        ]);
        assert_eq!(pass.len(), 1, "one row per shop-day");
        assert_eq!(pass[0].shop_id, 2);
        assert_eq!(CATCH_UP_DAYS, 7);
    }
}
