//! The policy engine: autonomy level × risk class → `auto` / `ask` / `forbid`, plus the hard
//! limits that nobody can override (`docs/AGENTIC.md` §2).
//!
//! Hard limits are checked first and are entirely independent of the autonomy level, the actor
//! and the model output that produced the request. A `high`-risk action is never auto-approved,
//! not even for an explicit human actor: it always becomes an `awaiting_approval` row first.

use crate::registry::ActionDefinition;
use crate::risk::{Actor, AskReason, AutonomyLevel, HardLimit, PolicyDecision, RiskClass};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::BTreeMap;

/// Input keys that only ever describe a product price, discount or stock mutation.
const FORBIDDEN_MUTATION_KEYS: [&str; 9] = [
    "price_minor",
    "was_price_minor",
    "discount_minor",
    "discount_pct",
    "stock",
    "stock_quantity",
    "in_stock",
    "inventory",
    "stock_count",
];

/// Action names that would mutate the platform catalog and must never exist in the registry.
const FORBIDDEN_ACTION_NAMES: [&str; 5] = [
    "set_product_price",
    "set_price",
    "set_stock",
    "set_discount",
    "update_product",
];

/// Page types that belong to the checkout/payment flow (PCI DSS v4.0 §6.4.3).
const PAYMENT_PAGE_TYPES: [&str; 9] = [
    "checkout",
    "checkout_step",
    "payment",
    "payment_step",
    "payment_gateway",
    "cart_payment",
    "order_payment",
    "billing",
    "billing_address",
];

/// One catalog product as far as the claims check is concerned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogProduct {
    pub ext_id: String,
    pub price_minor: i64,
    /// Only a compliant, platform-supplied was-price may support a `was`/discount claim.
    pub was_price_minor: Option<i64>,
}

/// The catalog slice a policy decision needs to verify discount claims (EU Omnibus).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CatalogClaims {
    products: BTreeMap<String, CatalogProduct>,
}

impl CatalogClaims {
    pub fn new(products: impl IntoIterator<Item = CatalogProduct>) -> Self {
        let mut map = BTreeMap::new();
        for product in products {
            map.insert(product.ext_id.clone(), product);
        }
        Self { products: map }
    }

    pub fn product(&self, ext_id: &str) -> Option<&CatalogProduct> {
        self.products.get(ext_id)
    }

    pub fn is_empty(&self) -> bool {
        self.products.is_empty()
    }
}

/// A live guaranteed sponsor campaign that ends inside the 48-hour freeze window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SponsorFreeze {
    pub campaign_id: i64,
    pub guaranteed_ends_at: DateTime<Utc>,
}

/// Everything the policy engine needs to decide one request. Built by the caller from
/// `shop_autonomy_configs`, `action_executions` and the catalog, so the engine itself stays pure.
#[derive(Debug, Clone)]
pub struct PolicyContext {
    pub autonomy: AutonomyLevel,
    pub max_daily_medium_changes: u32,
    pub medium_changes_last_24h: u32,
    pub sponsor_guarantee_freeze: Option<SponsorFreeze>,
    /// Contracted `budget_minor` ceiling of the campaign the request targets, when it has one.
    pub sponsor_budget_ceiling_minor: Option<i64>,
    pub catalog: CatalogClaims,
    pub now: DateTime<Utc>,
}

impl PolicyContext {
    /// An `Autopilot` shop with the migration defaults and no sponsors.
    pub fn autopilot(now: DateTime<Utc>) -> Self {
        Self {
            autonomy: AutonomyLevel::Autopilot,
            max_daily_medium_changes: 5,
            medium_changes_last_24h: 0,
            sponsor_guarantee_freeze: None,
            sponsor_budget_ceiling_minor: None,
            catalog: CatalogClaims::default(),
            now,
        }
    }

    pub fn copilot(now: DateTime<Utc>) -> Self {
        Self {
            autonomy: AutonomyLevel::Copilot,
            ..Self::autopilot(now)
        }
    }

    pub fn advisor(now: DateTime<Utc>) -> Self {
        Self {
            autonomy: AutonomyLevel::Advisor,
            ..Self::autopilot(now)
        }
    }

    /// `true` when Autopilot has already used its daily storefront-change allowance.
    pub fn daily_cap_reached(&self) -> bool {
        self.medium_changes_last_24h >= self.max_daily_medium_changes
    }

    /// `true` when a guaranteed sponsor campaign ends inside the next 48 hours.
    pub fn inside_sponsor_freeze(&self) -> bool {
        self.sponsor_guarantee_freeze
            .as_ref()
            .is_some_and(|freeze| {
                freeze.guaranteed_ends_at <= self.now + chrono::Duration::hours(48)
            })
    }
}

/// Stateless policy engine. Every entry point of the platform calls [`PolicyEngine::decide`]
/// before it touches a shop.
#[derive(Debug, Clone, Copy, Default)]
pub struct PolicyEngine;

impl PolicyEngine {
    /// Decides one request. `input` is the raw action input; it is inspected, never executed.
    pub fn decide(
        action: &ActionDefinition,
        input: &Value,
        actor: &Actor,
        ctx: &PolicyContext,
    ) -> PolicyDecision {
        if let Some(limit) = hard_limit_violation(action.name, input, ctx) {
            return PolicyDecision::Forbid { limit };
        }
        let risk = action.risk;
        if actor.is_explicit_human_action() {
            return if risk == RiskClass::High {
                PolicyDecision::Ask {
                    reason: AskReason::IndividualApproval,
                }
            } else {
                PolicyDecision::Auto
            };
        }

        match actor {
            Actor::Advisor => match risk {
                RiskClass::Observe => PolicyDecision::Auto,
                RiskClass::Low | RiskClass::Medium | RiskClass::High => PolicyDecision::Ask {
                    reason: AskReason::IndividualApproval,
                },
            },
            Actor::Mcp { .. } => match risk {
                RiskClass::Observe | RiskClass::Low => PolicyDecision::Auto,
                RiskClass::Medium => PolicyDecision::Ask {
                    reason: AskReason::DiffConfirmationToken,
                },
                RiskClass::High => PolicyDecision::Ask {
                    reason: AskReason::IndividualApproval,
                },
            },
            Actor::Autopilot => Self::autopilot_decision(risk, ctx),
            Actor::Human { .. } | Actor::ApiKey { .. } => PolicyDecision::Auto,
        }
    }

    /// The `Copilot`/`Autopilot` matrix from `docs/AGENTIC.md` §2, including the two Autopilot
    /// `medium` limits (daily cap and the 48-hour sponsor-guarantee freeze).
    fn autopilot_decision(risk: RiskClass, ctx: &PolicyContext) -> PolicyDecision {
        match risk {
            RiskClass::Observe => PolicyDecision::Auto,
            RiskClass::Low => match ctx.autonomy {
                AutonomyLevel::Advisor => PolicyDecision::Ask {
                    reason: AskReason::IndividualApproval,
                },
                AutonomyLevel::Copilot | AutonomyLevel::Autopilot => PolicyDecision::Auto,
            },
            RiskClass::High => PolicyDecision::Ask {
                reason: AskReason::IndividualApproval,
            },
            RiskClass::Medium => match ctx.autonomy {
                AutonomyLevel::Advisor => PolicyDecision::Ask {
                    reason: AskReason::IndividualApproval,
                },
                AutonomyLevel::Copilot => PolicyDecision::Ask {
                    reason: AskReason::WeeklyReviewBundle,
                },
                AutonomyLevel::Autopilot => {
                    if ctx.daily_cap_reached() {
                        PolicyDecision::Ask {
                            reason: AskReason::DailyMediumChangeCap,
                        }
                    } else if ctx.inside_sponsor_freeze() {
                        PolicyDecision::Ask {
                            reason: AskReason::SponsorGuaranteeFreeze,
                        }
                    } else {
                        PolicyDecision::Auto
                    }
                }
            },
        }
    }
}

/// `Some(HardLimit)` when the request must be refused regardless of who asks.
fn hard_limit_violation(name: &str, input: &Value, ctx: &PolicyContext) -> Option<HardLimit> {
    if FORBIDDEN_ACTION_NAMES.contains(&name) {
        return Some(HardLimit::ProductPriceOrStock);
    }
    if let Some(page_type) = payment_page_type(input) {
        return Some(HardLimit::PaymentStep { page_type });
    }
    if mutates_product_catalog(input) {
        return Some(HardLimit::ProductPriceOrStock);
    }
    if input
        .get("checks_passed")
        .and_then(Value::as_bool)
        .is_some_and(|passed| !passed)
    {
        return Some(HardLimit::FailedCreativeChecks);
    }
    if input
        .get("publishable")
        .and_then(Value::as_bool)
        .is_some_and(|publishable| !publishable)
    {
        return Some(HardLimit::FailedCreativeChecks);
    }
    if let Some(limit) = unsupported_claim(input, ctx) {
        return Some(limit);
    }
    if let Some(limit) = sponsor_budget_overrun(input, ctx) {
        return Some(limit);
    }
    None
}

/// Walks the input and reports the first forbidden catalog-mutation key outside a `claim` block.
fn mutates_product_catalog(input: &Value) -> bool {
    fn walk(value: &Value, in_claim: bool) -> bool {
        match value {
            Value::Object(map) => map.iter().any(|(key, child)| {
                if key == "claim" {
                    return walk(child, true);
                }
                if !in_claim && FORBIDDEN_MUTATION_KEYS.contains(&key.as_str()) {
                    return true;
                }
                walk(child, in_claim)
            }),
            Value::Array(items) => items.iter().any(|item| walk(item, in_claim)),
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => false,
        }
    }
    walk(input, false)
}

fn normalized_page_type(raw: &str) -> String {
    raw.trim().to_ascii_lowercase().replace([' ', '-'], "_")
}

fn is_payment_page(raw: &str) -> bool {
    let normalized = normalized_page_type(raw);
    PAYMENT_PAGE_TYPES.contains(&normalized.as_str())
        || normalized.contains("checkout")
        || normalized.contains("payment")
}

fn payment_page_type(input: &Value) -> Option<String> {
    if let Some(single) = input.get("page_type").and_then(Value::as_str) {
        if is_payment_page(single) {
            return Some(single.to_string());
        }
    }
    let page_types = input.get("page_types")?.as_array()?;
    for page_type in page_types {
        if let Some(raw) = page_type.as_str() {
            if is_payment_page(raw) {
                return Some(raw.to_string());
            }
        }
    }
    None
}

/// Verifies a price/discount claim against the catalog (EU Omnibus, unfair-practice rules).
fn unsupported_claim(input: &Value, ctx: &PolicyContext) -> Option<HardLimit> {
    let claim = input.get("claim")?;
    let claim_text = claim
        .get("text")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| serde_json::to_string(claim).unwrap_or_else(|_| "claim".to_string()));
    let ext_id = claim.get("product_ext_id").and_then(Value::as_str)?;
    let Some(product) = ctx.catalog.product(ext_id) else {
        return Some(HardLimit::UnsupportedDiscountClaim { claim: claim_text });
    };

    match claim.get("kind").and_then(Value::as_str) {
        Some("discount_percent") => {
            let Some(percent_bp) = claim.get("percent_bp").and_then(Value::as_i64) else {
                return Some(HardLimit::UnsupportedDiscountClaim { claim: claim_text });
            };
            let Some(was_price_minor) = product.was_price_minor else {
                return Some(HardLimit::UnsupportedDiscountClaim { claim: claim_text });
            };
            if was_price_minor <= 0 || was_price_minor <= product.price_minor {
                return Some(HardLimit::UnsupportedDiscountClaim { claim: claim_text });
            }
            let actual_bp = (was_price_minor - product.price_minor) * 10_000 / was_price_minor;
            // The announced reduction may never overstate the real one, and a claim that
            // understates it by more than one percentage point is a different claim entirely.
            if percent_bp > actual_bp || actual_bp - percent_bp > 100 {
                return Some(HardLimit::UnsupportedDiscountClaim { claim: claim_text });
            }
            None
        }
        Some("price") => {
            let Some(claimed_price) = claim.get("price_minor").and_then(Value::as_i64) else {
                return Some(HardLimit::UnsupportedDiscountClaim { claim: claim_text });
            };
            if claimed_price != product.price_minor {
                return Some(HardLimit::UnsupportedDiscountClaim { claim: claim_text });
            }
            None
        }
        _ => Some(HardLimit::UnsupportedDiscountClaim { claim: claim_text }),
    }
}

fn sponsor_budget_overrun(input: &Value, ctx: &PolicyContext) -> Option<HardLimit> {
    let requested_minor = input.get("budget_minor").and_then(Value::as_i64)?;
    if requested_minor < 0 {
        return Some(HardLimit::SponsorBudgetExceeded {
            requested_minor,
            ceiling_minor: 0,
        });
    }
    let ceiling_minor = ctx.sponsor_budget_ceiling_minor?;
    if requested_minor > ceiling_minor {
        return Some(HardLimit::SponsorBudgetExceeded {
            requested_minor,
            ceiling_minor,
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::ActionRegistry;
    use chrono::TimeZone;
    use proptest::prelude::*;
    use serde_json::json;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2027, 3, 1, 9, 0, 0)
            .single()
            .expect("valid timestamp")
    }

    fn catalog() -> CatalogClaims {
        CatalogClaims::new([
            CatalogProduct {
                ext_id: "SKU-1".to_string(),
                price_minor: 79_900,
                was_price_minor: Some(99_900),
            },
            CatalogProduct {
                ext_id: "SKU-2".to_string(),
                price_minor: 49_900,
                was_price_minor: None,
            },
        ])
    }

    fn ctx(autonomy: AutonomyLevel) -> PolicyContext {
        PolicyContext {
            autonomy,
            max_daily_medium_changes: 5,
            medium_changes_last_24h: 0,
            sponsor_guarantee_freeze: None,
            sponsor_budget_ceiling_minor: Some(500_000),
            catalog: catalog(),
            now: now(),
        }
    }

    fn decide(name: &str, input: Value, actor: Actor, ctx: &PolicyContext) -> PolicyDecision {
        let action = ActionRegistry::get(name).expect("registered action");
        PolicyEngine::decide(action, &input, &actor, ctx)
    }

    #[test]
    fn autopilot_still_forbids_payment_pages_price_edits_and_budget_overruns() {
        let autopilot = ctx(AutonomyLevel::Autopilot);

        let payment = decide(
            "set_placement_enabled",
            json!({ "shop_id": 1, "placement_id": 2, "enabled": true, "page_types": ["home", "checkout"] }),
            Actor::Autopilot,
            &autopilot,
        );
        assert_eq!(
            payment,
            PolicyDecision::Forbid {
                limit: HardLimit::PaymentStep {
                    page_type: "checkout".to_string()
                }
            }
        );

        let price_edit = decide(
            "create_campaign_draft",
            json!({ "shop_id": 1, "name": "Spring", "price_minor": 12_900 }),
            Actor::Autopilot,
            &autopilot,
        );
        assert_eq!(
            price_edit,
            PolicyDecision::Forbid {
                limit: HardLimit::ProductPriceOrStock
            }
        );

        let budget = decide(
            "adjust_sponsor_budget",
            json!({ "shop_id": 1, "campaign_id": 3, "budget_minor": 600_000 }),
            Actor::Autopilot,
            &autopilot,
        );
        assert_eq!(
            budget,
            PolicyDecision::Forbid {
                limit: HardLimit::SponsorBudgetExceeded {
                    requested_minor: 600_000,
                    ceiling_minor: 500_000
                }
            }
        );
    }

    #[test]
    fn no_actor_can_override_a_hard_limit() {
        let overrun = json!({ "shop_id": 1, "campaign_id": 3, "budget_minor": 900_000 });
        for actor in [
            Actor::Autopilot,
            Actor::Advisor,
            Actor::Mcp {
                client: "claude".to_string(),
            },
            Actor::Human { user_id: 7 },
            Actor::ApiKey { key_id: 9 },
        ] {
            let decision = decide(
                "adjust_sponsor_budget",
                overrun.clone(),
                actor.clone(),
                &ctx(AutonomyLevel::Autopilot),
            );
            assert!(
                decision.is_forbidden(),
                "{} must not override the sponsor budget hard limit",
                actor.as_log_value()
            );
        }
    }

    #[test]
    fn autonomy_matrix_matches_the_documented_decisions() {
        let low = json!({ "shop_id": 1, "line_item_id": 2 });
        let medium = json!({ "shop_id": 1, "campaign_id": 2 });

        for (autonomy, expected_low, expected_medium) in [
            (
                AutonomyLevel::Advisor,
                PolicyDecision::Ask {
                    reason: AskReason::IndividualApproval,
                },
                PolicyDecision::Ask {
                    reason: AskReason::IndividualApproval,
                },
            ),
            (
                AutonomyLevel::Copilot,
                PolicyDecision::Auto,
                PolicyDecision::Ask {
                    reason: AskReason::WeeklyReviewBundle,
                },
            ),
            (
                AutonomyLevel::Autopilot,
                PolicyDecision::Auto,
                PolicyDecision::Auto,
            ),
        ] {
            let context = ctx(autonomy);
            assert_eq!(
                decide("pause", low.clone(), Actor::Autopilot, &context),
                expected_low,
                "{} low",
                autonomy.as_str()
            );
            assert_eq!(
                decide("publish", medium.clone(), Actor::Autopilot, &context),
                expected_medium,
                "{} medium",
                autonomy.as_str()
            );
        }
    }

    #[test]
    fn autopilot_medium_changes_stop_at_the_daily_cap_and_sponsor_freeze() {
        let mut capped = ctx(AutonomyLevel::Autopilot);
        capped.medium_changes_last_24h = 5;
        assert_eq!(
            decide(
                "publish",
                json!({ "shop_id": 1, "campaign_id": 2 }),
                Actor::Autopilot,
                &capped
            ),
            PolicyDecision::Ask {
                reason: AskReason::DailyMediumChangeCap
            }
        );

        let mut frozen = ctx(AutonomyLevel::Autopilot);
        frozen.sponsor_guarantee_freeze = Some(SponsorFreeze {
            campaign_id: 44,
            guaranteed_ends_at: now() + chrono::Duration::hours(24),
        });
        assert_eq!(
            decide(
                "publish",
                json!({ "shop_id": 1, "campaign_id": 2 }),
                Actor::Autopilot,
                &frozen
            ),
            PolicyDecision::Ask {
                reason: AskReason::SponsorGuaranteeFreeze
            }
        );
        assert!(frozen.inside_sponsor_freeze());
    }

    #[test]
    fn high_risk_is_never_auto_approved() {
        let budget = json!({ "shop_id": 1, "campaign_id": 3, "budget_minor": 100_000 });
        for actor in [
            Actor::Human { user_id: 1 },
            Actor::ApiKey { key_id: 2 },
            Actor::Autopilot,
            Actor::Advisor,
            Actor::Mcp {
                client: "cursor".to_string(),
            },
        ] {
            let decision = decide(
                "adjust_sponsor_budget",
                budget.clone(),
                actor.clone(),
                &ctx(AutonomyLevel::Autopilot),
            );
            assert_eq!(
                decision,
                PolicyDecision::Ask {
                    reason: AskReason::IndividualApproval
                },
                "{} must be asked individually",
                actor.as_log_value()
            );
        }
    }

    #[test]
    fn discount_claims_must_be_supported_by_the_catalog() {
        let supported = json!({
            "shop_id": 1,
            "campaign_id": 2,
            "checks_passed": true,
            "claim": { "kind": "discount_percent", "percent_bp": 2000, "product_ext_id": "SKU-1", "text": "-20%" }
        });
        assert_eq!(
            decide(
                "publish_campaign",
                supported,
                Actor::Autopilot,
                &ctx(AutonomyLevel::Autopilot)
            ),
            PolicyDecision::Auto
        );

        let unsupported = json!({
            "shop_id": 1,
            "campaign_id": 2,
            "claim": { "kind": "discount_percent", "percent_bp": 3500, "product_ext_id": "SKU-1", "text": "-35%" }
        });
        assert!(matches!(
            decide(
                "publish_campaign",
                unsupported,
                Actor::Autopilot,
                &ctx(AutonomyLevel::Autopilot)
            ),
            PolicyDecision::Forbid {
                limit: HardLimit::UnsupportedDiscountClaim { .. }
            }
        ));

        let missing_was_price = json!({
            "shop_id": 1,
            "campaign_id": 2,
            "claim": { "kind": "discount_percent", "percent_bp": 1000, "product_ext_id": "SKU-2" }
        });
        assert!(matches!(
            decide(
                "publish_campaign",
                missing_was_price,
                Actor::Autopilot,
                &ctx(AutonomyLevel::Autopilot)
            ),
            PolicyDecision::Forbid {
                limit: HardLimit::UnsupportedDiscountClaim { .. }
            }
        ));
    }

    #[test]
    fn failed_creative_checks_block_publishing() {
        let failed = json!({ "shop_id": 1, "campaign_id": 2, "checks_passed": false });
        assert_eq!(
            decide(
                "publish_campaign",
                failed,
                Actor::Human { user_id: 1 },
                &ctx(AutonomyLevel::Copilot)
            ),
            PolicyDecision::Forbid {
                limit: HardLimit::FailedCreativeChecks
            }
        );
    }

    #[test]
    fn human_dashboard_actions_stay_immediate() {
        let context = ctx(AutonomyLevel::Copilot);
        assert_eq!(
            decide(
                "create_campaign_draft",
                json!({ "shop_id": 1, "name": "Spring" }),
                Actor::Human { user_id: 12 },
                &context
            ),
            PolicyDecision::Auto
        );
        assert_eq!(
            decide(
                "set_placement_enabled",
                json!({ "shop_id": 1, "placement_id": 2, "enabled": true, "page_types": ["home"] }),
                Actor::Human { user_id: 12 },
                &context
            ),
            PolicyDecision::Auto
        );
    }

    #[test]
    fn mcp_medium_requests_need_a_confirmation_token() {
        assert_eq!(
            decide(
                "publish",
                json!({ "shop_id": 1, "campaign_id": 2 }),
                Actor::Mcp {
                    client: "claude".to_string()
                },
                &ctx(AutonomyLevel::Autopilot)
            ),
            PolicyDecision::Ask {
                reason: AskReason::DiffConfirmationToken
            }
        );
        assert_eq!(
            decide(
                "list_campaigns",
                json!({ "shop_id": 1 }),
                Actor::Mcp {
                    client: "claude".to_string()
                },
                &ctx(AutonomyLevel::Autopilot)
            ),
            PolicyDecision::Auto
        );
    }

    #[test]
    fn payment_pages_are_recognized_through_case_and_separators() {
        for page_type in [
            "Checkout",
            "payment-step",
            "PAYMENT_GATEWAY",
            "checkout_step",
        ] {
            assert!(
                is_payment_page(page_type),
                "{page_type} must be a payment step"
            );
        }
        for page_type in ["home", "product", "category", "thank_you", "cart"] {
            assert!(!is_payment_page(page_type), "{page_type} is allowed");
        }
    }

    proptest! {
        #[test]
        fn arbitrary_budgets_never_exceed_the_ceiling(requested in 0_i64..2_000_000) {
            let decision = decide(
                "adjust_sponsor_budget",
                json!({ "shop_id": 1, "campaign_id": 3, "budget_minor": requested }),
                Actor::Autopilot,
                &ctx(AutonomyLevel::Autopilot),
            );
            let asked = matches!(decision, PolicyDecision::Ask { .. });
            prop_assert!(decision.is_auto() || decision.is_forbidden() || asked);
            if requested > 500_000 {
                prop_assert!(decision.is_forbidden());
            }
        }
    }
}
