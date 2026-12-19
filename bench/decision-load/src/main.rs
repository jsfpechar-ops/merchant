//! Latency load generator for `sc-decision` (`POST /v1/decide`).
//!
//! Every request carries a fresh consented visitor so frequency caps and holdout bucketing run
//! their full path. Prints throughput, status counts and p50/p95/p99 latency in milliseconds.

use anyhow::{bail, Context};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Args {
    url: String,
    requests: usize,
    concurrency: usize,
    tenant_id: u64,
    shop_id: u64,
    placement_id: u64,
}

impl Args {
    fn parse<I>(mut iter: I) -> anyhow::Result<Self>
    where
        I: Iterator<Item = String>,
    {
        let mut args = Self {
            url: "http://127.0.0.1:8082/v1/decide".to_string(),
            requests: 10_000,
            concurrency: 16,
            tenant_id: 1,
            shop_id: 1,
            placement_id: 1,
        };
        while let Some(flag) = iter.next() {
            let value = iter
                .next()
                .with_context(|| format!("missing value for {flag}"))?;
            match flag.as_str() {
                "--url" => args.url = value,
                "--requests" => args.requests = value.parse()?,
                "--concurrency" => args.concurrency = value.parse()?,
                "--tenant-id" => args.tenant_id = value.parse()?,
                "--shop-id" => args.shop_id = value.parse()?,
                "--placement-id" => args.placement_id = value.parse()?,
                other => bail!("unknown argument: {other}"),
            }
        }
        if args.requests == 0 {
            bail!("--requests must be at least 1");
        }
        if args.concurrency == 0 {
            bail!("--concurrency must be at least 1");
        }
        if args.tenant_id == 0 || args.shop_id == 0 || args.placement_id == 0 {
            bail!("--tenant-id, --shop-id and --placement-id must be greater than zero");
        }
        Ok(args)
    }
}

fn request_body(args: &Args) -> serde_json::Value {
    serde_json::json!({
        "tenant_id": args.tenant_id,
        "shop_id": args.shop_id,
        "placement_id": args.placement_id,
        "page_type": "category",
        "category": "running-shoes",
        "search_term": null,
        "device_class": "desktop",
        "consent_state": "granted",
        "personal_data_allowed": true,
        "visitor_id": Uuid::now_v7().to_string(),
    })
}

fn percentile_ms(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = (((sorted.len() - 1) as f64) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[derive(Debug, Default)]
struct Outcome {
    latency_ms: Vec<f64>,
    statuses: std::collections::BTreeMap<String, usize>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse(std::env::args().skip(1))?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .context("build HTTP client")?;
    let gate = Arc::new(Semaphore::new(args.concurrency));
    let started = Instant::now();

    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..args.requests {
        let permit = Arc::clone(&gate)
            .acquire_owned()
            .await
            .context("acquire concurrency permit")?;
        let client = client.clone();
        let url = args.url.clone();
        let body = request_body(&args);
        tasks.spawn(async move {
            let _permit = permit;
            let sent = Instant::now();
            let label = match client.post(&url).json(&body).send().await {
                Ok(response) => response.status().as_u16().to_string(),
                Err(err) if err.is_timeout() => "timeout".to_string(),
                Err(_) => "transport_error".to_string(),
            };
            (sent.elapsed().as_secs_f64() * 1_000.0, label)
        });
    }

    let mut outcome = Outcome::default();
    while let Some(joined) = tasks.join_next().await {
        let (latency, label) = joined.context("join load task")?;
        outcome.latency_ms.push(latency);
        *outcome.statuses.entry(label).or_insert(0) += 1;
    }
    let elapsed = started.elapsed().as_secs_f64();

    outcome.latency_ms.sort_by(|a, b| a.total_cmp(b));
    let sent = outcome.latency_ms.len();
    println!("url:          {}", args.url);
    println!("requests:     {sent} (concurrency {})", args.concurrency);
    println!("elapsed:      {elapsed:.2} s");
    println!(
        "throughput:   {:.1} req/s",
        sent as f64 / elapsed.max(f64::EPSILON)
    );
    for (status, count) in &outcome.statuses {
        println!("status {status:<12} {count}");
    }
    println!(
        "latency ms:   p50 {:.2}  p95 {:.2}  p99 {:.2}  max {:.2}",
        percentile_ms(&outcome.latency_ms, 0.50),
        percentile_ms(&outcome.latency_ms, 0.95),
        percentile_ms(&outcome.latency_ms, 0.99),
        outcome.latency_ms.last().copied().unwrap_or(0.0),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(list: &[&str]) -> anyhow::Result<Args> {
        Args::parse(list.iter().map(|s| (*s).to_string()))
    }

    #[test]
    fn defaults_match_the_documented_load_profile() -> anyhow::Result<()> {
        let args = parse(&[])?;
        assert_eq!(args.url, "http://127.0.0.1:8082/v1/decide");
        assert_eq!(args.requests, 10_000);
        assert_eq!(args.concurrency, 16);
        Ok(())
    }

    #[test]
    fn explicit_flags_override_defaults() -> anyhow::Result<()> {
        let args = parse(&[
            "--url",
            "http://x/v1/decide",
            "--requests",
            "5",
            "--concurrency",
            "2",
        ])?;
        assert_eq!(args.url, "http://x/v1/decide");
        assert_eq!(args.requests, 5);
        assert_eq!(args.concurrency, 2);
        Ok(())
    }

    #[test]
    fn invalid_arguments_are_rejected() {
        assert!(parse(&["--requests", "0"]).is_err());
        assert!(parse(&["--concurrency", "0"]).is_err());
        assert!(parse(&["--tenant-id", "0"]).is_err());
        assert!(parse(&["--bogus", "1"]).is_err());
        assert!(parse(&["--url"]).is_err());
    }

    #[test]
    fn percentiles_use_nearest_rank_on_sorted_samples() {
        let samples: Vec<f64> = (1..=100).map(f64::from).collect();
        assert_eq!(percentile_ms(&samples, 0.50), 51.0);
        assert_eq!(percentile_ms(&samples, 0.95), 95.0);
        assert_eq!(percentile_ms(&samples, 0.99), 99.0);
        assert_eq!(percentile_ms(&[], 0.99), 0.0);
    }

    #[test]
    fn request_body_is_consented_and_well_formed() -> anyhow::Result<()> {
        let args = parse(&["--tenant-id", "7"])?;
        let body = request_body(&args);
        assert_eq!(body["tenant_id"], 7);
        assert_eq!(body["consent_state"], "granted");
        assert_eq!(body["personal_data_allowed"], true);
        assert!(body["visitor_id"].as_str().is_some());
        Ok(())
    }
}
