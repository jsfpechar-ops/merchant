//! `sc-replay-ips` — offline inverse propensity replay (`docs/AGENTIC.md` §3, `08b` brief §1).
//!
//! Compares a candidate bandit policy with the policy that actually ran, on past traffic, before
//! anyone switches anything on. Rewards come from ClickHouse `agg_hourly` per creative; the logged
//! propensities come from `bandit_snapshots`.
//!
//! Every read is tenant-scoped: the CLI refuses to start without an explicit `--tenant-id`, and both
//! the Postgres and the ClickHouse statement filter on it, so one tenant's replay can never average
//! another tenant's traffic into its reward.

use anyhow::Context;
use chrono::{Duration, Utc};
use sc_autopilot::ips::{evaluate_ips, LoggedDecision};
use sc_core::TenantId;
use std::collections::BTreeMap;

const DEFAULT_DAYS: i64 = 30;

/// What the process arguments asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Args {
    days: i64,
    tenant_id: i64,
}

/// Parses the process arguments (without the program name).
///
/// `--tenant-id` is mandatory, so a replay can never silently mix tenants; a missing or non-positive
/// value is refused before any database connection is opened.
fn parse_args<I, S>(args: I) -> anyhow::Result<Args>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut days = DEFAULT_DAYS;
    let mut tenant_id: Option<i64> = None;
    let mut args = args.into_iter();

    while let Some(flag) = args.next() {
        let flag = flag.as_ref().trim().to_string();
        let (name, inline) = match flag.split_once('=') {
            Some((name, value)) => (name.to_string(), Some(value.to_string())),
            None => (flag.clone(), None),
        };
        let value = match inline {
            Some(value) => value,
            None if name == "--days" || name == "--tenant-id" => args
                .next()
                .map(|value| value.as_ref().trim().to_string())
                .with_context(|| format!("{name} needs a value"))?,
            None => anyhow::bail!("unknown flag `{flag}`; expected --tenant-id and --days"),
        };
        match name.as_str() {
            "--days" => {
                days = value
                    .parse()
                    .context("--days must be a whole number of days")?;
            }
            "--tenant-id" => {
                tenant_id = Some(
                    value
                        .parse()
                        .context("--tenant-id must be a whole number")?,
                );
            }
            other => anyhow::bail!("unknown flag `{other}`; expected --tenant-id and --days"),
        }
    }

    let tenant_id = tenant_id.context("--tenant-id is required for a tenant-scoped replay")?;
    if tenant_id <= 0 {
        anyhow::bail!("--tenant-id must be greater than zero");
    }
    if days <= 0 || days > 90 {
        anyhow::bail!("--days must be between 1 and 90");
    }
    Ok(Args { days, tenant_id })
}

#[derive(Debug, sqlx::FromRow)]
struct SnapshotRow {
    tenant_id: i64,
    shop_id: i64,
    placement_id: i64,
    arm_id: i64,
    propensity: f32,
}

#[derive(Debug, clickhouse::Row, serde::Deserialize)]
struct RewardRow {
    creative_id: i64,
    clicks: u64,
    viewables: u64,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = parse_args(std::env::args().skip(1))?;
    let days = args.days;
    let tenant = TenantId(args.tenant_id);
    let tenant_u64 = u64::try_from(args.tenant_id).context("tenant id must be positive")?;

    let database_url = std::env::var("DATABASE_URL").context("DATABASE_URL must be set")?;
    let pool = sc_db::connect(&database_url, 2).await?;
    let clickhouse = sc_analytics::ClickHouseConfig::from_env().client();
    let cutoff = Utc::now() - Duration::days(days);

    let mut tx = sc_db::begin_tenant_tx(&pool, tenant).await?;
    let snapshots: Vec<SnapshotRow> = sqlx::query_as(
        "SELECT s.tenant_id, s.shop_id, s.placement_id, s.arm_id, s.propensity
         FROM bandit_snapshots s
         WHERE s.tenant_id = $1 AND s.captured_at >= $2
         ORDER BY s.shop_id, s.placement_id, s.captured_at",
    )
    .bind(args.tenant_id)
    .bind(cutoff)
    .fetch_all(&mut *tx)
    .await
    .context("load bandit snapshots")?;
    tx.commit()
        .await
        .context("commit the bandit snapshot read")?;

    if snapshots.is_empty() {
        println!(
            "{{\"tenant_id\":{},\"days\":{days},\"decisions\":0,\"note\":\"no bandit snapshots in the window\"}}",
            args.tenant_id
        );
        return Ok(());
    }

    let cutoff_text = cutoff.format("%Y-%m-%d %H:%M:%S").to_string();
    let rewards: Vec<RewardRow> = clickhouse
        .query(
            "SELECT creative_id, sum(clicks) AS clicks, sum(viewables) AS viewables
             FROM agg_hourly
             WHERE tenant_id = ? AND ivt = 0 AND hour >= toStartOfHour(toDateTime(?))
             GROUP BY creative_id",
        )
        .bind(tenant_u64)
        .bind(cutoff_text.as_str())
        .fetch_all()
        .await
        .context("read ClickHouse rewards")?;
    let by_arm: BTreeMap<i64, f64> = rewards
        .into_iter()
        .filter(|row| row.viewables > 0)
        .map(|row| {
            (
                row.creative_id,
                (row.clicks as f64 / row.viewables as f64).clamp(0.0, 1.0),
            )
        })
        .collect();

    let mut decisions = Vec::with_capacity(snapshots.len());
    for (index, snapshot) in snapshots.iter().enumerate() {
        let Some(reward) = by_arm.get(&snapshot.arm_id).copied() else {
            continue;
        };
        decisions.push(LoggedDecision::new(
            index as i64,
            snapshot.arm_id,
            reward,
            f64::from(snapshot.propensity),
        ));
    }

    let best_arm = decisions
        .iter()
        .max_by(|left, right| left.reward.total_cmp(&right.reward))
        .map(|decision| decision.arm_id);
    let report = evaluate_ips(&decisions, |decision| {
        if Some(decision.arm_id) == best_arm {
            1.0
        } else {
            0.0
        }
    });

    let tenants = snapshots
        .iter()
        .map(|row| TenantId(row.tenant_id).as_i64())
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    let placements = snapshots
        .iter()
        .map(|row| (row.shop_id, row.placement_id))
        .collect::<std::collections::BTreeSet<_>>()
        .len();

    println!(
        "{}",
        serde_json::json!({
            "tenant_id": args.tenant_id,
            "days": days,
            "tenants": tenants,
            "shop_placements": placements,
            "decisions": report.decisions,
            "candidate_policy": "highest observed reward arm",
            "baseline_value": report.baseline_value,
            "candidate_value": report.candidate_value,
            "lift": report.lift,
            "clipped_weights": report.clipped,
            "effective_sample": report.effective_sample,
            "max_weight": report.max_weight,
        })
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replay_without_a_tenant_id_is_refused() {
        let error = parse_args(["--days", "7"]).expect_err("a tenant id is mandatory");
        assert!(
            error.to_string().contains("--tenant-id is required"),
            "{error}"
        );
        assert!(parse_args(Vec::<String>::new()).is_err());
        assert!(parse_args(["--tenant-id"]).is_err());
    }

    #[test]
    fn a_non_positive_tenant_id_is_refused() {
        assert!(parse_args(["--tenant-id", "0"]).is_err());
        assert!(parse_args(["--tenant-id", "-4"]).is_err());
        assert!(parse_args(["--tenant-id=0"]).is_err());
        assert!(parse_args(["--tenant-id", "not-a-number"]).is_err());
    }

    #[test]
    fn a_positive_tenant_id_is_accepted_and_days_default_to_thirty() {
        assert_eq!(
            parse_args(["--tenant-id", "42"]).expect("args"),
            Args {
                days: DEFAULT_DAYS,
                tenant_id: 42
            }
        );
        assert_eq!(
            parse_args(["--tenant-id=42", "--days=7"]).expect("args"),
            Args {
                days: 7,
                tenant_id: 42
            }
        );
    }

    #[test]
    fn unknown_flags_and_out_of_range_days_are_refused() {
        assert!(parse_args(["--tenant-id", "42", "--weeks", "2"]).is_err());
        assert!(parse_args(["--tenant-id", "42", "--days", "0"]).is_err());
        assert!(parse_args(["--tenant-id", "42", "--days", "91"]).is_err());
    }
}
