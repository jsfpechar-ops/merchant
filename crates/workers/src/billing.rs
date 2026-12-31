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
    query_late_sivt_delta, query_verified_sponsor_usage, SponsorCampaignDailyUsage,
};
use sc_analytics::billing_spend::{
    days_since_epoch, upsert_billing_spend_daily, BillingSpendDailyRow,
};
use sc_core::limits::BILLING_DAY_CLOSE_DELAY;
use sc_core::state_machines::{BillingDayEvent, BillingDayState};
use sc_core::TenantId;
use sc_db::repos::billing::{
    append_campaign_ledger_credit, append_ledger_credit, campaign_late_ivt_reference,
    campaign_spend_minor, freeze_sponsor_day_with_campaigns, get_usage_snapshot,
    late_ivt_reference, list_campaign_billing_spend_for_shop,
    list_campaign_usage_snapshots_for_day, load_billing_close_targets, BillingCloseTarget,
    CampaignBillingSpendRow, CampaignDayCloseInput, CloseSponsorDayWithCampaignsInput,
};
use sc_db::repos::invoices::record_billing_day_closure;
use sc_db::repos::traffic_quality::is_sivt_complete_for_day;
use sqlx::PgPool;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;
use tokio::sync::watch;

use crate::sivt::RULE_VERSION;

pub const DEFAULT_BILLING_INTERVAL_SECS: u64 = 60 * 60;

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

/// The per-campaign close of one sponsor-day, ready for `freeze_sponsor_day_with_campaigns`.
///
/// Every close target of the sponsor on this shop appears, including campaigns with no usage that
/// day, so a zero-delivery campaign still records its zero detail. Usage attributed to a campaign
/// that is no longer a target stays in the unpriced counters and never adds spend.
pub fn build_sponsor_day_close_input(
    shop_id: i64,
    sponsor_id: i64,
    billing_day: NaiveDate,
    currency: &str,
    usage: &[SponsorCampaignDailyUsage],
    targets: &[BillingCloseTarget],
) -> anyhow::Result<CloseSponsorDayWithCampaignsInput> {
    let currency = currency.trim().to_uppercase();
    let mut campaign_targets: Vec<&BillingCloseTarget> = targets
        .iter()
        .filter(|target| target.shop_id == shop_id && target.sponsor_id == sponsor_id)
        .collect();
    campaign_targets.sort_by_key(|target| target.campaign_id);
    if campaign_targets
        .windows(2)
        .any(|pair| pair[0].campaign_id == pair[1].campaign_id)
    {
        anyhow::bail!("a campaign appears twice among the billing close targets");
    }
    let target_ids: HashSet<i64> = campaign_targets
        .iter()
        .map(|target| target.campaign_id)
        .collect();

    let mut counts: HashMap<i64, (i64, i64, i64)> = HashMap::new();
    for row in usage.iter().filter(|row| row.sponsor_id == sponsor_id) {
        let entry = counts.entry(row.campaign_id).or_default();
        entry.0 = entry
            .0
            .checked_add(row.valid_renders)
            .context("daily renders overflow i64")?;
        entry.1 = entry
            .1
            .checked_add(row.valid_viewables)
            .context("daily viewables overflow i64")?;
        entry.2 = entry
            .2
            .checked_add(row.confirmed_clicks)
            .context("daily clicks overflow i64")?;
    }

    let mut campaigns = Vec::with_capacity(campaign_targets.len());
    for target in &campaign_targets {
        let target_currency = target.currency.trim().to_uppercase();
        if target_currency != currency {
            anyhow::bail!(
                "campaign {} is priced in {target_currency}, not {currency}",
                target.campaign_id
            );
        }
        let (valid_renders, valid_viewables, confirmed_clicks) = counts
            .get(&target.campaign_id)
            .copied()
            .unwrap_or((0, 0, 0));
        campaigns.push(CampaignDayCloseInput {
            campaign_id: target.campaign_id,
            valid_renders,
            valid_viewables,
            confirmed_clicks,
            verified_gross_minor: campaign_spend_minor(
                &target.pricing_model,
                valid_viewables,
                confirmed_clicks,
                target.unit_rate_minor,
            )?,
            currency: target_currency,
        });
    }

    let mut unpriced_renders: i64 = 0;
    let mut unpriced_viewables: i64 = 0;
    let mut unpriced_clicks: i64 = 0;
    for (campaign_id, (renders, viewables, clicks)) in &counts {
        if target_ids.contains(campaign_id) {
            continue;
        }
        unpriced_renders = unpriced_renders
            .checked_add(*renders)
            .context("unpriced renders overflow i64")?;
        unpriced_viewables = unpriced_viewables
            .checked_add(*viewables)
            .context("unpriced viewables overflow i64")?;
        unpriced_clicks = unpriced_clicks
            .checked_add(*clicks)
            .context("unpriced clicks overflow i64")?;
    }

    Ok(CloseSponsorDayWithCampaignsInput {
        shop_id,
        sponsor_id,
        billing_day,
        currency,
        campaigns,
        unpriced_renders,
        unpriced_viewables,
        unpriced_clicks,
    })
}

/// Freezes every shop-day whose local midnights (plus the close delay) have passed.
///
/// The targets, the shop time zones and the due state are read in Postgres, which is committed
/// before any ClickHouse call so no transaction is ever held across network I/O. Exactly one
/// ClickHouse query runs per due shop-day, however many sponsors it has.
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
        for sponsor_id in sponsor_ids(&shop_targets) {
            let already =
                get_usage_snapshot(pool, tenant_id, shop.shop_id, sponsor_id, shop.billing_day)
                    .await?;
            if already.is_some() {
                tick.sponsors_already_closed += 1;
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
        if pending.is_empty() {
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

        let mut shop_frozen = false;
        for (sponsor_id, currency) in pending {
            // Skip sponsors with no verified events for this day: `sc_billing_close_targets()`
            // includes paused/exhausted/completed campaigns, and freezing empty rows would bloat
            // `usage_snapshots` forever or permanently lock in zeros if `event-sink` lags.
            if !usage.iter().any(|row| row.sponsor_id == sponsor_id) {
                continue;
            }

            // Over-delivery is always free (`docs/AD-SERVING.md` §1): each campaign is capped at its
            // own `budget_minor` less what its own earlier days billed. Budgets are never pooled
            // across a sponsor's campaigns.
            let input = build_sponsor_day_close_input(
                shop.shop_id,
                sponsor_id,
                shop.billing_day,
                &currency,
                &usage,
                &shop_targets,
            )?;
            let frozen = freeze_sponsor_day_with_campaigns(pool, tenant_id, &input).await?;
            if frozen {
                tick.sponsors_closed += 1;
                shop_frozen = true;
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
        }

        if shop_frozen {
            if let Err(error) =
                sync_billing_spend_for_shop(pool, client, tenant_id, shop.shop_id, shop.billing_day)
                    .await
            {
                tracing::warn!(
                    %error,
                    tenant_id = tenant_id.as_i64(),
                    shop_id = shop.shop_id,
                    billing_day = %shop.billing_day,
                    "failed to sync billing spend to ClickHouse after close; will retry on catch-up"
                );
            }
        }
    }

    Ok(tick)
}

/// Issues an append-only `billing_ledger` credit for SIVT findings discovered *after* a
/// sponsor-day was frozen.
///
/// `usage_snapshots` is never touched (`AGENTS.md` §4): the snapshot keeps the amount the sponsor
/// was billed, and the credit is the only correction. Days with campaign detail are credited per
/// campaign, capped at that campaign's own `billed_gross_minor`; legacy sponsor-only days keep the
/// sponsor-level `late-ivt:{shop}-{sponsor}-{day}-v{rule_version}` credit. Every reference is
/// deterministic and the append is idempotent on it, so a worker restart or a concurrent tick can
/// never double-credit.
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
        let mut earliest_credited: Option<NaiveDate> = None;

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

                let campaign_snapshots = list_campaign_usage_snapshots_for_day(
                    pool,
                    tenant_id,
                    shop.shop_id,
                    sponsor_id,
                    day,
                )
                .await?;
                let sponsor_targets: Vec<&BillingCloseTarget> = shop_targets
                    .iter()
                    .filter(|target| target.sponsor_id == sponsor_id)
                    .collect();
                if !campaign_snapshots.is_empty() {
                    let mut issued_any = false;
                    for delta in deltas.iter().filter(|delta| delta.sponsor_id == sponsor_id) {
                        let Some(snapshot) = campaign_snapshots
                            .iter()
                            .find(|snapshot| snapshot.campaign_id == delta.campaign_id)
                        else {
                            continue;
                        };
                        let Some(target) = sponsor_targets
                            .iter()
                            .find(|target| target.campaign_id == delta.campaign_id)
                        else {
                            continue;
                        };
                        let raw_credit = campaign_spend_minor(
                            &target.pricing_model,
                            delta.late_viewables,
                            delta.late_clicks,
                            target.unit_rate_minor,
                        )?;
                        // Capped at this campaign's own billed amount: a sibling campaign's spend on the
                        // same day can never pay for a finding on this one.
                        let credit_minor = raw_credit.min(snapshot.billed_gross_minor).max(0);
                        if credit_minor == 0 {
                            continue;
                        }

                        let reference = campaign_late_ivt_reference(
                            shop.shop_id,
                            sponsor_id,
                            delta.campaign_id,
                            day,
                            RULE_VERSION,
                        );
                        append_campaign_ledger_credit(
                            pool,
                            tenant_id,
                            shop.shop_id,
                            sponsor_id,
                            delta.campaign_id,
                            day,
                            credit_minor,
                            &snapshot.currency,
                            &reference,
                            &format!(
                                "late SIVT finding for campaign {} on {day} (rule v{RULE_VERSION})",
                                delta.campaign_id
                            ),
                        )
                        .await?;
                        tick.credits_issued += 1;
                        tick.credited_minor = tick
                            .credited_minor
                            .checked_add(credit_minor)
                            .context("total late-IVT credit overflows i64 minor units")?;
                        issued_any = true;
                        earliest_credited =
                            Some(earliest_credited.map_or(day, |earliest| earliest.min(day)));
                    }
                    if issued_any {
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
                    }
                    continue;
                }

                // Legacy sponsor-only day (frozen before `0024_`): no campaign detail exists, so the
                // credit is capped at the sponsor-level spend it was billed on.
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
                earliest_credited =
                    Some(earliest_credited.map_or(day, |earliest| earliest.min(day)));
                tick.credits_issued += 1;
                tick.credited_minor = tick
                    .credited_minor
                    .checked_add(credit_minor)
                    .context("total late-IVT credit overflows i64 minor units")?;
            }
        }

        if let Some(since_day) = earliest_credited {
            if let Err(error) =
                sync_billing_spend_for_shop(pool, client, tenant_id, shop.shop_id, since_day).await
            {
                tracing::warn!(
                    %error,
                    tenant_id = tenant_id.as_i64(),
                    shop_id = shop.shop_id,
                    billing_day = %since_day,
                    "failed to sync billing spend to ClickHouse after late-IVT credit; will retry on catch-up"
                );
            }
        }
    }

    Ok(tick)
}

/// How many days back the periodic spend sync re-reads. A sync that failed after a close or a credit
/// is repaired within this window, so no manual backfill is needed for a transient ClickHouse outage.
pub const SPEND_SYNC_LOOKBACK_DAYS: i64 = 14;

fn billing_spend_row(row: &CampaignBillingSpendRow) -> anyhow::Result<BillingSpendDailyRow> {
    Ok(BillingSpendDailyRow {
        tenant_id: u64::try_from(row.tenant_id).context("tenant id must be positive")?,
        shop_id: u64::try_from(row.shop_id).context("shop id must be positive")?,
        sponsor_id: u64::try_from(row.sponsor_id).context("sponsor id must be positive")?,
        campaign_id: u64::try_from(row.campaign_id).context("campaign id must be positive")?,
        billing_day: days_since_epoch(row.billing_day)?,
        currency: row.currency.clone(),
        gross_minor: row.gross_minor,
        credits_minor: row.credits_minor,
        net_spend_minor: row.net_spend_minor,
        version: u64::try_from(row.updated_at_ms.max(0))?,
    })
}

/// Copies one shop's exact per-campaign spend from `since_day` onwards into `billing_spend_daily`.
///
/// Idempotent: the row version is the newest freeze or credit time, so re-running the sync writes the
/// same copy, and a later credit writes a higher version that replaces it.
pub async fn sync_billing_spend_for_shop(
    pool: &PgPool,
    client: &Client,
    tenant_id: TenantId,
    shop_id: i64,
    since_day: NaiveDate,
) -> anyhow::Result<usize> {
    let spend = list_campaign_billing_spend_for_shop(pool, tenant_id, shop_id, since_day).await?;
    let rows = spend
        .iter()
        .map(billing_spend_row)
        .collect::<anyhow::Result<Vec<_>>>()?;
    upsert_billing_spend_daily(client, &rows).await
}

/// Syncs every shop with a billable campaign. One failing shop never blocks the others: its error is
/// logged, the remaining shops still sync, and the first error is returned once the pass finishes.
pub async fn sync_recent_billing_spend(
    pool: &PgPool,
    client: &Client,
    now_utc: DateTime<Utc>,
    lookback_days: i64,
) -> anyhow::Result<usize> {
    let since_day = now_utc.date_naive() - chrono::Duration::days(lookback_days.max(1));
    let mut shops: Vec<(i64, i64)> = load_billing_close_targets(pool)
        .await?
        .iter()
        .map(|target| (target.tenant_id, target.shop_id))
        .collect();
    shops.sort_unstable();
    shops.dedup();

    let mut synced = 0;
    let mut first_error: Option<anyhow::Error> = None;
    for (tenant, shop) in shops {
        match sync_billing_spend_for_shop(pool, client, TenantId(tenant), shop, since_day).await {
            Ok(count) => synced += count,
            Err(error) => {
                tracing::warn!(%error, tenant_id = tenant, shop_id = shop, "billing spend sync failed for shop");
                first_error.get_or_insert(error);
            }
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(synced),
    }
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
                match sync_recent_billing_spend(&pool, &client, Utc::now(), SPEND_SYNC_LOOKBACK_DAYS)
                    .await
                {
                    Ok(rows_synced) => tracing::info!(rows_synced, "billing spend sync tick complete"),
                    Err(error) => tracing::error!(%error, "billing spend sync tick failed"),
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

    fn close_day() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 14).expect("date")
    }

    #[test]
    fn every_campaign_of_the_sponsor_gets_a_row_even_without_usage() {
        let targets = [
            target(10, 3, "cpm", 15_000),
            target(11, 3, "cpm", 15_000),
            target(12, 4, "cpc", 100),
        ];
        let rows = [usage(3, 10, 1_000, 1_000, 0)];

        let input = build_sponsor_day_close_input(2, 3, close_day(), "czk", &rows, &targets)
            .expect("close input");

        assert_eq!(input.sponsor_id, 3);
        assert_eq!(input.currency, "CZK");
        assert_eq!(
            input
                .campaigns
                .iter()
                .map(|campaign| campaign.campaign_id)
                .collect::<Vec<_>>(),
            vec![10, 11],
            "the other sponsor's campaign is not in this sponsor-day"
        );
        let idle = &input.campaigns[1];
        assert_eq!(idle.verified_gross_minor, 0);
        assert_eq!(idle.valid_viewables, 0);
        assert_eq!(idle.currency, "CZK");
    }

    #[test]
    fn fixture_one_prices_campaign_a_at_15000_and_leaves_campaign_b_at_zero() {
        let targets = [target(10, 3, "cpm", 15_000), target(11, 3, "cpm", 15_000)];
        let rows = [usage(3, 10, 1_000, 1_000, 0)];

        let input = build_sponsor_day_close_input(2, 3, close_day(), "CZK", &rows, &targets)
            .expect("close input");

        let a = &input.campaigns[0];
        assert_eq!(a.campaign_id, 10);
        assert_eq!(a.valid_renders, 1_000);
        assert_eq!(a.valid_viewables, 1_000);
        assert_eq!(
            a.verified_gross_minor, 15_000,
            "1,000 viewables at 15,000 per 1,000"
        );
        let b = &input.campaigns[1];
        assert_eq!(b.campaign_id, 11);
        assert_eq!(b.valid_viewables, 0);
        assert_eq!(b.verified_gross_minor, 0);
    }

    #[test]
    fn usage_on_an_unknown_campaign_is_counted_as_unpriced_and_never_priced() {
        let targets = [target(10, 3, "cpc", 450)];
        let rows = [usage(3, 10, 1, 0, 2), usage(3, 99, 7, 5, 4)];

        let input = build_sponsor_day_close_input(2, 3, close_day(), "CZK", &rows, &targets)
            .expect("close input");

        assert_eq!(input.campaigns.len(), 1);
        assert_eq!(input.campaigns[0].verified_gross_minor, 900);
        assert_eq!(input.unpriced_renders, 7);
        assert_eq!(input.unpriced_viewables, 5);
        assert_eq!(input.unpriced_clicks, 4);
    }

    #[test]
    fn a_target_in_another_currency_than_the_sponsor_day_is_rejected() {
        let mut eur = target(11, 3, "cpm", 15_000);
        eur.currency = "EUR".to_string();
        let targets = [target(10, 3, "cpc", 450), eur];

        assert!(build_sponsor_day_close_input(2, 3, close_day(), "CZK", &[], &targets).is_err());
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
