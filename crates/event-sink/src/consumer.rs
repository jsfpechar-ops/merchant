//! Durable NATS JetStream pull consumer batching events into ClickHouse and Parquet archives.
//!
//! Guarantees at-least-once delivery: JetStream messages are acked only after both the
//! ClickHouse insert and local Parquet archive succeed. A bounded FIFO `event_id` ring
//! filters cross-batch retries before insert so `agg_hourly_mv` never double-counts,
//! committing seen IDs only after persistence succeeds.

use crate::archive::LocalParquetArchiver;
use crate::dedup::RecentEventDedup;
use anyhow::Context;
use async_nats::jetstream::consumer::{pull, AckPolicy};
use async_nats::jetstream::{self, Message};
use futures::StreamExt;
use sc_analytics::ClickHouseConfig;
use sc_core::event::Event;
use sc_telemetry::PipelineMetrics;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

const ARCHIVE_PRUNE_CHECK_INTERVAL: Duration = Duration::from_secs(60 * 60);
const ACK_CHUNK_SIZE: usize = 512;
const NAK_BACKOFF: Duration = Duration::from_secs(2);
const MAX_DELIVER: i64 = 20;

#[derive(Debug, Clone)]
pub struct SinkConfig {
    pub nats_url: String,
    pub stream_name: String,
    pub consumer_name: String,
    pub batch_size: usize,
    pub flush_interval: Duration,
    pub dedup_ring_capacity: usize,
    pub archive_prune_enabled: bool,
    pub archive_retention: Duration,
    pub clickhouse: ClickHouseConfig,
}

impl SinkConfig {
    pub fn from_env() -> Self {
        let batch_size = std::env::var("SINK_BATCH_SIZE")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&v| v > 0)
            .unwrap_or(sc_core::limits::DEFAULT_SINK_BATCH_SIZE);
        let flush_ms = std::env::var("SINK_FLUSH_INTERVAL_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|&v| v > 0)
            .unwrap_or(sc_core::limits::DEFAULT_SINK_FLUSH_INTERVAL.as_millis() as u64);
        let archive_prune_enabled = std::env::var("ARCHIVE_PRUNE_ENABLED")
            .ok()
            .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
            .unwrap_or(false);

        Self {
            nats_url: std::env::var("NATS_URL")
                .unwrap_or_else(|_| "nats://127.0.0.1:4222".to_string()),
            stream_name: std::env::var("NATS_EVENTS_STREAM")
                .unwrap_or_else(|_| "EVENTS_V1".to_string()),
            consumer_name: std::env::var("SINK_CONSUMER_NAME")
                .unwrap_or_else(|_| "event-sink-v1".to_string()),
            batch_size,
            flush_interval: Duration::from_millis(flush_ms),
            dedup_ring_capacity: sc_core::limits::SINK_DEDUP_RING_CAPACITY,
            archive_prune_enabled,
            archive_retention: sc_core::limits::LOCAL_ARCHIVE_RETENTION,
            clickhouse: ClickHouseConfig::from_env(),
        }
    }
}

/// Deterministic insert deduplication token derived from the batch's stream sequences.
pub fn compute_dedup_token(stream_name: &str, consumer_name: &str, seqs: &[u64]) -> String {
    let min_seq = seqs.iter().copied().min().unwrap_or(0);
    let max_seq = seqs.iter().copied().max().unwrap_or(0);
    // Mix all sequences so non-contiguous redelivered subsets produce distinct tokens.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &seq in seqs {
        hash ^= seq;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!(
        "{stream_name}:{consumer_name}:{min_seq}:{max_seq}:{}:{hash:016x}",
        seqs.len()
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchFlushSummary {
    pub inserted: usize,
    pub dropped_duplicates: usize,
}

/// Filters `events` against `dedup`, persists surviving events via `write_archive` and
/// `insert_ch`, and commits seen IDs into `dedup` **only after both succeed**.
///
/// The Parquet archive is written **first**: it is atomic and deduplicated by `event_id` during
/// disaster-recovery replay, so a ClickHouse failure afterwards is always safe to retry, while a
/// local disk failure aborts before `agg_hourly_mv` (an `AggregatingMergeTree`) can aggregate a
/// redelivered block twice.
pub async fn persist_deduped_batch<FCh, FutCh, FArch, FutArch>(
    dedup: &mut RecentEventDedup,
    events: Vec<Event>,
    insert_ch: FCh,
    write_archive: FArch,
) -> anyhow::Result<BatchFlushSummary>
where
    FCh: FnOnce(Arc<[Event]>) -> FutCh,
    FutCh: Future<Output = anyhow::Result<usize>>,
    FArch: FnOnce(Arc<[Event]>) -> FutArch,
    FutArch: Future<Output = anyhow::Result<()>>,
{
    let (unique_events, dropped_duplicates) = dedup.prepare_batch(events);
    if unique_events.is_empty() {
        return Ok(BatchFlushSummary {
            inserted: 0,
            dropped_duplicates,
        });
    }

    let committed_ids: Vec<uuid::Uuid> = unique_events.iter().map(|ev| ev.event_id).collect();
    let shared_events: Arc<[Event]> = Arc::from(unique_events);

    write_archive(Arc::clone(&shared_events)).await?;
    let inserted = insert_ch(shared_events).await?;

    // Commit only after both Parquet and ClickHouse succeed so NAKed retries are never suppressed.
    dedup.commit(committed_ids);

    Ok(BatchFlushSummary {
        inserted,
        dropped_duplicates,
    })
}

/// Runs the durable sink loop against an already-connected NATS client so the process can reuse
/// the same connection for readiness probes.
pub async fn run_sink(
    cfg: SinkConfig,
    archiver: LocalParquetArchiver,
    metrics: PipelineMetrics,
    nats: async_nats::Client,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let js = jetstream::new(nats);

    let stream = js
        .get_or_create_stream(jetstream::stream::Config {
            name: cfg.stream_name.clone(),
            subjects: vec!["events.v1.>".to_string()],
            max_age: Duration::from_secs(72 * 60 * 60),
            storage: jetstream::stream::StorageType::File,
            ..Default::default()
        })
        .await
        .context("ensure JetStream events stream")?;

    let mut consumer: jetstream::consumer::Consumer<pull::Config> = stream
        .get_or_create_consumer(
            &cfg.consumer_name,
            pull::Config {
                durable_name: Some(cfg.consumer_name.clone()),
                ack_policy: AckPolicy::Explicit,
                ack_wait: Duration::from_secs(60),
                max_deliver: MAX_DELIVER,
                max_ack_pending: (cfg.batch_size * 2) as i64,
                ..Default::default()
            },
        )
        .await
        .context("ensure durable JetStream pull consumer")?;

    let ch_client = cfg.clickhouse.client();
    let mut dedup = RecentEventDedup::with_capacity(cfg.dedup_ring_capacity);
    let mut last_prune = Instant::now();

    tracing::info!(
        stream = %cfg.stream_name,
        consumer = %cfg.consumer_name,
        batch_size = cfg.batch_size,
        flush_ms = cfg.flush_interval.as_millis(),
        dedup_capacity = cfg.dedup_ring_capacity,
        archive_prune_enabled = cfg.archive_prune_enabled,
        "sc-event-sink running"
    );

    loop {
        if *shutdown.borrow() {
            break;
        }

        if cfg.archive_prune_enabled && last_prune.elapsed() >= ARCHIVE_PRUNE_CHECK_INTERVAL {
            let archiver_clone = archiver.clone();
            let retention = cfg.archive_retention;
            match tokio::task::spawn_blocking(move || archiver_clone.prune_older_than(retention))
                .await
            {
                Ok(Ok(deleted)) if deleted > 0 => {
                    tracing::info!(deleted, "pruned expired local Parquet archive files");
                }
                Ok(Ok(_)) => {}
                Ok(Err(err)) => {
                    tracing::warn!(error = %err, "failed to prune local Parquet archive");
                }
                Err(err) => {
                    tracing::warn!(error = %err, "Parquet archive prune task panicked");
                }
            }
            last_prune = Instant::now();
        }

        if let Ok(info) = consumer.info().await {
            metrics.set_consumer_lag(info.num_pending);
        }

        let messages = match consumer
            .fetch()
            .max_messages(cfg.batch_size)
            .expires(cfg.flush_interval)
            .messages()
            .await
        {
            Ok(stream) => stream,
            Err(err) => {
                tracing::warn!(error = %err, "JetStream fetch failed; retrying");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };

        let mut events: Vec<Event> = Vec::with_capacity(cfg.batch_size.min(1024));
        let mut ack_msgs: Vec<Message> = Vec::with_capacity(cfg.batch_size.min(1024));
        let mut seqs: Vec<u64> = Vec::with_capacity(cfg.batch_size.min(1024));

        tokio::pin!(messages);
        while let Some(item) = messages.next().await {
            match item {
                Ok(msg) => {
                    let seq = msg.info().map(|i| i.stream_sequence).unwrap_or(0);
                    match serde_json::from_slice::<Event>(&msg.payload) {
                        Ok(ev) => {
                            events.push(ev);
                            seqs.push(seq);
                            ack_msgs.push(msg);
                        }
                        Err(err) => {
                            tracing::error!(error = %err, seq, "poison event payload in JetStream; terminating message");
                            let _ = msg.ack_with(jetstream::AckKind::Term).await;
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!(error = %err, "error reading JetStream message");
                }
            }
        }

        if events.is_empty() {
            if *shutdown.borrow() {
                break;
            }
            continue;
        }

        let dedup_token = compute_dedup_token(&cfg.stream_name, &cfg.consumer_name, &seqs);
        let started = Instant::now();
        let ch_client_ref = &ch_client;
        let archiver_for_batch = archiver.clone();
        let metrics_ref = &metrics;

        let flush_res = persist_deduped_batch(
            &mut dedup,
            events,
            |unique_events| async move {
                let count =
                    sc_analytics::insert_events_batch(ch_client_ref, &unique_events, &dedup_token)
                        .await?;
                metrics_ref.record_clickhouse_insert(count as u64, started.elapsed().as_secs_f64());
                Ok(count)
            },
            |archive_events| async move {
                let write_res = tokio::task::spawn_blocking(move || {
                    archiver_for_batch.write_events(&archive_events)
                })
                .await
                .context("parquet archive task join")?;
                write_res.map(|_| ())
            },
        )
        .await;

        let batch_len = ack_msgs.len();
        match flush_res {
            Ok(summary) => {
                for chunk in ack_msgs.chunks(ACK_CHUNK_SIZE) {
                    let acks = chunk.iter().map(|msg| msg.ack());
                    for err in futures::future::join_all(acks)
                        .await
                        .into_iter()
                        .filter_map(Result::err)
                    {
                        tracing::warn!(error = %err, "failed to ack JetStream message after insert");
                    }
                }

                tracing::debug!(
                    inserted = summary.inserted,
                    dropped_duplicates = summary.dropped_duplicates,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "flushed event batch to ClickHouse and Parquet"
                );
            }
            Err(err) => {
                tracing::error!(error = %err, batch_len, "batch persistence failed; NAKing batch with backoff");
                for chunk in ack_msgs.chunks(ACK_CHUNK_SIZE) {
                    let naks = chunk
                        .iter()
                        .map(|msg| msg.ack_with(jetstream::AckKind::Nak(Some(NAK_BACKOFF))));
                    for err in futures::future::join_all(naks)
                        .await
                        .into_iter()
                        .filter_map(Result::err)
                    {
                        tracing::warn!(error = %err, "failed to NAK JetStream message");
                    }
                }
                tokio::select! {
                    _ = tokio::time::sleep(NAK_BACKOFF) => {}
                    _ = shutdown.changed() => break,
                }
            }
        }

        // The in-flight batch is settled (acked or NAKed) here, so a SIGTERM drain exits
        // immediately instead of waiting for the next fetch window to expire.
        if *shutdown.borrow() {
            tracing::info!(
                batch_len,
                "shutdown signalled; in-flight batch settled before exit"
            );
            break;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use sc_core::event::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use uuid::Uuid;

    fn sample_event(event_id: Uuid) -> Event {
        Event {
            schema_version: EVENT_SCHEMA_V1,
            event_id,
            event_time: Utc::now(),
            client_time: Utc::now(),
            tenant_id: 1,
            shop_id: 2,
            event_type: EventType::Render,
            placement_id: 3,
            format: Format::HeroCarousel,
            campaign_id: 4,
            line_item_id: 5,
            creative_id: 6,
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

    #[test]
    fn dedup_token_is_deterministic_for_identical_sequence_sets() {
        let a = compute_dedup_token("EVENTS_V1", "sink", &[1, 2, 3, 4]);
        let b = compute_dedup_token("EVENTS_V1", "sink", &[1, 2, 3, 4]);
        let c = compute_dedup_token("EVENTS_V1", "sink", &[1, 2, 3, 5]);
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[tokio::test]
    async fn failed_clickhouse_write_does_not_suppress_retry() {
        let mut dedup = RecentEventDedup::with_capacity(16);
        let id_b = Uuid::now_v7();
        let archive_calls = Arc::new(AtomicUsize::new(0));

        let err = persist_deduped_batch(
            &mut dedup,
            vec![sample_event(id_b)],
            |_events| async { anyhow::bail!("clickhouse unavailable") },
            {
                let archive_calls = Arc::clone(&archive_calls);
                move |_events| {
                    archive_calls.fetch_add(1, Ordering::SeqCst);
                    async { Ok(()) }
                }
            },
        )
        .await;
        assert!(err.is_err());
        assert_eq!(
            archive_calls.load(Ordering::SeqCst),
            1,
            "Parquet archive must be published before the ClickHouse insert"
        );
        assert!(
            dedup.is_empty(),
            "failed write must not commit event_id into dedup ring"
        );

        let retry = persist_deduped_batch(
            &mut dedup,
            vec![sample_event(id_b)],
            |events| {
                let len = events.len();
                async move { Ok(len) }
            },
            |_events| async { Ok(()) },
        )
        .await
        .expect("retry succeeds");
        assert_eq!(
            retry,
            BatchFlushSummary {
                inserted: 1,
                dropped_duplicates: 0,
            }
        );

        // Once committed, a subsequent batch carrying id_b is dropped before ClickHouse insert.
        let dup_batch = persist_deduped_batch(
            &mut dedup,
            vec![sample_event(id_b)],
            |_events| async { anyhow::bail!("must not call clickhouse for pure duplicate batch") },
            |_events| async { Ok(()) },
        )
        .await
        .expect("duplicate-only batch succeeds without insert");
        assert_eq!(
            dup_batch,
            BatchFlushSummary {
                inserted: 0,
                dropped_duplicates: 1,
            }
        );
    }

    #[tokio::test]
    async fn failed_parquet_archive_does_not_suppress_retry() {
        let mut dedup = RecentEventDedup::with_capacity(16);
        let id = Uuid::now_v7();
        let insert_calls = Arc::new(AtomicUsize::new(0));

        let err = persist_deduped_batch(
            &mut dedup,
            vec![sample_event(id)],
            {
                let insert_calls = Arc::clone(&insert_calls);
                move |events: Arc<[Event]>| {
                    let len = events.len();
                    async move {
                        insert_calls.fetch_add(1, Ordering::SeqCst);
                        Ok(len)
                    }
                }
            },
            |_events| async { anyhow::bail!("disk full") },
        )
        .await;
        assert!(err.is_err());
        assert_eq!(
            insert_calls.load(Ordering::SeqCst),
            0,
            "an archive failure must abort before the ClickHouse insert (zero MV inflation)"
        );
        assert!(
            dedup.is_empty(),
            "failed archive must not commit event_id into dedup ring"
        );

        let retry = persist_deduped_batch(
            &mut dedup,
            vec![sample_event(id)],
            |events| {
                let len = events.len();
                async move { Ok(len) }
            },
            |_events| async { Ok(()) },
        )
        .await
        .expect("retry succeeds");
        assert_eq!(
            retry,
            BatchFlushSummary {
                inserted: 1,
                dropped_duplicates: 0,
            }
        );
    }
}
