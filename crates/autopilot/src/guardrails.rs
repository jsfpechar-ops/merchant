//! Autopilot guardrails: the daily medium-change cap and the 48-hour sponsor-guarantee freeze
//! (`docs/AGENTIC.md` §2 "Autopilot's medium limits").
//!
//! These never turn a `Forbid` into anything else: hard limits are checked first and are
//! untouchable. Guardrails only downgrade an otherwise-allowed `Auto` to `Ask`.

use sc_actions::{AskReason, PolicyDecision, RiskClass};
use serde::{Deserialize, Serialize};

/// A guaranteed sponsor campaign ending inside the freeze window blocks automated storefront
/// changes on its placement.
pub const SPONSOR_FREEZE_HOURS: i64 = 48;

/// The live guardrail inputs for one shop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShopGuardrails {
    pub max_daily_medium_changes: i64,
    pub medium_changes_last_24h: i64,
    /// Hours until the nearest guaranteed sponsor campaign ends, when there is one.
    pub sponsor_guarantee_ends_in_hours: Option<i64>,
}

impl ShopGuardrails {
    pub fn new(max_daily_medium_changes: i64, medium_changes_last_24h: i64) -> Self {
        Self {
            max_daily_medium_changes: max_daily_medium_changes.max(0),
            medium_changes_last_24h: medium_changes_last_24h.max(0),
            sponsor_guarantee_ends_in_hours: None,
        }
    }

    pub fn with_sponsor_guarantee_ending_in_hours(mut self, hours: i64) -> Self {
        self.sponsor_guarantee_ends_in_hours = Some(hours);
        self
    }

    /// `true` when Autopilot has used up its storefront-change allowance for the last 24 hours.
    pub fn daily_cap_reached(&self) -> bool {
        self.medium_changes_last_24h >= self.max_daily_medium_changes
    }

    /// `true` when a guaranteed sponsor campaign ends inside the freeze window.
    pub fn inside_sponsor_freeze(&self) -> bool {
        self.sponsor_guarantee_ends_in_hours
            .is_some_and(|hours| hours <= SPONSOR_FREEZE_HOURS)
    }

    /// The reason a guardrail blocks automation, if any.
    pub fn block_reason(&self) -> Option<GuardrailBlock> {
        if self.daily_cap_reached() {
            return Some(GuardrailBlock::DailyMediumChangeCap);
        }
        if self.inside_sponsor_freeze() {
            return Some(GuardrailBlock::SponsorGuaranteeFreeze);
        }
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuardrailBlock {
    DailyMediumChangeCap,
    SponsorGuaranteeFreeze,
}

impl GuardrailBlock {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DailyMediumChangeCap => "daily_medium_change_cap",
            Self::SponsorGuaranteeFreeze => "sponsor_guarantee_freeze",
        }
    }
}

/// Downgrades an otherwise-allowed `Auto` decision to `Ask` when a guardrail blocks it.
///
/// `Forbid` and `Ask` pass through untouched, and `observe`/`low` automation is never limited by
/// these two rules: they exist to protect the storefront, not to slow read paths down.
pub fn apply_guardrails(
    decision: PolicyDecision,
    risk: RiskClass,
    guardrails: &ShopGuardrails,
) -> PolicyDecision {
    if !matches!(decision, PolicyDecision::Auto) || risk != RiskClass::Medium {
        return decision;
    }
    match guardrails.block_reason() {
        Some(GuardrailBlock::DailyMediumChangeCap) => PolicyDecision::Ask {
            reason: AskReason::DailyMediumChangeCap,
        },
        Some(GuardrailBlock::SponsorGuaranteeFreeze) => PolicyDecision::Ask {
            reason: AskReason::SponsorGuaranteeFreeze,
        },
        None => decision,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cap_is_inclusive() {
        let guardrails = ShopGuardrails::new(5, 5);
        assert!(guardrails.daily_cap_reached());
        assert_eq!(
            guardrails.block_reason(),
            Some(GuardrailBlock::DailyMediumChangeCap)
        );
        assert!(!ShopGuardrails::new(5, 4).daily_cap_reached());
    }

    #[test]
    fn a_guarantee_ending_within_48_hours_freezes_automation() {
        assert!(ShopGuardrails::new(5, 0)
            .with_sponsor_guarantee_ending_in_hours(24)
            .inside_sponsor_freeze());
        assert!(ShopGuardrails::new(5, 0)
            .with_sponsor_guarantee_ending_in_hours(48)
            .inside_sponsor_freeze());
        assert!(!ShopGuardrails::new(5, 0)
            .with_sponsor_guarantee_ending_in_hours(49)
            .inside_sponsor_freeze());
        assert!(!ShopGuardrails::new(5, 0).inside_sponsor_freeze());
    }

    #[test]
    fn the_cap_is_reported_before_the_freeze() {
        let guardrails = ShopGuardrails::new(1, 1).with_sponsor_guarantee_ending_in_hours(2);
        assert_eq!(
            guardrails.block_reason(),
            Some(GuardrailBlock::DailyMediumChangeCap)
        );
    }
}
