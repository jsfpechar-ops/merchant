//! Versioned metrics registry parsed once from the embedded `metrics.yaml`.
//!
//! Customers never send SQL: every metric and dimension is resolved here by id, and an
//! unknown id is a hard error rather than a fallback.

use serde::Deserialize;
use std::sync::OnceLock;

const RAW: &str = include_str!("../metrics.yaml");

#[derive(Debug, Clone, Deserialize)]
pub struct MetricSpec {
    pub id: String,
    pub label: String,
    pub format: String,
    pub description: String,
    pub agg_hourly_expr: Option<String>,
    pub events_expr: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DimensionValueType {
    #[default]
    String,
    Uint64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DimensionSpec {
    pub id: String,
    pub agg_hourly_col: Option<String>,
    pub events_col: String,
    pub filterable: bool,
    #[serde(default)]
    pub value_type: DimensionValueType,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Registry {
    pub version: u32,
    pub metrics: Vec<MetricSpec>,
    pub dimensions: Vec<DimensionSpec>,
}

impl Registry {
    pub fn metric(&self, id: &str) -> Option<&MetricSpec> {
        self.metrics.iter().find(|spec| spec.id == id)
    }

    pub fn dimension(&self, id: &str) -> Option<&DimensionSpec> {
        self.dimensions.iter().find(|spec| spec.id == id)
    }
}

static CELL: OnceLock<Result<Registry, String>> = OnceLock::new();

/// Parses the embedded registry once. A broken `metrics.yaml` is a deployment error, not a
/// panic, so callers get a typed result.
pub fn registry() -> Result<&'static Registry, String> {
    match CELL.get_or_init(|| serde_yaml_ng::from_str::<Registry>(RAW).map_err(|e| e.to_string())) {
        Ok(registry) => Ok(registry),
        Err(error) => Err(error.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn metrics_yaml_parses() {
        let registry = registry().expect("metrics.yaml must parse");
        assert_eq!(registry.version, 1);
        assert!(!registry.metrics.is_empty());
        assert!(!registry.dimensions.is_empty());
    }

    #[test]
    fn ids_are_unique_and_expressions_present() {
        let registry = registry().expect("registry");
        let mut metric_ids = HashSet::new();
        for metric in &registry.metrics {
            assert!(
                metric_ids.insert(metric.id.clone()),
                "duplicate metric {}",
                metric.id
            );
            assert!(!metric.events_expr.trim().is_empty());
        }
        let mut dimension_ids = HashSet::new();
        for dimension in &registry.dimensions {
            assert!(
                dimension_ids.insert(dimension.id.clone()),
                "duplicate dimension {}",
                dimension.id
            );
            assert!(!dimension.events_col.trim().is_empty());
        }
    }

    #[test]
    fn required_metrics_and_dimensions_exist() {
        let registry = registry().expect("registry");
        for id in [
            "renders",
            "viewables",
            "viewability_pct",
            "clicks",
            "ctr_pct",
            "add_to_carts",
            "atc_rate_pct",
            "requests",
            "sdk_errors",
            "revenue_minor",
            "ivt_events",
            "consented_visitors",
        ] {
            assert!(registry.metric(id).is_some(), "missing metric {id}");
        }
        for id in [
            "hour",
            "day",
            "shop_id",
            "placement_id",
            "format",
            "campaign_id",
            "creative_id",
            "sponsor_id",
            "product_id",
            "page_type",
            "device_class",
            "country",
            "consent_state",
            "traffic_class",
        ] {
            assert!(registry.dimension(id).is_some(), "missing dimension {id}");
        }
    }

    #[test]
    fn traffic_class_forces_the_events_table_and_requests_use_the_hourly_aggregate() {
        let registry = registry().expect("registry");
        assert_eq!(
            registry
                .metric("requests")
                .expect("requests")
                .agg_hourly_expr
                .as_deref(),
            Some("sum(agg_hourly.requests)")
        );
        assert_eq!(
            registry
                .metric("sdk_errors")
                .expect("sdk_errors")
                .agg_hourly_expr
                .as_deref(),
            Some("sum(agg_hourly.sdk_errors)")
        );
        assert!(
            registry
                .dimension("traffic_class")
                .expect("traffic_class")
                .agg_hourly_col
                .is_none(),
            "traffic_class is absent from agg_hourly's ORDER BY key, so an \
             AggregatingMergeTree would silently collapse givt/sivt/suspect/stale"
        );
    }

    #[test]
    fn roas_divides_revenue_by_settled_billed_spend_and_nulls_unsettled_days() {
        let registry = registry().expect("registry");
        let roas = registry.metric("roas").expect("roas");
        assert!(roas.events_expr.contains("spend.net_spend_minor"));
        assert!(roas.events_expr.contains("spend.spend_rows = 0"));
        assert!(roas.events_expr.contains("Nullable(Float64)"));
        assert!(
            !roas.description.contains("Not available"),
            "roas is computable once billed spend exists: {}",
            roas.description
        );
    }

    #[test]
    fn billing_metrics_keep_their_ids_and_read_the_settled_spend_side() {
        let registry = registry().expect("registry");
        for id in ["spend_minor", "cpm_minor", "cpc_minor", "cpa_minor", "roas"] {
            let metric = registry.metric(id).expect(id);
            assert!(
                metric.events_expr.contains("spend."),
                "{id} must read billing_spend_daily, not modelled revenue"
            );
            assert!(metric.agg_hourly_expr.is_none(), "{id} is events-only");
        }
    }
}
