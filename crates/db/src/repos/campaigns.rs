//! Campaign repository, including the optimistic-locked state machine.

use crate::repos::sponsors;
use anyhow::Context;
use chrono::Utc;
use sc_core::state_machines::{CampaignEvent, CampaignState, StateTransitionRecord};
use sc_core::TenantId;
use sqlx::PgPool;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct CampaignRow {
    pub id: i64,
    pub tenant_id: i64,
    pub shop_id: i64,
    pub sponsor_id: Option<i64>,
    pub name: String,
    pub kind: String,
    pub pricing_model: String,
    pub budget_minor: i64,
    pub unit_rate_minor: i64,
    pub currency: String,
    pub overall_goal: Option<i64>,
    pub daily_goal: Option<i64>,
    pub paced: bool,
    pub state: String,
    pub state_version: i64,
}

#[derive(Debug, Clone)]
pub struct NewCampaign {
    pub shop_id: i64,
    pub sponsor_id: Option<i64>,
    pub name: String,
    pub kind: String,
    pub pricing_model: String,
    pub budget_minor: i64,
    pub unit_rate_minor: i64,
    pub currency: String,
    pub overall_goal: Option<i64>,
    pub daily_goal: Option<i64>,
    pub paced: bool,
}

pub fn parse_campaign_state(raw: &str) -> anyhow::Result<CampaignState> {
    Ok(match raw {
        "draft" => CampaignState::Draft,
        "in_review" | "inreview" => CampaignState::InReview,
        "scheduled" => CampaignState::Scheduled,
        "live" => CampaignState::Live,
        "paused" => CampaignState::Paused,
        "exhausted" => CampaignState::Exhausted,
        "completed" => CampaignState::Completed,
        "cancelled" | "canceled" => CampaignState::Cancelled,
        "archived" => CampaignState::Archived,
        other => anyhow::bail!("unknown campaign state `{other}`"),
    })
}

#[derive(Debug)]
pub struct CreatedSponsoredCampaign {
    pub campaign_id: i64,
    pub sponsor: sponsors::SponsorRow,
}

#[derive(Debug)]
pub enum SponsoredCampaignError {
    SponsorNotFound,
    SponsorMissingDisclosure,
    Db(anyhow::Error),
}

pub async fn create_campaign(
    pool: &PgPool,
    tenant_id: TenantId,
    new_campaign: &NewCampaign,
) -> anyhow::Result<i64> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let id = create_campaign_in_tx(&mut tx, tenant_id, new_campaign).await?;
    tx.commit().await.context("commit create campaign")?;
    Ok(id)
}

pub async fn create_campaign_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    tenant_id: TenantId,
    new_campaign: &NewCampaign,
) -> anyhow::Result<i64> {
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO campaigns \
         (tenant_id, shop_id, sponsor_id, name, kind, pricing_model, budget_minor, \
          unit_rate_minor, currency, overall_goal, daily_goal, paced) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) RETURNING id",
    )
    .bind(tenant_id.as_i64())
    .bind(new_campaign.shop_id)
    .bind(new_campaign.sponsor_id)
    .bind(&new_campaign.name)
    .bind(&new_campaign.kind)
    .bind(&new_campaign.pricing_model)
    .bind(new_campaign.budget_minor)
    .bind(new_campaign.unit_rate_minor)
    .bind(&new_campaign.currency)
    .bind(new_campaign.overall_goal)
    .bind(new_campaign.daily_goal)
    .bind(new_campaign.paced)
    .fetch_one(&mut **tx)
    .await
    .context("create campaign")?;
    Ok(id)
}

/// Links a new sponsored campaign to a sponsor that already exists on the same shop. The sponsor
/// row is the disclosure source of truth, so form text never replaces its advertiser or payer.
pub async fn create_campaign_with_existing_sponsor(
    pool: &PgPool,
    tenant_id: TenantId,
    sponsor_id: i64,
    new_campaign: &NewCampaign,
) -> Result<CreatedSponsoredCampaign, SponsoredCampaignError> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id)
        .await
        .map_err(SponsoredCampaignError::Db)?;

    let sponsor =
        sponsors::get_sponsor_for_shop_in_tx(&mut tx, tenant_id, new_campaign.shop_id, sponsor_id)
            .await
            .map_err(SponsoredCampaignError::Db)?
            .ok_or(SponsoredCampaignError::SponsorNotFound)?;

    if sponsor.advertiser_name.trim().is_empty() || sponsor.payer_name.trim().is_empty() {
        return Err(SponsoredCampaignError::SponsorMissingDisclosure);
    }

    let linked = NewCampaign {
        sponsor_id: Some(sponsor.id),
        ..new_campaign.clone()
    };
    let campaign_id = create_campaign_in_tx(&mut tx, tenant_id, &linked)
        .await
        .map_err(SponsoredCampaignError::Db)?;
    tx.commit()
        .await
        .context("commit create sponsored campaign")
        .map_err(SponsoredCampaignError::Db)?;

    Ok(CreatedSponsoredCampaign {
        campaign_id,
        sponsor,
    })
}

/// Inserts the sponsor and its campaign in one transaction. If the campaign insert fails, the
/// sponsor insert rolls back with it, so no orphan sponsor is ever committed.
pub async fn create_campaign_with_new_sponsor(
    pool: &PgPool,
    tenant_id: TenantId,
    new_sponsor: &sponsors::NewSponsor,
    new_campaign: &NewCampaign,
) -> anyhow::Result<CreatedSponsoredCampaign> {
    if new_sponsor.advertiser_name.trim().is_empty() || new_sponsor.payer_name.trim().is_empty() {
        anyhow::bail!("a new sponsor needs a non-empty advertiser and payer");
    }

    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let sponsor_id = sponsors::create_sponsor_in_tx(&mut tx, tenant_id, new_sponsor).await?;
    let linked = NewCampaign {
        sponsor_id: Some(sponsor_id),
        ..new_campaign.clone()
    };
    let campaign_id = create_campaign_in_tx(&mut tx, tenant_id, &linked).await?;
    tx.commit()
        .await
        .context("commit create sponsor campaign")?;

    Ok(CreatedSponsoredCampaign {
        campaign_id,
        sponsor: sponsors::SponsorRow {
            id: sponsor_id,
            tenant_id: tenant_id.as_i64(),
            shop_id: new_sponsor.shop_id,
            name: new_sponsor.name.clone(),
            advertiser_name: new_sponsor.advertiser_name.clone(),
            payer_name: new_sponsor.payer_name.clone(),
        },
    })
}

pub async fn list_campaigns(
    pool: &PgPool,
    tenant_id: TenantId,
) -> anyhow::Result<Vec<CampaignRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let rows = sqlx::query_as::<_, CampaignRow>(
        "SELECT id, tenant_id, shop_id, sponsor_id, name, kind, pricing_model, budget_minor, \
         unit_rate_minor, currency, overall_goal, daily_goal, paced, state, state_version \
         FROM campaigns WHERE tenant_id = $1 ORDER BY id",
    )
    .bind(tenant_id.as_i64())
    .fetch_all(&mut *tx)
    .await
    .context("list campaigns")?;
    tx.commit().await.context("commit list campaigns")?;
    Ok(rows)
}

/// Campaigns for a single sponsor. The `sponsor_id` predicate is part of the SQL, so a sponsor
/// session cannot widen it (`05b`).
pub async fn list_campaigns_for_sponsor(
    pool: &PgPool,
    tenant_id: TenantId,
    sponsor_id: i64,
) -> anyhow::Result<Vec<CampaignRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let rows = sqlx::query_as::<_, CampaignRow>(
        "SELECT id, tenant_id, shop_id, sponsor_id, name, kind, pricing_model, budget_minor, \
         unit_rate_minor, currency, overall_goal, daily_goal, paced, state, state_version \
         FROM campaigns WHERE tenant_id = $1 AND sponsor_id = $2 ORDER BY id",
    )
    .bind(tenant_id.as_i64())
    .bind(sponsor_id)
    .fetch_all(&mut *tx)
    .await
    .context("list campaigns for sponsor")?;
    tx.commit().await.context("commit list sponsor campaigns")?;
    Ok(rows)
}

pub async fn get_campaign(
    pool: &PgPool,
    tenant_id: TenantId,
    campaign_id: i64,
) -> anyhow::Result<Option<CampaignRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let row = sqlx::query_as::<_, CampaignRow>(
        "SELECT id, tenant_id, shop_id, sponsor_id, name, kind, pricing_model, budget_minor, \
         unit_rate_minor, currency, overall_goal, daily_goal, paced, state, state_version \
         FROM campaigns WHERE tenant_id = $1 AND id = $2",
    )
    .bind(tenant_id.as_i64())
    .bind(campaign_id)
    .fetch_optional(&mut *tx)
    .await
    .context("get campaign")?;
    tx.commit().await.context("commit get campaign")?;
    Ok(row)
}

/// Applies a state-machine event with an optimistic lock and writes the audit row in the
/// same transaction, so history can never disagree with the current state.
pub async fn transition_campaign_state(
    pool: &PgPool,
    tenant_id: TenantId,
    campaign_id: i64,
    event: CampaignEvent,
    actor: &str,
) -> anyhow::Result<(CampaignState, CampaignState)> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let current: Option<(String, i64)> = sqlx::query_as(
        "SELECT state, state_version FROM campaigns WHERE tenant_id = $1 AND id = $2",
    )
    .bind(tenant_id.as_i64())
    .bind(campaign_id)
    .fetch_optional(&mut *tx)
    .await
    .context("load campaign state")?;

    let (state_text, version) =
        current.ok_or_else(|| anyhow::anyhow!("campaign {campaign_id} not found"))?;
    let from = parse_campaign_state(&state_text)?;
    let to = from.transition(event)?;

    let changed = sqlx::query(
        "UPDATE campaigns SET state = $3, state_version = state_version + 1, \
         state_changed_at = NOW() WHERE id = $1 AND tenant_id = $2 AND state_version = $4",
    )
    .bind(campaign_id)
    .bind(tenant_id.as_i64())
    .bind(to.as_str())
    .bind(version)
    .execute(&mut *tx)
    .await
    .context("update campaign state")?
    .rows_affected();

    if changed == 0 {
        anyhow::bail!("campaign {campaign_id} was modified concurrently (stale state_version)");
    }

    crate::repos::write_state_transition(
        &mut tx,
        tenant_id,
        &StateTransitionRecord {
            entity_type: "campaign".to_string(),
            entity_id: campaign_id.to_string(),
            from_state: from.as_str().to_string(),
            to_state: to.as_str().to_string(),
            event: event.as_str().to_string(),
            actor: actor.to_string(),
            reason: None,
            at: Utc::now(),
        },
    )
    .await?;
    tx.commit().await.context("commit campaign transition")?;
    Ok((from, to))
}
