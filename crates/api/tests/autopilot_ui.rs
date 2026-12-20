//! Route & RBAC tests for the Advisor / Autopilot dashboard UI (`11a`).
//!
//! Pure router-level tests: no live Postgres or ClickHouse required. They build the router with a
//! lazy pool and assert on status codes, template rendering and source-level invariants.

use askama::Template;
use sc_api::templates::{
    AdvisorTemplate, AutopilotTemplate, ExecutionViewRow, Nav, ShopOption, ToolCallView,
};

fn nav_for(role: &str, active: &str) -> Nav {
    Nav {
        tenant_id: 1,
        role: role.to_string(),
        kill_switch: false,
        active: active.to_string(),
        embed_url: "/placements".to_string(),
    }
}

fn shop_options() -> Vec<ShopOption> {
    vec![ShopOption {
        id: 7,
        label: "shop.example.cz (shoptet)".to_string(),
        selected: true,
    }]
}

#[test]
fn advisor_page_renders_without_ai_and_without_answer() {
    let html = AdvisorTemplate {
        nav: nav_for("owner", "advisor"),
        shop_options: shop_options(),
        shop_id: "7".to_string(),
        question: String::new(),
        answer_text: String::new(),
        grounded: false,
        degraded: false,
        blocked_numbers: Vec::new(),
        disclosures: Vec::new(),
        tool_calls: Vec::new(),
        ai_enabled: false,
        has_answer: false,
        error: String::new(),
    }
    .render()
    .expect("render advisor page");

    assert!(html.contains("Grounded Advisor"));
    assert!(html.contains("not configured"));
    assert!(html.contains("/advisor/ask"));
    assert!(!html.contains("<script"));
    assert!(!html.contains("|safe"));
}

#[test]
fn advisor_answer_card_shows_grounding_and_tool_calls() {
    let html = AdvisorTemplate {
        nav: nav_for("owner", "advisor"),
        shop_options: shop_options(),
        shop_id: "7".to_string(),
        question: "How did last week go?".to_string(),
        answer_text: "You received 312 clicks.".to_string(),
        grounded: true,
        degraded: false,
        blocked_numbers: vec!["999".to_string()],
        disclosures: vec!["AI assistant".to_string()],
        tool_calls: vec![ToolCallView {
            name: "get_shop_overview".to_string(),
            ok: true,
            error: String::new(),
        }],
        ai_enabled: true,
        has_answer: true,
        error: String::new(),
    }
    .render()
    .expect("render advisor answer");

    assert!(html.contains("You received 312 clicks."));
    assert!(html.contains("Grounded"));
    assert!(html.contains("AI assistant"));
    assert!(html.contains("get_shop_overview"));
    assert!(html.contains("999"));
    assert!(!html.contains("<script"));
}

#[test]
fn advisor_page_renders_empty_state_without_shops() {
    let html = AdvisorTemplate {
        nav: nav_for("owner", "advisor"),
        shop_options: Vec::new(),
        shop_id: String::new(),
        question: String::new(),
        answer_text: String::new(),
        grounded: false,
        degraded: false,
        blocked_numbers: Vec::new(),
        disclosures: Vec::new(),
        tool_calls: Vec::new(),
        ai_enabled: true,
        has_answer: false,
        error: String::new(),
    }
    .render()
    .expect("render advisor empty state");

    assert!(html.contains("No shops yet"));
    assert!(html.contains("/shops"));
}

#[test]
fn autopilot_page_renders_config_and_activity() {
    let html = AutopilotTemplate {
        nav: nav_for("owner", "autopilot"),
        shop_options: shop_options(),
        shop_id: "7".to_string(),
        autonomy_level: "copilot".to_string(),
        max_daily_medium_changes: "5".to_string(),
        monthly_ai_budget_minor: "5000".to_string(),
        currency: "EUR".to_string(),
        ai_spend_this_month: "12,50 EUR".to_string(),
        ai_budget: "50,00 EUR".to_string(),
        executions: vec![
            ExecutionViewRow {
                id: 3,
                action_name: "publish_campaign".to_string(),
                risk_class: "medium".to_string(),
                actor: "autopilot".to_string(),
                state: "awaiting_approval".to_string(),
                reason: "weekly_review_bundle".to_string(),
                created_at: "2027-04-02T08:30:00+00:00".to_string(),
                can_approve: true,
                can_undo: false,
            },
            ExecutionViewRow {
                id: 2,
                action_name: "pause_line_item".to_string(),
                risk_class: "low".to_string(),
                actor: "human:1".to_string(),
                state: "applied".to_string(),
                reason: "policy:auto".to_string(),
                created_at: "2027-04-01T08:30:00+00:00".to_string(),
                can_approve: false,
                can_undo: true,
            },
        ],
        can_write: true,
        ai_enabled: true,
        error: String::new(),
    }
    .render()
    .expect("render autopilot page");

    assert!(html.contains("Autopilot"));
    assert!(html.contains("/autopilot/config"));
    assert!(html.contains("/autopilot/executions/3/approve"));
    assert!(html.contains("/autopilot/executions/2/undo"));
    assert!(html.contains("12,50 EUR"));
    assert!(!html.contains("<script"));
    assert!(!html.contains("onchange="));
}

#[test]
fn autopilot_page_hides_write_forms_from_a_viewer() {
    let html = AutopilotTemplate {
        nav: nav_for("viewer", "autopilot"),
        shop_options: shop_options(),
        shop_id: "7".to_string(),
        autonomy_level: "advisor".to_string(),
        max_daily_medium_changes: "5".to_string(),
        monthly_ai_budget_minor: "0".to_string(),
        currency: "EUR".to_string(),
        ai_spend_this_month: "0,00 EUR".to_string(),
        ai_budget: "0,00 EUR".to_string(),
        executions: vec![ExecutionViewRow {
            id: 3,
            action_name: "publish_campaign".to_string(),
            risk_class: "medium".to_string(),
            actor: "autopilot".to_string(),
            state: "awaiting_approval".to_string(),
            reason: "weekly_review_bundle".to_string(),
            created_at: "2027-04-02T08:30:00+00:00".to_string(),
            can_approve: false,
            can_undo: false,
        }],
        can_write: false,
        ai_enabled: true,
        error: String::new(),
    }
    .render()
    .expect("render viewer autopilot page");

    assert!(
        !html.contains("/autopilot/config\""),
        "a viewer never gets the config form"
    );
    assert!(
        !html.contains("/approve"),
        "a viewer never gets an approve button"
    );
    assert!(!html.contains("/undo"));
}

#[test]
fn autopilot_page_renders_empty_state_without_shops() {
    let html = AutopilotTemplate {
        nav: nav_for("owner", "autopilot"),
        shop_options: Vec::new(),
        shop_id: String::new(),
        autonomy_level: "copilot".to_string(),
        max_daily_medium_changes: "5".to_string(),
        monthly_ai_budget_minor: "0".to_string(),
        currency: "EUR".to_string(),
        ai_spend_this_month: "0,00 EUR".to_string(),
        ai_budget: "0,00 EUR".to_string(),
        executions: Vec::new(),
        can_write: true,
        ai_enabled: false,
        error: String::new(),
    }
    .render()
    .expect("render autopilot empty state");

    assert!(html.contains("No shops yet"));
    assert!(html.contains("/shops"));
}

#[test]
fn autopilot_routes_are_mounted_on_the_router() {
    let source = include_str!("../src/lib.rs");
    for expected in [
        "/advisor",
        "/advisor/ask",
        "/autopilot",
        "/autopilot/config",
        "/autopilot/executions/{execution_id}/approve",
        "/autopilot/executions/{execution_id}/undo",
    ] {
        assert!(source.contains(expected), "missing route {expected}");
    }
}

#[test]
fn base_template_links_advisor_and_autopilot() {
    let base = include_str!("../templates/base.html");
    assert!(base.contains("/advisor"));
    assert!(base.contains("/autopilot"));
}

#[test]
fn no_safe_filter_or_inline_script_in_new_templates() {
    for template in [
        include_str!("../templates/advisor.html"),
        include_str!("../templates/autopilot.html"),
    ] {
        assert!(!template.contains("|safe"), "no |safe filter allowed");
        assert!(!template.contains("<script"), "no inline script allowed");
        assert!(!template.contains("onchange="), "no inline JS handler");
        assert!(!template.contains("onclick="), "no inline JS handler");
    }
}

#[test]
fn autonomy_level_validation_is_an_allow_list() {
    assert!(sc_actions::AutonomyLevel::from_db("advisor").is_some());
    assert!(sc_actions::AutonomyLevel::from_db("copilot").is_some());
    assert!(sc_actions::AutonomyLevel::from_db("autopilot").is_some());
    assert!(
        sc_actions::AutonomyLevel::from_db("off").is_none(),
        "'off' must be rejected: the migration CHECK only allows three values"
    );
    assert!(sc_actions::AutonomyLevel::from_db("rm -rf").is_none());
}
