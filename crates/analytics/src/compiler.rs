//! Safe, fully parameterized ClickHouse query compiler.
//!
//! Callers never supply SQL, column names or filter fragments: every identifier is resolved
//! through [`crate::registry`], every value becomes a typed bound parameter, and
//! `tenant_id = ?` is always binding #1.

use crate::registry::{self, DimensionSpec, DimensionValueType, MetricSpec};
use chrono::{DateTime, Datelike, Utc};
use sc_core::TenantId;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const MAX_METRICS: usize = 15;
pub const MAX_DIMENSIONS: usize = 8;
pub const MAX_SPAN_DAYS: i64 = 400;
pub const MAX_LIMIT: u32 = 100_000;

/// Metrics that read the settled billing spend (`billing_spend_daily`, `0006_`) and therefore compile
/// into the activity-to-spend join rather than a single-table scan.
pub const BILLING_SPEND_METRICS: &[&str] =
    &["spend_minor", "cpm_minor", "cpc_minor", "cpa_minor", "roas"];

/// The grain a campaign-day exists at. Spend cannot be split finer than a campaign-day without
/// prorating a sponsor-day total, so any other dimension is refused rather than estimated.
pub const BILLING_SPEND_DIMENSIONS: &[&str] = &["day", "shop_id", "sponsor_id", "campaign_id"];

const VERIFIED_ACTIVITY_AGGREGATES: &str = "countIf(events.event_type = 'viewable' AND events.traffic_class = 'valid') AS verified_viewables, \
    countIf(events.event_type = 'landing' AND events.traffic_class = 'valid') AS verified_confirmed_clicks, \
    uniqExactIf(events.order_id, events.event_type = 'purchase' AND events.verified = 1) AS verified_orders, \
    sumIf(events.revenue_minor, events.event_type = 'purchase' AND events.verified = 1) AS verified_revenue_minor";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterOp {
    Eq,
    In,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReportFilter {
    pub dimension: String,
    pub op: FilterOp,
    pub values: Vec<String>,
}

/// Comparison window a report can ask for alongside its primary one (`05a`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComparisonPeriod {
    /// The equally long window immediately before the primary one.
    PreviousPeriod,
    /// The same window one calendar year earlier.
    YearOverYear,
}

impl ComparisonPeriod {
    pub fn from_slug(slug: &str) -> Option<Self> {
        match slug.trim() {
            "previous_period" => Some(Self::PreviousPeriod),
            "yoy" => Some(Self::YearOverYear),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::PreviousPeriod => "previous_period",
            Self::YearOverYear => "yoy",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReportQuery {
    pub metrics: Vec<String>,
    pub dimensions: Vec<String>,
    pub filters: Vec<ReportFilter>,
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    pub time_zone: String,
    /// Merchant and sponsor reports exclude invalid traffic by default.
    pub exclude_ivt: bool,
    pub limit: u32,
    /// Optional comparison window, returned alongside the primary rows.
    #[serde(default)]
    pub comparison: Option<ComparisonPeriod>,
}

impl ReportQuery {
    /// The comparison window, if one was requested.
    ///
    /// `previous_period` is the same span immediately before `from`; `yoy` is the same calendar
    /// dates one year earlier. Both keep the metric, dimension, filter and limit settings, so the two
    /// results are directly comparable.
    pub fn comparison_query(&self) -> Result<Option<ReportQuery>, CompilerError> {
        let Some(period) = self.comparison else {
            return Ok(None);
        };
        let span = self.to - self.from;
        if span <= chrono::Duration::zero() {
            return Err(CompilerError::InvalidDateRange);
        }
        let (from, to) = match period {
            ComparisonPeriod::PreviousPeriod => (self.from - span, self.from),
            ComparisonPeriod::YearOverYear => (
                shift_years(self.from, -1).ok_or(CompilerError::InvalidDateRange)?,
                shift_years(self.to, -1).ok_or(CompilerError::InvalidDateRange)?,
            ),
        };
        if from >= to || (to - from).num_days() > MAX_SPAN_DAYS {
            return Err(CompilerError::InvalidDateRange);
        }
        Ok(Some(ReportQuery {
            comparison: None,
            from,
            to,
            ..self.clone()
        }))
    }
}

/// Shifts a UTC instant by whole years, keeping the wall-clock time and clamping 29 February.
fn shift_years(at: DateTime<Utc>, years: i32) -> Option<DateTime<Utc>> {
    let naive = at.naive_utc();
    let target_year = naive.date().year().checked_add(years)?;
    let month = naive.date().month();
    let day = naive.date().day().min(days_in_month(target_year, month));
    let date = chrono::NaiveDate::from_ymd_opt(target_year, month, day)?;
    Some(DateTime::<Utc>::from_naive_utc_and_offset(
        date.and_time(naive.time()),
        Utc,
    ))
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        _ => 30,
    }
}

impl Default for ReportQuery {
    fn default() -> Self {
        let to = Utc::now();
        let from = to - chrono::Duration::days(7);
        Self {
            metrics: Vec::new(),
            dimensions: Vec::new(),
            filters: Vec::new(),
            from,
            to,
            time_zone: "UTC".to_string(),
            exclude_ivt: true,
            limit: 1_000,
            comparison: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackingTable {
    AggHourly,
    EventsFinal,
    /// `events FINAL` LEFT JOIN `billing_spend_daily FINAL` at the campaign-day grain.
    BillingSpendJoin,
}

impl BackingTable {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AggHourly => "agg_hourly",
            Self::EventsFinal => "events FINAL",
            Self::BillingSpendJoin => "events FINAL LEFT JOIN billing_spend_daily FINAL",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SqlParam {
    UInt64(u64),
    Str(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledSql {
    pub table: BackingTable,
    pub sql: String,
    pub bindings: Vec<SqlParam>,
    pub columns: Vec<String>,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum CompilerError {
    #[error("tenant_id must be a positive integer")]
    InvalidTenantId,
    #[error("at least one metric is required")]
    EmptyMetrics,
    #[error("at most {MAX_METRICS} metrics are allowed, got {0}")]
    TooManyMetrics(usize),
    #[error("at most {MAX_DIMENSIONS} dimensions are allowed, got {0}")]
    TooManyDimensions(usize),
    #[error("from must be before to and the range must not exceed {MAX_SPAN_DAYS} days")]
    InvalidDateRange,
    #[error("invalid time zone: {0}")]
    InvalidTimeZone(String),
    #[error("unknown metric: {0}")]
    UnknownMetric(String),
    #[error("unknown dimension: {0}")]
    UnknownDimension(String),
    #[error("dimension {0} cannot be filtered")]
    UnsupportedFilter(String),
    #[error("invalid filter value `{value}` for dimension `{dimension}`")]
    InvalidFilterValue { dimension: String, value: String },
    #[error("dimension `{dimension}` cannot be combined with metric `{metric}`")]
    UnsupportedDimensionForMetric { dimension: String, metric: String },
    #[error("semantic layer is unavailable: {0}")]
    Registry(String),
}

fn validate_time_zone(zone: &str) -> Result<(), CompilerError> {
    let ascii_ok = zone
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'/' | b'+' | b'.' | b'-'));
    if zone.is_empty() || zone.len() > 64 || !ascii_ok || zone.contains("..") {
        return Err(CompilerError::InvalidTimeZone(zone.to_string()));
    }
    Ok(())
}

fn with_time_zone(expr: &str, zone: &str) -> String {
    expr.replace("{tz}", &format!("'{zone}'"))
}

fn metric_expr(metric: &MetricSpec, table: BackingTable) -> &str {
    match table {
        BackingTable::AggHourly => metric
            .agg_hourly_expr
            .as_deref()
            .unwrap_or(&metric.events_expr),
        BackingTable::EventsFinal | BackingTable::BillingSpendJoin => &metric.events_expr,
    }
}

fn dimension_expr(dimension: &DimensionSpec, table: BackingTable, zone: &str) -> Option<String> {
    let expr = match table {
        BackingTable::AggHourly => dimension.agg_hourly_col.as_deref()?,
        BackingTable::EventsFinal | BackingTable::BillingSpendJoin => dimension.events_col.as_str(),
    };
    Some(with_time_zone(expr, zone))
}

fn bind_dimension_value(spec: &DimensionSpec, raw: &str) -> Result<SqlParam, CompilerError> {
    match spec.value_type {
        DimensionValueType::Uint64 => raw.parse::<u64>().map(SqlParam::UInt64).map_err(|_| {
            CompilerError::InvalidFilterValue {
                dimension: spec.id.clone(),
                value: raw.to_string(),
            }
        }),
        DimensionValueType::String => Ok(SqlParam::Str(raw.to_string())),
    }
}

fn ensure_billing_compatible(dimension: &str, metric: &str) -> Result<(), CompilerError> {
    if BILLING_SPEND_DIMENSIONS.contains(&dimension) {
        Ok(())
    } else {
        Err(CompilerError::UnsupportedDimensionForMetric {
            dimension: dimension.to_string(),
            metric: metric.to_string(),
        })
    }
}

fn filter_clause(
    expr: &str,
    filter: &ReportFilter,
    spec: &DimensionSpec,
) -> Result<(String, Vec<SqlParam>), CompilerError> {
    match filter.op {
        FilterOp::Eq => Ok((
            format!("{expr} = ?"),
            vec![bind_dimension_value(spec, &filter.values[0])?],
        )),
        FilterOp::In => {
            let placeholders = vec!["?"; filter.values.len()].join(", ");
            let values = filter
                .values
                .iter()
                .map(|value| bind_dimension_value(spec, value))
                .collect::<Result<Vec<_>, _>>()?;
            Ok((format!("{expr} IN ({placeholders})"), values))
        }
    }
}

/// Compiles a billing metric as `activity LEFT JOIN spend`, both sides tenant-scoped and windowed.
///
/// `activity` aggregates verified events (`events FINAL`) at the requested grain and always carries
/// the helper aggregates the billing expressions divide by. `spend` sums settled campaign-day rows
/// (`billing_spend_daily FINAL`) over the same days. The join is driven by `activity`, so a campaign-day
/// without a settled row yields `spend_rows = 0` and every billing metric reports `NULL`, never zero.
fn compile_billing_spend(
    tenant_u64: u64,
    query: &ReportQuery,
    metrics: &[&MetricSpec],
    dimensions: &[&DimensionSpec],
    filters: &[(&ReportFilter, &DimensionSpec)],
) -> Result<CompiledSql, CompilerError> {
    let zone = query.time_zone.as_str();
    let from = query.from.format("%Y-%m-%d %H:%M:%S%.3f").to_string();
    let to = query.to.format("%Y-%m-%d %H:%M:%S%.3f").to_string();

    let mut activity_select = vec!["tenant_id".to_string()];
    let mut spend_select = vec!["tenant_id".to_string()];
    let mut group_by = vec!["tenant_id".to_string()];
    let mut join_on = vec!["activity.tenant_id = spend.tenant_id".to_string()];
    let mut order_by = Vec::new();
    let mut outer_select = Vec::new();
    let mut columns = Vec::new();

    for dimension in dimensions {
        let id = dimension.id.as_str();
        let activity_expr = dimension_expr(dimension, BackingTable::EventsFinal, zone)
            .ok_or_else(|| CompilerError::UnknownDimension(dimension.id.clone()))?;
        activity_select.push(format!("{activity_expr} AS {id}"));
        let spend_expr = if id == "day" { "billing_day" } else { id };
        spend_select.push(format!("{spend_expr} AS {id}"));
        group_by.push(id.to_string());
        join_on.push(format!("activity.{id} = spend.{id}"));
        order_by.push(format!("activity.{id}"));
        outer_select.push(format!("activity.{id} AS {id}"));
        columns.push(id.to_string());
    }

    for metric in metrics {
        let id = metric.id.as_str();
        if BILLING_SPEND_METRICS.contains(&id) {
            outer_select.push(format!("{} AS {id}", metric.events_expr));
        } else {
            activity_select.push(format!("{} AS {id}", metric.events_expr));
            outer_select.push(format!("activity.{id} AS {id}"));
        }
        columns.push(id.to_string());
    }
    activity_select.push(VERIFIED_ACTIVITY_AGGREGATES.to_string());
    spend_select.push("sum(billing_spend_daily.net_spend_minor) AS net_spend_minor".to_string());
    spend_select.push("count() AS spend_rows".to_string());

    let mut activity_bindings = vec![
        SqlParam::UInt64(tenant_u64),
        SqlParam::Str(from.clone()),
        SqlParam::Str(to.clone()),
    ];
    let mut activity_clauses = vec![
        "tenant_id = ?".to_string(),
        "event_time >= toDateTime64(?, 3, 'UTC')".to_string(),
        "event_time < toDateTime64(?, 3, 'UTC')".to_string(),
    ];
    if query.exclude_ivt {
        activity_clauses.push("traffic_class NOT IN ('givt', 'sivt')".to_string());
    }

    let mut spend_bindings = vec![
        SqlParam::UInt64(tenant_u64),
        SqlParam::Str(from),
        SqlParam::Str(to),
    ];
    let mut spend_clauses = vec![
        "tenant_id = ?".to_string(),
        format!("billing_day >= toDate(toDateTime64(?, 3, 'UTC'), '{zone}')"),
        format!(
            "billing_day <= toDate(toDateTime64(?, 3, 'UTC') - INTERVAL 1 MILLISECOND, '{zone}')"
        ),
    ];

    for (filter, spec) in filters {
        let activity_expr = dimension_expr(spec, BackingTable::EventsFinal, zone)
            .ok_or_else(|| CompilerError::UnsupportedFilter(filter.dimension.clone()))?;
        let (clause, values) = filter_clause(&activity_expr, filter, spec)?;
        activity_clauses.push(clause);
        activity_bindings.extend(values);

        let (clause, values) = filter_clause(&spec.id, filter, spec)?;
        spend_clauses.push(clause);
        spend_bindings.extend(values);
    }

    let group_clause = format!(" GROUP BY {}", group_by.join(", "));
    let activity_sql = format!(
        "SELECT {} FROM events FINAL WHERE {}{}",
        activity_select.join(", "),
        activity_clauses.join(" AND "),
        group_clause
    );
    let spend_sql = format!(
        "SELECT {} FROM billing_spend_daily FINAL WHERE {}{}",
        spend_select.join(", "),
        spend_clauses.join(" AND "),
        group_clause
    );

    let order = if order_by.is_empty() {
        String::new()
    } else {
        format!(" ORDER BY {}", order_by.join(", "))
    };
    let limit = query.limit.clamp(1, MAX_LIMIT);
    let sql = format!(
        "SELECT {} FROM ({activity_sql}) AS activity LEFT JOIN ({spend_sql}) AS spend ON {}{order} LIMIT {limit}",
        outer_select.join(", "),
        join_on.join(" AND ")
    );

    let mut bindings = activity_bindings;
    bindings.extend(spend_bindings);
    Ok(CompiledSql {
        table: BackingTable::BillingSpendJoin,
        sql,
        bindings,
        columns,
    })
}

/// Compiles a structured report spec into parameterized ClickHouse SQL.
pub fn compile_report(
    tenant_id: TenantId,
    query: &ReportQuery,
) -> Result<CompiledSql, CompilerError> {
    let registry = registry::registry().map_err(CompilerError::Registry)?;

    let tenant_u64 =
        u64::try_from(tenant_id.as_i64()).map_err(|_| CompilerError::InvalidTenantId)?;
    if tenant_u64 == 0 {
        return Err(CompilerError::InvalidTenantId);
    }
    if query.metrics.is_empty() {
        return Err(CompilerError::EmptyMetrics);
    }
    if query.metrics.len() > MAX_METRICS {
        return Err(CompilerError::TooManyMetrics(query.metrics.len()));
    }
    if query.dimensions.len() > MAX_DIMENSIONS {
        return Err(CompilerError::TooManyDimensions(query.dimensions.len()));
    }
    if query.from >= query.to || (query.to - query.from).num_days() > MAX_SPAN_DAYS {
        return Err(CompilerError::InvalidDateRange);
    }
    validate_time_zone(&query.time_zone)?;

    let metrics = query
        .metrics
        .iter()
        .map(|id| {
            registry
                .metric(id)
                .ok_or_else(|| CompilerError::UnknownMetric(id.clone()))
        })
        .collect::<Result<Vec<&MetricSpec>, CompilerError>>()?;

    let dimensions = query
        .dimensions
        .iter()
        .map(|id| {
            registry
                .dimension(id)
                .ok_or_else(|| CompilerError::UnknownDimension(id.clone()))
        })
        .collect::<Result<Vec<&DimensionSpec>, CompilerError>>()?;

    let billing_metric = metrics
        .iter()
        .find(|metric| BILLING_SPEND_METRICS.contains(&metric.id.as_str()))
        .map(|metric| metric.id.clone());
    if let Some(metric) = &billing_metric {
        for dimension in &dimensions {
            ensure_billing_compatible(&dimension.id, metric)?;
        }
    }

    let mut filter_specs = Vec::new();
    for filter in &query.filters {
        let spec = registry
            .dimension(&filter.dimension)
            .ok_or_else(|| CompilerError::UnknownDimension(filter.dimension.clone()))?;
        if let Some(metric) = &billing_metric {
            ensure_billing_compatible(&spec.id, metric)?;
        }
        if !spec.filterable || filter.values.is_empty() {
            return Err(CompilerError::UnsupportedFilter(filter.dimension.clone()));
        }
        filter_specs.push((filter, spec));
    }

    if billing_metric.is_some() {
        return compile_billing_spend(tenant_u64, query, &metrics, &dimensions, &filter_specs);
    }

    let reusable = query.exclude_ivt
        && metrics.iter().all(|m| m.agg_hourly_expr.is_some())
        && dimensions.iter().all(|d| d.agg_hourly_col.is_some())
        && filter_specs.iter().all(|(_, d)| d.agg_hourly_col.is_some());

    let table = if reusable {
        BackingTable::AggHourly
    } else {
        BackingTable::EventsFinal
    };

    let mut select = Vec::new();
    let mut columns = Vec::new();
    for dimension in &dimensions {
        let expr = dimension_expr(dimension, table, &query.time_zone)
            .ok_or_else(|| CompilerError::UnknownDimension(dimension.id.clone()))?;
        select.push(format!("{expr} AS {}", dimension.id));
        columns.push(dimension.id.clone());
    }
    for metric in &metrics {
        select.push(format!("{} AS {}", metric_expr(metric, table), metric.id));
        columns.push(metric.id.clone());
    }

    // Binding #1 is always the tenant, so a report can never cross tenants.
    let mut bindings = vec![SqlParam::UInt64(tenant_u64)];
    let mut clauses = vec!["tenant_id = ?".to_string()];

    match table {
        BackingTable::AggHourly => {
            clauses.push("hour >= toDateTime(?)".to_string());
            bindings.push(SqlParam::Str(
                query.from.format("%Y-%m-%d %H:%M:%S").to_string(),
            ));
            clauses.push("hour < toDateTime(?)".to_string());
            bindings.push(SqlParam::Str(
                query.to.format("%Y-%m-%d %H:%M:%S").to_string(),
            ));
        }
        BackingTable::EventsFinal | BackingTable::BillingSpendJoin => {
            clauses.push("event_time >= toDateTime64(?, 3, 'UTC')".to_string());
            bindings.push(SqlParam::Str(
                query.from.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
            ));
            clauses.push("event_time < toDateTime64(?, 3, 'UTC')".to_string());
            bindings.push(SqlParam::Str(
                query.to.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
            ));
        }
    }

    if query.exclude_ivt {
        clauses.push(match table {
            BackingTable::AggHourly => "ivt = 0".to_string(),
            BackingTable::EventsFinal | BackingTable::BillingSpendJoin => {
                "traffic_class NOT IN ('givt', 'sivt')".to_string()
            }
        });
    }

    for (filter, spec) in &filter_specs {
        let expr = dimension_expr(spec, table, &query.time_zone)
            .ok_or_else(|| CompilerError::UnsupportedFilter(filter.dimension.clone()))?;
        let (clause, values) = filter_clause(&expr, filter, spec)?;
        clauses.push(clause);
        bindings.extend(values);
    }

    let group_by = if dimensions.is_empty() {
        String::new()
    } else {
        format!(
            " GROUP BY {}",
            dimensions
                .iter()
                .map(|d| d.id.clone())
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    let order_by = if dimensions.is_empty() {
        String::new()
    } else {
        format!(
            " ORDER BY {}",
            dimensions
                .iter()
                .map(|d| d.id.clone())
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    let limit = query.limit.clamp(1, MAX_LIMIT);

    let sql = format!(
        "SELECT {} FROM {} WHERE {}{}{} LIMIT {}",
        select.join(", "),
        table.as_str(),
        clauses.join(" AND "),
        group_by,
        order_by,
        limit
    );

    Ok(CompiledSql {
        table,
        sql,
        bindings,
        columns,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reports::StandardReport;

    fn tenant() -> TenantId {
        TenantId(1)
    }

    fn base() -> ReportQuery {
        ReportQuery {
            metrics: vec!["renders".to_string()],
            dimensions: vec!["day".to_string()],
            ..ReportQuery::default()
        }
    }

    #[test]
    fn overview_routes_to_agg_hourly_and_orders_clauses_validly() {
        let query = StandardReport::Overview.into_query(
            None,
            base().from,
            base().to,
            "Europe/Prague",
            true,
        );
        let compiled = compile_report(tenant(), &query).expect("compile");
        assert_eq!(compiled.table, BackingTable::AggHourly);
        assert!(compiled.sql.starts_with("SELECT "));
        assert_eq!(compiled.bindings[0], SqlParam::UInt64(1));
        assert!(compiled.sql.contains("FROM agg_hourly WHERE tenant_id = ?"));
        assert!(compiled.sql.contains("Europe/Prague"));

        let where_pos = compiled.sql.find(" WHERE ").expect("WHERE");
        let group_pos = compiled.sql.find(" GROUP BY ").expect("GROUP BY");
        let order_pos = compiled.sql.find(" ORDER BY ").expect("ORDER BY");
        let limit_pos = compiled.sql.find(" LIMIT ").expect("LIMIT");
        assert!(where_pos < group_pos && group_pos < order_pos && order_pos < limit_pos);

        // Table-qualified columns avoid ClickHouse Code 184 alias shadowing in sibling aggregates.
        assert!(compiled.sql.contains("sum(agg_hourly.renders)"));
        assert!(!compiled.sql.contains("sum(renders)"));
    }

    #[test]
    fn placement_report_routes_to_agg_hourly_and_quality_to_events_final() {
        let placement =
            StandardReport::ByPlacement.into_query(None, base().from, base().to, "UTC", true);
        let compiled = compile_report(tenant(), &placement).expect("compile");
        assert_eq!(compiled.table, BackingTable::AggHourly);
        assert!(compiled.sql.contains("sum(agg_hourly.requests)"));

        let quality =
            StandardReport::DataQuality.into_query(None, base().from, base().to, "UTC", true);
        let compiled = compile_report(tenant(), &quality).expect("compile");
        assert_eq!(compiled.table, BackingTable::EventsFinal);
        assert!(compiled.sql.contains("FROM events FINAL WHERE "));
    }

    #[test]
    fn dimension_injection_is_rejected() {
        let mut query = base();
        query.dimensions = vec!["country; DROP TABLE events".to_string()];
        assert_eq!(
            compile_report(tenant(), &query),
            Err(CompilerError::UnknownDimension(
                "country; DROP TABLE events".to_string()
            ))
        );
    }

    #[test]
    fn time_zone_injection_is_rejected() {
        let mut query = base();
        query.time_zone = "UTC') OR 1=1--".to_string();
        assert_eq!(
            compile_report(tenant(), &query),
            Err(CompilerError::InvalidTimeZone("UTC') OR 1=1--".to_string()))
        );
    }

    #[test]
    fn filter_values_stay_in_bindings_and_uint64_filters_are_typed() {
        let mut query = base();
        query.filters = vec![
            ReportFilter {
                dimension: "country".to_string(),
                op: FilterOp::Eq,
                values: vec!["CZ' OR '1'='1".to_string()],
            },
            ReportFilter {
                dimension: "shop_id".to_string(),
                op: FilterOp::Eq,
                values: vec!["42".to_string()],
            },
        ];
        let compiled = compile_report(tenant(), &query).expect("compile");
        assert!(!compiled.sql.contains("CZ' OR"));
        assert!(compiled
            .bindings
            .contains(&SqlParam::Str("CZ' OR '1'='1".to_string())));
        assert!(compiled.bindings.contains(&SqlParam::UInt64(42)));

        let mut bad_num = base();
        bad_num.filters = vec![ReportFilter {
            dimension: "shop_id".to_string(),
            op: FilterOp::Eq,
            values: vec!["not-a-number".to_string()],
        }];
        assert!(matches!(
            compile_report(tenant(), &bad_num),
            Err(CompilerError::InvalidFilterValue { .. })
        ));
    }

    #[test]
    fn in_filters_bind_every_value() {
        let mut query = base();
        query.filters = vec![ReportFilter {
            dimension: "device_class".to_string(),
            op: FilterOp::In,
            values: vec!["mobile".to_string(), "desktop".to_string()],
        }];
        let compiled = compile_report(tenant(), &query).expect("compile");
        assert!(compiled.sql.contains("IN (?, ?)"));
        assert_eq!(compiled.bindings.len(), 1 + 2 + 2);
    }

    #[test]
    fn invalid_date_ranges_and_tenant_ids_are_rejected() {
        let mut query = base();
        assert_eq!(
            compile_report(TenantId(0), &query),
            Err(CompilerError::InvalidTenantId)
        );
        assert_eq!(
            compile_report(TenantId(-1), &query),
            Err(CompilerError::InvalidTenantId)
        );

        query.from = query.to;
        assert_eq!(
            compile_report(tenant(), &query),
            Err(CompilerError::InvalidDateRange)
        );

        let mut wide = base();
        wide.from = wide.to - chrono::Duration::days(MAX_SPAN_DAYS + 1);
        assert_eq!(
            compile_report(tenant(), &wide),
            Err(CompilerError::InvalidDateRange)
        );
    }

    #[test]
    fn metric_and_dimension_limits_are_enforced() {
        let mut too_many_metrics = base();
        too_many_metrics.metrics = (0..=MAX_METRICS).map(|i| format!("m{i}")).collect();
        assert_eq!(
            compile_report(tenant(), &too_many_metrics),
            Err(CompilerError::TooManyMetrics(MAX_METRICS + 1))
        );

        let mut empty = base();
        empty.metrics.clear();
        assert_eq!(
            compile_report(tenant(), &empty),
            Err(CompilerError::EmptyMetrics)
        );

        let mut too_many_dims = base();
        too_many_dims.dimensions = (0..=MAX_DIMENSIONS).map(|i| format!("d{i}")).collect();
        assert_eq!(
            compile_report(tenant(), &too_many_dims),
            Err(CompilerError::TooManyDimensions(MAX_DIMENSIONS + 1))
        );

        let mut unknown_dim = base();
        unknown_dim.dimensions = vec!["nope".to_string()];
        assert_eq!(
            compile_report(tenant(), &unknown_dim),
            Err(CompilerError::UnknownDimension("nope".to_string()))
        );
    }

    #[test]
    fn exclude_ivt_false_forces_the_events_table() {
        let mut query = base();
        query.exclude_ivt = false;
        let compiled = compile_report(tenant(), &query).expect("compile");
        assert_eq!(compiled.table, BackingTable::EventsFinal);
        assert!(!compiled.sql.contains("ivt = 0"));
    }

    fn billing_query(metrics: &[&str], dimensions: &[&str], zone: &str) -> ReportQuery {
        ReportQuery {
            metrics: metrics.iter().map(|id| (*id).to_string()).collect(),
            dimensions: dimensions.iter().map(|id| (*id).to_string()).collect(),
            from: chrono::DateTime::parse_from_rfc3339("2026-12-14T00:00:00Z")
                .expect("from")
                .with_timezone(&Utc),
            to: chrono::DateTime::parse_from_rfc3339("2026-12-15T00:00:00Z")
                .expect("to")
                .with_timezone(&Utc),
            time_zone: zone.to_string(),
            ..ReportQuery::default()
        }
    }

    #[test]
    fn billing_metrics_compile_into_two_tenant_scoped_subqueries() {
        let query = billing_query(
            &["spend_minor", "cpm_minor", "cpc_minor", "cpa_minor", "roas"],
            &["day"],
            "UTC",
        );
        let compiled = compile_report(tenant(), &query).expect("compile");

        assert_eq!(compiled.table, BackingTable::BillingSpendJoin);
        assert_eq!(compiled.sql.matches("tenant_id = ?").count(), 2);
        assert!(compiled.sql.contains(
            "FROM events FINAL WHERE tenant_id = ? AND event_time >= toDateTime64(?, 3, 'UTC') \
             AND event_time < toDateTime64(?, 3, 'UTC') AND traffic_class NOT IN ('givt', 'sivt')"
        ));
        assert!(compiled.sql.contains(
            "FROM billing_spend_daily FINAL WHERE tenant_id = ? \
             AND billing_day >= toDate(toDateTime64(?, 3, 'UTC'), 'UTC') \
             AND billing_day <= toDate(toDateTime64(?, 3, 'UTC') - INTERVAL 1 MILLISECOND, 'UTC')"
        ));
        assert!(compiled.sql.contains(
            ") AS activity LEFT JOIN (SELECT tenant_id, billing_day AS day, \
             sum(billing_spend_daily.net_spend_minor) AS net_spend_minor, count() AS spend_rows"
        ));
        assert!(compiled
            .sql
            .contains("ON activity.tenant_id = spend.tenant_id AND activity.day = spend.day"));
        assert!(compiled.sql.contains("ORDER BY activity.day LIMIT"));
        assert!(
            compiled.sql.contains("CAST(NULL, 'Nullable(Int64)')"),
            "unsettled spend is NULL, not zero"
        );
        assert!(compiled.sql.contains("AS verified_viewables"));
        assert!(compiled.sql.contains("AS verified_confirmed_clicks"));
        assert!(compiled.sql.contains("AS verified_orders"));
        assert!(compiled.sql.contains("AS verified_revenue_minor"));
    }

    #[test]
    fn billing_bindings_repeat_the_tenant_and_window_for_each_subquery() {
        let query = billing_query(&["spend_minor"], &["day"], "UTC");
        let compiled = compile_report(tenant(), &query).expect("compile");
        let window = |text: &str| SqlParam::Str(text.to_string());
        assert_eq!(
            compiled.bindings,
            vec![
                SqlParam::UInt64(1),
                window("2026-12-14 00:00:00.000"),
                window("2026-12-15 00:00:00.000"),
                SqlParam::UInt64(1),
                window("2026-12-14 00:00:00.000"),
                window("2026-12-15 00:00:00.000"),
            ]
        );
    }

    #[test]
    fn billing_day_bounds_follow_the_report_time_zone() {
        let query = billing_query(&["spend_minor"], &["day"], "Europe/Prague");
        let compiled = compile_report(tenant(), &query).expect("compile");
        assert!(compiled
            .sql
            .contains("toDate(toDateTime64(?, 3, 'UTC'), 'Europe/Prague')"));
        assert!(compiled.sql.contains(
            "toDate(toDateTime64(?, 3, 'UTC') - INTERVAL 1 MILLISECOND, 'Europe/Prague')"
        ));
        assert!(compiled
            .sql
            .contains("toDate(events.event_time, 'Europe/Prague') AS day"));
    }

    #[test]
    fn ungrouped_billing_totals_join_on_the_tenant_alone() {
        let query = billing_query(&["spend_minor", "roas"], &[], "UTC");
        let compiled = compile_report(tenant(), &query).expect("compile");
        assert!(compiled
            .sql
            .contains("ON activity.tenant_id = spend.tenant_id LIMIT"));
        assert!(!compiled.sql.contains("ORDER BY"));
        assert!(compiled.sql.contains("GROUP BY tenant_id"));
        assert!(!compiled.sql.contains("GROUP BY tenant_id,"));
        assert_eq!(compiled.columns, vec!["spend_minor", "roas"]);
    }

    #[test]
    fn compatible_dimensions_compile_and_join_on_each_of_them() {
        let query = billing_query(
            &["spend_minor"],
            &["shop_id", "sponsor_id", "campaign_id"],
            "UTC",
        );
        let compiled = compile_report(tenant(), &query).expect("compile");
        for id in ["shop_id", "sponsor_id", "campaign_id"] {
            assert!(compiled
                .sql
                .contains(&format!("activity.{id} = spend.{id}")));
        }
        assert_eq!(
            compiled.columns,
            vec!["shop_id", "sponsor_id", "campaign_id", "spend_minor"]
        );
    }

    #[test]
    fn compatible_filters_are_bound_in_both_subqueries_in_order() {
        let mut query = billing_query(&["spend_minor"], &["day"], "UTC");
        query.filters = vec![
            ReportFilter {
                dimension: "sponsor_id".to_string(),
                op: FilterOp::Eq,
                values: vec!["7".to_string()],
            },
            ReportFilter {
                dimension: "campaign_id".to_string(),
                op: FilterOp::In,
                values: vec!["10".to_string(), "11".to_string()],
            },
        ];
        let compiled = compile_report(tenant(), &query).expect("compile");
        assert!(compiled.sql.contains("sponsor_id = ?"));
        assert!(compiled.sql.contains("campaign_id IN (?, ?)"));
        assert_eq!(compiled.sql.matches("sponsor_id = ?").count(), 2);
        assert_eq!(compiled.sql.matches("campaign_id IN (?, ?)").count(), 2);
        assert_eq!(
            compiled.bindings,
            vec![
                SqlParam::UInt64(1),
                SqlParam::Str("2026-12-14 00:00:00.000".to_string()),
                SqlParam::Str("2026-12-15 00:00:00.000".to_string()),
                SqlParam::UInt64(7),
                SqlParam::UInt64(10),
                SqlParam::UInt64(11),
                SqlParam::UInt64(1),
                SqlParam::Str("2026-12-14 00:00:00.000".to_string()),
                SqlParam::Str("2026-12-15 00:00:00.000".to_string()),
                SqlParam::UInt64(7),
                SqlParam::UInt64(10),
                SqlParam::UInt64(11),
            ]
        );
    }

    #[test]
    fn incompatible_dimensions_are_refused_for_every_billing_metric() {
        for metric in BILLING_SPEND_METRICS.iter().copied() {
            for dimension in ["creative_id", "placement_id", "hour", "country", "format"] {
                let query = billing_query(&[metric], &[dimension], "UTC");
                assert_eq!(
                    compile_report(tenant(), &query),
                    Err(CompilerError::UnsupportedDimensionForMetric {
                        dimension: dimension.to_string(),
                        metric: metric.to_string(),
                    }),
                    "{dimension} must not split {metric}"
                );
            }
        }
    }

    #[test]
    fn incompatible_filters_are_refused_before_they_reach_the_billing_join() {
        for dimension in ["creative_id", "placement_id", "hour", "country"] {
            let mut query = billing_query(&["cpc_minor"], &["day"], "UTC");
            query.filters = vec![ReportFilter {
                dimension: dimension.to_string(),
                op: FilterOp::Eq,
                values: vec!["1".to_string()],
            }];
            assert_eq!(
                compile_report(tenant(), &query),
                Err(CompilerError::UnsupportedDimensionForMetric {
                    dimension: dimension.to_string(),
                    metric: "cpc_minor".to_string(),
                }),
            );
        }
    }

    #[test]
    fn a_non_billing_metric_mixed_into_a_billing_query_joins_its_own_activity_column() {
        let query = billing_query(&["renders", "spend_minor"], &["campaign_id"], "UTC");
        let compiled = compile_report(tenant(), &query).expect("compile");
        assert!(compiled
            .sql
            .contains("countIf(event_type = 'render') AS renders"));
        assert!(compiled.sql.contains("activity.renders AS renders"));
        assert_eq!(
            compiled.columns,
            vec!["campaign_id", "renders", "spend_minor"]
        );
    }

    #[test]
    fn plain_reports_keep_their_events_or_hourly_table() {
        let query = billing_query(&["renders"], &["day"], "UTC");
        let compiled = compile_report(tenant(), &query).expect("compile");
        assert_ne!(compiled.table, BackingTable::BillingSpendJoin);
        assert!(!compiled.sql.contains("billing_spend_daily"));
    }

    #[test]
    fn the_billing_allow_list_matches_every_metric_that_reads_the_spend_side() {
        let registry = registry::registry().expect("registry");
        let reading_spend: Vec<&str> = registry
            .metrics
            .iter()
            .filter(|metric| metric.events_expr.contains("spend."))
            .map(|metric| metric.id.as_str())
            .collect();
        let mut listed: Vec<&str> = BILLING_SPEND_METRICS.to_vec();
        let mut reading = reading_spend.clone();
        listed.sort_unstable();
        reading.sort_unstable();
        assert_eq!(listed, reading);
    }

    #[test]
    fn limit_is_clamped() {
        let mut query = base();
        query.limit = 1_000_000;
        let compiled = compile_report(tenant(), &query).expect("compile");
        assert!(compiled.sql.ends_with(&format!("LIMIT {MAX_LIMIT}")));
    }
}
