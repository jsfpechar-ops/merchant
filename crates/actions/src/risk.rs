//! Risk classes, autonomy levels, actors and the policy decision vocabulary
//! (`docs/AGENTIC.md` §2).
//!
//! The whole crate exists so that no caller — dashboard, REST API, Advisor, Autopilot or an MCP
//! client — can mutate a shop without passing [`crate::PolicyEngine`] and appending to
//! `action_executions`.

use serde::{Deserialize, Serialize};

/// How much a change can hurt if it is wrong (`docs/AGENTIC.md` §2 "Actions").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskClass {
    /// Read-only: never mutates anything.
    Observe,
    /// Reversible, no money and no legal consequence.
    Low,
    /// Visible on the storefront.
    Medium,
    /// Money, sponsors, legal, or anything irreversible.
    High,
}

impl RiskClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Observe => "observe",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }

    /// `low` and `medium` changes must be undoable (`docs/AGENTIC.md` §2).
    pub fn requires_undo(self) -> bool {
        matches!(self, Self::Low | Self::Medium)
    }

    pub fn from_db(raw: &str) -> Self {
        match raw {
            "observe" => Self::Observe,
            "medium" => Self::Medium,
            "high" => Self::High,
            _ => Self::Low,
        }
    }

    /// Only these classes may ever be applied without asking a human first.
    pub fn is_auto_eligible(self) -> bool {
        matches!(self, Self::Observe | Self::Low)
    }
}

/// Per-shop autonomy level; the owner chooses it and Copilot is the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutonomyLevel {
    Advisor,
    Copilot,
    Autopilot,
}

impl AutonomyLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Advisor => "advisor",
            Self::Copilot => "copilot",
            Self::Autopilot => "autopilot",
        }
    }

    pub fn from_db(raw: &str) -> Option<Self> {
        match raw {
            "advisor" => Some(Self::Advisor),
            "copilot" => Some(Self::Copilot),
            "autopilot" => Some(Self::Autopilot),
            _ => None,
        }
    }

    /// Default when a shop has no [`crate::AutonomyConfig`] row yet.
    pub fn default_for_shops() -> Self {
        Self::Copilot
    }
}

/// Who is asking for the change. Every action log row carries this verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Actor {
    Human { user_id: i64 },
    ApiKey { key_id: i64 },
    Autopilot,
    Advisor,
    Mcp { client: String },
}

impl Actor {
    /// The `action_executions.actor` value: `human:<id>` | `apikey:<id>` | `autopilot` |
    /// `advisor` | `mcp:<client>`.
    pub fn as_log_value(&self) -> String {
        match self {
            Self::Human { user_id } => format!("human:{user_id}"),
            Self::ApiKey { key_id } => format!("apikey:{key_id}"),
            Self::Autopilot => "autopilot".to_string(),
            Self::Advisor => "advisor".to_string(),
            Self::Mcp { client } => format!("mcp:{client}"),
        }
    }

    /// True for actors that are an explicit, authenticated human instruction. A human clicking
    /// "create campaign" in the dashboard already gave consent, so policy never asks again.
    pub fn is_explicit_human_action(&self) -> bool {
        matches!(self, Self::Human { .. } | Self::ApiKey { .. })
    }

    pub fn is_autonomous(&self) -> bool {
        matches!(self, Self::Autopilot | Self::Advisor | Self::Mcp { .. })
    }
}

/// Why an `Auto` decision is not allowed to stand on its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AskReason {
    /// `Copilot` + `medium`: bundled into the weekly review.
    WeeklyReviewBundle,
    /// Always individual approval: `high` risk, or any approval the owner must see alone.
    IndividualApproval,
    /// Autopilot hit `max_daily_medium_changes` for this shop.
    DailyMediumChangeCap,
    /// A guaranteed sponsor campaign ends within 48 hours on this placement.
    SponsorGuaranteeFreeze,
    /// An MCP client must confirm the exact diff with a `confirmation_token` first.
    DiffConfirmationToken,
}

impl AskReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::WeeklyReviewBundle => "weekly_review_bundle",
            Self::IndividualApproval => "individual_approval",
            Self::DailyMediumChangeCap => "daily_medium_change_cap",
            Self::SponsorGuaranteeFreeze => "sponsor_guarantee_freeze",
            Self::DiffConfirmationToken => "diff_confirmation_token",
        }
    }
}

/// The engine's verdict for one action request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "decision")]
pub enum PolicyDecision {
    /// Apply now.
    Auto,
    /// Record as `awaiting_approval` and ask the owner.
    Ask { reason: AskReason },
    /// Refuse. No autonomy level, token or model output can override this.
    Forbid { limit: HardLimit },
}

impl PolicyDecision {
    pub fn is_auto(&self) -> bool {
        matches!(self, Self::Auto)
    }

    pub fn is_forbidden(&self) -> bool {
        matches!(self, Self::Forbid { .. })
    }

    /// The `AutopilotActionEvent` that moves a `Proposed` action forward under this decision.
    pub fn proposal_event(&self) -> sc_core::state_machines::AutopilotActionEvent {
        use sc_core::state_machines::AutopilotActionEvent as Event;
        match self {
            Self::Auto => Event::AutoApprove,
            Self::Ask { .. } | Self::Forbid { .. } => Event::RequestApproval,
        }
    }
}

/// Hard limits that no autonomy level, MCP scope or model output can override
/// (`docs/AGENTIC.md` §2 "Hard limits nobody can override").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "limit")]
pub enum HardLimit {
    /// Never change product prices, discounts or stock.
    ProductPriceOrStock,
    /// Never publish a discount claim the catalog does not support (EU Omnibus).
    UnsupportedDiscountClaim { claim: String },
    /// Never exceed a sponsor campaign's contracted `budget_minor`.
    SponsorBudgetExceeded {
        requested_minor: i64,
        ceiling_minor: i64,
    },
    /// Never render ads on checkout or payment steps (PCI DSS v4.0).
    PaymentStep { page_type: String },
    /// Never publish a creative that failed its quality or claims checks.
    FailedCreativeChecks,
    /// An action name that is not in the registry cannot be executed at all.
    UnknownAction { name: String },
}

impl HardLimit {
    /// Stable machine-readable code for API errors and MCP `fix` hints.
    pub fn code(&self) -> &'static str {
        match self {
            Self::ProductPriceOrStock => "hard_limit.product_price_or_stock",
            Self::UnsupportedDiscountClaim { .. } => "hard_limit.unsupported_discount_claim",
            Self::SponsorBudgetExceeded { .. } => "hard_limit.sponsor_budget_exceeded",
            Self::PaymentStep { .. } => "hard_limit.payment_step",
            Self::FailedCreativeChecks => "hard_limit.failed_creative_checks",
            Self::UnknownAction { .. } => "hard_limit.unknown_action",
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::ProductPriceOrStock => {
                "product prices, discounts and stock are owned by the platform catalog and can never be changed by an action".to_string()
            }
            Self::UnsupportedDiscountClaim { claim } => format!(
                "the catalog does not support the claim `{claim}`; EU Omnibus requires a compliant supplied was-price"
            ),
            Self::SponsorBudgetExceeded {
                requested_minor,
                ceiling_minor,
            } => format!(
                "the requested budget of {requested_minor} minor units exceeds the contracted sponsor budget of {ceiling_minor} minor units"
            ),
            Self::PaymentStep { page_type } => format!(
                "placements can never run on the `{page_type}` checkout or payment step (PCI DSS v4.0)"
            ),
            Self::FailedCreativeChecks => {
                "the creative did not pass its quality and claims checks".to_string()
            }
            Self::UnknownAction { name } => {
                format!("`{name}` is not a registered action")
            }
        }
    }
}
