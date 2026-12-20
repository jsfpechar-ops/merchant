//! Launch pack tests (brief `11e`): seasonal presets, public legal pages, help center,
//! onboarding checklist and platform connect links.
//!
//! Pure router/template-level tests: no live Postgres or ClickHouse required.

use askama::Template;
use chrono::{TimeZone, Utc};
use sc_api::templates::{
    CampaignsTemplate, HelpTemplate, LegalTemplate, Nav, OnboardingStep, SeasonalPresetView,
    ShopsTemplate, WizardTemplate,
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

// ---------------------------------------------------------------------------
// §5 Mandatory Test Matrix — Easter & Black Friday calculation
// ---------------------------------------------------------------------------

#[test]
fn easter_and_black_friday_match_the_mandatory_matrix() {
    // 2026 Easter = Apr 5, 2027 Easter = Mar 28
    let presets_2026 = sc_core::seasonal::upcoming_cz_sk_presets(
        Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
            .single()
            .expect("date"),
    );
    let easter_2026 = presets_2026
        .iter()
        .find(|p| p.slug == "easter")
        .expect("easter preset");
    assert_eq!(easter_2026.start_local, "2026-03-26T00:00");
    assert_eq!(easter_2026.end_local, "2026-04-06T00:00");

    let presets_2027 = sc_core::seasonal::upcoming_cz_sk_presets(
        Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0)
            .single()
            .expect("date"),
    );
    let easter_2027 = presets_2027
        .iter()
        .find(|p| p.slug == "easter")
        .expect("easter preset");
    assert_eq!(easter_2027.start_local, "2027-03-18T00:00");
    assert_eq!(easter_2027.end_local, "2027-03-29T00:00");

    // 2026 Black Friday = Nov 27, 2027 = Nov 26
    let bf_2026 = presets_2026
        .iter()
        .find(|p| p.slug == "black_friday")
        .expect("bf preset");
    assert_eq!(bf_2026.start_local, "2026-11-23T00:00");
    assert_eq!(bf_2026.end_local, "2026-11-30T00:00");

    let bf_2027 = presets_2027
        .iter()
        .find(|p| p.slug == "black_friday")
        .expect("bf preset");
    assert_eq!(bf_2027.start_local, "2027-11-22T00:00");
    assert_eq!(bf_2027.end_local, "2027-11-29T00:00");
}

#[test]
fn chronological_order_wraps_cleanly_into_next_year() {
    // Late December: most presets have ended and roll into next year.
    let presets = sc_core::seasonal::upcoming_cz_sk_presets(
        Utc.with_ymd_and_hms(2027, 12, 28, 12, 0, 0)
            .single()
            .expect("date"),
    );
    for window in presets.windows(2) {
        assert!(
            window[0].start_local <= window[1].start_local,
            "{} should start before {}",
            window[0].slug,
            window[1].slug
        );
    }
    let new_year = presets
        .iter()
        .find(|p| p.slug == "new_year_sales")
        .expect("new year");
    assert!(new_year.start_local.starts_with("2028-01-01"));
}

// ---------------------------------------------------------------------------
// §5 Mandatory Test Matrix — Public legal routes render without auth
// ---------------------------------------------------------------------------

#[test]
fn legal_privacy_renders_subprocessors_and_dpo() {
    let html = LegalTemplate {
        page: "privacy".to_string(),
        title: "Privacy Policy".to_string(),
        entity_name: "Test Entity s.r.o.".to_string(),
        support_email: "support@test.eu".to_string(),
        dpo_email: "dpo@test.eu".to_string(),
    }
    .render()
    .expect("render privacy");

    assert!(html.contains("Privacy Policy"));
    assert!(html.contains("Test Entity s.r.o."));
    assert!(html.contains("Hetzner"));
    assert!(html.contains("Cloudflare"));
    assert!(html.contains("Sentry"));
    assert!(html.contains("Resend"));
    assert!(html.contains("Stripe"));
    assert!(html.contains("dpo@test.eu"));
    assert!(html.contains("60 days"));
    assert!(html.contains("never store IP addresses"));
    assert!(!html.contains("<script"));
    assert!(!html.contains("|safe"));
}

#[test]
fn legal_terms_renders_billing_and_prohibited_uses() {
    let html = LegalTemplate {
        page: "terms".to_string(),
        title: "Terms of Service".to_string(),
        entity_name: "Test Entity s.r.o.".to_string(),
        support_email: "support@test.eu".to_string(),
        dpo_email: "dpo@test.eu".to_string(),
    }
    .render()
    .expect("render terms");

    assert!(html.contains("Terms of Service"));
    assert!(html.contains("Shoptet"));
    assert!(html.contains("Shopify"));
    assert!(html.contains("Stripe"));
    assert!(html.contains("checkout or payment steps"));
    assert!(!html.contains("<script"));
}

#[test]
fn legal_dpa_renders_gdpr_article_28_and_subprocessors() {
    let html = LegalTemplate {
        page: "dpa".to_string(),
        title: "Data Processing Agreement".to_string(),
        entity_name: "Test Entity s.r.o.".to_string(),
        support_email: "support@test.eu".to_string(),
        dpo_email: "dpo@test.eu".to_string(),
    }
    .render()
    .expect("render dpa");

    assert!(html.contains("Data Processing Agreement"));
    assert!(html.contains("GDPR Article 28"));
    assert!(html.contains("Hetzner"));
    assert!(html.contains("Cloudflare"));
    assert!(html.contains("dpo@test.eu"));
    assert!(!html.contains("<script"));
}

#[test]
fn legal_routes_are_mounted_without_auth() {
    let source = include_str!("../src/lib.rs");
    assert!(source.contains("/legal/privacy"));
    assert!(source.contains("/legal/terms"));
    assert!(source.contains("/legal/dpa"));
    // The legal handlers must NOT take an AuthContext extractor.
    let legal_source = include_str!("../src/routes/legal.rs");
    let privacy_fn = legal_source
        .split("pub async fn legal_privacy")
        .nth(1)
        .unwrap_or("");
    let privacy_sig = privacy_fn.split('{').next().unwrap_or("");
    assert!(
        !privacy_sig.contains("AuthContext"),
        "legal_privacy must not require AuthContext"
    );
}

// ---------------------------------------------------------------------------
// §5 Mandatory Test Matrix — Help localization
// ---------------------------------------------------------------------------

#[test]
fn help_renders_in_english_czech_and_slovak() {
    for (lang, expected) in [
        ("en", "Getting started"),
        ("cs", "Začínáme"),
        ("sk", "Začíname"),
    ] {
        let html = HelpTemplate {
            nav: nav_for("owner", "help"),
            lang: lang.to_string(),
            submitted: false,
            support_email: "support@test.eu".to_string(),
            error: String::new(),
        }
        .render()
        .expect("render help");
        assert!(html.contains(expected), "lang={lang} missing {expected}");
        assert!(html.contains("/help/support"));
        assert!(!html.contains("<script"));
        assert!(!html.contains("|safe"));
    }
}

#[test]
fn help_shows_submitted_confirmation() {
    let html = HelpTemplate {
        nav: nav_for("owner", "help"),
        lang: "en".to_string(),
        submitted: true,
        support_email: "support@test.eu".to_string(),
        error: String::new(),
    }
    .render()
    .expect("render help submitted");
    assert!(html.contains("submitted"));
}

#[test]
fn help_lang_falls_back_to_english_for_invalid_values() {
    // normalize_lang is private; verify the behavior through the public route source.
    let source = include_str!("../src/routes/legal.rs");
    assert!(source.contains("\"cs\" => \"cs\""));
    assert!(source.contains("\"sk\" => \"sk\""));
    assert!(source.contains("_ => \"en\""));
}

// ---------------------------------------------------------------------------
// §5 Mandatory Test Matrix — Support shop-link validation
// ---------------------------------------------------------------------------

#[test]
fn support_validates_https_only() {
    assert!(sc_core::ad_rules::validate_safe_href("https://shop.cz").is_ok());
    assert!(sc_core::ad_rules::validate_safe_href("javascript:alert(1)").is_err());
    assert!(sc_core::ad_rules::validate_safe_href("http://shop.cz").is_err());
    assert!(sc_core::ad_rules::validate_safe_href("").is_err());
}

#[test]
fn support_route_source_validates_https_and_note_length() {
    let source = include_str!("../src/routes/legal.rs");
    assert!(source.contains("starts_with(\"https://\")"));
    assert!(source.contains("validate_safe_href"));
    assert!(source.contains("1000"));
    assert!(source.contains("support.shop_link_submitted"));
    assert!(source.contains("Bad Request") || source.contains("bad_request"));
}

// ---------------------------------------------------------------------------
// §5 Mandatory Test Matrix — Campaign seasonal pre-fill
// ---------------------------------------------------------------------------

#[test]
fn campaigns_page_renders_seasonal_preset_bar() {
    let presets: Vec<SeasonalPresetView> = sc_core::seasonal::upcoming_cz_sk_presets(
        Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
            .single()
            .expect("date"),
    )
    .iter()
    .map(|p| SeasonalPresetView {
        slug: p.slug.to_string(),
        label: p.label_en.to_string(),
        start_local: p.start_local.clone(),
        end_local: p.end_local.clone(),
    })
    .collect();

    let html = CampaignsTemplate {
        nav: nav_for("owner", "campaigns"),
        rows: Vec::new(),
        shops: Vec::new(),
        seasonal_presets: presets,
        preset_name: "Black Friday".to_string(),
        preset_start: "2026-11-23T00:00".to_string(),
        preset_end: "2026-11-30T00:00".to_string(),
        error: String::new(),
    }
    .render()
    .expect("render campaigns");

    assert!(html.contains("Seasonal presets"));
    assert!(html.contains("/campaigns?preset=black_friday"));
    assert!(html.contains("Black Friday"));
    assert!(html.contains("2026-11-23T00:00"));
    assert!(html.contains("2026-11-30T00:00"));
    assert!(!html.contains("<script"));
    assert!(!html.contains("|safe"));
}

#[test]
fn campaigns_page_renders_cleanly_with_unknown_preset() {
    let html = CampaignsTemplate {
        nav: nav_for("owner", "campaigns"),
        rows: Vec::new(),
        shops: Vec::new(),
        seasonal_presets: Vec::new(),
        preset_name: String::new(),
        preset_start: String::new(),
        preset_end: String::new(),
        error: String::new(),
    }
    .render()
    .expect("render campaigns empty");

    assert!(html.contains("Campaigns"));
    assert!(!html.contains("Preset start"));
}

#[test]
fn preset_by_slug_returns_none_for_unknown_slug() {
    let now = Utc
        .with_ymd_and_hms(2026, 6, 1, 0, 0, 0)
        .single()
        .expect("date");
    assert!(sc_core::seasonal::preset_by_slug(now, "black_friday").is_some());
    assert!(sc_core::seasonal::preset_by_slug(now, "does_not_exist").is_none());
}

// ---------------------------------------------------------------------------
// Onboarding checklist on /
// ---------------------------------------------------------------------------

#[test]
fn wizard_renders_onboarding_checklist() {
    let html = WizardTemplate {
        nav: nav_for("owner", "overview"),
        onboarding_steps: vec![
            OnboardingStep {
                label: "1. Connect Shop".to_string(),
                href: "/shops".to_string(),
                done: true,
            },
            OnboardingStep {
                label: "2. Create Placement".to_string(),
                href: "/placements".to_string(),
                done: false,
            },
            OnboardingStep {
                label: "3. Create Campaign".to_string(),
                href: "/campaigns".to_string(),
                done: false,
            },
            OnboardingStep {
                label: "4. Publish Setup".to_string(),
                href: "/publishes".to_string(),
                done: false,
            },
        ],
    }
    .render()
    .expect("render wizard");

    assert!(html.contains("Onboarding checklist"));
    assert!(html.contains("1. Connect Shop"));
    assert!(html.contains("4. Publish Setup"));
    assert!(html.contains("✓"));
    assert!(!html.contains("<script"));
}

// ---------------------------------------------------------------------------
// Platform connect links on /shops
// ---------------------------------------------------------------------------

#[test]
fn shops_page_renders_connect_links() {
    let html = ShopsTemplate {
        nav: nav_for("owner", "shops"),
        columns: vec!["External ID".to_string()],
        rows: Vec::new(),
        shops: Vec::new(),
        shoptet_install_url: "/connectors/shoptet/install".to_string(),
        shopify_install_url: "/connectors/shopify/install".to_string(),
        error: String::new(),
    }
    .render()
    .expect("render shops");

    assert!(html.contains("Connect Shoptet"));
    assert!(html.contains("Connect Shopify"));
    assert!(html.contains("/connectors/shoptet/install"));
    assert!(html.contains("/connectors/shopify/install"));
    assert!(html.contains("Install / Embed"));
    assert!(!html.contains("<script"));
}

// ---------------------------------------------------------------------------
// Orchestrator Review Checklist
// ---------------------------------------------------------------------------

#[test]
fn no_safe_filter_or_inline_script_in_launch_pack_templates() {
    for template in [
        include_str!("../templates/legal.html"),
        include_str!("../templates/help.html"),
        include_str!("../templates/campaigns.html"),
        include_str!("../templates/shops.html"),
        include_str!("../templates/wizard.html"),
        include_str!("../templates/base.html"),
    ] {
        assert!(!template.contains("|safe"), "no |safe filter allowed");
        assert!(!template.contains("<script"), "no inline script allowed");
        assert!(!template.contains("onchange="), "no inline JS handler");
        assert!(!template.contains("onclick="), "no inline JS handler");
    }
}

#[test]
fn legal_and_help_routes_are_mounted() {
    let source = include_str!("../src/lib.rs");
    for route in [
        "/legal/privacy",
        "/legal/terms",
        "/legal/dpa",
        "/help",
        "/help/support",
    ] {
        assert!(source.contains(route), "missing route {route}");
    }
}

#[test]
fn base_template_has_help_nav_and_legal_footer() {
    let base = include_str!("../templates/base.html");
    assert!(base.contains("/help"));
    assert!(base.contains("/legal/privacy"));
    assert!(base.contains("/legal/terms"));
    assert!(base.contains("/legal/dpa"));
}

#[test]
fn seasonal_production_code_has_no_panics() {
    let source = include_str!("../../core/src/seasonal.rs");
    let production = source.split("#[cfg(test)]").next().unwrap_or(source);
    assert!(!production.contains(".unwrap()"));
    assert!(!production.contains(".expect("));
    assert!(!production.contains("panic!"));
    assert!(!production.contains("todo!"));
}

#[test]
fn legal_production_code_has_no_panics() {
    let source = include_str!("../src/routes/legal.rs");
    assert!(!source.contains(".unwrap()"));
    assert!(!source.contains(".expect("));
    assert!(!source.contains("panic!"));
    assert!(!source.contains("todo!"));
}
