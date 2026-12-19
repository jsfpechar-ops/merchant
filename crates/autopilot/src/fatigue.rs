//! Daily creative fatigue detection (`docs/AGENTIC.md` §3 "Creative fatigue").
//!
//! Compares a creative's click rate against its own first week (and against pooled priors) and
//! proposes a refresh. It only proposes: the proposal becomes a `medium` action and goes through
//! the policy engine like everything else.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Impressions below this are too thin to call a decay.
pub const MIN_IMPRESSIONS: u64 = 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreativeDayStats {
    pub creative_id: i64,
    /// Days since the creative went live; the first week is `0..7`.
    pub day: u32,
    pub viewable_impressions: u64,
    pub clicks: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FatigueProposal {
    /// Keep the creative, swap the copy and the crop.
    RefreshCreative,
    /// Produce new variants for the rotation bandit.
    NewVariants,
}

impl FatigueProposal {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RefreshCreative => "refresh_creative",
            Self::NewVariants => "new_variants",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FatigueReport {
    pub creative_id: i64,
    /// Click rate of the first week, in basis points.
    pub baseline_ctr_bp: i64,
    /// Click rate of the latest measured day, in basis points.
    pub latest_ctr_bp: i64,
    /// `baseline - latest`, in basis points: positive means the creative is tiring.
    pub decay_bp: i64,
    pub exhausted: bool,
    pub proposal: FatigueProposal,
    pub reason: String,
}

fn ctr_bp(clicks: u64, impressions: u64) -> Option<i64> {
    if impressions == 0 {
        return None;
    }
    Some((clicks as i64) * 10_000 / (impressions as i64))
}

/// Detects fatigue for every creative with enough data.
pub fn detect_fatigue(
    days: &[CreativeDayStats],
    prior_ctr_bp: i64,
    threshold_bp: i64,
) -> Vec<FatigueReport> {
    let mut per_creative: BTreeMap<i64, Vec<&CreativeDayStats>> = BTreeMap::new();
    for day in days {
        per_creative.entry(day.creative_id).or_default().push(day);
    }

    let mut reports = Vec::new();
    for (creative_id, mut history) in per_creative {
        history.sort_by_key(|day| day.day);
        let baseline_days: Vec<&&CreativeDayStats> =
            history.iter().filter(|day| day.day < 7).collect();
        let baseline_impressions: u64 = baseline_days
            .iter()
            .map(|day| day.viewable_impressions)
            .sum();
        let baseline_clicks: u64 = baseline_days.iter().map(|day| day.clicks).sum();
        let Some(baseline_ctr) = ctr_bp(baseline_clicks, baseline_impressions) else {
            continue;
        };
        let Some(latest) = history
            .iter()
            .filter(|day| day.day >= 7 && day.viewable_impressions >= MIN_IMPRESSIONS)
            .max_by_key(|day| day.day)
        else {
            continue;
        };
        let Some(latest_ctr) = ctr_bp(latest.clicks, latest.viewable_impressions) else {
            continue;
        };

        let decay_bp = baseline_ctr - latest_ctr;
        let exhausted = decay_bp >= threshold_bp && latest_ctr < prior_ctr_bp.max(1);
        let proposal = if latest_ctr * 2 < prior_ctr_bp {
            FatigueProposal::NewVariants
        } else {
            FatigueProposal::RefreshCreative
        };
        let reason = if exhausted {
            format!(
                "click rate fell from {baseline_ctr} to {latest_ctr} basis points since the first week"
            )
        } else {
            format!("click rate is {latest_ctr} basis points, in line with the first week")
        };

        reports.push(FatigueReport {
            creative_id,
            baseline_ctr_bp: baseline_ctr,
            latest_ctr_bp: latest_ctr,
            decay_bp,
            exhausted,
            proposal,
            reason,
        });
    }
    reports
}

/// Only the creative that actually tired becomes a proposal.
pub fn exhausted(reports: &[FatigueReport]) -> Vec<&FatigueReport> {
    reports.iter().filter(|report| report.exhausted).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(creative_id: i64, day: u32, impressions: u64, clicks: u64) -> CreativeDayStats {
        CreativeDayStats {
            creative_id,
            day,
            viewable_impressions: impressions,
            clicks,
        }
    }

    #[test]
    fn a_creative_that_decays_is_marked_exhausted() {
        let days = vec![
            day(1, 0, 2_000, 100),
            day(1, 1, 2_000, 100),
            day(1, 14, 4_000, 40),
        ];
        let reports = detect_fatigue(&days, 200, 100);
        assert_eq!(reports.len(), 1);
        assert!(reports[0].exhausted);
        assert!(reports[0].decay_bp > 0);
        assert_eq!(reports[0].proposal, FatigueProposal::RefreshCreative);
        assert!(reports[0].reason.contains("fell from"));
    }

    #[test]
    fn a_stable_creative_is_not_exhausted() {
        let days = vec![day(2, 0, 2_000, 100), day(2, 10, 4_000, 200)];
        let reports = detect_fatigue(&days, 200, 100);
        assert_eq!(reports.len(), 1);
        assert!(!reports[0].exhausted);
        assert!(!reports[0].reason.is_empty());
    }

    #[test]
    fn thin_days_are_ignored() {
        let days = vec![day(3, 0, 2_000, 100), day(3, 14, 10, 0)];
        let reports = detect_fatigue(&days, 200, 100);
        assert!(
            reports.is_empty(),
            "a day below the impression floor proves nothing"
        );
    }

    #[test]
    fn a_collapse_asks_for_new_variants() {
        let days = vec![day(4, 0, 2_000, 200), day(4, 20, 4_000, 10)];
        let reports = detect_fatigue(&days, 200, 100);
        assert_eq!(reports[0].proposal, FatigueProposal::NewVariants);
    }

    #[test]
    fn factories_are_not_required_and_ids_are_sorted() {
        let days = vec![
            day(9, 0, 2_000, 100),
            day(9, 14, 4_000, 40),
            day(5, 0, 2_000, 100),
            day(5, 14, 4_000, 30),
        ];
        let reports = detect_fatigue(&days, 200, 50);
        let ids: Vec<i64> = reports.iter().map(|report| report.creative_id).collect();
        assert_eq!(ids, vec![5, 9]);
        assert_eq!(exhausted(&reports).len(), 2);
    }
}
