//! Transactional outbox dispatcher and the `publishes.v1.requested` consumer.
//!
//! A publish request commits together with its outbox row, so a crash can never lose the
//! request. The dispatcher publishes it to JetStream with the row's idempotency key as
//! `Nats-Msg-Id`, and only marks it published after JetStream acknowledges.

use crate::catalog_drift::PlatformPublishers;
use crate::publisher::{compile_and_publish_with_platforms, CdnTarget, PublishOutcome};
use anyhow::Context;
use async_nats::jetstream::{self, consumer::pull, stream::StorageType, Context as JetStream};
use async_nats::HeaderMap;
use sc_core::limits::{CATALOG_BURST_DEBOUNCE, PUBLISH_DEBOUNCE};
use sc_core::TenantId;
use serde_json::Value;
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use uuid::Uuid;

pub const DEFAULT_EVENTS_STREAM: &str = "WORKER_EVENTS_V1";
pub const PUBLISH_SUBJECT: &str = "publishes.v1.requested";
pub const PUBLISH_CONSUMER: &str = "sc-workers-publish";
pub const OUTBOX_BATCH_LIMIT: i64 = 100;
pub const STREAM_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct OutboxRow {
    pub id: Uuid,
    pub tenant_id: i64,
    pub topic: String,
    pub idempotency_key: String,
    pub payload: Value,
}

pub async fn connect(nats_url: &str) -> anyhow::Result<JetStream> {
    let client = async_nats::connect(nats_url)
        .await
        .with_context(|| format!("connect sc-workers to NATS at {nats_url}"))?;
    Ok(jetstream::new(client))
}

pub async fn ensure_worker_stream(
    js: &JetStream,
    stream_name: &str,
) -> anyhow::Result<jetstream::stream::Stream> {
    js.get_or_create_stream(jetstream::stream::Config {
        name: stream_name.to_string(),
        subjects: vec![PUBLISH_SUBJECT.to_string()],
        max_age: STREAM_MAX_AGE,
        storage: StorageType::File,
        ..Default::default()
    })
    .await
    .context("ensure JetStream worker stream")
}

/// Claims due rows through the `SECURITY DEFINER` helper (the debounce deadline is evaluated in
/// Postgres, so a worker restart loses no timer), dispatches manual publish requests to JetStream
/// and coerces waiting `catalog.v1.dirty` bursts into one publish request per shop.
///
/// The claim transaction stays open until every claimed row is durably handled, so two workers can
/// never dispatch the same row and a failure rolls the claim back for the next tick.
pub async fn dispatch_outbox_once(
    pool: &PgPool,
    js: &JetStream,
    batch_limit: i64,
) -> anyhow::Result<usize> {
    let mut tx = pool.begin().await.context("begin outbox claim")?;
    let rows = sc_db::repos::outbox::claim_due_rows(
        &mut tx,
        PUBLISH_DEBOUNCE,
        CATALOG_BURST_DEBOUNCE,
        batch_limit.clamp(1, OUTBOX_BATCH_LIMIT),
    )
    .await?;

    if rows.is_empty() {
        tx.commit().await.context("commit empty outbox claim")?;
        return Ok(0);
    }

    let publish_rows: Vec<&sc_db::repos::outbox::ClaimedOutboxRow> =
        rows.iter().filter(|row| row.is_publish_request()).collect();

    // Phase 1: hand every publish to NATS, collecting the ack futures without waiting.
    let mut ack_futures = Vec::with_capacity(publish_rows.len());
    for row in &publish_rows {
        let payload = serde_json::to_vec(&row.payload).context("serialize outbox payload")?;
        let mut headers = HeaderMap::new();
        headers.insert("Nats-Msg-Id", row.idempotency_key.as_str());

        let ack = tokio::time::timeout(
            Duration::from_secs(5),
            js.publish_with_headers(row.topic.clone(), headers, payload.into()),
        )
        .await
        .context("NATS publish timed out")?
        .context("NATS publish failed")?;
        ack_futures.push(ack);
    }

    // Phase 2: await every JetStream ack concurrently, so one slow ack never serialises the batch.
    let ack_results = futures::future::join_all(
        ack_futures
            .into_iter()
            .map(|ack| async move { tokio::time::timeout(Duration::from_secs(5), ack).await }),
    )
    .await;
    for result in ack_results {
        result
            .context("NATS ack timed out")?
            .context("NATS ack failed")?;
    }

    // Phase 3: mark rows published inside the claim transaction, only after every ack landed.
    for row in &publish_rows {
        // A merchant edit preempts and absorbs a waiting 30-second stock timer for the same shop.
        if let Some(shop_id) = row.shop_id() {
            sc_db::repos::outbox::absorb_catalog_dirty(&mut tx, TenantId(row.tenant_id), shop_id)
                .await?;
        }
        sc_db::repos::outbox::mark_published(&mut tx, row.id).await?;
    }

    // `catalog.v1.dirty` is never published to JetStream: the batch becomes a real publish
    // request, which the dispatcher then sends after `PUBLISH_DEBOUNCE`. Both statements share the
    // claim transaction: a second pooled connection would have to wait for the `FOR UPDATE SKIP
    // LOCKED` claim this task already holds.
    for (tenant_id, shop_id) in catalog_batches(&rows) {
        sc_db::repos::publishes::request_publish_in_tx(
            &mut tx,
            TenantId(tenant_id),
            shop_id,
            &serde_json::json!({ "trigger": sc_db::repos::outbox::CATALOG_DIRTY_TOPIC }),
            "sc-workers:catalog",
        )
        .await
        .context("coerce catalog dirty batch into a publish request")?;
        sc_db::repos::outbox::absorb_catalog_dirty(&mut tx, TenantId(tenant_id), shop_id).await?;
    }

    let handled = rows.len();
    tx.commit().await.context("commit dispatched outbox rows")?;
    Ok(handled)
}

/// One entry per `(tenant_id, shop_id)` so a burst of 500 webhooks compiles the shop once.
fn catalog_batches(rows: &[sc_db::repos::outbox::ClaimedOutboxRow]) -> Vec<(i64, i64)> {
    let mut batches: Vec<(i64, i64)> = Vec::new();
    for row in rows.iter().filter(|row| row.is_catalog_dirty()) {
        if let Some(shop_id) = row.shop_id() {
            if !batches.contains(&(row.tenant_id, shop_id)) {
                batches.push((row.tenant_id, shop_id));
            }
        }
    }
    batches
}

pub async fn run_outbox_loop(
    pool: PgPool,
    js: JetStream,
    interval: Duration,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                match dispatch_outbox_once(&pool, &js, OUTBOX_BATCH_LIMIT).await {
                    Ok(0) => {}
                    Ok(count) => tracing::info!(count, "dispatched outbox rows"),
                    Err(error) => tracing::error!(%error, "outbox dispatch failed"),
                }
            }
            result = shutdown.changed() => {
                if result.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
    }
    tracing::info!("outbox dispatcher stopped");
}

/// Durable pull consumer that turns `publishes.v1.requested` into `compile_and_publish` runs.
pub async fn run_publish_consumer(
    pool: PgPool,
    stream: jetstream::stream::Stream,
    cdn: Arc<dyn CdnTarget>,
    publishers: Option<Arc<PlatformPublishers>>,
    mut shutdown: watch::Receiver<bool>,
) {
    let consumer: jetstream::consumer::Consumer<pull::Config> = match stream
        .get_or_create_consumer(
            PUBLISH_CONSUMER,
            pull::Config {
                durable_name: Some(PUBLISH_CONSUMER.to_string()),
                filter_subject: PUBLISH_SUBJECT.to_string(),
                ack_policy: jetstream::consumer::AckPolicy::Explicit,
                ack_wait: Duration::from_secs(60),
                max_ack_pending: 16,
                max_deliver: 5,
                ..Default::default()
            },
        )
        .await
    {
        Ok(consumer) => consumer,
        Err(error) => {
            tracing::error!(%error, "could not create the publish consumer");
            return;
        }
    };

    loop {
        if *shutdown.borrow() {
            break;
        }

        let mut messages = match consumer.messages().await {
            Ok(messages) => messages,
            Err(error) => {
                tracing::warn!(%error, "publish consumer stream unavailable");
                tokio::time::sleep(Duration::from_millis(500)).await;
                continue;
            }
        };

        loop {
            let next = tokio::select! {
                message = futures::StreamExt::next(&mut messages) => message,
                result = shutdown.changed() => {
                    if result.is_err() || *shutdown.borrow() {
                        return;
                    }
                    continue;
                }
            };

            let message = match next {
                Some(Ok(message)) => message,
                Some(Err(error)) => {
                    tracing::warn!(%error, "publish consumer message error");
                    continue;
                }
                None => break,
            };

            match handle_publish_message_with_platforms(
                &pool,
                cdn.as_ref(),
                publishers.as_deref(),
                &message.payload,
            )
            .await
            {
                Ok(Some(outcome)) => {
                    tracing::info!(?outcome, "publish handled");
                    if let Err(error) = message.ack().await {
                        tracing::warn!(%error, "could not ack publish message");
                    }
                }
                Ok(None) => {
                    if let Err(error) = message.ack().await {
                        tracing::warn!(%error, "could not ack publish message");
                    }
                }
                Err(error) => {
                    let delivered = message.info().map(|info| info.delivered).unwrap_or(1);
                    let unparseable = serde_json::from_slice::<Value>(&message.payload).is_err();
                    if unparseable || delivered >= 5 {
                        // Poison-pill circuit breaker: a payload that never parses, or one that
                        // has already been delivered max_deliver times, is terminated instead of
                        // Nak'd forever. When the ids parsed cleanly, mark the publish failed so
                        // the dashboard does not show it stuck in `requested`.
                        tracing::error!(%error, delivered, "poison publish message; terminating");
                        if let Ok(parsed) = serde_json::from_slice::<Value>(&message.payload) {
                            if let (Some(tenant_id), Some(publish_id)) = (
                                parsed.get("tenant_id").and_then(Value::as_i64),
                                parsed.get("publish_id").and_then(Value::as_i64),
                            ) {
                                mark_publish_failed_best_effort(&pool, tenant_id, publish_id).await;
                            }
                        }
                        let _ = message.ack_with(jetstream::AckKind::Term).await;
                    } else {
                        tracing::error!(%error, delivered, "publish failed; will redeliver");
                        let _ = message
                            .ack_with(jetstream::AckKind::Nak(Some(Duration::from_secs(2))))
                            .await;
                    }
                }
            }
        }
    }
    tracing::info!("publish consumer stopped");
}

async fn mark_publish_failed_best_effort(pool: &PgPool, tenant_id: i64, publish_id: i64) {
    if let Err(error) = sc_db::repos::publishes::exhaust_publish_retries(
        pool,
        TenantId(tenant_id),
        publish_id,
        "sc-workers",
        Some("publish message delivery retries exhausted"),
    )
    .await
    {
        tracing::warn!(%error, publish_id, "could not mark poison publish as failed");
    }
}

/// Parses a `publishes.v1.requested` payload and drives the state machine.
pub async fn handle_publish_message(
    pool: &PgPool,
    cdn: &dyn CdnTarget,
    payload: &[u8],
) -> anyhow::Result<Option<PublishOutcome>> {
    handle_publish_message_with_platforms(pool, cdn, None, payload).await
}

/// [`handle_publish_message`] plus the platform-specific publishers, when supplied.
pub async fn handle_publish_message_with_platforms(
    pool: &PgPool,
    cdn: &dyn CdnTarget,
    publishers: Option<&PlatformPublishers>,
    payload: &[u8],
) -> anyhow::Result<Option<PublishOutcome>> {
    let parsed: Value = serde_json::from_slice(payload).context("parse publish request")?;
    let tenant_id = parsed
        .get("tenant_id")
        .and_then(Value::as_i64)
        .ok_or_else(|| anyhow::anyhow!("publish request has no tenant_id"))?;
    let publish_id = parsed
        .get("publish_id")
        .and_then(Value::as_i64)
        .ok_or_else(|| anyhow::anyhow!("publish request has no publish_id"))?;

    let outcome =
        compile_and_publish_with_platforms(pool, cdn, publishers, TenantId(tenant_id), publish_id)
            .await?;
    Ok(Some(outcome))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subjects_and_stream_names_are_stable() {
        assert_eq!(PUBLISH_SUBJECT, "publishes.v1.requested");
        assert_eq!(PUBLISH_CONSUMER, "sc-workers-publish");
        assert_eq!(DEFAULT_EVENTS_STREAM, "WORKER_EVENTS_V1");
        const { assert!(OUTBOX_BATCH_LIMIT <= 100) };
    }

    #[tokio::test]
    async fn publish_payloads_without_ids_are_rejected() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://user:pass@127.0.0.1:1/db")
            .expect("lazy pool");

        struct NeverCdn;

        #[async_trait::async_trait]
        impl CdnTarget for NeverCdn {
            async fn put_setup(&self, _shop_id: i64, _bytes: &[u8]) -> anyhow::Result<()> {
                anyhow::bail!("must never be called")
            }
            async fn verify_setup_readable(
                &self,
                _shop_id: i64,
                _expected_version: u64,
            ) -> anyhow::Result<()> {
                anyhow::bail!("must never be called")
            }
            async fn put_version(&self, _shop_id: i64, _bytes: &[u8]) -> anyhow::Result<()> {
                anyhow::bail!("must never be called")
            }
        }

        let error = handle_publish_message(&pool, &NeverCdn, br#"{"tenant_id": 1}"#)
            .await
            .expect_err("missing publish_id");
        assert!(error.to_string().contains("publish_id"));

        let error = handle_publish_message(&pool, &NeverCdn, br#"{"publish_id": 4}"#)
            .await
            .expect_err("missing tenant_id");
        assert!(error.to_string().contains("tenant_id"));
    }

    #[tokio::test]
    async fn poison_payloads_are_detected_as_unparseable() {
        // The circuit breaker in `run_publish_consumer` checks `serde_json::from_slice::<Value>`
        // to decide between `AckKind::Term` and `AckKind::Nak`. These assertions pin that check.
        assert!(serde_json::from_slice::<Value>(b"not-json").is_err());
        assert!(serde_json::from_slice::<Value>(b"").is_err());
        assert!(serde_json::from_slice::<Value>(br#"{"tenant_id": 1, "publish_id": 2}"#).is_ok());
    }

    #[tokio::test]
    async fn mark_publish_failed_best_effort_tolerates_unreachable_pool() {
        // With no live Postgres the best-effort mark must not panic; it logs and returns.
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://user:pass@127.0.0.1:1/db")
            .expect("lazy pool");
        mark_publish_failed_best_effort(&pool, 1, 1).await;
    }
}
