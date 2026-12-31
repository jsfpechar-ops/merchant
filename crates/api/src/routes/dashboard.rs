//! Dashboard screens: overview, shops, placements, campaigns and line items.

use crate::auth::AuthContext;
use crate::forms::{
    parse_currency, parse_flag, parse_optional_i64, parse_optional_u64, parse_required_i64,
    CampaignForm, LineItemForm, PlacementForm, ShopForm, ShopIdForm, TransitionForm,
};
use crate::routes::{
    nav, nav_for_shop, record_audit, require_merchant, require_write, shop_options, shops_for,
};
use crate::templates::{
    CampaignTableRow, CampaignTransition, CampaignsTemplate, EmbedTemplate, LineItemOption,
    LineItemsTemplate, PlacementsTemplate, ShopsTemplate, SponsorOption, WizardTemplate,
};
use crate::{format_money, render, ApiError, ApiResult, AppState};
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::Form;
use sc_core::ad_rules::{validate_goal_pacing, validate_safe_href, validate_sponsor_transparency};
use sc_core::state_machines::CampaignEvent;
use sc_db::repos::{campaigns, line_items, placements, shops, sponsors};
use serde::Deserialize;
use serde_json::json;

#[derive(Debug, Deserialize)]
pub struct PlacementsQuery {
    pub shop_id: Option<i64>,
}

const PLATFORMS: [&str; 3] = ["shoptet", "shopify", "web_embed"];
const PRICING_MODELS: [&str; 4] = ["flat", "cpm", "cpc", "cpa"];
const CAMPAIGN_KINDS: [&str; 2] = ["house", "sponsor"];
pub(crate) const PLACEMENT_FORMATS: [&str; 10] = [
    "hero_carousel",
    "strip",
    "in_grid_sponsored",
    "basket_sponsored",
    "honeypot",
    "skyscraper",
    "pdp_sponsored",
    "thank_you_offer",
    "corner_card",
    "native_tile",
];

fn bad_field(message: impl Into<String>) -> ApiError {
    ApiError::bad_request(message)
}

pub async fn index(State(state): State<AppState>, ctx: AuthContext) -> ApiResult<Response> {
    let shops = shops_for(&state, ctx.tenant_id).await?;
    let placements = placements::list_placements(&state.pool, ctx.tenant_id)
        .await
        .map_err(|error| ApiError::internal("list placements", error))?;

    if placements.is_empty() {
        return render(WizardTemplate {
            nav: nav(&ctx, &shops, "overview"),
        });
    }

    let params = crate::forms::ReportParams {
        from: None,
        to: None,
        exclude_ivt: None,
        shop_id: None,
        format: None,
    };
    crate::routes::reports::render_report_page(&state, &ctx, "overview", &params).await
}

pub async fn shops(State(state): State<AppState>, ctx: AuthContext) -> ApiResult<Response> {
    require_merchant(&ctx)?;
    let rows = shops_for(&state, ctx.tenant_id).await?;
    let table = rows
        .iter()
        .map(|row| {
            vec![
                row.external_id.clone(),
                row.platform.clone(),
                row.time_zone.clone(),
                row.currency.clone(),
                if row.kill_switch { "on" } else { "off" }.to_string(),
            ]
        })
        .collect();

    render(ShopsTemplate {
        nav: nav(&ctx, &rows, "shops"),
        columns: [
            "External ID",
            "Platform",
            "Time zone",
            "Currency",
            "Kill switch",
        ]
        .iter()
        .map(|value| value.to_string())
        .collect(),
        rows: table,
        shops: shop_options(&rows, None),
        error: String::new(),
    })
}

pub async fn create_shop(
    State(state): State<AppState>,
    ctx: AuthContext,
    Form(form): Form<ShopForm>,
) -> ApiResult<Response> {
    require_write(&ctx)?;

    let platform = form
        .platform
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if !PLATFORMS.contains(&platform.as_str()) {
        return Err(bad_field("platform must be shoptet, shopify or web_embed"));
    }
    let external_id = form.external_id.unwrap_or_default().trim().to_string();
    if external_id.is_empty() {
        return Err(bad_field("external_id is required"));
    }
    let time_zone = match form.time_zone.unwrap_or_default().trim() {
        "" => "Europe/Prague".to_string(),
        value => value.to_string(),
    };
    let currency = parse_currency(form.currency.as_deref()).map_err(bad_field)?;

    let shop_id = shops::create_shop(
        &state.pool,
        ctx.tenant_id,
        &shops::NewShop {
            platform,
            external_id,
            time_zone,
            currency,
        },
    )
    .await
    .map_err(|error| ApiError::internal("create shop", error))?;

    record_audit(
        &state,
        &ctx,
        Some(shop_id),
        "shop.created",
        &json!({ "shop_id": shop_id }),
    )
    .await?;
    Ok(Redirect::to("/shops").into_response())
}

pub async fn toggle_kill_switch(
    State(state): State<AppState>,
    ctx: AuthContext,
    Form(form): Form<ShopIdForm>,
) -> ApiResult<Response> {
    let shop_id = parse_required_i64(form.shop_id.as_deref(), "shop_id").map_err(bad_field)?;
    apply_kill_switch(&state, &ctx, shop_id).await
}

pub async fn toggle_kill_switch_for_shop(
    State(state): State<AppState>,
    ctx: AuthContext,
    Path(shop_id): Path<i64>,
) -> ApiResult<Response> {
    apply_kill_switch(&state, &ctx, shop_id).await
}

async fn apply_kill_switch(
    state: &AppState,
    ctx: &AuthContext,
    shop_id: i64,
) -> ApiResult<Response> {
    require_write(ctx)?;
    let shop = shops::get_shop(&state.pool, ctx.tenant_id, shop_id)
        .await
        .map_err(|error| ApiError::internal("load shop", error))?
        .ok_or_else(|| ApiError::not_found("shop not found"))?;

    let next = !shop.kill_switch;
    crate::actions::gate(
        state,
        ctx,
        crate::actions::DashboardAction::ToggleKillSwitch,
        Some(shop_id),
        json!({ "shop_id": shop_id, "kill_switch": next }),
    )
    .await?;

    shops::set_kill_switch(&state.pool, ctx.tenant_id, shop_id, next)
        .await
        .map_err(|error| ApiError::internal("set kill switch", error))?;

    record_audit(
        state,
        ctx,
        Some(shop_id),
        "shop.kill_switch",
        &json!({ "shop_id": shop_id, "kill_switch": next }),
    )
    .await?;

    crate::routes::publishes::request_publish_for(state, ctx, shop_id, "kill_switch").await?;
    Ok(Redirect::to("/shops").into_response())
}

pub async fn placements(
    State(state): State<AppState>,
    ctx: AuthContext,
    Query(query): Query<PlacementsQuery>,
) -> ApiResult<Response> {
    require_merchant(&ctx)?;
    let shops = shops_for(&state, ctx.tenant_id).await?;
    let shop_id = query
        .shop_id
        .filter(|requested| shops.iter().any(|shop| shop.id == *requested))
        .or_else(|| shops.first().map(|shop| shop.id));
    let rows = placements::list_placements(&state.pool, ctx.tenant_id)
        .await
        .map_err(|error| ApiError::internal("list placements", error))?;

    let table = rows
        .iter()
        .map(|row| {
            vec![
                row.id.to_string(),
                row.shop_id.to_string(),
                row.format.clone(),
                row.page_types.to_string(),
                if row.active { "yes" } else { "no" }.to_string(),
            ]
        })
        .collect();

    render(PlacementsTemplate {
        nav: nav_for_shop(&ctx, &shops, "placements", shop_id),
        columns: ["ID", "Shop", "Format", "Page types", "Active"]
            .iter()
            .map(|value| value.to_string())
            .collect(),
        rows: table,
        shops: shop_options(&shops, shop_id),
        shop_id: shop_id.unwrap_or(0),
        formats: PLACEMENT_FORMATS
            .iter()
            .map(|value| value.to_string())
            .collect(),
        error: String::new(),
    })
}

pub async fn embed(
    State(state): State<AppState>,
    ctx: AuthContext,
    Path(shop_id): Path<i64>,
) -> ApiResult<Response> {
    require_merchant(&ctx)?;
    let shop = shops::get_shop(&state.pool, ctx.tenant_id, shop_id)
        .await
        .map_err(|error| ApiError::internal("load shop", error))?
        .ok_or_else(|| ApiError::not_found("shop not found"))?;
    let shop_rows = shops_for(&state, ctx.tenant_id).await?;
    let domains = shops::list_shop_domains(&state.pool, ctx.tenant_id, shop_id)
        .await
        .map_err(|error| ApiError::internal("list shop domains", error))?;
    let rows = placements::list_placements(&state.pool, ctx.tenant_id)
        .await
        .map_err(|error| ApiError::internal("list placements", error))?;

    let cdn_base = state
        .config
        .cdn_base_url
        .clone()
        .unwrap_or_else(|| "(set CDN_PUBLIC_BASE_URL or CDN_BASE_URL)".to_string());
    let collector_url = state.config.collector_url.clone();
    let setup_url = format!("{cdn_base}/s/{shop_id}.json");
    let version_url = format!("{cdn_base}/v/{shop_id}.json");
    let script_snippet =
        crate::routes::embed::footer_snippet(shop_id, &cdn_base, &collector_url)
            .map_err(|error| ApiError::internal("build embed footer snippet", error))?;
    let orders_url = format!(
        "{}/v1/orders",
        state.config.public_base_url.trim_end_matches('/')
    );
    let placement_views = rows
        .iter()
        .filter(|row| row.shop_id == shop_id && row.active)
        .map(crate::routes::embed::placement_snippet)
        .collect();

    render(EmbedTemplate {
        nav: nav_for_shop(&ctx, &shop_rows, "embed", Some(shop_id)),
        shop_id,
        cdn_base: cdn_base.clone(),
        collector_url,
        setup_url: setup_url.clone(),
        version_url,
        setup_curl_snippet: format!("curl --fail --silent --show-error '{setup_url}'"),
        script_snippet,
        orders_url: orders_url.clone(),
        php_order_snippet: crate::routes::embed::php_order_snippet(
            &orders_url,
            shop_id,
            &shop.currency,
        ),
        picker_url: crate::routes::embed::picker_url(&shop, &domains),
        placements: placement_views,
    })
}

pub async fn create_placement(
    State(state): State<AppState>,
    ctx: AuthContext,
    Form(form): Form<PlacementForm>,
) -> ApiResult<Response> {
    require_write(&ctx)?;

    let shop_id = parse_required_i64(form.shop_id.as_deref(), "shop_id").map_err(bad_field)?;
    let shop = shops::get_shop(&state.pool, ctx.tenant_id, shop_id)
        .await
        .map_err(|error| ApiError::internal("load shop", error))?
        .ok_or_else(|| ApiError::not_found("shop not found"))?;

    let format = form.format.unwrap_or_default().trim().to_ascii_lowercase();
    if !PLACEMENT_FORMATS.contains(&format.as_str()) {
        return Err(ApiError::unprocessable("unknown placement format"));
    }

    let page_types = crate::routes::split_list(form.page_types.as_deref());
    if page_types.is_empty() {
        return Err(ApiError::unprocessable(
            "at least one page type is required",
        ));
    }

    let preset = match form.preset.unwrap_or_default().trim() {
        "" => "shoptet.step.home.top".to_string(),
        value => value.to_string(),
    };

    crate::actions::gate(
        &state,
        &ctx,
        crate::actions::DashboardAction::CreatePlacement,
        Some(shop_id),
        json!({
            "shop_id": shop_id,
            "format": format,
            "page_types": page_types,
        }),
    )
    .await?;

    let placement_id = placements::create_placement(
        &state.pool,
        ctx.tenant_id,
        &placements::NewPlacement {
            shop_id,
            format: format.clone(),
            page_types: json!(page_types),
            anchor: json!({ "preset": preset, "time_zone": shop.time_zone }),
            rules: json!({}),
        },
    )
    .await
    .map_err(|error| ApiError::internal("create placement", error))?;

    record_audit(
        &state,
        &ctx,
        Some(shop_id),
        "placement.created",
        &json!({ "placement_id": placement_id, "format": format }),
    )
    .await?;
    Ok(Redirect::to("/placements").into_response())
}

pub async fn campaigns(State(state): State<AppState>, ctx: AuthContext) -> ApiResult<Response> {
    let shops = shops_for(&state, ctx.tenant_id).await?;
    let rows = match ctx.sponsor_scope() {
        Some(sponsor_id) => {
            campaigns::list_campaigns_for_sponsor(&state.pool, ctx.tenant_id, sponsor_id)
                .await
                .map_err(|error| ApiError::internal("list sponsor campaigns", error))?
        }
        None => campaigns::list_campaigns(&state.pool, ctx.tenant_id)
            .await
            .map_err(|error| ApiError::internal("list campaigns", error))?,
    };

    let sponsor_choices = if ctx.can_write() {
        let sponsor_rows = sponsors::list_sponsors(&state.pool, ctx.tenant_id)
            .await
            .map_err(|error| ApiError::internal("list sponsors", error))?;
        sponsor_options(&sponsor_rows, &shops)
    } else {
        Vec::new()
    };

    render(CampaignsTemplate {
        nav: nav(&ctx, &shops, "campaigns"),
        rows: campaign_table_rows(&rows, ctx.can_write()),
        shops: shop_options(&shops, None),
        sponsors: sponsor_choices,
        can_write: ctx.can_write(),
        error: String::new(),
    })
}

/// Labels a sponsor with its shop, so a merchant with several shops can tell two "Acme" sponsors
/// apart before linking a campaign to one of them.
fn sponsor_options(
    sponsor_rows: &[sponsors::SponsorRow],
    shop_rows: &[shops::ShopRow],
) -> Vec<SponsorOption> {
    sponsor_rows
        .iter()
        .map(|sponsor| {
            let shop_label = shop_rows
                .iter()
                .find(|shop| shop.id == sponsor.shop_id)
                .map(|shop| shop.external_id.clone())
                .unwrap_or_else(|| format!("shop {}", sponsor.shop_id));
            SponsorOption {
                id: sponsor.id,
                label: format!("{} ({})", sponsor.name, shop_label),
            }
        })
        .collect()
}

/// The campaign events a merchant may trigger from the table, paired with their button label. System
/// events (checks, start/end time, budget exhaustion) are driven by workers, so they are never a
/// form button even when the state machine would accept them.
const MERCHANT_CAMPAIGN_ACTIONS: [(CampaignEvent, &str); 6] = [
    (CampaignEvent::Submit, "Submit for review"),
    (CampaignEvent::Pause, "Pause"),
    (CampaignEvent::Resume, "Resume"),
    (CampaignEvent::Cancel, "Cancel"),
    (CampaignEvent::BudgetIncreased, "Increase budget"),
    (CampaignEvent::ArchiveAfter180Days, "Archive"),
];

fn campaign_transitions(state: &str) -> Vec<CampaignTransition> {
    let Ok(from) = campaigns::parse_campaign_state(state) else {
        return Vec::new();
    };
    MERCHANT_CAMPAIGN_ACTIONS
        .iter()
        .filter(|(event, _)| from.transition(*event).is_ok())
        .map(|(event, label)| CampaignTransition {
            event: event.as_str().to_string(),
            label: (*label).to_string(),
        })
        .collect()
}

fn campaign_table_rows(rows: &[campaigns::CampaignRow], can_write: bool) -> Vec<CampaignTableRow> {
    rows.iter()
        .map(|row| CampaignTableRow {
            id: row.id,
            shop_id: row.shop_id,
            name: row.name.clone(),
            kind: row.kind.clone(),
            pricing_model: row.pricing_model.clone(),
            budget: format_money(row.budget_minor, &row.currency),
            state: row.state.clone(),
            can_write,
            transitions: if can_write {
                campaign_transitions(&row.state)
            } else {
                Vec::new()
            },
        })
        .collect()
}

/// A validated campaign create request. Pure input checks run first, so an unsafe link or a
/// daily-only paced goal is rejected with `422` before any database work happens.
#[derive(Debug, Clone)]
pub struct ValidCampaign {
    pub name: String,
    pub shop_id: i64,
    pub kind: String,
    pub pricing_model: String,
    pub budget_minor: i64,
    pub unit_rate_minor: i64,
    pub currency: String,
    pub overall_goal: Option<u64>,
    pub daily_goal: Option<u64>,
    pub paced: bool,
    pub advertiser_name: String,
    pub payer_name: String,
    pub href: String,
    pub sponsor_id: Option<i64>,
}

pub fn validate_campaign_input(form: &CampaignForm) -> ApiResult<ValidCampaign> {
    let kind = form
        .kind
        .clone()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if !CAMPAIGN_KINDS.contains(&kind.as_str()) {
        return Err(ApiError::unprocessable("kind must be house or sponsor"));
    }

    let pricing_model = form
        .pricing_model
        .clone()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if !PRICING_MODELS.contains(&pricing_model.as_str()) {
        return Err(ApiError::unprocessable(
            "pricing_model must be flat, cpm, cpc or cpa",
        ));
    }

    let sponsor_id =
        parse_optional_i64(form.sponsor_id.as_deref(), "sponsor_id").map_err(bad_field)?;
    if sponsor_id.is_some_and(|id| id <= 0) {
        return Err(ApiError::unprocessable("sponsor_id must be positive"));
    }
    if kind == "house" && sponsor_id.is_some() {
        return Err(ApiError::unprocessable(
            "house campaigns cannot link a sponsor; clear the sponsor or choose a sponsor campaign",
        ));
    }

    let overall_goal =
        parse_optional_u64(form.overall_goal.as_deref(), "overall_goal").map_err(bad_field)?;
    let daily_goal =
        parse_optional_u64(form.daily_goal.as_deref(), "daily_goal").map_err(bad_field)?;
    let paced = parse_flag(form.paced.as_deref());

    validate_goal_pacing(overall_goal, daily_goal, paced)
        .map_err(|error| ApiError::unprocessable(error.to_string()))?;

    let advertiser_name = form
        .advertiser_name
        .clone()
        .unwrap_or_default()
        .trim()
        .to_string();
    let payer_name = form
        .payer_name
        .clone()
        .unwrap_or_default()
        .trim()
        .to_string();
    validate_sponsor_transparency(
        kind == "sponsor" && sponsor_id.is_none(),
        &advertiser_name,
        &payer_name,
    )
    .map_err(|error| ApiError::unprocessable(error.to_string()))?;

    let href = form.href.clone().unwrap_or_default().trim().to_string();
    if !href.is_empty() {
        validate_safe_href(&href).map_err(|error| ApiError::unprocessable(error.to_string()))?;
    }

    let name = form.name.clone().unwrap_or_default().trim().to_string();
    if name.is_empty() {
        return Err(bad_field("name is required"));
    }

    let shop_id = parse_required_i64(form.shop_id.as_deref(), "shop_id").map_err(bad_field)?;

    let budget_minor = parse_optional_i64(form.budget_minor.as_deref(), "budget_minor")
        .map_err(bad_field)?
        .unwrap_or(0);
    if budget_minor < 0 {
        return Err(ApiError::unprocessable("budget cannot be negative"));
    }
    let unit_rate_minor = parse_optional_i64(form.unit_rate_minor.as_deref(), "unit_rate_minor")
        .map_err(bad_field)?
        .unwrap_or(0);
    if unit_rate_minor < 0 {
        return Err(ApiError::unprocessable("the unit rate cannot be negative"));
    }
    let currency = parse_currency(form.currency.as_deref()).map_err(bad_field)?;

    Ok(ValidCampaign {
        name,
        shop_id,
        kind,
        pricing_model,
        budget_minor,
        unit_rate_minor,
        currency,
        overall_goal,
        daily_goal,
        paced,
        advertiser_name,
        payer_name,
        href,
        sponsor_id,
    })
}

pub async fn create_campaign(
    State(state): State<AppState>,
    ctx: AuthContext,
    Form(form): Form<CampaignForm>,
) -> ApiResult<Response> {
    require_write(&ctx)?;

    let valid = validate_campaign_input(&form)?;

    shops::get_shop(&state.pool, ctx.tenant_id, valid.shop_id)
        .await
        .map_err(|error| ApiError::internal("load shop", error))?
        .ok_or_else(|| ApiError::not_found("shop not found"))?;

    crate::actions::gate(
        &state,
        &ctx,
        crate::actions::DashboardAction::CreateCampaign,
        Some(valid.shop_id),
        json!({
            "shop_id": valid.shop_id,
            "name": valid.name,
            "kind": valid.kind,
            "pricing_model": valid.pricing_model,
            "budget_minor": valid.budget_minor,
            "currency": valid.currency,
        }),
    )
    .await?;

    let new_campaign = campaigns::NewCampaign {
        shop_id: valid.shop_id,
        sponsor_id: None,
        name: valid.name.clone(),
        kind: valid.kind.clone(),
        pricing_model: valid.pricing_model.clone(),
        budget_minor: valid.budget_minor,
        unit_rate_minor: valid.unit_rate_minor,
        currency: valid.currency.clone(),
        overall_goal: valid.overall_goal.and_then(|goal| i64::try_from(goal).ok()),
        daily_goal: valid.daily_goal.and_then(|goal| i64::try_from(goal).ok()),
        paced: valid.paced,
    };

    let (campaign_id, resolved_sponsor_id, resolved_advertiser_name, resolved_payer_name) =
        match (valid.kind.as_str(), valid.sponsor_id) {
            ("house", None) => {
                let campaign_id =
                    campaigns::create_campaign(&state.pool, ctx.tenant_id, &new_campaign)
                        .await
                        .map_err(|error| ApiError::internal("create campaign", error))?;
                (
                    campaign_id,
                    None,
                    valid.advertiser_name.clone(),
                    valid.payer_name.clone(),
                )
            }
            ("sponsor", Some(sponsor_id)) => {
                let created = campaigns::create_campaign_with_existing_sponsor(
                    &state.pool,
                    ctx.tenant_id,
                    sponsor_id,
                    &new_campaign,
                )
                .await
                .map_err(|error| match error {
                    campaigns::SponsoredCampaignError::SponsorNotFound => {
                        ApiError::not_found("sponsor not found")
                    }
                    campaigns::SponsoredCampaignError::SponsorMissingDisclosure => {
                        ApiError::unprocessable(
                            "selected sponsor must have valid advertiser and payer disclosure",
                        )
                    }
                    campaigns::SponsoredCampaignError::Db(error) => {
                        ApiError::internal("create campaign", error)
                    }
                })?;
                (
                    created.campaign_id,
                    Some(created.sponsor.id),
                    created.sponsor.advertiser_name,
                    created.sponsor.payer_name,
                )
            }
            ("sponsor", None) => {
                let created = campaigns::create_campaign_with_new_sponsor(
                    &state.pool,
                    ctx.tenant_id,
                    &sponsors::NewSponsor {
                        shop_id: valid.shop_id,
                        name: valid.advertiser_name.clone(),
                        advertiser_name: valid.advertiser_name.clone(),
                        payer_name: valid.payer_name.clone(),
                    },
                    &new_campaign,
                )
                .await
                .map_err(|error| ApiError::internal("create campaign", error))?;
                (
                    created.campaign_id,
                    Some(created.sponsor.id),
                    created.sponsor.advertiser_name,
                    created.sponsor.payer_name,
                )
            }
            _ => {
                return Err(ApiError::unprocessable(
                    "sponsor link does not match the campaign kind",
                ))
            }
        };

    record_audit(
        &state,
        &ctx,
        Some(valid.shop_id),
        "campaign.created",
        &json!({
            "campaign_id": campaign_id,
            "kind": valid.kind,
            "sponsor_id": resolved_sponsor_id,
            "unit_rate_minor": valid.unit_rate_minor,
            "overall_goal": valid.overall_goal,
            "daily_goal": valid.daily_goal,
            "paced": valid.paced,
            "advertiser_name": resolved_advertiser_name,
            "payer_name": resolved_payer_name,
            "href": valid.href,
        }),
    )
    .await?;

    Ok(Redirect::to("/campaigns").into_response())
}

fn parse_campaign_event(raw: Option<&str>) -> ApiResult<CampaignEvent> {
    let event = match raw.map(str::trim).unwrap_or_default() {
        "submit" => CampaignEvent::Submit,
        "checks_failed" => CampaignEvent::ChecksFailed,
        "checks_passed_future" => CampaignEvent::ChecksPassedFuture,
        "checks_passed_now" => CampaignEvent::ChecksPassedNow,
        "start_time_reached" => CampaignEvent::StartTimeReached,
        "pause" => CampaignEvent::Pause,
        "resume" => CampaignEvent::Resume,
        "budget_exhausted" => CampaignEvent::BudgetExhausted,
        "budget_increased" => CampaignEvent::BudgetIncreased,
        "end_time_reached" => CampaignEvent::EndTimeReached,
        "cancel" => CampaignEvent::Cancel,
        "archive_after_180_days" => CampaignEvent::ArchiveAfter180Days,
        _ => return Err(ApiError::unprocessable("unknown campaign event")),
    };
    Ok(event)
}

pub async fn transition_campaign(
    State(state): State<AppState>,
    ctx: AuthContext,
    Path(campaign_id): Path<i64>,
    Form(form): Form<TransitionForm>,
) -> ApiResult<Response> {
    require_write(&ctx)?;
    let event = parse_campaign_event(form.event.as_deref())?;

    let campaign = campaigns::get_campaign(&state.pool, ctx.tenant_id, campaign_id)
        .await
        .map_err(|error| ApiError::internal("load campaign", error))?
        .ok_or_else(|| ApiError::not_found("campaign not found"))?;

    crate::actions::gate(
        &state,
        &ctx,
        crate::actions::DashboardAction::TransitionCampaign,
        Some(campaign.shop_id),
        json!({ "shop_id": campaign.shop_id, "campaign_id": campaign_id, "event": event.as_str() }),
    )
    .await?;

    let (from, to) = campaigns::transition_campaign_state(
        &state.pool,
        ctx.tenant_id,
        campaign_id,
        event,
        &ctx.role,
    )
    .await
    .map_err(|error| ApiError::unprocessable(error.to_string()))?;

    record_audit(
        &state,
        &ctx,
        Some(campaign.shop_id),
        "campaign.transition",
        &json!({
            "campaign_id": campaign_id,
            "event": event.as_str(),
            "from": from.as_str(),
            "to": to.as_str(),
        }),
    )
    .await?;
    Ok(Redirect::to("/campaigns").into_response())
}

pub async fn line_items(
    State(state): State<AppState>,
    ctx: AuthContext,
    Path(campaign_id): Path<i64>,
) -> ApiResult<Response> {
    let shops = shops_for(&state, ctx.tenant_id).await?;
    let campaign = campaigns::get_campaign(&state.pool, ctx.tenant_id, campaign_id)
        .await
        .map_err(|error| ApiError::internal("load campaign", error))?
        .ok_or_else(|| ApiError::not_found("campaign not found"))?;
    if let Some(sponsor_id) = ctx.sponsor_scope() {
        if campaign.sponsor_id != Some(sponsor_id) {
            return Err(ApiError::not_found("campaign not found"));
        }
    }

    let placement_rows = placements::list_placements(&state.pool, ctx.tenant_id)
        .await
        .map_err(|error| ApiError::internal("list placements", error))?
        .into_iter()
        .filter(|row| row.shop_id == campaign.shop_id)
        .collect::<Vec<_>>();

    let rows = line_items::list_line_items_for_shop(&state.pool, ctx.tenant_id, campaign.shop_id)
        .await
        .map_err(|error| ApiError::internal("list line items", error))?
        .into_iter()
        .filter(|row| row.campaign_id == campaign_id)
        .map(|row| {
            vec![
                row.id.to_string(),
                row.placement_id.to_string(),
                row.tier.to_string(),
                row.weight.to_string(),
                format!("{:.2}", row.pacing_probability),
                row.state.clone(),
            ]
        })
        .collect();

    render(LineItemsTemplate {
        nav: nav(&ctx, &shops, "campaigns"),
        campaign_id,
        placements: placement_rows
            .iter()
            .map(|row| LineItemOption {
                id: row.id,
                label: format!("{} (shop {})", row.format, row.shop_id),
            })
            .collect(),
        columns: ["ID", "Placement", "Tier", "Weight", "Pacing", "State"]
            .iter()
            .map(|value| value.to_string())
            .collect(),
        rows,
        error: String::new(),
    })
}

pub async fn create_line_item(
    State(state): State<AppState>,
    ctx: AuthContext,
    Path(campaign_id): Path<i64>,
    Form(form): Form<LineItemForm>,
) -> ApiResult<Response> {
    require_write(&ctx)?;

    let campaign = campaigns::get_campaign(&state.pool, ctx.tenant_id, campaign_id)
        .await
        .map_err(|error| ApiError::internal("load campaign", error))?
        .ok_or_else(|| ApiError::not_found("campaign not found"))?;

    let placement_id =
        parse_required_i64(form.placement_id.as_deref(), "placement_id").map_err(bad_field)?;
    placements::get_placement(&state.pool, ctx.tenant_id, placement_id)
        .await
        .map_err(|error| ApiError::internal("load placement", error))?
        .ok_or_else(|| ApiError::not_found("placement not found"))?;

    let tier = parse_required_i64(form.tier.as_deref(), "tier").map_err(bad_field)?;
    if !(1..=4).contains(&tier) {
        return Err(ApiError::unprocessable("tier must be between 1 and 4"));
    }
    let weight = parse_optional_i64(form.weight.as_deref(), "weight")
        .map_err(bad_field)?
        .unwrap_or(1);
    if weight <= 0 {
        return Err(ApiError::unprocessable("weight must be positive"));
    }

    let mut targeting = serde_json::Map::new();
    if let Some(country) = form
        .country
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        targeting.insert("country".to_string(), json!(country.to_ascii_uppercase()));
    }
    if let Some(page_type) = form
        .page_type
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        targeting.insert("page_type".to_string(), json!(page_type));
    }

    crate::actions::gate(
        &state,
        &ctx,
        crate::actions::DashboardAction::CreateLineItem,
        Some(campaign.shop_id),
        json!({
            "shop_id": campaign.shop_id,
            "campaign_id": campaign_id,
            "placement_id": placement_id,
            "tier": tier,
        }),
    )
    .await?;

    let line_item_id = line_items::create_line_item(
        &state.pool,
        ctx.tenant_id,
        &line_items::NewLineItem {
            campaign_id,
            placement_id,
            tier: tier as i16,
            weight: weight as i32,
            targeting: json!(targeting),
            frequency_cap: None,
            uses_visitor_data: parse_flag(form.uses_visitor_data.as_deref()),
        },
    )
    .await
    .map_err(|error| ApiError::internal("create line item", error))?;

    record_audit(
        &state,
        &ctx,
        Some(campaign.shop_id),
        "line_item.created",
        &json!({ "line_item_id": line_item_id, "campaign_id": campaign_id, "tier": tier }),
    )
    .await?;

    Ok(Redirect::to(&format!("/campaigns/{campaign_id}/line-items")).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use askama::Template;

    #[test]
    fn unsafe_creative_hrefs_are_rejected_before_any_write() {
        assert!(validate_safe_href("javascript:alert(1)").is_err());
        assert!(validate_safe_href("http://example.cz").is_err());
        assert!(validate_safe_href("https://example.cz").is_ok());
        assert!(validate_safe_href("/kategorie/psi/").is_ok());
    }

    #[test]
    fn daily_only_goal_with_pacing_is_rejected() {
        assert!(validate_goal_pacing(None, Some(100), true).is_err());
        assert!(validate_goal_pacing(Some(100), None, true).is_ok());
    }

    #[test]
    fn sponsor_campaigns_need_advertiser_and_payer() {
        assert!(validate_sponsor_transparency(true, "", "Acme").is_err());
        assert!(validate_sponsor_transparency(true, "Acme", "").is_err());
        assert!(validate_sponsor_transparency(true, "Acme", "Acme Media").is_ok());
        assert!(validate_sponsor_transparency(false, "", "").is_ok());
    }

    fn campaign_form(overrides: &[(&str, &str)]) -> CampaignForm {
        let mut form = CampaignForm {
            name: Some("Spring".to_string()),
            shop_id: Some("1".to_string()),
            kind: Some("house".to_string()),
            pricing_model: Some("cpm".to_string()),
            budget_minor: Some("100000".to_string()),
            unit_rate_minor: Some("2500".to_string()),
            currency: Some("CZK".to_string()),
            overall_goal: None,
            daily_goal: None,
            paced: None,
            advertiser_name: None,
            payer_name: None,
            href: None,
            sponsor_id: None,
        };
        for (field, value) in overrides {
            let owned = Some(value.to_string());
            match *field {
                "name" => form.name = owned,
                "shop_id" => form.shop_id = owned,
                "kind" => form.kind = owned,
                "pricing_model" => form.pricing_model = owned,
                "budget_minor" => form.budget_minor = owned,
                "unit_rate_minor" => form.unit_rate_minor = owned,
                "currency" => form.currency = owned,
                "overall_goal" => form.overall_goal = owned,
                "daily_goal" => form.daily_goal = owned,
                "paced" => form.paced = owned,
                "advertiser_name" => form.advertiser_name = owned,
                "payer_name" => form.payer_name = owned,
                "href" => form.href = owned,
                "sponsor_id" => form.sponsor_id = owned,
                _ => {}
            }
        }
        form
    }

    #[test]
    fn guardrail_violations_answer_422_before_touching_the_database() {
        let unsafe_href =
            validate_campaign_input(&campaign_form(&[("href", "javascript:alert(1)")]))
                .expect_err("unsafe href must fail");
        assert_eq!(
            unsafe_href.status,
            axum::http::StatusCode::UNPROCESSABLE_ENTITY
        );

        let daily_only =
            validate_campaign_input(&campaign_form(&[("daily_goal", "500"), ("paced", "true")]))
                .expect_err("daily-only pacing must fail");
        assert_eq!(
            daily_only.status,
            axum::http::StatusCode::UNPROCESSABLE_ENTITY
        );

        let sponsor = validate_campaign_input(&campaign_form(&[("kind", "sponsor")]))
            .expect_err("sponsor needs advertiser and payer");
        assert_eq!(sponsor.status, axum::http::StatusCode::UNPROCESSABLE_ENTITY);

        let ok = validate_campaign_input(&campaign_form(&[("href", "https://example.cz")]))
            .expect("valid campaign");
        assert_eq!(ok.shop_id, 1);
        assert_eq!(ok.budget_minor, 100_000);
        assert_eq!(ok.unit_rate_minor, 2_500);

        let negative_rate = validate_campaign_input(&campaign_form(&[("unit_rate_minor", "-1")]))
            .expect_err("a negative unit rate must fail");
        assert_eq!(
            negative_rate.status,
            axum::http::StatusCode::UNPROCESSABLE_ENTITY
        );
    }

    #[test]
    fn transition_events_are_an_allow_list() {
        assert_eq!(
            parse_campaign_event(Some("submit")).ok(),
            Some(CampaignEvent::Submit)
        );
        assert_eq!(
            parse_campaign_event(Some("checks_passed_now")).ok(),
            Some(CampaignEvent::ChecksPassedNow)
        );
        assert!(parse_campaign_event(Some("rm -rf")).is_err());
        assert!(parse_campaign_event(None).is_err());
    }

    #[test]
    fn only_known_platforms_and_formats_survive_validation() {
        assert!(PLATFORMS.contains(&"shoptet"));
        assert!(!PLATFORMS.contains(&"magento"));
        assert!(PLACEMENT_FORMATS.contains(&"hero_carousel"));
        assert!(!PLACEMENT_FORMATS.contains(&"popup"));
    }

    fn campaign_row(state: &str) -> campaigns::CampaignRow {
        campaigns::CampaignRow {
            id: 5,
            tenant_id: 1,
            shop_id: 2,
            sponsor_id: None,
            name: "Spring".to_string(),
            kind: "house".to_string(),
            pricing_model: "cpm".to_string(),
            budget_minor: 100_000,
            unit_rate_minor: 2_500,
            currency: "CZK".to_string(),
            overall_goal: None,
            daily_goal: None,
            paced: false,
            state: state.to_string(),
            state_version: 1,
        }
    }

    fn nav_for(role: &str, active: &str) -> crate::templates::Nav {
        crate::templates::Nav {
            tenant_id: 1,
            role: role.to_string(),
            kill_switch: false,
            active: active.to_string(),
            embed_url: "/placements".to_string(),
        }
    }

    #[test]
    fn campaign_buttons_are_the_events_the_state_machine_accepts() {
        let draft = campaign_transitions("draft");
        assert_eq!(
            draft.first().map(|row| row.event.as_str()),
            Some("submit"),
            "a draft starts with submit"
        );
        assert!(draft.iter().any(|row| row.event == "cancel"));

        let live = campaign_transitions("live");
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].event, "pause");

        let paused = campaign_transitions("paused");
        assert_eq!(paused.first().map(|row| row.event.as_str()), Some("resume"));

        assert!(
            campaign_transitions("rm -rf").is_empty(),
            "an unknown state renders no button instead of panicking"
        );
        assert!(
            campaign_transitions("archived").is_empty(),
            "a terminal campaign has no merchant action left"
        );
    }

    #[test]
    fn the_campaigns_table_shows_write_controls_only_to_a_writable_role() {
        let rows = vec![campaign_row("draft")];

        let owner_html = CampaignsTemplate {
            nav: nav_for("owner", "campaigns"),
            rows: campaign_table_rows(&rows, true),
            shops: Vec::new(),
            sponsors: Vec::new(),
            can_write: true,
            error: String::new(),
        }
        .render()
        .expect("render owner campaigns page");

        assert!(owner_html.contains("/campaigns/5/line-items"));
        assert!(owner_html.contains("/campaigns/5/transition"));
        assert!(owner_html.contains("name=\"event\" value=\"submit\""));

        let viewer_html = CampaignsTemplate {
            nav: nav_for("viewer", "campaigns"),
            rows: campaign_table_rows(&rows, false),
            shops: Vec::new(),
            sponsors: Vec::new(),
            can_write: false,
            error: String::new(),
        }
        .render()
        .expect("render viewer campaigns page");

        assert!(viewer_html.contains("/campaigns/5/line-items"));
        assert!(
            !viewer_html.contains("/campaigns/5/transition"),
            "a viewer never gets a transition form"
        );
    }

    #[test]
    fn the_placement_format_select_lists_every_supported_format() {
        let html = PlacementsTemplate {
            nav: nav_for("owner", "placements"),
            columns: vec!["ID".to_string()],
            rows: Vec::new(),
            shops: Vec::new(),
            shop_id: 41,
            formats: PLACEMENT_FORMATS
                .iter()
                .map(|value| value.to_string())
                .collect(),
            error: String::new(),
        }
        .render()
        .expect("render placements page");

        assert_eq!(PLACEMENT_FORMATS.len(), 10);
        assert!(html.contains("href=\"/dashboard/shops/41/embed\""));
        assert!(html.contains("Install / Embed code"));
        for name in PLACEMENT_FORMATS {
            assert!(
                html.contains(&format!("<option value=\"{name}\">")),
                "the format select is missing {name}"
            );
        }
    }

    fn status_of(result: ApiResult<ValidCampaign>) -> axum::http::StatusCode {
        result.expect_err("validation must fail").status
    }

    #[test]
    fn a_house_campaign_may_not_link_a_sponsor() {
        let blank = validate_campaign_input(&campaign_form(&[("sponsor_id", "")]))
            .expect("a blank sponsor is a house campaign");
        assert_eq!(blank.sponsor_id, None);

        assert_eq!(
            status_of(validate_campaign_input(&campaign_form(&[(
                "sponsor_id",
                "7"
            )]))),
            axum::http::StatusCode::UNPROCESSABLE_ENTITY
        );
    }

    #[test]
    fn a_linked_sponsor_needs_no_names_in_the_form() {
        let linked =
            validate_campaign_input(&campaign_form(&[("kind", "sponsor"), ("sponsor_id", "7")]))
                .expect("the stored sponsor carries the disclosure");
        assert_eq!(linked.sponsor_id, Some(7));
    }

    #[test]
    fn a_new_sponsor_needs_a_trimmed_advertiser_and_payer() {
        let created = validate_campaign_input(&campaign_form(&[
            ("kind", "sponsor"),
            ("advertiser_name", "  Acme  "),
            ("payer_name", "Acme Media"),
        ]))
        .expect("trimmed names are a complete disclosure");
        assert_eq!(created.sponsor_id, None);
        assert_eq!(created.advertiser_name, "Acme");

        for overrides in [
            vec![
                ("kind", "sponsor"),
                ("advertiser_name", "   "),
                ("payer_name", "Acme Media"),
            ],
            vec![
                ("kind", "sponsor"),
                ("advertiser_name", "Acme"),
                ("payer_name", ""),
            ],
            vec![("kind", "sponsor"), ("sponsor_id", "")],
        ] {
            assert_eq!(
                status_of(validate_campaign_input(&campaign_form(&overrides))),
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                "a new sponsor with incomplete disclosure must be refused: {overrides:?}"
            );
        }
    }

    #[test]
    fn a_malformed_sponsor_id_is_a_bad_request() {
        assert_eq!(
            status_of(validate_campaign_input(&campaign_form(&[(
                "sponsor_id",
                "abc"
            )]))),
            axum::http::StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn a_zero_or_negative_sponsor_id_is_unprocessable() {
        for raw in ["0", "-5"] {
            assert_eq!(
                status_of(validate_campaign_input(&campaign_form(&[
                    ("kind", "sponsor"),
                    ("sponsor_id", raw),
                ]))),
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                "sponsor_id {raw} must be refused"
            );
        }
    }

    #[test]
    fn sponsor_labels_carry_the_sponsor_name_and_its_shop() {
        let shops = vec![shops::ShopRow {
            id: 4,
            tenant_id: 1,
            platform: "shoptet".to_string(),
            external_id: "eshop-1".to_string(),
            time_zone: "Europe/Prague".to_string(),
            currency: "CZK".to_string(),
            kill_switch: false,
        }];
        let sponsor = |id: i64, shop_id: i64| sponsors::SponsorRow {
            id,
            tenant_id: 1,
            shop_id,
            name: "Acme".to_string(),
            advertiser_name: "Acme".to_string(),
            payer_name: "Acme Media".to_string(),
        };

        let labels = sponsor_options(&[sponsor(3, 4), sponsor(5, 99)], &shops);
        assert_eq!(labels[0].id, 3);
        assert_eq!(labels[0].label, "Acme (eshop-1)");
        assert_eq!(labels[1].label, "Acme (shop 99)");
    }

    #[test]
    fn the_sponsor_select_is_offered_only_to_writers() {
        let sponsors = vec![SponsorOption {
            id: 9,
            label: "Acme (eshop-1)".to_string(),
        }];

        let owner_html = CampaignsTemplate {
            nav: nav_for("owner", "campaigns"),
            rows: Vec::new(),
            shops: Vec::new(),
            sponsors: sponsors.clone(),
            can_write: true,
            error: String::new(),
        }
        .render()
        .expect("render owner campaigns page");
        assert!(owner_html.contains("action=\"/campaigns\""));
        assert!(owner_html.contains("name=\"sponsor_id\""));
        assert!(owner_html.contains("<option value=\"9\">Acme (eshop-1)</option>"));

        let sponsor_html = CampaignsTemplate {
            nav: nav_for("sponsor", "campaigns"),
            rows: Vec::new(),
            shops: Vec::new(),
            sponsors: Vec::new(),
            can_write: false,
            error: String::new(),
        }
        .render()
        .expect("render sponsor campaigns page");
        assert!(!sponsor_html.contains("action=\"/campaigns\""));
        assert!(!sponsor_html.contains("name=\"sponsor_id\""));
    }
}
