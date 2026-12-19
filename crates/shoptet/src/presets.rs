//! Shoptet 3rd-generation template presets: safe CSS anchors per template, page type and format.
//!
//! The table in `presets/templates.json` is compiled into the binary and validated by the tests, so a
//! missing template, an empty selector or a checkout/payment page can never ship. Selectors are ours,
//! never merchant- or sponsor-authored: they are interpolated into `<style>` on the shop's pages, so
//! [`validate_presets`] rejects anything that could escape a CSS rule.
//!
//! Two dimensions carry the layout variety: the desktop height scales with each template's horizontal
//! layout, while mobile stays a single column and keeps the shared base height.

use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::OnceLock;

/// Versioned preset anchor table shipped inside the crate.
pub const TEMPLATES_JSON: &str = include_str!("../presets/templates.json");

/// Shoptet templates the connector supports; any other template publishes without anchors.
pub const SUPPORTED_TEMPLATES: &[&str] = &[
    "step", "classic", "techno", "waltz", "tango", "samba", "disco", "soul", "rock", "pop", "echo",
];

/// Non-payment page types a placement may render on.
pub const SUPPORTED_PAGE_TYPES: &[&str] = &["home", "category", "product", "cart"];

/// Checkout/payment page types and prefixes that must never receive a placement
/// (PCI DSS v4.0 §6.4.3 / §11.6.1).
///
/// The Czech and Slovak identifiers are the ones Shoptet actually emits on `step`-family storefronts
/// (`objednavka`, `platba`, `pokladna`, `kosik-krok-2`); an ad rendered there would sit on the card
/// form, so they are treated exactly like `checkout` and `payment`.
pub const PAYMENT_PAGE_TYPES: &[&str] = &[
    "checkout",
    "payment",
    "objednavka",
    "platba",
    "pokladna",
    "kosik-krok",
];
pub const PAYMENT_PAGE_TYPE_PREFIXES: &[&str] = &[
    "order_step",
    "objednavka",
    "platba",
    "pokladna",
    "kosik-krok",
];

/// Formats that reserve vertical space before the SDK runs.
pub const LAUNCH_FORMATS: &[&str] = &[
    "hero_carousel",
    "strip",
    "in_grid_sponsored",
    "basket_sponsored",
];

/// Formats that render nothing visible, so they must reserve zero height.
pub const COLLAPSED_FORMATS: &[&str] = &["honeypot"];

pub const PRESET_SCHEMA: u16 = 1;

/// Hard ceiling for a reserved height; a typo in the table must not push a 10 m gap into a shop.
pub const MAX_RESERVED_HEIGHT_PX: u16 = 1_000;

/// Characters and tokens that may not appear in a selector we emit into `<style>`.
const UNSAFE_SELECTOR_CHARS: [char; 8] = ['<', '>', '{', '}', ';', '"', '\'', '\\'];
const UNSAFE_SELECTOR_TOKENS: [&str; 5] = ["expression(", "javascript:", "url(", "/*", "</"];

/// Where the SDK inserts a placement relative to its anchor.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InsertPosition {
    BeforeBegin,
    AfterBegin,
    BeforeEnd,
    AfterEnd,
}

impl InsertPosition {
    /// `::before` for the two leading positions, `::after` for the two trailing ones, so the
    /// reserved space sits exactly where the SDK will render.
    pub fn css_pseudo_element(&self) -> &'static str {
        match self {
            Self::BeforeBegin | Self::AfterBegin => "::before",
            Self::BeforeEnd | Self::AfterEnd => "::after",
        }
    }
}

/// One safe CSS anchor rule for a `(template, page_type, format)` triple.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct AnchorRule {
    pub selector: String,
    pub insert_position: InsertPosition,
    pub min_height_desktop_px: u16,
    pub min_height_mobile_px: u16,
}

/// The whole preset table: `template -> page_type -> format -> rule`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct PresetTable {
    pub schema: u16,
    #[serde(default)]
    pub note: Option<String>,
    pub templates: BTreeMap<String, BTreeMap<String, BTreeMap<String, AnchorRule>>>,
}

impl PresetTable {
    fn rule(&self, template: &str, page_type: &str, format: &str) -> Option<&AnchorRule> {
        self.templates
            .get(template)
            .and_then(|pages| pages.get(page_type))
            .and_then(|formats| formats.get(format))
    }
}

fn normalize(value: &str) -> String {
    value.trim().to_ascii_lowercase()
}

/// `true` for `checkout`, `payment` and every `order_step*` page type.
pub fn is_payment_page_type(page_type: &str) -> bool {
    let page_type = normalize(page_type);
    PAYMENT_PAGE_TYPES.contains(&page_type.as_str())
        || PAYMENT_PAGE_TYPE_PREFIXES
            .iter()
            .any(|prefix| page_type.starts_with(prefix))
}

/// `true` when the name is one of the 11 supported 3rd-generation templates.
pub fn is_supported_template(template: &str) -> bool {
    let template = normalize(template);
    SUPPORTED_TEMPLATES.contains(&template.as_str())
}

/// Reads the template segment out of a placement's `anchor.preset` (`shoptet.step.home.top` → `step`).
pub fn template_from_preset(preset: &str) -> Option<&'static str> {
    let mut segments = preset.trim().split('.');
    if !segments.next()?.eq_ignore_ascii_case("shoptet") {
        return None;
    }
    let template = normalize(segments.next()?);
    SUPPORTED_TEMPLATES
        .iter()
        .copied()
        .find(|candidate| *candidate == template)
}

fn static_table() -> &'static PresetTable {
    static TABLE: OnceLock<PresetTable> = OnceLock::new();
    TABLE.get_or_init(|| match parse_presets(TEMPLATES_JSON) {
        Ok(table) => table,
        Err(error) => {
            tracing::error!(%error, "the embedded Shoptet template preset table is invalid");
            PresetTable::default()
        }
    })
}

/// Resolves `(template_name, page_type, format)` to a safe CSS anchor rule.
///
/// Payment/checkout page types always return `None` (PCI DSS v4.0 §6.4.3 / §11.6.1), and so does an
/// unknown template, page type or format: an unresolvable anchor reserves nothing instead of
/// guessing at a selector on the merchant's page.
pub fn resolve_preset(
    template: &str,
    page_type: &str,
    format: &str,
) -> Option<&'static AnchorRule> {
    if is_payment_page_type(page_type) {
        return None;
    }
    static_table().rule(
        &normalize(template),
        &normalize(page_type),
        &normalize(format),
    )
}

/// Parses and validates a preset table so a broken table fails `cargo test` instead of publishing
/// anchors that reserve nothing.
pub fn parse_presets(json: &str) -> anyhow::Result<PresetTable> {
    let table: PresetTable = serde_json::from_str(json).context("parse the preset table JSON")?;
    validate_presets(&table)?;
    Ok(table)
}

/// The preset table compiled into this build.
pub fn embedded_presets() -> anyhow::Result<PresetTable> {
    parse_presets(TEMPLATES_JSON)
}

fn validate_selector(field: &str, selector: &str) -> anyhow::Result<()> {
    let trimmed = selector.trim();
    if trimmed.is_empty() || trimmed.len() != selector.len() {
        anyhow::bail!("{field}: the selector must be non-empty with no surrounding whitespace");
    }
    if trimmed.chars().any(|character| character.is_control()) {
        anyhow::bail!("{field}: the selector must not contain control characters");
    }
    if let Some(found) = UNSAFE_SELECTOR_CHARS
        .iter()
        .find(|character| trimmed.contains(**character))
    {
        anyhow::bail!("{field}: the selector must not contain {found:?}");
    }
    if let Some(found) = UNSAFE_SELECTOR_TOKENS
        .iter()
        .find(|token| trimmed.to_ascii_lowercase().contains(**token))
    {
        anyhow::bail!("{field}: the selector must not contain {found:?}");
    }
    for part in trimmed.split(',') {
        if part.trim().is_empty() {
            anyhow::bail!("{field}: empty selector inside the selector list");
        }
    }
    Ok(())
}

fn validate_rule(field: &str, format: &str, rule: &AnchorRule) -> anyhow::Result<()> {
    validate_selector(field, &rule.selector)?;
    let collapsed = COLLAPSED_FORMATS.contains(&format);
    for (label, height) in [
        ("min_height_desktop_px", rule.min_height_desktop_px),
        ("min_height_mobile_px", rule.min_height_mobile_px),
    ] {
        if height > MAX_RESERVED_HEIGHT_PX {
            anyhow::bail!("{field}: {label} {height} exceeds {MAX_RESERVED_HEIGHT_PX}px");
        }
        if collapsed && height != 0 {
            anyhow::bail!("{field}: a collapsed format must reserve zero height in {label}");
        }
        if !collapsed && height == 0 {
            anyhow::bail!(
                "{field}: {label} must be > 0 so the placement reserves space (CLS 0.00)"
            );
        }
    }
    Ok(())
}

/// Rejects a table that is missing a template/page type/format, contains an unsafe selector, or
/// carries a checkout/payment page type.
pub fn validate_presets(table: &PresetTable) -> anyhow::Result<()> {
    if table.schema != PRESET_SCHEMA {
        anyhow::bail!(
            "the preset table schema is {}, expected {PRESET_SCHEMA}",
            table.schema
        );
    }
    for template in table.templates.keys() {
        if !is_supported_template(template) {
            anyhow::bail!("unknown Shoptet template {template:?} in the preset table");
        }
    }
    for template in SUPPORTED_TEMPLATES {
        let pages = table
            .templates
            .get(*template)
            .with_context(|| format!("the preset table is missing the {template:?} template"))?;
        for page_type in pages.keys() {
            if is_payment_page_type(page_type) {
                anyhow::bail!(
                    "the preset table must never anchor on the payment page type {page_type:?}"
                );
            }
            if !SUPPORTED_PAGE_TYPES.contains(&page_type.as_str()) {
                anyhow::bail!("unknown page type {page_type:?} for template {template:?}");
            }
        }
        for page_type in SUPPORTED_PAGE_TYPES {
            let formats = pages.get(*page_type).with_context(|| {
                format!("the {template:?} template is missing the {page_type:?} page type")
            })?;
            for format in formats.keys() {
                if !LAUNCH_FORMATS.contains(&format.as_str())
                    && !COLLAPSED_FORMATS.contains(&format.as_str())
                {
                    anyhow::bail!(
                        "unknown format {format:?} for template {template:?} / page {page_type:?}"
                    );
                }
            }
            for format in LAUNCH_FORMATS.iter().chain(COLLAPSED_FORMATS.iter()) {
                let rule = formats.get(*format).with_context(|| {
                    format!(
                        "the {template:?} template / {page_type:?} page is missing the {format:?} format"
                    )
                })?;
                validate_rule(&format!("{template}.{page_type}.{format}"), format, rule)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_embedded_table_is_valid_and_covers_every_template_page_and_format() {
        let table = embedded_presets().expect("the embedded preset table is valid");
        assert_eq!(table.schema, PRESET_SCHEMA);
        assert_eq!(table.templates.len(), SUPPORTED_TEMPLATES.len());
        let rules: usize = table
            .templates
            .values()
            .map(|pages| pages.values().map(BTreeMap::len).sum::<usize>())
            .sum();
        assert_eq!(
            rules,
            SUPPORTED_TEMPLATES.len()
                * SUPPORTED_PAGE_TYPES.len()
                * (LAUNCH_FORMATS.len() + COLLAPSED_FORMATS.len())
        );
    }

    #[test]
    fn every_supported_template_resolves_on_every_page_type() {
        for template in SUPPORTED_TEMPLATES {
            for page_type in SUPPORTED_PAGE_TYPES {
                for format in LAUNCH_FORMATS {
                    let rule = resolve_preset(template, page_type, format)
                        .unwrap_or_else(|| panic!("{template}/{page_type}/{format} must resolve"));
                    assert!(!rule.selector.trim().is_empty());
                    assert!(rule.min_height_desktop_px > 0);
                    assert!(rule.min_height_mobile_px > 0);
                }
                let collapsed = resolve_preset(template, page_type, "honeypot")
                    .unwrap_or_else(|| panic!("{template}/{page_type}/honeypot must resolve"));
                assert_eq!(collapsed.min_height_desktop_px, 0);
                assert_eq!(collapsed.min_height_mobile_px, 0);
            }
        }
    }

    #[test]
    fn checkout_and_payment_pages_are_rejected() {
        for page_type in [
            "checkout",
            "payment",
            "Checkout",
            " order_step_1 ",
            "order_step_payment",
        ] {
            assert!(is_payment_page_type(page_type), "{page_type}");
            for template in SUPPORTED_TEMPLATES {
                assert!(resolve_preset(template, page_type, "hero_carousel").is_none());
            }
        }
        assert!(!is_payment_page_type("cart"));
        for page_type in [
            "objednavka",
            "platba",
            "pokladna",
            "kosik-krok",
            "objednavka-2",
            "platba-kartou",
            "pokladna-krok",
            "kosik-krok-3",
            " Objednavka ",
            "PLATBA",
        ] {
            assert!(is_payment_page_type(page_type), "{page_type}");
            for template in SUPPORTED_TEMPLATES {
                assert!(
                    resolve_preset(template, page_type, "hero_carousel").is_none(),
                    "{template}/{page_type} must never anchor an ad"
                );
            }
        }
        assert!(!TEMPLATES_JSON.contains("\"checkout\""));
        assert!(!TEMPLATES_JSON.contains("\"payment\""));
    }

    #[test]
    fn unknown_templates_pages_and_formats_resolve_to_nothing() {
        assert!(resolve_preset("enterprise", "home", "hero_carousel").is_none());
        assert!(resolve_preset("step", "search", "hero_carousel").is_none());
        assert!(resolve_preset("step", "home", "megabanner").is_none());
    }

    #[test]
    fn template_lookup_normalizes_case_and_reads_anchor_presets() {
        assert!(is_supported_template(" Step "));
        assert!(resolve_preset(" Step ", " Home ", "HERO_CAROUSEL").is_some());
        assert_eq!(template_from_preset("shoptet.step.home.top"), Some("step"));
        assert_eq!(
            template_from_preset("SHOPTET.Echo.product.grid"),
            Some("echo")
        );
        assert_eq!(template_from_preset("shoptet.enterprise.home.top"), None);
        assert_eq!(template_from_preset("step.home.top"), None);
        assert_eq!(template_from_preset(""), None);
    }

    #[test]
    fn insert_positions_pick_the_matching_pseudo_element() {
        assert_eq!(InsertPosition::BeforeBegin.css_pseudo_element(), "::before");
        assert_eq!(InsertPosition::AfterBegin.css_pseudo_element(), "::before");
        assert_eq!(InsertPosition::BeforeEnd.css_pseudo_element(), "::after");
        assert_eq!(InsertPosition::AfterEnd.css_pseudo_element(), "::after");
    }

    fn minimal_table() -> PresetTable {
        embedded_presets().expect("valid table")
    }

    #[test]
    fn a_missing_template_page_or_format_fails_validation() {
        let mut table = minimal_table();
        table.templates.remove("echo");
        assert!(validate_presets(&table).is_err());

        let mut table = minimal_table();
        if let Some(pages) = table.templates.get_mut("step") {
            pages.remove("cart");
        }
        assert!(validate_presets(&table).is_err());

        let mut table = minimal_table();
        if let Some(formats) = table
            .templates
            .get_mut("step")
            .and_then(|pages| pages.get_mut("home"))
        {
            formats.remove("strip");
        }
        assert!(validate_presets(&table).is_err());
    }

    #[test]
    fn unsafe_or_empty_selectors_and_zero_heights_fail_validation() {
        let mut table = minimal_table();
        if let Some(rule) = table
            .templates
            .get_mut("step")
            .and_then(|pages| pages.get_mut("home"))
            .and_then(|formats| formats.get_mut("hero_carousel"))
        {
            rule.selector = "#content, </style><script>alert(1)</script>".to_string();
        }
        assert!(validate_presets(&table).is_err());

        for selector in [
            "",
            "   ",
            "#content {}",
            "#content;color:red",
            "#content url(x)",
            "#content\nexpression(alert(1))",
            "#content, ",
        ] {
            let mut table = minimal_table();
            if let Some(rule) = table
                .templates
                .get_mut("step")
                .and_then(|pages| pages.get_mut("home"))
                .and_then(|formats| formats.get_mut("hero_carousel"))
            {
                rule.selector = selector.to_string();
            }
            assert!(validate_presets(&table).is_err(), "{selector:?}");
        }

        let mut table = minimal_table();
        if let Some(rule) = table
            .templates
            .get_mut("step")
            .and_then(|pages| pages.get_mut("home"))
            .and_then(|formats| formats.get_mut("strip"))
        {
            rule.min_height_mobile_px = 0;
        }
        assert!(validate_presets(&table).is_err());

        let mut table = minimal_table();
        if let Some(rule) = table
            .templates
            .get_mut("step")
            .and_then(|pages| pages.get_mut("home"))
            .and_then(|formats| formats.get_mut("honeypot"))
        {
            rule.min_height_desktop_px = 120;
        }
        assert!(validate_presets(&table).is_err());

        let mut table = minimal_table();
        if let Some(rule) = table
            .templates
            .get_mut("step")
            .and_then(|pages| pages.get_mut("home"))
            .and_then(|formats| formats.get_mut("strip"))
        {
            rule.min_height_desktop_px = MAX_RESERVED_HEIGHT_PX + 1;
        }
        assert!(validate_presets(&table).is_err());
    }

    #[test]
    fn payment_page_types_and_an_unknown_schema_fail_validation() {
        let mut table = minimal_table();
        if let Some(pages) = table.templates.get_mut("step") {
            pages.insert("checkout".to_string(), BTreeMap::new());
        }
        assert!(validate_presets(&table).is_err());

        let mut table = minimal_table();
        table.schema = PRESET_SCHEMA + 1;
        assert!(validate_presets(&table).is_err());

        let mut table = minimal_table();
        if let Some(formats) = table
            .templates
            .get_mut("step")
            .and_then(|pages| pages.get_mut("home"))
        {
            formats.insert(
                "megabanner".to_string(),
                AnchorRule {
                    selector: "#content".to_string(),
                    insert_position: InsertPosition::AfterEnd,
                    min_height_desktop_px: 100,
                    min_height_mobile_px: 100,
                },
            );
        }
        assert!(validate_presets(&table).is_err());
    }
}
