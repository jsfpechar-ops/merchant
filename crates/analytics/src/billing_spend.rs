//! Verified campaign-day spend synced from the immutable Postgres billing records.

use anyhow::Context;
use chrono::NaiveDate;
use clickhouse::Client;
use sc_core::TenantId;

pub const BILLING_SPEND_DAILY_TABLE: &str = "billing_spend_daily";

mod fixed_currency {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S>(currency: &String, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let fixed = <[u8; 3]>::try_from(currency.as_bytes()).map_err(serde::ser::Error::custom)?;
        fixed.serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<String, D::Error>
    where
        D: Deserializer<'de>,
    {
        let fixed = <[u8; 3]>::deserialize(deserializer)?;
        String::from_utf8(fixed.to_vec()).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, clickhouse::Row, serde::Serialize, serde::Deserialize)]
pub struct BillingSpendDailyRow {
    pub tenant_id: u64,
    pub shop_id: u64,
    pub sponsor_id: u64,
    pub campaign_id: u64,
    pub billing_day: u16,
    #[serde(with = "fixed_currency")]
    pub currency: String,
    pub gross_minor: i64,
    pub credits_minor: i64,
    pub net_spend_minor: i64,
    pub version: u64,
}

pub fn days_since_epoch(billing_day: NaiveDate) -> anyhow::Result<u16> {
    let epoch = NaiveDate::from_ymd_opt(1970, 1, 1)
        .ok_or_else(|| anyhow::anyhow!("the Unix epoch is a valid date"))?;
    let days = billing_day.signed_duration_since(epoch).num_days();
    u16::try_from(days).context("billing day is outside ClickHouse Date's supported range")
}

pub fn net_spend_minor(gross_minor: i64, credits_minor: i64) -> i64 {
    gross_minor.saturating_sub(credits_minor).max(0)
}

fn validate_row(row: &BillingSpendDailyRow) -> anyhow::Result<()> {
    if row.gross_minor < 0 || row.credits_minor < 0 {
        anyhow::bail!("gross spend and credits cannot be negative");
    }
    if row.currency.len() != 3 || !row.currency.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        anyhow::bail!("currency must be a 3-letter ISO-4217 code");
    }
    let expected = net_spend_minor(row.gross_minor, row.credits_minor);
    if row.net_spend_minor != expected {
        anyhow::bail!(
            "net spend must equal greatest(0, gross_minor - credits_minor): expected {expected}, got {}",
            row.net_spend_minor
        );
    }
    Ok(())
}

pub async fn upsert_billing_spend_daily(
    client: &Client,
    rows: &[BillingSpendDailyRow],
) -> anyhow::Result<usize> {
    if rows.is_empty() {
        return Ok(0);
    }
    for row in rows {
        validate_row(row).context("invalid billing spend row")?;
    }

    let insert_client = client.clone().with_setting("insert_deduplicate", "1");
    let mut insert = insert_client
        .insert::<BillingSpendDailyRow>(BILLING_SPEND_DAILY_TABLE)
        .await
        .context("prepare ClickHouse insert into billing_spend_daily")?;
    for row in rows {
        insert
            .write(row)
            .await
            .context("write BillingSpendDailyRow to ClickHouse insert stream")?;
    }
    insert
        .end()
        .await
        .context("commit ClickHouse billing spend insert")?;
    Ok(rows.len())
}

pub async fn query_campaign_spend_minor(
    client: &Client,
    tenant_id: TenantId,
    shop_id: i64,
    campaign_id: i64,
    billing_day: NaiveDate,
) -> anyhow::Result<i64> {
    let tenant_id = u64::try_from(tenant_id.as_i64()).context("tenant id must not be negative")?;
    let shop_id = u64::try_from(shop_id).context("shop id must not be negative")?;
    let campaign_id = u64::try_from(campaign_id).context("campaign id must not be negative")?;
    let day = billing_day.format("%Y-%m-%d").to_string();

    client
        .query(
            "SELECT toInt64(coalesce(sum(net_spend_minor), 0)) \
             FROM billing_spend_daily FINAL \
             WHERE tenant_id = ? AND shop_id = ? AND campaign_id = ? \
               AND billing_day = toDate(?)",
        )
        .bind(tenant_id)
        .bind(shop_id)
        .bind(campaign_id)
        .bind(day.as_str())
        .with_setting("max_execution_time", "30")
        .fetch_one()
        .await
        .context("query verified campaign spend from ClickHouse")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clickhouse_dates_are_days_since_the_unix_epoch() {
        let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).expect("epoch");
        let day = NaiveDate::from_ymd_opt(2026, 12, 14).expect("day");
        assert_eq!(days_since_epoch(epoch).expect("epoch days"), 0);
        assert_eq!(
            days_since_epoch(day).expect("day days"),
            day.signed_duration_since(epoch).num_days() as u16
        );
        assert!(days_since_epoch(epoch - chrono::Duration::days(1)).is_err());
    }

    #[test]
    fn net_spend_subtracts_credits_and_clamps_at_zero() {
        assert_eq!(net_spend_minor(10_000, 2_500), 7_500);
        assert_eq!(net_spend_minor(2_500, 10_000), 0);
        assert_eq!(net_spend_minor(10_000, 0), 10_000);
    }
}
