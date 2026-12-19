//! Shopify publish target: the static `/s/{shop}.json` + `/v/{shop}.json` artifacts the theme
//! app block loads. Shopify serves them from our CDN, so no Storefront API call is needed.
//!
//! Three gates stand between a compiled setup and the CDN, and all of them fail closed (feature
//! parity with `WebEmbedPublisher`):
//!
//! 1. **Version non-regression** — a lower `setup.version` never overwrites a higher one on disk,
//!    so a retried or out-of-order worker cannot roll a storefront back.
//! 2. **Read-back** — both artifacts are read back and compared byte for byte with what was
//!    written; a truncated write is reported as a failure instead of being purged into every edge
//!    cache.
//! 3. **Purge** — only after the read-back passes, so the edge never caches a half-written file.

use async_trait::async_trait;
use sc_core::artifacts::{publish_artifacts, setup_path, version_path, version_payload_bytes};
use sc_core::setup::SetupDocument;
use sc_core::{Publisher, Shop};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A CDN the publisher can purge after a successful read-back.
///
/// Implemented in `crates/workers` by an adapter over the platform-neutral Cloudflare client, so
/// this crate never learns about a specific CDN provider.
#[async_trait]
pub trait CdnPurge: Send + Sync {
    async fn purge_shop(&self, shop_id: i64) -> anyhow::Result<()>;
}

pub struct ShopifyPublisher {
    root: PathBuf,
    purge: Option<Arc<dyn CdnPurge>>,
}

#[derive(Deserialize)]
struct PublishedVersion {
    version: u64,
}

impl ShopifyPublisher {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            purge: None,
        }
    }

    pub fn with_purge(root: impl Into<PathBuf>, purge: Arc<dyn CdnPurge>) -> Self {
        Self {
            root: root.into(),
            purge: Some(purge),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The version already on the CDN root, when one is readable.
    pub fn published_version(&self, shop_id: i64) -> Option<u64> {
        let bytes = std::fs::read(version_path(&self.root, shop_id)).ok()?;
        serde_json::from_slice::<PublishedVersion>(&bytes)
            .ok()
            .map(|value| value.version)
    }

    /// Confirms both artifacts on disk are exactly the bytes we meant to publish.
    fn verify_read_back(&self, shop_id: i64, setup: &SetupDocument) -> anyhow::Result<()> {
        let expected_setup = serde_json::to_vec(setup)?;
        let written_setup = std::fs::read(setup_path(&self.root, shop_id))?;
        anyhow::ensure!(
            written_setup == expected_setup,
            "read-back of /s/{shop_id}.json does not match the document that was published"
        );

        let expected_version = version_payload_bytes(shop_id, setup)?;
        let written_version = std::fs::read(version_path(&self.root, shop_id))?;
        anyhow::ensure!(
            written_version == expected_version,
            "read-back of /v/{shop_id}.json does not match the document that was published"
        );
        Ok(())
    }
}

#[async_trait]
impl Publisher for ShopifyPublisher {
    async fn publish(
        &self,
        shop: &Shop,
        setup: &SetupDocument,
    ) -> sc_core::Result<sc_core::PublishId> {
        if let Some(published) = self.published_version(shop.id) {
            anyhow::ensure!(
                setup.version >= published,
                "refusing to publish version {} over the already published version {published} \
                 of shop {}",
                setup.version,
                shop.id
            );
        }

        let id = publish_artifacts(&self.root, shop.id, setup)?;
        self.verify_read_back(shop.id, setup)?;

        if let Some(purge) = &self.purge {
            purge.purge_shop(shop.id).await?;
        }
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sc_core::{Platform, TenantId};

    fn shop() -> Shop {
        Shop {
            id: 77,
            tenant_id: TenantId(3),
            platform: Platform::Shopify,
            time_zone: "UTC".to_string(),
            currency: "USD".to_string(),
        }
    }

    fn root() -> PathBuf {
        std::env::temp_dir().join(format!("sc-shopify-cdn-{}", uuid::Uuid::new_v4()))
    }

    #[tokio::test]
    async fn publishing_writes_and_reads_back_both_artifacts() {
        let root = root();
        let publisher = ShopifyPublisher::new(&root);
        let setup = SetupDocument::new(77, 4, chrono::Utc::now());
        assert_eq!(
            publisher.publish(&shop(), &setup).await.expect("publish"),
            77
        );
        assert!(setup_path(&root, 77).exists());
        assert!(version_path(&root, 77).exists());
        assert_eq!(publisher.published_version(77), Some(4));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_lower_version_never_overwrites_the_published_one() {
        let root = root();
        let publisher = ShopifyPublisher::new(&root);
        publisher
            .publish(&shop(), &SetupDocument::new(77, 5, chrono::Utc::now()))
            .await
            .expect("publish v5");

        let stale = publisher
            .publish(&shop(), &SetupDocument::new(77, 4, chrono::Utc::now()))
            .await;
        assert!(stale.is_err(), "v4 must be rejected");
        assert_eq!(
            publisher.published_version(77),
            Some(5),
            "v5 stays published"
        );

        // Republishing the same version stays allowed (idempotent retries).
        assert!(publisher
            .publish(&shop(), &SetupDocument::new(77, 5, chrono::Utc::now()))
            .await
            .is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn the_purge_only_runs_after_a_successful_publish() {
        // Mandatory Test Matrix: publish v4, then attempt v3 — v3 is rejected and CdnPurge is
        // NOT called.
        struct Recorder {
            calls: Arc<std::sync::atomic::AtomicUsize>,
        }
        #[async_trait]
        impl CdnPurge for Recorder {
            async fn purge_shop(&self, _shop_id: i64) -> anyhow::Result<()> {
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
        }

        let root = root();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let publisher = ShopifyPublisher::with_purge(
            &root,
            Arc::new(Recorder {
                calls: Arc::clone(&calls),
            }),
        );
        publisher
            .publish(&shop(), &SetupDocument::new(77, 4, chrono::Utc::now()))
            .await
            .expect("publish v4");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // The rejected publish must not purge, so the edge keeps serving v4.
        assert!(
            publisher
                .publish(&shop(), &SetupDocument::new(77, 3, chrono::Utc::now()))
                .await
                .is_err(),
            "v3 must be rejected"
        );
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "CdnPurge is NOT called for the rejected v3"
        );
        assert_eq!(publisher.published_version(77), Some(4));
        let _ = std::fs::remove_dir_all(&root);
    }
}
