//! Autopilot: the optimizers and jobs that run a shop continuously (`docs/AGENTIC.md` §3).
//!
//! Everything here is plain, deterministic Rust with a seed: Beta-Bernoulli Thompson sampling for
//! creative rotation, a LinUCB contextual bandit for carousel ranking, hourly anomaly detection,
//! daily fatigue detection, holdout evaluation with automatic rollback, and offline inverse
//! propensity replay.
//!
//! **No optimizers call an AI model.** If the provider is down, Autopilot keeps pacing, rotating,
//! detecting and rolling back; only language and vision features pause.

pub mod anomaly;
pub mod bandit;
pub mod contextual;
pub mod experiments;
pub mod fatigue;
pub mod guardrails;
pub mod ips;
pub mod jobs;
pub mod ranker;

pub use anomaly::{AnomalyVerdict, HourlyAnomalyDetector, Severity};
pub use bandit::{select_thompson_arm, ArmSelection, ArmStats, SeededRng};
pub use contextual::{context_features, ContextualBandit, PageType};
pub use experiments::{
    evaluate_and_rollback, evaluate_holdout, ArmPerformance, ExperimentState, ExperimentStore,
    HoldoutExperiment, HoldoutOutcome, HoldoutVerdict, MemoryExperimentStore,
    PostgresExperimentStore,
};
pub use fatigue::{detect_fatigue, CreativeDayStats, FatigueProposal, FatigueReport};
pub use guardrails::{apply_guardrails, GuardrailBlock, ShopGuardrails, SPONSOR_FREEZE_HOURS};
pub use ips::{evaluate_ips, evaluate_logging_policy, IpsReport, LoggedDecision, MAX_WEIGHT};
pub use jobs::{
    anomaly_pass, fatigue_pass, holdout_pass, load_targets, record_bandit_snapshot,
    run_anomaly_loop, run_fatigue_loop, run_holdout_loop, AlertSink, AutopilotMetrics,
    AutopilotTarget, ClickHouseMetrics, HourSample, MemoryMetrics, TracingAlerts,
};
pub use ranker::{rank_products, ProductCandidate, RankerConstraints};

#[cfg(test)]
mod tests {
    use super::*;
    use sc_actions::{AskReason, PolicyDecision, RiskClass};

    #[test]
    fn guardrails_downgrade_medium_automation_only() {
        let blocked = ShopGuardrails::new(2, 2);
        assert_eq!(
            apply_guardrails(PolicyDecision::Auto, RiskClass::Medium, &blocked),
            PolicyDecision::Ask {
                reason: AskReason::DailyMediumChangeCap
            }
        );
        let frozen = ShopGuardrails::new(5, 0).with_sponsor_guarantee_ending_in_hours(24);
        assert_eq!(
            apply_guardrails(PolicyDecision::Auto, RiskClass::Medium, &frozen),
            PolicyDecision::Ask {
                reason: AskReason::SponsorGuaranteeFreeze
            }
        );
        assert_eq!(
            apply_guardrails(PolicyDecision::Auto, RiskClass::Low, &blocked),
            PolicyDecision::Auto,
            "the daily cap only limits storefront (medium) changes"
        );
        let forbidden = PolicyDecision::Forbid {
            limit: sc_actions::HardLimit::ProductPriceOrStock,
        };
        assert_eq!(
            apply_guardrails(forbidden.clone(), RiskClass::Medium, &blocked),
            forbidden,
            "a hard limit is never downgraded to an approval"
        );
    }

    #[test]
    fn a_bandit_selection_can_be_logged_as_a_snapshot() {
        let arms = vec![ArmStats::new(1, 4, 10), ArmStats::new(2, 1, 10)];
        let selection = select_thompson_arm(&arms, 9, 0.05).expect("selection");
        assert!(selection.propensity_bp() > 0);
        assert!(arms.iter().any(|arm| arm.arm_id == selection.arm_id));
    }
}
