//! Shoptet publish target: the static `/s/{shop}.json` + `/v/{shop}.json` artifacts, the
//! `/api/template-include` snippets, and the Cloudflare purge that makes both visible to shoppers.
//!
//! The ordering is the contract (`docs/RUNTIME-PROTOCOL.md` §5.3): the version file only advances
//! after the setup file it points to has been read back and parsed with the same `version`, so a
//! shopper can never follow `/v/{shop}.json` to a missing or older setup. Versions never regress.
//!
//! `/api/template-include` carries a `< 600`-character `#sc-boot` pointer, never the compiled
//! setup, so an ordinary campaign or pacing publish reaches the shop through the CDN alone. The
//! snippets are also pushed only when their SHA-256 hash changes, because Shoptet gives no
//! propagation guarantee for its HTML template cache and a needless push can leave a shopper on an
//! older snippet. The hash is remembered only after Shoptet accepts the push, so a rejected
//! include is retried by the next publish instead of being skipped as a false no-op.
//!
//! The include push and the kill delete go through the shared [`ShoptetTokenManager`] +
//! [`ShoptetClient`], so they carry `Shoptet-Access-Token`, observe the three-concurrent-call
//! semaphore and retry `423`/`429`/`503` exactly like every other Shoptet API call (audit P0-05).
//! On the production path a missing include target or a rejected include fails the publish before
//! the worker can mark it `Live`; only the explicit `for_loopback_targets` mock keeps the
//! log-and-continue local-development shape.
//!
//! Every HTTP call carries explicit timeouts and runs *after* the artifact writes, so no
//! Postgres transaction is ever held open across a network call, and a failing purge never
//! un-publishes a setup that is already live on the CDN.

use crate::client::{
    ShoptetClient, ShoptetClientConfig, ShoptetError, TemplateIncludeData, TemplateIncludeRequest,
};
use crate::oauth::ShoptetTokenManager;
use crate::purge::CloudflarePurger;
use crate::template_include::{render_boot_include, TemplateIncludePayload, LOCATION_HEADER};
use anyhow::Context;
use async_trait::async_trait;
use sc_core::setup::{SetupDocument, VersionCheckPayload};
use sc_core::{Publisher, Shop, TenantId};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

pub use sc_core::artifacts::{SETUP_DIR, VERSION_DIR};

pub const TEMPLATE_INCLUDE_URL_ENV: &str = "SHOPTET_TEMPLATE_INCLUDE_URL";
pub const CDN_LOADER_URL_ENV: &str = "SHOPTET_CDN_LOADER_URL";
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Reads `/s/{shop_id}.json` back and proves it is the document `/v/{shop_id}.json` is about to
/// point at. A setup file that is missing, unparsable or carrying another version fails the publish
/// instead of publishing a dangling version.
pub fn verify_setup_read_back(path: &Path, shop_id: i64, version: u64) -> anyhow::Result<()> {
    let bytes = std::fs::read(path).context("read the published setup document back")?;
    let document: SetupDocument =
        serde_json::from_slice(&bytes).context("parse the published setup document back")?;
    if document.version != version {
        anyhow::bail!(
            "the setup read-back carries version {} but {version} was just published",
            document.version
        );
    }
    if document.shop_id != shop_id {
        anyhow::bail!(
            "the setup read-back belongs to shop {} but shop {shop_id} was just published",
            document.shop_id
        );
    }
    Ok(())
}

/// Reads the published artifact back and proves the bytes on disk are exactly what was written, so a
/// half-written `/v/{shop}.json` can never advertise a setup the CDN does not hold.
pub fn verify_bytes_read_back(path: &Path, expected: &[u8]) -> anyhow::Result<()> {
    let actual = std::fs::read(path)
        .with_context(|| format!("read the published artifact {} back", path.display()))?;
    if actual != expected {
        anyhow::bail!(
            "the artifact read-back at {} does not match the bytes just written",
            path.display()
        );
    }
    Ok(())
}

/// Loads `shops.template`, which decides which preset anchors the CLS reservation block uses.
async fn load_shop_template(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
) -> anyhow::Result<Option<String>> {
    let mut tx = sc_db::begin_tenant_tx(pool, tenant_id).await?;
    let template: Option<Option<String>> =
        sqlx::query_scalar("SELECT template FROM shops WHERE tenant_id = $1 AND id = $2")
            .bind(tenant_id.as_i64())
            .bind(shop_id)
            .fetch_optional(&mut *tx)
            .await
            .context("load the shop template")?;
    tx.commit().await.context("commit the shop template read")?;
    Ok(template
        .flatten()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty()))
}

fn validate_template_include_url(url: &str) -> anyhow::Result<()> {
    let trimmed = url.trim();
    sc_core::ad_rules::validate_safe_href(trimmed)?;
    if !trimmed.starts_with("https://") {
        anyhow::bail!("the Shoptet template-include endpoint must be https");
    }
    Ok(())
}

pub struct ShoptetPublisher {
    root: PathBuf,
    client: reqwest::Client,
    template_include_url: Option<String>,
    loader_url: Option<String>,
    purger: CloudflarePurger,
    pool: Option<PgPool>,
    /// The shared token manager minting the short-lived API token the `/api/template-include`
    /// push authenticates with. `None` keeps the explicit local-mock shape: no pool, no auth.
    tokens: Option<ShoptetTokenManager>,
    /// `true` on the production constructors: a missing include target, missing Shoptet API
    /// configuration, or a rejected include/delete fails the publish so the worker never marks
    /// the job `Live` before the storefront loader is in place (audit P0-05). The explicit
    /// `for_loopback_targets` mock clears it so local development needs no Shoptet credentials.
    require_include_target: bool,
    /// SHA-256 of the `(head_html, body_html)` pair last pushed per shop. It is process-local on
    /// purpose: a restart re-pushes once (the same work an initial install does) instead of adding a
    /// public artifact or a database row to a payload nothing bills for.
    snippet_hashes: Mutex<HashMap<i64, [u8; 32]>>,
}

impl ShoptetPublisher {
    /// Publishes with every target configured through the environment.
    pub fn new(root: impl Into<PathBuf>) -> anyhow::Result<Self> {
        let template_include_url = std::env::var(TEMPLATE_INCLUDE_URL_ENV).ok();
        let loader_url = std::env::var(CDN_LOADER_URL_ENV).ok();
        Self::with_targets(
            root,
            template_include_url,
            loader_url,
            CloudflarePurger::from_env()?,
        )
    }

    pub fn with_template_include(
        root: impl Into<PathBuf>,
        template_include_url: Option<String>,
    ) -> anyhow::Result<Self> {
        Self::with_targets(
            root,
            template_include_url,
            std::env::var(CDN_LOADER_URL_ENV).ok(),
            CloudflarePurger::from_env()?,
        )
    }

    pub fn with_targets(
        root: impl Into<PathBuf>,
        template_include_url: Option<String>,
        loader_url: Option<String>,
        purger: CloudflarePurger,
    ) -> anyhow::Result<Self> {
        if let Some(url) = template_include_url.as_deref() {
            validate_template_include_url(url)?;
        }
        if let Some(url) = loader_url.as_deref() {
            crate::template_include::validate_loader_url(url.trim())?;
        }
        Self::build(root, template_include_url, loader_url, purger, true)
    }

    /// The same publisher pointed at scripted loopback servers; scripted local tests only.
    /// This is the explicit local mock mode: a missing include target or a rejected include is
    /// logged and skipped instead of failing the publish, so local development needs no Shoptet
    /// credentials. Production constructors never take this path.
    pub fn for_loopback_targets(
        root: impl Into<PathBuf>,
        template_include_url: Option<String>,
        loader_url: Option<String>,
        purger: CloudflarePurger,
    ) -> anyhow::Result<Self> {
        if let Some(url) = template_include_url.as_deref() {
            if !crate::client::is_loopback_http(url.trim()) {
                validate_template_include_url(url)?;
            }
        }
        if let Some(url) = loader_url.as_deref() {
            crate::template_include::validate_loader_url(url.trim())?;
        }
        Self::build(root, template_include_url, loader_url, purger, false)
    }

    fn build(
        root: impl Into<PathBuf>,
        template_include_url: Option<String>,
        loader_url: Option<String>,
        purger: CloudflarePurger,
        require_include_target: bool,
    ) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .build()
            .context("build the Shoptet publisher HTTP client")?;
        Ok(Self {
            root: root.into(),
            client,
            template_include_url,
            loader_url,
            purger,
            pool: None,
            tokens: None,
            require_include_target,
            snippet_hashes: Mutex::new(HashMap::new()),
        })
    }

    /// Enables the per-shop `/template-include` context: `shops.template` for preset selection and
    /// the shared token manager for the short-lived API token the push authenticates with. Without
    /// a pool the payload is still pushed, but with no template name and no auth header, which is
    /// the local-development shape. A missing Shoptet client configuration keeps that shape too
    /// instead of breaking construction.
    pub fn with_pool(mut self, pool: PgPool) -> Self {
        self.tokens = ShoptetClientConfig::from_env()
            .ok()
            .and_then(|config| ShoptetClient::new(config).ok())
            .map(|client| ShoptetTokenManager::new(pool.clone(), client));
        self.pool = Some(pool);
        self
    }

    /// Scripted-tests seam: injects a token manager built on an in-memory credential store.
    #[cfg(test)]
    pub(crate) fn with_token_manager_for_test(mut self, tokens: ShoptetTokenManager) -> Self {
        self.tokens = Some(tokens);
        self
    }

    /// Scripted-tests seam: flips the production include-target requirement on a loopback
    /// publisher, so the production failure modes can be exercised against scripted servers.
    #[cfg(test)]
    pub(crate) fn with_require_include_target(mut self, require: bool) -> Self {
        self.require_include_target = require;
        self
    }

    pub fn setup_path(&self, shop_id: i64) -> PathBuf {
        sc_core::artifacts::setup_path(&self.root, shop_id)
    }

    pub fn version_path(&self, shop_id: i64) -> PathBuf {
        sc_core::artifacts::version_path(&self.root, shop_id)
    }

    pub fn purger(&self) -> &CloudflarePurger {
        &self.purger
    }

    /// Refuses a publish that would move `/v/{shop}.json` backwards.
    ///
    /// An unreadable existing version file is reported rather than ignored: it means a previous
    /// write was truncated or something else started writing into the CDN root.
    fn ensure_version_does_not_regress(&self, shop_id: i64, version: u64) -> anyhow::Result<()> {
        let path = self.version_path(shop_id);
        let Ok(bytes) = std::fs::read(&path) else {
            return Ok(());
        };
        let current = match serde_json::from_slice::<VersionCheckPayload>(&bytes) {
            Ok(current) => current,
            Err(error) => {
                tracing::warn!(
                    shop_id,
                    path = %path.display(),
                    %error,
                    "the existing /v artifact does not parse; the monotonicity guard cannot read it"
                );
                return Ok(());
            }
        };
        if current.version > version {
            anyhow::bail!(
                "shop {shop_id} already serves setup version {}, refusing to publish {version}",
                current.version
            );
        }
        Ok(())
    }

    /// The shop template the `/template-include` push needs for preset selection.
    ///
    /// A database hiccup is logged and downgraded to "no context": the artifacts are already written
    /// and a merchant's setup must never stay unpublished because a metadata read failed.
    async fn shop_template_context(&self, shop: &Shop) -> Option<String> {
        let pool = self.pool.as_ref()?;
        match load_shop_template(pool, shop.tenant_id, shop.id).await {
            Ok(template) => template,
            Err(error) => {
                tracing::warn!(shop_id = shop.id, %error, "could not load the shop template");
                None
            }
        }
    }

    /// SHA-256 over both rendered fragments, so a pacing publish that leaves the reservation geometry
    /// and the boot pointer alone is recognised as a no-op for `/template-include`.
    fn snippet_hash(payload: &TemplateIncludePayload) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(payload.head_html.as_bytes());
        hasher.update([0u8]);
        hasher.update(payload.body_html.as_bytes());
        hasher.finalize().into()
    }

    fn cached_snippet_hash(&self, shop_id: i64) -> Option<[u8; 32]> {
        match self.snippet_hashes.lock() {
            Ok(hashes) => hashes.get(&shop_id).copied(),
            Err(_) => None,
        }
    }

    /// Records the hash only after the call succeeded, so a failed push is retried by the next publish.
    fn remember_snippet_hash(&self, shop_id: i64, hash: [u8; 32]) {
        if let Ok(mut hashes) = self.snippet_hashes.lock() {
            hashes.insert(shop_id, hash);
        }
    }

    /// Pushes the rendered snippets through the shared authenticated [`ShoptetTokenManager`] +
    /// [`ShoptetClient`] when one is configured (production), preserving `Shoptet-Access-Token`,
    /// the three-connection per-token semaphore and the `423`/`429`/`503` retry budget. Without a
    /// token manager the request goes out unauthenticated to the configured URL — the explicit
    /// local mock mode only `for_loopback_targets` selects.
    async fn push_include(
        &self,
        shop: &Shop,
        url: &str,
        payload: &TemplateIncludePayload,
    ) -> anyhow::Result<()> {
        let snippets = payload.snippets();
        match self.tokens.as_ref() {
            Some(manager) => {
                let accepted = manager
                    .call_api(shop.tenant_id, shop.id, |client, token| {
                        let snippets = snippets.clone();
                        async move { client.upsert_template_includes(&token, snippets).await }
                    })
                    .await
                    .context("push the Shoptet /api/template-include snippets")?;
                if accepted.is_none() {
                    anyhow::bail!(
                        "shop {} has no Shoptet install; reconnect the add-on before publishing",
                        shop.id
                    );
                }
                Ok(())
            }
            None => {
                let include = TemplateIncludeRequest {
                    data: TemplateIncludeData { snippets },
                };
                include.validate()?;
                let status = self
                    .client
                    .post(url)
                    .json(&include)
                    .send()
                    .await
                    .context("send the Shoptet template-include request")?
                    .status();
                if !status.is_success() {
                    anyhow::bail!("the Shoptet template-include request returned HTTP {status}");
                }
                Ok(())
            }
        }
    }

    /// Deletes the `common-header` reservation on kill through the same shared authenticated
    /// client as the push. A `404` means the reservation is already gone, which satisfies the
    /// kill; every other failure is propagated.
    async fn delete_include(&self, shop: &Shop, url: &str) -> anyhow::Result<()> {
        match self.tokens.as_ref() {
            Some(manager) => {
                let result = manager
                    .call_api(shop.tenant_id, shop.id, |client, token| async move {
                        client
                            .delete_template_include(&token, LOCATION_HEADER)
                            .await
                    })
                    .await;
                match result {
                    Ok(_) => Ok(()),
                    Err(error)
                        if matches!(
                            error.downcast_ref::<ShoptetError>(),
                            Some(ShoptetError::Upstream { status: 404 })
                        ) =>
                    {
                        Ok(())
                    }
                    Err(error) => {
                        Err(error).context("delete the Shoptet /api/template-include reservation")
                    }
                }
            }
            None => {
                let delete_url = format!("{}/{LOCATION_HEADER}", url.trim_end_matches('/'));
                let status = self
                    .client
                    .delete(&delete_url)
                    .send()
                    .await
                    .context("send the Shoptet template-include delete")?
                    .status();
                if !status.is_success() && status != reqwest::StatusCode::NOT_FOUND {
                    anyhow::bail!("the Shoptet template-include delete returned HTTP {status}");
                }
                Ok(())
            }
        }
    }

    /// Writes the shop's `/api/template-include` snippets, skipping the network when the rendered
    /// `(head_html, body_html)` pair is byte-identical to the last *accepted* push.
    ///
    /// A killed shop has its `common-header` reservation deleted instead of replaced: the location
    /// disappears, so no blank gap stays behind on the merchant's pages.
    ///
    /// On the production path (`require_include_target`) a missing include target or missing
    /// Shoptet API configuration is an error, so a publish can never be marked `Live` while the
    /// storefront loader was never installed (audit P0-05).
    async fn sync_template_include(
        &self,
        shop: &Shop,
        setup: &SetupDocument,
        shop_template: Option<&str>,
    ) -> anyhow::Result<()> {
        let Some(url) = self.template_include_url.as_deref() else {
            if self.require_include_target {
                anyhow::bail!(
                    "{} must be configured for production Shoptet publishes; without the \
                     /api/template-include loader the shop would be marked Live with no \
                     placements on the storefront",
                    TEMPLATE_INCLUDE_URL_ENV
                );
            }
            return Ok(());
        };
        if self.require_include_target && self.tokens.is_none() {
            anyhow::bail!(
                "the Shoptet API credentials (SHOPTET_CLIENT_ID, SHOPTET_CLIENT_SECRET, \
                 SHOPTET_REDIRECT_URI) must be configured for production Shoptet publishes; \
                 without them the /api/template-include push cannot authenticate"
            );
        }
        let Some(cdn_base_url) = self.purger.cdn_base_url() else {
            anyhow::bail!(
                "{} is unset, so the #sc-boot snippet cannot point at /s/{{shop_id}}.json",
                crate::purge::CDN_BASE_URL_ENV
            );
        };
        let payload = render_boot_include(
            setup,
            shop_template,
            cdn_base_url,
            self.loader_url.as_deref(),
        )?;
        let hash = Self::snippet_hash(&payload);
        if self.cached_snippet_hash(shop.id) == Some(hash) {
            tracing::debug!(
                shop_id = shop.id,
                "the /api/template-include snippets are unchanged; skipping the push"
            );
            return Ok(());
        }
        if setup.kill {
            self.delete_include(shop, url).await?;
        } else {
            self.push_include(shop, url, &payload).await?;
        }
        // The dedup hash is remembered only after the provider accepted the change, so a failed
        // include is retried by the next publish instead of being skipped as a false no-op.
        self.remember_snippet_hash(shop.id, hash);
        tracing::info!(
            shop_id = shop.id,
            kill = setup.kill,
            chars = payload.body_html.chars().count(),
            "updated the Shoptet /api/template-include snippets"
        );
        Ok(())
    }
}

#[async_trait]
impl Publisher for ShoptetPublisher {
    async fn publish(
        &self,
        shop: &Shop,
        setup: &SetupDocument,
    ) -> sc_core::Result<sc_core::PublishId> {
        // Check monotonicity *before* touching `/s/{shop}.json`: an older retry must never
        // overwrite the live setup file while `/v/{shop}.json` still advertises the newer version.
        self.ensure_version_does_not_regress(shop.id, setup.version)?;

        let setup_path = self.setup_path(shop.id);
        let setup_bytes = serde_json::to_vec(setup).context("serialize the setup document")?;
        sc_core::artifacts::write_atomic(&setup_path, &setup_bytes)
            .context("write the setup document")?;
        verify_setup_read_back(&setup_path, shop.id, setup.version)?;

        let version_bytes = sc_core::artifacts::version_payload_bytes(shop.id, setup)
            .context("serialize the version payload")?;
        let version_path = self.version_path(shop.id);
        sc_core::artifacts::write_atomic(&version_path, &version_bytes)
            .context("write the version document")?;
        verify_bytes_read_back(&version_path, &version_bytes)?;

        let shop_template = self.shop_template_context(shop).await;
        if self.require_include_target {
            // Production: a failed or missing include must fail the publish so the worker never
            // fires `AllTargetsAcked` before the storefront loader is in place (audit P0-05).
            self.sync_template_include(shop, setup, shop_template.as_deref())
                .await
                .context("Shoptet /api/template-include sync failed")?;
        } else if let Err(error) = self
            .sync_template_include(shop, setup, shop_template.as_deref())
            .await
        {
            // Explicit local mock mode: the CDN artifacts stay published and the failure is
            // visible in the logs, exactly as local development has always behaved.
            tracing::warn!(shop_id = shop.id, %error, "shoptet template include failed");
        }
        match self.purger.purge_shop(shop.id).await {
            Ok(outcome) => tracing::debug!(shop_id = shop.id, ?outcome, "cloudflare purge result"),
            Err(error) => {
                tracing::warn!(shop_id = shop.id, %error, "cloudflare cache purge failed")
            }
        }
        Ok(shop.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::purge::{cache_tag, purge_urls};
    use sc_core::setup::VersionCheckPayload;
    use sc_core::{Platform, TenantId};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread::JoinHandle;

    fn shop() -> Shop {
        Shop {
            id: 41,
            tenant_id: TenantId(9),
            platform: Platform::Shoptet,
            time_zone: "Europe/Prague".to_string(),
            currency: "CZK".to_string(),
        }
    }

    fn root() -> PathBuf {
        std::env::temp_dir().join(format!("sc-shoptet-publish-{}", uuid::Uuid::new_v4()))
    }

    fn scripted_server(responses: Vec<String>) -> (u16, JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("local addr").port();
        let handle = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for response in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buffer = [0u8; 16 * 1024];
                let read = stream.read(&mut buffer).unwrap_or(0);
                requests.push(String::from_utf8_lossy(&buffer[..read]).to_string());
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
            requests
        });
        (port, handle)
    }

    fn ok_json(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn request_body(request: &str) -> serde_json::Value {
        let (_, body) = request.split_once("\r\n\r\n").expect("request body");
        serde_json::from_str(body).expect("request JSON")
    }

    fn setup_with_version(version: u64) -> SetupDocument {
        let mut setup = SetupDocument::new(41, version, chrono::Utc::now());
        setup.placements = vec![serde_json::json!({
            "id": 101,
            "format": "strip",
            "page_types": ["cart"],
            "anchor": { "preset": "shoptet.step.cart.strip" },
            "collapsed": false,
        })];
        setup
    }

    #[test]
    fn artifact_paths_are_stable() {
        let publisher =
            ShoptetPublisher::with_template_include("/tmp/cdn", None).expect("publisher");
        assert!(publisher
            .setup_path(5)
            .ends_with(std::path::Path::new("s/5.json")));
        assert!(publisher
            .version_path(5)
            .ends_with(std::path::Path::new("v/5.json")));
    }

    #[test]
    fn an_unsafe_template_include_endpoint_is_rejected() {
        assert!(ShoptetPublisher::with_template_include(
            "/tmp/cdn",
            Some("http://shop.cz/x".into())
        )
        .is_err());
        assert!(ShoptetPublisher::with_template_include(
            "/tmp/cdn",
            Some("javascript:alert(1)".into())
        )
        .is_err());
        assert!(ShoptetPublisher::with_template_include(
            "/tmp/cdn",
            Some("https://api.shoptet.cz/x".into())
        )
        .is_ok());
    }

    #[test]
    fn an_unsafe_loader_url_is_rejected() {
        for loader in [
            "http://cdn.example/sc.js",
            "https://cdn.example/sc.js",
            "https://cdn.merchant.example.eu/sc.js",
            "https://cdn.myshoptet.com.evil.example/sc.js",
        ] {
            assert!(
                ShoptetPublisher::with_targets(
                    "/tmp/cdn",
                    None,
                    Some(loader.to_string()),
                    CloudflarePurger::disabled()
                )
                .is_err(),
                "{loader} must be rejected: a live shop loads sc.js from the Addon Repository"
            );
        }
        assert!(ShoptetPublisher::with_targets(
            "/tmp/cdn",
            None,
            Some("https://cdn.myshoptet.com/usr/merchant/addons/sc.js".to_string()),
            CloudflarePurger::disabled()
        )
        .is_ok());
    }

    #[tokio::test]
    async fn publishing_writes_both_artifacts_atomically() {
        let root = root();
        let publisher =
            ShoptetPublisher::for_loopback_targets(&root, None, None, CloudflarePurger::disabled())
                .expect("publisher");
        let setup = SetupDocument::new(41, 12, chrono::Utc::now());

        let published = publisher.publish(&shop(), &setup).await.expect("publish");
        assert_eq!(published, 41);

        let document: serde_json::Value =
            serde_json::from_slice(&std::fs::read(publisher.setup_path(41)).expect("setup file"))
                .expect("setup json");
        assert_eq!(document["version"], 12);
        assert_eq!(document["schema"], 3);

        let version: VersionCheckPayload = serde_json::from_slice(
            &std::fs::read(publisher.version_path(41)).expect("version file"),
        )
        .expect("version json");
        assert_eq!(version.shop_id, 41);
        assert_eq!(version.version, 12);

        let leftovers = std::fs::read_dir(root.join(SETUP_DIR))
            .expect("list artifacts")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(leftovers, 0, "atomic writes leave no .tmp files");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn with_pool_keeps_the_publisher_constructible_without_a_database() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://user:pass@127.0.0.1:1/db")
            .expect("lazy pool");
        let publisher = ShoptetPublisher::with_template_include("/tmp/cdn", None)
            .expect("publisher")
            .with_pool(pool);
        assert!(publisher
            .setup_path(5)
            .ends_with(std::path::Path::new("s/5.json")));
    }

    #[test]
    fn the_version_read_back_gate_rejects_mismatched_bytes() {
        let root = root();
        let publisher = ShoptetPublisher::with_template_include(&root, None).expect("publisher");
        let path = publisher.version_path(41);
        let bytes = serde_json::to_vec(&VersionCheckPayload {
            shop_id: 41,
            version: 12,
            kill: false,
            server_time: chrono::Utc::now(),
        })
        .expect("version bytes");
        sc_core::artifacts::write_atomic(&path, &bytes).expect("write version");
        assert!(verify_bytes_read_back(&path, &bytes).is_ok());
        assert!(
            verify_bytes_read_back(&path, b"{\"shop_id\":41}").is_err(),
            "a truncated /v artifact must fail the read-back"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_read_back_gate_rejects_a_missing_or_mismatched_setup() {
        let root = root();
        let publisher = ShoptetPublisher::with_template_include(&root, None).expect("publisher");
        let setup = setup_with_version(12);
        let path = publisher.setup_path(41);

        assert!(
            verify_setup_read_back(&path, 41, 12).is_err(),
            "missing file"
        );

        sc_core::artifacts::write_atomic(&path, &serde_json::to_vec(&setup).expect("bytes"))
            .expect("write setup");
        assert!(verify_setup_read_back(&path, 41, 12).is_ok());
        assert!(
            verify_setup_read_back(&path, 41, 13).is_err(),
            "version mismatch"
        );
        assert!(
            verify_setup_read_back(&path, 42, 12).is_err(),
            "shop mismatch"
        );

        sc_core::artifacts::write_atomic(&path, b"{\\rtf1 not json").expect("write garbage");
        assert!(verify_setup_read_back(&path, 41, 12).is_err(), "unparsable");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn the_version_file_only_advances_after_the_setup_reads_back() {
        let root = root();
        let publisher =
            ShoptetPublisher::for_loopback_targets(&root, None, None, CloudflarePurger::disabled())
                .expect("publisher");
        publisher
            .publish(&shop(), &setup_with_version(12))
            .await
            .expect("publish v12");

        let version: VersionCheckPayload =
            serde_json::from_slice(&std::fs::read(publisher.version_path(41)).expect("version"))
                .expect("version json");
        assert_eq!(version.version, 12);
        let setup: serde_json::Value =
            serde_json::from_slice(&std::fs::read(publisher.setup_path(41)).expect("setup"))
                .expect("setup json");
        assert_eq!(setup["version"], version.version as u64);

        let error = publisher
            .publish(&shop(), &setup_with_version(11))
            .await
            .expect_err("an older version must not replace a newer one");
        assert!(format!("{error}").contains("refusing to publish 11"));
        let version: VersionCheckPayload =
            serde_json::from_slice(&std::fs::read(publisher.version_path(41)).expect("version"))
                .expect("version json");
        assert_eq!(version.version, 12);
        let setup_after: serde_json::Value =
            serde_json::from_slice(&std::fs::read(publisher.setup_path(41)).expect("setup"))
                .expect("setup json");
        assert_eq!(
            setup_after["version"], 12,
            "a rejected version regression must not overwrite /s/{{shop}}.json either"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_publish_pushes_the_template_include_and_purges_the_exact_urls() {
        let (port, handle) = scripted_server(vec![
            ok_json(r#"{"success":true}"#),
            ok_json(r#"{"success":true}"#),
        ]);
        let base = format!("http://127.0.0.1:{port}");
        let loader = "https://cdn.myshoptet.com/usr/merchant/addons/sc.js";
        let purger = CloudflarePurger::for_loopback("zone-9", "token", &base, &base)
            .expect("loopback purger");
        let root = root();
        let publisher = ShoptetPublisher::for_loopback_targets(
            &root,
            Some(format!("{base}/template-include")),
            Some(loader.to_string()),
            purger,
        )
        .expect("publisher");

        let published = publisher
            .publish(&shop(), &setup_with_version(14))
            .await
            .expect("publish");
        assert_eq!(published, 41);

        let requests = handle.join().expect("server thread");
        assert_eq!(requests.len(), 2);

        let include = &requests[0];
        assert!(include.starts_with("POST /template-include HTTP/1.1"));
        let include_body = request_body(include);
        let snippets = include_body["data"]["snippets"]
            .as_array()
            .expect("the OpenAPI data.snippets envelope");
        assert_eq!(snippets.len(), 2);
        assert_eq!(snippets[0]["location"], "common-header");
        assert_eq!(snippets[1]["location"], "common-footer");
        let head_html = snippets[0]["html"].as_str().expect("head html");
        assert!(head_html.contains("id=\"sc-cls\""));
        assert!(head_html.contains("[data-sc-placement=\"101\"]"));
        let body_html = snippets[1]["html"].as_str().expect("body html");
        assert!(body_html.contains("id=\"sc-boot\""));
        assert!(body_html.contains(&format!("\"setup_url\":\"{base}/s/41.json\"")));
        assert!(body_html.contains(loader));
        assert!(
            body_html.chars().count() < crate::template_include::BOOT_TARGET_CHARS,
            "the compiled setup is never inlined: {body_html}"
        );

        let purge = &requests[1];
        assert!(purge.starts_with("POST /client/v4/zones/zone-9/purge_cache HTTP/1.1"));
        let purge_body = request_body(purge);
        assert_eq!(
            purge_body["files"],
            serde_json::json![purge_urls(&base, 41)],
            "exact artifact URLs are purged"
        );
        assert_eq!(purge_body["tags"], serde_json::json![vec![cache_tag(41)]]);

        let version: VersionCheckPayload =
            serde_json::from_slice(&std::fs::read(publisher.version_path(41)).expect("version"))
                .expect("version json");
        assert_eq!(version.version, 14);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_failing_template_include_never_unpublishes_the_artifacts() {
        let (port, handle) = scripted_server(vec![
            "HTTP/1.1 500 Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_string(),
            ok_json(r#"{"success":true}"#),
        ]);
        let base = format!("http://127.0.0.1:{port}");
        let root = root();
        let publisher = ShoptetPublisher::for_loopback_targets(
            &root,
            Some(format!("{base}/template-include")),
            Some("https://cdn.myshoptet.com/usr/merchant/addons/sc.js".to_string()),
            CloudflarePurger::for_loopback("zone-9", "token", &base, &base)
                .expect("loopback purger"),
        )
        .expect("publisher");

        assert_eq!(
            publisher
                .publish(&shop(), &setup_with_version(15))
                .await
                .expect("publish"),
            41
        );
        assert!(publisher.setup_path(41).exists());
        assert!(publisher.version_path(41).exists());
        assert_eq!(
            publisher.cached_snippet_hash(41),
            None,
            "a failed push is not remembered, so the next publish retries it"
        );
        let requests = handle.join().expect("server thread");
        assert_eq!(requests.len(), 2);
        assert!(requests[0].starts_with("POST /template-include HTTP/1.1"));
        assert!(requests[1].starts_with("POST /client/v4/zones/zone-9/purge_cache HTTP/1.1"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn an_oversized_header_never_reaches_the_template_include_endpoint() {
        let (port, handle) = scripted_server(vec![ok_json(r#"{"success":true}"#)]);
        let base = format!("http://127.0.0.1:{port}");
        let root = root();
        let publisher = ShoptetPublisher::for_loopback_targets(
            &root,
            Some(format!("{base}/template-include")),
            Some("https://cdn.myshoptet.com/usr/merchant/addons/sc.js".to_string()),
            CloudflarePurger::for_loopback("zone-9", "token", &base, &base)
                .expect("loopback purger"),
        )
        .expect("publisher");

        let mut setup = setup_with_version(16);
        for index in 0..120 {
            setup.placements.push(serde_json::json!({
                "id": 700 + index,
                "format": "strip",
                "page_types": ["home", "category", "product", "cart"],
                "anchor": { "preset": "shoptet.step.home.top" },
                "collapsed": false,
            }));
        }
        assert_eq!(
            publisher.publish(&shop(), &setup).await.expect("publish"),
            41
        );

        let requests = handle.join().expect("server thread");
        assert_eq!(requests.len(), 1, "only the purge is sent: {requests:?}");
        assert!(requests[0].starts_with("POST /client/v4/zones/zone-9/purge_cache HTTP/1.1"));
        assert_eq!(publisher.cached_snippet_hash(41), None);
        assert!(
            publisher.setup_path(41).exists(),
            "the CDN artifacts are still published"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn consecutive_pacing_publishes_push_the_snippets_once() {
        let (port, handle) = scripted_server(vec![
            ok_json(r#"{"success":true}"#),
            ok_json(r#"{"success":true}"#),
            ok_json(r#"{"success":true}"#),
        ]);
        let base = format!("http://127.0.0.1:{port}");
        let root = root();
        let publisher = ShoptetPublisher::for_loopback_targets(
            &root,
            Some(format!("{base}/template-include")),
            Some("https://cdn.myshoptet.com/usr/merchant/addons/sc.js".to_string()),
            CloudflarePurger::for_loopback("zone-9", "token", &base, &base)
                .expect("loopback purger"),
        )
        .expect("publisher");

        publisher
            .publish(&shop(), &setup_with_version(12))
            .await
            .expect("publish v12");
        publisher
            .publish(&shop(), &setup_with_version(13))
            .await
            .expect("publish v13");

        let requests = handle.join().expect("server thread");
        assert_eq!(requests.len(), 3, "one push and two purges: {requests:?}");
        assert!(requests[0].starts_with("POST /template-include HTTP/1.1"));
        assert!(requests[1].starts_with("POST /client/v4/zones/zone-9/purge_cache HTTP/1.1"));
        assert!(requests[2].starts_with("POST /client/v4/zones/zone-9/purge_cache HTTP/1.1"));
        assert!(publisher.cached_snippet_hash(41).is_some());

        let setup: serde_json::Value =
            serde_json::from_slice(&std::fs::read(publisher.setup_path(41)).expect("setup"))
                .expect("setup json");
        assert_eq!(
            setup["version"], 13,
            "the CDN artifact still advances on every publish"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_killed_setup_deletes_the_common_header_reservation() {
        let (port, handle) = scripted_server(vec![
            ok_json(r#"{"success":true}"#),
            ok_json(r#"{"success":true}"#),
            ok_json(r#"{"success":true}"#),
            ok_json(r#"{"success":true}"#),
        ]);
        let base = format!("http://127.0.0.1:{port}");
        let root = root();
        let publisher = ShoptetPublisher::for_loopback_targets(
            &root,
            Some(format!("{base}/template-include")),
            Some("https://cdn.myshoptet.com/usr/merchant/addons/sc.js".to_string()),
            CloudflarePurger::for_loopback("zone-9", "token", &base, &base)
                .expect("loopback purger"),
        )
        .expect("publisher");

        publisher
            .publish(&shop(), &setup_with_version(12))
            .await
            .expect("publish the live setup");
        let mut killed = setup_with_version(13);
        killed.kill = true;
        publisher
            .publish(&shop(), &killed)
            .await
            .expect("publish the killed setup");

        let requests = handle.join().expect("server thread");
        assert_eq!(requests.len(), 4);
        assert!(requests[0].starts_with("POST /template-include HTTP/1.1"));
        assert!(requests[1].starts_with("POST /client/v4/zones/zone-9/purge_cache HTTP/1.1"));
        assert!(
            requests[2].starts_with("DELETE /template-include/common-header HTTP/1.1"),
            "a killed shop reserves zero height: {}",
            requests[2]
        );
        assert!(requests[3].starts_with("POST /client/v4/zones/zone-9/purge_cache HTTP/1.1"));

        let version: VersionCheckPayload =
            serde_json::from_slice(&std::fs::read(publisher.version_path(41)).expect("version"))
                .expect("version json");
        assert!(version.kill, "cached tabs still read the kill switch");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_401_on_the_include_push_renews_the_short_lived_token_once() {
        const DURABLE: &str = "durable-addon-token-do-not-leak";
        let (oauth_port, oauth_server) = scripted_server(vec![
            ok_json(r#"{"access_token":"publish-token-a","expires_in":1800}"#),
            ok_json(r#"{"access_token":"publish-token-b","expires_in":1800}"#),
        ]);
        let (app_port, app_server) = scripted_server(vec![
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_string(),
            ok_json(r#"{"success":true}"#),
            ok_json(r#"{"success":true}"#),
        ]);
        let base = format!("http://127.0.0.1:{app_port}");
        let store = std::sync::Arc::new(crate::oauth::MemoryCredentialStore::default());
        store.seed(
            9,
            41,
            crate::oauth::InstallCredentials {
                durable_addon_token: Some(DURABLE.to_string()),
                oauth_server_url: Some(format!("http://127.0.0.1:{oauth_port}")),
                ..Default::default()
            },
        );
        let manager = crate::oauth::ShoptetTokenManager::with_store(
            store,
            crate::client::ShoptetClient::for_loopback(
                crate::client::ShoptetClientConfig {
                    api_base_url: base.clone(),
                    oauth_base_url: base.clone(),
                    client_id: "client-id".to_string(),
                    client_secret: "client-secret".to_string(),
                    redirect_uri: "https://admin.example.cz/cb".to_string(),
                },
                Duration::from_secs(2),
                Duration::from_secs(5),
            )
            .expect("loopback client"),
        );
        let purger = CloudflarePurger::for_loopback("zone-9", "token", &base, &base)
            .expect("loopback purger");
        let root = root();
        let publisher = ShoptetPublisher::for_loopback_targets(
            &root,
            Some(format!("{base}/template-include")),
            Some("https://cdn.myshoptet.com/usr/merchant/addons/sc.js".to_string()),
            purger,
        )
        .expect("publisher")
        .with_token_manager_for_test(manager);

        publisher
            .publish(&shop(), &setup_with_version(21))
            .await
            .expect("publish");

        assert_eq!(
            oauth_server.join().expect("oauth thread").len(),
            2,
            "one initial mint and exactly one renewal"
        );
        let requests = app_server.join().expect("app thread");
        assert_eq!(
            requests.len(),
            3,
            "the rejected push, the retried push and the purge: {requests:?}"
        );
        assert!(requests[0].starts_with("POST /api/template-include "));
        assert!(requests[1].starts_with("POST /api/template-include "));
        let first = requests[0].to_ascii_lowercase();
        assert!(
            first.contains("shoptet-access-token: publish-token-a"),
            "the first push carries the first minted token: {first}"
        );
        let second = requests[1].to_ascii_lowercase();
        assert!(
            second.contains("shoptet-access-token: publish-token-b"),
            "the retry carries the renewed token: {second}"
        );
        for request in &requests[..2] {
            let lower = request.to_ascii_lowercase();
            assert!(
                !lower.contains("authorization: bearer"),
                "the include push never carries a Bearer credential: {lower}"
            );
            assert!(
                !lower.contains(&DURABLE.to_ascii_lowercase()),
                "the durable token never reaches the include endpoint: {lower}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Audit P0-05: on the production path a missing `SHOPTET_TEMPLATE_INCLUDE_URL` must fail
    /// the publish instead of silently marking the shop Live with no storefront loader.
    #[tokio::test]
    async fn production_publish_without_an_include_target_fails() {
        let root = root();
        let publisher = ShoptetPublisher::for_loopback_targets(
            &root,
            None,
            Some("https://cdn.myshoptet.com/usr/merchant/addons/sc.js".to_string()),
            CloudflarePurger::disabled(),
        )
        .expect("publisher")
        .with_require_include_target(true);

        let error = publisher
            .publish(&shop(), &setup_with_version(30))
            .await
            .expect_err("a missing include target must fail a production publish");
        assert!(
            format!("{error:#}").contains(TEMPLATE_INCLUDE_URL_ENV),
            "the error names the missing setting: {error:#}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Audit P0-05: on the production path a missing Shoptet API credential configuration must
    /// fail the publish: the include push cannot authenticate without a token manager.
    #[tokio::test]
    async fn production_publish_without_api_credentials_fails() {
        let root = root();
        let publisher = ShoptetPublisher::for_loopback_targets(
            &root,
            Some("https://api.myshoptet.com/api/template-include".to_string()),
            Some("https://cdn.myshoptet.com/usr/merchant/addons/sc.js".to_string()),
            CloudflarePurger::disabled(),
        )
        .expect("publisher")
        .with_require_include_target(true);

        let error = publisher
            .publish(&shop(), &setup_with_version(31))
            .await
            .expect_err("missing API credentials must fail a production publish");
        assert!(
            format!("{error:#}").contains("SHOPTET_CLIENT_ID"),
            "the error names the missing credentials: {error:#}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Builds a loopback publisher in production-strict mode with an in-memory token manager,
    /// so the production failure modes can be exercised against scripted servers.
    fn production_loopback_publisher(root: &Path, base: &str, oauth_port: u16) -> ShoptetPublisher {
        const DURABLE: &str = "durable-addon-token-do-not-leak";
        let store = std::sync::Arc::new(crate::oauth::MemoryCredentialStore::default());
        store.seed(
            9,
            41,
            crate::oauth::InstallCredentials {
                durable_addon_token: Some(DURABLE.to_string()),
                oauth_server_url: Some(format!("http://127.0.0.1:{oauth_port}")),
                ..Default::default()
            },
        );
        let manager = crate::oauth::ShoptetTokenManager::with_store(
            store,
            crate::client::ShoptetClient::for_loopback(
                crate::client::ShoptetClientConfig {
                    api_base_url: base.to_string(),
                    oauth_base_url: base.to_string(),
                    client_id: "client-id".to_string(),
                    client_secret: "client-secret".to_string(),
                    redirect_uri: "https://admin.example.cz/cb".to_string(),
                },
                Duration::from_secs(2),
                Duration::from_secs(5),
            )
            .expect("loopback client"),
        );
        ShoptetPublisher::for_loopback_targets(
            root,
            Some(format!("{base}/api/template-include")),
            Some("https://cdn.myshoptet.com/usr/merchant/addons/sc.js".to_string()),
            CloudflarePurger::for_loopback("zone-9", "token", base, base).expect("loopback purger"),
        )
        .expect("publisher")
        .with_token_manager_for_test(manager)
        .with_require_include_target(true)
    }

    /// Audit P0-05: a rejected include on the production path propagates as an error so the
    /// worker never fires `AllTargetsAcked`; the dedup hash stays unset so the next publish
    /// retries the push.
    #[tokio::test]
    async fn production_include_rejection_fails_the_publish_and_is_retried() {
        let (oauth_port, oauth_server) = scripted_server(vec![ok_json(
            r#"{"access_token":"publish-token-a","expires_in":1800}"#,
        )]);
        let (app_port, app_server) = scripted_server(vec![
            // First publish: the include is rejected with a non-retryable status.
            "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
            // Second publish: the include is accepted, then the purge runs.
            ok_json(r#"{"success":true}"#),
            ok_json(r#"{"success":true}"#),
        ]);
        let base = format!("http://127.0.0.1:{app_port}");
        let root = root();
        let publisher = production_loopback_publisher(&root, &base, oauth_port);

        let error = publisher
            .publish(&shop(), &setup_with_version(32))
            .await
            .expect_err("a rejected include must fail a production publish");
        assert!(
            format!("{error:#}").contains("template-include"),
            "the error surfaces the provider rejection: {error:#}"
        );
        assert_eq!(
            publisher.cached_snippet_hash(41),
            None,
            "a rejected include is not remembered, so the next publish retries it"
        );

        // The next publish retries the include and succeeds.
        publisher
            .publish(&shop(), &setup_with_version(33))
            .await
            .expect("the retry succeeds");
        assert!(
            publisher.cached_snippet_hash(41).is_some(),
            "the accepted include is remembered"
        );

        let requests = app_server.join().expect("app thread");
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.starts_with("POST /api/template-include "))
                .count(),
            2,
            "the failed include was retried on the next publish: {requests:?}"
        );
        assert_eq!(
            oauth_server.join().expect("oauth thread").len(),
            1,
            "the minted token is reused across both publishes"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Audit P0-05: a failed kill delete on the production path propagates as an error.
    #[tokio::test]
    async fn production_kill_delete_failure_fails_the_publish() {
        let (oauth_port, oauth_server) = scripted_server(vec![ok_json(
            r#"{"access_token":"publish-token-a","expires_in":1800}"#,
        )]);
        let (app_port, app_server) = scripted_server(vec![
            "HTTP/1.1 500 Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_string(),
        ]);
        let base = format!("http://127.0.0.1:{app_port}");
        let root = root();
        let publisher = production_loopback_publisher(&root, &base, oauth_port);

        let mut killed = setup_with_version(34);
        killed.kill = true;
        let error = publisher
            .publish(&shop(), &killed)
            .await
            .expect_err("a failed kill delete must fail a production publish");
        assert!(
            format!("{error:#}").contains("template-include"),
            "the error surfaces the delete failure: {error:#}"
        );
        assert_eq!(
            publisher.cached_snippet_hash(41),
            None,
            "a failed delete is not remembered"
        );
        let requests = app_server.join().expect("app thread");
        assert!(
            requests
                .iter()
                .any(|request| request.starts_with("DELETE /api/template-include/common-header ")),
            "the kill delete went through the shared client: {requests:?}"
        );
        drop(oauth_server.join());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Audit P0-05: a 404 on the kill delete means the reservation is already gone, which
    /// satisfies the kill; the publish still succeeds.
    #[tokio::test]
    async fn production_kill_delete_tolerates_an_already_absent_reservation() {
        let (oauth_port, oauth_server) = scripted_server(vec![ok_json(
            r#"{"access_token":"publish-token-a","expires_in":1800}"#,
        )]);
        let (app_port, app_server) = scripted_server(vec![
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
            ok_json(r#"{"success":true}"#),
        ]);
        let base = format!("http://127.0.0.1:{app_port}");
        let root = root();
        let publisher = production_loopback_publisher(&root, &base, oauth_port);

        let mut killed = setup_with_version(35);
        killed.kill = true;
        publisher
            .publish(&shop(), &killed)
            .await
            .expect("a 404 on the delete still satisfies the kill");

        let requests = app_server.join().expect("app thread");
        assert!(
            requests
                .iter()
                .any(|request| request.starts_with("DELETE /api/template-include/common-header ")),
            "the kill delete went through the shared client: {requests:?}"
        );
        drop(oauth_server.join());
        let _ = std::fs::remove_dir_all(&root);
    }
}
