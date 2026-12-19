//! Explicit server-side state machines required in Step 1 (`docs/RUNTIME-PROTOCOL.md` §5 & §7):
//! - 5.3 Publish (`PublishState`)
//! - 5.4 Event pipeline (`EventPipelineState`)
//! - 5.5 Attribution (`AttributionState`)
//! - 5.6 Billing day (`BillingDayState`)
//! - 5.7 Connector install (`ConnectorInstallState`)
//! - 5.8 Autopilot action (`AutopilotActionState`)
//!
//! Every machine exposes a pure `transition(from, event) -> Result<to, TransitionError>` function.
//! Persistence uses optimistic locking (`state_version`), append-only `state_transitions`, and
//! transactional `outbox` rows.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error, PartialEq, Eq)]
#[error("illegal transition from `{from}` on event `{event}`")]
pub struct TransitionError {
    pub from: &'static str,
    pub event: &'static str,
}

/// Audit record written in the same Postgres transaction as a state change.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateTransitionRecord {
    pub entity_type: String,
    pub entity_id: String,
    pub from_state: String,
    pub to_state: String,
    pub event: String,
    pub actor: String,
    pub reason: Option<String>,
    pub at: DateTime<Utc>,
}

/// Transactional outbox row written in the same Postgres transaction as a state change.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboxEntry {
    pub id: Uuid,
    pub tenant_id: i64,
    pub topic: String,
    pub idempotency_key: String,
    pub payload: serde_json::Value,
    pub created_at: DateTime<Utc>,
}

// ---------------------------------------------------------------------------
// 5.3 Publish (setup version)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublishState {
    Requested,
    Compiling,
    Invalid,
    Pushing,
    PartiallyLive,
    Live,
    Superseded,
    RolledBack,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublishEvent {
    StartCompile,
    ValidationFailed,
    Compiled,
    AllTargetsAcked,
    SomeTargetsFailed,
    RetryPush,
    RetriesExhausted,
    Supersede,
    Rollback,
}

impl PublishState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Requested => "requested",
            Self::Compiling => "compiling",
            Self::Invalid => "invalid",
            Self::Pushing => "pushing",
            Self::PartiallyLive => "partially_live",
            Self::Live => "live",
            Self::Superseded => "superseded",
            Self::RolledBack => "rolled_back",
            Self::Failed => "failed",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Invalid | Self::Superseded | Self::RolledBack | Self::Failed
        )
    }

    pub fn transition(self, event: PublishEvent) -> Result<Self, TransitionError> {
        let next = match (self, event) {
            (Self::Requested, PublishEvent::StartCompile) => Self::Compiling,
            (Self::Compiling, PublishEvent::ValidationFailed) => Self::Invalid,
            (Self::Compiling, PublishEvent::Compiled) => Self::Pushing,
            (Self::Pushing, PublishEvent::AllTargetsAcked) => Self::Live,
            (Self::Pushing, PublishEvent::SomeTargetsFailed) => Self::PartiallyLive,
            (Self::PartiallyLive, PublishEvent::RetryPush) => Self::Pushing,
            (
                Self::Requested | Self::Compiling | Self::PartiallyLive,
                PublishEvent::RetriesExhausted,
            ) => Self::Failed,
            (Self::Live, PublishEvent::Supersede) => Self::Superseded,
            (Self::Live, PublishEvent::Rollback) => Self::RolledBack,
            _ => {
                return Err(TransitionError {
                    from: self.as_str(),
                    event: event.as_str(),
                })
            }
        };
        Ok(next)
    }
}

impl PublishEvent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::StartCompile => "start_compile",
            Self::ValidationFailed => "validation_failed",
            Self::Compiled => "compiled",
            Self::AllTargetsAcked => "all_targets_acked",
            Self::SomeTargetsFailed => "some_targets_failed",
            Self::RetryPush => "retry_push",
            Self::RetriesExhausted => "retries_exhausted",
            Self::Supersede => "supersede",
            Self::Rollback => "rollback",
        }
    }
}

// ---------------------------------------------------------------------------
// 5.4 Event (server pipeline)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventPipelineState {
    Received,
    Rejected,
    Labelled,
    Queued,
    Spooled,
    Stored,
    Rescored,
    Frozen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventPipelineEvent {
    Reject,
    Label,
    Enqueue,
    SpoolToDisk,
    DrainSpool,
    StoreInClickHouse,
    NightlyRescore,
    FreezeForBilling,
}

impl EventPipelineState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Received => "received",
            Self::Rejected => "rejected",
            Self::Labelled => "labelled",
            Self::Queued => "queued",
            Self::Spooled => "spooled",
            Self::Stored => "stored",
            Self::Rescored => "rescored",
            Self::Frozen => "frozen",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Rejected | Self::Frozen)
    }

    pub fn transition(self, event: EventPipelineEvent) -> Result<Self, TransitionError> {
        let next = match (self, event) {
            (Self::Received, EventPipelineEvent::Reject) => Self::Rejected,
            (Self::Received, EventPipelineEvent::Label) => Self::Labelled,
            (Self::Labelled, EventPipelineEvent::Enqueue) => Self::Queued,
            (Self::Labelled, EventPipelineEvent::SpoolToDisk) => Self::Spooled,
            (Self::Spooled, EventPipelineEvent::DrainSpool) => Self::Queued,
            (Self::Queued, EventPipelineEvent::StoreInClickHouse) => Self::Stored,
            (Self::Stored, EventPipelineEvent::NightlyRescore) => Self::Rescored,
            (Self::Rescored, EventPipelineEvent::FreezeForBilling) => Self::Frozen,
            _ => {
                return Err(TransitionError {
                    from: self.as_str(),
                    event: event.as_str(),
                })
            }
        };
        Ok(next)
    }
}

impl EventPipelineEvent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reject => "reject",
            Self::Label => "label",
            Self::Enqueue => "enqueue",
            Self::SpoolToDisk => "spool_to_disk",
            Self::DrainSpool => "drain_spool",
            Self::StoreInClickHouse => "store_in_clickhouse",
            Self::NightlyRescore => "nightly_rescore",
            Self::FreezeForBilling => "freeze_for_billing",
        }
    }
}

// ---------------------------------------------------------------------------
// 5.7 Connector install (Shoptet / Shopify / web embed)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectorInstallState {
    PendingAuth,
    Abandoned,
    Installed,
    Syncing,
    Active,
    Degraded,
    Uninstalled,
    Purged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectorInstallEvent {
    OAuthCompleted,
    AuthTimedOut,
    StartInitialSync,
    SyncCompleted,
    ApiError,
    Recovered,
    UninstallWebhook,
    RetentionElapsed,
}

impl ConnectorInstallState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PendingAuth => "pending_auth",
            Self::Abandoned => "abandoned",
            Self::Installed => "installed",
            Self::Syncing => "syncing",
            Self::Active => "active",
            Self::Degraded => "degraded",
            Self::Uninstalled => "uninstalled",
            Self::Purged => "purged",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Abandoned | Self::Purged)
    }

    /// Per `docs/RUNTIME-PROTOCOL.md` §5.7, in `Degraded` the last good setup remains live.
    pub fn storefront_keeps_last_good_setup(self) -> bool {
        matches!(self, Self::Active | Self::Degraded)
    }

    pub fn transition(self, event: ConnectorInstallEvent) -> Result<Self, TransitionError> {
        let next = match (self, event) {
            (Self::PendingAuth, ConnectorInstallEvent::OAuthCompleted) => Self::Installed,
            (Self::PendingAuth, ConnectorInstallEvent::AuthTimedOut) => Self::Abandoned,
            (Self::Installed, ConnectorInstallEvent::StartInitialSync) => Self::Syncing,
            (Self::Syncing, ConnectorInstallEvent::SyncCompleted) => Self::Active,
            (Self::Syncing, ConnectorInstallEvent::ApiError) => Self::Degraded,
            (Self::Active, ConnectorInstallEvent::ApiError) => Self::Degraded,
            (Self::Degraded, ConnectorInstallEvent::Recovered) => Self::Active,
            (Self::Active, ConnectorInstallEvent::UninstallWebhook) => Self::Uninstalled,
            (Self::Degraded, ConnectorInstallEvent::UninstallWebhook) => Self::Uninstalled,
            (Self::Uninstalled, ConnectorInstallEvent::RetentionElapsed) => Self::Purged,
            _ => {
                return Err(TransitionError {
                    from: self.as_str(),
                    event: event.as_str(),
                })
            }
        };
        Ok(next)
    }
}

impl ConnectorInstallEvent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OAuthCompleted => "oauth_completed",
            Self::AuthTimedOut => "auth_timed_out",
            Self::StartInitialSync => "start_initial_sync",
            Self::SyncCompleted => "sync_completed",
            Self::ApiError => "api_error",
            Self::Recovered => "recovered",
            Self::UninstallWebhook => "uninstall_webhook",
            Self::RetentionElapsed => "retention_elapsed",
        }
    }
}

// ---------------------------------------------------------------------------
// 5.1 Campaign
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CampaignState {
    Draft,
    InReview,
    Scheduled,
    Live,
    Paused,
    Exhausted,
    Completed,
    Cancelled,
    Archived,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CampaignEvent {
    Submit,
    ChecksFailed,
    ChecksPassedFuture,
    ChecksPassedNow,
    StartTimeReached,
    Pause,
    Resume,
    BudgetExhausted,
    BudgetIncreased,
    EndTimeReached,
    Cancel,
    ArchiveAfter180Days,
}

impl CampaignState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::InReview => "in_review",
            Self::Scheduled => "scheduled",
            Self::Live => "live",
            Self::Paused => "paused",
            Self::Exhausted => "exhausted",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
            Self::Archived => "archived",
        }
    }

    pub fn is_terminal(self) -> bool {
        self == Self::Archived
    }

    /// Only `Live` campaigns may appear in a published setup document.
    pub fn is_publishable(self) -> bool {
        self == Self::Live
    }

    pub fn transition(self, event: CampaignEvent) -> Result<Self, TransitionError> {
        use CampaignEvent as Ev;
        use CampaignState as St;
        let next = match (self, event) {
            (St::Draft, Ev::Submit) => St::InReview,
            (St::Draft, Ev::Cancel) => St::Cancelled,
            (St::InReview, Ev::ChecksFailed) => St::Draft,
            (St::InReview, Ev::ChecksPassedFuture) => St::Scheduled,
            (St::InReview, Ev::ChecksPassedNow) => St::Live,
            (St::Scheduled, Ev::StartTimeReached) => St::Live,
            (St::Scheduled, Ev::Cancel) => St::Cancelled,
            (St::Live, Ev::Pause) => St::Paused,
            (St::Live, Ev::BudgetExhausted) => St::Exhausted,
            (St::Live, Ev::EndTimeReached) => St::Completed,
            (St::Paused, Ev::Resume) => St::Live,
            (St::Paused, Ev::EndTimeReached) => St::Completed,
            (St::Exhausted, Ev::BudgetIncreased) => St::Live,
            (St::Completed, Ev::ArchiveAfter180Days) => St::Archived,
            (St::Cancelled, Ev::ArchiveAfter180Days) => St::Archived,
            _ => {
                return Err(TransitionError {
                    from: self.as_str(),
                    event: event.as_str(),
                })
            }
        };
        Ok(next)
    }
}

impl CampaignEvent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Submit => "submit",
            Self::ChecksFailed => "checks_failed",
            Self::ChecksPassedFuture => "checks_passed_future",
            Self::ChecksPassedNow => "checks_passed_now",
            Self::StartTimeReached => "start_time_reached",
            Self::Pause => "pause",
            Self::Resume => "resume",
            Self::BudgetExhausted => "budget_exhausted",
            Self::BudgetIncreased => "budget_increased",
            Self::EndTimeReached => "end_time_reached",
            Self::Cancel => "cancel",
            Self::ArchiveAfter180Days => "archive_after_180_days",
        }
    }
}

// ---------------------------------------------------------------------------
// 5.2 Creative
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreativeState {
    Uploaded,
    Processing,
    NeedsAttention,
    Ready,
    Approved,
    InUse,
    Retired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreativeEvent {
    StartProcessing,
    CheckFailed,
    OwnerFixed,
    ChecksPassed,
    Approve,
    AttachToLive,
    Detach,
    Retire,
}

impl CreativeState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Uploaded => "uploaded",
            Self::Processing => "processing",
            Self::NeedsAttention => "needs_attention",
            Self::Ready => "ready",
            Self::Approved => "approved",
            Self::InUse => "in_use",
            Self::Retired => "retired",
        }
    }

    pub fn is_terminal(self) -> bool {
        self == Self::Retired
    }

    /// Only approved creatives may be attached to a live line item.
    pub fn is_publishable(self) -> bool {
        matches!(self, Self::Approved | Self::InUse)
    }

    pub fn transition(self, event: CreativeEvent) -> Result<Self, TransitionError> {
        use CreativeEvent as Ev;
        use CreativeState as St;
        let next = match (self, event) {
            (St::Uploaded, Ev::StartProcessing) => St::Processing,
            (St::Processing, Ev::CheckFailed) => St::NeedsAttention,
            (St::Processing, Ev::ChecksPassed) => St::Ready,
            (St::NeedsAttention, Ev::OwnerFixed) => St::Processing,
            (St::Ready, Ev::Approve) => St::Approved,
            (St::Approved, Ev::AttachToLive) => St::InUse,
            (St::InUse, Ev::Detach) => St::Approved,
            (St::Approved, Ev::Retire) => St::Retired,
            (St::InUse, Ev::Retire) => St::Retired,
            _ => {
                return Err(TransitionError {
                    from: self.as_str(),
                    event: event.as_str(),
                })
            }
        };
        Ok(next)
    }
}

impl CreativeEvent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::StartProcessing => "start_processing",
            Self::CheckFailed => "check_failed",
            Self::OwnerFixed => "owner_fixed",
            Self::ChecksPassed => "checks_passed",
            Self::Approve => "approve",
            Self::AttachToLive => "attach_to_live",
            Self::Detach => "detach",
            Self::Retire => "retire",
        }
    }
}

// ---------------------------------------------------------------------------
// 5.5 Attribution (verified order -> confirmed click / consented viewable)
// ---------------------------------------------------------------------------

/// Lifecycle of one verified order's attribution (`docs/RUNTIME-PROTOCOL.md` §5.5).
///
/// `Expired` and `Reversed` are terminal: an order is attributed at most once per model, and a
/// reversal never returns to `Attributed`, so a replayed `order:create` cannot re-bill a refunded
/// order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttributionState {
    Open,
    Attributed,
    Expired,
    Reversed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttributionEvent {
    AttributeDirect,
    AttributeHalo,
    ExpireWindow,
    ReverseOrder,
}

impl AttributionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Attributed => "attributed",
            Self::Expired => "expired",
            Self::Reversed => "reversed",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Expired | Self::Reversed)
    }

    /// Only an attributed order may still write a reversal row to ClickHouse.
    pub fn is_attributed(self) -> bool {
        matches!(self, Self::Attributed)
    }

    pub fn transition(self, event: AttributionEvent) -> Result<Self, TransitionError> {
        let next = match (self, event) {
            (Self::Open, AttributionEvent::AttributeDirect) => Self::Attributed,
            (Self::Open, AttributionEvent::AttributeHalo) => Self::Attributed,
            (Self::Open, AttributionEvent::ExpireWindow) => Self::Expired,
            (Self::Attributed, AttributionEvent::ReverseOrder) => Self::Reversed,
            _ => {
                return Err(TransitionError {
                    from: self.as_str(),
                    event: event.as_str(),
                })
            }
        };
        Ok(next)
    }
}

impl AttributionEvent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AttributeDirect => "attribute_direct",
            Self::AttributeHalo => "attribute_halo",
            Self::ExpireWindow => "expire_window",
            Self::ReverseOrder => "reverse_order",
        }
    }

    /// The event that records a match, per the same-product / halo split of `04f` §2 D.
    pub fn for_match(same_product: bool) -> Self {
        if same_product {
            Self::AttributeDirect
        } else {
            Self::AttributeHalo
        }
    }
}

// ---------------------------------------------------------------------------
// 5.6 Billing day (daily close lifecycle)
// ---------------------------------------------------------------------------

/// Lifecycle of one `(shop, sponsor, billing_day)` accounting period
/// (`docs/RUNTIME-PROTOCOL.md` §5.6).
///
/// The machine exists to make one invariant auditable: once a day is `Frozen` its snapshot is
/// immutable (`AGENTS.md` §4), so a later SIVT finding can only ever be an append-only credit and
/// never an edit. `Credited` is terminal, and no event returns a `Frozen` day to `Open` or
/// `Closing`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingDayState {
    Open,
    Closing,
    Frozen,
    Invoiced,
    Credited,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingDayEvent {
    BeginClose,
    FreezeSnapshot,
    CloseInvoicePeriod,
    IssueLateCredit,
}

impl BillingDayState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closing => "closing",
            Self::Frozen => "frozen",
            Self::Invoiced => "invoiced",
            Self::Credited => "credited",
        }
    }

    /// `Credited` is the only terminal state: a credited day can still be read and exported.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Credited)
    }

    /// `true` once the snapshot is written and must never change again.
    pub fn is_snapshot_immutable(self) -> bool {
        matches!(self, Self::Frozen | Self::Invoiced | Self::Credited)
    }

    /// `true` while a late credit may still be appended for this day.
    pub fn accepts_late_credit(self) -> bool {
        matches!(self, Self::Frozen | Self::Invoiced | Self::Credited)
    }

    pub fn transition(self, event: BillingDayEvent) -> Result<Self, TransitionError> {
        let next = match (self, event) {
            (Self::Open, BillingDayEvent::BeginClose) => Self::Closing,
            (Self::Closing, BillingDayEvent::FreezeSnapshot) => Self::Frozen,
            (Self::Frozen, BillingDayEvent::CloseInvoicePeriod) => Self::Invoiced,
            (Self::Frozen, BillingDayEvent::IssueLateCredit) => Self::Credited,
            (Self::Invoiced, BillingDayEvent::IssueLateCredit) => Self::Credited,
            _ => {
                return Err(TransitionError {
                    from: self.as_str(),
                    event: event.as_str(),
                })
            }
        };
        Ok(next)
    }
}

impl BillingDayEvent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BeginClose => "begin_close",
            Self::FreezeSnapshot => "freeze_snapshot",
            Self::CloseInvoicePeriod => "close_invoice_period",
            Self::IssueLateCredit => "issue_late_credit",
        }
    }

    pub fn all() -> [Self; 4] {
        [
            Self::BeginClose,
            Self::FreezeSnapshot,
            Self::CloseInvoicePeriod,
            Self::IssueLateCredit,
        ]
    }
}

// ---------------------------------------------------------------------------
// 5.8 Autopilot action (typed action layer, policy engine, undo)
// ---------------------------------------------------------------------------

/// Lifecycle of one typed action proposed by a human, Autopilot, the Advisor or an MCP client
/// (`docs/RUNTIME-PROTOCOL.md` §5.8, `docs/AGENTIC.md` §2).
///
/// `RolledBack` and `Undone` are terminal. `AutoApproved` is deliberately not reachable from the
/// state itself: only the policy engine may emit [`AutopilotActionEvent::AutoApprove`], and it
/// never does so for `high` risk actions or for actions that violate a hard limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutopilotActionState {
    Proposed,
    AutoApproved,
    AwaitingApproval,
    Applied,
    Verifying,
    Kept,
    RolledBack,
    Undone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutopilotActionEvent {
    AutoApprove,
    RequestApproval,
    HumanApprove,
    Apply,
    StartVerification,
    Keep,
    AutoRollback,
    HumanUndo,
}

impl AutopilotActionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Proposed => "proposed",
            Self::AutoApproved => "auto_approved",
            Self::AwaitingApproval => "awaiting_approval",
            Self::Applied => "applied",
            Self::Verifying => "verifying",
            Self::Kept => "kept",
            Self::RolledBack => "rolled_back",
            Self::Undone => "undone",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::RolledBack | Self::Undone)
    }

    /// A change that reached the storefront and has not been rolled back yet.
    pub fn is_live(self) -> bool {
        matches!(self, Self::Applied | Self::Verifying | Self::Kept)
    }

    /// An undo is only possible while the applied change is still live.
    pub fn is_undoable(self) -> bool {
        self.is_live()
    }

    pub fn transition(self, event: AutopilotActionEvent) -> Result<Self, TransitionError> {
        let next = match (self, event) {
            (Self::Proposed, AutopilotActionEvent::AutoApprove) => Self::AutoApproved,
            (Self::Proposed, AutopilotActionEvent::RequestApproval) => Self::AwaitingApproval,
            (Self::AutoApproved, AutopilotActionEvent::Apply) => Self::Applied,
            (Self::AwaitingApproval, AutopilotActionEvent::HumanApprove) => Self::Applied,
            (Self::Applied, AutopilotActionEvent::StartVerification) => Self::Verifying,
            (Self::Applied, AutopilotActionEvent::HumanUndo) => Self::Undone,
            (Self::Verifying, AutopilotActionEvent::Keep) => Self::Kept,
            (Self::Verifying, AutopilotActionEvent::AutoRollback) => Self::RolledBack,
            (Self::Verifying, AutopilotActionEvent::HumanUndo) => Self::Undone,
            (Self::Kept, AutopilotActionEvent::HumanUndo) => Self::Undone,
            _ => {
                return Err(TransitionError {
                    from: self.as_str(),
                    event: event.as_str(),
                })
            }
        };
        Ok(next)
    }
}

impl AutopilotActionEvent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AutoApprove => "auto_approve",
            Self::RequestApproval => "request_approval",
            Self::HumanApprove => "human_approve",
            Self::Apply => "apply",
            Self::StartVerification => "start_verification",
            Self::Keep => "keep",
            Self::AutoRollback => "auto_rollback",
            Self::HumanUndo => "human_undo",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn arb_publish_event() -> impl Strategy<Value = PublishEvent> {
        prop_oneof![
            Just(PublishEvent::StartCompile),
            Just(PublishEvent::ValidationFailed),
            Just(PublishEvent::Compiled),
            Just(PublishEvent::AllTargetsAcked),
            Just(PublishEvent::SomeTargetsFailed),
            Just(PublishEvent::RetryPush),
            Just(PublishEvent::RetriesExhausted),
            Just(PublishEvent::Supersede),
            Just(PublishEvent::Rollback),
        ]
    }

    fn arb_event_pipeline_event() -> impl Strategy<Value = EventPipelineEvent> {
        prop_oneof![
            Just(EventPipelineEvent::Reject),
            Just(EventPipelineEvent::Label),
            Just(EventPipelineEvent::Enqueue),
            Just(EventPipelineEvent::SpoolToDisk),
            Just(EventPipelineEvent::DrainSpool),
            Just(EventPipelineEvent::StoreInClickHouse),
            Just(EventPipelineEvent::NightlyRescore),
            Just(EventPipelineEvent::FreezeForBilling),
        ]
    }

    fn arb_attribution_event() -> impl Strategy<Value = AttributionEvent> {
        prop_oneof![
            Just(AttributionEvent::AttributeDirect),
            Just(AttributionEvent::AttributeHalo),
            Just(AttributionEvent::ExpireWindow),
            Just(AttributionEvent::ReverseOrder),
        ]
    }

    fn arb_connector_event() -> impl Strategy<Value = ConnectorInstallEvent> {
        prop_oneof![
            Just(ConnectorInstallEvent::OAuthCompleted),
            Just(ConnectorInstallEvent::AuthTimedOut),
            Just(ConnectorInstallEvent::StartInitialSync),
            Just(ConnectorInstallEvent::SyncCompleted),
            Just(ConnectorInstallEvent::ApiError),
            Just(ConnectorInstallEvent::Recovered),
            Just(ConnectorInstallEvent::UninstallWebhook),
            Just(ConnectorInstallEvent::RetentionElapsed),
        ]
    }

    #[test]
    fn attribution_transitions_follow_the_protocol() {
        use AttributionEvent::*;
        use AttributionState::*;

        assert_eq!(Open.transition(AttributeDirect), Ok(Attributed));
        assert_eq!(Open.transition(AttributeHalo), Ok(Attributed));
        assert_eq!(Open.transition(ExpireWindow), Ok(Expired));
        assert_eq!(Attributed.transition(ReverseOrder), Ok(Reversed));

        for (state, event) in [
            (Attributed, AttributeDirect),
            (Attributed, AttributeHalo),
            (Attributed, ExpireWindow),
            (Expired, ReverseOrder),
            (Expired, AttributeDirect),
            (Reversed, ReverseOrder),
            (Reversed, AttributeHalo),
            (Open, ReverseOrder),
        ] {
            assert!(
                state.transition(event).is_err(),
                "{} + {} must be rejected",
                state.as_str(),
                event.as_str()
            );
        }

        assert!(Expired.is_terminal());
        assert!(Reversed.is_terminal());
        assert!(!Open.is_terminal());
        assert!(!Attributed.is_terminal());
        assert_eq!(
            AttributionEvent::for_match(true),
            AttributionEvent::AttributeDirect
        );
        assert_eq!(
            AttributionEvent::for_match(false),
            AttributionEvent::AttributeHalo
        );
    }

    proptest! {
        #[test]
        fn attribution_terminal_states_never_escape(events in prop::collection::vec(arb_attribution_event(), 1..40)) {
            let mut state = AttributionState::Open;
            for ev in events {
                if state.is_terminal() {
                    prop_assert!(state.transition(ev).is_err());
                } else if let Ok(next) = state.transition(ev) {
                    prop_assert!(
                        !state.is_terminal() || next.is_terminal(),
                        "a terminal state must only stay terminal"
                    );
                    state = next;
                }
            }
            prop_assert!(
                state.is_terminal()
                    || matches!(state, AttributionState::Open | AttributionState::Attributed)
            );
        }

        #[test]
        fn attribution_reaches_attributed_at_most_once_per_model(
            events in prop::collection::vec(
                prop_oneof![Just(AttributionEvent::AttributeDirect), Just(AttributionEvent::AttributeHalo)],
                1..20,
            )
        ) {
            let mut state = AttributionState::Open;
            let mut attributions = 0_u32;
            for ev in events {
                if let Ok(next) = state.transition(ev) {
                    if matches!(next, AttributionState::Attributed) {
                        attributions += 1;
                    }
                    state = next;
                }
            }
            prop_assert!(attributions <= 1);
        }

        #[test]
        fn publish_terminal_states_never_escape(events in prop::collection::vec(arb_publish_event(), 1..40)) {
            let mut state = PublishState::Requested;
            for ev in events {
                if state.is_terminal() {
                    prop_assert!(state.transition(ev).is_err());
                } else if let Ok(next) = state.transition(ev) {
                    state = next;
                }
            }
        }

        #[test]
        fn event_pipeline_frozen_and_rejected_never_escape(events in prop::collection::vec(arb_event_pipeline_event(), 1..40)) {
            let mut state = EventPipelineState::Received;
            for ev in events {
                if state.is_terminal() {
                    prop_assert!(state.transition(ev).is_err());
                } else if let Ok(next) = state.transition(ev) {
                    state = next;
                }
            }
        }

        #[test]
        fn connector_install_terminal_states_never_escape(events in prop::collection::vec(arb_connector_event(), 1..40)) {
            let mut state = ConnectorInstallState::PendingAuth;
            for ev in events {
                if state.is_terminal() {
                    prop_assert!(state.transition(ev).is_err());
                } else if let Ok(next) = state.transition(ev) {
                    state = next;
                }
            }
        }
    }

    #[test]
    fn happy_paths_and_invariants() {
        let p = PublishState::Requested
            .transition(PublishEvent::StartCompile)
            .and_then(|s| s.transition(PublishEvent::Compiled))
            .and_then(|s| s.transition(PublishEvent::AllTargetsAcked))
            .and_then(|s| s.transition(PublishEvent::Supersede))
            .expect("publish happy path");
        assert_eq!(p, PublishState::Superseded);

        let e = EventPipelineState::Received
            .transition(EventPipelineEvent::Label)
            .and_then(|s| s.transition(EventPipelineEvent::SpoolToDisk))
            .and_then(|s| s.transition(EventPipelineEvent::DrainSpool))
            .and_then(|s| s.transition(EventPipelineEvent::StoreInClickHouse))
            .and_then(|s| s.transition(EventPipelineEvent::NightlyRescore))
            .and_then(|s| s.transition(EventPipelineEvent::FreezeForBilling))
            .expect("event spool + freeze happy path");
        assert_eq!(e, EventPipelineState::Frozen);

        let c = ConnectorInstallState::PendingAuth
            .transition(ConnectorInstallEvent::OAuthCompleted)
            .and_then(|s| s.transition(ConnectorInstallEvent::StartInitialSync))
            .and_then(|s| s.transition(ConnectorInstallEvent::SyncCompleted))
            .and_then(|s| s.transition(ConnectorInstallEvent::ApiError))
            .expect("connector degraded");
        assert!(c.storefront_keeps_last_good_setup());
    }

    #[test]
    fn publish_retry_exhaustion_uses_legal_transitions() {
        for state in [
            PublishState::Requested,
            PublishState::Compiling,
            PublishState::PartiallyLive,
        ] {
            assert_eq!(
                state.transition(PublishEvent::RetriesExhausted),
                Ok(PublishState::Failed)
            );
        }
        assert!(PublishState::Pushing
            .transition(PublishEvent::RetriesExhausted)
            .is_err());
        assert_eq!(
            PublishState::Pushing
                .transition(PublishEvent::SomeTargetsFailed)
                .and_then(|state| state.transition(PublishEvent::RetriesExhausted)),
            Ok(PublishState::Failed)
        );
    }

    fn arb_autopilot_action_event() -> impl Strategy<Value = AutopilotActionEvent> {
        prop_oneof![
            Just(AutopilotActionEvent::AutoApprove),
            Just(AutopilotActionEvent::RequestApproval),
            Just(AutopilotActionEvent::HumanApprove),
            Just(AutopilotActionEvent::Apply),
            Just(AutopilotActionEvent::StartVerification),
            Just(AutopilotActionEvent::Keep),
            Just(AutopilotActionEvent::AutoRollback),
            Just(AutopilotActionEvent::HumanUndo),
        ]
    }

    fn arb_autopilot_action_state() -> impl Strategy<Value = AutopilotActionState> {
        prop_oneof![
            Just(AutopilotActionState::Proposed),
            Just(AutopilotActionState::AutoApproved),
            Just(AutopilotActionState::AwaitingApproval),
            Just(AutopilotActionState::Applied),
            Just(AutopilotActionState::Verifying),
            Just(AutopilotActionState::Kept),
            Just(AutopilotActionState::RolledBack),
            Just(AutopilotActionState::Undone),
        ]
    }

    #[test]
    fn autopilot_action_transitions_follow_the_protocol() {
        use AutopilotActionEvent::*;
        use AutopilotActionState::*;

        assert_eq!(Proposed.transition(AutoApprove), Ok(AutoApproved));
        assert_eq!(Proposed.transition(RequestApproval), Ok(AwaitingApproval));
        assert_eq!(AutoApproved.transition(Apply), Ok(Applied));
        assert_eq!(AwaitingApproval.transition(HumanApprove), Ok(Applied));
        assert_eq!(Applied.transition(StartVerification), Ok(Verifying));
        assert_eq!(Applied.transition(HumanUndo), Ok(Undone));
        assert_eq!(Verifying.transition(Keep), Ok(Kept));
        assert_eq!(Verifying.transition(AutoRollback), Ok(RolledBack));
        assert_eq!(Verifying.transition(HumanUndo), Ok(Undone));
        assert_eq!(Kept.transition(HumanUndo), Ok(Undone));

        for (state, event) in [
            (Proposed, Apply),
            (Proposed, HumanUndo),
            (AutoApproved, AutoApprove),
            (AwaitingApproval, Apply),
            (Applied, AutoRollback),
            (Kept, AutoRollback),
            (RolledBack, HumanUndo),
            (Undone, HumanApprove),
        ] {
            assert!(
                state.transition(event).is_err(),
                "{} + {} must be rejected",
                state.as_str(),
                event.as_str()
            );
        }

        assert!(RolledBack.is_terminal());
        assert!(Undone.is_terminal());
        assert!(!Kept.is_terminal());
    }

    #[test]
    fn autopilot_action_happy_paths() {
        use AutopilotActionEvent as Ev;
        use AutopilotActionState::Proposed;

        let undoable = Proposed
            .transition(Ev::AutoApprove)
            .and_then(|s| s.transition(Ev::Apply))
            .and_then(|s| s.transition(Ev::HumanUndo))
            .expect("auto approve, apply, owner undo");
        assert_eq!(undoable, AutopilotActionState::Undone);

        let kept = Proposed
            .transition(Ev::RequestApproval)
            .and_then(|s| s.transition(Ev::HumanApprove))
            .and_then(|s| s.transition(Ev::StartVerification))
            .and_then(|s| s.transition(Ev::Keep))
            .expect("approval, verify, keep");
        assert_eq!(kept, AutopilotActionState::Kept);

        let rolled_back = Proposed
            .transition(Ev::AutoApprove)
            .and_then(|s| s.transition(Ev::Apply))
            .and_then(|s| s.transition(Ev::StartVerification))
            .and_then(|s| s.transition(Ev::AutoRollback))
            .expect("holdout regression rolls back");
        assert!(rolled_back.is_terminal());
        assert!(!rolled_back.is_live());
    }

    proptest! {
        #[test]
        fn autopilot_action_terminal_states_never_escape(
            start in arb_autopilot_action_state(),
            events in prop::collection::vec(arb_autopilot_action_event(), 1..60)
        ) {
            let mut state = start;
            for ev in events {
                if state.is_terminal() {
                    prop_assert!(state.transition(ev).is_err());
                    prop_assert!(!state.is_undoable());
                } else if let Ok(next) = state.transition(ev) {
                    state = next;
                }
            }
        }

        #[test]
        fn autopilot_action_undo_only_while_live(
            events in prop::collection::vec(arb_autopilot_action_event(), 1..60)
        ) {
            let mut state = AutopilotActionState::Proposed;
            for ev in events {
                if let Ok(next) = state.transition(ev) {
                    if matches!(
                        next,
                        AutopilotActionState::Undone | AutopilotActionState::RolledBack
                    ) {
                        prop_assert!(state.is_undoable());
                    }
                    state = next;
                }
            }
            prop_assert!(state.is_terminal() || !state.is_undoable() || state.is_live());
        }

        #[test]
        fn autopilot_action_never_self_approves_twice(
            events in prop::collection::vec(
                prop_oneof![
                    Just(AutopilotActionEvent::AutoApprove),
                    Just(AutopilotActionEvent::RequestApproval),
                ],
                1..30,
            )
        ) {
            let mut state = AutopilotActionState::Proposed;
            let mut approvals = 0_u32;
            for ev in events {
                if let Ok(next) = state.transition(ev) {
                    if matches!(next, AutopilotActionState::AutoApproved) {
                        approvals += 1;
                    }
                    state = next;
                }
            }
            prop_assert!(approvals <= 1);
        }
    }
}

#[cfg(test)]
mod campaign_and_creative_tests {
    use super::*;
    use proptest::prelude::*;

    fn arb_campaign_event() -> impl Strategy<Value = CampaignEvent> {
        prop_oneof![
            Just(CampaignEvent::Submit),
            Just(CampaignEvent::ChecksFailed),
            Just(CampaignEvent::ChecksPassedFuture),
            Just(CampaignEvent::ChecksPassedNow),
            Just(CampaignEvent::StartTimeReached),
            Just(CampaignEvent::Pause),
            Just(CampaignEvent::Resume),
            Just(CampaignEvent::BudgetExhausted),
            Just(CampaignEvent::BudgetIncreased),
            Just(CampaignEvent::EndTimeReached),
            Just(CampaignEvent::Cancel),
            Just(CampaignEvent::ArchiveAfter180Days),
        ]
    }

    fn arb_creative_event() -> impl Strategy<Value = CreativeEvent> {
        prop_oneof![
            Just(CreativeEvent::StartProcessing),
            Just(CreativeEvent::CheckFailed),
            Just(CreativeEvent::OwnerFixed),
            Just(CreativeEvent::ChecksPassed),
            Just(CreativeEvent::Approve),
            Just(CreativeEvent::AttachToLive),
            Just(CreativeEvent::Detach),
            Just(CreativeEvent::Retire),
        ]
    }

    proptest! {
        #[test]
        fn archived_never_escapes(events in prop::collection::vec(arb_campaign_event(), 1..40)) {
            let mut state = CampaignState::Draft;
            for ev in events {
                if state.is_terminal() {
                    prop_assert!(state.transition(ev).is_err());
                    prop_assert!(!state.is_publishable());
                } else if let Ok(next) = state.transition(ev) {
                    state = next;
                }
            }
        }

        #[test]
        fn retired_never_escapes(events in prop::collection::vec(arb_creative_event(), 1..40)) {
            let mut state = CreativeState::Uploaded;
            for ev in events {
                if state.is_terminal() {
                    prop_assert!(state.transition(ev).is_err());
                    prop_assert!(!state.is_publishable());
                } else if let Ok(next) = state.transition(ev) {
                    state = next;
                }
            }
        }

        #[test]
        fn only_live_is_publishable(idx in 0usize..9) {
            let states = [
                CampaignState::Draft,
                CampaignState::InReview,
                CampaignState::Scheduled,
                CampaignState::Live,
                CampaignState::Paused,
                CampaignState::Exhausted,
                CampaignState::Completed,
                CampaignState::Cancelled,
                CampaignState::Archived,
            ];
            let state = states[idx];
            prop_assert_eq!(state.is_publishable(), state == CampaignState::Live);
        }

        #[test]
        fn only_approved_or_in_use_creatives_publish(idx in 0usize..7) {
            let states = [
                CreativeState::Uploaded,
                CreativeState::Processing,
                CreativeState::NeedsAttention,
                CreativeState::Ready,
                CreativeState::Approved,
                CreativeState::InUse,
                CreativeState::Retired,
            ];
            let state = states[idx];
            prop_assert_eq!(
                state.is_publishable(),
                matches!(state, CreativeState::Approved | CreativeState::InUse)
            );
        }
    }

    #[test]
    fn campaign_happy_paths() {
        use CampaignEvent as Ev;
        use CampaignState as St;

        assert_eq!(St::Draft.transition(Ev::Submit), Ok(St::InReview));
        assert_eq!(St::InReview.transition(Ev::ChecksFailed), Ok(St::Draft));
        assert_eq!(
            St::InReview.transition(Ev::ChecksPassedFuture),
            Ok(St::Scheduled)
        );
        assert_eq!(St::InReview.transition(Ev::ChecksPassedNow), Ok(St::Live));
        assert_eq!(St::Scheduled.transition(Ev::StartTimeReached), Ok(St::Live));
        assert_eq!(St::Live.transition(Ev::Pause), Ok(St::Paused));
        assert_eq!(St::Paused.transition(Ev::Resume), Ok(St::Live));
        assert_eq!(St::Live.transition(Ev::BudgetExhausted), Ok(St::Exhausted));
        assert_eq!(St::Exhausted.transition(Ev::BudgetIncreased), Ok(St::Live));
        assert_eq!(St::Live.transition(Ev::EndTimeReached), Ok(St::Completed));
        assert_eq!(St::Paused.transition(Ev::EndTimeReached), Ok(St::Completed));
        assert_eq!(St::Draft.transition(Ev::Cancel), Ok(St::Cancelled));
        assert_eq!(
            St::Completed.transition(Ev::ArchiveAfter180Days),
            Ok(St::Archived)
        );
        assert!(St::Live.is_publishable());
        assert!(!St::Paused.is_publishable());
    }

    #[test]
    fn creative_happy_paths() {
        use CreativeEvent as Ev;
        use CreativeState as St;

        assert_eq!(
            St::Uploaded.transition(Ev::StartProcessing),
            Ok(St::Processing)
        );
        assert_eq!(
            St::Processing.transition(Ev::CheckFailed),
            Ok(St::NeedsAttention)
        );
        assert_eq!(
            St::NeedsAttention.transition(Ev::OwnerFixed),
            Ok(St::Processing)
        );
        assert_eq!(St::Processing.transition(Ev::ChecksPassed), Ok(St::Ready));
        assert_eq!(St::Ready.transition(Ev::Approve), Ok(St::Approved));
        assert_eq!(St::Approved.transition(Ev::AttachToLive), Ok(St::InUse));
        assert_eq!(St::InUse.transition(Ev::Detach), Ok(St::Approved));
        assert_eq!(St::Approved.transition(Ev::Retire), Ok(St::Retired));
        assert!(St::Approved.is_publishable());
        assert!(St::InUse.is_publishable());
        assert!(!St::Ready.is_publishable());
    }
}

#[cfg(test)]
mod billing_day_tests {
    use super::*;
    use proptest::prelude::*;

    fn arb_billing_event() -> impl Strategy<Value = BillingDayEvent> {
        prop_oneof![
            Just(BillingDayEvent::BeginClose),
            Just(BillingDayEvent::FreezeSnapshot),
            Just(BillingDayEvent::CloseInvoicePeriod),
            Just(BillingDayEvent::IssueLateCredit),
        ]
    }

    fn all_states() -> [BillingDayState; 5] {
        [
            BillingDayState::Open,
            BillingDayState::Closing,
            BillingDayState::Frozen,
            BillingDayState::Invoiced,
            BillingDayState::Credited,
        ]
    }

    #[test]
    fn the_documented_lifecycle_is_the_only_legal_path() {
        let path = [
            (BillingDayState::Open, BillingDayEvent::BeginClose),
            (BillingDayState::Closing, BillingDayEvent::FreezeSnapshot),
            (BillingDayState::Frozen, BillingDayEvent::CloseInvoicePeriod),
            (BillingDayState::Invoiced, BillingDayEvent::IssueLateCredit),
        ];
        let mut state = BillingDayState::Open;
        for (expected_from, event) in path {
            assert_eq!(state, expected_from);
            state = state.transition(event).expect("legal transition");
        }
        assert_eq!(state, BillingDayState::Credited);
        assert!(state.is_terminal());
    }

    #[test]
    fn every_other_pair_is_rejected() {
        let legal = [
            (BillingDayState::Open, BillingDayEvent::BeginClose),
            (BillingDayState::Closing, BillingDayEvent::FreezeSnapshot),
            (BillingDayState::Frozen, BillingDayEvent::CloseInvoicePeriod),
            (BillingDayState::Frozen, BillingDayEvent::IssueLateCredit),
            (BillingDayState::Invoiced, BillingDayEvent::IssueLateCredit),
        ];
        for state in all_states() {
            for event in BillingDayEvent::all() {
                let allowed = legal.contains(&(state, event));
                assert_eq!(
                    state.transition(event).is_ok(),
                    allowed,
                    "{} + {}",
                    state.as_str(),
                    event.as_str()
                );
            }
        }
    }

    #[test]
    fn a_frozen_day_accepts_a_late_credit_before_it_is_invoiced() {
        assert_eq!(
            BillingDayState::Frozen.transition(BillingDayEvent::IssueLateCredit),
            Ok(BillingDayState::Credited),
            "accepts_late_credit() is true for Frozen, so the transition must allow it"
        );
        for state in [BillingDayState::Frozen, BillingDayState::Invoiced] {
            assert!(
                state
                    .transition(BillingDayEvent::IssueLateCredit)
                    .is_ok_and(|next| next == BillingDayState::Credited),
                "{} accepts a late credit, so IssueLateCredit must credit it",
                state.as_str()
            );
        }
        assert!(
            BillingDayState::Credited
                .transition(BillingDayEvent::IssueLateCredit)
                .is_err(),
            "an already credited day stays terminal"
        );
    }

    #[test]
    fn a_frozen_day_never_reverts_to_open_or_closing() {
        for event in BillingDayEvent::all() {
            if let Ok(next) = BillingDayState::Frozen.transition(event) {
                assert_ne!(next, BillingDayState::Open);
                assert_ne!(next, BillingDayState::Closing);
            }
        }
        assert!(BillingDayState::Frozen
            .transition(BillingDayEvent::BeginClose)
            .is_err());
        assert!(BillingDayState::Frozen
            .transition(BillingDayEvent::FreezeSnapshot)
            .is_err());
    }

    #[test]
    fn only_credited_is_terminal_and_it_escapes_nowhere() {
        assert!(BillingDayState::Credited.is_terminal());
        for state in [
            BillingDayState::Open,
            BillingDayState::Closing,
            BillingDayState::Frozen,
            BillingDayState::Invoiced,
        ] {
            assert!(!state.is_terminal(), "{} is not terminal", state.as_str());
        }
        for event in BillingDayEvent::all() {
            assert!(
                BillingDayState::Credited.transition(event).is_err(),
                "a credited day must never leave its terminal state"
            );
        }
    }

    #[test]
    fn snapshot_immutability_and_late_credit_agree_with_the_lifecycle() {
        assert!(!BillingDayState::Open.is_snapshot_immutable());
        assert!(!BillingDayState::Open.accepts_late_credit());
        assert!(!BillingDayState::Closing.is_snapshot_immutable());
        assert!(!BillingDayState::Closing.accepts_late_credit());
        for state in [
            BillingDayState::Frozen,
            BillingDayState::Invoiced,
            BillingDayState::Credited,
        ] {
            assert!(state.is_snapshot_immutable());
            assert!(state.accepts_late_credit());
        }
    }

    #[test]
    fn states_round_trip_through_serde_for_the_append_only_log() {
        for state in all_states() {
            let json = serde_json::to_string(&state).expect("serialize");
            let back: BillingDayState = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(back, state);
        }
        assert_eq!(
            serde_json::to_string(&BillingDayState::Open).expect("open"),
            "\"open\""
        );
        assert_eq!(
            serde_json::to_string(&BillingDayEvent::IssueLateCredit).expect("credit"),
            "\"issue_late_credit\""
        );
    }

    proptest! {
        #[test]
        fn frozen_is_never_left_for_an_open_or_closing_day(
            events in prop::collection::vec(arb_billing_event(), 1..40)
        ) {
            let mut state = BillingDayState::Open;
            let mut ever_frozen = false;
            for event in events {
                if ever_frozen {
                    prop_assert!(
                        state != BillingDayState::Open && state != BillingDayState::Closing,
                        "a frozen day must never revert"
                    );
                }
                if state.is_terminal() {
                    prop_assert!(state.transition(event).is_err());
                } else if let Ok(next) = state.transition(event) {
                    if next.is_snapshot_immutable() {
                        ever_frozen = true;
                    }
                    state = next;
                }
            }
            prop_assert!(
                state.is_terminal() || state.is_snapshot_immutable() || matches!(
                    state,
                    BillingDayState::Open | BillingDayState::Closing
                )
            );
        }

        #[test]
        fn credited_never_escapes_once_reached(
            events in prop::collection::vec(arb_billing_event(), 1..40)
        ) {
            let mut state = BillingDayState::Open;
            for event in events {
                if state == BillingDayState::Credited {
                    prop_assert!(state.transition(event).is_err());
                    continue;
                }
                if let Ok(next) = state.transition(event) {
                    state = next;
                }
            }
            if state == BillingDayState::Credited {
                prop_assert!(state.is_terminal());
            }
        }
    }
}
