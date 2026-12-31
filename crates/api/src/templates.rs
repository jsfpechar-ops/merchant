//! Askama template structs. Every template escapes interpolations by default, so merchant and
//! sponsor text can never become markup.

use askama::Template;

#[derive(Debug, Clone)]
pub struct Nav {
    pub tenant_id: i64,
    pub role: String,
    pub kill_switch: bool,
    pub active: String,
    pub embed_url: String,
}

#[derive(Debug, Clone)]
pub struct ShopOption {
    pub id: i64,
    pub label: String,
    pub selected: bool,
}

#[derive(Debug, Clone)]
pub struct LineItemOption {
    pub id: i64,
    pub label: String,
}

#[derive(Debug, Clone)]
pub struct Kpi {
    pub label: String,
    pub value: String,
}

#[derive(Debug, Clone)]
pub struct FieldSpec {
    pub label: String,
    pub value: String,
}

/// One labelled traffic-quality bucket with its event count.
#[derive(Debug, Clone)]
pub struct LabelRow {
    pub label: String,
    pub events: String,
}

/// One stored allow-list entry; `entry_hash` is a keyed digest, never an address.
#[derive(Debug, Clone)]
pub struct AllowlistRow {
    pub id: String,
    pub entry_kind: String,
    pub entry_hash: String,
    pub label: String,
    pub created_by: String,
}

/// One invoice in the list.
#[derive(Debug, Clone)]
pub struct InvoiceRow {
    pub id: String,
    pub number: String,
    pub sponsor_id: String,
    pub period: String,
    pub subtotal: String,
    pub credits: String,
    pub total: String,
    pub issued_at: String,
}

/// One invoice line on the printable view.
#[derive(Debug, Clone)]
pub struct InvoiceLineRow {
    pub line_kind: String,
    pub reference_id: String,
    pub description: String,
    pub amount: String,
}

#[derive(Template)]
#[template(path = "invoices.html")]
pub struct InvoicesTemplate {
    pub nav: Nav,
    pub shop_options: Vec<ShopOption>,
    pub shop_id: String,
    pub can_generate: bool,
    pub invoices: Vec<InvoiceRow>,
    pub error: String,
}

#[derive(Template)]
#[template(path = "invoice.html")]
pub struct InvoiceTemplate {
    pub nav: Nav,
    pub invoice_id: String,
    pub invoice_number: String,
    pub sponsor_id: String,
    pub period_start: String,
    pub period_end: String,
    pub subtotal: String,
    pub credits: String,
    pub total: String,
    pub currency: String,
    pub issued_at: String,
    pub lines: Vec<InvoiceLineRow>,
}

#[derive(Template)]
#[template(path = "traffic_quality.html")]
pub struct TrafficQualityTemplate {
    pub nav: Nav,
    pub shop_options: Vec<ShopOption>,
    pub days: String,
    pub total_events: String,
    pub valid_events: String,
    pub givt_events: String,
    pub sivt_events: String,
    pub suspect_events: String,
    pub stale_events: String,
    pub total_clicks: String,
    pub confirmed_clicks: String,
    pub confirmed_share: String,
    pub datacenter_share: String,
    pub honeypot_hits: String,
    pub stale_share: String,
    pub labelled_events: String,
    pub sivt_complete: bool,
    pub ivt_breakdown: Vec<LabelRow>,
    pub sivt_breakdown: Vec<LabelRow>,
    pub allowlist: Vec<AllowlistRow>,
    pub error: String,
}

#[derive(Template)]
#[template(path = "login.html")]
pub struct LoginTemplate {
    pub error: String,
    pub dev_bypass: bool,
    pub app_env: String,
}

/// One-button confirmation between the emailed link and the session. Rendering it never consumes
/// the token, so a mailbox scanner that pre-fetches `GET /auth/magic` cannot burn the link.
#[derive(Template)]
#[template(path = "magic_confirm.html")]
pub struct MagicConfirmTemplate {
    pub token: String,
}

#[derive(Template)]
#[template(path = "wizard.html")]
pub struct WizardTemplate {
    pub nav: Nav,
}

#[derive(Template)]
#[template(path = "report.html")]
pub struct ReportTemplate {
    pub nav: Nav,
    pub report_slug: String,
    pub title: String,
    pub from: String,
    pub to: String,
    pub exclude_ivt: bool,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub kpis: Vec<Kpi>,
    pub error: String,
}

/// One transition a merchant may trigger from the campaigns table. `event` is the exact string
/// `parse_campaign_event` accepts, so the button and the handler can never drift apart.
#[derive(Debug, Clone)]
pub struct CampaignTransition {
    pub event: String,
    pub label: String,
}

/// One campaign row with its allowed actions. `can_write` follows the session role, so a read-only
/// viewer sees the same table without any mutation form.
#[derive(Debug, Clone)]
pub struct CampaignTableRow {
    pub id: i64,
    pub shop_id: i64,
    pub name: String,
    pub kind: String,
    pub pricing_model: String,
    pub budget: String,
    pub state: String,
    pub can_write: bool,
    pub transitions: Vec<CampaignTransition>,
}

#[derive(Template)]
#[template(path = "campaigns.html")]
pub struct CampaignsTemplate {
    pub nav: Nav,
    pub rows: Vec<CampaignTableRow>,
    pub shops: Vec<ShopOption>,
    pub sponsors: Vec<SponsorOption>,
    pub can_write: bool,
    pub error: String,
}

#[derive(Template)]
#[template(path = "shops.html")]
pub struct ShopsTemplate {
    pub nav: Nav,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub shops: Vec<ShopOption>,
    pub error: String,
}

#[derive(Debug, Clone)]
pub struct EmbedPlacement {
    pub id: i64,
    pub format: String,
    pub page_types: String,
    pub slot_name: String,
    pub aspect: String,
    pub html_snippet: String,
    pub shortcode: String,
}

#[derive(Template)]
#[template(path = "embed.html")]
pub struct EmbedTemplate {
    pub nav: Nav,
    pub shop_id: i64,
    pub cdn_base: String,
    pub collector_url: String,
    pub setup_url: String,
    pub version_url: String,
    pub setup_curl_snippet: String,
    pub script_snippet: String,
    pub orders_url: String,
    pub php_order_snippet: String,
    pub picker_url: String,
    pub placements: Vec<EmbedPlacement>,
}

#[derive(Template)]
#[template(path = "placements.html")]
pub struct PlacementsTemplate {
    pub nav: Nav,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub shops: Vec<ShopOption>,
    pub shop_id: i64,
    pub formats: Vec<String>,
    pub error: String,
}

#[derive(Template)]
#[template(path = "publishes.html")]
pub struct PublishesTemplate {
    pub nav: Nav,
    pub rows: Vec<PublishTableRow>,
    pub shops: Vec<ShopOption>,
    pub selected_shop: String,
    pub error: String,
}

/// One publish row. `can_rollback` is only ever true for a `live` publish of a writable session,
/// because the state machine refuses a rollback from any other state.
#[derive(Debug, Clone)]
pub struct PublishTableRow {
    pub id: i64,
    pub version: i64,
    pub state: String,
    pub state_version: i64,
    pub can_rollback: bool,
}

#[derive(Template)]
#[template(path = "line_items.html")]
pub struct LineItemsTemplate {
    pub nav: Nav,
    pub campaign_id: i64,
    pub placements: Vec<LineItemOption>,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub error: String,
}

#[derive(Template)]
#[template(path = "audit.html")]
pub struct AuditTemplate {
    pub nav: Nav,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

#[derive(Template)]
#[template(path = "banner_builder.html")]
pub struct BannerBuilderTemplate {
    pub nav: Nav,
    pub error: String,
    pub line_items: Vec<LineItemOption>,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub uploaded_preview: String,
    pub uploaded_alt: String,
    pub uploaded_hash: String,
    pub uploaded_desktop: String,
    pub uploaded_tablet: String,
    pub uploaded_mobile: String,
}

/// One field-level validation or upload message. `field` is the form control's `name`, so the
/// summary links to the control and the template can say which input needs attention.
#[derive(Debug, Clone)]
pub struct FieldError {
    pub field: String,
    pub message: String,
}

/// One `<option>` of a first-banner select: a placement format or an existing placement.
#[derive(Debug, Clone)]
pub struct PlacementOption {
    pub value: String,
    pub label: String,
    pub selected: bool,
}

/// One sponsor of the selected shop. `selected` is only ever set from a sponsor the form posted.
#[derive(Debug, Clone)]
pub struct SponsorChoice {
    pub value: String,
    pub label: String,
    pub selected: bool,
}

#[derive(Template)]
#[template(path = "first_banner.html")]
pub struct FirstBannerTemplate {
    pub nav: Nav,
    pub has_shop: bool,
    pub shop_options: Vec<ShopOption>,
    pub shop_id: String,
    pub draft_key: String,
    pub saved: bool,
    pub status: String,
    pub has_draft: bool,
    pub publish_notice: String,
    pub publish_refused: bool,
    pub publish_ready: bool,
    pub publish_missing: Vec<String>,
    pub campaign_state: String,
    pub creative_state: String,
    pub publish_status: String,
    pub publish_label: String,
    pub publish_button_label: String,
    pub can_publish: bool,
    pub can_pause: bool,
    pub can_rollback: bool,
    pub preview_url: String,
    pub errors: Vec<FieldError>,
    pub presets: Vec<PlacementOption>,
    pub placements: Vec<PlacementOption>,
    pub sponsors: Vec<SponsorChoice>,
    pub advanced_override: bool,
    pub focal_x: String,
    pub focal_y: String,
    pub sponsor_name: String,
    pub campaign_name: String,
    pub flight_start_local: String,
    pub flight_end_local: String,
    pub time_zone: String,
    pub currency: String,
    pub confirmed_window: String,
    pub cpm_display: String,
    pub budget_display: String,
    pub href: String,
    pub alt_text: String,
    pub has_preview: bool,
    pub desktop_url: String,
    pub tablet_url: String,
    pub mobile_url: String,
    pub can_write: bool,
}

#[derive(Debug, Clone)]
pub struct MetricOption {
    pub id: String,
    pub label: String,
    pub format: String,
}

#[derive(Debug, Clone)]
pub struct BuilderSavedReport {
    pub id: i64,
    pub name: String,
    pub shop_id: String,
    pub created_by: String,
    pub created_at: String,
}

#[derive(Debug, Clone)]
pub struct SavedReportOption {
    pub id: i64,
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct BuilderSchedule {
    pub id: i64,
    pub saved_report_id: i64,
    pub cadence: String,
    pub format: String,
    pub destination_kind: String,
    pub next_run_at: String,
    pub last_run_at: String,
    pub active: bool,
}

#[derive(Debug, Clone)]
pub struct BuilderApiKey {
    pub id: i64,
    pub name: String,
    pub key_prefix: String,
    pub revoked: bool,
    pub last_used_at: String,
}

#[derive(Template)]
#[template(path = "report_builder.html")]
pub struct ReportBuilderTemplate {
    pub nav: Nav,
    pub shops: Vec<ShopOption>,
    pub metrics: Vec<MetricOption>,
    pub dimensions: Vec<MetricOption>,
    pub saved: Vec<BuilderSavedReport>,
    pub saved_options: Vec<SavedReportOption>,
    pub schedules: Vec<BuilderSchedule>,
    pub api_keys: Vec<BuilderApiKey>,
    pub from: String,
    pub to: String,
    pub error: String,
    pub new_api_key: String,
}

#[derive(Debug, Clone)]
pub struct SponsorOption {
    pub id: i64,
    pub label: String,
}

#[derive(Debug, Clone)]
pub struct SponsorShareLinkRow {
    pub id: i64,
    pub sponsor_name: String,
    pub campaign_id: Option<String>,
    pub from: String,
    pub to: String,
    pub expires_at: String,
    pub state: String,
    pub created_by: String,
}

#[derive(Template)]
#[template(path = "sponsor_portal.html")]
pub struct SponsorPortalTemplate {
    pub nav: Nav,
    pub sponsors: Vec<SponsorOption>,
    pub links: Vec<SponsorShareLinkRow>,
    pub read_only: bool,
    pub today: String,
    pub default_from: String,
    pub error: String,
}

#[derive(Template)]
#[template(path = "sponsor_share.html")]
pub struct SponsorShareTemplate {
    pub nav: Nav,
    pub sponsor_id: i64,
    pub campaign_id: Option<String>,
    pub from: String,
    pub to: String,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub reasons: Vec<(String, String)>,
    pub token: String,
}

#[derive(Template)]
#[template(path = "billing.html")]
pub struct BillingTemplate {
    pub nav: Nav,
    pub platform_note: String,
    pub stripe_notice: String,
    pub notice: String,
    pub has_subscription: bool,
    pub provider: String,
    pub plan_code: String,
    pub status: String,
    pub current_period_end: String,
    pub standalone_web_embed: bool,
    pub stripe_configured: bool,
    pub can_manage: bool,
}
