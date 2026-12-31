//! NATS JetStream publisher with resilient reconnection and local disk-spool fallback.

use crate::spool::DiskSpool;
use anyhow::Context;
use async_nats::jetstream;
use futures::future::join_all;
use sc_core::event::Event;
use sc_telemetry::PipelineMetrics;
use std::future::IntoFuture;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;

/// Upper bound for a whole pipelined batch of JetStream acks.
const PUBLISH_ACK_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone)]
pub struct EventPublisher {
    nats_url: String,
    stream_name: String,
    jetstream: Arc<RwLock<Option<jetstream::Context>>>,
    spool: DiskSpool,
    metrics: PipelineMetrics,
}

impl EventPublisher {
    pub async fn new(
        nats_url: String,
        stream_name: String,
        spool: DiskSpool,
        metrics: PipelineMetrics,
    ) -> Self {
        let publisher = Self {
            nats_url,
            stream_name,
            jetstream: Arc::new(RwLock::new(None)),
            spool,
            metrics,
        };
        if let Err(err) = publisher.connect_nats().await {
            tracing::warn!(error = %err, "initial NATS connection unavailable; collector will spool to disk until NATS recovers");
        }
        publisher
    }

    pub async fn is_nats_connected(&self) -> bool {
        self.jetstream.read().await.is_some()
    }

    async fn current_jetstream(&self) -> Option<jetstream::Context> {
        // Return an owned clone so the `RwLockReadGuard` is always dropped before callers can
        // acquire a write lock on `self.jetstream` (a Rust 2021 `if let` scrutinee holds guards
        // across the whole block).
        self.jetstream.read().await.clone()
    }

    pub async fn connect_nats(&self) -> anyhow::Result<()> {
        let client =
            tokio::time::timeout(Duration::from_secs(3), async_nats::connect(&self.nats_url))
                .await
                .context("timed out connecting to NATS")?
                .context("connect to NATS")?;

        let js = jetstream::new(client);
        js.get_or_create_stream(jetstream::stream::Config {
            name: self.stream_name.clone(),
            subjects: vec!["events.v1.>".to_string()],
            max_age: Duration::from_secs(72 * 60 * 60),
            storage: jetstream::stream::StorageType::File,
            ..Default::default()
        })
        .await
        .context("ensure JetStream events stream")?;

        *self.jetstream.write().await = Some(js);
        tracing::info!(stream = %self.stream_name, "connected to NATS JetStream");
        Ok(())
    }

    /// Publishes every event in `events` to `events.v1.<shop_id>` as one pipelined batch.
    /// If NATS is unavailable or any publish goes unacked, exactly those events are spooled to
    /// disk so zero validated events are lost.
    pub async fn publish_or_spool(&self, events: &[Event]) -> anyhow::Result<()> {
        if events.is_empty() {
            return Ok(());
        }

        if let Some(js) = self.current_jetstream().await {
            let (acked, unacked) = self.publish_batch(&js, events).await?;
            if unacked.is_empty() {
                return Ok(());
            }
            tracing::warn!(
                acked,
                unacked = unacked.len(),
                "NATS publish batch incomplete; spooling unacked events"
            );
            self.metrics.record_nats_publish_error();
            *self.jetstream.write().await = None;
            self.spool.write_batch(&unacked).await?;
            self.update_spool_metric().await;
            return Ok(());
        }

        self.metrics.record_nats_publish_error();
        self.spool.write_batch(events).await?;
        self.update_spool_metric().await;
        Ok(())
    }

    /// Enqueues every publish, then awaits all JetStream acks under a single timeout: one
    /// pipelined round-trip per batch instead of up to 100 sequential ones.
    ///
    /// Returns the acked count and the events that still need spooling.
    async fn publish_batch(
        &self,
        js: &jetstream::Context,
        events: &[Event],
    ) -> anyhow::Result<(usize, Vec<Event>)> {
        let mut ack_futures = Vec::with_capacity(events.len());
        let mut ack_indexes = Vec::with_capacity(events.len());
        let mut failed_indexes: Vec<usize> = Vec::new();

        for (index, ev) in events.iter().enumerate() {
            let subject = format!("events.v1.{}", ev.shop_id);
            let payload = serde_json::to_vec(ev).context("serialize event for NATS")?;
            let mut headers = async_nats::HeaderMap::new();
            headers.insert("Nats-Msg-Id", ev.event_id.to_string().as_str());

            match tokio::time::timeout(
                PUBLISH_ACK_TIMEOUT,
                js.publish_with_headers(subject, headers, payload.into()),
            )
            .await
            {
                Ok(Ok(ack)) => {
                    ack_futures.push(ack.into_future());
                    ack_indexes.push(index);
                }
                Ok(Err(err)) => {
                    tracing::warn!(error = %err, "failed to enqueue NATS publish; spooling remainder");
                    failed_indexes.extend(index..events.len());
                    break;
                }
                Err(_) => {
                    tracing::warn!(
                        timeout_secs = PUBLISH_ACK_TIMEOUT.as_secs(),
                        "NATS publish enqueue timed out; spooling remainder"
                    );
                    failed_indexes.extend(index..events.len());
                    break;
                }
            }
        }

        match tokio::time::timeout(PUBLISH_ACK_TIMEOUT, join_all(ack_futures)).await {
            Ok(results) => {
                for (index, result) in ack_indexes.into_iter().zip(results) {
                    if let Err(err) = result {
                        tracing::warn!(error = %err, "NATS publish ack failed");
                        failed_indexes.push(index);
                    }
                }
            }
            Err(_) => {
                // In-flight publishes may still land, but a lost event costs money while a
                // replayed duplicate is deduplicated on `event_id` downstream.
                tracing::warn!(
                    timeout_secs = PUBLISH_ACK_TIMEOUT.as_secs(),
                    "NATS publish ack batch timed out; spooling the whole batch"
                );
                return Ok((0, events.to_vec()));
            }
        }

        failed_indexes.sort_unstable();
        let unacked: Vec<Event> = failed_indexes
            .iter()
            .map(|index| events[*index].clone())
            .collect();
        Ok((events.len() - unacked.len(), unacked))
    }

    /// Background loop that reconnects to NATS when needed and drains spooled files in order.
    pub async fn drain_loop(self, mut shutdown: tokio::sync::watch::Receiver<bool>) {
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    if let Err(err) = self.drain_once().await {
                        tracing::debug!(error = %err, "spool drain pass deferred");
                    }
                }
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        let _ = self.drain_once().await;
                        break;
                    }
                }
            }
        }
    }

    pub async fn drain_once(&self) -> anyhow::Result<usize> {
        let pending = self.spool.list_pending().await?;
        self.metrics.set_spool_size(pending.len() as u64);
        if pending.is_empty() {
            if !self.is_nats_connected().await {
                let _ = self.connect_nats().await;
            }
            return Ok(0);
        }

        let mut drained_events = 0usize;
        for path in pending {
            let events = match DiskSpool::read_file(&path).await {
                Ok(events) => events,
                Err(err) => {
                    // Quarantine instead of returning: one unreadable batch must never
                    // head-of-line block every healthy batch queued behind it.
                    tracing::error!(
                        error = %err,
                        file = %path.display(),
                        "unreadable spool file; quarantining as .corrupt"
                    );
                    if let Err(rename_err) = DiskSpool::quarantine_corrupt(&path).await {
                        tracing::error!(error = %rename_err, "failed to quarantine spool file");
                    }
                    continue;
                }
            };

            if events.is_empty() {
                DiskSpool::remove_file(&path).await?;
                continue;
            }

            if !self.is_nats_connected().await {
                self.connect_nats().await?;
            }
            let Some(js) = self.current_jetstream().await else {
                return Ok(drained_events);
            };

            let (acked, unacked) = self.publish_batch(&js, &events).await?;
            if !unacked.is_empty() {
                self.metrics.record_nats_publish_error();
                *self.jetstream.write().await = None;
                self.update_spool_metric().await;
                anyhow::bail!(
                    "{} of {} events in {} stayed unacked; keeping the spool file for retry",
                    unacked.len(),
                    events.len(),
                    path.display()
                );
            }

            DiskSpool::remove_file(&path).await?;
            drained_events += acked;
        }

        self.update_spool_metric().await;
        if drained_events > 0 {
            tracing::info!(drained_events, "drained spooled events to NATS JetStream");
        }
        Ok(drained_events)
    }

    async fn update_spool_metric(&self) {
        if let Ok(pending) = self.spool.list_pending().await {
            self.metrics.set_spool_size(pending.len() as u64);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sc_core::event::*;
    use std::path::PathBuf;
    use uuid::Uuid;

    fn sample_enriched() -> Event {
        Event {
            schema_version: EVENT_SCHEMA_V1,
            event_id: Uuid::now_v7(),
            event_time: chrono::Utc::now(),
            client_time: chrono::Utc::now(),
            tenant_id: 1,
            shop_id: 7,
            event_type: EventType::Render,
            placement_id: 1,
            format: Format::HeroCarousel,
            campaign_id: 2,
            line_item_id: 3,
            creative_id: 4,
            sponsor_id: 0,
            product_id: String::new(),
            slot_index: 0,
            impression_id: Uuid::now_v7(),
            page_type: PageType::Home,
            page_path: "/".to_string(),
            device_class: DeviceClass::Desktop,
            viewport_w: 1440,
            country: "CZ".to_string(),
            traffic_source: "direct".to_string(),
            consent_state: ConsentState::Aggregate,
            gdpr_applies: GdprApplies::Yes,
            consent_string_status: ConsentStringStatus::None,
            cmp_id: 0,
            personal_data_allowed: false,
            visitor_id: None,
            session_id: None,
            ivt_flags: 0,
            traffic_class: TrafficClass::Valid,
            decision_source: DecisionSource::Static,
            order_id: String::new(),
            revenue_minor: 0,
            currency: "CZK".to_string(),
            verified: false,
            sdk_version: "0.1.0".to_string(),
            setup_version: 1,
            creative_hash: "abc123".to_string(),
            propensity: 1.0,
        }
    }

    async fn offline_publisher(spool: DiskSpool) -> EventPublisher {
        EventPublisher::new(
            "nats://127.0.0.1:1".to_string(),
            "EVENTS_V1".to_string(),
            spool,
            PipelineMetrics::new("sc-collector-test"),
        )
        .await
    }

    #[tokio::test]
    async fn corrupt_spool_file_is_quarantined_instead_of_blocking_healthy_files(
    ) -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("sc-publisher-{}", Uuid::now_v7()));
        let spool = DiskSpool::new(dir.clone())?;
        let healthy_event = sample_enriched();
        let healthy_path = spool
            .write_batch(std::slice::from_ref(&healthy_event))
            .await?;
        let corrupt_path = dir.join("0000-bad.ndjson");
        std::fs::write(&corrupt_path, "this is not an event\n")?;

        let publisher = offline_publisher(spool.clone()).await;
        // NATS is unreachable here, so the pass still fails; the corrupt file must already be
        // out of the way instead of head-of-line blocking the healthy batch behind it.
        assert!(publisher.drain_once().await.is_err());

        let quarantined = PathBuf::from(format!("{}.corrupt", corrupt_path.display()));
        assert!(
            quarantined.exists(),
            "corrupt file must be renamed .corrupt"
        );
        assert!(!corrupt_path.exists());

        let pending = spool.list_pending().await?;
        assert_eq!(pending, vec![healthy_path.clone()]);
        let drained = DiskSpool::read_file(&healthy_path).await?;
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].event_id, healthy_event.event_id);

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
