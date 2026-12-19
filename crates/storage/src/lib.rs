//! Object storage for the artifacts a storefront loads directly from the CDN.
//!
//! Two artifacts live here and nothing else: the immutable, content-addressed banner images
//! (`m/{hash}.{ext}`) and the compiled shop setup/version documents (`s/{shop}.json`,
//! `v/{shop}.json`) that `sc-workers` publishes. Both are served by Cloudflare from an R2 bucket
//! behind a custom domain, so no shopper request ever reaches our servers (`AGENTS.md` §4).
//!
//! Cloudflare R2 is reached with [`R2ObjectStore`], which signs path-style S3 requests itself
//! (see [`sigv4`]) with only `hmac` and `sha2`: the S3 SDK crates are not approved workspace
//! dependencies. [`LocalObjectStore`] is the development and test stand-in that writes the same
//! object keys under a local directory, so offline Playwright and integration runs keep working.

pub mod sigv4;

use anyhow::Context;
use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use reqwest::header;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Banners are content-addressed, so one URL never changes its bytes.
pub const CACHE_CONTROL_IMMUTABLE: &str = "public, max-age=31536000, immutable";
pub const CACHE_CONTROL_SETUP: &str =
    "public, max-age=300, s-maxage=3600, stale-while-revalidate=86400";
pub const CACHE_CONTROL_VERSION: &str = "public, max-age=30, s-maxage=60";
pub const CONTENT_TYPE_JSON: &str = "application/json; charset=utf-8";

pub const R2_REGION: &str = "auto";
pub const R2_SERVICE: &str = "s3";
pub const DEFAULT_BUCKET: &str = "merchant-cdn";
pub const DEFAULT_JURISDICTION: &str = "eu";
pub const REDACTED: &str = "[REDACTED]";

pub const ACCOUNT_ID_ENV: &str = "R2_ACCOUNT_ID";
pub const BUCKET_ENV: &str = "R2_BUCKET";
pub const ACCESS_KEY_ID_ENV: &str = "R2_ACCESS_KEY_ID";
pub const SECRET_ACCESS_KEY_ENV: &str = "R2_SECRET_ACCESS_KEY";
pub const JURISDICTION_ENV: &str = "R2_JURISDICTION";
pub const CDN_PUBLIC_BASE_URL_ENV: &str = "CDN_PUBLIC_BASE_URL";

/// The key of an uploaded banner, under the immutable name its bytes hash to.
pub fn banner_object_key(hash: &str, extension: &str) -> String {
    format!("m/{hash}.{extension}")
}

pub fn setup_object_key(shop_id: i64) -> String {
    format!("s/{shop_id}.json")
}

pub fn version_object_key(shop_id: i64) -> String {
    format!("v/{shop_id}.json")
}

/// An object key is a relative path of `[A-Za-z0-9._-]` segments. Rejecting everything else here
/// keeps a traversal key from ever being signed for R2 or joined onto the local CDN root.
pub fn validate_object_key(key: &str) -> anyhow::Result<()> {
    if key.is_empty() {
        anyhow::bail!("object key must not be empty");
    }
    if key.len() > 1024 {
        anyhow::bail!("object key exceeds 1024 bytes");
    }
    if key.starts_with('/') || key.ends_with('/') {
        anyhow::bail!("object key {key} must be a relative path without a trailing slash");
    }
    for segment in key.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            anyhow::bail!("object key {key} has an invalid path segment");
        }
        if !segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        {
            anyhow::bail!("object key {key} contains a character outside [A-Za-z0-9._-]");
        }
    }
    Ok(())
}

/// Credentials and endpoint of one R2 bucket, plus the public origin it is served from.
///
/// `Debug` prints [`REDACTED`] for the secret: configuration is logged at startup and a stray
/// `{:?}` must never put an R2 secret in a log line.
#[derive(Clone)]
pub struct R2Config {
    /// `https://<account>.eu.r2.cloudflarestorage.com` for an EU-jurisdiction bucket.
    pub endpoint_base: String,
    pub bucket: String,
    /// `auto` for R2 SigV4.
    pub region: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub cdn_public_base_url: String,
}

impl fmt::Debug for R2Config {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("R2Config")
            .field("endpoint_base", &self.endpoint_base)
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .field("access_key_id", &self.access_key_id)
            .field("access_key_secret", &REDACTED)
            .field("cdn_public_base_url", &self.cdn_public_base_url)
            .finish()
    }
}

/// The EU endpoint keeps objects inside EU jurisdiction; the global one is the default region.
pub fn endpoint_base(account_id: &str, jurisdiction: &str) -> String {
    if jurisdiction.eq_ignore_ascii_case(DEFAULT_JURISDICTION) {
        format!("https://{account_id}.eu.r2.cloudflarestorage.com")
    } else {
        format!("https://{account_id}.r2.cloudflarestorage.com")
    }
}

fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

impl R2Config {
    pub fn new(
        account_id: &str,
        bucket: &str,
        access_key_id: &str,
        secret_access_key: &str,
        jurisdiction: &str,
        cdn_public_base_url: &str,
    ) -> Self {
        Self {
            endpoint_base: endpoint_base(account_id, jurisdiction),
            bucket: bucket.to_string(),
            region: R2_REGION.to_string(),
            access_key_id: access_key_id.to_string(),
            secret_access_key: secret_access_key.to_string(),
            cdn_public_base_url: cdn_public_base_url.trim_end_matches('/').to_string(),
        }
    }

    /// `Ok(None)` when R2 is not configured at all, which is what development and CI run with.
    /// A partially configured bucket is an error: silently falling back to local disk would leave
    /// a production storefront loading banners from a directory nobody serves.
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        let account_id = non_empty(std::env::var(ACCOUNT_ID_ENV).ok());
        let access_key_id = non_empty(std::env::var(ACCESS_KEY_ID_ENV).ok());
        let secret_access_key = non_empty(std::env::var(SECRET_ACCESS_KEY_ENV).ok());
        let configured = [&account_id, &access_key_id, &secret_access_key]
            .into_iter()
            .filter(|value| value.is_some())
            .count();
        if configured == 0 {
            return Ok(None);
        }
        let (Some(account_id), Some(access_key_id), Some(secret_access_key)) =
            (account_id, access_key_id, secret_access_key)
        else {
            anyhow::bail!(
                "{ACCOUNT_ID_ENV}, {ACCESS_KEY_ID_ENV} and {SECRET_ACCESS_KEY_ENV} must be set together"
            );
        };
        let bucket = non_empty(std::env::var(BUCKET_ENV).ok()).unwrap_or_default();
        let bucket = if bucket.is_empty() {
            DEFAULT_BUCKET.to_string()
        } else {
            bucket
        };
        let jurisdiction = non_empty(std::env::var(JURISDICTION_ENV).ok()).unwrap_or_default();
        let jurisdiction = if jurisdiction.is_empty() {
            DEFAULT_JURISDICTION.to_string()
        } else {
            jurisdiction
        };
        let cdn_public_base_url =
            non_empty(std::env::var(CDN_PUBLIC_BASE_URL_ENV).ok()).unwrap_or_default();
        Ok(Some(Self::new(
            &account_id,
            &bucket,
            &access_key_id,
            &secret_access_key,
            &jurisdiction,
            &cdn_public_base_url,
        )))
    }
}

/// The upload, read-back and existence operations the publishers and the banner builder need.
///
/// Every implementation must be idempotent on the content-addressed keys, so re-running a publish
/// or re-uploading an identical banner costs neither a duplicate object nor a class A operation.
#[async_trait]
pub trait ObjectStore: Send + Sync {
    /// Idempotently uploads `bytes` to `key` with explicit `content_type` and `cache_control`.
    async fn put_object(
        &self,
        key: &str,
        bytes: Bytes,
        content_type: &str,
        cache_control: &str,
    ) -> anyhow::Result<()>;

    /// Reads raw bytes back from `key` (used for setup read-back verification before advancing `/v/`).
    async fn get_object(&self, key: &str) -> anyhow::Result<Option<Bytes>>;

    /// Checks whether `key` already exists so content-addressed `/m/{hash}.{ext}` skips duplicate
    /// Class A PUTs.
    async fn head_object(&self, key: &str) -> anyhow::Result<bool>;

    /// Returns `{cdn_public_base_url}/{key}` when `cdn_public_base_url` is set, else `/{key}`.
    fn public_url(&self, key: &str) -> String;
}

fn public_url_for(cdn_public_base_url: &str, key: &str) -> String {
    let base = cdn_public_base_url.trim_end_matches('/');
    if base.is_empty() {
        format!("/{key}")
    } else {
        format!("{base}/{key}")
    }
}

/// The development and test store: the same object keys, written atomically under one directory.
///
/// It also serves the authenticated `GET /media/{hash}` fallback, so a banner uploaded in `dev`
/// renders inside the dashboard without any network access.
#[derive(Debug, Clone)]
pub struct LocalObjectStore {
    root: PathBuf,
    cdn_public_base_url: String,
}

impl LocalObjectStore {
    pub fn new(root: impl Into<PathBuf>, cdn_public_base_url: impl Into<String>) -> Self {
        Self {
            root: root.into(),
            cdn_public_base_url: cdn_public_base_url.into(),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn path_for(&self, key: &str) -> anyhow::Result<PathBuf> {
        validate_object_key(key)?;
        Ok(self.root.join(key))
    }
}

#[async_trait]
impl ObjectStore for LocalObjectStore {
    async fn put_object(
        &self,
        key: &str,
        bytes: Bytes,
        _content_type: &str,
        _cache_control: &str,
    ) -> anyhow::Result<()> {
        let path = self.path_for(key)?;
        sc_core::artifacts::write_atomic(&path, &bytes)
            .with_context(|| format!("write the local object {key}"))
    }

    async fn get_object(&self, key: &str) -> anyhow::Result<Option<Bytes>> {
        let path = self.path_for(key)?;
        match std::fs::read(&path) {
            Ok(bytes) => Ok(Some(Bytes::from(bytes))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).with_context(|| format!("read the local object {key}")),
        }
    }

    async fn head_object(&self, key: &str) -> anyhow::Result<bool> {
        Ok(self.path_for(key)?.is_file())
    }

    fn public_url(&self, key: &str) -> String {
        if !self.cdn_public_base_url.trim_end_matches('/').is_empty() {
            return public_url_for(&self.cdn_public_base_url, key);
        }
        // Without a CDN origin a banner is only readable through the authenticated media route,
        // which serves it by content hash rather than by object key.
        match key.strip_prefix("m/") {
            Some(file_name) => {
                let hash = file_name.split('.').next().unwrap_or(file_name);
                format!("/media/{hash}")
            }
            None => format!("/{key}"),
        }
    }
}

/// Cloudflare R2 over the S3 API, signed with [`sigv4`] and path-style `/{bucket}/{key}` URLs.
pub struct R2ObjectStore {
    config: R2Config,
    client: reqwest::Client,
}

impl fmt::Debug for R2ObjectStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("R2ObjectStore")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

fn host_of(endpoint_base: &str) -> anyhow::Result<String> {
    let without_scheme = endpoint_base
        .trim_end_matches('/')
        .strip_prefix("https://")
        .or_else(|| endpoint_base.trim_end_matches('/').strip_prefix("http://"))
        .with_context(|| format!("R2 endpoint {endpoint_base} has no http(s) scheme"))?;
    let host = without_scheme.split('/').next().unwrap_or_default();
    if host.is_empty() {
        anyhow::bail!("R2 endpoint {endpoint_base} has no host");
    }
    Ok(host.to_string())
}

fn truncate(value: &str, limit: usize) -> String {
    value.chars().take(limit).collect()
}

impl R2ObjectStore {
    pub fn new(config: R2Config) -> anyhow::Result<Self> {
        if config.bucket.trim().is_empty() {
            anyhow::bail!("{BUCKET_ENV} must name the R2 bucket");
        }
        if config.access_key_id.trim().is_empty() || config.secret_access_key.trim().is_empty() {
            anyhow::bail!("R2 credentials must be present");
        }
        let client = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .build()
            .context("build the R2 HTTP client")?;
        Ok(Self { config, client })
    }

    pub fn config(&self) -> &R2Config {
        &self.config
    }

    /// Signs and sends one object request. The `Authorization` header is never logged.
    async fn send(
        &self,
        method: reqwest::Method,
        key: &str,
        body: Option<&[u8]>,
        content_type: Option<&str>,
        cache_control: Option<&str>,
    ) -> anyhow::Result<reqwest::Response> {
        self.send_at(method, key, body, content_type, cache_control, Utc::now())
            .await
    }

    async fn send_at(
        &self,
        method: reqwest::Method,
        key: &str,
        body: Option<&[u8]>,
        content_type: Option<&str>,
        cache_control: Option<&str>,
        now: DateTime<Utc>,
    ) -> anyhow::Result<reqwest::Response> {
        validate_object_key(key)?;
        let payload = body.unwrap_or_default();
        let payload_sha256 = sigv4::sha256_hex(payload);
        let amz_date = sigv4::amz_date(now);

        let mut headers: Vec<(String, String)> = vec![
            ("x-amz-content-sha256".to_string(), payload_sha256.clone()),
            ("x-amz-date".to_string(), amz_date.clone()),
        ];
        if let Some(value) = content_type {
            headers.push(("content-type".to_string(), value.to_string()));
        }
        if let Some(value) = cache_control {
            headers.push(("cache-control".to_string(), value.to_string()));
        }

        let host = host_of(&self.config.endpoint_base)?;
        let canonical_uri = sigv4::uri_encode(&format!("/{}/{}", self.config.bucket, key), false);
        let signed = sigv4::sign(&sigv4::SignRequest {
            method: method.as_str(),
            canonical_uri: &canonical_uri,
            canonical_query: "",
            host: &host,
            headers: &headers,
            payload_sha256: &payload_sha256,
            amz_date: &amz_date,
            region: &self.config.region,
            service: R2_SERVICE,
            access_key_id: &self.config.access_key_id,
            secret_access_key: &self.config.secret_access_key,
        })?;

        let url = format!(
            "{}{canonical_uri}",
            self.config.endpoint_base.trim_end_matches('/')
        );
        let mut request = self
            .client
            .request(method, &url)
            .header(header::AUTHORIZATION, signed.authorization);
        for (name, value) in &headers {
            request = request.header(name.as_str(), value.as_str());
        }
        if body.is_some() {
            request = request.body(payload.to_vec());
        }
        request
            .send()
            .await
            .with_context(|| format!("send the R2 request for {key}"))
    }

    async fn failed(
        &self,
        operation: &str,
        key: &str,
        response: reqwest::Response,
    ) -> anyhow::Error {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        anyhow::anyhow!(
            "R2 {operation} for {key} returned HTTP {status}: {}",
            truncate(&body, 200)
        )
    }
}

#[async_trait]
impl ObjectStore for R2ObjectStore {
    async fn put_object(
        &self,
        key: &str,
        bytes: Bytes,
        content_type: &str,
        cache_control: &str,
    ) -> anyhow::Result<()> {
        let response = self
            .send(
                reqwest::Method::PUT,
                key,
                Some(&bytes),
                Some(content_type),
                Some(cache_control),
            )
            .await?;
        if !response.status().is_success() {
            return Err(self.failed("PUT", key, response).await);
        }
        Ok(())
    }

    async fn get_object(&self, key: &str) -> anyhow::Result<Option<Bytes>> {
        let response = self
            .send(reqwest::Method::GET, key, None, None, None)
            .await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(self.failed("GET", key, response).await);
        }
        Ok(Some(
            response
                .bytes()
                .await
                .with_context(|| format!("read the R2 body of {key}"))?,
        ))
    }

    async fn head_object(&self, key: &str) -> anyhow::Result<bool> {
        let response = self
            .send(reqwest::Method::HEAD, key, None, None, None)
            .await?;
        match response.status() {
            reqwest::StatusCode::NOT_FOUND => Ok(false),
            status if status.is_success() => Ok(true),
            _ => Err(self.failed("HEAD", key, response).await),
        }
    }

    fn public_url(&self, key: &str) -> String {
        public_url_for(&self.config.cdn_public_base_url, key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    const WEBP: &[u8] = b"RIFF\x00\x00\x00\x00WEBPVP8 ";

    fn test_config(endpoint_base: &str) -> R2Config {
        R2Config {
            endpoint_base: endpoint_base.to_string(),
            bucket: "merchant-cdn".to_string(),
            region: R2_REGION.to_string(),
            access_key_id: "AKIDEXAMPLE".to_string(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".to_string(),
            cdn_public_base_url: "https://cdn.merchant.example.eu".to_string(),
        }
    }

    #[test]
    fn the_secret_never_appears_in_debug_output() {
        let config = R2Config {
            secret_access_key: "r2-very-secret-value".to_string(),
            ..test_config("https://0123456789abcdef0123456789abcdef.eu.r2.cloudflarestorage.com")
        };
        let rendered = format!("{config:?}");
        assert!(rendered.contains(REDACTED));
        assert!(!rendered.contains("r2-very-secret-value"));
        assert!(!rendered.contains(SECRET_ACCESS_KEY_ENV));

        let store = R2ObjectStore::new(config).expect("store");
        let rendered = format!("{store:?}");
        assert!(rendered.contains(REDACTED));
        assert!(!rendered.contains("r2-very-secret-value"));
        assert!(!rendered.contains("authorization"));
    }

    #[test]
    fn the_eu_jurisdiction_gets_the_eu_endpoint() {
        assert_eq!(
            endpoint_base("abc", "eu"),
            "https://abc.eu.r2.cloudflarestorage.com"
        );
        assert_eq!(
            endpoint_base("abc", "EU"),
            "https://abc.eu.r2.cloudflarestorage.com"
        );
        assert_eq!(
            endpoint_base("abc", "default"),
            "https://abc.r2.cloudflarestorage.com"
        );
    }

    #[test]
    fn public_urls_are_absolute_https_behind_a_configured_cdn() {
        let config = test_config("https://0123456789abcdef.eu.r2.cloudflarestorage.com");
        let store = R2ObjectStore::new(config).expect("store");
        assert_eq!(
            store.public_url("m/abc.webp"),
            "https://cdn.merchant.example.eu/m/abc.webp"
        );

        let local = LocalObjectStore::new("/tmp/cdn", "https://cdn.merchant.example.eu/");
        assert_eq!(
            local.public_url("m/abc.webp"),
            "https://cdn.merchant.example.eu/m/abc.webp"
        );

        let offline = LocalObjectStore::new("/tmp/cdn", "");
        assert_eq!(offline.public_url("m/abc.webp"), "/media/abc");
        assert_eq!(offline.public_url("s/7.json"), "/s/7.json");
    }

    #[test]
    fn object_keys_cannot_escape_their_prefix() {
        for accepted in [
            "m/0123456789abcdef0123456789abcdef.webp",
            "s/7.json",
            "v/7.json",
        ] {
            assert!(validate_object_key(accepted).is_ok(), "{accepted}");
        }
        for rejected in [
            "",
            "/s/7.json",
            "m/../../etc/passwd",
            "m/",
            "m//x.webp",
            "m/x.png/",
            "m/a b.png",
            "m/a\\b.png",
        ] {
            assert!(validate_object_key(rejected).is_err(), "{rejected}");
        }
    }

    #[test]
    fn keys_match_the_published_contract() {
        assert_eq!(
            banner_object_key("0123456789abcdef0123456789abcdef", "webp"),
            "m/0123456789abcdef0123456789abcdef.webp"
        );
        assert_eq!(setup_object_key(7), "s/7.json");
        assert_eq!(version_object_key(7), "v/7.json");
        assert_eq!(
            CACHE_CONTROL_IMMUTABLE,
            "public, max-age=31536000, immutable"
        );
        assert_eq!(
            CACHE_CONTROL_SETUP,
            "public, max-age=300, s-maxage=3600, stale-while-revalidate=86400"
        );
        assert_eq!(CACHE_CONTROL_VERSION, "public, max-age=30, s-maxage=60");
        assert_eq!(CONTENT_TYPE_JSON, "application/json; charset=utf-8");
    }

    #[tokio::test]
    async fn the_local_store_round_trips_and_skips_duplicate_puts() {
        let root = std::env::temp_dir().join(format!("sc-storage-{}", uuid_like()));
        let store = LocalObjectStore::new(&root, "");
        assert!(!store.head_object("m/abc.webp").await.expect("head"));
        store
            .put_object(
                "m/abc.webp",
                Bytes::copy_from_slice(WEBP),
                "image/webp",
                CACHE_CONTROL_IMMUTABLE,
            )
            .await
            .expect("put");
        assert!(store.head_object("m/abc.webp").await.expect("head"));
        let round_tripped = store
            .get_object("m/abc.webp")
            .await
            .expect("get")
            .expect("present");
        assert_eq!(round_tripped.as_ref(), WEBP);
        assert!(store
            .get_object("m/missing.webp")
            .await
            .expect("get")
            .is_none());
        assert_eq!(
            store
                .get_object("m/../../etc/passwd")
                .await
                .expect_err("traversal must fail")
                .to_string(),
            "object key m/../../etc/passwd has an invalid path segment"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[derive(Debug, Clone)]
    struct Captured {
        method: String,
        path: String,
        headers: Vec<(String, String)>,
    }

    /// A loopback HTTP/1.1 server that answers with a fixed script and records every request.
    fn spawn_mock(script: Vec<(u16, Vec<u8>)>) -> (String, Arc<Mutex<Vec<Captured>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let captured = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&captured);
        std::thread::spawn(move || {
            for (status, body) in script {
                let Ok((stream, _)) = listener.accept() else {
                    return;
                };
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).is_err() {
                    return;
                }
                let mut parts = request_line.split_whitespace();
                let method = parts.next().unwrap_or_default().to_string();
                let path = parts.next().unwrap_or_default().to_string();
                let mut headers = Vec::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() {
                        return;
                    }
                    let line = line.trim_end().to_string();
                    if line.is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
                    }
                }
                let length = headers
                    .iter()
                    .find(|(name, _)| name == "content-length")
                    .and_then(|(_, value)| value.parse::<usize>().ok());
                if let Some(length) = length {
                    let mut body = vec![0u8; length];
                    if reader.read_exact(&mut body).is_err() {
                        return;
                    }
                }
                if let Ok(mut recorded) = recorded.lock() {
                    recorded.push(Captured {
                        method,
                        path,
                        headers,
                    });
                }
                let mut stream = stream;
                let reason = if status == 404 { "Not Found" } else { "OK" };
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                if stream.write_all(response.as_bytes()).is_err() {
                    return;
                }
                if stream.write_all(&body).is_err() {
                    return;
                }
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}"), captured)
    }

    #[tokio::test]
    async fn head_object_maps_404_and_200_to_false_and_true() {
        let (endpoint, captured) = spawn_mock(vec![(404, Vec::new()), (200, Vec::new())]);
        let store = R2ObjectStore::new(test_config(&endpoint)).expect("store");
        assert!(!store.head_object("m/abc.webp").await.expect("head miss"));
        assert!(store.head_object("m/abc.webp").await.expect("head hit"));

        let requests = captured.lock().expect("captured").clone();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, "HEAD");
        assert_eq!(requests[0].path, "/merchant-cdn/m/abc.webp");
        let names: Vec<&str> = requests[0]
            .headers
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        assert!(names.contains(&"authorization"));
        assert!(names.contains(&"x-amz-content-sha256"));
        assert!(names.contains(&"x-amz-date"));
        let authorization = requests[0]
            .headers
            .iter()
            .find(|(name, _)| name == "authorization")
            .map(|(_, value)| value.clone())
            .expect("authorization header");
        assert!(authorization.starts_with("AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/2026"));
        assert!(authorization.contains(", SignedHeaders="));
    }

    #[tokio::test]
    async fn put_object_sends_the_immutable_cache_control_and_content_type() {
        let (endpoint, captured) = spawn_mock(vec![(200, Vec::new())]);
        let store = R2ObjectStore::new(test_config(&endpoint)).expect("store");
        store
            .put_object(
                "m/abc.webp",
                Bytes::copy_from_slice(WEBP),
                "image/webp",
                CACHE_CONTROL_IMMUTABLE,
            )
            .await
            .expect("put");

        let requests = captured.lock().expect("captured").clone();
        assert_eq!(requests[0].method, "PUT");
        let header = |name: &str| {
            requests[0]
                .headers
                .iter()
                .find(|(candidate, _)| candidate == name)
                .map(|(_, value)| value.clone())
        };
        assert_eq!(header("content-type").as_deref(), Some("image/webp"));
        assert_eq!(
            header("cache-control").as_deref(),
            Some("public, max-age=31536000, immutable")
        );
        assert_eq!(
            header("x-amz-content-sha256").as_deref(),
            Some(sigv4::sha256_hex(WEBP).as_str())
        );
    }

    #[tokio::test]
    async fn get_object_round_trips_exact_bytes_and_maps_404_to_none() {
        let (endpoint, _captured) = spawn_mock(vec![(200, WEBP.to_vec()), (404, Vec::new())]);
        let store = R2ObjectStore::new(test_config(&endpoint)).expect("store");
        let bytes = store
            .get_object("m/abc.webp")
            .await
            .expect("get")
            .expect("present");
        assert_eq!(bytes.as_ref(), WEBP);
        assert!(store
            .get_object("m/missing.webp")
            .await
            .expect("get")
            .is_none());
    }

    #[tokio::test]
    async fn a_rejected_put_reports_the_status_without_leaking_the_secret() {
        let body = b"<Error><Code>SignatureDoesNotMatch</Code></Error>".to_vec();
        let (endpoint, _captured) = spawn_mock(vec![(403, body)]);
        let store = R2ObjectStore::new(test_config(&endpoint)).expect("store");
        let error = store
            .put_object(
                "m/abc.webp",
                Bytes::copy_from_slice(WEBP),
                "image/webp",
                CACHE_CONTROL_IMMUTABLE,
            )
            .await
            .expect_err("must fail");
        let message = error.to_string();
        assert!(message.contains("403"));
        assert!(!message.contains("wJalrXUtnFEMI"));
    }

    /// A process-unique suffix without pulling `uuid` into this crate.
    fn uuid_like() -> String {
        format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|value| value.as_nanos())
                .unwrap_or_default()
        )
    }
}
