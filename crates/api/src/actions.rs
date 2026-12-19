//! The dashboard's path into the action layer.
//!
//! Every mutation a route performs is decided by `sc_actions::PolicyEngine` and appended to
//! `action_executions` **before** the existing repository call runs. There is no other way in:
//! `AppState::actions` is the only mutation gate the routes have.

use crate::auth::AuthContext;
use crate::{ApiError, AppState};
use axum::http::StatusCode;
use sc_actions::{
    ActionEvidence, ActionOutcome, ActionRequest, AskReason, HardLimit, PolicyContext,
};
use serde_json::Value;

/// The risk class and action name for a dashboard mutation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DashboardAction {
    CreateShop,
    ToggleKillSwitch,
    CreatePlacement,
    CreateCampaign,
    TransitionCampaign,
    CreateLineItem,
    RequestPublish,
    RollbackPublish,
    UploadCreative,
}

impl DashboardAction {
    /// The registered action this route behaves as.
    pub fn action_name(self) -> &'static str {
        match self {
            Self::CreateShop => "create_campaign_draft",
            Self::ToggleKillSwitch => "set_placement_enabled",
            Self::CreatePlacement => "set_placement_enabled",
            Self::CreateCampaign => "create_campaign_draft",
            Self::TransitionCampaign => "update_campaign_draft",
            Self::CreateLineItem => "update_campaign_draft",
            Self::RequestPublish => "publish_campaign",
            Self::RollbackPublish => "rollback_publish",
            Self::UploadCreative => "upload_creative",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::CreateShop => "create_shop",
            Self::ToggleKillSwitch => "toggle_kill_switch",
            Self::CreatePlacement => "create_placement",
            Self::CreateCampaign => "create_campaign",
            Self::TransitionCampaign => "transition_campaign",
            Self::CreateLineItem => "create_line_item",
            Self::RequestPublish => "request_publish",
            Self::RollbackPublish => "rollback_publish",
            Self::UploadCreative => "upload_creative",
        }
    }
}

/// Turning the emergency brake **on** must never wait for a human approval: the kill switch exists to
/// take a broken or non-compliant setup off the storefront within seconds, so a `409` approval hold
/// would leave the bad creatives live. Turning it back off keeps the normal approval path.
fn is_emergency_kill_switch(action: DashboardAction, input: &Value) -> bool {
    action == DashboardAction::ToggleKillSwitch
        && input.get("kill_switch").and_then(Value::as_bool) == Some(true)
}

/// Runs the policy decision and appends the change-log row. A hard-limit violation becomes a
/// `403`; an action that needs approval becomes a `409` rather than an implicit write.
pub async fn gate(
    state: &AppState,
    ctx: &AuthContext,
    action: DashboardAction,
    shop_id: Option<i64>,
    input: serde_json::Value,
) -> crate::ApiResult<()> {
    let Some(shop_id) = shop_id else {
        return Ok(());
    };
    let actor = sc_actions::Actor::Human {
        user_id: ctx.user_id,
    };
    let emergency_kill_switch = is_emergency_kill_switch(action, &input);
    let request = ActionRequest::new(shop_id, action.action_name(), input);
    let evidence = ActionEvidence::default();

    match state
        .actions
        .authorize_and_log(ctx.tenant_id, &actor, request, &evidence)
        .await
    {
        Ok(ActionOutcome::Applied { .. }) | Ok(ActionOutcome::ReadOnly { .. }) => Ok(()),
        Ok(ActionOutcome::Forbidden { limit, .. }) => Err(forbidden(&limit)),
        Ok(ActionOutcome::AwaitingApproval { reason, .. }) if emergency_kill_switch => {
            tracing::warn!(
                reason = reason.as_str(),
                "emergency kill switch applied without waiting for approval"
            );
            Ok(())
        }
        Ok(ActionOutcome::AwaitingApproval { reason, .. }) => Err(approval(&reason)),
        Err(error) => Err(ApiError::internal("action policy gate", error)),
    }
}

fn forbidden(limit: &HardLimit) -> ApiError {
    tracing::warn!(
        code = limit.code(),
        "mutation blocked by a policy hard limit"
    );
    ApiError::new(StatusCode::FORBIDDEN, limit.message())
}

fn approval(reason: &AskReason) -> ApiError {
    ApiError::new(
        StatusCode::CONFLICT,
        format!("this change needs an approval first ({})", reason.as_str()),
    )
}

/// The policy context for a shop, for pages that render autonomy settings.
pub async fn policy_context(
    state: &AppState,
    ctx: &AuthContext,
    shop_id: i64,
) -> crate::ApiResult<PolicyContext> {
    state
        .actions
        .policy_context(ctx.tenant_id, shop_id, &ActionEvidence::default())
        .await
        .map_err(|error| ApiError::internal("load policy context", error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sc_actions::RiskClass;

    #[test]
    fn every_dashboard_mutation_maps_to_a_registered_action() {
        for action in [
            DashboardAction::CreateShop,
            DashboardAction::ToggleKillSwitch,
            DashboardAction::CreatePlacement,
            DashboardAction::CreateCampaign,
            DashboardAction::TransitionCampaign,
            DashboardAction::CreateLineItem,
            DashboardAction::RequestPublish,
            DashboardAction::RollbackPublish,
            DashboardAction::UploadCreative,
        ] {
            assert!(
                sc_actions::ActionRegistry::get(action.action_name()).is_some(),
                "{} maps to an unregistered action",
                action.as_str()
            );
        }
    }

    #[test]
    fn the_registry_owns_the_risk_class_of_every_route() {
        let publish = sc_actions::ActionRegistry::get("publish_campaign").expect("registered");
        assert_eq!(publish.risk, RiskClass::Medium);
        let upload = sc_actions::ActionRegistry::get("upload_creative").expect("registered");
        assert_eq!(upload.risk, RiskClass::Low);
    }

    #[test]
    fn a_hard_limit_becomes_a_403_with_the_reason() {
        let error = forbidden(&HardLimit::PaymentStep {
            page_type: "checkout".to_string(),
        });
        assert_eq!(error.status, StatusCode::FORBIDDEN);
        assert!(error.message.contains("checkout"));
    }

    #[test]
    fn an_approval_requirement_is_a_409_not_a_silent_write() {
        let error = approval(&AskReason::IndividualApproval);
        assert_eq!(error.status, StatusCode::CONFLICT);
        assert!(error.message.contains("individual_approval"));
    }

    #[test]
    fn the_kill_switch_is_the_registered_placement_toggle() {
        assert_eq!(
            DashboardAction::ToggleKillSwitch.action_name(),
            "set_placement_enabled"
        );
        assert_eq!(
            DashboardAction::ToggleKillSwitch.as_str(),
            "toggle_kill_switch"
        );
    }

    #[test]
    fn only_turning_the_kill_switch_on_bypasses_approval() {
        assert!(is_emergency_kill_switch(
            DashboardAction::ToggleKillSwitch,
            &serde_json::json!({ "shop_id": 7, "kill_switch": true })
        ));
        assert!(!is_emergency_kill_switch(
            DashboardAction::ToggleKillSwitch,
            &serde_json::json!({ "shop_id": 7, "kill_switch": false })
        ));
        assert!(
            !is_emergency_kill_switch(
                DashboardAction::ToggleKillSwitch,
                &serde_json::json!({ "shop_id": 7 })
            ),
            "a missing flag never counts as an emergency"
        );
        assert!(
            !is_emergency_kill_switch(
                DashboardAction::RequestPublish,
                &serde_json::json!({ "shop_id": 7, "kill_switch": true })
            ),
            "the bypass is scoped to the kill switch alone"
        );
    }
}
