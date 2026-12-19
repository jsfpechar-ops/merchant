//! Live Valkey checks for the counter store. They are ignored by default because they need a
//! server. Run them with:
//!
//! ```sh
//! VALKEY_URL=redis://127.0.0.1:6379 cargo test -p sc-decision --test valkey_live -- --ignored
//! ```

use sc_decision::caps::{ConsumeLimit, ConsumeOutcome, CounterStore, StoreError};
use sc_decision::valkey::ValkeyStore;
use std::time::Duration;
use uuid::Uuid;

fn url() -> String {
    std::env::var("VALKEY_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string())
}

fn unique_key(label: &str) -> String {
    format!("sc-test:{label}:{}", Uuid::now_v7())
}

/// Generous budget so that the shared server, which the timeout test pauses, never fails these.
const RELAXED_BUDGET: Duration = Duration::from_millis(500);

async fn connect(timeout: Duration) -> anyhow::Result<ValkeyStore> {
    Ok(ValkeyStore::connect(&url(), timeout).await?)
}

#[tokio::test]
#[ignore = "requires live Valkey (VALKEY_URL)"]
async fn consume_is_all_or_nothing_across_limits() -> anyhow::Result<()> {
    let store = connect(RELAXED_BUDGET).await?;
    let roomy = unique_key("roomy");
    let tight = unique_key("tight");
    let limits = vec![
        ConsumeLimit {
            key: roomy.clone(),
            limit: 5,
            ttl_secs: 60,
        },
        ConsumeLimit {
            key: tight.clone(),
            limit: 1,
            ttl_secs: 60,
        },
    ];

    assert_eq!(store.consume(&limits).await?, ConsumeOutcome::Allowed);
    assert_eq!(store.consume(&limits).await?, ConsumeOutcome::Capped);
    assert_eq!(
        store.get_minor(&roomy).await?,
        1,
        "capped attempt must not increment"
    );
    assert_eq!(store.get_minor(&tight).await?, 1);
    Ok(())
}

#[tokio::test]
#[ignore = "requires live Valkey (VALKEY_URL)"]
async fn first_increment_sets_the_window_ttl() -> anyhow::Result<()> {
    let store = connect(RELAXED_BUDGET).await?;
    let key = unique_key("ttl");
    store
        .consume(&[ConsumeLimit {
            key: key.clone(),
            limit: 10,
            ttl_secs: 120,
        }])
        .await?;

    let client = redis::Client::open(url())?;
    let mut conn = client.get_multiplexed_async_connection().await?;
    let ttl: i64 = redis::cmd("TTL").arg(&key).query_async(&mut conn).await?;
    assert!(ttl > 0 && ttl <= 120, "ttl = {ttl}");
    Ok(())
}

#[tokio::test]
#[ignore = "requires live Valkey (VALKEY_URL)"]
async fn concurrent_consumers_never_exceed_the_cap() -> anyhow::Result<()> {
    let store = std::sync::Arc::new(connect(RELAXED_BUDGET).await?);
    let key = unique_key("race");
    let limits = vec![ConsumeLimit {
        key,
        limit: 10,
        ttl_secs: 60,
    }];

    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..50 {
        let store = std::sync::Arc::clone(&store);
        let limits = limits.clone();
        tasks.spawn(async move { store.consume(&limits).await });
    }
    let mut allowed = 0usize;
    while let Some(outcome) = tasks.join_next().await {
        if outcome?? == ConsumeOutcome::Allowed {
            allowed += 1;
        }
    }
    assert_eq!(allowed, 10);
    Ok(())
}

#[tokio::test]
#[ignore = "requires live Valkey (VALKEY_URL)"]
async fn budget_counter_stores_integer_minor_units() -> anyhow::Result<()> {
    let store = connect(RELAXED_BUDGET).await?;
    let key = unique_key("spent");
    assert_eq!(store.get_minor(&key).await?, 0);
    assert_eq!(store.add_minor(&key, 1_250).await?, 1_250);
    assert_eq!(store.add_minor(&key, 1_250).await?, 2_500);
    assert_eq!(store.get_minor(&key).await?, 2_500);
    Ok(())
}

#[tokio::test]
#[ignore = "requires live Valkey (VALKEY_URL)"]
async fn ping_answers_and_paused_server_maps_to_timeout() -> anyhow::Result<()> {
    let relaxed = connect(RELAXED_BUDGET).await?;
    relaxed.ping().await?;
    let tight = connect(Duration::from_millis(40)).await?;

    let client = redis::Client::open(url())?;
    let mut blocker = client.get_multiplexed_async_connection().await?;
    redis::cmd("CLIENT")
        .arg("PAUSE")
        .arg(150)
        .arg("ALL")
        .query_async::<()>(&mut blocker)
        .await?;

    let paused = tight.get_minor(&unique_key("paused")).await;
    assert_eq!(paused, Err(StoreError::Timeout));
    Ok(())
}

#[tokio::test]
async fn unreachable_valkey_fails_fast_without_leaking_the_url() {
    let started = std::time::Instant::now();
    let result =
        ValkeyStore::connect("redis://user:secret@127.0.0.1:1", Duration::from_millis(40)).await;
    let err = match result {
        Ok(_) => panic!("connection to a closed port must fail"),
        Err(err) => err,
    };
    assert!(!err.to_string().contains("secret"));
    assert!(started.elapsed() < Duration::from_secs(10));
}
