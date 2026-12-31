//! Synthetic load generator for `sc-collector` (`POST /v1/e`).
//!
//! Used both for local capacity measurement and the CI integration job (10,000 unique events
//! with 5% duplicate delivery).

use anyhow::Context;
use chrono::Utc;
use sc_core::event::{
    ConsentState, ConsentStringStatus, DecisionSource, EventType, Format, GdprApplies,
    IncomingEvent, IncomingEventBatch, PageType, EVENT_SCHEMA_V1,
};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::Semaphore;
use uuid::Uuid;

struct Args {
    url: String,
    events: usize,
    batch_size: usize,
    concurrency: usize,
    duplicate_rate: f64,
    tenant_id: u64,
    shop_id: u64,
}

impl Args {
    fn parse() -> anyhow::Result<Self> {
        let mut args = Self {
            url: "http://127.0.0.1:8081/v1/e".to_string(),
            events: 10_000,
            batch_size: 20,
            concurrency: 16,
            duplicate_rate: 0.05,
            tenant_id: 1,
            shop_id: 1,
        };
        let mut iter = std::env::args().skip(1);
        while let Some(flag) = iter.next() {
            let next_val =
                |it: &mut std::iter::Skip<std::env::Args>, f: &str| -> anyhow::Result<String> {
                    it.next().with_context(|| format!("missing value for {f}"))
                };
            match flag.as_str() {
                "--url" => args.url = next_val(&mut iter, "--url")?,
                "--events" => args.events = next_val(&mut iter, "--events")?.parse()?,
                "--batch-size" => args.batch_size = next_val(&mut iter, "--batch-size")?.parse()?,
                "--concurrency" => {
                    args.concurrency = next_val(&mut iter, "--concurrency")?.parse()?
                }
                "--duplicate-rate" => {
                    args.duplicate_rate = next_val(&mut iter, "--duplicate-rate")?.parse()?
                }
                "--tenant-id" => args.tenant_id = next_val(&mut iter, "--tenant-id")?.parse()?,
                "--shop-id" => args.shop_id = next_val(&mut iter, "--shop-id")?.parse()?,
                other => anyhow::bail!("unknown argument: {other}"),
            }
        }
        if args.batch_size == 0 || args.batch_size > sc_core::limits::MAX_EVENT_BATCH_COUNT {
            anyhow::bail!(
                "--batch-size must be between 1 and {}",
                sc_core::limits::MAX_EVENT_BATCH_COUNT
            );
        }
        if args.concurrency == 0 {
            anyhow::bail!("--concurrency must be >= 1");
        }
        if !(0.0..=1.0).contains(&args.duplicate_rate) {
            anyhow::bail!("--duplicate-rate must be between 0.0 and 1.0");
        }
        Ok(args)
    }
}

fn build_synthetic_events(count: usize, duplicate_rate: f64) -> Vec<IncomingEvent> {
    let now = Utc::now();
    let mut unique = Vec::with_capacity(count);
    for i in 0..count {
        let ev_type = match i % 4 {
            0 => EventType::Render,
            1 => EventType::Viewable,
            2 => EventType::Click,
            _ => EventType::AddToCart,
        };
        unique.push(IncomingEvent {
            event_id: Uuid::now_v7(),
            client_time: now,
            event_type: ev_type,
            placement_id: 100 + (i as u64 % 5),
            format: Format::HeroCarousel,
            campaign_id: 200 + (i as u64 % 3),
            line_item_id: 300,
            creative_id: 400 + (i as u64 % 4),
            sponsor_id: 0,
            product_id: format!("SKU-{}", i % 100),
            slot_index: (i % 4) as u8,
            impression_id: Uuid::now_v7(),
            page_type: PageType::Home,
            page_path: "/".to_string(),
            viewport_w: 1440,
            client_signals: 0,
            traffic_source: "direct".to_string(),
            consent_state: ConsentState::Aggregate,
            gdpr_applies: GdprApplies::Yes,
            consent_string_status: ConsentStringStatus::None,
            cmp_id: 0,
            personal_data_allowed: false,
            visitor_id: None,
            session_id: None,
            decision_source: DecisionSource::Static,
            order_id: String::new(),
            revenue_minor: 0,
            currency: "CZK".to_string(),
            verified: false,
            setup_version: 1,
            creative_hash: "deadbeef".to_string(),
            propensity: 1.0,
        });
    }

    let dup_count = ((count as f64) * duplicate_rate).round() as usize;
    let mut all = Vec::with_capacity(count + dup_count);
    all.extend(unique.iter().cloned());
    all.extend(unique.into_iter().take(dup_count));
    all
}

fn percentile_ms(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = (((sorted.len() - 1) as f64) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse()?;
    let all_events = build_synthetic_events(args.events, args.duplicate_rate);
    let total_sent_events = all_events.len();

    let mut batches: Vec<Vec<u8>> = Vec::new();
    for (seq, chunk) in all_events.chunks(args.batch_size).enumerate() {
        let batch = IncomingEventBatch {
            schema_version: EVENT_SCHEMA_V1,
            tenant_id: args.tenant_id,
            shop_id: args.shop_id,
            seq: (seq + 1) as u32,
            dropped_n: 0,
            sdk_version: "load-test-0.1.0".to_string(),
            events: chunk.to_vec(),
        };
        let payload = serde_json::to_vec(&batch).context("serialize synthetic batch")?;
        if payload.len() > sc_core::limits::MAX_EVENT_BATCH_BYTES {
            anyhow::bail!(
                "serialized batch size {} exceeds {} bytes; lower --batch-size",
                payload.len(),
                sc_core::limits::MAX_EVENT_BATCH_BYTES
            );
        }
        batches.push(payload);
    }

    let client = reqwest::Client::builder()
        .pool_max_idle_per_host(args.concurrency)
        .build()
        .context("build HTTP client")?;
    let semaphore = Arc::new(Semaphore::new(args.concurrency));
    let url = Arc::new(args.url);

    let total_batches = batches.len();
    let wall_start = Instant::now();
    let mut handles = Vec::with_capacity(total_batches);

    for payload in batches {
        let permit = semaphore
            .clone()
            .acquire_owned()
            .await
            .context("acquire concurrency permit")?;
        let client = client.clone();
        let url = url.clone();
        handles.push(tokio::spawn(async move {
            let _permit = permit;
            let req_start = Instant::now();
            let resp = client
                .post(url.as_str())
                .header("content-type", "text/plain")
                .header("cf-ipcountry", "CZ")
                .header("user-agent", "Mozilla/5.0 (X11; Linux x86_64) Chrome/130.0")
                .body(payload)
                .send()
                .await
                .context("send POST /v1/e")?;
            let status = resp.status();
            let elapsed_ms = req_start.elapsed().as_secs_f64() * 1000.0;
            if status != reqwest::StatusCode::NO_CONTENT {
                anyhow::bail!("unexpected status {status} from collector");
            }
            Ok::<f64, anyhow::Error>(elapsed_ms)
        }));
    }

    let mut latencies_ms = Vec::with_capacity(total_batches);
    for handle in handles {
        let ms = handle.await.context("join worker task")??;
        latencies_ms.push(ms);
    }

    let wall_secs = wall_start.elapsed().as_secs_f64().max(0.000_001);
    latencies_ms.sort_by(|a, b| a.total_cmp(b));

    println!(
        "sent_unique={} sent_total={} batches={} wall={:.2}s req/s={:.1} events/s={:.1} p50={:.2}ms p95={:.2}ms p99={:.2}ms",
        args.events,
        total_sent_events,
        total_batches,
        wall_secs,
        (total_batches as f64) / wall_secs,
        (total_sent_events as f64) / wall_secs,
        percentile_ms(&latencies_ms, 0.50),
        percentile_ms(&latencies_ms, 0.95),
        percentile_ms(&latencies_ms, 0.99),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_exact_duplicate_rate_with_shared_event_ids() {
        let events = build_synthetic_events(100, 0.05);
        assert_eq!(events.len(), 105);
        let unique: std::collections::HashSet<Uuid> = events.iter().map(|e| e.event_id).collect();
        assert_eq!(unique.len(), 100);
    }

    #[test]
    fn default_batch_fits_under_collector_16kb_limit() {
        let events = build_synthetic_events(20, 0.0);
        let batch = IncomingEventBatch {
            schema_version: EVENT_SCHEMA_V1,
            tenant_id: 1,
            shop_id: 1,
            seq: 1,
            dropped_n: 0,
            sdk_version: "load-test-0.1.0".to_string(),
            events,
        };
        let bytes = serde_json::to_vec(&batch).expect("serialize batch");
        assert!(
            bytes.len() <= sc_core::limits::MAX_EVENT_BATCH_BYTES,
            "batch of 20 events was {} bytes",
            bytes.len()
        );
    }
}
