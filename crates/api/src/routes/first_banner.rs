//! Guided first paid banner (Brief 13d1).
//!
//! One resumable draft turns a banner image, a destination, a sponsor and a fixed-CPM flight into the
//! placement, campaign, line item and creative rows that the publish step (Brief 13d2) reads later.
//! Money is parsed as integer minor units, never as floats.

use crate::actions::DashboardAction;
use crate::auth::AuthContext;
use crate::forms::parse_flag;
use crate::routes::creatives::{store_simple_variants, StoredVariants};
use crate::routes::dashboard::PLACEMENT_FORMATS;
use crate::routes::{nav, record_audit, require_merchant, require_write, shop_options, shops_for};
use crate::templates::{FieldError, FirstBannerTemplate, PlacementOption, SponsorChoice};
use crate::{render_with_status, ApiError, ApiResult, AppState};
use axum::extract::{Multipart, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use chrono::{DateTime, NaiveDateTime, Utc};
use sc_core::ad_rules::validate_safe_href;
use sc_db::repos::first_banner_drafts::{
    self, DraftRejected, FirstBannerDraftRow, SaveFirstBannerDraftInput,
};
use sc_db::repos::placements::{self, PlacementRow};
use sc_db::repos::shops::ShopRow;
use sc_db::repos::sponsors::{self, SponsorRow};
use serde::Deserialize;
use serde_json::{json, Value};

pub const DEFAULT_DRAFT_KEY: &str = "first-banner";
const DEFAULT_PRESET: &str = "hero_carousel";
const DEFAULT_FOCAL: f32 = 0.5;
const DRAFT_KEY_LIMIT: usize = 64;
const NAME_LIMIT: usize = 200;
const ALT_TEXT_LIMIT: usize = 300;
const HREF_LIMIT: usize = 2048;
const LOCAL_FLIGHT_FORMATS: [&str; 2] = ["%Y-%m-%dT%H:%M", "%Y-%m-%dT%H:%M:%S"];
const IMAGE_REQUIRED: &str = "Choose a banner image (PNG, JPEG or WebP) to finish this banner.";
const FOCAL_NEEDS_UPLOAD: &str =
    "A new focal point applies only to a re-uploaded image. Upload the image again to change its crop.";
const ADVANCED_REQUIRED: &str =
    "Tick \"Advanced placement and crop options\" to use a non-default placement, a custom placement or a focal point.";

/// ISO-4217 currencies with no minor unit: `JPY 500` is five hundred yen, never `5.00`.
const ZERO_DECIMAL_CURRENCIES: [&str; 16] = [
    "BIF", "CLP", "DJF", "GNF", "ISK", "JPY", "KMF", "KRW", "PYG", "RWF", "UGX", "VND", "VUV",
    "XAF", "XOF", "XPF",
];

#[derive(Debug, Deserialize)]
pub struct FirstBannerQuery {
    #[serde(default)]
    pub shop_id: Option<String>,
    #[serde(default)]
    pub draft_key: Option<String>,
    #[serde(default)]
    pub saved: Option<String>,
}

/// Number of minor-unit decimal places the currency uses: `2` for `CZK 250.00`, `0` for `JPY 500`.
pub fn currency_minor_scale(currency: &str) -> u32 {
    let code = currency.trim().to_ascii_uppercase();
    if ZERO_DECIMAL_CURRENCIES.contains(&code.as_str()) {
        0
    } else {
        2
    }
}

/// Parses a merchant-typed amount into integer minor units with checked arithmetic only. Digits
/// and one `.` or `,` separator are accepted; signs, spaces, extra separators and more fractional
/// digits than the currency allows are refused, so no rounding can silently change a price.
pub fn parse_positive_money_minor(raw: &str, currency: &str) -> Result<i64, String> {
    let text = raw.trim();
    if text.is_empty() {
        return Err("Enter an amount.".to_string());
    }
    if text.starts_with(['-', '+']) {
        return Err("Enter a positive amount.".to_string());
    }
    let scale = currency_minor_scale(currency);
    let mut digits: i64 = 0;
    let mut integer_digits = 0usize;
    let mut fraction_digits: u32 = 0;
    let mut seen_separator = false;
    for character in text.chars() {
        match character {
            '0'..='9' => {
                let digit = i64::from(u32::from(character) - u32::from('0'));
                if seen_separator {
                    fraction_digits += 1;
                    if fraction_digits > scale {
                        return Err(format!(
                            "Use at most {scale} decimal places for {}.",
                            currency.trim().to_ascii_uppercase()
                        ));
                    }
                } else {
                    integer_digits += 1;
                }
                digits = digits
                    .checked_mul(10)
                    .and_then(|value| value.checked_add(digit))
                    .ok_or_else(|| "Amount is too large.".to_string())?;
            }
            '.' | ',' => {
                if seen_separator {
                    return Err("Use a single decimal separator.".to_string());
                }
                seen_separator = true;
            }
            _ => {
                return Err("Use digits and one decimal separator, for example 250.00.".to_string())
            }
        }
    }
    if integer_digits == 0 {
        return Err("Enter an amount such as 250.00.".to_string());
    }
    if seen_separator && fraction_digits == 0 {
        return Err("Enter the digits after the decimal separator.".to_string());
    }
    let multiplier = 10_i64
        .checked_pow(scale - fraction_digits)
        .ok_or_else(|| "Amount is too large.".to_string())?;
    let minor = digits
        .checked_mul(multiplier)
        .ok_or_else(|| "Amount is too large.".to_string())?;
    if minor <= 0 {
        return Err("Enter an amount greater than zero.".to_string());
    }
    Ok(minor)
}

/// Formats stored minor units back into the value a merchant types: `25000` CZK becomes `250.00`.
pub fn format_minor_display(minor: i64, currency: &str) -> String {
    let scale = currency_minor_scale(currency);
    let sign = if minor < 0 { "-" } else { "" };
    let magnitude = minor.unsigned_abs();
    if scale == 0 {
        return format!("{sign}{magnitude}");
    }
    let divisor = 10_u64.pow(scale);
    format!(
        "{sign}{}.{:0width$}",
        magnitude / divisor,
        magnitude % divisor,
        width = scale as usize
    )
}

fn parse_local_flight(raw: &str) -> Option<NaiveDateTime> {
    let value = raw.trim();
    LOCAL_FLIGHT_FORMATS
        .iter()
        .find_map(|format| NaiveDateTime::parse_from_str(value, format).ok())
}

fn parse_focal(raw: &str) -> Result<f32, String> {
    let value = raw.trim();
    if value.is_empty() {
        return Ok(DEFAULT_FOCAL);
    }
    value
        .parse::<f32>()
        .ok()
        .filter(|focal| focal.is_finite() && (0.0..=1.0).contains(focal))
        .ok_or_else(|| "Use a number between 0 and 1.".to_string())
}

fn normalize_draft_key(raw: &str) -> Result<String, String> {
    let value = raw.trim();
    let value = if value.is_empty() {
        DEFAULT_DRAFT_KEY
    } else {
        value
    };
    let valid = value.len() <= DRAFT_KEY_LIMIT
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
    if valid {
        Ok(value.to_string())
    } else {
        Err(
            "Draft key may use letters, digits, '-' and '_' only (up to 64 characters)."
                .to_string(),
        )
    }
}

fn field_error(field: &str, message: impl Into<String>) -> FieldError {
    FieldError {
        field: field.to_string(),
        message: message.into(),
    }
}

fn is_guided(placement: &PlacementRow) -> bool {
    placement.anchor.get("guided").and_then(Value::as_bool) == Some(true)
}

fn owned_shop(shops: &[ShopRow], shop_id: i64) -> ApiResult<&ShopRow> {
    shops.iter().find(|row| row.id == shop_id).ok_or_else(|| {
        ApiError::new(
            StatusCode::FORBIDDEN,
            "this shop is not available to this account",
        )
    })
}

/// The raw values of the form. The same struct carries a posted submission and the values a saved
/// draft prefills, so a re-rendered page shows exactly what the merchant typed.
#[derive(Debug, Clone, Default)]
struct FirstBannerForm {
    shop_id: String,
    draft_key: String,
    campaign_name: String,
    sponsor_id: String,
    sponsor_name: String,
    placement_preset: String,
    placement_id: String,
    advanced_override: bool,
    focal_x: String,
    focal_y: String,
    flight_start_local: String,
    flight_end_local: String,
    cpm_display: String,
    budget_display: String,
    href: String,
    alt_text: String,
}

impl FirstBannerForm {
    fn blank(shop: Option<&ShopRow>, draft_key: &str) -> Self {
        Self {
            shop_id: shop.map(|row| row.id.to_string()).unwrap_or_default(),
            draft_key: draft_key.to_string(),
            placement_preset: DEFAULT_PRESET.to_string(),
            focal_x: DEFAULT_FOCAL.to_string(),
            focal_y: DEFAULT_FOCAL.to_string(),
            ..Self::default()
        }
    }

    /// A saved draft prefills everything, except the placement and sponsor dropdowns. The draft's own
    /// guided placement and sponsor are created by this flow, so they are reached through the preset
    /// and the sponsor name, and never appear as a "custom" choice that would need the advanced opt-in.
    fn from_draft(row: &FirstBannerDraftRow, placements: &[PlacementRow]) -> Self {
        let custom_placement = row.placement_id.filter(|id| {
            placements
                .iter()
                .any(|placement| placement.id == *id && !is_guided(placement))
        });
        Self {
            shop_id: row.shop_id.to_string(),
            draft_key: row.draft_key.clone(),
            campaign_name: row.campaign_name.clone(),
            sponsor_id: String::new(),
            sponsor_name: row.sponsor_name.clone(),
            placement_preset: row.placement_preset.clone(),
            placement_id: custom_placement
                .map(|id| id.to_string())
                .unwrap_or_default(),
            advanced_override: row.advanced_override,
            focal_x: row.focal_x.to_string(),
            focal_y: row.focal_y.to_string(),
            flight_start_local: row.flight_start_local.clone(),
            flight_end_local: row.flight_end_local.clone(),
            cpm_display: row
                .cpm_minor
                .map(|minor| format_minor_display(minor, &row.currency))
                .unwrap_or_default(),
            budget_display: row
                .budget_minor
                .map(|minor| format_minor_display(minor, &row.currency))
                .unwrap_or_default(),
            href: row.href.clone(),
            alt_text: row.alt_text.clone(),
        }
    }

    fn set(&mut self, name: &str, value: String) {
        match name {
            "shop_id" => self.shop_id = value,
            "draft_key" => self.draft_key = value,
            "campaign_name" => self.campaign_name = value,
            "sponsor_id" => self.sponsor_id = value,
            "sponsor_name" => self.sponsor_name = value,
            "placement_preset" => self.placement_preset = value,
            "placement_id" => self.placement_id = value,
            "advanced_override" => self.advanced_override = parse_flag(Some(&value)),
            "focal_x" => self.focal_x = value,
            "focal_y" => self.focal_y = value,
            "flight_start_local" => self.flight_start_local = value,
            "flight_end_local" => self.flight_end_local = value,
            "cpm_display" => self.cpm_display = value,
            "budget_display" => self.budget_display = value,
            "href" => self.href = value,
            "alt_text" => self.alt_text = value,
            _ => {}
        }
    }
}

/// Everything the page shows that comes from the database for the selected shop.
#[derive(Debug, Default)]
struct PageData {
    placements: Vec<PlacementRow>,
    sponsors: Vec<SponsorRow>,
    draft: Option<FirstBannerDraftRow>,
}

async fn load_page_data(
    state: &AppState,
    ctx: &AuthContext,
    shop: Option<&ShopRow>,
    draft_key: &str,
) -> ApiResult<PageData> {
    let Some(shop) = shop else {
        return Ok(PageData::default());
    };
    let placements = placements::list_placements(&state.pool, ctx.tenant_id)
        .await
        .map_err(|error| ApiError::internal("list placements", error))?
        .into_iter()
        .filter(|row| row.shop_id == shop.id && row.active)
        .collect();
    let sponsors = sponsors::list_sponsors(&state.pool, ctx.tenant_id)
        .await
        .map_err(|error| ApiError::internal("list sponsors", error))?
        .into_iter()
        .filter(|row| row.shop_id == shop.id)
        .collect();
    let draft =
        first_banner_drafts::get_first_banner_draft(&state.pool, ctx.tenant_id, shop.id, draft_key)
            .await
            .map_err(|error| ApiError::internal("load first banner draft", error))?;
    Ok(PageData {
        placements,
        sponsors,
        draft,
    })
}

struct FormView<'a> {
    ctx: &'a AuthContext,
    shops: &'a [ShopRow],
    shop: Option<&'a ShopRow>,
    data: &'a PageData,
    form: &'a FirstBannerForm,
    errors: Vec<FieldError>,
    saved: bool,
}

fn render_form(view: FormView<'_>, status: StatusCode) -> ApiResult<Response> {
    let shop = view.shop;
    let draft = view.data.draft.as_ref();
    let time_zone = shop.map(|row| row.time_zone.clone()).unwrap_or_default();
    let currency = shop
        .map(|row| row.currency.clone())
        .unwrap_or_else(|| "CZK".to_string());
    let confirmed_window = match draft.map(|row| (row.starts_at, row.ends_at)) {
        Some((Some(starts_at), Some(ends_at))) => confirmed_window(starts_at, ends_at, &time_zone),
        _ => String::new(),
    };

    render_with_status(
        status,
        FirstBannerTemplate {
            nav: nav(view.ctx, view.shops, "first-banner"),
            has_shop: shop.is_some(),
            shop_options: shop_options(view.shops, shop.map(|row| row.id)),
            shop_id: view.form.shop_id.clone(),
            draft_key: view.form.draft_key.clone(),
            saved: view.saved,
            status: draft.map(|row| row.status.clone()).unwrap_or_default(),
            errors: view.errors,
            presets: preset_options(&view.form.placement_preset),
            placements: placement_options(view.data, view.form.placement_id.trim()),
            sponsors: sponsor_choices(view.data, view.form.sponsor_id.trim()),
            advanced_override: view.form.advanced_override,
            focal_x: view.form.focal_x.clone(),
            focal_y: view.form.focal_y.clone(),
            sponsor_name: view.form.sponsor_name.clone(),
            campaign_name: view.form.campaign_name.clone(),
            flight_start_local: view.form.flight_start_local.clone(),
            flight_end_local: view.form.flight_end_local.clone(),
            time_zone,
            currency,
            confirmed_window,
            cpm_display: view.form.cpm_display.clone(),
            budget_display: view.form.budget_display.clone(),
            href: view.form.href.clone(),
            alt_text: view.form.alt_text.clone(),
            has_preview: draft.is_some_and(|row| !row.desktop_url.is_empty()),
            desktop_url: draft.map(|row| row.desktop_url.clone()).unwrap_or_default(),
            tablet_url: draft.map(|row| row.tablet_url.clone()).unwrap_or_default(),
            mobile_url: draft.map(|row| row.mobile_url.clone()).unwrap_or_default(),
            can_write: view.ctx.can_write(),
        },
    )
}

fn confirmed_window(starts_at: DateTime<Utc>, ends_at: DateTime<Utc>, time_zone: &str) -> String {
    format!(
        "{} to {} UTC (entered in {time_zone} time)",
        starts_at.format("%Y-%m-%d %H:%M"),
        ends_at.format("%Y-%m-%d %H:%M")
    )
}

fn preset_options(selected: &str) -> Vec<PlacementOption> {
    PLACEMENT_FORMATS
        .iter()
        .map(|format| PlacementOption {
            value: (*format).to_string(),
            label: format.replace('_', " "),
            selected: *format == selected,
        })
        .collect()
}

fn placement_options(data: &PageData, selected: &str) -> Vec<PlacementOption> {
    data.placements
        .iter()
        .filter(|row| !is_guided(row))
        .map(|row| {
            let value = row.id.to_string();
            PlacementOption {
                label: format!("#{} {}", row.id, row.format.replace('_', " ")),
                selected: value == selected,
                value,
            }
        })
        .collect()
}

fn sponsor_choices(data: &PageData, selected: &str) -> Vec<SponsorChoice> {
    data.sponsors
        .iter()
        .map(|row| {
            let value = row.id.to_string();
            SponsorChoice {
                label: row.name.clone(),
                selected: value == selected,
                value,
            }
        })
        .collect()
}

pub async fn page(
    State(state): State<AppState>,
    ctx: AuthContext,
    Query(query): Query<FirstBannerQuery>,
) -> ApiResult<Response> {
    require_merchant(&ctx)?;
    let shops = shops_for(&state, ctx.tenant_id).await?;
    let draft_key = normalize_draft_key(query.draft_key.as_deref().unwrap_or_default())
        .map_err(ApiError::bad_request)?;
    let shop = match query
        .shop_id
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
    {
        Some(raw) => {
            let shop_id = raw
                .parse::<i64>()
                .map_err(|_| ApiError::bad_request("shop_id must be an integer"))?;
            Some(owned_shop(&shops, shop_id)?)
        }
        None => shops.first(),
    };
    let data = load_page_data(&state, &ctx, shop, &draft_key).await?;
    let form = match (shop, data.draft.as_ref()) {
        (Some(_), Some(row)) => FirstBannerForm::from_draft(row, &data.placements),
        _ => FirstBannerForm::blank(shop, &draft_key),
    };
    render_form(
        FormView {
            ctx: &ctx,
            shops: &shops,
            shop,
            data: &data,
            form: &form,
            errors: Vec::new(),
            saved: query.saved.as_deref() == Some("1"),
        },
        StatusCode::OK,
    )
}

/// The validated, parsed submission. Every amount and instant is already in its final type.
struct ValidatedForm {
    draft_key: String,
    placement_preset: String,
    placement_id: Option<i64>,
    sponsor_id: Option<i64>,
    sponsor_name: String,
    campaign_name: String,
    flight_start: NaiveDateTime,
    flight_end: NaiveDateTime,
    cpm_minor: i64,
    budget_minor: i64,
    href: String,
    alt_text: String,
    focal_x: f32,
    focal_y: f32,
    advanced_override: bool,
}

/// Records a field error and returns the fallback so validation can keep checking the other fields.
fn take<T>(errors: &mut Vec<FieldError>, field: &str, result: Result<T, String>, fallback: T) -> T {
    match result {
        Ok(value) => value,
        Err(message) => {
            errors.push(field_error(field, message));
            fallback
        }
    }
}

fn validate_fields(
    form: &FirstBannerForm,
    shop: &ShopRow,
    data: &PageData,
) -> Result<ValidatedForm, Vec<FieldError>> {
    let mut errors = Vec::new();

    let draft_key = take(
        &mut errors,
        "draft_key",
        normalize_draft_key(&form.draft_key),
        DEFAULT_DRAFT_KEY.to_string(),
    );

    let preset = match form.placement_preset.trim() {
        "" => DEFAULT_PRESET,
        value => value,
    };
    let placement_preset = if PLACEMENT_FORMATS.contains(&preset) {
        preset.to_string()
    } else {
        errors.push(field_error(
            "placement_preset",
            "Choose a placement format from the list.",
        ));
        DEFAULT_PRESET.to_string()
    };

    let placement_id = match form.placement_id.trim() {
        "" => None,
        raw => match raw.parse::<i64>() {
            Ok(id)
                if data
                    .placements
                    .iter()
                    .any(|row| row.id == id && !is_guided(row)) =>
            {
                Some(id)
            }
            _ => {
                errors.push(field_error(
                    "placement_id",
                    "Choose a placement from this shop.",
                ));
                None
            }
        },
    };

    let focal_x = take(
        &mut errors,
        "focal_x",
        parse_focal(&form.focal_x),
        DEFAULT_FOCAL,
    );
    let focal_y = take(
        &mut errors,
        "focal_y",
        parse_focal(&form.focal_y),
        DEFAULT_FOCAL,
    );

    let advanced_used = placement_preset != DEFAULT_PRESET
        || placement_id.is_some()
        || focal_x != DEFAULT_FOCAL
        || focal_y != DEFAULT_FOCAL;
    if advanced_used && !form.advanced_override {
        errors.push(field_error("advanced_override", ADVANCED_REQUIRED));
    }

    let (sponsor_id, sponsor_name) = match form.sponsor_id.trim() {
        "" => {
            let name = form.sponsor_name.trim();
            if name.is_empty() {
                errors.push(field_error(
                    "sponsor_name",
                    "Choose an existing sponsor or enter a new sponsor name.",
                ));
            } else if name.chars().count() > NAME_LIMIT {
                errors.push(field_error(
                    "sponsor_name",
                    "The sponsor name is too long (200 characters at most).",
                ));
            }
            (None, name.to_string())
        }
        raw => match raw
            .parse::<i64>()
            .ok()
            .and_then(|id| data.sponsors.iter().find(|row| row.id == id))
        {
            Some(sponsor)
                if sponsor.advertiser_name.trim().is_empty()
                    || sponsor.payer_name.trim().is_empty() =>
            {
                errors.push(field_error(
                    "sponsor_id",
                    "The selected sponsor needs a saved advertiser and payer before it can pay for a banner.",
                ));
                (None, String::new())
            }
            Some(sponsor) => (Some(sponsor.id), sponsor.name.clone()),
            None => {
                errors.push(field_error(
                    "sponsor_id",
                    "Choose a sponsor from this shop.",
                ));
                (None, String::new())
            }
        },
    };

    let campaign_name = form.campaign_name.trim().to_string();
    if campaign_name.is_empty() {
        errors.push(field_error("campaign_name", "Enter a campaign name."));
    } else if campaign_name.chars().count() > NAME_LIMIT {
        errors.push(field_error(
            "campaign_name",
            "The campaign name is too long (200 characters at most).",
        ));
    }

    let flight_start = parse_local_flight(&form.flight_start_local);
    let flight_end = parse_local_flight(&form.flight_end_local);
    if flight_start.is_none() {
        errors.push(field_error(
            "flight_start_local",
            "Enter the start as a date and time, YYYY-MM-DDTHH:MM.",
        ));
    }
    if flight_end.is_none() {
        errors.push(field_error(
            "flight_end_local",
            "Enter the end as a date and time, YYYY-MM-DDTHH:MM.",
        ));
    }
    if let (Some(start), Some(end)) = (flight_start, flight_end) {
        if end <= start {
            errors.push(field_error(
                "flight_end_local",
                "The flight must end after it starts.",
            ));
        }
    }

    let cpm_minor = take(
        &mut errors,
        "cpm_display",
        parse_positive_money_minor(&form.cpm_display, &shop.currency).map(Some),
        None,
    );
    let budget_minor = take(
        &mut errors,
        "budget_display",
        parse_positive_money_minor(&form.budget_display, &shop.currency).map(Some),
        None,
    );

    let href = form.href.trim().to_string();
    if href.is_empty() {
        errors.push(field_error("href", "Enter the destination link."));
    } else if href.len() > HREF_LIMIT
        || !href.starts_with("https://")
        || validate_safe_href(&href).is_err()
    {
        errors.push(field_error(
            "href",
            "Use an https:// destination. javascript:, http: and protocol-relative links are refused.",
        ));
    }

    let alt_text = form.alt_text.trim().to_string();
    if alt_text.is_empty() {
        errors.push(field_error(
            "alt_text",
            "Alt text is required for accessibility.",
        ));
    } else if alt_text.chars().count() > ALT_TEXT_LIMIT {
        errors.push(field_error(
            "alt_text",
            "The alt text is too long (300 characters at most).",
        ));
    }

    if !errors.is_empty() {
        return Err(errors);
    }
    match (flight_start, flight_end, cpm_minor, budget_minor) {
        (Some(flight_start), Some(flight_end), Some(cpm_minor), Some(budget_minor)) => {
            Ok(ValidatedForm {
                draft_key,
                placement_preset,
                placement_id,
                sponsor_id,
                sponsor_name,
                campaign_name,
                flight_start,
                flight_end,
                cpm_minor,
                budget_minor,
                href,
                alt_text,
                focal_x,
                focal_y,
                advanced_override: form.advanced_override,
            })
        }
        _ => Err(vec![field_error("form", "Check the highlighted fields.")]),
    }
}

/// The three stored variant URLs plus the content hash that identifies the desktop crop.
#[derive(Debug, Clone, Default)]
struct ImageSlots {
    desktop_url: String,
    tablet_url: String,
    mobile_url: String,
    content_hash: String,
}

impl ImageSlots {
    fn of(row: &FirstBannerDraftRow) -> Self {
        Self {
            desktop_url: row.desktop_url.clone(),
            tablet_url: row.tablet_url.clone(),
            mobile_url: row.mobile_url.clone(),
            content_hash: row.content_hash.clone(),
        }
    }
}

impl From<&StoredVariants> for ImageSlots {
    fn from(stored: &StoredVariants) -> Self {
        Self {
            desktop_url: stored.desktop.url.clone(),
            tablet_url: stored.tablet.url.clone(),
            mobile_url: stored.mobile.url.clone(),
            content_hash: stored.desktop.hash.clone(),
        }
    }
}

fn image_message(error: &ApiError) -> String {
    if error.status == StatusCode::INTERNAL_SERVER_ERROR {
        "The banner image could not be stored. Try the upload again.".to_string()
    } else {
        error.message.clone()
    }
}

/// Re-renders the form with the merchant's values intact and the given field errors.
fn invalid_submission(
    ctx: &AuthContext,
    shops: &[ShopRow],
    shop: Option<&ShopRow>,
    data: PageData,
    form: &FirstBannerForm,
    errors: Vec<FieldError>,
) -> ApiResult<Response> {
    render_form(
        FormView {
            ctx,
            shops,
            shop,
            data: &data,
            form,
            errors,
            saved: false,
        },
        StatusCode::UNPROCESSABLE_ENTITY,
    )
}

pub async fn save(
    State(state): State<AppState>,
    ctx: AuthContext,
    mut multipart: Multipart,
) -> ApiResult<Response> {
    require_merchant(&ctx)?;
    require_write(&ctx)?;

    let mut form = FirstBannerForm::default();
    let mut image: Option<Vec<u8>> = None;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|error| ApiError::bad_request(format!("invalid upload: {error}")))?
    {
        let name = field.name().unwrap_or_default().to_string();
        if name == "image" {
            let bytes = field
                .bytes()
                .await
                .map_err(|error| ApiError::bad_request(format!("invalid file: {error}")))?;
            image = Some(bytes.to_vec());
        } else {
            let text = field
                .text()
                .await
                .map_err(|error| ApiError::bad_request(format!("invalid field: {error}")))?;
            form.set(&name, text);
        }
    }

    let shops = shops_for(&state, ctx.tenant_id).await?;
    let Ok(shop_id) = form.shop_id.trim().parse::<i64>() else {
        return invalid_submission(
            &ctx,
            &shops,
            None,
            PageData::default(),
            &form,
            vec![field_error("shop_id", "Choose a shop.")],
        );
    };
    let shop = owned_shop(&shops, shop_id)?;

    let lookup_key =
        normalize_draft_key(&form.draft_key).unwrap_or_else(|_| DEFAULT_DRAFT_KEY.to_string());
    let data = load_page_data(&state, &ctx, Some(shop), &lookup_key).await?;

    let parsed = match validate_fields(&form, shop, &data) {
        Ok(parsed) => parsed,
        Err(errors) => return invalid_submission(&ctx, &shops, Some(shop), data, &form, errors),
    };

    let (starts_at, ends_at) = match first_banner_drafts::resolve_local_flight_utc(
        &state.pool,
        ctx.tenant_id,
        &shop.time_zone,
        parsed.flight_start,
        parsed.flight_end,
    )
    .await
    {
        Ok(window) => window,
        Err(error) => match error.downcast_ref::<DraftRejected>().cloned() {
            Some(rejected) => {
                return invalid_submission(
                    &ctx,
                    &shops,
                    Some(shop),
                    data,
                    &form,
                    vec![field_error(rejected.field, rejected.message)],
                )
            }
            None => return Err(ApiError::internal("resolve flight window", error)),
        },
    };

    crate::actions::gate(
        &state,
        &ctx,
        DashboardAction::UploadCreative,
        Some(shop.id),
        json!({
            "shop_id": shop.id,
            "draft_key": parsed.draft_key,
            "href": parsed.href,
        }),
    )
    .await?;

    let posted_focal = (parsed.focal_x, parsed.focal_y);
    let previous = data
        .draft
        .as_ref()
        .filter(|row| !row.desktop_url.is_empty());
    let (slots, focal, image_error) = match image.filter(|bytes| !bytes.is_empty()) {
        Some(bytes) => {
            let focal_x_text = parsed.focal_x.to_string();
            let focal_y_text = parsed.focal_y.to_string();
            let stored = store_simple_variants(
                &state.media_dir(),
                state.store.as_ref(),
                Some(bytes),
                Some(focal_x_text.as_str()),
                Some(focal_y_text.as_str()),
            )
            .await;
            match stored {
                Ok(stored) => {
                    let focal = stored.focal.unwrap_or(posted_focal);
                    (Some(ImageSlots::from(&stored)), focal, None)
                }
                Err(error) => {
                    let message = image_message(&error);
                    match previous {
                        Some(row) => (
                            Some(ImageSlots::of(row)),
                            (row.focal_x, row.focal_y),
                            Some(message),
                        ),
                        None => (None, posted_focal, Some(message)),
                    }
                }
            }
        }
        None => match previous {
            Some(row) if posted_focal == (row.focal_x, row.focal_y) => {
                (Some(ImageSlots::of(row)), posted_focal, None)
            }
            Some(row) => (
                Some(ImageSlots::of(row)),
                (row.focal_x, row.focal_y),
                Some(FOCAL_NEEDS_UPLOAD.to_string()),
            ),
            None => (None, posted_focal, Some(IMAGE_REQUIRED.to_string())),
        },
    };
    let ready_to_publish = image_error.is_none() && slots.is_some();
    let slots = slots.unwrap_or_default();

    let input = SaveFirstBannerDraftInput {
        shop_id: shop.id,
        draft_key: parsed.draft_key.clone(),
        placement_preset: parsed.placement_preset,
        existing_placement_id: parsed.placement_id,
        existing_sponsor_id: parsed.sponsor_id,
        sponsor_name: parsed.sponsor_name,
        campaign_name: parsed.campaign_name,
        flight_start_local: form.flight_start_local.trim().to_string(),
        flight_end_local: form.flight_end_local.trim().to_string(),
        starts_at: Some(starts_at),
        ends_at: Some(ends_at),
        cpm_minor: Some(parsed.cpm_minor),
        budget_minor: Some(parsed.budget_minor),
        currency: shop.currency.clone(),
        href: parsed.href,
        alt_text: parsed.alt_text,
        focal_x: focal.0,
        focal_y: focal.1,
        advanced_override: parsed.advanced_override,
        desktop_url: slots.desktop_url,
        tablet_url: slots.tablet_url,
        mobile_url: slots.mobile_url,
        content_hash: slots.content_hash,
        ready_to_publish,
    };

    let saved = match first_banner_drafts::save_first_banner_draft(
        &state.pool,
        ctx.tenant_id,
        &input,
    )
    .await
    {
        Ok(row) => row,
        Err(error) => match error.downcast_ref::<DraftRejected>().cloned() {
            Some(rejected) => {
                return invalid_submission(
                    &ctx,
                    &shops,
                    Some(shop),
                    data,
                    &form,
                    vec![field_error(rejected.field, rejected.message)],
                )
            }
            None => return Err(ApiError::internal("save first banner draft", error)),
        },
    };

    record_audit(
        &state,
        &ctx,
        Some(shop.id),
        "first_banner.draft_saved",
        &json!({
            "draft_id": saved.id,
            "draft_key": saved.draft_key,
            "status": saved.status,
            "placement_id": saved.placement_id,
            "sponsor_id": saved.sponsor_id,
            "campaign_id": saved.campaign_id,
            "line_item_id": saved.line_item_id,
            "creative_id": saved.creative_id,
        }),
    )
    .await?;

    if ready_to_publish {
        return Ok(Redirect::to(&format!(
            "/first-banner?shop_id={}&draft_key={}&saved=1",
            shop.id, saved.draft_key
        ))
        .into_response());
    }

    let errors = image_error
        .map(|message| vec![field_error("image", message)])
        .unwrap_or_default();
    invalid_submission(
        &ctx,
        &shops,
        Some(shop),
        PageData {
            draft: Some(saved),
            ..data
        },
        &form,
        errors,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn money_parses_exact_minor_units_for_each_currency_scale() {
        assert_eq!(parse_positive_money_minor("250.00", "CZK"), Ok(25_000));
        assert_eq!(parse_positive_money_minor("250,50", "EUR"), Ok(25_050));
        assert_eq!(parse_positive_money_minor("1000", "CZK"), Ok(100_000));
        assert_eq!(parse_positive_money_minor(" 500 ", "JPY"), Ok(500));
        assert_eq!(parse_positive_money_minor("0.5", "USD"), Ok(50));
    }

    #[test]
    fn money_refuses_zero_negative_fractions_and_garbage() {
        for raw in [
            "0", "0.00", "-10", "+5", "10.123", "abc", "", "1 000", "1.2.3", "5.", ".",
        ] {
            assert!(
                parse_positive_money_minor(raw, "CZK").is_err(),
                "{raw:?} must not parse as a CZK amount"
            );
        }
        assert_eq!(parse_positive_money_minor("10.5", "CZK"), Ok(1_050));
        for raw in ["0", "-10", "abc", ""] {
            assert!(
                parse_positive_money_minor(raw, "JPY").is_err(),
                "{raw:?} must not parse as a JPY amount"
            );
        }
        assert!(parse_positive_money_minor("10.5", "JPY").is_err());
    }

    #[test]
    fn money_refuses_overflow_instead_of_wrapping() {
        assert!(parse_positive_money_minor("99999999999999999999", "CZK").is_err());
        assert!(parse_positive_money_minor("92233720368547758.08", "CZK").is_err());
    }

    #[test]
    fn money_display_round_trips_the_stored_minor_units() {
        assert_eq!(format_minor_display(25_000, "CZK"), "250.00");
        assert_eq!(format_minor_display(500, "JPY"), "500");
        assert_eq!(format_minor_display(5, "EUR"), "0.05");
        assert_eq!(format_minor_display(-250, "CZK"), "-2.50");
        for raw in ["250.00", "1000", "0.05"] {
            let minor = parse_positive_money_minor(raw, "CZK").expect("valid amount");
            assert_eq!(
                parse_positive_money_minor(&format_minor_display(minor, "CZK"), "CZK"),
                Ok(minor)
            );
        }
    }

    #[test]
    fn local_flight_accepts_datetime_local_values_only() {
        assert!(parse_local_flight("2027-03-01T00:00").is_some());
        assert!(parse_local_flight(" 2027-03-01T09:30:00 ").is_some());
        assert!(parse_local_flight("2027-02-30T00:00").is_none());
        assert!(parse_local_flight("01.03.2027").is_none());
        assert!(parse_local_flight("").is_none());
    }

    #[test]
    fn focal_points_stay_inside_the_unit_square() {
        assert_eq!(parse_focal(""), Ok(DEFAULT_FOCAL));
        assert_eq!(parse_focal("0.25"), Ok(0.25));
        assert!(parse_focal("1.5").is_err());
        assert!(parse_focal("-0.1").is_err());
        assert!(parse_focal("NaN").is_err());
    }

    #[test]
    fn draft_keys_are_short_and_url_safe() {
        assert_eq!(normalize_draft_key("  "), Ok(DEFAULT_DRAFT_KEY.to_string()));
        assert_eq!(
            normalize_draft_key("spring-2027_a"),
            Ok("spring-2027_a".to_string())
        );
        assert!(normalize_draft_key("a&b").is_err());
        assert!(normalize_draft_key(&"a".repeat(65)).is_err());
    }

    #[test]
    fn currency_scale_follows_iso_4217_minor_units() {
        assert_eq!(currency_minor_scale("JPY"), 0);
        assert_eq!(currency_minor_scale("krw"), 0);
        assert_eq!(currency_minor_scale("CZK"), 2);
        assert_eq!(currency_minor_scale("EUR"), 2);
    }

    #[test]
    fn a_preset_outside_the_dashboard_allowlist_is_refused() {
        assert!(PLACEMENT_FORMATS.contains(&DEFAULT_PRESET));
        assert!(!PLACEMENT_FORMATS.contains(&"popup"));
    }
}
