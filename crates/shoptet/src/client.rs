//! Typed Shoptet REST client: explicit timeouts, per-token concurrency, `X-RateLimit-*` awareness
//! and bounded retries.
//!
//! Three invariants shape this module. First, no request may hang: both the connect and the request
//! timeouts are always set, because a stalled Shoptet call would otherwise pin a dashboard request
//! or a worker task forever. Second, a token never reaches a log line, a span, or an error string —
//! [`OAuthToken`] redacts itself and the credential headers are built by `reqwest`, never formatted
//! into a message. Third, `api.myshoptet.com` authenticates with the short-lived
//! `Shoptet-Access-Token` header only: `Authorization: Bearer` belongs to the shop's OAuth server.

use anyhow::Context;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use reqwest::header::{HeaderMap, ACCEPT, AUTHORIZATION, CONTENT_TYPE, RETRY_AFTER};
use reqwest::{Method, StatusCode};
use sc_core::ad_rules::validate_safe_href;
use serde::{Deserialize, Serialize};
use sha2::Digest;
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};

pub const SHOPTET_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
pub const SHOPTET_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
pub const SHOPTET_MAX_RETRIES: u32 = 3;

pub const RETRY_AFTER_CAP: Duration = Duration::from_secs(30);
pub const RATE_LIMIT_HEADER: &str = "x-ratelimit-remaining";
pub const RATE_LIMIT_WARN_REMAINING: i64 = 5;

pub const DEFAULT_API_BASE_URL: &str = "https://api.myshoptet.com";
pub const DEFAULT_OAUTH_BASE_URL: &str = "https://my.shoptet.com";
pub const DEFAULT_TOKEN_TTL_SECONDS: i64 = 3600;
/// The add-on token exchange (`/action/OAuthServer/getAccessToken`) mints this short-lived token.
pub const API_ACCESS_TOKEN_TTL_SECONDS: i64 = 1800;
/// Tokens are refreshed a minute early so a long request never carries an expiring credential.
pub const EXPIRY_SAFETY_SECONDS: i64 = 60;

pub const AUTHORIZE_PATH: &str = "/api/oauth/authorize";
pub const TOKEN_PATH: &str = "/api/oauth/token";
/// The only endpoint that takes `Authorization: Bearer <addon token>`; it answers with the
/// 30-minute `api_access_token` every other call carries in [`API_TOKEN_HEADER`].
pub const ADDON_ACCESS_TOKEN_PATH: &str = "/action/OAuthServer/getAccessToken";
pub const SHOP_INFO_PATH: &str = "/api/eshop";
pub const PRODUCTS_PATH: &str = "/api/products";
pub const PRODUCTS_SNAPSHOT_PATH: &str = "/api/products/snapshot";
pub const JOBS_PATH: &str = "/api/jobs";
pub const WEBHOOKS_PATH: &str = "/api/webhooks";
pub const RENEW_SIGNATURE_KEY_PATH: &str = "/api/webhooks/renew-signature-key";
pub const ORDERS_PATH: &str = "/api/orders";
pub const TEMPLATE_INCLUDE_PATH: &str = "/api/template-include";

/// `api.myshoptet.com` authenticates with the 30-minute access token in this header, never with a
/// Bearer credential.
pub const API_TOKEN_HEADER: &str = "Shoptet-Access-Token";
/// Shoptet's nginx allows three concurrent requests per token and answers the fourth with `429`.
pub const MAX_CONCURRENT_PER_TOKEN: usize = 3;
/// `include` values for the async product snapshot the JSONL sync streams.
pub const PRODUCTS_SNAPSHOT_INCLUDE: &str = "images,perStockAmounts,flags";

const FORM_CONTENT_TYPE: &str = "application/x-www-form-urlencoded";

/// Opt-in switch that lets scripted loopback servers stand in for Shoptet in tests. The API
/// refuses it when `APP_ENV=production`.
pub const LOOPBACK_ENV: &str = "SHOPTET_ALLOW_LOOPBACK";

#[derive(Clone)]
pub struct ShoptetClientConfig {
    pub api_base_url: String,
    pub oauth_base_url: String,
    pub client_id: String,
    pub client_secret: String,
    pub redirect_uri: String,
}

/// The client secret never reaches a log line: a derived `Debug` would print it whenever the config
/// is interpolated into a span or an error context, so it is redacted explicitly.
impl fmt::Debug for ShoptetClientConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ShoptetClientConfig")
            .field("api_base_url", &self.api_base_url)
            .field("oauth_base_url", &self.oauth_base_url)
            .field("client_id", &self.client_id)
            .field("client_secret", &"[REDACTED]")
            .field("redirect_uri", &self.redirect_uri)
            .finish()
    }
}

impl Default for ShoptetClientConfig {
    fn default() -> Self {
        Self {
            api_base_url: DEFAULT_API_BASE_URL.to_string(),
            oauth_base_url: DEFAULT_OAUTH_BASE_URL.to_string(),
            client_id: String::new(),
            client_secret: String::new(),
            redirect_uri: String::new(),
        }
    }
}

impl ShoptetClientConfig {
    /// Reads the five documented `SHOPTET_*` variables; the two base URLs have published
    /// defaults, while the credentials have none and fail loudly instead of silently degrading.
    pub fn from_env() -> anyhow::Result<Self> {
        let read = |name: &str| -> anyhow::Result<String> {
            std::env::var(name)
                .map(|value| value.trim().to_string())
                .with_context(|| format!("{name} must be set"))
        };
        Ok(Self {
            api_base_url: std::env::var("SHOPTET_API_BASE_URL")
                .unwrap_or_else(|_| DEFAULT_API_BASE_URL.to_string()),
            oauth_base_url: std::env::var("SHOPTET_OAUTH_BASE_URL")
                .unwrap_or_else(|_| DEFAULT_OAUTH_BASE_URL.to_string()),
            client_id: read("SHOPTET_CLIENT_ID")?,
            client_secret: read("SHOPTET_CLIENT_SECRET")?,
            redirect_uri: read("SHOPTET_REDIRECT_URI")?,
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShopInfo {
    pub eshop_id: String,
    pub domain: String,
    #[serde(default)]
    pub template: Option<String>,
    pub currency: String,
    pub time_zone: String,
    #[serde(default)]
    pub languages: Vec<String>,
}

/// An access token. `Debug` never prints the secret, so an accidental `?token` in a log macro or a
/// `#[derive(Debug)]` parent cannot leak a merchant credential.
#[derive(Clone, PartialEq, Eq)]
pub struct OAuthToken {
    pub access_token: String,
    /// Present only when Shoptet issued a refresh token; it is as sensitive as the access token.
    pub refresh_token: Option<String>,
    pub expires_at: DateTime<Utc>,
}

impl fmt::Debug for OAuthToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OAuthToken")
            .field("access_token", &"[REDACTED]")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

impl OAuthToken {
    pub fn expires_in(&self, now: DateTime<Utc>) -> ChronoDuration {
        self.expires_at - now
    }

    pub fn is_expired_at(&self, now: DateTime<Utc>) -> bool {
        self.expires_at <= now
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ShoptetError {
    #[error("shoptet returned status {status}")]
    Upstream { status: u16 },
    #[error("shoptet rate limit was not lifted after {attempts} attempts")]
    RateLimited { attempts: u32 },
    #[error("shoptet request failed: {0}")]
    Transport(String),
    #[error("shoptet returned a malformed payload: {0}")]
    Decode(String),
    #[error("refusing to call an unsafe shoptet URL")]
    UnsafeUrl,
    #[error("the Shoptet add-on credential is missing, expired or revoked; reconnect the add-on")]
    ReconnectRequired,
}

/// `true` when the API answered `401 Unauthorized`: the cached short-lived token was rejected
/// and the caller may renew it once.
pub fn is_unauthorized(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<ShoptetError>(),
        Some(ShoptetError::Upstream { status: 401 })
    )
}

/// `true` when the install has no usable durable credential left and the merchant must reconnect
/// the add-on explicitly.
pub fn is_reconnect_required(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<ShoptetError>(),
        Some(ShoptetError::ReconnectRequired)
    )
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<i64>,
}

/// `POST /api/webhooks` carries one row per event, in registration order.
#[derive(Debug, Clone, Serialize)]
pub struct WebhookRegistrationItem<'a> {
    pub event: &'a str,
    pub url: &'a str,
    #[serde(rename = "sendPayload", skip_serializing_if = "Option::is_none")]
    pub send_payload: Option<&'a str>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WebhookRegistrationBatch<'a> {
    pub data: Vec<WebhookRegistrationItem<'a>>,
}

impl<'a> WebhookRegistrationBatch<'a> {
    /// Builds the `{"data": [...]}` body from the installer's spec table.
    pub fn from_specs(specs: &'a [crate::oauth::WebhookSpec], url: &'a str) -> Self {
        Self {
            data: specs
                .iter()
                .map(|spec| WebhookRegistrationItem {
                    event: spec.event,
                    url,
                    send_payload: spec.send_payload,
                })
                .collect(),
        }
    }
}

/// One `/api/template-include` location. Shoptet injects `html` verbatim into the shop's pages, so
/// the caller (never a merchant) renders it and this type only carries the validated result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemplateSnippet {
    pub location: String,
    pub html: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TemplateIncludeRequest {
    pub data: TemplateIncludeData,
}

#[derive(Debug, Clone, Serialize)]
pub struct TemplateIncludeData {
    pub snippets: Vec<TemplateSnippet>,
}

impl TemplateIncludeRequest {
    /// Refuses a body Shoptet would truncate: every location is capped at 8,192 characters, and only
    /// the three documented locations exist.
    pub fn validate(&self) -> anyhow::Result<()> {
        if self.data.snippets.is_empty() {
            anyhow::bail!("a template-include push needs at least one snippet");
        }
        for snippet in &self.data.snippets {
            if !crate::template_include::is_known_location(&snippet.location) {
                anyhow::bail!(
                    "{:?} is not a Shoptet template-include location",
                    snippet.location
                );
            }
            if snippet.html.chars().count() > crate::template_include::MAX_LOCATION_CHARS {
                anyhow::bail!(
                    "the {} snippet is {} characters, above the {}-character limit",
                    snippet.location,
                    snippet.html.chars().count(),
                    crate::template_include::MAX_LOCATION_CHARS
                );
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
struct OutgoingRequest {
    method: Method,
    url: String,
    /// `Authorization: Bearer` — only ever the shop's OAuth server (`getAccessToken`).
    bearer: Option<String>,
    /// `Shoptet-Access-Token` — every `api.myshoptet.com` call.
    access_token: Option<String>,
    json: Option<serde_json::Value>,
    form: Option<String>,
}

impl OutgoingRequest {
    fn api_get(url: String, api_token: &str) -> Self {
        Self {
            method: Method::GET,
            url,
            bearer: None,
            access_token: Some(api_token.to_string()),
            json: None,
            form: None,
        }
    }

    fn api_post(url: String, api_token: &str, json: serde_json::Value) -> Self {
        Self {
            json: Some(json),
            ..Self::api_get(url, api_token)
        }
        .with_method(Method::POST)
    }

    fn api_delete(url: String, api_token: &str) -> Self {
        Self::api_get(url, api_token).with_method(Method::DELETE)
    }

    fn with_method(mut self, method: Method) -> Self {
        self.method = method;
        self
    }
}

/// One semaphore per API token for the whole process, keyed by the SHA-256 of the token so the
/// map never holds a plaintext credential as a key. API routes construct fresh clients per
/// request, so the bound lives outside any single client: every call site — metadata, signature-key
/// renewal, webhook registration, snapshot jobs, order fallback and publishing — shares the same
/// three slots per token, which is what Shoptet's nginx enforces.
static TOKEN_SLOTS: LazyLock<Mutex<HashMap<String, Arc<Semaphore>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The semaphore that bounds concurrent `api.myshoptet.com` calls for one token.
async fn token_semaphore(api_token: &str) -> Arc<Semaphore> {
    let key = sc_core::hmac::to_hex(&sha2::Sha256::digest(api_token.as_bytes()));
    let mut slots = TOKEN_SLOTS.lock().await;
    slots
        .entry(key)
        .or_insert_with(|| Arc::new(Semaphore::new(MAX_CONCURRENT_PER_TOKEN)))
        .clone()
}

/// Acquires one of the three concurrent slots Shoptet allows per API token. Publishing uses the
/// same permit as the REST client, so no call site can exceed the per-token bound.
pub async fn acquire_token_slot(api_token: &str) -> anyhow::Result<OwnedSemaphorePermit> {
    token_semaphore(api_token)
        .await
        .acquire_owned()
        .await
        .context("the Shoptet token semaphore was closed")
}

pub struct ShoptetClient {
    http: reqwest::Client,
    config: ShoptetClientConfig,
    connect_timeout: Duration,
    request_timeout: Duration,
    /// `false` only for the `#[cfg(test)]` loopback constructor; production clients always
    /// validate every URL they are handed.
    validate_urls: bool,
}

#[tracing::instrument(name = "shoptet.send", skip_all, fields(url = %request.url, method = %request.method))]
async fn send(
    client: &ShoptetClient,
    request: OutgoingRequest,
) -> anyhow::Result<reqwest::Response> {
    let max_attempts = SHOPTET_MAX_RETRIES + 1;
    let mut last_error: Option<ShoptetError> = None;

    for attempt in 0..max_attempts {
        // Shoptet's nginx counts connections per token and answers the fourth with `429`. The permit
        // is released at the end of the attempt, so a backoff sleep never parks a slot.
        let _permit: Option<OwnedSemaphorePermit> = match request.access_token.as_deref() {
            Some(token) => Some(acquire_token_slot(token).await?),
            None => None,
        };

        let mut builder = client
            .http
            .request(request.method.clone(), &request.url)
            .timeout(client.request_timeout)
            .header(ACCEPT, "application/json");
        if let Some(token) = request.bearer.as_deref() {
            builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
        }
        if let Some(token) = request.access_token.as_deref() {
            builder = builder.header(API_TOKEN_HEADER, token);
        }
        if let Some(json) = request.json.as_ref() {
            builder = builder.json(json);
        }
        if let Some(form) = request.form.as_ref() {
            builder = builder
                .header(CONTENT_TYPE, FORM_CONTENT_TYPE)
                .body(form.clone());
        }

        let response = match builder.send().await {
            Ok(response) => response,
            Err(error) => {
                last_error = Some(ShoptetError::Transport(error.to_string()));
                if attempt + 1 < max_attempts {
                    tracing::debug!(attempt, "retrying a failed shoptet request");
                    tokio::time::sleep(backoff_delay(attempt)).await;
                    continue;
                }
                break;
            }
        };

        observe_rate_limit(&request.url, response.headers());
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }

        let retry_after = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);

        if is_retryable_status(status) {
            last_error = Some(match status {
                StatusCode::TOO_MANY_REQUESTS => ShoptetError::RateLimited {
                    attempts: attempt + 1,
                },
                StatusCode::LOCKED => ShoptetError::RateLimited {
                    attempts: attempt + 1,
                },
                _ => ShoptetError::Upstream {
                    status: status.as_u16(),
                },
            });
            if attempt + 1 < max_attempts {
                let delay = retry_delay(attempt, retry_after.as_deref());
                tracing::warn!(
                    status = status.as_u16(),
                    delay_ms = delay.as_millis() as u64,
                    "shoptet asked us to back off"
                );
                tokio::time::sleep(delay).await;
                continue;
            }
            break;
        }

        return Err(ShoptetError::Upstream {
            status: status.as_u16(),
        }
        .into());
    }

    Err(match last_error {
        Some(error) => error.into(),
        None => ShoptetError::Transport("no shoptet attempt was made".to_string()).into(),
    })
}

/// `429` is the documented rate limit, `423 Locked` what Shoptet answers while a parallel write on
/// the same entity is still committing, and `503` a transient upstream restart.
pub fn is_retryable_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::TOO_MANY_REQUESTS | StatusCode::LOCKED | StatusCode::SERVICE_UNAVAILABLE
    )
}

/// Unwraps nested envelopes: `/data/order` when both keys exist, `/data` when only that does, and
/// the value itself for the flat shape the scripted mocks answer.
fn unwrap_envelope(mut value: serde_json::Value, keys: &[&str]) -> serde_json::Value {
    for key in keys {
        match value.get(*key) {
            Some(inner) => value = inner.clone(),
            None => break,
        }
    }
    value
}

fn observe_rate_limit(url: &str, headers: &HeaderMap) {
    let remaining = headers
        .get(RATE_LIMIT_HEADER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<i64>().ok());
    if let Some(remaining) = remaining {
        if remaining < RATE_LIMIT_WARN_REMAINING {
            tracing::warn!(
                url,
                remaining,
                "shoptet rate limit is nearly exhausted; throttling catalog work"
            );
        }
    }
}

/// `250ms`, `500ms`, `1000ms`, then `1000ms` for any further attempt.
pub fn backoff_delay(attempt: u32) -> Duration {
    let millis = 250u64.saturating_mul(1u64 << attempt.min(3));
    Duration::from_millis(millis.min(1000))
}

/// `Retry-After` delta-seconds wins over exponential backoff but is capped at 30s, so a hostile or
/// broken header cannot park a dashboard request for hours.
pub fn retry_delay(attempt: u32, retry_after: Option<&str>) -> Duration {
    match retry_after.and_then(parse_retry_after_seconds) {
        Some(seconds) => Duration::from_secs(seconds).min(RETRY_AFTER_CAP),
        None => backoff_delay(attempt),
    }
}

fn parse_retry_after_seconds(raw: &str) -> Option<u64> {
    raw.trim().parse::<u64>().ok()
}

/// Percent-encodes one query value; only RFC 3986 unreserved characters survive untouched.
pub fn encode_query_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

pub fn loopback_enabled() -> bool {
    match std::env::var(LOOPBACK_ENV) {
        Ok(value) => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Err(_) => false,
    }
}

/// `true` only for `http://127.0.0.1[:port]` and `http://localhost[:port]` with no userinfo.
pub fn is_loopback_http(url: &str) -> bool {
    let Some(rest) = url.trim().strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.contains('@') {
        return false;
    }
    let host = match authority.rsplit_once(':') {
        Some((host, port)) => {
            if port.is_empty() || port.parse::<u16>().is_err() {
                return false;
            }
            host
        }
        None => authority,
    };
    matches!(host, "127.0.0.1" | "localhost")
}

fn require_secure_base_url(name: &str, url: &str) -> anyhow::Result<()> {
    let trimmed = url.trim().trim_end_matches('/');
    validate_safe_href(trimmed).map_err(|_| ShoptetError::UnsafeUrl)?;
    if !trimmed.starts_with("https://") {
        anyhow::bail!("{name} must be an https URL");
    }
    Ok(())
}

/// The partner-verified OAuth server URL of one shop (`https://<eshop>`), derived from a bare
/// host name. This is the only origin that ever receives the durable add-on token as a Bearer
/// credential.
///
/// The domain is a bare host name on purpose: accepting a full URL here would let a merchant point
/// the add-on exchange at our own API host and mint tokens against it.
pub fn oauth_server_url_for_domain(eshop_domain: &str) -> anyhow::Result<String> {
    let domain = eshop_domain.trim().trim_end_matches('/');
    if domain.is_empty() || domain.contains('/') || domain.contains('@') || domain.contains(' ') {
        anyhow::bail!("a Shoptet shop domain must be a bare host name");
    }
    require_oauth_server_url(&format!("https://{domain}"))
}

/// Validates a stored OAuth server URL: a bare `https` origin with no userinfo and no path. The
/// add-on exchange path is appended by the client, never supplied whole, so a poisoned install
/// row cannot redirect the durable Bearer credential to another host or endpoint.
pub fn require_oauth_server_url(url: &str) -> anyhow::Result<String> {
    let trimmed = url.trim().trim_end_matches('/');
    require_secure_or_loopback("the Shoptet OAuth server", trimmed)?;
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| {
            if loopback_enabled() && is_loopback_http(trimmed) {
                trimmed.strip_prefix("http://")
            } else {
                None
            }
        })
        .unwrap_or_default();
    if rest.is_empty() || rest.contains('@') || rest.contains('/') {
        anyhow::bail!("the Shoptet OAuth server URL must be a bare https origin");
    }
    Ok(trimmed.to_string())
}

/// The lowercased `host:port` authority of an absolute URL.
fn authority_of(url: &str) -> Option<String> {
    let rest = url.trim().split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    (!authority.is_empty()).then(|| authority.to_ascii_lowercase())
}

/// `true` when both URLs point at the same authority. The durable add-on token must never be
/// sent to the API host, even through a misconfigured install row.
fn same_authority(a: &str, b: &str) -> bool {
    match (authority_of(a), authority_of(b)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// The absolute URL of a shop's own OAuth server, the one endpoint that takes a Bearer token.
pub fn addon_access_token_url(eshop_domain: &str) -> anyhow::Result<String> {
    Ok(format!(
        "{}{ADDON_ACCESS_TOKEN_PATH}",
        oauth_server_url_for_domain(eshop_domain)?
    ))
}

/// Accepts an `https` URL, or a loopback `http` URL when [`loopback_enabled`] is set so the
/// integration tests can point at a scripted server.
pub fn require_secure_or_loopback(name: &str, url: &str) -> anyhow::Result<()> {
    if loopback_enabled() && is_loopback_http(url) {
        return Ok(());
    }
    require_secure_base_url(name, url)
}

impl ShoptetClient {
    pub fn new(config: ShoptetClientConfig) -> anyhow::Result<Self> {
        Self::build(
            config,
            true,
            SHOPTET_CONNECT_TIMEOUT,
            SHOPTET_REQUEST_TIMEOUT,
        )
    }

    /// Loopback test constructor: `sc_core::ad_rules::validate_safe_href` intentionally rejects
    /// `http://`, so the scripted test servers can only be reached from `#[cfg(test)]` builds.
    #[cfg(test)]
    pub(crate) fn for_loopback(
        config: ShoptetClientConfig,
        connect_timeout: Duration,
        request_timeout: Duration,
    ) -> anyhow::Result<Self> {
        Self::build(config, false, connect_timeout, request_timeout)
    }

    fn build(
        config: ShoptetClientConfig,
        validate_urls: bool,
        connect_timeout: Duration,
        request_timeout: Duration,
    ) -> anyhow::Result<Self> {
        if validate_urls {
            require_secure_or_loopback("SHOPTET_API_BASE_URL", &config.api_base_url)?;
            require_secure_or_loopback("SHOPTET_OAUTH_BASE_URL", &config.oauth_base_url)?;
            require_secure_or_loopback("SHOPTET_REDIRECT_URI", &config.redirect_uri)?;
        }
        if config.client_id.trim().is_empty() {
            anyhow::bail!("SHOPTET_CLIENT_ID must not be empty");
        }
        if config.client_secret.trim().is_empty() {
            anyhow::bail!("SHOPTET_CLIENT_SECRET must not be empty");
        }

        let http = reqwest::Client::builder()
            .connect_timeout(connect_timeout)
            .timeout(request_timeout)
            .build()
            .context("build the Shoptet REST HTTP client")?;

        Ok(Self {
            http,
            config,
            connect_timeout,
            request_timeout,
            validate_urls,
        })
    }

    pub fn config(&self) -> &ShoptetClientConfig {
        &self.config
    }

    pub fn connect_timeout(&self) -> Duration {
        self.connect_timeout
    }

    pub fn request_timeout(&self) -> Duration {
        self.request_timeout
    }

    /// How many concurrent calls the process currently allows for `api_token`; the review
    /// checklist asserts the documented Shoptet nginx limit of three.
    #[cfg(test)]
    async fn available_slots(&self, api_token: &str) -> usize {
        token_semaphore(api_token).await.available_permits()
    }

    fn api_url(&self, path: &str) -> String {
        format!("{}{path}", self.config.api_base_url.trim_end_matches('/'))
    }

    fn oauth_url(&self, path: &str) -> String {
        format!("{}{path}", self.config.oauth_base_url.trim_end_matches('/'))
    }

    /// Builds the consent URL. The `state` value is opaque to Shoptet and is verified against a
    /// `HttpOnly` cookie before the code is ever exchanged.
    pub fn authorize_url(&self, state_token: &str) -> anyhow::Result<String> {
        if state_token.trim().is_empty() {
            anyhow::bail!("an OAuth state token is required");
        }
        Ok(format!(
            "{}?client_id={}&redirect_uri={}&response_type=code&state={}",
            self.oauth_url(AUTHORIZE_PATH),
            encode_query_value(self.config.client_id.trim()),
            encode_query_value(self.config.redirect_uri.trim()),
            encode_query_value(state_token)
        ))
    }

    pub async fn exchange_code(&self, code: &str) -> anyhow::Result<OAuthToken> {
        let code = code.trim();
        if code.is_empty() {
            anyhow::bail!("an OAuth authorisation code is required");
        }
        let form = format!(
            "grant_type=authorization_code&code={}&client_id={}&client_secret={}&redirect_uri={}",
            encode_query_value(code),
            encode_query_value(self.config.client_id.trim()),
            encode_query_value(self.config.client_secret.trim()),
            encode_query_value(self.config.redirect_uri.trim())
        );
        self.token_request(form).await
    }

    /// Mints the 30-minute `api_access_token` from a shop's OAuth server.
    ///
    /// This is the one place `Authorization: Bearer` is correct: the add-on token belongs to the
    /// shop's own `/action/OAuthServer/getAccessToken`, which then hands back the header value every
    /// `api.myshoptet.com` call carries.
    pub async fn exchange_addon_token(
        &self,
        eshop_domain: &str,
        addon_token: &str,
    ) -> anyhow::Result<OAuthToken> {
        let base = oauth_server_url_for_domain(eshop_domain)?;
        self.exchange_addon_token_at(&base, addon_token).await
    }

    /// Mints the 30-minute `api_access_token` at a stored OAuth server URL.
    ///
    /// The durable add-on token goes to this origin and no other: the URL must be a bare `https`
    /// origin (loopback `http` only for the scripted test client) and must never resolve to the
    /// configured API host, so a poisoned install row cannot leak the durable credential to
    /// `api.myshoptet.com`.
    pub async fn exchange_addon_token_at(
        &self,
        oauth_server_url: &str,
        addon_token: &str,
    ) -> anyhow::Result<OAuthToken> {
        let addon_token = addon_token.trim();
        if addon_token.is_empty() {
            anyhow::bail!("an add-on token is required");
        }
        let base = oauth_server_url.trim().trim_end_matches('/');
        if self.validate_urls || !is_loopback_http(base) {
            require_oauth_server_url(base)?;
        }
        let url = format!("{base}{ADDON_ACCESS_TOKEN_PATH}");
        if same_authority(&url, &self.config.api_base_url) {
            return Err(ShoptetError::UnsafeUrl.into());
        }
        let request = OutgoingRequest {
            method: Method::GET,
            url,
            bearer: Some(addon_token.to_string()),
            access_token: None,
            json: None,
            form: None,
        };
        let response = send(self, request).await?;
        let body: TokenResponse = response
            .json()
            .await
            .map_err(|error| ShoptetError::Decode(error.to_string()))?;
        if body.access_token.trim().is_empty() {
            return Err(ShoptetError::Decode("the token payload was empty".to_string()).into());
        }
        let ttl = body
            .expires_in
            .unwrap_or(API_ACCESS_TOKEN_TTL_SECONDS)
            .clamp(60, 86_400);
        Ok(OAuthToken {
            access_token: body.access_token,
            refresh_token: None,
            expires_at: Utc::now()
                + ChronoDuration::seconds(ttl - EXPIRY_SAFETY_SECONDS.min(ttl / 2)),
        })
    }

    /// Shared `POST` to the token endpoint; `Debug` is redacted on the way out, but a malformed
    /// payload is reported without echoing the body that carried the secret.
    pub(crate) async fn token_request(&self, form: String) -> anyhow::Result<OAuthToken> {
        let request = OutgoingRequest {
            method: Method::POST,
            url: self.oauth_url(TOKEN_PATH),
            bearer: None,
            access_token: None,
            json: None,
            form: Some(form),
        };
        let response = send(self, request).await?;
        let body: TokenResponse = response
            .json()
            .await
            .map_err(|error| ShoptetError::Decode(error.to_string()))?;
        if body.access_token.trim().is_empty() {
            return Err(ShoptetError::Decode("the token payload was empty".to_string()).into());
        }
        let ttl = body
            .expires_in
            .unwrap_or(DEFAULT_TOKEN_TTL_SECONDS)
            .clamp(60, 86_400);
        Ok(OAuthToken {
            access_token: body.access_token,
            refresh_token: body.refresh_token.filter(|token| !token.trim().is_empty()),
            expires_at: Utc::now()
                + ChronoDuration::seconds(ttl - EXPIRY_SAFETY_SECONDS.min(ttl / 2)),
        })
    }

    /// Reads the shop profile, unwrapping Shoptet's `{"data": {...}}` envelope when it is present.
    ///
    /// The live API wraps the object while the scripted test mocks answer flat, so decoding to
    /// `Value` first keeps both shapes working instead of failing on the production envelope.
    pub async fn fetch_shop_info(&self, access_token: &str) -> anyhow::Result<ShopInfo> {
        let response = send(
            self,
            OutgoingRequest::api_get(self.api_url(SHOP_INFO_PATH), access_token),
        )
        .await?;
        let value: serde_json::Value = response
            .json()
            .await
            .map_err(|error| ShoptetError::Decode(error.to_string()))?;
        let shop = unwrap_envelope(value, &["data"]);
        serde_json::from_value(shop).map_err(|error| ShoptetError::Decode(error.to_string()).into())
    }

    /// Fetches one order, used when an `order:create` webhook omits items or the total.
    ///
    /// The response is unwrapped from `/data/order` (and then `/data`) because Shoptet nests the
    /// object twice on the live API, and left flat when a mock answers the object directly.
    pub async fn fetch_order(
        &self,
        access_token: &str,
        code: &str,
    ) -> anyhow::Result<serde_json::Value> {
        let code = code.trim();
        if code.is_empty() {
            anyhow::bail!("a Shoptet order code is required");
        }
        let url = format!("{}/{}", self.api_url(ORDERS_PATH), encode_query_value(code));
        let response = send(self, OutgoingRequest::api_get(url, access_token)).await?;
        let value: serde_json::Value = response
            .json()
            .await
            .map_err(|error| ShoptetError::Decode(error.to_string()))?;
        Ok(unwrap_envelope(value, &["data", "order"]))
    }

    /// Reads one product entity, the fallback when a `product:update` arrives without a payload.
    pub async fn fetch_product(
        &self,
        access_token: &str,
        guid: &str,
    ) -> anyhow::Result<serde_json::Value> {
        let guid = guid.trim();
        if guid.is_empty() {
            anyhow::bail!("a Shoptet product guid is required");
        }
        let url = format!(
            "{}/{}",
            self.api_url(PRODUCTS_PATH),
            encode_query_value(guid)
        );
        let response = send(self, OutgoingRequest::api_get(url, access_token)).await?;
        let value: serde_json::Value = response
            .json()
            .await
            .map_err(|error| ShoptetError::Decode(error.to_string()))?;
        Ok(unwrap_envelope(value, &["data", "product"]))
    }

    /// `POST /api/webhooks` with the documented `{"data": [{event, url, sendPayload}]}` batch.
    ///
    /// `job:finished` is validated as the first row: Shoptet refuses the async product snapshot with
    /// `403` unless that event is active, so a batch that omits it would silently disable the whole
    /// initial sync.
    pub async fn register_webhooks(
        &self,
        access_token: &str,
        callback_url: &str,
        specs: &[crate::oauth::WebhookSpec],
    ) -> anyhow::Result<()> {
        let callback_url = callback_url.trim();
        require_secure_or_loopback("the webhook callback URL", callback_url)
            .map_err(|_| ShoptetError::UnsafeUrl)?;
        if specs.is_empty() {
            anyhow::bail!("at least one webhook event must be registered");
        }
        if specs.first().map(|spec| spec.event) != Some(crate::oauth::JOB_FINISHED_EVENT) {
            anyhow::bail!(
                "{} must be registered first, otherwise the product snapshot answers 403",
                crate::oauth::JOB_FINISHED_EVENT
            );
        }
        let payload =
            serde_json::to_value(WebhookRegistrationBatch::from_specs(specs, callback_url))
                .map_err(|error| ShoptetError::Decode(error.to_string()))?;
        send(
            self,
            OutgoingRequest::api_post(self.api_url(WEBHOOKS_PATH), access_token, payload),
        )
        .await?;
        Ok(())
    }

    /// `POST /api/webhooks/renew-signature-key` returns the key every delivery is signed with.
    ///
    /// Renewing on install (rather than trusting an operator-supplied secret) is what lets an
    /// installed shop verify `Shoptet-Webhook-Signature` at all: the key is per install and only
    /// Shoptet and this call know it.
    pub async fn renew_webhook_signature_key(&self, access_token: &str) -> anyhow::Result<String> {
        let response = send(
            self,
            OutgoingRequest::api_post(
                self.api_url(RENEW_SIGNATURE_KEY_PATH),
                access_token,
                serde_json::json!({}),
            ),
        )
        .await?;
        let value: serde_json::Value = response
            .json()
            .await
            .map_err(|error| ShoptetError::Decode(error.to_string()))?;
        let data = unwrap_envelope(value, &["data"]);
        let key = data
            .get("signatureKey")
            .or_else(|| data.get("signature_key"))
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .ok_or_else(|| {
                ShoptetError::Decode("the signature key payload was empty".to_string())
            })?;
        Ok(key.to_string())
    }

    /// Starts the async product snapshot and returns its `jobId`.
    ///
    /// The catalogue itself arrives later, streamed from the `resultUrl` of the matching
    /// `job:finished` delivery, so this call only registers the job.
    pub async fn request_products_snapshot(&self, access_token: &str) -> anyhow::Result<String> {
        let url = format!(
            "{}?include={}",
            self.api_url(PRODUCTS_SNAPSHOT_PATH),
            encode_query_value(PRODUCTS_SNAPSHOT_INCLUDE)
        );
        let response = send(self, OutgoingRequest::api_get(url, access_token)).await?;
        let value: serde_json::Value = response
            .json()
            .await
            .map_err(|error| ShoptetError::Decode(error.to_string()))?;
        let data = unwrap_envelope(value, &["data"]);
        data.get("jobId")
            .or_else(|| data.get("job_id"))
            .or_else(|| data.get("id"))
            .map(|value| match value {
                serde_json::Value::String(text) => text.trim().to_string(),
                other => other.to_string(),
            })
            .filter(|job_id| !job_id.is_empty())
            .ok_or_else(|| {
                ShoptetError::Decode("the snapshot payload has no jobId".to_string()).into()
            })
    }

    /// `GET /api/jobs/{jobId}`: the job's state and, once finished, the JSONL `resultUrl`.
    pub async fn fetch_job(
        &self,
        access_token: &str,
        job_id: &str,
    ) -> anyhow::Result<serde_json::Value> {
        let job_id = job_id.trim();
        if job_id.is_empty() {
            anyhow::bail!("a Shoptet job id is required");
        }
        let url = format!("{}/{}", self.api_url(JOBS_PATH), encode_query_value(job_id));
        let response = send(self, OutgoingRequest::api_get(url, access_token)).await?;
        let value: serde_json::Value = response
            .json()
            .await
            .map_err(|error| ShoptetError::Decode(error.to_string()))?;
        Ok(unwrap_envelope(value, &["data"]))
    }

    /// `POST /api/template-include` with Shoptet's own OpenAPI body:
    /// `{"data":{"snippets":[{"location":"common-header","html":"…"}, …]}}`.
    ///
    /// The snippets carry only our rendered reservations and the tiny `#sc-boot` config, never a
    /// compiled setup: campaign edits and kill switches stay on the CDN where they take effect
    /// immediately, instead of waiting for Shoptet's unguaranteed template cache.
    pub async fn upsert_template_includes(
        &self,
        access_token: &str,
        snippets: Vec<TemplateSnippet>,
    ) -> anyhow::Result<()> {
        let request = TemplateIncludeRequest {
            data: TemplateIncludeData { snippets },
        };
        request.validate()?;
        let payload = serde_json::to_value(&request)
            .map_err(|error| ShoptetError::Decode(error.to_string()))?;
        send(
            self,
            OutgoingRequest::api_post(self.api_url(TEMPLATE_INCLUDE_PATH), access_token, payload),
        )
        .await?;
        Ok(())
    }

    /// `DELETE /api/template-include/{location}`, used to release the reserved height of a location
    /// (a killed shop must keep zero blank space on its pages).
    pub async fn delete_template_include(
        &self,
        access_token: &str,
        location: &str,
    ) -> anyhow::Result<()> {
        let location = location.trim();
        if !crate::template_include::is_known_location(location) {
            anyhow::bail!("{location:?} is not a Shoptet template-include location");
        }
        send(
            self,
            OutgoingRequest::api_delete(
                format!(
                    "{}/{}",
                    self.api_url(TEMPLATE_INCLUDE_PATH),
                    encode_query_value(location)
                ),
                access_token,
            ),
        )
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread::JoinHandle;

    const TOKEN: &str = "shoptet-access-token-do-not-leak";

    fn scripted_server(responses: Vec<String>) -> (u16, JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("local addr").port();
        let handle = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for response in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buffer = [0u8; 8192];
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
        with_headers("200 OK", body, "")
    }

    fn with_headers(status: &str, body: &str, extra: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
             {extra}Connection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn loopback_client(port: u16) -> ShoptetClient {
        let base = format!("http://127.0.0.1:{port}");
        ShoptetClient::for_loopback(
            ShoptetClientConfig {
                api_base_url: base.clone(),
                oauth_base_url: base,
                client_id: "client-id".to_string(),
                client_secret: "client-secret".to_string(),
                redirect_uri: "https://admin.example.cz/connectors/shoptet/callback".to_string(),
            },
            Duration::from_secs(2),
            Duration::from_secs(5),
        )
        .expect("loopback client")
    }

    #[test]
    fn debug_output_redacts_every_secret() {
        const REFRESH: &str = "shoptet-refresh-token-do-not-leak";
        let token = OAuthToken {
            access_token: TOKEN.to_string(),
            refresh_token: Some(REFRESH.to_string()),
            expires_at: Utc::now(),
        };
        let rendered = format!("{token:?}");
        assert!(!rendered.contains(TOKEN), "{rendered}");
        assert!(!rendered.contains(REFRESH), "{rendered}");
        assert!(rendered.contains("[REDACTED]"));
        assert!(!format!("{token:#?}").contains(TOKEN));
        assert!(!format!("{token:#?}").contains(REFRESH));

        let config = ShoptetClientConfig {
            api_base_url: DEFAULT_API_BASE_URL.to_string(),
            oauth_base_url: DEFAULT_OAUTH_BASE_URL.to_string(),
            client_id: "client-id".to_string(),
            client_secret: "client-secret-do-not-leak".to_string(),
            redirect_uri: "https://admin.example.cz/cb".to_string(),
        };
        let rendered = format!("{config:?}");
        assert!(
            !rendered.contains("client-secret-do-not-leak"),
            "{rendered}"
        );
        assert!(rendered.contains("[REDACTED]"));
        assert!(!format!("{config:#?}").contains("client-secret-do-not-leak"));
    }

    #[test]
    fn the_documented_token_header_and_concurrency_limit_are_pinned() {
        assert_eq!(API_TOKEN_HEADER, "Shoptet-Access-Token");
        assert_eq!(MAX_CONCURRENT_PER_TOKEN, 3);
        assert_eq!(API_ACCESS_TOKEN_TTL_SECONDS, 1800);
        assert!(
            is_retryable_status(StatusCode::LOCKED),
            "Shoptet answers 423 while a parallel write on the same entity commits"
        );
        assert!(is_retryable_status(StatusCode::TOO_MANY_REQUESTS));
        assert!(is_retryable_status(StatusCode::SERVICE_UNAVAILABLE));
        assert!(!is_retryable_status(StatusCode::UNAUTHORIZED));
        assert!(!is_retryable_status(StatusCode::FORBIDDEN));
    }

    #[tokio::test]
    async fn every_token_gets_its_own_semaphore_of_three() {
        let client = ShoptetClient::new(ShoptetClientConfig {
            api_base_url: DEFAULT_API_BASE_URL.to_string(),
            oauth_base_url: DEFAULT_OAUTH_BASE_URL.to_string(),
            client_id: "id".to_string(),
            client_secret: "secret".to_string(),
            redirect_uri: "https://admin.example.cz/cb".to_string(),
        })
        .expect("client");

        assert_eq!(client.available_slots("token-a").await, 3);
        assert_eq!(client.available_slots("token-b").await, 3);

        let held = acquire_token_slot("token-a").await.expect("permit");
        assert_eq!(client.available_slots("token-a").await, 2);
        assert_eq!(
            client.available_slots("token-b").await,
            3,
            "a slot is per token, never shared across shops"
        );
        drop(held);
        assert_eq!(client.available_slots("token-a").await, 3);
    }

    #[tokio::test]
    async fn never_more_than_three_requests_run_at_once_for_one_token() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("local addr").port();
        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&in_flight);
        let high_water = Arc::clone(&peak);
        let handle = std::thread::spawn(move || {
            let mut workers = Vec::new();
            for _ in 0..12 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let counter = Arc::clone(&counter);
                let high_water = Arc::clone(&high_water);
                workers.push(std::thread::spawn(move || {
                    let mut buffer = [0u8; 8192];
                    let _ = stream.read(&mut buffer);
                    let active = counter.fetch_add(1, Ordering::SeqCst) + 1;
                    high_water.fetch_max(active, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(80));
                    counter.fetch_sub(1, Ordering::SeqCst);
                    let body = r#"{"eshopId":"42","domain":"shop.example.cz","currency":"CZK","timeZone":"Europe/Prague"}"#;
                    let _ = stream.write_all(ok_json(body).as_bytes());
                    let _ = stream.flush();
                }));
            }
            for worker in workers {
                let _ = worker.join();
            }
        });

        let client = Arc::new(loopback_client(port));
        let mut tasks = Vec::new();
        for _ in 0..12 {
            let client = Arc::clone(&client);
            tasks.push(tokio::spawn(async move {
                client.fetch_shop_info(TOKEN).await.expect("shop info")
            }));
        }
        for task in tasks {
            task.await.expect("join");
        }
        handle.join().expect("server thread");

        assert!(
            peak.load(Ordering::SeqCst) <= MAX_CONCURRENT_PER_TOKEN,
            "peak concurrency was {} for a limit of {}",
            peak.load(Ordering::SeqCst),
            MAX_CONCURRENT_PER_TOKEN
        );
        assert!(
            peak.load(Ordering::SeqCst) > 1,
            "the calls must still run in parallel below the cap"
        );
    }

    #[tokio::test]
    async fn a_wrapped_shop_envelope_is_unwrapped() {
        let (port, server) = scripted_server(vec![
            ok_json(
                r#"{"data":{"eshopId":"42","domain":"shop.example.cz","currency":"CZK","timeZone":"Europe/Prague"}}"#,
            ),
            ok_json(
                r#"{"data":{"order":{"code":"2026001234","currency":"CZK","totalPrice":"119,50"}}}"#,
            ),
        ]);
        let client = loopback_client(port);

        let info = client.fetch_shop_info(TOKEN).await.expect("wrapped shop");
        assert_eq!(info.eshop_id, "42");
        assert_eq!(info.currency, "CZK");

        let order = client
            .fetch_order(TOKEN, "2026001234")
            .await
            .expect("wrapped order");
        assert_eq!(order["code"], "2026001234");
        assert_eq!(order["totalPrice"], "119,50");

        let requests = server.join().expect("server thread");
        assert!(requests[0].starts_with("GET /api/eshop "));
        assert!(requests[1].starts_with("GET /api/orders/2026001234 "));
        for request in &requests {
            assert!(
                request.to_ascii_lowercase().contains(&format!(
                    "{}: {token}",
                    API_TOKEN_HEADER.to_ascii_lowercase(),
                    token = TOKEN.to_ascii_lowercase()
                )),
                "api.myshoptet.com takes the access-token header: {request}"
            );
            assert!(
                !request
                    .to_ascii_lowercase()
                    .contains("authorization: bearer"),
                "api.myshoptet.com must never be called with a Bearer credential: {request}"
            );
        }
    }

    #[tokio::test]
    async fn a_refresh_token_round_trips_and_a_blank_one_is_dropped() {
        let (port, server) = scripted_server(vec![
            ok_json(
                r#"{"access_token":"shoptet-access-token-do-not-leak","refresh_token":"refresh-1","expires_in":3600}"#,
            ),
            ok_json(r#"{"access_token":"shoptet-access-token-do-not-leak","refresh_token":"  "}"#),
        ]);
        let client = loopback_client(port);
        let token = client.exchange_code("code").await.expect("exchange");
        assert_eq!(token.refresh_token.as_deref(), Some("refresh-1"));
        assert!(!format!("{token:?}").contains("refresh-1"));

        let blank = client.exchange_code("code").await.expect("exchange");
        assert_eq!(blank.refresh_token, None);
        drop(server.join());
    }

    #[test]
    fn retry_delays_follow_the_brief() {
        assert_eq!(backoff_delay(0), Duration::from_millis(250));
        assert_eq!(backoff_delay(1), Duration::from_millis(500));
        assert_eq!(backoff_delay(2), Duration::from_millis(1000));
        assert_eq!(backoff_delay(9), Duration::from_millis(1000));

        assert_eq!(retry_delay(0, Some("0")), Duration::ZERO);
        assert_eq!(retry_delay(0, Some(" 2 ")), Duration::from_secs(2));
        assert_eq!(
            retry_delay(0, Some("86400")),
            Duration::from_secs(30),
            "Retry-After is capped at 30s"
        );
        assert_eq!(retry_delay(1, Some("later")), Duration::from_millis(500));
        assert_eq!(retry_delay(1, None), Duration::from_millis(500));
    }

    #[test]
    fn only_https_base_urls_are_accepted_in_production() {
        let insecure = ShoptetClientConfig {
            api_base_url: "http://api.myshoptet.com".to_string(),
            oauth_base_url: "https://my.shoptet.com".to_string(),
            client_id: "id".to_string(),
            client_secret: "secret".to_string(),
            redirect_uri: "https://admin.example.cz/cb".to_string(),
        };
        assert!(ShoptetClient::new(insecure).is_err());

        let loopback_redirect = ShoptetClientConfig {
            api_base_url: "https://api.myshoptet.com".to_string(),
            oauth_base_url: "https://my.shoptet.com".to_string(),
            client_id: "id".to_string(),
            client_secret: "secret".to_string(),
            redirect_uri: "http://127.0.0.1/cb".to_string(),
        };
        assert!(ShoptetClient::new(loopback_redirect).is_err());

        let valid = ShoptetClientConfig {
            api_base_url: "https://api.myshoptet.com".to_string(),
            oauth_base_url: "https://my.shoptet.com".to_string(),
            client_id: "id".to_string(),
            client_secret: "secret".to_string(),
            redirect_uri: "https://admin.example.cz/cb".to_string(),
        };
        let client = ShoptetClient::new(valid.clone()).expect("valid config");
        assert_eq!(client.connect_timeout(), SHOPTET_CONNECT_TIMEOUT);
        assert_eq!(client.request_timeout(), SHOPTET_REQUEST_TIMEOUT);

        let without_client_id = ShoptetClientConfig {
            client_id: String::new(),
            ..valid.clone()
        };
        assert!(ShoptetClient::new(without_client_id).is_err());
        assert!(ShoptetClient::new(ShoptetClientConfig {
            oauth_base_url: "http://my.shoptet.com".to_string(),
            ..valid
        })
        .is_err());

        assert!(is_loopback_http("http://127.0.0.1:8080/api"));
        assert!(is_loopback_http("http://localhost/cb"));
        assert!(!is_loopback_http("http://localhost:80@evil.com/cb"));
        assert!(!is_loopback_http("http://127.0.0.1:pass@evil.com/cb"));
        assert!(!is_loopback_http("http://127.0.0.1@evil.com/cb"));
        assert!(!is_loopback_http("http://localhost:notaport/cb"));
        assert!(!is_loopback_http("http://localhost:/cb"));
    }

    #[test]
    fn authorize_urls_are_percent_encoded() {
        let client = ShoptetClient::new(ShoptetClientConfig {
            api_base_url: "https://api.myshoptet.com".to_string(),
            oauth_base_url: "https://my.shoptet.com/".to_string(),
            client_id: "client id".to_string(),
            client_secret: "secret".to_string(),
            redirect_uri: "https://admin.example.cz/cb?x=1&y=2".to_string(),
        })
        .expect("client");
        let url = client.authorize_url("state-token").expect("authorize url");
        assert!(url.starts_with("https://my.shoptet.com/api/oauth/authorize?"));
        assert!(url.contains("client_id=client%20id"));
        assert!(url.contains("redirect_uri=https%3A%2F%2Fadmin.example.cz%2Fcb%3Fx%3D1%26y%3D2"));
        assert!(url.contains("response_type=code"));
        assert!(url.contains("state=state-token"));
        assert!(client.authorize_url("  ").is_err());
    }

    #[tokio::test]
    async fn a_429_with_retry_after_is_retried_until_it_succeeds() {
        let body = r##"{"eshopId":"42","domain":"shop.example.cz","template":"#TEMPLATE#","currency":"CZK","timeZone":"Europe/Prague","languages":["cs"]}"##;
        let (port, server) = scripted_server(vec![
            with_headers("429 Too Many Requests", "{}", "Retry-After: 0\r\n"),
            with_headers("429 Too Many Requests", "{}", "Retry-After: 0\r\n"),
            ok_json(body),
        ]);
        let client = loopback_client(port);
        let info = client
            .fetch_shop_info(TOKEN)
            .await
            .expect("third attempt works");
        assert_eq!(info.eshop_id, "42");
        assert_eq!(info.currency, "CZK");
        assert_eq!(info.template.as_deref(), Some("#TEMPLATE#"));

        let requests = server.join().expect("server thread");
        assert_eq!(requests.len(), 3, "two 429s then a 200");
        assert!(requests[0].starts_with("GET /api/eshop "));
        assert!(
            requests[0].to_ascii_lowercase().contains(&format!(
                "{}: {token}",
                API_TOKEN_HEADER.to_ascii_lowercase(),
                token = TOKEN.to_ascii_lowercase()
            )),
            "the access-token header is sent on every attempt"
        );
    }

    #[tokio::test]
    async fn a_locked_response_is_retried_like_a_rate_limit() {
        let body = r#"{"eshopId":"42","domain":"shop.example.cz","currency":"CZK","timeZone":"Europe/Prague"}"#;
        let (port, server) = scripted_server(vec![
            with_headers("423 Locked", "{}", "Retry-After: 0\r\n"),
            ok_json(body),
        ]);
        let client = loopback_client(port);
        let info = client.fetch_shop_info(TOKEN).await.expect("423 is retried");
        assert_eq!(info.eshop_id, "42");
        assert_eq!(
            server.join().expect("server thread").len(),
            2,
            "one locked answer then the successful retry"
        );
    }

    #[tokio::test]
    async fn persistent_failures_return_a_typed_error_after_the_retry_budget() {
        let responses = (0..SHOPTET_MAX_RETRIES + 1)
            .map(|_| with_headers("429 Too Many Requests", "{}", "Retry-After: 0\r\n"))
            .collect();
        let (port, server) = scripted_server(responses);
        let client = loopback_client(port);
        let error = client
            .fetch_shop_info(TOKEN)
            .await
            .expect_err("rate limit persists");
        let typed = error
            .downcast_ref::<ShoptetError>()
            .expect("a typed ShoptetError");
        assert!(matches!(typed, ShoptetError::RateLimited { .. }));
        assert!(!format!("{typed}").contains(TOKEN));
        assert_eq!(
            server.join().expect("server thread").len() as u32,
            1 + SHOPTET_MAX_RETRIES
        );
    }

    #[tokio::test]
    async fn a_hanging_server_hits_the_request_timeout_instead_of_blocking() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("local addr").port();
        let handle = std::thread::spawn(move || {
            let mut held = Vec::new();
            for _ in 0..4 {
                match listener.accept() {
                    Ok((stream, _)) => held.push(stream),
                    Err(_) => break,
                }
            }
            held
        });

        let base = format!("http://127.0.0.1:{port}");
        let client = ShoptetClient::for_loopback(
            ShoptetClientConfig {
                api_base_url: base.clone(),
                oauth_base_url: base,
                client_id: "client-id".to_string(),
                client_secret: "client-secret".to_string(),
                redirect_uri: "https://admin.example.cz/cb".to_string(),
            },
            Duration::from_millis(200),
            Duration::from_millis(200),
        )
        .expect("loopback client");

        let started = std::time::Instant::now();
        let error = client
            .fetch_shop_info(TOKEN)
            .await
            .expect_err("a hanging server times out");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the explicit request timeout bounds every attempt"
        );
        match error.downcast_ref::<ShoptetError>() {
            Some(ShoptetError::Transport(_)) => {}
            other => panic!("expected a transport error, got {other:?}"),
        }
        drop(handle.join().expect("server thread"));
    }

    #[tokio::test]
    async fn a_non_retryable_status_is_reported_once() {
        let (port, server) = scripted_server(vec![with_headers(
            "401 Unauthorized",
            r#"{"error":"invalid token"}"#,
            "",
        )]);
        let client = loopback_client(port);
        let error = client.fetch_shop_info(TOKEN).await.expect_err("401 fails");
        match error.downcast_ref::<ShoptetError>() {
            Some(ShoptetError::Upstream { status }) => assert_eq!(*status, 401),
            other => panic!("expected an upstream error, got {other:?}"),
        }
        assert_eq!(server.join().expect("server thread").len(), 1);
    }

    #[tokio::test]
    async fn exchange_code_and_webhook_registration_round_trip() {
        let (port, server) = scripted_server(vec![
            ok_json(r#"{"access_token":"shoptet-access-token-do-not-leak","expires_in":3600}"#),
            with_headers("204 No Content", "", ""),
        ]);
        let client = loopback_client(port);

        let token = client.exchange_code("auth-code").await.expect("exchange");
        assert_eq!(token.access_token, TOKEN);
        assert!(!format!("{token:?}").contains(TOKEN));
        assert!(token.expires_at > Utc::now());

        client
            .register_webhooks(
                TOKEN,
                "https://admin.example.cz/v1/webhooks/shoptet",
                &crate::oauth::WEBHOOK_SPECS,
            )
            .await
            .expect("register webhooks");
        assert!(client
            .register_webhooks(
                TOKEN,
                "http://admin.example.cz/hook",
                &crate::oauth::WEBHOOK_SPECS
            )
            .await
            .is_err());
        assert!(client
            .register_webhooks(TOKEN, "https://admin.example.cz/hook", &[])
            .await
            .is_err());

        let requests = server.join().expect("server thread");
        assert_eq!(requests.len(), 2);
        assert!(requests[0].starts_with("POST /api/oauth/token "));
        assert!(requests[0].contains("grant_type=authorization_code"));
        assert!(requests[0].contains("code=auth-code"));
        assert!(
            requests[0]
                .to_ascii_lowercase()
                .contains("authorization: basic")
                || !requests[0]
                    .to_ascii_lowercase()
                    .contains(&API_TOKEN_HEADER.to_ascii_lowercase()),
            "the token endpoint is the shop OAuth server, not api.myshoptet.com"
        );

        assert!(requests[1].starts_with("POST /api/webhooks "));
        assert!(
            requests[1].to_ascii_lowercase().contains(&format!(
                "{}: {token}",
                API_TOKEN_HEADER.to_ascii_lowercase(),
                token = TOKEN.to_ascii_lowercase()
            )),
            "webhook registration is a Shoptet API call"
        );
        let (_, body) = requests[1].split_once("\r\n\r\n").expect("request body");
        let body: serde_json::Value = serde_json::from_str(body).expect("webhook JSON");
        let rows = body["data"].as_array().expect("data array");
        assert_eq!(rows.len(), crate::oauth::WEBHOOK_SPECS.len());
        assert_eq!(rows[0]["event"], "job:finished");
        assert!(
            rows[0].get("sendPayload").is_none(),
            "job:finished is registered without a payload: {body}"
        );
        assert_eq!(rows[1]["event"], "product:create");
        assert_eq!(rows[1]["sendPayload"], "full");
        assert_eq!(rows[2]["sendPayload"], "full");
        assert!(rows
            .iter()
            .all(|row| row["url"] == "https://admin.example.cz/v1/webhooks/shoptet"));
        assert!(
            !body.to_string().contains("stock:soldOut")
                && !body.to_string().contains("stock:inStock"),
            "those events do not exist in Shoptet's catalogue: {body}"
        );
    }

    #[tokio::test]
    async fn a_batch_without_job_finished_first_is_refused_before_the_call() {
        let client = ShoptetClient::new(ShoptetClientConfig {
            api_base_url: DEFAULT_API_BASE_URL.to_string(),
            oauth_base_url: DEFAULT_OAUTH_BASE_URL.to_string(),
            client_id: "id".to_string(),
            client_secret: "secret".to_string(),
            redirect_uri: "https://admin.example.cz/cb".to_string(),
        })
        .expect("client");

        let error = client
            .register_webhooks(
                TOKEN,
                "https://admin.example.cz/v1/webhooks/shoptet",
                &[crate::oauth::WebhookSpec {
                    event: "product:update",
                    send_payload: Some("full"),
                }],
            )
            .await
            .expect_err("job:finished must be first");
        assert!(format!("{error}").contains("job:finished"));
    }

    #[tokio::test]
    async fn the_signature_key_is_renewed_and_unwrapped() {
        let (port, server) = scripted_server(vec![
            ok_json(r#"{"data":{"signatureKey":"61d1175f54c47dd67df14c17002a17b2"}}"#),
            ok_json(r#"{"signatureKey":"flat-key"}"#),
            ok_json(r#"{"data":{}}"#),
        ]);
        let client = loopback_client(port);

        assert_eq!(
            client
                .renew_webhook_signature_key(TOKEN)
                .await
                .expect("renew"),
            "61d1175f54c47dd67df14c17002a17b2"
        );
        assert_eq!(
            client
                .renew_webhook_signature_key(TOKEN)
                .await
                .expect("flat envelope"),
            "flat-key"
        );
        let error = client
            .renew_webhook_signature_key(TOKEN)
            .await
            .expect_err("a missing key is a decode error");
        assert!(matches!(
            error.downcast_ref::<ShoptetError>(),
            Some(ShoptetError::Decode(_))
        ));

        let requests = server.join().expect("server thread");
        assert_eq!(requests.len(), 3);
        for request in &requests {
            assert!(
                request.starts_with("POST /api/webhooks/renew-signature-key HTTP/1.1"),
                "{request}"
            );
        }
    }

    #[tokio::test]
    async fn the_snapshot_request_records_the_job_id() {
        let (port, server) = scripted_server(vec![ok_json(r#"{"data":{"jobId":"job-42"}}"#)]);
        let client = loopback_client(port);
        assert_eq!(
            client
                .request_products_snapshot(TOKEN)
                .await
                .expect("snapshot"),
            "job-42"
        );
        let requests = server.join().expect("server thread");
        assert!(
            requests[0].starts_with(
                "GET /api/products/snapshot?include=images%2CperStockAmounts%2Cflags HTTP/1.1"
            ),
            "{}",
            requests[0]
        );
    }

    #[tokio::test]
    async fn a_job_lookup_unwraps_the_data_envelope() {
        let (port, server) = scripted_server(vec![ok_json(
            r#"{"data":{"jobId":"job-42","status":"finished","resultUrl":"https://cdn.myshoptet.com/snap.jsonl"}}"#,
        )]);
        let client = loopback_client(port);
        let job = client.fetch_job(TOKEN, "job-42").await.expect("job");
        assert_eq!(job["status"], "finished");
        assert_eq!(job["resultUrl"], "https://cdn.myshoptet.com/snap.jsonl");
        assert!(client.fetch_job(TOKEN, "  ").await.is_err());
        let requests = server.join().expect("server thread");
        assert!(
            requests[0].starts_with("GET /api/jobs/job-42 "),
            "{}",
            requests[0]
        );
    }

    #[test]
    fn the_addon_token_endpoint_is_derived_from_a_bare_shop_domain() {
        assert_eq!(
            addon_access_token_url("shop.example.cz").expect("addon url"),
            "https://shop.example.cz/action/OAuthServer/getAccessToken"
        );
        assert_eq!(
            addon_access_token_url(" shop.example.cz/ ").expect("addon url"),
            "https://shop.example.cz/action/OAuthServer/getAccessToken"
        );
        for domain in [
            "",
            "shop.example.cz/other",
            "user@shop.example.cz",
            "shop example.cz",
        ] {
            assert!(
                addon_access_token_url(domain).is_err(),
                "{domain:?} is not a bare host name"
            );
        }
    }

    #[test]
    fn the_oauth_server_url_must_be_a_bare_https_origin() {
        assert_eq!(
            require_oauth_server_url("https://shop.example.cz")
                .ok()
                .as_deref(),
            Some("https://shop.example.cz")
        );
        assert_eq!(
            require_oauth_server_url(" https://shop.example.cz/ ")
                .ok()
                .as_deref(),
            Some("https://shop.example.cz")
        );
        assert_eq!(
            require_oauth_server_url("https://shop.example.cz:8443")
                .ok()
                .as_deref(),
            Some("https://shop.example.cz:8443")
        );
        for bad in [
            "http://shop.example.cz",
            "https://user@shop.example.cz",
            "https://shop.example.cz/path",
            "https://shop.example.cz/action/OAuthServer/getAccessToken",
            "shop.example.cz",
            "",
        ] {
            assert!(
                require_oauth_server_url(bad).is_err(),
                "{bad:?} is not a bare https origin"
            );
        }
        assert_eq!(
            oauth_server_url_for_domain("shop.example.cz")
                .ok()
                .as_deref(),
            Some("https://shop.example.cz")
        );
        assert!(oauth_server_url_for_domain("shop.example.cz/other").is_err());
        assert!(oauth_server_url_for_domain("user@shop.example.cz").is_err());
    }

    #[tokio::test]
    async fn the_durable_token_is_never_exchanged_at_the_api_host() {
        let (port, _server) = scripted_server(vec![]);
        let client = loopback_client(port);
        let error = client
            .exchange_addon_token_at(&format!("http://127.0.0.1:{port}"), "durable-token")
            .await
            .expect_err("the API host is refused before any HTTP call");
        assert!(matches!(
            error.downcast_ref::<ShoptetError>(),
            Some(ShoptetError::UnsafeUrl)
        ));
    }

    #[tokio::test]
    async fn the_addon_exchange_sends_the_bearer_only_to_the_oauth_server() {
        const DURABLE: &str = "durable-addon-token-do-not-leak";
        let (oauth_port, oauth_server) = scripted_server(vec![ok_json(
            r#"{"access_token":"short-lived","expires_in":1800}"#,
        )]);
        let (api_port, _api_server) = scripted_server(vec![]);
        let client = loopback_client(api_port);

        let token = client
            .exchange_addon_token_at(&format!("http://127.0.0.1:{oauth_port}"), DURABLE)
            .await
            .expect("exchange");
        assert_eq!(token.access_token, "short-lived");
        assert!(token.expires_at > Utc::now());
        assert!(!format!("{token:?}").contains("short-lived"));

        let requests = oauth_server.join().expect("server thread");
        assert_eq!(requests.len(), 1);
        assert!(requests[0].starts_with("GET /action/OAuthServer/getAccessToken "));
        let lower = requests[0].to_ascii_lowercase();
        assert!(
            lower.contains(&format!(
                "authorization: bearer {}",
                DURABLE.to_ascii_lowercase()
            )),
            "the durable token is the Bearer credential of the OAuth server: {lower}"
        );
        assert!(
            !lower.contains(&API_TOKEN_HEADER.to_ascii_lowercase()),
            "the exchange never carries the API header: {lower}"
        );
    }

    #[tokio::test]
    async fn an_empty_addon_token_never_reaches_the_oauth_server() {
        let client = ShoptetClient::new(ShoptetClientConfig {
            api_base_url: DEFAULT_API_BASE_URL.to_string(),
            oauth_base_url: DEFAULT_OAUTH_BASE_URL.to_string(),
            client_id: "id".to_string(),
            client_secret: "secret".to_string(),
            redirect_uri: "https://admin.example.cz/cb".to_string(),
        })
        .expect("client");
        assert!(client
            .exchange_addon_token("shop.example.cz", "  ")
            .await
            .is_err());
        assert!(client
            .exchange_addon_token("shop.example.cz/other", "addon-token")
            .await
            .is_err());
    }

    #[tokio::test]
    async fn a_malformed_token_payload_is_a_decode_error() {
        let (port, server) = scripted_server(vec![ok_json(r#"{"expires_in":0}"#)]);
        let client = loopback_client(port);
        let error = client.exchange_code("code").await.expect_err("no token");
        assert!(matches!(
            error.downcast_ref::<ShoptetError>(),
            Some(ShoptetError::Decode(_))
        ));
        drop(server.join());
    }

    #[tokio::test]
    async fn template_includes_use_shoptets_openapi_snippet_envelope() {
        let (port, server) = scripted_server(vec![
            ok_json(r#"{"data":{"snippets":[]}}"#),
            with_headers("204 No Content", "", ""),
        ]);
        let client = loopback_client(port);

        client
            .upsert_template_includes(
                TOKEN,
                vec![
                    TemplateSnippet {
                        location: crate::template_include::LOCATION_HEADER.to_string(),
                        html: "<style id=\"sc-cls\"></style>".to_string(),
                    },
                    TemplateSnippet {
                        location: crate::template_include::LOCATION_FOOTER.to_string(),
                        html: "<script type=\"application/json\" id=\"sc-boot\">{}</script>"
                            .to_string(),
                    },
                ],
            )
            .await
            .expect("upsert the snippets");
        client
            .delete_template_include(TOKEN, crate::template_include::LOCATION_HEADER)
            .await
            .expect("delete the header snippet");

        let requests = server.join().expect("server thread");
        assert_eq!(requests.len(), 2);
        assert!(requests[0].starts_with("POST /api/template-include HTTP/1.1"));
        assert!(
            requests[0].contains(&format!(
                "{}: {TOKEN}",
                API_TOKEN_HEADER.to_ascii_lowercase()
            )),
            "api.myshoptet.com authenticates with Shoptet-Access-Token: {}",
            requests[0]
        );
        let (_, body) = requests[0].split_once("\r\n\r\n").expect("request body");
        let body: serde_json::Value = serde_json::from_str(body).expect("snippet JSON");
        assert_eq!(body["data"]["snippets"][0]["location"], "common-header");
        assert_eq!(body["data"]["snippets"][1]["location"], "common-footer");
        assert!(
            requests[1].starts_with("DELETE /api/template-include/common-header HTTP/1.1"),
            "{}",
            requests[1]
        );
    }

    #[test]
    fn oversized_or_unknown_template_include_snippets_are_refused_before_the_call() {
        let oversized = TemplateIncludeRequest {
            data: TemplateIncludeData {
                snippets: vec![TemplateSnippet {
                    location: crate::template_include::LOCATION_HEADER.to_string(),
                    html: "x".repeat(crate::template_include::MAX_LOCATION_CHARS + 1),
                }],
            },
        };
        assert!(oversized.validate().is_err());
        assert!(TemplateIncludeRequest {
            data: TemplateIncludeData {
                snippets: vec![TemplateSnippet {
                    location: "order-step".to_string(),
                    html: String::new(),
                }],
            }
        }
        .validate()
        .is_err());
        assert!(TemplateIncludeRequest {
            data: TemplateIncludeData {
                snippets: Vec::new()
            }
        }
        .validate()
        .is_err());
        assert!(TemplateIncludeRequest {
            data: TemplateIncludeData {
                snippets: vec![TemplateSnippet {
                    location: crate::template_include::LOCATION_HEADER.to_string(),
                    html: "x".repeat(crate::template_include::MAX_LOCATION_CHARS),
                }],
            }
        }
        .validate()
        .is_ok());
    }
}
