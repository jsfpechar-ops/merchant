//! Tenant-scoped Postgres repositories.
//!
//! Every function takes `tenant_id: TenantId` explicitly, runs inside
//! [`crate::begin_tenant_tx`] (which sets `app.tenant_id` for RLS) and repeats
//! `tenant_id = $1` in SQL — the two-layer defence required by `AGENTS.md` §4.

pub mod audit;
pub mod auth;
pub mod billing;
pub mod campaigns;
pub mod connectors;
pub mod creatives;
pub mod first_banner_drafts;
pub mod invoices;
pub mod line_items;
pub mod orders;
pub mod outbox;
pub mod placements;
pub mod privacy;
pub mod products;
pub mod publishes;
pub mod reports;
pub mod shops;
pub mod sponsors;
pub mod subscriptions;
pub mod traffic_quality;

use anyhow::Context;
use sc_core::state_machines::{OutboxEntry, StateTransitionRecord};
use sc_core::TenantId;
use sqlx::{Postgres, Transaction};

/// Appends an immutable state-transition row inside the caller's transaction, so a state
/// change and its history commit or roll back together.
pub async fn write_state_transition(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: TenantId,
    record: &StateTransitionRecord,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO state_transitions \
         (tenant_id, entity_type, entity_id, from_state, to_state, event, actor, reason, created_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(tenant_id.as_i64())
    .bind(&record.entity_type)
    .bind(&record.entity_id)
    .bind(&record.from_state)
    .bind(&record.to_state)
    .bind(&record.event)
    .bind(&record.actor)
    .bind(record.reason.as_deref())
    .bind(record.at)
    .execute(&mut **tx)
    .await
    .context("write state transition")?;
    Ok(())
}

/// Enqueues a transactional outbox row; the worker dispatcher publishes it to NATS later.
pub async fn enqueue_outbox(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: TenantId,
    entry: &OutboxEntry,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO outbox (id, tenant_id, topic, idempotency_key, payload, created_at) \
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(entry.id)
    .bind(tenant_id.as_i64())
    .bind(&entry.topic)
    .bind(&entry.idempotency_key)
    .bind(&entry.payload)
    .bind(entry.created_at)
    .execute(&mut **tx)
    .await
    .context("enqueue outbox row")?;
    Ok(())
}
