//! Request form payloads. Every tenant-scoped value arrives as a plain string and is parsed
//! with explicit errors: nothing is trusted, and no `tenant_id` field exists anywhere.

use serde::Deserialize;

fn trimmed(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|value| !value.is_empty())
}

/// HTML checkboxes and selects send strings, so flags are parsed defensively.
pub fn parse_flag(raw: Option<&str>) -> bool {
    matches!(
        trimmed(raw).map(str::to_ascii_lowercase).as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

pub fn parse_required_i64(raw: Option<&str>, field: &str) -> Result<i64, String> {
    match trimmed(raw) {
        Some(value) => value
            .parse::<i64>()
            .map_err(|_| format!("{field} must be an integer")),
        None => Err(format!("{field} is required")),
    }
}

pub fn parse_optional_u64(raw: Option<&str>, field: &str) -> Result<Option<u64>, String> {
    match trimmed(raw) {
        Some(value) => value
            .parse::<u64>()
            .map(Some)
            .map_err(|_| format!("{field} must be a whole number")),
        None => Ok(None),
    }
}

pub fn parse_optional_i64(raw: Option<&str>, field: &str) -> Result<Option<i64>, String> {
    match trimmed(raw) {
        Some(value) => value
            .parse::<i64>()
            .map(Some)
            .map_err(|_| format!("{field} must be an integer")),
        None => Ok(None),
    }
}

pub fn parse_currency(raw: Option<&str>) -> Result<String, String> {
    let value = trimmed(raw).unwrap_or("CZK").to_ascii_uppercase();
    if value.len() == 3 && value.chars().all(|ch| ch.is_ascii_uppercase()) {
        Ok(value)
    } else {
        Err("currency must be a 3-letter ISO-4217 code".to_string())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ShopForm {
    #[serde(default)]
    pub platform: Option<String>,
    #[serde(default)]
    pub external_id: Option<String>,
    #[serde(default)]
    pub time_zone: Option<String>,
    #[serde(default)]
    pub currency: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ShopIdForm {
    #[serde(default)]
    pub shop_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PlacementForm {
    #[serde(default)]
    pub shop_id: Option<String>,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub page_types: Option<String>,
    #[serde(default)]
    pub preset: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CampaignForm {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub shop_id: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub pricing_model: Option<String>,
    #[serde(default)]
    pub budget_minor: Option<String>,
    #[serde(default)]
    pub unit_rate_minor: Option<String>,
    #[serde(default)]
    pub currency: Option<String>,
    #[serde(default)]
    pub overall_goal: Option<String>,
    #[serde(default)]
    pub daily_goal: Option<String>,
    #[serde(default)]
    pub paced: Option<String>,
    #[serde(default)]
    pub advertiser_name: Option<String>,
    #[serde(default)]
    pub payer_name: Option<String>,
    #[serde(default)]
    pub href: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TransitionForm {
    #[serde(default)]
    pub event: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LineItemForm {
    #[serde(default)]
    pub campaign_id: Option<String>,
    #[serde(default)]
    pub placement_id: Option<String>,
    #[serde(default)]
    pub tier: Option<String>,
    #[serde(default)]
    pub weight: Option<String>,
    #[serde(default)]
    pub country: Option<String>,
    #[serde(default)]
    pub page_type: Option<String>,
    #[serde(default)]
    pub uses_visitor_data: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreativeQuery {
    #[serde(default)]
    pub line_item_id: Option<String>,
    #[serde(default)]
    pub uploaded: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PublishQuery {
    #[serde(default)]
    pub shop_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReportParams {
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub to: Option<String>,
    #[serde(default)]
    pub exclude_ivt: Option<String>,
    #[serde(default)]
    pub shop_id: Option<String>,
    #[serde(default)]
    pub format: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MagicLinkForm {
    #[serde(default)]
    pub email: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MagicLinkQuery {
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub sent: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_accept_the_shapes_an_html_form_sends() {
        assert!(parse_flag(Some("true")));
        assert!(parse_flag(Some(" on ")));
        assert!(parse_flag(Some("1")));
        assert!(!parse_flag(Some("false")));
        assert!(!parse_flag(None));
    }

    #[test]
    fn optional_numbers_treat_blank_as_absent() {
        assert_eq!(parse_optional_u64(Some(""), "goal"), Ok(None));
        assert_eq!(parse_optional_u64(Some(" 25 "), "goal"), Ok(Some(25)));
        assert!(parse_optional_u64(Some("abc"), "goal").is_err());
    }

    #[test]
    fn currency_is_normalized_and_bounded() {
        assert_eq!(parse_currency(Some("czk")), Ok("CZK".to_string()));
        assert_eq!(parse_currency(None), Ok("CZK".to_string()));
        assert!(parse_currency(Some("cz")).is_err());
        assert!(parse_currency(Some("EURO")).is_err());
    }
}

/// A custom report request from the builder or the Reporting API. No field is ever treated as SQL.
#[derive(Debug, Clone, Deserialize)]
pub struct RunReportBody {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub shop_id: Option<i64>,
    #[serde(default)]
    pub metrics: Vec<String>,
    #[serde(default)]
    pub dimensions: Vec<String>,
    #[serde(default)]
    pub filters: Vec<sc_analytics::compiler::ReportFilter>,
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub to: Option<String>,
    #[serde(default)]
    pub time_zone: Option<String>,
    #[serde(default)]
    pub exclude_ivt: Option<bool>,
    #[serde(default)]
    pub limit: Option<u32>,
    #[serde(default)]
    pub comparison: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SaveReportForm {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub shop_id: Option<String>,
    #[serde(default)]
    pub metrics: Option<String>,
    #[serde(default)]
    pub dimensions: Option<String>,
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub to: Option<String>,
    #[serde(default)]
    pub time_zone: Option<String>,
    #[serde(default)]
    pub exclude_ivt: Option<String>,
    #[serde(default)]
    pub comparison: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ScheduleReportForm {
    #[serde(default)]
    pub saved_report_id: Option<String>,
    #[serde(default)]
    pub cadence: Option<String>,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub destination_kind: Option<String>,
    #[serde(default)]
    pub destination_email: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreateApiKeyForm {
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreateShareLinkForm {
    #[serde(default)]
    pub campaign_id: Option<String>,
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub to: Option<String>,
    #[serde(default)]
    pub expires_in_days: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AdvisorAskForm {
    #[serde(default)]
    pub shop_id: Option<String>,
    #[serde(default)]
    pub question: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AutonomyConfigForm {
    #[serde(default)]
    pub shop_id: Option<String>,
    #[serde(default)]
    pub autonomy_level: Option<String>,
    #[serde(default)]
    pub max_daily_medium_changes: Option<String>,
    #[serde(default)]
    pub monthly_ai_budget_minor: Option<String>,
    #[serde(default)]
    pub currency: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ExecutionIdForm {
    #[serde(default)]
    pub shop_id: Option<String>,
}
