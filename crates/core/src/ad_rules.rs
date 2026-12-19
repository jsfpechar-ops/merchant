//! Equativ ad-serving guardrails and ad-safety validation (`docs/AD-SERVING.md` §1).
//!
//! These rules are enforced when a campaign, line item or creative is created, so an unsafe
//! creative can never reach a published setup document.

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum AdRuleError {
    #[error("href must be https:// or a site-relative path starting with /: {0}")]
    UnsafeHref(String),
    #[error("a daily goal cannot be paced; pacing requires an overall goal")]
    DailyGoalCannotUsePacing,
    #[error("sponsor-paid placements must name both the advertiser and the payer")]
    MissingSponsorTransparency,
    #[error("every placement needs a live house fallback")]
    MissingHouseFallback,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdRuleWarning {
    /// Equativ allows both goals, but only the daily goal paces; warn so the UI explains it.
    CombinedOverallAndDailyGoals,
}

/// Links are `https:` only, or site-relative. `javascript:`, `data:` and protocol-relative
/// URLs are rejected outright, as are whitespace/control characters (which browsers can
/// reinterpret as a new scheme or host) and a bare `https://` with no host segment.
pub fn validate_safe_href(href: &str) -> Result<(), AdRuleError> {
    if href.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(AdRuleError::UnsafeHref(href.to_string()));
    }
    let https_with_host = href
        .strip_prefix("https://")
        .is_some_and(|rest| !rest.is_empty() && !rest.starts_with('/'));
    let relative =
        href.starts_with('/') && !href.starts_with("//") && href.len() > 1 && !href.contains('\\');
    if https_with_host || relative {
        return Ok(());
    }
    Err(AdRuleError::UnsafeHref(href.to_string()))
}

/// A daily-only goal may not be paced; combined goals are allowed but warned about.
pub fn validate_goal_pacing(
    overall_goal: Option<u64>,
    daily_goal: Option<u64>,
    paced: bool,
) -> Result<Vec<AdRuleWarning>, AdRuleError> {
    if overall_goal.is_none() && daily_goal.is_some() && paced {
        return Err(AdRuleError::DailyGoalCannotUsePacing);
    }
    if overall_goal.is_some() && daily_goal.is_some() {
        return Ok(vec![AdRuleWarning::CombinedOverallAndDailyGoals]);
    }
    Ok(Vec::new())
}

/// DSA/consumer law: a paid placement must show who the advertiser is and who paid.
pub fn validate_sponsor_transparency(
    is_sponsor: bool,
    advertiser_name: &str,
    payer_name: &str,
) -> Result<(), AdRuleError> {
    if is_sponsor && (advertiser_name.trim().is_empty() || payer_name.trim().is_empty()) {
        return Err(AdRuleError::MissingSponsorTransparency);
    }
    Ok(())
}

/// No placement may be published without a live House fallback (`RUNTIME-PROTOCOL.md` §5.1).
pub fn validate_placement_fallback(has_live_house_fallback: bool) -> Result<(), AdRuleError> {
    if has_live_house_fallback {
        Ok(())
    } else {
        Err(AdRuleError::MissingHouseFallback)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_https_and_relative_hrefs() {
        assert_eq!(validate_safe_href("https://a.cz"), Ok(()));
        assert_eq!(validate_safe_href("/cat/1"), Ok(()));
    }

    #[test]
    fn rejects_unsafe_hrefs() {
        for href in [
            "http://a.cz",
            "javascript:alert(1)",
            "//evil.com",
            "",
            "data:text/html,x",
            "/",
            "https://",
            "https:///no-host",
            "https://a.cz/\nSet-Cookie: x",
            "https://a .cz",
            "/cat/1?q=a b",
            "https://a.cz/\u{1}",
        ] {
            assert!(validate_safe_href(href).is_err(), "{href} must be rejected");
        }
    }

    #[test]
    fn accepts_https_hrefs_with_query_strings_and_ports() {
        for href in ["https://a.cz/cat?q=1", "https://a.cz:8443/p", "/cat/1"] {
            assert!(validate_safe_href(href).is_ok(), "{href} must be accepted");
        }
    }

    #[test]
    fn daily_only_goal_cannot_be_paced() {
        assert_eq!(
            validate_goal_pacing(None, Some(1000), true),
            Err(AdRuleError::DailyGoalCannotUsePacing)
        );
        assert_eq!(validate_goal_pacing(None, Some(1000), false), Ok(vec![]));
    }

    #[test]
    fn combined_goals_warn() {
        assert_eq!(
            validate_goal_pacing(Some(5000), Some(1000), true),
            Ok(vec![AdRuleWarning::CombinedOverallAndDailyGoals])
        );
        assert_eq!(validate_goal_pacing(Some(5000), None, true), Ok(vec![]));
    }

    #[test]
    fn sponsor_needs_advertiser_and_payer() {
        assert_eq!(
            validate_sponsor_transparency(true, "Brand X", ""),
            Err(AdRuleError::MissingSponsorTransparency)
        );
        assert_eq!(
            validate_sponsor_transparency(true, "Brand X", "Brand X"),
            Ok(())
        );
        assert_eq!(validate_sponsor_transparency(false, "", ""), Ok(()));
    }

    #[test]
    fn placements_need_a_house_fallback() {
        assert_eq!(
            validate_placement_fallback(false),
            Err(AdRuleError::MissingHouseFallback)
        );
        assert_eq!(validate_placement_fallback(true), Ok(()));
    }
}
