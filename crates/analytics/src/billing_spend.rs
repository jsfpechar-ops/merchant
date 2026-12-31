//! Verified campaign-day spend in ClickHouse (`billing_spend_daily`, `0006_`).
//!
//! Postgres `campaign_usage_snapshots.billed_gross_minor` minus the append-only campaign-level
//! `billing_ledger` credits is the only spend source. Rows are copied per campaign-day and never
//! prorated: a settled campaign-day is either exactly present or absent. `ReplacingMergeTree(version)`
//! keeps the newest copy of a campaign-day, and every reader uses `FINAL`, so a re-sync is idempotent
//! and a late credit converges by writing a higher version.

use anyhow::Context;
use chrono::NaiveDate;
use clickhouse::Client;
use sc_core::TenantId;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub const BILLING_SPEND_DAILY_TABLE: &str = "billing_spend_daily";

/// One campaign-day as stored. `billing_day` is days since 1970-01-01, the ClickHouse `Date` wire
/// representation; `currency` is a `FixedString(3)` on the wire.
#[derive(Debug, Clone, PartialEq, Eq, clickhouse::Row, Serialize, Deserialize)]
pub struct BillingSpendDailyRow {
    pub tenant_id: u64,
    pub shop_id: u64,
    pub sponsor_id: u64,
    pub campaign_id: u64,
    pub billing_day: u16,
    #[serde(
        serialize_with = "serialize_currency",
        deserialize_with = "deserialize_currency"
    )]
    pub currency: String,
    pub gross_minor: i64,
    pub credits_minor: i64,
    pub net_spend_minor: i64,
    pub version: u64,
}

fn currency_bytes(currency: &str) -> anyhow::Result<[u8; 3]> {
    if currency.len() != 3 || !currency.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        anyhow::bail!("currency must be a 3-letter ISO-4217 code");
    }
    let bytes = currency.as_bytes();
    Ok([bytes[0], bytes[1], bytes[2]])
}

fn serialize_currency<S: Serializer>(currency: &str, serializer: S) -> Result<S::Ok, S::Error> {
    let bytes = currency_bytes(currency).map_err(serde::ser::Error::custom)?;
    serde::Serialize::serialize(&bytes, serializer)
}

fn deserialize_currency<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let bytes = <[u8; 3]>::deserialize(deserializer)?;
    String::from_utf8(bytes.to_vec()).map_err(serde::de::Error::custom)
}

/// Days since 1970-01-01. Pre-epoch days and days past `u16::MAX` cannot be stored as a `Date`.
pub fn days_since_epoch(billing_day: NaiveDate) -> anyhow::Result<u16> {
    let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).context("the unix epoch is a valid date")?;
    let days = billing_day.signed_duration_since(epoch).num_days();
    u16::try_from(days).context("billing_day must fall between 1970-01-01 and 2149-06-06")
}

/// Net billed spend after credits, floored at zero so an over-credit can never show negative spend.
pub fn net_spend_minor(gross_minor: i64, credits_minor: i64) -> i64 {
    gross_minor.saturating_sub(credits_minor).max(0)
}

/// Rejects a row that could corrupt a sum: negative amounts, a malformed currency, or a stored net
/// that disagrees with `gross - credits`.
pub fn validate_row(row: &BillingSpendDailyRow) -> anyhow::Result<()> {
    anyhow::ensure!(row.gross_minor >= 0, "gross_minor cannot be negative");
    anyhow::ensure!(row.credits_minor >= 0, "credits_minor cannot be negative");
    currency_bytes(&row.currency)?;
    anyhow::ensure!(
        row.net_spend_minor == net_spend_minor(row.gross_minor, row.credits_minor),
        "net_spend_minor must equal gross_minor minus credits_minor, floored at zero"
    );
    Ok(())
}

/// Writes campaign-day rows. Every row is validated before the first byte is sent, so one bad row
/// leaves the table untouched.
pub async fn upsert_billing_spend_daily(
    client: &Client,
    rows: &[BillingSpendDailyRow],
) -> anyhow::Result<usize> {
    for row in rows {
        validate_row(row)?;
    }
    if rows.is_empty() {
        return Ok(0);
    }

    let insert_client = client.clone().with_setting("insert_deduplicate", "1");
    let mut insert = insert_client
        .insert::<BillingSpendDailyRow>(BILLING_SPEND_DAILY_TABLE)
        .await
        .context("prepare the billing_spend_daily insert")?;
    for row in rows {
        insert
            .write(row)
            .await
            .context("write a billing_spend_daily row")?;
    }
    insert
        .end()
        .await
        .context("commit the billing_spend_daily insert")?;
    Ok(rows.len())
}

#[derive(Debug, clickhouse::Row, Deserialize)]
struct CampaignSpendAggregate {
    spend_rows: u64,
    net_total: i64,
}

const CAMPAIGN_SPEND_SQL: &str = "SELECT count() AS spend_rows, \
     sum(billing_spend_daily.net_spend_minor) AS net_total \
     FROM billing_spend_daily FINAL \
     WHERE tenant_id = ? AND shop_id = ? AND campaign_id = ? AND billing_day = toDate(?)";

/// Verified net spend of one campaign-day.
///
/// `None` means no settled row exists yet (unsettled, or a legacy sponsor-only day), which a report
/// must show as unknown rather than zero. A settled zero is `Some(0)`.
pub async fn query_campaign_spend_minor(
    client: &Client,
    tenant_id: TenantId,
    shop_id: i64,
    campaign_id: i64,
    billing_day: NaiveDate,
) -> anyhow::Result<Option<i64>> {
    let tenant = u64::try_from(tenant_id.as_i64()).context("tenant id must be positive")?;
    let shop = u64::try_from(shop_id).context("shop id must be positive")?;
    let campaign = u64::try_from(campaign_id).context("campaign id must be positive")?;
    let day = billing_day.format("%Y-%m-%d").to_string();

    let row = client
        .query(CAMPAIGN_SPEND_SQL)
        .bind(tenant)
        .bind(shop)
        .bind(campaign)
        .bind(day.as_str())
        .fetch_one::<CampaignSpendAggregate>()
        .await
        .context("read the verified spend of one campaign-day")?;

    if row.spend_rows == 0 {
        Ok(None)
    } else {
        Ok(Some(row.net_total))
    }
}

#[derive(Debug, clickhouse::Row, Deserialize)]
struct FreshnessAggregate {
    rows: u64,
    latest_day: String,
}

/// The newest settled `billing_day` for a tenant, optionally scoped to one shop. `None` when nothing
/// has settled yet.
pub async fn query_spend_freshness(
    client: &Client,
    tenant_id: TenantId,
    shop_id: Option<u64>,
) -> anyhow::Result<Option<NaiveDate>> {
    let tenant = u64::try_from(tenant_id.as_i64()).context("tenant id must be positive")?;
    let shop_clause = if shop_id.is_some() {
        " AND shop_id = ?"
    } else {
        ""
    };
    let sql = format!(
        "SELECT count() AS rows, toString(max(billing_day)) AS latest_day \
         FROM billing_spend_daily FINAL WHERE tenant_id = ?{shop_clause}"
    );

    let mut query = client.query(&sql).bind(tenant);
    if let Some(shop) = shop_id {
        query = query.bind(shop);
    }
    let row = query
        .fetch_one::<FreshnessAggregate>()
        .await
        .context("read the spend freshness")?;

    if row.rows == 0 {
        return Ok(None);
    }
    let latest = NaiveDate::parse_from_str(&row.latest_day, "%Y-%m-%d")
        .with_context(|| format!("parse latest settled billing_day {}", row.latest_day))?;
    Ok(Some(latest))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).expect("valid date")
    }

    fn row(gross: i64, credits: i64, currency: &str) -> BillingSpendDailyRow {
        BillingSpendDailyRow {
            tenant_id: 1,
            shop_id: 2,
            sponsor_id: 3,
            campaign_id: 4,
            billing_day: days_since_epoch(date(2026, 12, 14)).expect("days"),
            currency: currency.to_string(),
            gross_minor: gross,
            credits_minor: credits,
            net_spend_minor: net_spend_minor(gross, credits),
            version: 1,
        }
    }

    #[test]
    fn days_since_epoch_counts_from_1970() {
        assert_eq!(days_since_epoch(date(1970, 1, 1)).expect("epoch"), 0);
        assert_eq!(days_since_epoch(date(1970, 1, 2)).expect("day one"), 1);
        assert_eq!(
            days_since_epoch(date(2026, 12, 14)).expect("normal"),
            20_801
        );
    }

    #[test]
    fn days_before_the_epoch_are_rejected() {
        assert!(days_since_epoch(date(1969, 12, 31)).is_err());
    }

    #[test]
    fn net_spend_subtracts_credits_and_clamps_at_zero() {
        assert_eq!(net_spend_minor(15_000, 1_500), 13_500);
        assert_eq!(net_spend_minor(900, 900), 0);
        assert_eq!(
            net_spend_minor(900, 2_000),
            0,
            "over-credit never goes negative"
        );
    }

    #[test]
    fn a_consistent_row_validates() {
        assert!(validate_row(&row(15_000, 1_500, "CZK")).is_ok());
        assert!(
            validate_row(&row(0, 0, "EUR")).is_ok(),
            "a settled zero is valid"
        );
    }

    #[test]
    fn validation_rejects_negative_gross_and_credits() {
        assert!(validate_row(&row(-1, 0, "CZK")).is_err());
        assert!(validate_row(&row(100, -1, "CZK")).is_err());
    }

    #[test]
    fn validation_rejects_an_invalid_currency() {
        assert!(validate_row(&row(100, 0, "CZ")).is_err());
        assert!(validate_row(&row(100, 0, "CZK1")).is_err());
        assert!(validate_row(&row(100, 0, "C$K")).is_err());
    }

    #[test]
    fn validation_rejects_a_net_that_disagrees_with_gross_minus_credits() {
        let mut bad = row(15_000, 1_500, "CZK");
        bad.net_spend_minor = 15_000;
        assert!(validate_row(&bad).is_err());
    }

    #[test]
    fn currency_is_written_as_three_fixed_bytes() {
        let value = serde_json::to_value(row(100, 0, "CZK")).expect("serialize");
        assert_eq!(value["currency"], serde_json::json!([67, 90, 75]));
        let back: BillingSpendDailyRow = serde_json::from_value(value).expect("deserialize");
        assert_eq!(back.currency, "CZK");
    }
}
