//! Resumable first-banner draft (Brief 13d1).
//!
//! One row per shop and draft key remembers the placement, sponsor, campaign, line item and
//! creative it created. Every save edits those records in place, so a resumed session or a duplicate
//! submit never multiplies them. Every function is tenant-scoped twice: explicit `TenantId`,
//! `tenant_id = $1`, and RLS through [`crate::begin_tenant_tx`].

use crate::repos::{campaigns, sponsors};
use anyhow::Context;
use chrono::{DateTime, NaiveDateTime, Utc};
use sc_core::ad_rules::validate_safe_href;
use sc_core::TenantId;
use serde_json::{json, Value};
use sqlx::{PgPool, Postgres, Transaction};
use std::fmt;

/// A save refused for a reason the merchant can fix. The handler maps it to a field-level `422`;
/// it travels inside `anyhow::Error` so the transaction rolls back and nothing is half-written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftRejected {
    pub field: &'static str,
    pub message: String,
}

impl fmt::Display for DraftRejected {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for DraftRejected {}

fn rejected(field: &'static str, message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(DraftRejected {
        field,
        message: message.into(),
    })
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct FirstBannerDraftRow {
    pub id: i64,
    pub tenant_id: i64,
    pub shop_id: i64,
    pub draft_key: String,
    pub placement_preset: String,
    pub placement_id: Option<i64>,
    pub sponsor_id: Option<i64>,
    pub campaign_id: Option<i64>,
    pub line_item_id: Option<i64>,
    pub creative_id: Option<i64>,
    pub campaign_name: String,
    pub sponsor_name: String,
    pub flight_start_local: String,
    pub flight_end_local: String,
    pub starts_at: Option<DateTime<Utc>>,
    pub ends_at: Option<DateTime<Utc>>,
    pub cpm_minor: Option<i64>,
    pub budget_minor: Option<i64>,
    pub currency: String,
    pub href: String,
    pub alt_text: String,
    pub focal_x: f32,
    pub focal_y: f32,
    pub advanced_override: bool,
    pub desktop_url: String,
    pub tablet_url: String,
    pub mobile_url: String,
    pub content_hash: String,
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Every column of `first_banner_drafts`, as a literal so each query stays a `'static` SQL string.
macro_rules! draft_columns {
    () => {
        "id, tenant_id, shop_id, draft_key, placement_preset, placement_id, sponsor_id, \
         campaign_id, line_item_id, creative_id, campaign_name, sponsor_name, flight_start_local, \
         flight_end_local, starts_at, ends_at, cpm_minor, budget_minor, currency, href, alt_text, \
         focal_x, focal_y, advanced_override, desktop_url, tablet_url, mobile_url, content_hash, \
         status, created_at, updated_at"
    };
}

#[derive(Debug, Clone)]
pub struct SaveFirstBannerDraftInput {
    pub shop_id: i64,
    pub draft_key: String,
    pub placement_preset: String,
    pub existing_placement_id: Option<i64>,
    pub existing_sponsor_id: Option<i64>,
    pub sponsor_name: String,
    pub campaign_name: String,
    pub flight_start_local: String,
    pub flight_end_local: String,
    pub starts_at: Option<DateTime<Utc>>,
    pub ends_at: Option<DateTime<Utc>>,
    pub cpm_minor: Option<i64>,
    pub budget_minor: Option<i64>,
    pub currency: String,
    pub href: String,
    pub alt_text: String,
    pub focal_x: f32,
    pub focal_y: f32,
    pub advanced_override: bool,
    pub desktop_url: String,
    pub tablet_url: String,
    pub mobile_url: String,
    pub content_hash: String,
    pub ready_to_publish: bool,
}

/// Converts a shop-local flight window to UTC inside Postgres, which owns the IANA time zone rules.
/// An unknown zone name makes Postgres raise an error, so the caller never receives a guessed offset.
pub async fn resolve_local_flight_utc(
    pool: &PgPool,
    tenant_id: TenantId,
    time_zone: &str,
    start_local: NaiveDateTime,
    end_local: NaiveDateTime,
) -> anyhow::Result<(DateTime<Utc>, DateTime<Utc>)> {
    if end_local <= start_local {
        return Err(rejected(
            "flight_end_local",
            "the flight must end after it starts",
        ));
    }
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let (starts_at, ends_at): (DateTime<Utc>, DateTime<Utc>) = sqlx::query_as(
        "SELECT ($1::timestamp AT TIME ZONE $3) AS starts_at, ($2::timestamp AT TIME ZONE $3) AS ends_at",
    )
    .bind(start_local)
    .bind(end_local)
    .bind(time_zone)
    .fetch_one(&mut *tx)
    .await
    .context("convert the shop-local flight to UTC")?;
    tx.commit().await.context("commit flight conversion")?;
    if ends_at <= starts_at {
        return Err(rejected(
            "flight_end_local",
            "the flight must end after it starts",
        ));
    }
    Ok((starts_at, ends_at))
}

pub async fn get_first_banner_draft(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    draft_key: &str,
) -> anyhow::Result<Option<FirstBannerDraftRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let row = sqlx::query_as::<_, FirstBannerDraftRow>(concat!(
        "SELECT ",
        draft_columns!(),
        " FROM first_banner_drafts \
         WHERE tenant_id = $1 AND shop_id = $2 AND draft_key = $3"
    ))
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(draft_key)
    .fetch_optional(&mut *tx)
    .await
    .context("get first banner draft")?;
    tx.commit().await.context("commit get first banner draft")?;
    Ok(row)
}

const KILL_SWITCH_REQUIREMENT: &str = "Shop kill switch is active; turn it off before publishing.";
const DRAFT_REQUIREMENT: &str =
    "Save a complete banner draft with an uploaded image before publishing.";
const HOUSE_FALLBACK_REQUIREMENT: &str = "The selected placement needs an eligible live House fallback campaign with an approved creative before publishing.";
const SHOP_MISSING_REQUIREMENT: &str = "This shop is not available for publishing.";
const CAMPAIGN_MISSING_REQUIREMENT: &str =
    "The banner's campaign no longer exists; save the draft again before publishing.";
/// Campaign states from which no merchant action can bring the banner back to `live`.
const UNPUBLISHABLE_CAMPAIGN_STATES: [&str; 4] =
    ["cancelled", "archived", "completed", "exhausted"];
/// Creative states the publish path cannot approve.
const UNPUBLISHABLE_CREATIVE_STATES: [&str; 2] = ["retired", "needs_attention"];

/// What a publish needs before it may touch any state (Brief 13d2). `missing_requirements` lists
/// every reason a publish is refused, so the merchant sees all of them at once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirstBannerReadiness {
    pub has_complete_draft: bool,
    pub has_house_fallback: bool,
    pub kill_switch_active: bool,
    pub campaign_state: Option<String>,
    pub creative_state: Option<String>,
    pub missing_requirements: Vec<String>,
}

impl FirstBannerReadiness {
    pub fn is_ready(&self) -> bool {
        self.missing_requirements.is_empty()
    }
}

#[derive(Debug, sqlx::FromRow)]
struct DraftGate {
    status: String,
    placement_id: Option<i64>,
    sponsor_id: Option<i64>,
    campaign_id: Option<i64>,
    line_item_id: Option<i64>,
    creative_id: Option<i64>,
    desktop_url: String,
    href: String,
    alt_text: String,
}

/// Checks everything a publish of the draft depends on, in one tenant transaction. The House
/// fallback query mirrors the compile rule in `crates/workers/src/publisher.rs`: a placement only
/// ships a House fallback whose line item is not stopped, whose campaign is live and whose creative
/// is publishable.
pub async fn check_first_banner_publish_readiness(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    draft_key: &str,
) -> anyhow::Result<FirstBannerReadiness> {
    let tenant = tenant_id.as_i64();
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let mut missing = Vec::new();

    let kill_switch: Option<bool> =
        sqlx::query_scalar("SELECT kill_switch FROM shops WHERE tenant_id = $1 AND id = $2")
            .bind(tenant)
            .bind(shop_id)
            .fetch_optional(&mut *tx)
            .await
            .context("load shop for publish readiness")?;
    let kill_switch_active = kill_switch.unwrap_or(false);
    match kill_switch {
        None => missing.push(SHOP_MISSING_REQUIREMENT.to_string()),
        Some(true) => missing.push(KILL_SWITCH_REQUIREMENT.to_string()),
        Some(false) => {}
    }

    let draft: Option<DraftGate> = sqlx::query_as(
        "SELECT status, placement_id, sponsor_id, campaign_id, line_item_id, creative_id, \
         desktop_url, href, alt_text FROM first_banner_drafts \
         WHERE tenant_id = $1 AND shop_id = $2 AND draft_key = $3",
    )
    .bind(tenant)
    .bind(shop_id)
    .bind(draft_key)
    .fetch_optional(&mut *tx)
    .await
    .context("load draft for publish readiness")?;

    let has_complete_draft = draft.as_ref().is_some_and(|draft| {
        draft.status == "ready_to_publish"
            && draft.placement_id.is_some()
            && draft.sponsor_id.is_some()
            && draft.campaign_id.is_some()
            && draft.line_item_id.is_some()
            && draft.creative_id.is_some()
            && !draft.desktop_url.is_empty()
            && !draft.href.is_empty()
            && !draft.alt_text.is_empty()
    });
    if !has_complete_draft {
        missing.push(DRAFT_REQUIREMENT.to_string());
    }

    let mut campaign_state = None;
    if let Some(campaign_id) = draft.as_ref().and_then(|draft| draft.campaign_id) {
        let state: Option<String> = sqlx::query_scalar(
            "SELECT state FROM campaigns WHERE tenant_id = $1 AND id = $2 AND shop_id = $3",
        )
        .bind(tenant)
        .bind(campaign_id)
        .bind(shop_id)
        .fetch_optional(&mut *tx)
        .await
        .context("load draft campaign state")?;
        match state {
            None => missing.push(CAMPAIGN_MISSING_REQUIREMENT.to_string()),
            Some(state) => {
                if UNPUBLISHABLE_CAMPAIGN_STATES.contains(&state.as_str()) {
                    missing.push(format!(
                        "The banner's campaign is {state} and cannot go live again; save the banner as a new draft."
                    ));
                }
                campaign_state = Some(state);
            }
        }
    }

    let mut creative_state = None;
    if let Some(creative_id) = draft.as_ref().and_then(|draft| draft.creative_id) {
        let state: Option<String> =
            sqlx::query_scalar("SELECT state FROM creatives WHERE tenant_id = $1 AND id = $2")
                .bind(tenant)
                .bind(creative_id)
                .fetch_optional(&mut *tx)
                .await
                .context("load draft creative state")?;
        if let Some(state) = state {
            if UNPUBLISHABLE_CREATIVE_STATES.contains(&state.as_str()) {
                missing.push(format!(
                    "The banner image is {state} and cannot be published; save a new draft with a fresh image."
                ));
            }
            creative_state = Some(state);
        }
    }

    let mut has_house_fallback = false;
    if let Some(placement_id) = draft.as_ref().and_then(|draft| draft.placement_id) {
        has_house_fallback = sqlx::query_scalar(
            "SELECT EXISTS (\
               SELECT 1 FROM line_items li \
               JOIN campaigns c ON c.id = li.campaign_id AND c.tenant_id = li.tenant_id \
               JOIN creatives cr ON cr.line_item_id = li.id AND cr.tenant_id = li.tenant_id \
               WHERE li.tenant_id = $1 AND li.placement_id = $2 \
                 AND li.state NOT IN ('paused', 'exhausted', 'archived', 'retired') \
                 AND li.pacing_probability > 0 \
                 AND c.kind = 'house' AND c.state = 'live' \
                 AND cr.state IN ('approved', 'in_use'))",
        )
        .bind(tenant)
        .bind(placement_id)
        .fetch_one(&mut *tx)
        .await
        .context("check house fallback for publish readiness")?;
        if !has_house_fallback {
            missing.push(HOUSE_FALLBACK_REQUIREMENT.to_string());
        }
    }

    tx.commit()
        .await
        .context("commit publish readiness check")?;

    Ok(FirstBannerReadiness {
        has_complete_draft,
        has_house_fallback,
        kill_switch_active,
        campaign_state,
        creative_state,
        missing_requirements: missing,
    })
}

pub async fn list_first_banner_drafts_for_shop(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
) -> anyhow::Result<Vec<FirstBannerDraftRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let rows = sqlx::query_as::<_, FirstBannerDraftRow>(concat!(
        "SELECT ",
        draft_columns!(),
        " FROM first_banner_drafts \
         WHERE tenant_id = $1 AND shop_id = $2 ORDER BY updated_at DESC, id DESC"
    ))
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .fetch_all(&mut *tx)
    .await
    .context("list first banner drafts")?;
    tx.commit()
        .await
        .context("commit list first banner drafts")?;
    Ok(rows)
}

/// Saves the draft and everything it points at in one transaction. The shop row lock serializes
/// first-time creation; the draft row lock serializes every later save of the same draft.
pub async fn save_first_banner_draft(
    pool: &PgPool,
    tenant_id: TenantId,
    input: &SaveFirstBannerDraftInput,
) -> anyhow::Result<FirstBannerDraftRow> {
    let draft_key = input.draft_key.trim();
    if draft_key.is_empty() {
        return Err(rejected("draft_key", "draft key is required"));
    }
    let tenant = tenant_id.as_i64();
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;

    let shop_currency: Option<String> = sqlx::query_scalar(
        "SELECT currency FROM shops WHERE tenant_id = $1 AND id = $2 FOR UPDATE",
    )
    .bind(tenant)
    .bind(input.shop_id)
    .fetch_optional(&mut *tx)
    .await
    .context("lock shop for first banner draft")?;
    let shop_currency = shop_currency.ok_or_else(|| rejected("shop_id", "shop not found"))?;
    if shop_currency.trim() != input.currency {
        return Err(rejected("currency", "amounts must use the shop's currency"));
    }

    let existing = sqlx::query_as::<_, FirstBannerDraftRow>(concat!(
        "SELECT ",
        draft_columns!(),
        " FROM first_banner_drafts \
         WHERE tenant_id = $1 AND shop_id = $2 AND draft_key = $3 FOR UPDATE"
    ))
    .bind(tenant)
    .bind(input.shop_id)
    .bind(draft_key)
    .fetch_optional(&mut *tx)
    .await
    .context("lock first banner draft")?;

    let existing_placement_id = existing.as_ref().and_then(|row| row.placement_id);
    let existing_sponsor_id = existing.as_ref().and_then(|row| row.sponsor_id);
    let existing_sponsor_name = existing
        .as_ref()
        .map(|row| row.sponsor_name.clone())
        .unwrap_or_default();
    let existing_campaign_id = existing.as_ref().and_then(|row| row.campaign_id);
    let existing_line_item_id = existing.as_ref().and_then(|row| row.line_item_id);
    let existing_creative_id = existing.as_ref().and_then(|row| row.creative_id);

    let placement_id = match input.existing_placement_id {
        Some(placement_id) => {
            verify_placement_in_shop(&mut tx, tenant, input.shop_id, placement_id).await?;
            placement_id
        }
        None => match find_guided_placement(&mut tx, tenant, input.shop_id, existing_placement_id)
            .await?
        {
            Some((placement_id, format)) => {
                if format != input.placement_preset {
                    sqlx::query(
                        "UPDATE placements SET format = $3, anchor = $4 \
                         WHERE tenant_id = $1 AND shop_id = $2 AND id = $5",
                    )
                    .bind(tenant)
                    .bind(input.shop_id)
                    .bind(&input.placement_preset)
                    .bind(guided_anchor(&input.placement_preset))
                    .bind(placement_id)
                    .execute(&mut *tx)
                    .await
                    .context("update guided placement format")?;
                }
                placement_id
            }
            None => insert_guided_placement(&mut tx, tenant, input).await?,
        },
    };

    let name = input.sponsor_name.trim();
    let sponsor_id = match input.existing_sponsor_id {
        Some(sponsor_id) => {
            if sponsors::get_sponsor_for_shop_in_tx(&mut tx, tenant_id, input.shop_id, sponsor_id)
                .await?
                .is_none()
            {
                return Err(rejected(
                    "sponsor_id",
                    "sponsor does not belong to this shop",
                ));
            }
            Some(sponsor_id)
        }
        None => {
            let untouched = match existing_sponsor_id {
                Some(sponsor_id) => {
                    draft_sponsor_untouched(
                        &mut tx,
                        tenant,
                        input.shop_id,
                        sponsor_id,
                        &existing_sponsor_name,
                    )
                    .await?
                }
                None => false,
            };
            match existing_sponsor_id {
                Some(sponsor_id) if name.is_empty() || name == existing_sponsor_name => {
                    Some(sponsor_id)
                }
                Some(sponsor_id) if untouched => {
                    sqlx::query(
                        "UPDATE sponsors SET name = $4, advertiser_name = $4, payer_name = $4 \
                         WHERE tenant_id = $1 AND shop_id = $2 AND id = $3",
                    )
                    .bind(tenant)
                    .bind(input.shop_id)
                    .bind(sponsor_id)
                    .bind(name)
                    .execute(&mut *tx)
                    .await
                    .context("rename draft sponsor")?;
                    Some(sponsor_id)
                }
                _ if !name.is_empty() => Some(
                    sponsors::create_sponsor_in_tx(
                        &mut tx,
                        tenant_id,
                        &sponsors::NewSponsor {
                            shop_id: input.shop_id,
                            name: name.to_string(),
                            advertiser_name: name.to_string(),
                            payer_name: name.to_string(),
                        },
                    )
                    .await?,
                ),
                _ => None,
            }
        }
    };

    let campaign_terms = match (
        sponsor_id,
        input.cpm_minor,
        input.budget_minor,
        input.starts_at,
        input.ends_at,
    ) {
        (Some(sponsor_id), Some(cpm), Some(budget), Some(starts_at), Some(ends_at))
            if cpm > 0 && budget > 0 && !input.campaign_name.trim().is_empty() =>
        {
            Some(CampaignTerms {
                sponsor_id,
                name: input.campaign_name.trim().to_string(),
                cpm_minor: cpm,
                budget_minor: budget,
                starts_at,
                ends_at,
            })
        }
        _ => None,
    };
    let campaign_id = match (campaign_terms.as_ref(), existing_campaign_id) {
        (Some(terms), Some(campaign_id)) => {
            let updated = sqlx::query(
                "UPDATE campaigns SET name = $4, sponsor_id = $5, budget_minor = $6, \
                 unit_rate_minor = $7, currency = $8, starts_at = $9, ends_at = $10 \
                 WHERE tenant_id = $1 AND shop_id = $2 AND id = $3 AND state = 'draft'",
            )
            .bind(tenant)
            .bind(input.shop_id)
            .bind(campaign_id)
            .bind(&terms.name)
            .bind(terms.sponsor_id)
            .bind(terms.budget_minor)
            .bind(terms.cpm_minor)
            .bind(&input.currency)
            .bind(terms.starts_at)
            .bind(terms.ends_at)
            .execute(&mut *tx)
            .await
            .context("update draft campaign")?
            .rows_affected();
            if updated == 0 {
                return Err(rejected(
                    "campaign_name",
                    "this banner's campaign is no longer a draft; start a new draft to change it",
                ));
            }
            Some(campaign_id)
        }
        (Some(terms), None) => Some(insert_campaign(&mut tx, tenant_id, input, terms).await?),
        (None, existing) => existing,
    };

    let line_item_id = match (campaign_id, existing_line_item_id) {
        (Some(campaign_id), Some(line_item_id)) => {
            sqlx::query(
                "UPDATE line_items SET campaign_id = $3, placement_id = $4 \
                 WHERE tenant_id = $1 AND id = $2",
            )
            .bind(tenant)
            .bind(line_item_id)
            .bind(campaign_id)
            .bind(placement_id)
            .execute(&mut *tx)
            .await
            .context("update draft line item")?;
            Some(line_item_id)
        }
        (Some(campaign_id), None) => {
            Some(insert_line_item(&mut tx, tenant, campaign_id, placement_id).await?)
        }
        (None, existing) => existing,
    };

    let creative_ready = !input.content_hash.is_empty()
        && !input.desktop_url.is_empty()
        && !input.href.is_empty()
        && !input.alt_text.is_empty();
    let creative_id = match (line_item_id, creative_ready) {
        (Some(line_item_id), true) => {
            if !input.href.starts_with("https://") {
                return Err(rejected("href", "the destination must be an https:// link"));
            }
            validate_safe_href(&input.href).map_err(|error| rejected("href", error.to_string()))?;
            let asset_urls = json!({
                "desktop": input.desktop_url,
                "tablet": input.tablet_url,
                "mobile": input.mobile_url,
                "focal": [round4(input.focal_x), round4(input.focal_y)],
            });
            match existing_creative_id {
                Some(creative_id) => {
                    sqlx::query(
                        "UPDATE creatives SET content_hash = $3, asset_urls = $4, href = $5, \
                         alt_text = $6 WHERE tenant_id = $1 AND id = $2",
                    )
                    .bind(tenant)
                    .bind(creative_id)
                    .bind(&input.content_hash)
                    .bind(&asset_urls)
                    .bind(&input.href)
                    .bind(&input.alt_text)
                    .execute(&mut *tx)
                    .await
                    .context("update draft creative")?;
                    Some(creative_id)
                }
                None => {
                    Some(insert_creative(&mut tx, tenant, line_item_id, input, &asset_urls).await?)
                }
            }
        }
        _ => existing_creative_id,
    };

    let publishable = input.ready_to_publish
        && campaign_terms.is_some()
        && campaign_id.is_some()
        && line_item_id.is_some()
        && creative_id.is_some();
    let status = if publishable {
        "ready_to_publish"
    } else {
        "draft"
    };

    let row = sqlx::query_as::<_, FirstBannerDraftRow>(concat!(
        "INSERT INTO first_banner_drafts (tenant_id, shop_id, draft_key, placement_preset, \
         placement_id, sponsor_id, campaign_id, line_item_id, creative_id, campaign_name, \
         sponsor_name, flight_start_local, flight_end_local, starts_at, ends_at, cpm_minor, \
         budget_minor, currency, href, alt_text, focal_x, focal_y, advanced_override, \
         desktop_url, tablet_url, mobile_url, content_hash, status) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, \
         $18, $19, $20, $21, $22, $23, $24, $25, $26, $27, $28) \
         ON CONFLICT (tenant_id, shop_id, draft_key) DO UPDATE SET \
           placement_preset = EXCLUDED.placement_preset, \
           placement_id = EXCLUDED.placement_id, \
           sponsor_id = EXCLUDED.sponsor_id, \
           campaign_id = EXCLUDED.campaign_id, \
           line_item_id = EXCLUDED.line_item_id, \
           creative_id = EXCLUDED.creative_id, \
           campaign_name = EXCLUDED.campaign_name, \
           sponsor_name = EXCLUDED.sponsor_name, \
           flight_start_local = EXCLUDED.flight_start_local, \
           flight_end_local = EXCLUDED.flight_end_local, \
           starts_at = EXCLUDED.starts_at, \
           ends_at = EXCLUDED.ends_at, \
           cpm_minor = EXCLUDED.cpm_minor, \
           budget_minor = EXCLUDED.budget_minor, \
           currency = EXCLUDED.currency, \
           href = EXCLUDED.href, \
           alt_text = EXCLUDED.alt_text, \
           focal_x = EXCLUDED.focal_x, \
           focal_y = EXCLUDED.focal_y, \
           advanced_override = EXCLUDED.advanced_override, \
           desktop_url = EXCLUDED.desktop_url, \
           tablet_url = EXCLUDED.tablet_url, \
           mobile_url = EXCLUDED.mobile_url, \
           content_hash = EXCLUDED.content_hash, \
           status = EXCLUDED.status, \
           updated_at = NOW() \
         RETURNING ",
        draft_columns!()
    ))
    .bind(tenant)
    .bind(input.shop_id)
    .bind(draft_key)
    .bind(&input.placement_preset)
    .bind(placement_id)
    .bind(sponsor_id)
    .bind(campaign_id)
    .bind(line_item_id)
    .bind(creative_id)
    .bind(input.campaign_name.trim())
    .bind(input.sponsor_name.trim())
    .bind(&input.flight_start_local)
    .bind(&input.flight_end_local)
    .bind(input.starts_at)
    .bind(input.ends_at)
    .bind(input.cpm_minor)
    .bind(input.budget_minor)
    .bind(&input.currency)
    .bind(&input.href)
    .bind(&input.alt_text)
    .bind(input.focal_x)
    .bind(input.focal_y)
    .bind(input.advanced_override)
    .bind(&input.desktop_url)
    .bind(&input.tablet_url)
    .bind(&input.mobile_url)
    .bind(&input.content_hash)
    .bind(status)
    .fetch_one(&mut *tx)
    .await
    .context("save first banner draft")?;

    tx.commit().await.context("commit first banner draft")?;
    Ok(row)
}

struct CampaignTerms {
    sponsor_id: i64,
    name: String,
    cpm_minor: i64,
    budget_minor: i64,
    starts_at: DateTime<Utc>,
    ends_at: DateTime<Utc>,
}

fn guided_anchor(preset: &str) -> Value {
    json!({ "preset": preset, "guided": true })
}

async fn verify_placement_in_shop(
    tx: &mut Transaction<'_, Postgres>,
    tenant: i64,
    shop_id: i64,
    placement_id: i64,
) -> anyhow::Result<()> {
    let found: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM placements WHERE tenant_id = $1 AND shop_id = $2 AND id = $3",
    )
    .bind(tenant)
    .bind(shop_id)
    .bind(placement_id)
    .fetch_optional(&mut **tx)
    .await
    .context("verify placement for shop")?;
    found
        .map(|_| ())
        .ok_or_else(|| rejected("placement_id", "placement does not belong to this shop"))
}

/// A draft may rename its sponsor only while that sponsor still carries the exact name the draft
/// gave it. Once a merchant has edited its advertiser or payer, or it was picked from the list, the
/// record is theirs and a new name creates a new sponsor instead.
async fn draft_sponsor_untouched(
    tx: &mut Transaction<'_, Postgres>,
    tenant: i64,
    shop_id: i64,
    sponsor_id: i64,
    draft_name: &str,
) -> anyhow::Result<bool> {
    if draft_name.is_empty() {
        return Ok(false);
    }
    let untouched: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM sponsors WHERE tenant_id = $1 AND shop_id = $2 AND id = $3 \
         AND name = $4 AND advertiser_name = $4 AND payer_name = $4)",
    )
    .bind(tenant)
    .bind(shop_id)
    .bind(sponsor_id)
    .bind(draft_name)
    .fetch_one(&mut **tx)
    .await
    .context("check draft sponsor")?;
    Ok(untouched)
}

/// Only a placement this flow created (marked `guided` in its anchor) may be rewritten by a resumed
/// draft. A merchant's own placement that the draft once pointed at is left untouched.
async fn find_guided_placement(
    tx: &mut Transaction<'_, Postgres>,
    tenant: i64,
    shop_id: i64,
    placement_id: Option<i64>,
) -> anyhow::Result<Option<(i64, String)>> {
    let Some(placement_id) = placement_id else {
        return Ok(None);
    };
    let row: Option<(i64, String)> = sqlx::query_as(
        "SELECT id, format FROM placements \
         WHERE tenant_id = $1 AND shop_id = $2 AND id = $3 AND anchor->>'guided' = 'true' \
         FOR UPDATE",
    )
    .bind(tenant)
    .bind(shop_id)
    .bind(placement_id)
    .fetch_optional(&mut **tx)
    .await
    .context("load guided placement")?;
    Ok(row)
}

async fn insert_guided_placement(
    tx: &mut Transaction<'_, Postgres>,
    tenant: i64,
    input: &SaveFirstBannerDraftInput,
) -> anyhow::Result<i64> {
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO placements (tenant_id, shop_id, format, page_types, anchor, rules) \
         VALUES ($1, $2, $3, $4, $5, $6) RETURNING id",
    )
    .bind(tenant)
    .bind(input.shop_id)
    .bind(&input.placement_preset)
    .bind(json!(["home"]))
    .bind(guided_anchor(&input.placement_preset))
    .bind(json!({
        "aspect_desktop": "21:9",
        "aspect_tablet": "16:9",
        "aspect_mobile": "4:5",
    }))
    .fetch_one(&mut **tx)
    .await
    .context("create guided placement")?;
    Ok(id)
}

async fn insert_campaign(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: TenantId,
    input: &SaveFirstBannerDraftInput,
    terms: &CampaignTerms,
) -> anyhow::Result<i64> {
    let campaign_id = campaigns::create_campaign_in_tx(
        tx,
        tenant_id,
        &campaigns::NewCampaign {
            shop_id: input.shop_id,
            sponsor_id: Some(terms.sponsor_id),
            name: terms.name.clone(),
            kind: "sponsor".to_string(),
            pricing_model: "cpm".to_string(),
            budget_minor: terms.budget_minor,
            unit_rate_minor: terms.cpm_minor,
            currency: input.currency.clone(),
            overall_goal: None,
            daily_goal: None,
            paced: false,
        },
    )
    .await?;
    sqlx::query(
        "UPDATE campaigns SET starts_at = $3, ends_at = $4 WHERE tenant_id = $1 AND id = $2",
    )
    .bind(tenant_id.as_i64())
    .bind(campaign_id)
    .bind(terms.starts_at)
    .bind(terms.ends_at)
    .execute(&mut **tx)
    .await
    .context("set draft campaign flight")?;
    Ok(campaign_id)
}

async fn insert_line_item(
    tx: &mut Transaction<'_, Postgres>,
    tenant: i64,
    campaign_id: i64,
    placement_id: i64,
) -> anyhow::Result<i64> {
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO line_items (tenant_id, campaign_id, placement_id, tier, weight, targeting, \
         frequency_cap, uses_visitor_data) \
         VALUES ($1, $2, $3, 2, 100, '{}'::jsonb, NULL, FALSE) RETURNING id",
    )
    .bind(tenant)
    .bind(campaign_id)
    .bind(placement_id)
    .fetch_one(&mut **tx)
    .await
    .context("create draft line item")?;
    Ok(id)
}

/// `banner_image` is the only creative kind the `creatives.kind` CHECK accepts for a banner.
async fn insert_creative(
    tx: &mut Transaction<'_, Postgres>,
    tenant: i64,
    line_item_id: i64,
    input: &SaveFirstBannerDraftInput,
    asset_urls: &Value,
) -> anyhow::Result<i64> {
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO creatives (tenant_id, line_item_id, kind, content_hash, asset_urls, href, \
         alt_text) VALUES ($1, $2, 'banner_image', $3, $4, $5, $6) RETURNING id",
    )
    .bind(tenant)
    .bind(line_item_id)
    .bind(&input.content_hash)
    .bind(asset_urls)
    .bind(&input.href)
    .bind(&input.alt_text)
    .fetch_one(&mut **tx)
    .await
    .context("create draft creative")?;
    Ok(id)
}

fn round4(value: f32) -> f64 {
    (f64::from(value) * 10_000.0).round() / 10_000.0
}
