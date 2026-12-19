//! The six standard reports (`docs/ARCHITECTURE.md` §7) and their JSON executor.

use crate::compiler::{compile_report, FilterOp, ReportFilter, ReportQuery, SqlParam};
use anyhow::Context;
use chrono::{DateTime, Utc};
use clickhouse::Client;
use sc_core::TenantId;
use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StandardReport {
    Overview,
    ByPlacement,
    ByCampaign,
    ByProduct,
    ByBreakdown,
    DataQuality,
}

impl StandardReport {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Overview => "overview",
            Self::ByPlacement => "placements",
            Self::ByCampaign => "campaigns",
            Self::ByProduct => "products",
            Self::ByBreakdown => "breakdown",
            Self::DataQuality => "quality",
        }
    }

    pub fn all() -> [StandardReport; 6] {
        [
            Self::Overview,
            Self::ByPlacement,
            Self::ByCampaign,
            Self::ByProduct,
            Self::ByBreakdown,
            Self::DataQuality,
        ]
    }

    pub fn from_slug(slug: &str) -> Option<Self> {
        Self::all()
            .into_iter()
            .find(|report| report.as_str() == slug)
    }

    /// Builds the report spec. `DataQuality` never excludes invalid traffic — the point of
    /// the report is to show it.
    pub fn into_query(
        self,
        shop_id: Option<u64>,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
        time_zone: &str,
        exclude_ivt: bool,
    ) -> ReportQuery {
        let (metrics, dimensions, quality) = match self {
            Self::Overview => (
                vec![
                    "renders",
                    "viewables",
                    "viewability_pct",
                    "clicks",
                    "ctr_pct",
                    "add_to_carts",
                ],
                vec!["day"],
                false,
            ),
            Self::ByPlacement => (
                vec![
                    "requests",
                    "renders",
                    "viewables",
                    "viewability_pct",
                    "clicks",
                    "ctr_pct",
                    "sdk_errors",
                ],
                vec!["placement_id", "format"],
                false,
            ),
            Self::ByCampaign => (
                vec!["renders", "viewables", "clicks", "ctr_pct", "add_to_carts"],
                vec!["campaign_id", "creative_id"],
                false,
            ),
            Self::ByProduct => (
                vec!["renders", "clicks", "ctr_pct", "add_to_carts"],
                vec!["product_id"],
                false,
            ),
            Self::ByBreakdown => (
                vec!["renders", "viewables", "clicks", "ctr_pct"],
                vec!["device_class", "page_type", "country"],
                false,
            ),
            Self::DataQuality => (
                vec!["renders", "clicks", "ivt_events"],
                vec!["traffic_class", "consent_state"],
                true,
            ),
        };

        let mut filters = Vec::new();
        if let Some(shop) = shop_id {
            filters.push(ReportFilter {
                dimension: "shop_id".to_string(),
                op: FilterOp::Eq,
                values: vec![shop.to_string()],
            });
        }

        ReportQuery {
            metrics: metrics.into_iter().map(str::to_string).collect(),
            dimensions: dimensions.into_iter().map(str::to_string).collect(),
            filters,
            from,
            to,
            time_zone: time_zone.to_string(),
            exclude_ivt: if quality { false } else { exclude_ivt },
            limit: 10_000,
            comparison: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ReportResult {
    pub columns: Vec<String>,
    pub rows: Vec<Map<String, Value>>,
}

/// Runs a report through ClickHouse `JSONEachRow`, so arbitrary metric/dimension column sets
/// decode without rigid compile-time row structs.
pub async fn run_report_json(
    client: &Client,
    tenant_id: TenantId,
    query: &ReportQuery,
) -> anyhow::Result<ReportResult> {
    let compiled = compile_report(tenant_id, query)?;

    let mut request = client
        .query(&compiled.sql)
        .with_setting("max_execution_time", "10")
        .with_setting("max_rows_to_read", "10000000");
    for param in &compiled.bindings {
        request = match param {
            SqlParam::UInt64(v) => request.bind(*v),
            SqlParam::Str(s) => request.bind(s.as_str()),
        };
    }

    let mut cursor = request.fetch_bytes("JSONEachRow")?;
    let mut raw = Vec::new();
    while let Some(chunk) = cursor
        .next()
        .await
        .context("read ClickHouse report chunk")?
    {
        raw.extend_from_slice(&chunk);
    }

    let text = String::from_utf8(raw).context("ClickHouse JSONEachRow is valid UTF-8")?;
    let mut rows = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Value::Object(map) =
            serde_json::from_str::<Value>(trimmed).context("parse ClickHouse JSONEachRow line")?
        {
            rows.push(map);
        }
    }

    Ok(ReportResult {
        columns: compiled.columns,
        rows,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::{compile_report, BackingTable};

    fn window() -> (DateTime<Utc>, DateTime<Utc>) {
        let to = Utc::now();
        (to - chrono::Duration::days(7), to)
    }

    #[test]
    fn every_report_has_a_stable_slug() {
        for report in StandardReport::all() {
            assert_eq!(StandardReport::from_slug(report.as_str()), Some(report));
        }
        assert_eq!(StandardReport::from_slug("nope"), None);
    }

    #[test]
    fn overview_dimension_and_metrics_match_the_brief() {
        let (from, to) = window();
        let query = StandardReport::Overview.into_query(None, from, to, "Europe/Prague", true);
        assert_eq!(query.dimensions, vec!["day".to_string()]);
        assert_eq!(
            query.metrics,
            vec![
                "renders",
                "viewables",
                "viewability_pct",
                "clicks",
                "ctr_pct",
                "add_to_carts"
            ]
        );
    }

    #[test]
    fn placement_report_uses_requests_and_sdk_errors_from_the_hourly_aggregate() {
        let (from, to) = window();
        let query = StandardReport::ByPlacement.into_query(None, from, to, "UTC", true);
        assert!(query.metrics.contains(&"requests".to_string()));
        assert!(query.metrics.contains(&"sdk_errors".to_string()));
        let compiled = compile_report(TenantId(1), &query).expect("compile");
        assert_eq!(compiled.table, BackingTable::AggHourly);
        assert!(compiled.sql.contains("sum(agg_hourly.requests)"));
        assert!(compiled.sql.contains("sum(agg_hourly.sdk_errors)"));
    }

    #[test]
    fn placement_and_data_quality_pick_their_backing_table() {
        let (from, to) = window();

        let placement = StandardReport::ByPlacement.into_query(None, from, to, "UTC", true);
        let compiled = compile_report(TenantId(1), &placement).expect("compile placements");
        assert_eq!(compiled.table, BackingTable::AggHourly);

        let quality = StandardReport::DataQuality.into_query(None, from, to, "UTC", true);
        let compiled = compile_report(TenantId(1), &quality).expect("compile quality");
        assert_eq!(
            compiled.table,
            BackingTable::EventsFinal,
            "the exact traffic_class breakdown only exists in raw events"
        );
        assert!(compiled.sql.contains("FROM events FINAL WHERE"));
        assert!(compiled.sql.contains("traffic_class"));
    }

    #[test]
    fn data_quality_never_excludes_ivt() {
        let (from, to) = window();
        let query = StandardReport::DataQuality.into_query(None, from, to, "UTC", true);
        assert!(!query.exclude_ivt);
        assert!(query.dimensions.contains(&"traffic_class".to_string()));
        let compiled = compile_report(TenantId(1), &query).expect("compile");
        assert_eq!(compiled.table, BackingTable::EventsFinal);
    }

    #[test]
    fn shop_filter_is_added_when_requested() {
        let (from, to) = window();
        let query = StandardReport::ByProduct.into_query(Some(7), from, to, "UTC", true);
        assert_eq!(query.filters.len(), 1);
        assert_eq!(query.filters[0].dimension, "shop_id");
        assert_eq!(query.filters[0].values, vec!["7".to_string()]);
    }
}
