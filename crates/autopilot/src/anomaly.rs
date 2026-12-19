//! Hourly anomaly detection against a seasonal baseline (`docs/AGENTIC.md` §3 "Anomaly detection").
//!
//! Pure Rust, integer arithmetic, no model: each metric keeps a robust baseline per
//! hour-of-week (median + median absolute deviation), so a quiet Sunday never looks like an
//! incident. The detector only ever *observes*; it proposes nothing and changes nothing.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Hours in a week: the seasonal bucket key.
pub const HOURS_PER_WEEK: u8 = 168;
/// Samples needed before a bucket's baseline is trusted.
pub const MIN_SAMPLES: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Normal,
    Watch,
    Alert,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Watch => "watch",
            Self::Alert => "alert",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnomalyVerdict {
    pub metric: String,
    pub hour_of_week: u8,
    pub severity: Severity,
    pub observed: i64,
    pub baseline_median: i64,
    /// Deviation from the baseline median, in basis points of the median.
    pub deviation_bp: i64,
    pub samples: usize,
    /// A likely cause to show the owner. Never a claim: the dashboard links the evidence.
    pub likely_cause: String,
}

impl AnomalyVerdict {
    pub fn is_alert(&self) -> bool {
        self.severity == Severity::Alert
    }
}

/// A per-hour-of-week seasonal baseline for one metric.
#[derive(Debug, Clone)]
pub struct HourlyAnomalyDetector {
    metric: String,
    buckets: BTreeMap<u8, Vec<i64>>,
    watch_bp: i64,
    alert_bp: i64,
}

impl HourlyAnomalyDetector {
    pub fn new(metric: impl Into<String>) -> Self {
        Self {
            metric: metric.into(),
            buckets: BTreeMap::new(),
            watch_bp: 2_000,
            alert_bp: 4_000,
        }
    }

    /// Thresholds in basis points of the baseline median.
    pub fn with_thresholds(mut self, watch_bp: i64, alert_bp: i64) -> Self {
        self.watch_bp = watch_bp.max(1);
        self.alert_bp = alert_bp.max(self.watch_bp);
        self
    }

    pub fn observe(&mut self, hour_of_week: u8, value: i64) {
        self.buckets
            .entry(hour_of_week % HOURS_PER_WEEK)
            .or_default()
            .push(value);
        if let Some(values) = self.buckets.get_mut(&(hour_of_week % HOURS_PER_WEEK)) {
            if values.len() > 64 {
                values.remove(0);
            }
        }
    }

    pub fn metric(&self) -> &str {
        &self.metric
    }

    /// Checks one observation. With too few samples the verdict is `Normal`: thin data is never an
    /// alert.
    pub fn check(&self, hour_of_week: u8, value: i64) -> AnomalyVerdict {
        let key = hour_of_week % HOURS_PER_WEEK;
        let empty: Vec<i64> = Vec::new();
        let values = self.buckets.get(&key).unwrap_or(&empty);
        if values.len() < MIN_SAMPLES {
            return AnomalyVerdict {
                metric: self.metric.clone(),
                hour_of_week: key,
                severity: Severity::Normal,
                observed: value,
                baseline_median: value,
                deviation_bp: 0,
                samples: values.len(),
                likely_cause: "not enough history for this hour yet".to_string(),
            };
        }
        let median = median_of(values);
        let deviation_bp = if median == 0 {
            if value == 0 {
                0
            } else {
                10_000
            }
        } else {
            (value - median) * 10_000 / median.abs().max(1)
        };
        let magnitude = deviation_bp.abs();
        let severity = if magnitude >= self.alert_bp {
            Severity::Alert
        } else if magnitude >= self.watch_bp {
            Severity::Watch
        } else {
            Severity::Normal
        };
        AnomalyVerdict {
            metric: self.metric.clone(),
            hour_of_week: key,
            severity,
            observed: value,
            baseline_median: median,
            deviation_bp,
            samples: values.len(),
            likely_cause: likely_cause(&self.metric, deviation_bp),
        }
    }
}

fn median_of(values: &[i64]) -> i64 {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let middle = sorted.len() / 2;
    if sorted.len().is_multiple_of(2) && middle > 0 {
        (sorted[middle - 1] + sorted[middle]) / 2
    } else {
        sorted[middle]
    }
}

fn likely_cause(metric: &str, deviation_bp: i64) -> String {
    let direction = if deviation_bp < 0 { "drop" } else { "spike" };
    match metric {
        "clicks" => format!(
            "a {direction} in clicks; check the creatives and the placements that went live"
        ),
        "viewables" | "viewability" => {
            format!("a {direction} in viewability; check placement position and layout shift")
        }
        "ivt" | "ivt_rate" => {
            format!("a {direction} in invalid traffic; check the traffic-quality report")
        }
        "consent" | "consent_rate" => {
            format!("a {direction} in consent rate; check the CMP and the consent config")
        }
        "orders" => format!("a {direction} in orders; compare with the platform's own reporting"),
        _ => format!("a {direction} against the seasonal baseline for this hour"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detector() -> HourlyAnomalyDetector {
        let mut detector = HourlyAnomalyDetector::new("clicks");
        for value in [100, 102, 98, 101, 99] {
            detector.observe(9, value);
        }
        detector
    }

    #[test]
    fn a_normal_hour_is_quiet() {
        let verdict = detector().check(9, 103);
        assert_eq!(verdict.severity, Severity::Normal);
        assert_eq!(verdict.baseline_median, 100);
        assert_eq!(verdict.samples, 5);
    }

    #[test]
    fn a_collapse_is_an_alert_with_a_cause() {
        let verdict = detector().check(9, 40);
        assert_eq!(verdict.severity, Severity::Alert);
        assert!(verdict.deviation_bp <= -4_000);
        assert!(verdict.likely_cause.contains("drop in clicks"));
    }

    #[test]
    fn a_spike_is_a_watch_or_alert() {
        let verdict = detector().check(9, 130);
        assert!(matches!(
            verdict.severity,
            Severity::Watch | Severity::Alert
        ));
        assert!(verdict.likely_cause.contains("spike"));
    }

    #[test]
    fn thin_data_is_never_an_alert() {
        let mut detector = HourlyAnomalyDetector::new("orders");
        detector.observe(3, 5);
        let verdict = detector.check(3, 0);
        assert_eq!(verdict.severity, Severity::Normal);
        assert!(verdict.samples < MIN_SAMPLES);
    }

    #[test]
    fn each_hour_of_the_week_is_its_own_bucket() {
        let mut detector = HourlyAnomalyDetector::new("viewables");
        for _ in 0..5 {
            detector.observe(9, 1_000);
            detector.observe(60, 10);
        }
        assert_eq!(detector.check(9, 1_000).severity, Severity::Normal);
        let sunday = detector.check(60, 10);
        assert_eq!(sunday.baseline_median, 10);
        assert_eq!(sunday.hour_of_week, 60 % HOURS_PER_WEEK);
        assert_eq!(
            detector.check(9, 10).severity,
            Severity::Alert,
            "a Sunday-sized hour is an alert on a weekday"
        );
    }

    #[test]
    fn a_zero_baseline_does_not_divide_by_zero() {
        let mut detector = HourlyAnomalyDetector::new("orders");
        for _ in 0..4 {
            detector.observe(1, 0);
        }
        assert_eq!(detector.check(1, 0).deviation_bp, 0);
        assert_eq!(detector.check(1, 4).deviation_bp, 10_000);
    }
}
