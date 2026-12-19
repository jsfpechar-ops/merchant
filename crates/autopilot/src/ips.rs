//! Inverse propensity scoring for offline policy replay (`docs/AGENTIC.md` §3).
//!
//! Every automated decision logs the probability it was chosen with. That is enough to estimate how
//! a *candidate* policy would have performed on the same traffic, without putting it in front of a
//! single shopper. Weights are clipped (`max_weight = 10.0`) so one lucky tiny-propensity
//! observation cannot dominate the estimate.

use serde::{Deserialize, Serialize};

/// The default clip, as `docs/AGENTIC.md` §3 requires.
pub const MAX_WEIGHT: f64 = 10.0;

/// One logged decision: which arm was chosen, how likely that was, and what it earned.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LoggedDecision {
    pub decision_id: i64,
    pub arm_id: i64,
    /// The reward of the chosen arm: a click (`1.0`), an add-to-cart, or a click rate in `0..=1`.
    pub reward: f64,
    /// The propensity the logging policy chose this arm with. Always `> 0`.
    pub logged_propensity: f64,
}

impl LoggedDecision {
    pub fn new(decision_id: i64, arm_id: i64, reward: f64, logged_propensity: f64) -> Self {
        Self {
            decision_id,
            arm_id,
            reward,
            logged_propensity: logged_propensity.clamp(1e-6, 1.0),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IpsReport {
    pub decisions: usize,
    /// Value of the policy that actually ran, estimated by self-normalised IPS.
    pub baseline_value: f64,
    /// Value the candidate policy would have achieved on the same traffic.
    pub candidate_value: f64,
    /// `candidate_value - baseline_value`, the honest lift estimate.
    pub lift: f64,
    pub max_weight: f64,
    /// Decisions whose weight hit the clip.
    pub clipped: usize,
    /// Kish effective sample size: how many observations the estimate really rests on.
    pub effective_sample: f64,
}

impl IpsReport {
    pub fn candidate_beats_baseline(&self) -> bool {
        self.candidate_value > self.baseline_value
    }
}

/// Evaluates a candidate policy with clipped inverse propensity scoring.
///
/// `candidate_prob` returns the probability the candidate policy would pick the logged arm for that
/// decision (`0.0` when it would never pick it). The baseline is the logging policy's own value,
/// which self-normalised IPS estimates from the same decisions.
pub fn evaluate_ips(
    logged: &[LoggedDecision],
    candidate_prob: impl Fn(&LoggedDecision) -> f64,
) -> IpsReport {
    if logged.is_empty() {
        return IpsReport {
            decisions: 0,
            baseline_value: 0.0,
            candidate_value: 0.0,
            lift: 0.0,
            max_weight: MAX_WEIGHT,
            clipped: 0,
            effective_sample: 0.0,
        };
    }

    let mut baseline_sum = 0.0;
    let mut candidate_sum = 0.0;
    let mut candidate_weights = 0.0;
    let mut weight_squares = 0.0;
    let mut clipped = 0;

    for decision in logged {
        let propensity = decision.logged_propensity.clamp(1e-6, 1.0);
        let candidate = candidate_prob(decision).clamp(0.0, 1.0);
        let raw_weight = candidate / propensity;
        let weight = raw_weight.min(MAX_WEIGHT);
        if raw_weight > MAX_WEIGHT {
            clipped += 1;
        }
        baseline_sum += decision.reward;
        candidate_sum += weight * decision.reward;
        candidate_weights += weight;
        weight_squares += weight * weight;
    }

    let baseline_value = baseline_sum / logged.len() as f64;
    let candidate_value = if candidate_weights > 0.0 {
        candidate_sum / candidate_weights
    } else {
        0.0
    };
    let effective_sample = if weight_squares > 0.0 {
        candidate_weights * candidate_weights / weight_squares
    } else {
        0.0
    };

    IpsReport {
        decisions: logged.len(),
        baseline_value,
        candidate_value,
        lift: candidate_value - baseline_value,
        max_weight: MAX_WEIGHT,
        clipped,
        effective_sample,
    }
}

/// The logging policy's own estimate, for callers that only want the baseline: replaying it against
/// itself must produce zero lift, which is the sanity check on the whole estimator.
pub fn evaluate_logging_policy(logged: &[LoggedDecision]) -> IpsReport {
    evaluate_ips(logged, |decision| decision.logged_propensity)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic() -> Vec<LoggedDecision> {
        // Arm 1 earns 1.0, arm 2 earns 0.1. The logging policy explores arm 2 twice as often.
        let mut logged = Vec::new();
        for decision_id in 0..40 {
            if decision_id % 3 == 0 {
                logged.push(LoggedDecision::new(decision_id, 1, 1.0, 0.33));
            } else {
                logged.push(LoggedDecision::new(decision_id, 2, 0.1, 0.67));
            }
        }
        logged
    }

    #[test]
    fn a_better_candidate_policy_ranks_strictly_above_the_baseline() {
        let logged = synthetic();
        let report = evaluate_ips(
            &logged,
            |decision| if decision.arm_id == 1 { 1.0 } else { 0.0 },
        );
        assert!(
            report.candidate_beats_baseline(),
            "candidate {} vs baseline {}",
            report.candidate_value,
            report.baseline_value
        );
        assert!(report.lift > 0.0);
    }

    #[test]
    fn the_actual_logging_policy_scores_near_the_baseline() {
        let logged = synthetic();
        let report = evaluate_ips(&logged, |decision| decision.logged_propensity);
        assert!((report.lift).abs() < 1e-9, "lift was {}", report.lift);
    }

    #[test]
    fn clipping_bounds_one_extreme_observation() {
        let logged = vec![
            LoggedDecision::new(1, 1, 1.0, 0.05),
            LoggedDecision::new(2, 2, 0.0, 0.95),
        ];
        let report = evaluate_ips(&logged, |_| 1.0);
        assert!(report.max_weight <= MAX_WEIGHT);
        assert_eq!(report.clipped, 1, "the 1/0.05 weight must be clipped");
        assert!(report.effective_sample <= report.decisions as f64);
    }

    #[test]
    fn an_empty_log_is_an_empty_report() {
        let report = evaluate_ips(&[], |_| 1.0);
        assert_eq!(report.decisions, 0);
        assert_eq!(report.lift, 0.0);
        assert_eq!(report.effective_sample, 0.0);
    }

    #[test]
    fn a_policy_that_never_picks_the_logged_arm_has_no_value() {
        let logged = synthetic();
        let report = evaluate_ips(&logged, |_| 0.0);
        assert_eq!(report.candidate_value, 0.0);
        assert!(!report.candidate_beats_baseline());
    }

    proptest::prelude::proptest! {
        #[test]
        fn propensities_are_always_positive_and_bounded(propensity in 0.0_f64..1.0_f64) {
            let decision = LoggedDecision::new(1, 1, 1.0, propensity);
            proptest::prop_assert!(decision.logged_propensity > 0.0);
            proptest::prop_assert!(decision.logged_propensity <= 1.0);
            let report = evaluate_ips(&[decision], |_| 1.0);
            proptest::prop_assert!(report.candidate_value.is_finite());
        }
    }
}
