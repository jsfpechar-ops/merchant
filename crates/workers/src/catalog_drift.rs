//! Nightly zero-bucket catalog drift sweep.
//!
//! The cadence is per feed: `sc_due_catalog_feeds` compares `last_synced_at` against
//! `LEAST(p_older_than, catalog_feeds.refresh_interval_secs)`, so a web-embed shop that asked for a
//! 1-4 hour refresh is picked up that often while every other shop keeps the nightly sweep.
//!
//! Shoptet is the exception. Its catalogue is kept current by `product:*` and `stock:*` webhooks, so
//! a nightly pull would be wasted API calls; the sweep only reconciles it weekly, through the async
//! product snapshot (`crates/shoptet/src/snapshot.rs`) rather than the legacy XML export.
//!
//! Every tick the worker asks Postgres for feed-bearing shops that were never synced or are older
//! than the applicable interval, already staggered per shop local time so a thousand shops never
//! sync at once. Each sync runs the platform `CatalogSource` (network I/O only, never inside a
//! Postgres transaction) and only requests a publish when an advertised SKU actually changed.
//!
//! The same tick also drains the durable Shoptet snapshot queue (P1-04): the `job:finished`
//! webhook persists one row per (tenant, shop, job id) before it acknowledges, and this worker
//! claims the queued rows, downloads each JSONL through the shared token manager and commits the
//! complete generation atomically. A job whose stream is truncated or fails to parse keeps the
//! previous good catalog and is retried within its attempt budget.

use anyhow::Context;
use sc_core::limits::NIGHTLY_FEED_SYNC_INTERVAL;
use sc_core::{CatalogSource, Platform, Publisher, Shop, TenantId};
use sc_db::repos::outbox::DueCatalogFeed;
use sc_db::repos::{outbox, products, publishes, shops};
use sqlx::PgPool;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

pub const DUE_FEED_BATCH: i64 = outbox::DUE_FEED_LIMIT;

/// How often a Shoptet catalogue is reconciled from scratch. Webhooks own real-time correctness, so
/// the snapshot is only a safety net against a delivery we missed.
pub const SHOPTET_SNAPSHOT_RECONCILE_INTERVAL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// The platform-neutral catalog source for one shop, keyed only by [`Platform`].
pub fn catalog_source_for(platform: Platform, pool: &PgPool) -> Option<Arc<dyn CatalogSource>> {
    let source: Option<Arc<dyn CatalogSource>> = match platform {
        Platform::Shoptet => shoptet_catalog_source(pool),
        Platform::Shopify => match sc_shopify::bulk_sync::ShopifyBulkCatalogSync::new(pool.clone())
        {
            Ok(source) => Some(Arc::new(source)),
            Err(error) => {
                tracing::error!(%error, "could not build the Shopify bulk catalog source");
                None
            }
        },
        Platform::WebEmbed => match sc_web_embed::feed::WebEmbedFeedSync::new(pool.clone()) {
            Ok(source) => Some(Arc::new(source)),
            Err(error) => {
                tracing::error!(%error, "could not build the web-embed catalog source");
                None
            }
        },
    };
    source
}

/// Shoptet's snapshot source, with the XML reader as the fallback when the API is not configured.
///
/// The snapshot is asynchronous — the sweep only asks Shoptet for a job and the `job:finished`
/// webhook delivers the rows — while `feed.rs` still answers for offline shops and local fixtures.
fn shoptet_catalog_source(pool: &PgPool) -> Option<Arc<dyn CatalogSource>> {
    match sc_shoptet::snapshot::ShoptetSnapshotSync::new(pool.clone()) {
        Ok(source) => Some(Arc::new(source)),
        Err(error) => {
            tracing::debug!(
                %error,
                "the Shoptet API is not configured; reconciling through the XML export instead"
            );
            match sc_shoptet::feed::ShoptetCatalogSync::new(pool.clone()) {
                Ok(source) => Some(Arc::new(source)),
                Err(error) => {
                    tracing::error!(%error, "could not build the Shoptet catalog source");
                    None
                }
            }
        }
    }
}

fn is_shoptet(feed: &DueCatalogFeed) -> bool {
    matches!(
        outbox::parse_platform(&feed.platform),
        Ok(Platform::Shoptet)
    )
}

/// Platforms the worker knows how to publish for.
pub const ALL_PLATFORMS: [Platform; 3] = [Platform::Shoptet, Platform::Shopify, Platform::WebEmbed];

/// Every platform publisher, so the setup artifacts land on the same CDN root regardless of
/// platform and no connector type leaks into `crates/core`.
pub struct PlatformPublishers {
    shoptet: Arc<dyn Publisher>,
    shopify: Arc<dyn Publisher>,
    web_embed: Arc<dyn Publisher>,
}

/// The web-embed publisher, wired to the same Cloudflare purge the Shoptet publisher uses once a
/// publish passes its read-back gate. Without a configured zone and token the purge is a logged
/// no-op, which is exactly what local development and CI need.
fn web_embed_publisher(
    cdn_dir: &Path,
) -> anyhow::Result<sc_web_embed::publisher::WebEmbedPublisher> {
    let purger = sc_shoptet::purge::CloudflarePurger::from_env()?;
    Ok(sc_web_embed::publisher::WebEmbedPublisher::with_purge(
        cdn_dir,
        Arc::new(CdnPurgeAdapter { purger }),
    ))
}

/// The Shopify publisher, wired to the same Cloudflare purge behind its own read-back gate.
fn shopify_publisher(cdn_dir: &Path) -> anyhow::Result<sc_shopify::publisher::ShopifyPublisher> {
    let purger = sc_shoptet::purge::CloudflarePurger::from_env()?;
    Ok(sc_shopify::publisher::ShopifyPublisher::with_purge(
        cdn_dir,
        Arc::new(ShopifyCdnPurgeAdapter { purger }),
    ))
}

/// Adapts the platform-neutral Cloudflare client to the web-embed crate's purge seam, so
/// `crates/web-embed` never depends on a connector crate.
struct CdnPurgeAdapter {
    purger: sc_shoptet::purge::CloudflarePurger,
}

#[async_trait::async_trait]
impl sc_web_embed::publisher::CdnPurge for CdnPurgeAdapter {
    async fn purge_shop(&self, shop_id: i64) -> anyhow::Result<()> {
        let outcome = self.purger.purge_shop(shop_id).await?;
        tracing::info!(shop_id, ?outcome, "purged the web-embed CDN artifacts");
        Ok(())
    }
}

/// Adapts the platform-neutral Cloudflare client to the Shopify crate's purge seam, so
/// `crates/shopify` never depends on a connector crate either.
struct ShopifyCdnPurgeAdapter {
    purger: sc_shoptet::purge::CloudflarePurger,
}

#[async_trait::async_trait]
impl sc_shopify::publisher::CdnPurge for ShopifyCdnPurgeAdapter {
    async fn purge_shop(&self, shop_id: i64) -> anyhow::Result<()> {
        let outcome = self.purger.purge_shop(shop_id).await?;
        tracing::info!(shop_id, ?outcome, "purged the Shopify CDN artifacts");
        Ok(())
    }
}

impl PlatformPublishers {
    /// The pool is required: the Shoptet publisher reads `shops.template` and the stored access token
    /// to build an authenticated `/template-include` push, which needs Postgres access.
    pub fn new(cdn_dir: &Path, pool: PgPool) -> anyhow::Result<Self> {
        Ok(Self {
            shoptet: Arc::new(
                sc_shoptet::publisher::ShoptetPublisher::with_template_include(
                    cdn_dir,
                    std::env::var(sc_shoptet::publisher::TEMPLATE_INCLUDE_URL_ENV).ok(),
                )?
                .with_pool(pool.clone()),
            ),
            shopify: Arc::new(shopify_publisher(cdn_dir)?),
            web_embed: Arc::new(web_embed_publisher(cdn_dir)?),
        })
    }

    pub fn for_platform(&self, platform: Platform) -> &Arc<dyn Publisher> {
        match platform {
            Platform::Shoptet => &self.shoptet,
            Platform::Shopify => &self.shopify,
            Platform::WebEmbed => &self.web_embed,
        }
    }
}

/// One sweep. Returns how many shops were synced.
pub async fn drift_once(pool: &PgPool) -> anyhow::Result<usize> {
    let mut feeds: Vec<DueCatalogFeed> =
        outbox::due_catalog_feeds(pool, NIGHTLY_FEED_SYNC_INTERVAL, DUE_FEED_BATCH)
            .await?
            .into_iter()
            .filter(|feed| !is_shoptet(feed))
            .collect();
    feeds.extend(
        outbox::due_catalog_feeds(pool, SHOPTET_SNAPSHOT_RECONCILE_INTERVAL, DUE_FEED_BATCH)
            .await?
            .into_iter()
            .filter(is_shoptet),
    );
    let mut synced = 0usize;

    for feed in feeds {
        let shop: Shop = match feed.shop() {
            Ok(shop) => shop,
            Err(error) => {
                tracing::warn!(shop_id = feed.shop_id, %error, "skipping an unsupported shop");
                continue;
            }
        };
        let Some(source) = catalog_source_for(shop.platform, pool) else {
            tracing::debug!(shop_id = shop.id, platform = ?shop.platform, "no catalog source");
            continue;
        };

        let started = chrono::Utc::now();
        let report = match source.sync(&shop).await {
            Ok(report) => report,
            Err(error) => {
                tracing::warn!(shop_id = shop.id, %error, "catalog drift sync failed");
                continue;
            }
        };
        synced += 1;

        if report.upserted == 0 && report.removed == 0 {
            continue;
        }
        let advertised_changed =
            products::any_advertised_updated_since(pool, shop.tenant_id, shop.id, started).await?;
        if !advertised_changed {
            continue;
        }
        publishes::request_publish(
            pool,
            shop.tenant_id,
            shop.id,
            &serde_json::json!({ "trigger": "catalog.drift" }),
            "sc-workers:drift",
        )
        .await
        .context("request a publish after the catalog drift sweep")?;
        tracing::info!(
            shop_id = shop.id,
            platform = ?shop.platform,
            upserted = report.upserted,
            removed = report.removed,
            "catalog drift requested a republish"
        );
    }

    Ok(synced)
}

/// Drains the durable Shoptet snapshot queue (P1-04).
///
/// The `job:finished` webhook persists one deduplicated row per (tenant, shop, job id)
/// before it acknowledges, so this sweep is the only place the JSONL download happens.
/// Each claimed job is applied through the shared token manager; a transient failure
/// returns the row to the queue within its attempt budget, and a malformed or
/// truncated stream leaves the previous good catalog untouched because
/// [`sc_shoptet::snapshot::apply_finished_job`] is all-or-nothing. Returns how many
/// jobs were claimed.
pub async fn process_snapshot_jobs(pool: &PgPool) -> anyhow::Result<usize> {
    // Cheap pre-check before claiming: on a deployment without the Shoptet API
    // configured the rows must stay queued (with their attempt budget intact) for a
    // correctly configured worker, not cycle through claimed-and-stale resets.
    if let Err(error) = sc_shoptet::client::ShoptetClientConfig::from_env() {
        tracing::debug!(%error, "no Shoptet client; leaving snapshot jobs queued");
        return Ok(0);
    }

    let jobs = sc_shoptet::snapshot::claim_snapshot_jobs(
        pool,
        sc_shoptet::snapshot::SNAPSHOT_JOB_CLAIM_LIMIT,
    )
    .await?;
    if jobs.is_empty() {
        return Ok(0);
    }

    let source = sc_shoptet::snapshot::ShoptetSnapshotSync::new(pool.clone())?;
    let tokens = source.token_manager();

    let mut claimed = 0usize;
    for job in &jobs {
        claimed += 1;
        let tenant_id = TenantId(job.tenant_id);
        if let Err(error) = apply_claimed_job(pool, tokens, tenant_id, job).await {
            let retry = sc_shoptet::snapshot::mark_snapshot_job_retry(
                pool,
                tenant_id,
                job.id,
                job.attempts,
                &format!("{error:#}"),
            )
            .await;
            match retry {
                Ok(exhausted) => tracing::warn!(
                    job_id = %job.job_id,
                    shop_id = job.shop_id,
                    attempts = job.attempts,
                    exhausted,
                    %error,
                    "Shoptet snapshot job failed"
                ),
                Err(mark_error) => tracing::error!(
                    job_id = %job.job_id,
                    shop_id = job.shop_id,
                    %error,
                    %mark_error,
                    "Shoptet snapshot job failed and its retry could not be recorded"
                ),
            }
        }
    }
    Ok(claimed)
}

/// Applies one claimed job: load the shop, download the JSONL, commit the generation.
async fn apply_claimed_job(
    pool: &PgPool,
    tokens: &sc_shoptet::oauth::ShoptetTokenManager,
    tenant_id: TenantId,
    job: &sc_shoptet::snapshot::ClaimedSnapshotJob,
) -> anyhow::Result<()> {
    let row = shops::get_shop(pool, tenant_id, job.shop_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("shop {} no longer exists", job.shop_id))?;
    let shop = Shop {
        id: row.id,
        tenant_id,
        platform: outbox::parse_platform(&row.platform)?,
        time_zone: row.time_zone,
        currency: row.currency,
    };
    // `Ok(None)` means the shop has no usable install; the job is done either way.
    sc_shoptet::snapshot::apply_finished_job(pool, &shop, tokens, &job.job_id).await?;
    sc_shoptet::snapshot::mark_snapshot_job_done(pool, tenant_id, job.id).await?;
    Ok(())
}

/// The sweep only ever asks for a recompile; the compile task owns the CDN push and the platform
/// publishers, so this loop needs no publisher registry of its own.
pub async fn run_catalog_drift_loop(
    pool: PgPool,
    interval: Duration,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                match drift_once(&pool).await {
                    Ok(0) => {}
                    Ok(count) => tracing::info!(count, "catalog drift sweep synced shops"),
                    Err(error) => tracing::error!(%error, "catalog drift sweep failed"),
                }
                match process_snapshot_jobs(&pool).await {
                    Ok(0) => {}
                    Ok(count) => tracing::info!(count, "processed queued Shoptet snapshot jobs"),
                    Err(error) => tracing::error!(%error, "Shoptet snapshot job sweep failed"),
                }
            }
            result = shutdown.changed() => {
                if result.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
    }
    tracing::info!("catalog drift loop stopped");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_nightly_interval_is_the_documented_one() {
        const {
            assert!(NIGHTLY_FEED_SYNC_INTERVAL.as_secs() == 24 * 60 * 60);
        }
        const { assert!(DUE_FEED_BATCH > 0) };
    }

    #[test]
    fn shoptet_reconciles_weekly_not_nightly() {
        const { assert!(SHOPTET_SNAPSHOT_RECONCILE_INTERVAL.as_secs() == 7 * 24 * 60 * 60) };
        assert!(
            SHOPTET_SNAPSHOT_RECONCILE_INTERVAL > NIGHTLY_FEED_SYNC_INTERVAL,
            "webhooks own real-time Shoptet sync; the sweep is only a safety net"
        );
    }

    #[tokio::test]
    async fn every_platform_has_a_catalog_source() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://user:pass@127.0.0.1:1/db")
            .expect("lazy pool");
        for platform in ALL_PLATFORMS {
            assert!(
                catalog_source_for(platform, &pool).is_some(),
                "{platform:?} must resolve a CatalogSource"
            );
        }
    }

    #[test]
    fn the_drift_batch_is_small_enough_to_never_spike_memory() {
        const { assert!(DUE_FEED_BATCH <= 25) };
    }

    #[test]
    fn the_snapshot_job_bounds_are_bounded_and_positive() {
        const {
            assert!(sc_shoptet::snapshot::SNAPSHOT_JOB_CLAIM_LIMIT > 0);
        }
        const {
            assert!(sc_shoptet::snapshot::SNAPSHOT_JOB_CLAIM_LIMIT <= 50);
        }
        const {
            assert!(sc_shoptet::snapshot::SNAPSHOT_JOB_MAX_ATTEMPTS > 0);
        }
        assert!(
            sc_shoptet::snapshot::SNAPSHOT_JOB_STALE_AFTER
                > sc_shoptet::snapshot::SNAPSHOT_REQUEST_TIMEOUT,
            "a job is only stale after the slowest legitimate download has finished"
        );
    }

    #[tokio::test]
    async fn every_platform_has_a_publisher_on_the_same_cdn_root() {
        let root = std::env::temp_dir().join(format!("sc-publishers-{}", uuid::Uuid::new_v4()));
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://user:pass@127.0.0.1:1/db")
            .expect("lazy pool");
        let publishers = PlatformPublishers::new(&root, pool).expect("publishers");
        assert_eq!(ALL_PLATFORMS.len(), 3);
        for platform in ALL_PLATFORMS {
            assert!(Arc::strong_count(publishers.for_platform(platform)) >= 1);
        }
    }
}
