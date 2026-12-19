//! Live ClickHouse verification that every preset compiles, runs and stays tenant-scoped.
//!
//! Run by the CI `integration` job: `cargo test -p sc-analytics -- --ignored`.

use chrono::Utc;
use sc_analytics::compiler::{compile_report, BackingTable, FilterOp, ReportFilter, SqlParam};
use sc_analytics::reports::{run_report_json, StandardReport};
use sc_core::TenantId;

fn client() -> clickhouse::Client {
    sc_analytics::ClickHouseConfig::from_env().client()
}

#[tokio::test]
#[ignore = "requires live ClickHouse with CLICKHOUSE_URL set"]
async fn all_six_presets_run_and_isolate_tenants() -> anyhow::Result<()> {
    let client = client();
    let to = Utc::now() + chrono::Duration::minutes(5);
    let from = to - chrono::Duration::days(30);

    for report in StandardReport::all() {
        let query = report.into_query(Some(1), from, to, "Europe/Prague", true);
        let compiled = compile_report(TenantId(1), &query)?;
        assert!(
            compiled.sql.contains("tenant_id = ?"),
            "{} must filter the tenant",
            report.as_str()
        );
        assert_eq!(compiled.bindings[0], SqlParam::UInt64(1));

        let mine = run_report_json(&client, TenantId(1), &query).await?;
        assert!(!mine.columns.is_empty());
        assert!(
            !mine.rows.is_empty(),
            "{} must return rows for tenant 1 after synthetic load",
            report.as_str()
        );

        let theirs = run_report_json(&client, TenantId(999), &query).await?;
        assert!(
            theirs.rows.is_empty(),
            "{} leaked rows to tenant 999",
            report.as_str()
        );
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires live ClickHouse with CLICKHOUSE_URL set"]
async fn overview_reads_agg_hourly_and_quality_reads_raw_events() -> anyhow::Result<()> {
    let client = client();
    let to = Utc::now() + chrono::Duration::minutes(5);
    let from = to - chrono::Duration::hours(6);

    let mut overview = StandardReport::Overview.into_query(Some(1), from, to, "UTC", true);
    overview.filters.push(ReportFilter {
        dimension: "country".to_string(),
        op: FilterOp::Eq,
        values: vec!["CZ".to_string()],
    });
    assert_eq!(
        compile_report(TenantId(1), &overview)?.table,
        BackingTable::AggHourly
    );
    let rows = run_report_json(&client, TenantId(1), &overview).await?;
    assert!(!rows.rows.is_empty(), "overview must return rows for CZ");
    for row in &rows.rows {
        assert!(row.contains_key("renders"));
        assert!(row.contains_key("day"));
    }

    let quality = StandardReport::DataQuality.into_query(Some(1), from, to, "UTC", true);
    assert_eq!(
        compile_report(TenantId(1), &quality)?.table,
        BackingTable::EventsFinal
    );
    let qrows = run_report_json(&client, TenantId(1), &quality).await?;
    assert!(!qrows.rows.is_empty(), "quality report must return rows");

    Ok(())
}
