//! The exact `/template-include` payload Shoptet injects into a shop's pages.
//!
//! Three rules shape this module, because whatever it returns is written verbatim into a merchant's
//! HTML:
//!
//! 1. Anything embedded in `<script>` is escaped first: a product title containing
//!    `</script><img src=x onerror=alert(1)>` must be inert text, never markup.
//! 2. Only our own presets produce CSS; no merchant- or sponsor-authored string reaches `<style>`.
//! 3. A killed setup reserves zero height, so a shop that turned ads off is left with no blank
//!    space, while the kill JSON still ships so cached tabs switch off on their next version check.
//!
//! [`render_boot_include`] is the Shoptet production shape: `common-header` carries the height
//! reservations and `common-footer` carries a `< 600`-character `#sc-boot` config that points the
//! SDK at `/s/{shop}.json`/`/v/{shop}.json` on our CDN. Keeping the compiled setup out of the
//! snippet is what makes live campaign edits and kill switches independent of Shoptet's HTML cache.
//! [`render_template_include`] still renders the inline `#sc-setup` document the SDK keeps
//! supporting for local previews and tests.

use crate::presets::{self, AnchorRule, COLLAPSED_FORMATS, SUPPORTED_PAGE_TYPES};
use anyhow::Context;
use sc_core::ad_rules::validate_safe_href;
use sc_core::setup::SetupDocument;
use serde::Deserialize;

/// Id of the inline JSON element the storefront SDK parses (`sdk/src/entry.js`).
pub const SETUP_SCRIPT_ID: &str = "sc-setup";
/// Id of the compact boot config the storefront SDK fetches `setup_url` from.
pub const BOOT_SCRIPT_ID: &str = "sc-boot";
/// Id of our `<style>` element, so a re-injected snippet replaces rather than duplicates it.
pub const RESERVATION_STYLE_ID: &str = "sc-cls";

/// The SDK treats `< 768 px` as mobile; the CSS breakpoint must match exactly.
pub const DESKTOP_MIN_WIDTH_PX: u16 = 768;

/// Guard against a pathological placement list inflating the head of every shop page.
pub const MAX_HEAD_HTML_BYTES: usize = 8 * 1024;

/// Shoptet's hard limit per `/template-include` location is 8,192 characters (Unicode scalar count;
/// keep both `.len()` and `.chars().count() <= 8_192`).
pub const MAX_LOCATION_CHARS: usize = 8_192;

pub const LOCATION_HEADER: &str = "common-header";
pub const LOCATION_FOOTER: &str = "common-footer";
pub const LOCATION_ORDER_CONFIRMED: &str = "order-confirmed";

/// The `common-footer` boot config is a URL pointer, so it stays far below Shoptet's per-location
/// limit; this target is what keeps a publish cheap and the snippet reviewable.
pub const BOOT_TARGET_CHARS: usize = 600;

/// Characters a loader URL may contain, so it can be interpolated into `src="..."` verbatim. The
/// SDK URL is a stable path to a hashed file, so it never needs a query string or a fragment.
const SAFE_URL_CHARS: &str = "-._~:/%";

/// Shoptet's add-on CDN. A live shop may not load our script from anywhere else: add-on JavaScript
/// ships through the Addon Repository, and our own origin stays out of the storefront's critical
/// path (`docs/shoptet-review.md` §3).
pub const SHOPTET_ADDON_CDN_PREFIX: &str = "https://cdn.myshoptet.com/";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateIncludePayload {
    /// Minimal `<style>` block injected into `<head>` reserving exact placement height (CLS 0.00).
    pub head_html: String,
    /// Inline `<script type="application/json" id="sc-setup">` + async `<script src=".../sc.js">`,
    /// or the `#sc-boot` config plus the same optional loader tag.
    pub body_html: String,
}

impl TemplateIncludePayload {
    /// The `{"location","html"}` pairs `POST /api/template-include` carries, in Shoptet's order.
    pub fn snippets(&self) -> Vec<crate::client::TemplateSnippet> {
        [
            (LOCATION_HEADER, &self.head_html),
            (LOCATION_FOOTER, &self.body_html),
        ]
        .into_iter()
        .map(|(location, html)| crate::client::TemplateSnippet {
            location: location.to_string(),
            html: html.clone(),
        })
        .collect()
    }
}

/// Escapes the four sequences that can end a `<script>` element or break a JS parser when the JSON is
/// embedded inline. The replacements are still valid JSON escapes, so the payload parses unchanged.
pub fn escape_json_for_script(json: &str) -> String {
    let mut escaped = String::with_capacity(json.len());
    for character in json.chars() {
        match character {
            '<' => escaped.push_str("\\u003c"),
            '>' => escaped.push_str("\\u003e"),
            '&' => escaped.push_str("\\u0026"),
            '\u{2028}' => escaped.push_str("\\u2028"),
            '\u{2029}' => escaped.push_str("\\u2029"),
            other => escaped.push(other),
        }
    }
    escaped
}

/// Accepts only `https://` loader URLs that cannot break out of a `src="..."` attribute.
pub fn validate_loader_url(loader_url: &str) -> anyhow::Result<()> {
    validate_safe_href(loader_url).context("the sc.js loader URL must be a safe href")?;
    if !loader_url.starts_with("https://") {
        anyhow::bail!("the sc.js loader URL must be https");
    }
    let allowed =
        |character: char| character.is_ascii_alphanumeric() || SAFE_URL_CHARS.contains(character);
    if let Some(offending) = loader_url.chars().find(|character| !allowed(*character)) {
        anyhow::bail!(
            "the sc.js loader URL must not contain {offending:?}: only unreserved URL characters are allowed"
        );
    }
    // `SHOPTET_ALLOW_LOOPBACK` is the documented local/test escape hatch; a live shop must use the
    // Addon Repository, so a typo in the configured loader fails here instead of on every page.
    if !crate::client::loopback_enabled() && !loader_url.starts_with(SHOPTET_ADDON_CDN_PREFIX) {
        anyhow::bail!(
            "a live Shoptet shop must load sc.js from {SHOPTET_ADDON_CDN_PREFIX}, not from {loader_url}"
        );
    }
    Ok(())
}

fn parse_placement<'de, T: Deserialize<'de>>(placement: &'de serde_json::Value) -> Option<T> {
    T::deserialize(placement).ok()
}

#[derive(Debug, Deserialize)]
struct PlacementAnchor {
    #[serde(default)]
    preset: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PlacementView {
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    page_types: Vec<String>,
    #[serde(default)]
    anchor: Option<PlacementAnchor>,
    #[serde(default)]
    collapsed: bool,
}

impl PlacementView {
    fn template(&self) -> Option<&'static str> {
        self.anchor
            .as_ref()
            .and_then(|anchor| anchor.preset.as_deref())
            .and_then(presets::template_from_preset)
    }

    fn page_types(&self) -> Vec<String> {
        let declared: Vec<String> = self
            .page_types
            .iter()
            .map(|page_type| page_type.trim().to_ascii_lowercase())
            .filter(|page_type| !page_type.is_empty())
            .collect();
        if declared.is_empty() {
            SUPPORTED_PAGE_TYPES
                .iter()
                .map(|page_type| (*page_type).to_string())
                .collect()
        } else {
            declared
        }
    }
}

fn resolved_anchors(
    placement: &PlacementView,
    template_name: Option<&str>,
) -> Vec<&'static AnchorRule> {
    let Some(format) = placement
        .format
        .as_deref()
        .map(|format| format.trim().to_ascii_lowercase())
    else {
        return Vec::new();
    };
    if COLLAPSED_FORMATS.contains(&format.as_str()) {
        return Vec::new();
    }
    let template = placement
        .template()
        .or_else(|| template_name.filter(|name| presets::is_supported_template(name)));
    let Some(template) = template else {
        return Vec::new();
    };
    placement
        .page_types()
        .into_iter()
        .filter_map(|page_type| presets::resolve_preset(template, &page_type, &format))
        .collect()
}

fn render_reservations(
    setup: &SetupDocument,
    template_name: Option<&str>,
) -> anyhow::Result<String> {
    let mut rules: Vec<String> = Vec::new();
    for placement in &setup.placements {
        let Some(view) = parse_placement::<PlacementView>(placement) else {
            continue;
        };
        if view.collapsed {
            continue;
        }
        let anchors = resolved_anchors(&view, template_name);
        if anchors.is_empty() {
            continue;
        }
        let desktop = anchors
            .iter()
            .map(|rule| rule.min_height_desktop_px)
            .max()
            .unwrap_or_default();
        let mobile = anchors
            .iter()
            .map(|rule| rule.min_height_mobile_px)
            .max()
            .unwrap_or_default();
        if let Some(id) = view.id {
            rules.push(format!(
                "[data-sc-placement=\"{id}\"]{{display:block;min-height:{mobile}px}}"
            ));
            rules.push(format!(
                "@media (min-width:{DESKTOP_MIN_WIDTH_PX}px){{[data-sc-placement=\"{id}\"]{{min-height:{desktop}px}}}}"
            ));
        }
        for rule in anchors {
            let pseudo = rule.insert_position.css_pseudo_element();
            // Scope placeholder pseudo-elements so they collapse automatically the moment
            // `<sc-placement>` mounts, avoiding double height and layout shift.
            let unmounted_guard = match rule.insert_position {
                presets::InsertPosition::AfterBegin | presets::InsertPosition::BeforeEnd => {
                    ":not(:has(> sc-placement))"
                }
                presets::InsertPosition::AfterEnd => ":not(:has(+ sc-placement))",
                presets::InsertPosition::BeforeBegin => "",
            };
            for selector in rule.selector.split(',') {
                let selector = selector.trim();
                if selector.is_empty() {
                    continue;
                }
                rules.push(format!(
                    "@media (max-width:{}px){{{selector}{unmounted_guard}{pseudo}{{content:\"\";display:block;min-height:{}px}}}}",
                    DESKTOP_MIN_WIDTH_PX - 1,
                    rule.min_height_mobile_px
                ));
                rules.push(format!(
                    "@media (min-width:{DESKTOP_MIN_WIDTH_PX}px){{{selector}{unmounted_guard}{pseudo}{{content:\"\";display:block;min-height:{}px}}}}",
                    rule.min_height_desktop_px
                ));
                if rule.insert_position == presets::InsertPosition::BeforeBegin {
                    rules.push(format!(
                        "sc-placement+{selector}{pseudo}{{display:none;min-height:0}}"
                    ));
                }
            }
        }
    }
    rules.sort_unstable();
    rules.dedup();
    if rules.is_empty() {
        return Ok(String::new());
    }
    let block = format!(
        "<style id=\"{RESERVATION_STYLE_ID}\">\n{}\n</style>",
        rules.join("\n")
    );
    if block.len() > MAX_HEAD_HTML_BYTES {
        anyhow::bail!(
            "the CLS reservation block is {} bytes, above the {MAX_HEAD_HTML_BYTES}-byte budget",
            block.len()
        );
    }
    Ok(block)
}

/// Only an `https://` origin may be baked into a snippet: a plain-http or `javascript:` base would
/// either be blocked as mixed content or become a script-injection vector. A loopback origin is
/// allowed so the scripted publisher tests can point at a local server, exactly like
/// `CloudflarePurger::for_loopback`.
fn validated_cdn_base(cdn_base_url: &str) -> anyhow::Result<&str> {
    let base = cdn_base_url.trim().trim_end_matches('/');
    if crate::client::is_loopback_http(base) {
        return Ok(base);
    }
    validate_safe_href(base).context("the CDN base URL must be a safe https origin")?;
    if !base.starts_with("https://") {
        anyhow::bail!("the CDN base URL must be https");
    }
    Ok(base)
}

/// The compact bootstrap the SDK loads when the full setup does not fit in `/template-include`.
///
/// It carries only the identity and version probe, so the snippet stays tiny and the real setup is
/// fetched from the CDN, which is Shoptet's own recommendation for add-on snippets.
pub fn compact_bootstrap(
    setup: &SetupDocument,
    cdn_base_url: &str,
) -> anyhow::Result<serde_json::Value> {
    let base = validated_cdn_base(cdn_base_url)?;
    Ok(serde_json::json!({
        "schema": setup.schema,
        "shop_id": setup.shop_id,
        "version": setup.version,
        "kill": setup.kill,
        "setup_url": format!("{base}/s/{shop_id}.json", shop_id = setup.shop_id),
        "version_url": format!("{base}/v/{shop_id}.json", shop_id = setup.shop_id),
    }))
}

/// `true` for the three locations Shoptet's OpenAPI documents for `/api/template-include`.
pub fn is_known_location(location: &str) -> bool {
    matches!(
        location,
        LOCATION_HEADER | LOCATION_FOOTER | LOCATION_ORDER_CONFIRMED
    )
}

/// The `< 600`-character `#sc-boot` config: identity, the CDN artifact URLs, the collector and
/// Shoptet's own template placeholders — and nothing about campaigns, creatives or products.
fn boot_config(setup: &SetupDocument, base: &str) -> serde_json::Value {
    let mut config = serde_json::Map::new();
    config.insert("schema".to_string(), serde_json::json!(setup.schema));
    config.insert("shop_id".to_string(), serde_json::json!(setup.shop_id));
    if let Some(tenant_id) = setup.tenant_id {
        config.insert("tenant_id".to_string(), serde_json::json!(tenant_id));
    }
    config.insert("cdn".to_string(), serde_json::json!(base));
    config.insert(
        "setup_url".to_string(),
        serde_json::json!(format!("{base}/s/{shop_id}.json", shop_id = setup.shop_id)),
    );
    config.insert(
        "version_url".to_string(),
        serde_json::json!(format!("{base}/v/{shop_id}.json", shop_id = setup.shop_id)),
    );
    if let Some(collector) = setup
        .collector
        .as_deref()
        .map(str::trim)
        .filter(|collector| !collector.is_empty())
    {
        config.insert("collector".to_string(), serde_json::json!(collector));
    }
    config.insert(
        "shoptet_project".to_string(),
        serde_json::json!("#PROJECT_ID#"),
    );
    config.insert("lang".to_string(), serde_json::json!("#LANGUAGE#"));
    config.insert("template".to_string(), serde_json::json!("#TEMPLATE#"));
    serde_json::Value::Object(config)
}

/// The production Shoptet split (brief `09q`): `common-header` holds only the CLS reservations and
/// `common-footer` holds the compact `#sc-boot` config plus, when `loader_url` is supplied, the
/// async loader tag. `loader_url` is `None` on shops whose Addon Repository already links
/// `scripts.*.min.js`, so the loader is never injected twice.
///
/// Both fragments are validated against [`MAX_LOCATION_CHARS`] before any network call; Shoptet
/// truncates an oversized location, which would silently break a merchant's page.
pub fn render_boot_include(
    setup: &SetupDocument,
    template_name: Option<&str>,
    cdn_base_url: &str,
    loader_url: Option<&str>,
) -> anyhow::Result<TemplateIncludePayload> {
    let base = validated_cdn_base(cdn_base_url)?;
    if let Some(loader_url) = loader_url {
        validate_loader_url(loader_url)?;
    }
    let head_html = if setup.kill {
        String::new()
    } else {
        render_reservations(setup, template_name)?
    };
    let boot = escape_json_for_script(
        &serde_json::to_string(&boot_config(setup, base)).context("serialize the boot config")?,
    );
    let body_html = match loader_url {
        Some(loader_url) => format!(
            "<script type=\"application/json\" id=\"{BOOT_SCRIPT_ID}\">{boot}</script>\n\
             <script async src=\"{loader_url}\"></script>"
        ),
        None => {
            format!("<script type=\"application/json\" id=\"{BOOT_SCRIPT_ID}\">{boot}</script>")
        }
    };
    if body_html.chars().count() > BOOT_TARGET_CHARS {
        tracing::warn!(
            chars = body_html.chars().count(),
            "the #sc-boot config exceeded its {BOOT_TARGET_CHARS}-character target"
        );
    }
    for (location, html) in [(LOCATION_HEADER, &head_html), (LOCATION_FOOTER, &body_html)] {
        if html.chars().count() > MAX_LOCATION_CHARS {
            anyhow::bail!(
                "the {location} snippet is {} characters, above the \
                 {MAX_LOCATION_CHARS}-character /template-include limit",
                html.chars().count()
            );
        }
    }
    Ok(TemplateIncludePayload {
        head_html,
        body_html,
    })
}

fn body_script(json: &str, loader_url: &str) -> String {
    format!(
        "<script type=\"application/json\" id=\"{SETUP_SCRIPT_ID}\">{}</script>\n\
         <script async src=\"{loader_url}\"></script>",
        escape_json_for_script(json)
    )
}

fn cdn_base_from_env() -> Option<String> {
    std::env::var(crate::purge::CDN_BASE_URL_ENV)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Renders the `<head>`/`<body>` fragments of the Shoptet `/template-include` snippet, reading the
/// CDN origin from `CDN_PUBLIC_BASE_URL` for the compact-bootstrap fallback.
pub fn render_template_include(
    setup: &SetupDocument,
    template_name: Option<&str>,
    loader_url: &str,
) -> anyhow::Result<TemplateIncludePayload> {
    render_template_include_with_cdn(
        setup,
        template_name,
        loader_url,
        cdn_base_from_env().as_deref(),
    )
}

/// [`render_template_include`] with an explicit CDN origin, so a publisher can pass the validated
/// `CDN_PUBLIC_BASE_URL` it already holds instead of re-reading the environment.
pub fn render_template_include_with_cdn(
    setup: &SetupDocument,
    template_name: Option<&str>,
    loader_url: &str,
    cdn_base_url: Option<&str>,
) -> anyhow::Result<TemplateIncludePayload> {
    validate_loader_url(loader_url)?;
    let json = serde_json::to_string(setup).context("serialize the setup document")?;
    let mut body_html = body_script(&json, loader_url);
    if body_html.chars().count() > MAX_LOCATION_CHARS {
        // The inline document would be truncated by Shoptet, so ship the bootstrap instead: the SDK
        // then pulls `/s/{shop}.json` from the CDN, which is where the full setup already lives.
        let cdn_base_url = cdn_base_url
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "the inline setup for shop {} is {} characters, above the \
                     {MAX_LOCATION_CHARS}-character /template-include limit, and \
                     {} is unset so a compact bootstrap cannot point at the CDN",
                    setup.shop_id,
                    json.chars().count(),
                    crate::purge::CDN_BASE_URL_ENV
                )
            })?;
        let compact = compact_bootstrap(setup, cdn_base_url)?;
        body_html = body_script(
            &serde_json::to_string(&compact).context("serialize the compact bootstrap")?,
            loader_url,
        );
        tracing::warn!(
            shop_id = setup.shop_id,
            chars = body_html.chars().count(),
            "the inline setup exceeded the /template-include limit; publishing the compact bootstrap"
        );
        if body_html.chars().count() > MAX_LOCATION_CHARS {
            anyhow::bail!(
                "even the compact bootstrap is {} characters, above the \
                 {MAX_LOCATION_CHARS}-character /template-include limit",
                body_html.chars().count()
            );
        }
    }
    let head_html = if setup.kill {
        String::new()
    } else {
        render_reservations(setup, template_name)?
    };
    if head_html.chars().count() > MAX_LOCATION_CHARS {
        anyhow::bail!(
            "the CLS reservation block is {} characters, above the \
             {MAX_LOCATION_CHARS}-character /template-include limit",
            head_html.chars().count()
        );
    }
    Ok(TemplateIncludePayload {
        head_html,
        body_html,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const LOADER: &str = "https://cdn.myshoptet.com/usr/merchant/addons/sc.js";

    fn setup(kill: bool) -> SetupDocument {
        let mut document = SetupDocument::new(41, 12, chrono::Utc::now());
        document.kill = kill;
        document.placements = vec![json!({
            "id": 101,
            "format": "hero_carousel",
            "page_types": ["home"],
            "anchor": { "preset": "shoptet.step.home.top" },
            "collapsed": false,
            "candidates": [],
        })];
        document
    }

    fn boot_json(body_html: &str) -> &str {
        let open = format!("<script type=\"application/json\" id=\"{BOOT_SCRIPT_ID}\">");
        let start = body_html.find(&open).expect("boot script") + open.len();
        let end = body_html[start..]
            .find("</script>")
            .map(|offset| start + offset)
            .expect("script end");
        &body_html[start..end]
    }

    fn rendered_json(body_html: &str) -> serde_json::Value {
        let open = format!("<script type=\"application/json\" id=\"{SETUP_SCRIPT_ID}\">");
        let start = body_html.find(&open).expect("setup script") + open.len();
        let end = body_html[start..]
            .find("</script>")
            .map(|offset| start + offset)
            .expect("script end");
        serde_json::from_str(&body_html[start..end]).expect("the escaped payload stays valid JSON")
    }

    fn boot_setup() -> SetupDocument {
        let mut document = setup(false);
        document.tenant_id = Some(9);
        document.collector = Some("https://collector.merchant.example.eu/v1/e".to_string());
        document
    }

    #[test]
    fn a_large_setup_becomes_a_sub_600_character_boot_config() {
        let mut document = boot_setup();
        for index in 0..12 {
            document.placements.push(json!({
                "id": 300 + index,
                "format": "strip",
                "page_types": ["home"],
                "anchor": { "preset": "shoptet.step.home.top" },
                "collapsed": false,
                "candidates": [{ "title": "x".repeat(1024) }],
            }));
        }
        for index in 0..38 {
            document.placements.push(json!({
                "id": 400 + index,
                "format": "strip",
                "page_types": ["home"],
                "anchor": { "preset": "shoptet.step.home.top" },
                "collapsed": true,
                "candidates": [{ "title": "x".repeat(6144) }],
            }));
        }
        assert!(document.placements.len() >= 50);
        assert!(
            serde_json::to_string(&document).expect("serialize").len() > 200_000,
            "the point of the split is a setup far larger than one location"
        );

        let payload = render_boot_include(
            &document,
            Some("step"),
            "https://cdn.merchant.example.eu",
            Some(LOADER),
        )
        .expect("render the boot include");
        assert!(payload.body_html.chars().count() < BOOT_TARGET_CHARS);
        assert!(payload.head_html.chars().count() <= MAX_LOCATION_CHARS);
        assert!(
            payload
                .body_html
                .contains("\"setup_url\":\"https://cdn.merchant.example.eu/s/41.json\""),
            "{}",
            payload.body_html
        );
        assert!(
            payload
                .body_html
                .contains("\"version_url\":\"https://cdn.merchant.example.eu/v/41.json\""),
            "{}",
            payload.body_html
        );

        let boot = boot_json(&payload.body_html);
        assert!(!boot.contains('<'), "the config carries no markup: {boot}");
        assert!(!boot.contains("</script>"), "{boot}");
        assert!(!boot.contains("candidates"), "{boot}");
        let parsed: serde_json::Value = serde_json::from_str(boot).expect("valid boot JSON");
        assert_eq!(parsed["schema"], 3);
        assert_eq!(parsed["shop_id"], 41);
        assert_eq!(parsed["tenant_id"], 9);
        assert_eq!(parsed["cdn"], "https://cdn.merchant.example.eu");
        assert_eq!(
            parsed["collector"],
            "https://collector.merchant.example.eu/v1/e"
        );
        assert_eq!(parsed["shoptet_project"], "#PROJECT_ID#");
        assert_eq!(parsed["lang"], "#LANGUAGE#");
        assert_eq!(parsed["template"], "#TEMPLATE#");
        assert!(payload
            .body_html
            .contains(&format!("<script async src=\"{LOADER}\">")));
        assert!(payload.head_html.contains("id=\"sc-cls\""));
    }

    #[test]
    fn an_oversized_common_header_is_refused_before_any_push() {
        let mut document = boot_setup();
        for index in 0..40 {
            for format in ["strip", "in_grid_sponsored", "basket_sponsored"] {
                document.placements.push(json!({
                    "id": 500 + index,
                    "format": format,
                    "page_types": ["home", "category", "product", "cart"],
                    "anchor": { "preset": "shoptet.step.home.top" },
                    "collapsed": false,
                }));
            }
        }
        let error = render_boot_include(
            &document,
            Some("step"),
            "https://cdn.merchant.example.eu",
            Some(LOADER),
        )
        .expect_err("a header above the location limit must fail closed");
        assert!(format!("{error}").contains("8192"), "{error}");
    }

    #[test]
    fn a_killed_setup_ships_the_boot_config_and_reserves_no_height() {
        let mut document = boot_setup();
        document.kill = true;
        let payload = render_boot_include(
            &document,
            Some("step"),
            "https://cdn.merchant.example.eu",
            None,
        )
        .expect("render a killed boot include");
        assert_eq!(payload.head_html, "", "a killed shop reserves zero height");
        assert!(payload
            .body_html
            .contains(&format!("id=\"{BOOT_SCRIPT_ID}\"")));
        assert!(
            !payload.body_html.contains("<script async src"),
            "without an Addon Repository loader no script tag is injected"
        );
        let parsed: serde_json::Value =
            serde_json::from_str(boot_json(&payload.body_html)).expect("valid boot JSON");
        assert_eq!(
            parsed["setup_url"],
            "https://cdn.merchant.example.eu/s/41.json"
        );
    }

    #[test]
    fn the_boot_include_rejects_unsafe_origins_and_loaders() {
        let document = boot_setup();
        assert!(render_boot_include(
            &document,
            Some("step"),
            "http://cdn.merchant.example.eu",
            Some(LOADER)
        )
        .is_err());
        assert!(
            render_boot_include(&document, Some("step"), "javascript:alert(1)", Some(LOADER))
                .is_err()
        );
        for loader in [
            "http://cdn.myshoptet.com/sc.js",
            "//cdn.myshoptet.com/sc.js",
            "https://cdn.myshoptet.com/sc.js\" onload=\"alert(1)",
            "https://cdn.myshoptet.com/sc.js?x=1",
            "https://cdn.merchant.example.eu/merchant/sc.js",
            "https://cdn.myshoptet.com.evil.example/sc.js",
        ] {
            assert!(
                render_boot_include(
                    &document,
                    None,
                    "https://cdn.merchant.example.eu",
                    Some(loader)
                )
                .is_err(),
                "{loader:?} must be rejected"
            );
        }
        assert!(render_boot_include(
            &document,
            Some("step"),
            "https://cdn.merchant.example.eu/",
            None
        )
        .is_ok());
    }

    #[test]
    fn the_rendered_snippets_use_shoptets_two_locations() {
        let payload = render_boot_include(
            &boot_setup(),
            Some("step"),
            "https://cdn.merchant.example.eu",
            Some(LOADER),
        )
        .expect("render");
        let snippets = payload.snippets();
        assert_eq!(snippets.len(), 2);
        assert_eq!(snippets[0].location, LOCATION_HEADER);
        assert_eq!(snippets[0].html, payload.head_html);
        assert_eq!(snippets[1].location, LOCATION_FOOTER);
        assert_eq!(snippets[1].html, payload.body_html);
        assert!(is_known_location(LOCATION_ORDER_CONFIRMED));
        assert!(!is_known_location("order-step"));
    }

    #[test]
    fn the_payload_carries_the_inline_setup_and_the_async_loader() {
        let payload = render_template_include(&setup(false), Some("step"), LOADER)
            .expect("render the template include");
        assert!(payload.body_html.contains(&format!(
            "<script type=\"application/json\" id=\"{SETUP_SCRIPT_ID}\">"
        )));
        assert!(payload
            .body_html
            .contains(&format!("<script async src=\"{LOADER}\"></script>")));
        let parsed = rendered_json(&payload.body_html);
        assert_eq!(parsed["version"], 12);
        assert_eq!(parsed["placements"][0]["id"], 101);
        assert!(payload
            .head_html
            .contains(&format!("id=\"{RESERVATION_STYLE_ID}\"")));
        assert!(payload.head_html.contains("[data-sc-placement=\"101\"]"));
        assert!(payload.head_html.contains("min-height:420px"));
        assert!(payload.head_html.contains("min-height:240px"));
        assert!(payload
            .head_html
            .contains("#content .homepage-banner:not(:has(> sc-placement))::before"));
        assert!(payload.head_html.contains("@media (min-width:768px)"));
        assert!(payload.head_html.contains("@media (max-width:767px)"));
    }

    #[test]
    fn a_script_breakout_in_a_product_title_is_escaped() {
        let mut document = setup(false);
        document.placements = vec![json!({
            "id": 7,
            "format": "in_grid_sponsored",
            "page_types": ["product"],
            "anchor": { "preset": "shoptet.pop.product.grid" },
            "collapsed": false,
            "candidates": [{
                "product": { "title": "</script><img src=x onerror=alert(1)>" },
                "title": "</script><img src=x onerror=alert(1)>",
            }],
        })];
        let payload =
            render_template_include(&document, None, LOADER).expect("render the template include");

        let open = format!("<script type=\"application/json\" id=\"{SETUP_SCRIPT_ID}\">");
        let start = payload.body_html.find(&open).expect("setup script") + open.len();
        let end = payload
            .body_html
            .find("</script>")
            .expect("the first script closes right after the JSON");
        let json_block = &payload.body_html[start..end];
        assert!(json_block.contains("\\u003c/script\\u003e"));
        assert!(json_block.contains("\\u003cimg src=x onerror=alert(1)\\u003e"));
        assert!(!json_block.contains("</script>"));
        assert!(!json_block.contains('<'));
        assert!(!json_block.contains('>'));

        let parsed = rendered_json(&payload.body_html);
        assert_eq!(
            parsed["placements"][0]["candidates"][0]["product"]["title"],
            "</script><img src=x onerror=alert(1)>"
        );
    }

    #[test]
    fn line_and_paragraph_separators_are_escaped() {
        assert_eq!(
            escape_json_for_script("\u{2028}\u{2029}<&>"),
            "\\u2028\\u2029\\u003c\\u0026\\u003e"
        );
    }

    #[test]
    fn an_oversized_setup_falls_back_to_the_compact_bootstrap() {
        let mut document = setup(false);
        document.collector = Some("https://collector.merchant.example.eu/v1/e".to_string());
        document.consent = Some(json!({ "mode": "full" }));
        document.sponsored_products = Some(json!({ "items": [] }));
        while serde_json::to_string(&document).expect("serialize").len() < 12_000 {
            document.placements.push(json!({
                "id": 900 + document.placements.len(),
                "format": "strip",
                "page_types": ["home"],
                "anchor": { "preset": "shoptet.step.home.top" },
                "candidates": [{ "title": "x".repeat(256) }],
            }));
        }
        assert!(serde_json::to_string(&document).expect("serialize").len() > 8_192);

        let payload = render_template_include_with_cdn(
            &document,
            Some("step"),
            LOADER,
            Some("https://cdn.merchant.example.eu"),
        )
        .expect("render the compact bootstrap");
        assert!(payload.body_html.chars().count() <= MAX_LOCATION_CHARS);
        assert!(payload.head_html.chars().count() <= MAX_LOCATION_CHARS);
        assert!(
            !payload.body_html.contains("candidates"),
            "the inline setup is gone"
        );

        let parsed = rendered_json(&payload.body_html);
        assert_eq!(parsed["shop_id"], 41);
        assert_eq!(parsed["version"], 12);
        assert_eq!(parsed["kill"], false);
        assert_eq!(
            parsed["setup_url"],
            "https://cdn.merchant.example.eu/s/41.json"
        );
        assert_eq!(
            parsed["version_url"],
            "https://cdn.merchant.example.eu/v/41.json"
        );
        assert!(payload.body_html.contains(LOADER));

        let error = render_template_include_with_cdn(&document, Some("step"), LOADER, None)
            .expect_err("without a CDN origin the snippet cannot fall back to a bootstrap");
        assert!(format!("{error}").contains("CDN_PUBLIC_BASE_URL"));
    }

    #[test]
    fn a_small_setup_still_ships_inline() {
        let payload = render_template_include_with_cdn(
            &setup(false),
            Some("step"),
            LOADER,
            Some("https://cdn.merchant.example.eu"),
        )
        .expect("render");
        assert!(payload.body_html.contains("\"placements\""));
        assert!(!payload.body_html.contains("setup_url"));
    }

    #[test]
    fn the_compact_bootstrap_refuses_an_insecure_cdn_origin() {
        assert!(compact_bootstrap(&setup(false), "http://cdn.merchant.example.eu").is_err());
        assert!(compact_bootstrap(&setup(false), "javascript:alert(1)").is_err());
        assert_eq!(
            compact_bootstrap(&setup(false), "https://cdn.merchant.example.eu/")
                .expect("bootstrap")["setup_url"],
            "https://cdn.merchant.example.eu/s/41.json",
            "a trailing slash never doubles"
        );
    }

    #[test]
    fn a_killed_setup_reserves_no_height_but_still_ships_the_kill_flag() {
        let payload =
            render_template_include(&setup(true), Some("step"), LOADER).expect("render killed");
        assert_eq!(payload.head_html, "");
        assert!(payload.body_html.contains("\"kill\":true"));
        assert!(payload.body_html.contains(LOADER));
    }

    #[test]
    fn a_non_https_loader_is_rejected() {
        assert!(
            render_template_include(&setup(false), Some("step"), "http://cdn.example/sc.js")
                .is_err()
        );
        for loader in [
            "javascript:alert(1)",
            "//cdn.example/sc.js",
            "",
            "/sc.js",
            "https://cdn.example/sc.js\" onload=\"alert(1)",
            "https://cdn.example/sc.js?x=1&y=2",
            "https://cdn.example/sc.js#frag",
            "https://cdn.example/sc js.js",
        ] {
            assert!(
                render_template_include(&setup(false), None, loader).is_err(),
                "{loader:?} must be rejected"
            );
        }
        assert!(validate_loader_url(LOADER).is_ok());
    }

    #[test]
    fn collapsed_placements_and_unknown_templates_reserve_nothing() {
        let mut document = setup(false);
        document.placements = vec![json!({
            "id": 9,
            "format": "honeypot",
            "page_types": ["home"],
            "anchor": { "preset": "shoptet.step.home.top" },
            "collapsed": false,
        })];
        assert_eq!(
            render_template_include(&document, Some("step"), LOADER)
                .expect("render")
                .head_html,
            ""
        );

        let mut document = setup(false);
        document.placements[0]["collapsed"] = json!(true);
        assert_eq!(
            render_template_include(&document, Some("step"), LOADER)
                .expect("render")
                .head_html,
            ""
        );

        let mut document = setup(false);
        document.placements = vec![json!({
            "id": 9,
            "format": "hero_carousel",
            "page_types": ["home"],
            "anchor": { "preset": "shoptet.enterprise.home.top" },
        })];
        assert_eq!(
            render_template_include(&document, None, LOADER)
                .expect("render")
                .head_html,
            ""
        );

        let mut document = setup(false);
        document.placements[0]["page_types"] = json!(["checkout", "payment"]);
        assert_eq!(
            render_template_include(&document, Some("step"), LOADER)
                .expect("render")
                .head_html,
            ""
        );
    }

    #[test]
    fn reservations_are_deterministic_regardless_of_placement_order() {
        let mut document = setup(false);
        let mut second = document.placements[0].clone();
        second["id"] = json!(202);
        second["format"] = json!("strip");
        document.placements.push(second);

        let first = render_template_include(&document, Some("step"), LOADER)
            .expect("render")
            .head_html;
        document.placements.reverse();
        let reversed = render_template_include(&document, Some("step"), LOADER)
            .expect("render")
            .head_html;
        assert_eq!(first, reversed);
    }
}
