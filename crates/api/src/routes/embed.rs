//! Copy-paste snippet builders for the tenant-scoped Install & Embed dashboard.

use crate::templates::EmbedPlacement;
use anyhow::Context;
use sc_core::setup::aspect_for_format;
use sc_db::repos::placements::PlacementRow;
use sc_db::repos::shops::{ShopDomainRow, ShopRow};
use serde_json::{json, Value};

pub fn footer_snippet(shop_id: i64, cdn_base: &str, collector_url: &str) -> anyhow::Result<String> {
    let setup_url = format!("{cdn_base}/s/{shop_id}.json");
    let version_url = format!("{cdn_base}/v/{shop_id}.json");
    let boot = json!({
        "schema": 3,
        "shop_id": shop_id,
        "cdn": cdn_base,
        "setup_url": setup_url,
        "version_url": version_url,
        "collector": collector_url,
    });
    let boot = serde_json::to_string(&boot).context("serialize the embed boot config")?;
    Ok(format!(
        "<script type=\"application/json\" id=\"sc-boot\">{}</script>\n<script async src=\"{cdn_base}/sc.js\"></script>",
        escape_json_for_script(&boot)
    ))
}

fn escape_json_for_script(json: &str) -> String {
    let mut escaped = String::with_capacity(json.len());
    for character in json.chars() {
        match character {
            '<' => escaped.push_str("\\u003C"),
            '>' => escaped.push_str("\\u003E"),
            '&' => escaped.push_str("\\u0026"),
            '\'' => escaped.push_str("\\u0027"),
            '\u{2028}' => escaped.push_str("\\u2028"),
            '\u{2029}' => escaped.push_str("\\u2029"),
            other => escaped.push(other),
        }
    }
    escaped
}

pub fn placement_snippet(row: &PlacementRow) -> EmbedPlacement {
    let preset = row
        .anchor
        .get("preset")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let slot_name = preset.map_or_else(|| row.id.to_string(), str::to_string);
    let anchor_attribute = match preset {
        Some(_) => format!("data-sc-preset=\"{slot_name}\""),
        None => format!("data-sc-placement=\"{}\"", row.id),
    };
    let aspect_value = aspect_for_format(&row.format);
    let aspect = aspect_value
        .get("d")
        .and_then(Value::as_str)
        .unwrap_or("16:9");
    let aspect_ratio = aspect.split_once(':').map_or_else(
        || aspect.to_string(),
        |(width, height)| format!("{width} / {height}"),
    );

    EmbedPlacement {
        id: row.id,
        format: row.format.clone(),
        page_types: match &row.page_types {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        },
        slot_name: slot_name.clone(),
        aspect: aspect.to_string(),
        html_snippet: format!(
            "<div {anchor_attribute} style=\"aspect-ratio:{aspect_ratio};width:100%\"></div>"
        ),
        shortcode: format!("[sc_banner slot=\"{slot_name}\" aspect=\"{aspect}\"]"),
    }
}

pub fn picker_url(shop: &ShopRow, domains: &[ShopDomainRow]) -> String {
    let candidate = domains
        .first()
        .map(|row| row.domain.as_str())
        .unwrap_or(&shop.external_id);
    picker_url_for_domain(candidate).unwrap_or_default()
}

fn picker_url_for_domain(candidate: &str) -> Option<String> {
    let candidate = candidate.trim();
    if candidate.is_empty() {
        return None;
    }
    let parsed = if candidate.contains("://") {
        reqwest::Url::parse(candidate).ok()?
    } else {
        reqwest::Url::parse(&format!("https://{candidate}")).ok()?
    };
    parsed.host_str()?;
    let mut url = parsed;
    url.set_scheme("https").ok()?;
    url.set_path("/");
    url.set_query(Some("sc_picker=1"));
    url.set_fragment(None);
    Some(url.to_string())
}

pub fn php_order_snippet(orders_url: &str, shop_id: i64, currency: &str) -> String {
    format!(
        "$body = json_encode([\n\
    \x20   'shop_id' => {shop_id},\n\
    \x20   'external_id' => $orderId,\n\
    \x20   'revenue_minor' => $revenueMinor,\n\
    \x20   'currency' => '{currency}',\n\
    \x20   'items' => array_map(\n\
    \x20       static fn ($sku) => ['product_id' => $sku],\n\
    \x20       $skuIds\n\
    \x20   ),\n\
    \x20 ], JSON_UNESCAPED_SLASHES | JSON_THROW_ON_ERROR);\n\
    $signature = hash_hmac('sha256', $body, $secret);\n\
    $ch = curl_init('{orders_url}');\n\
    curl_setopt_array($ch, [\n\
    \x20   CURLOPT_POST => true,\n\
    \x20   CURLOPT_HTTPHEADER => [\n\
    \x20       'Content-Type: application/json',\n\
    \x20       'X-SC-Signature: ' . $signature,\n\
    \x20   ],\n\
    \x20   CURLOPT_POSTFIELDS => $body,\n\
    \x20   CURLOPT_RETURNTRANSFER => true,\n\
    \x20 ]);\n\
    $response = curl_exec($ch);"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::templates::{EmbedTemplate, Nav};
    use askama::Template;

    fn placement_row(id: i64, format: &str, anchor: Value) -> PlacementRow {
        PlacementRow {
            id,
            tenant_id: 9,
            shop_id: 41,
            format: format.to_string(),
            page_types: json!(["home"]),
            anchor,
            rules: json!({}),
            active: true,
        }
    }

    fn shop() -> ShopRow {
        ShopRow {
            id: 41,
            tenant_id: 9,
            platform: "web_embed".to_string(),
            external_id: "fallback.example.cz".to_string(),
            time_zone: "Europe/Prague".to_string(),
            currency: "CZK".to_string(),
            kill_switch: false,
        }
    }

    fn template(placements: Vec<EmbedPlacement>) -> EmbedTemplate {
        let cdn_base = "https://cdn.example.cz";
        let setup_url = format!("{cdn_base}/s/41.json");
        let orders_url = "https://api.example.cz/v1/orders";
        EmbedTemplate {
            nav: Nav {
                tenant_id: 9,
                role: "owner".to_string(),
                kill_switch: false,
                active: "embed".to_string(),
                embed_url: "/dashboard/shops/41/embed".to_string(),
            },
            shop_id: 41,
            cdn_base: cdn_base.to_string(),
            collector_url: "https://collector.example.cz/v1/e".to_string(),
            setup_url: setup_url.clone(),
            version_url: format!("{cdn_base}/v/41.json"),
            setup_curl_snippet: format!("curl --fail --silent --show-error '{setup_url}'"),
            script_snippet: footer_snippet(41, cdn_base, "https://collector.example.cz/v1/e")
                .expect("footer snippet"),
            orders_url: orders_url.to_string(),
            php_order_snippet: php_order_snippet(orders_url, 41, "CZK"),
            picker_url: "https://shop.example.cz/?sc_picker=1".to_string(),
            placements,
        }
    }

    #[test]
    fn the_footer_contains_the_real_boot_urls_and_loader() {
        let snippet = footer_snippet(
            41,
            "https://cdn.example.cz",
            "https://collector.example.cz/v1/e",
        )
        .expect("footer snippet");

        assert!(snippet.starts_with("<script type=\"application/json\" id=\"sc-boot\">"));
        assert!(snippet.contains("\"shop_id\":41"));
        assert!(snippet.contains("\"setup_url\":\"https://cdn.example.cz/s/41.json\""));
        assert!(snippet.contains("\"version_url\":\"https://cdn.example.cz/v/41.json\""));
        assert!(snippet.contains("\"collector\":\"https://collector.example.cz/v1/e\""));
        assert!(snippet.ends_with("<script async src=\"https://cdn.example.cz/sc.js\"></script>"));
        assert_eq!(
            escape_json_for_script("<>&'\u{2028}\u{2029}"),
            "\\u003C\\u003E\\u0026\\u0027\\u2028\\u2029"
        );
    }

    #[test]
    fn placement_snippets_use_presets_and_shared_desktop_aspects() {
        let placement = placement_snippet(&placement_row(
            7,
            "strip",
            json!({ "preset": "banner-long" }),
        ));

        assert_eq!(placement.slot_name, "banner-long");
        assert_eq!(placement.aspect, "8:1");
        assert_eq!(
            placement.html_snippet,
            "<div data-sc-preset=\"banner-long\" style=\"aspect-ratio:8 / 1;width:100%\"></div>"
        );
        assert_eq!(
            placement.shortcode,
            "[sc_banner slot=\"banner-long\" aspect=\"8:1\"]"
        );
    }

    #[test]
    fn a_missing_preset_falls_back_to_the_numeric_placement_id() {
        let placement = placement_snippet(&placement_row(8, "hero_carousel", json!({})));

        assert_eq!(placement.slot_name, "8");
        assert_eq!(
            placement.html_snippet,
            "<div data-sc-placement=\"8\" style=\"aspect-ratio:21 / 9;width:100%\"></div>"
        );
        assert_eq!(
            placement.shortcode,
            "[sc_banner slot=\"8\" aspect=\"21:9\"]"
        );
    }

    #[test]
    fn the_picker_uses_the_registered_domain_and_https() {
        let domains = vec![ShopDomainRow {
            domain: "shop.example.cz".to_string(),
        }];
        assert_eq!(
            picker_url(&shop(), &domains),
            "https://shop.example.cz/?sc_picker=1"
        );
        assert_eq!(
            picker_url(&shop(), &[]),
            "https://fallback.example.cz/?sc_picker=1"
        );
    }

    #[test]
    fn the_php_example_signs_the_exact_body_without_customer_fields() {
        let snippet = php_order_snippet("https://api.example.cz/v1/orders", 41, "CZK");

        assert!(snippet.contains("'shop_id' => 41"));
        assert!(snippet.contains("hash_hmac('sha256', $body, $secret)"));
        assert!(snippet.contains("curl_init('https://api.example.cz/v1/orders')"));
        assert!(snippet.contains("'X-SC-Signature: ' . $signature"));
        assert!(!snippet.contains("customer"));
    }

    #[test]
    fn the_template_renders_exact_snippets_and_escapes_hostile_slot_names() {
        let normal = placement_snippet(&placement_row(
            7,
            "strip",
            json!({ "preset": "banner-long" }),
        ));
        let hostile = placement_snippet(&placement_row(
            8,
            "hero_carousel",
            json!({ "preset": "banner\"><script>alert(1)</script>&" }),
        ));
        let html = template(vec![normal, hostile])
            .render()
            .expect("render embed page");

        assert!(html.contains("GET https://cdn.example.cz/s/41.json"));
        assert!(html.contains("GET https://cdn.example.cz/v/41.json"));
        assert!(html.contains(
            "&#60;div data-sc-preset=&#34;banner-long&#34; style=&#34;aspect-ratio:8 / 1;width:100%&#34;&#62;&#60;/div&#62;"
        ));
        assert!(html.contains("[sc_banner slot=&#34;banner-long&#34; aspect=&#34;8:1&#34;]"));
        assert!(html.contains("https://shop.example.cz/?sc_picker=1"));
        assert!(html.contains("navigator.clipboard.writeText"));
        assert!(!html.contains("<script>alert(1)</script>"));
        assert!(html.contains("&#60;script&#62;alert(1)&#60;/script&#62;"));
        assert!(!include_str!("../../templates/embed.html").contains("|safe"));
    }
}
