//! The typed action layer, policy engine, append-only change log and read tools
//! (`docs/AGENTIC.md` §2).
//!
//! Every mutation the platform performs — from the dashboard, the REST API, the Advisor,
//! Autopilot or an MCP client — goes through [`ActionLayer::execute`], which calls
//! [`PolicyEngine::decide`] and appends to `action_executions`. There is no other write path:
//! the crate exposes no function that mutates a shop without a policy decision and a log row.

pub mod diff;
pub mod layer;
pub mod policy;
pub mod read;
pub mod registry;
pub mod risk;
pub mod store;

pub use diff::{ActionDiff, Confidence, DiffChange, ExpectedImpact};
pub use layer::{
    ActionError, ActionEvidence, ActionLayer, ActionOutcome, ActionRequest, Clock, DomainStore,
    FixedClock, MemoryDomainStore, PreparedAction, SystemClock,
};
pub use policy::{CatalogClaims, CatalogProduct, PolicyContext, PolicyEngine, SponsorFreeze};
pub use read::{ReadDataSource, ReadToolError};
pub use registry::{ActionDefinition, ActionRegistry};
pub use risk::{Actor, AskReason, AutonomyLevel, HardLimit, PolicyDecision, RiskClass};
pub use store::{
    ActionStore, AiUsage, AutonomyConfig, ExecutionRecord, MemoryActionStore, NewExecution,
    PostgresActionStore, PostgresDomainStore,
};

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};
    use sc_core::TenantId;
    use serde_json::{json, Value};
    use std::sync::Arc;

    fn now() -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(2027, 4, 2, 8, 30, 0)
            .single()
            .expect("valid timestamp")
    }

    fn layer(
        autonomy: AutonomyLevel,
    ) -> (ActionLayer, Arc<MemoryActionStore>, Arc<MemoryDomainStore>) {
        let store = Arc::new(MemoryActionStore::new(now()).with_autonomy(TenantId(1), 5, autonomy));
        let domain = Arc::new(MemoryDomainStore::new());
        domain.seed(
            "line_item",
            "li_3",
            json!({ "state": "live", "weight": 100 }),
        );
        domain.seed("campaign", "cmp_21", json!({ "state": "live" }));
        let layer = ActionLayer::new(
            Arc::clone(&store) as Arc<dyn ActionStore>,
            Arc::clone(&domain) as Arc<dyn DomainStore>,
            Arc::new(FixedClock(now())),
        );
        (layer, store, domain)
    }

    #[tokio::test]
    async fn low_risk_pause_applies_and_undo_restores_and_logs_both_rows() {
        let (layer, store, domain) = layer(AutonomyLevel::Copilot);
        let tenant = TenantId(1);
        let request = ActionRequest::new(
            5,
            "pause_line_item",
            json!({ "shop_id": 5, "line_item_id": 3 }),
        );

        let applied = layer
            .execute(
                tenant,
                &Actor::Autopilot,
                request,
                &ActionEvidence::default(),
            )
            .await
            .expect("pause applies under copilot");
        let ActionOutcome::Applied { execution_id, diff } = applied else {
            panic!("expected applied, got a different outcome");
        };
        assert_eq!(diff.changes.len(), 1);
        assert_eq!(
            domain
                .get("line_item", "li_3")
                .and_then(|value| value.get("state").cloned()),
            Some(Value::from("paused"))
        );

        let undone = layer
            .undo(tenant, &Actor::Human { user_id: 7 }, 5, execution_id)
            .await
            .expect("undo restores");
        assert!(undone.is_applied());
        assert_eq!(
            domain
                .get("line_item", "li_3")
                .and_then(|value| value.get("state").cloned()),
            Some(Value::from("live"))
        );

        let rows = store.recent(tenant, 5, 20).await.expect("activity");
        assert_eq!(rows.len(), 2, "apply and undo are both appended");
        assert!(rows.iter().any(|row| row.action_name == "pause_line_item"));
        assert!(rows.iter().any(|row| row.action_name == "undo_change"));
        let original = rows
            .iter()
            .find(|row| row.action_name == "pause_line_item")
            .expect("apply row");
        assert_eq!(original.state, "undone");
    }

    #[tokio::test]
    async fn autopilot_cannot_apply_forbidden_actions_but_the_attempt_is_logged() {
        let (layer, store, _domain) = layer(AutonomyLevel::Autopilot);
        let tenant = TenantId(1);
        let request = ActionRequest::new(
            5,
            "set_placement_enabled",
            json!({ "shop_id": 5, "placement_id": 13, "enabled": true, "page_types": ["checkout"] }),
        );

        let outcome = layer
            .execute(
                tenant,
                &Actor::Autopilot,
                request,
                &ActionEvidence::default(),
            )
            .await
            .expect("policy forbids without failing");
        match outcome {
            ActionOutcome::Forbidden {
                execution_id,
                limit,
            } => {
                assert_eq!(limit.code(), "hard_limit.payment_step");
                assert!(execution_id.is_some(), "refusals are auditable");
            }
            other => panic!("expected forbidden, got {other:?}"),
        }
        let rows = store.recent(tenant, 5, 10).await.expect("activity");
        assert_eq!(rows[0].state, "rejected");
    }

    #[tokio::test]
    async fn unknown_actions_are_never_executed() {
        let (layer, _store, _domain) = layer(AutonomyLevel::Autopilot);
        let request = ActionRequest::new(
            5,
            "set_product_price",
            json!({ "shop_id": 5, "price_minor": 1 }),
        );
        let error = layer
            .execute(
                TenantId(1),
                &Actor::Autopilot,
                request,
                &ActionEvidence::default(),
            )
            .await
            .expect_err("price changes are not an action");
        assert!(matches!(error, ActionError::UnknownAction(_)));
    }

    #[tokio::test]
    async fn copilot_medium_changes_are_bundled_for_the_weekly_review() {
        let (layer, _store, domain) = layer(AutonomyLevel::Copilot);
        let request = ActionRequest::new(
            5,
            "publish_campaign",
            json!({ "shop_id": 5, "campaign_id": 21 }),
        );

        let outcome = layer
            .execute(
                TenantId(1),
                &Actor::Autopilot,
                request,
                &ActionEvidence::default(),
            )
            .await
            .expect("asks, does not fail");
        let ActionOutcome::AwaitingApproval { reason, .. } = outcome else {
            panic!("expected awaiting approval, got {outcome:?}");
        };
        assert_eq!(reason, AskReason::WeeklyReviewBundle);
        assert_eq!(
            domain
                .get("campaign", "cmp_21")
                .and_then(|value| value.get("state").cloned()),
            Some(Value::from("live")),
            "nothing changes before approval"
        );
    }

    #[tokio::test]
    async fn approval_applies_the_stored_diff_and_a_second_approval_is_rejected() {
        let (layer, _store, domain) = layer(AutonomyLevel::Copilot);
        let tenant = TenantId(1);
        domain.seed("campaign", "cmp_21", json!({ "state": "draft" }));
        let request = ActionRequest::new(
            5,
            "publish_campaign",
            json!({ "shop_id": 5, "campaign_id": 21 }),
        );

        let outcome = layer
            .execute(
                tenant,
                &Actor::Autopilot,
                request,
                &ActionEvidence::default(),
            )
            .await
            .expect("asks");
        let ActionOutcome::AwaitingApproval { execution_id, .. } = outcome else {
            panic!("expected awaiting approval");
        };
        assert!(layer
            .approve(tenant, 5, execution_id)
            .await
            .expect("approve")
            .is_applied());
        assert_eq!(
            domain
                .get("campaign", "cmp_21")
                .and_then(|value| value.get("state").cloned()),
            Some(Value::from("live"))
        );
        assert!(layer.approve(tenant, 5, execution_id).await.is_err());
    }

    #[tokio::test]
    async fn interaction_inside_the_sponsor_freeze_window_asks_instead_of_applying() {
        let (layer, _store, _domain) = layer(AutonomyLevel::Autopilot);
        let evidence = ActionEvidence {
            sponsor_guarantee_freeze: Some(SponsorFreeze {
                campaign_id: 21,
                guaranteed_ends_at: now() + chrono::Duration::hours(24),
            }),
            ..ActionEvidence::default()
        };
        let request = ActionRequest::new(
            5,
            "publish_campaign",
            json!({ "shop_id": 5, "campaign_id": 21 }),
        );
        let outcome = layer
            .execute(TenantId(1), &Actor::Autopilot, request, &evidence)
            .await
            .expect("asks");
        assert!(matches!(
            outcome,
            ActionOutcome::AwaitingApproval {
                reason: AskReason::SponsorGuaranteeFreeze,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn read_actions_never_write_to_the_domain() {
        let (layer, store, domain) = layer(AutonomyLevel::Autopilot);
        let request = ActionRequest::new(5, "get_shop_overview", json!({ "shop_id": 5 }));
        let outcome = layer
            .execute(
                TenantId(1),
                &Actor::Mcp {
                    client: "claude".to_string(),
                },
                request,
                &ActionEvidence::default(),
            )
            .await
            .expect("read-only routing");
        assert!(matches!(outcome, ActionOutcome::ReadOnly { .. }));
        assert!(store
            .recent(TenantId(1), 5, 10)
            .await
            .expect("activity")
            .is_empty());
        assert_eq!(
            domain
                .get("line_item", "li_3")
                .and_then(|value| value.get("state").cloned()),
            Some(Value::from("live"))
        );
    }
}
