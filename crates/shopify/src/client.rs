//! GraphQL Admin API client: cost-throttle awareness, bounded `429`/`THROTTLED` retries and
//! explicit timeouts.
//!
//! Shopify forbids the REST Admin API for new public apps, so this module knows exactly one admin
//! path: `https://{shop}/admin/api/{version}/graphql.json`. There is no method here that builds a
//! `products.json` URL, and the endpoint is the only place a request can point at.
//!
//! The transport is a trait rather than a concrete `reqwest::Client` so the throttle, retry and
//! decode paths are exercised by scripted responses with no network and no sleeping. Tokens never
//! reach a log line or an error string: [`ShopifyClientConfig`] redacts its `Debug` and the
//! `X-Shopify-Access-Token` header is built by the transport, never formatted into a message.

use anyhow::Context;
use async_trait::async_trait;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

pub const DEFAULT_API_VERSION: &str = "2026-01";
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
pub const MAX_RETRIES: u32 = 3;
pub const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// Below this many remaining points the client warns, so a merchant's nightly sync is not the
/// request that discovers the limit.
pub const THROTTLE_WARN_POINTS: i64 = 100;
pub const THROTTLED_CODE: &str = "THROTTLED";
pub const TOKEN_EXCHANGE_PATH: &str = "/admin/oauth/access_token";
pub const GRAPHQL_CONTENT_TYPE: &str = "application/json";
pub const FORM_CONTENT_TYPE: &str = "application/x-www-form-urlencoded";
pub const ACCESS_TOKEN_HEADER: &str = "X-Shopify-Access-Token";
/// Opt-in switch that lets scripted loopback servers stand in for Shopify in tests. The API
/// refuses it outside `APP_ENV=dev`.
pub const LOOPBACK_ENV: &str = "SHOPIFY_ALLOW_LOOPBACK";

/// Shopify serves the Admin API only from the `*.myshopify.com` host, so that is what is accepted;
/// a custom storefront domain is never a valid admin host.
pub fn validate_shop_domain(raw: &str) -> anyhow::Result<String> {
    let domain = raw.trim().to_ascii_lowercase();
    if domain.is_empty() {
        anyhow::bail!("a shopify shop domain is required");
    }
    if domain.len() > 253 {
        anyhow::bail!("a shopify shop domain is too long");
    }
    if domain
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '/' | ':' | '@' | '\\' | '?' | '#'))
    {
        anyhow::bail!("a shopify shop domain must be a bare host name");
    }
    let Some(label) = domain.strip_suffix(".myshopify.com") else {
        anyhow::bail!("a shopify shop domain must end with .myshopify.com");
    };
    if label.is_empty() {
        anyhow::bail!("a shopify shop domain needs a shop handle");
    }
    for part in domain.split('.') {
        let valid = !part.is_empty()
            && !part.starts_with('-')
            && !part.ends_with('-')
            && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
        if !valid {
            anyhow::bail!("a shopify shop domain has an invalid label");
        }
    }
    Ok(domain)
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

pub fn is_loopback_http(url: &str) -> bool {
    let Some(rest) = url.trim().strip_prefix("http://") else {
        return false;
    };
    let host = rest.split('/').next().unwrap_or_default();
    let host = host.split(':').next().unwrap_or_default();
    matches!(host, "127.0.0.1" | "localhost" | "[::1]")
}

/// Credentials for one shop. `Debug` redacts the token, so `?config` in a log macro or a
/// `#[derive(Debug)]` parent cannot leak a merchant credential.
#[derive(Clone, PartialEq, Eq)]
pub struct ShopifyClientConfig {
    pub shop_domain: String,
    pub api_version: String,
    pub access_token: String,
    base_url: Option<String>,
}

impl std::fmt::Debug for ShopifyClientConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ShopifyClientConfig")
            .field("shop_domain", &self.shop_domain)
            .field("api_version", &self.api_version)
            .field("access_token", &"[REDACTED]")
            .field("base_url", &self.base_url)
            .finish()
    }
}

impl ShopifyClientConfig {
    pub fn new(shop_domain: impl Into<String>, access_token: impl Into<String>) -> Self {
        Self {
            shop_domain: shop_domain.into(),
            api_version: DEFAULT_API_VERSION.to_string(),
            access_token: access_token.into(),
            base_url: None,
        }
    }

    pub fn with_api_version(mut self, api_version: impl Into<String>) -> Self {
        self.api_version = api_version.into();
        self
    }

    /// Loopback-only override used by the scripted test servers.
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = Some(base_url.into());
        self
    }

    pub fn domain(&self) -> anyhow::Result<String> {
        validate_shop_domain(&self.shop_domain)
    }

    pub fn api_version(&self) -> anyhow::Result<String> {
        let version = self.api_version.trim();
        let valid = !version.is_empty()
            && version.len() <= 16
            && version.chars().all(|c| c.is_ascii_digit() || c == '-');
        if !valid {
            anyhow::bail!("a shopify api version looks like 2026-01");
        }
        Ok(version.to_string())
    }

    /// `https://{shop}/admin/api/{version}/graphql.json`, and the only admin URL this crate can
    /// produce.
    pub fn graphql_url(&self) -> anyhow::Result<String> {
        let version = self.api_version()?;
        Ok(format!(
            "{}/admin/api/{version}/graphql.json",
            self.origin()?
        ))
    }

    /// The OAuth token exchange lives outside `/admin/api/`; it is the documented grant endpoint,
    /// not a REST Admin resource.
    pub fn token_exchange_url(&self) -> anyhow::Result<String> {
        Ok(format!("{}{TOKEN_EXCHANGE_PATH}", self.origin()?))
    }

    pub fn admin_host(&self) -> anyhow::Result<String> {
        validate_shop_domain(&self.shop_domain)
    }

    fn origin(&self) -> anyhow::Result<String> {
        match self.base_url.as_deref() {
            Some(base) => {
                let base = base.trim().trim_end_matches('/');
                if !is_loopback_http(base) || !loopback_enabled() {
                    anyhow::bail!(
                        "refusing a non-https shopify base url; {LOOPBACK_ENV}=1 allows loopback only"
                    );
                }
                Ok(base.to_string())
            }
            None => Ok(format!("https://{}", self.admin_host()?)),
        }
    }
}

#[derive(Debug, Clone)]
pub struct TransportRequest {
    pub method: &'static str,
    pub url: String,
    pub content_type: &'static str,
    pub access_token: Option<String>,
    pub body: String,
}

#[derive(Debug, Clone)]
pub struct TransportResponse {
    pub status: u16,
    pub body: String,
}

#[async_trait]
pub trait HttpTransport: Send + Sync {
    async fn send(&self, request: TransportRequest) -> anyhow::Result<TransportResponse>;
}

pub struct ReqwestTransport {
    client: reqwest::Client,
}

impl ReqwestTransport {
    pub fn new() -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .build()
            .context("build the shopify http client")?;
        Ok(Self { client })
    }
}

fn build_request(
    client: &reqwest::Client,
    request: TransportRequest,
) -> anyhow::Result<reqwest::Request> {
    let TransportRequest {
        method,
        url,
        content_type,
        access_token,
        body,
    } = request;
    let method =
        reqwest::Method::from_bytes(method.as_bytes()).context("build the shopify http method")?;
    let mut builder = client
        .request(method, &url)
        .header(reqwest::header::CONTENT_TYPE, content_type)
        .body(body);
    if let Some(token) = access_token.as_deref() {
        builder = builder.header(ACCESS_TOKEN_HEADER, token);
    }
    builder.build().context("build the shopify http request")
}

#[async_trait]
impl HttpTransport for ReqwestTransport {
    async fn send(&self, request: TransportRequest) -> anyhow::Result<TransportResponse> {
        let request = build_request(&self.client, request)?;
        let response = self
            .client
            .execute(request)
            .await
            .context("send the shopify request")?;
        let status = response.status().as_u16();
        let body = response
            .text()
            .await
            .context("read the shopify response body")?;
        Ok(TransportResponse { status, body })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ShopifyClientError {
    #[error("shopify returned status {status}")]
    Upstream { status: u16 },
    #[error("shopify throttled the request after {attempts} attempts")]
    Throttled { attempts: u32 },
    #[error("shopify returned a malformed payload")]
    Malformed,
    #[error("shopify graphql error: {detail}")]
    Graphql { detail: String },
    #[error("shopify returned no data")]
    Empty,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ThrottleStatus {
    #[serde(default, rename = "currentlyAvailable")]
    pub currently_available: i64,
    #[serde(default, rename = "restoreRate")]
    pub restore_rate: i64,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct QueryCost {
    #[serde(default, rename = "requestedQueryCost")]
    pub requested_query_cost: Option<i64>,
    #[serde(default, rename = "throttleStatus")]
    pub throttle_status: Option<ThrottleStatus>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct CostExtension {
    #[serde(default)]
    pub cost: Option<QueryCost>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GraphqlError {
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub extensions: Option<GraphqlErrorExtensions>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GraphqlErrorExtensions {
    #[serde(default)]
    pub code: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GraphqlEnvelope {
    #[serde(default)]
    pub data: Option<Value>,
    #[serde(default)]
    pub errors: Vec<GraphqlError>,
    #[serde(default)]
    pub extensions: Option<CostExtension>,
}

impl GraphqlEnvelope {
    pub fn is_throttled(&self) -> bool {
        self.errors.iter().any(|error| {
            error
                .extensions
                .as_ref()
                .and_then(|extensions| extensions.code.as_deref())
                .map(|code| code.trim().eq_ignore_ascii_case(THROTTLED_CODE))
                .unwrap_or(false)
        })
    }

    pub fn throttle_status(&self) -> Option<&ThrottleStatus> {
        self.extensions
            .as_ref()
            .and_then(|extensions| extensions.cost.as_ref())
            .and_then(|cost| cost.throttle_status.as_ref())
    }

    fn error_detail(&self) -> String {
        let joined = self
            .errors
            .iter()
            .map(|error| error.message.trim())
            .filter(|message| !message.is_empty())
            .collect::<Vec<_>>()
            .join("; ");
        if joined.is_empty() {
            "unspecified".to_string()
        } else {
            joined
        }
    }
}

pub struct ShopifyClient {
    config: ShopifyClientConfig,
    transport: Arc<dyn HttpTransport>,
    retry_base_delay: Duration,
}

impl ShopifyClient {
    pub fn new(config: ShopifyClientConfig) -> anyhow::Result<Self> {
        Self::with_transport(
            config,
            Arc::new(ReqwestTransport::new()?),
            Duration::from_secs(1),
        )
    }

    pub fn with_transport(
        config: ShopifyClientConfig,
        transport: Arc<dyn HttpTransport>,
        retry_base_delay: Duration,
    ) -> anyhow::Result<Self> {
        if config.access_token.trim().is_empty() {
            anyhow::bail!("a shopify access token is required");
        }
        config.graphql_url()?;
        Ok(Self {
            config,
            transport,
            retry_base_delay,
        })
    }

    pub fn config(&self) -> &ShopifyClientConfig {
        &self.config
    }

    pub fn transport(&self) -> &Arc<dyn HttpTransport> {
        &self.transport
    }

    /// Runs one GraphQL document, retrying `429` and `THROTTLED` up to [`MAX_RETRIES`] times with
    /// exponential backoff, and decoding `data` into `T`.
    pub async fn execute<T: DeserializeOwned>(
        &self,
        query: &str,
        variables: Value,
    ) -> anyhow::Result<T> {
        let envelope = self.run(query, variables).await?;
        let data = envelope.data.ok_or(ShopifyClientError::Empty)?;
        serde_json::from_value(data).context("decode the shopify graphql data")
    }

    /// The same call without a typed target, for callers that read a nested mutation payload.
    pub async fn execute_value(&self, query: &str, variables: Value) -> anyhow::Result<Value> {
        let envelope = self.run(query, variables).await?;
        envelope
            .data
            .ok_or_else(|| ShopifyClientError::Empty.into())
    }

    async fn run(&self, query: &str, variables: Value) -> anyhow::Result<GraphqlEnvelope> {
        let request = TransportRequest {
            method: "POST",
            url: self.config.graphql_url()?,
            content_type: GRAPHQL_CONTENT_TYPE,
            access_token: Some(self.config.access_token.clone()),
            body: json!({ "query": query, "variables": variables }).to_string(),
        };
        let attempts_allowed = MAX_RETRIES + 1;
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            let response = self
                .transport
                .send(request.clone())
                .await
                .context("call the shopify graphql api")?;
            match self.classify(&response) {
                Ok(envelope) => return Ok(envelope),
                Err(error) => {
                    let throttled = is_throttle(&error);
                    if throttled && attempt < attempts_allowed {
                        self.warn_throttled(&response.body, attempt);
                        self.back_off(attempt).await;
                        continue;
                    }
                    if throttled {
                        return Err(ShopifyClientError::Throttled { attempts: attempt }.into());
                    }
                    return Err(error);
                }
            }
        }
    }

    fn classify(&self, response: &TransportResponse) -> anyhow::Result<GraphqlEnvelope> {
        let parsed = serde_json::from_str::<GraphqlEnvelope>(&response.body).ok();
        if let Some(envelope) = parsed.as_ref() {
            if let Some(status) = envelope.throttle_status() {
                if status.currently_available < THROTTLE_WARN_POINTS {
                    tracing::warn!(
                        currently_available = status.currently_available,
                        restore_rate = status.restore_rate,
                        "shopify graphql cost budget is running low"
                    );
                }
            }
        }
        let envelope = match parsed {
            Some(envelope) => envelope,
            None if response.status == 429 => {
                return Err(ShopifyClientError::Throttled { attempts: 0 }.into())
            }
            None if response.status != 200 => {
                return Err(ShopifyClientError::Upstream {
                    status: response.status,
                }
                .into())
            }
            None => return Err(ShopifyClientError::Malformed.into()),
        };
        if response.status == 429 || envelope.is_throttled() {
            return Err(ShopifyClientError::Throttled { attempts: 0 }.into());
        }
        if response.status != 200 {
            return Err(ShopifyClientError::Upstream {
                status: response.status,
            }
            .into());
        }
        if !envelope.errors.is_empty() {
            return Err(ShopifyClientError::Graphql {
                detail: envelope.error_detail(),
            }
            .into());
        }
        Ok(envelope)
    }

    fn warn_throttled(&self, body: &str, attempt: u32) {
        let points = serde_json::from_str::<GraphqlEnvelope>(body)
            .ok()
            .and_then(|envelope| envelope.throttle_status().map(|s| s.currently_available));
        tracing::warn!(
            attempt,
            currently_available = points,
            "shopify throttled the request; backing off"
        );
    }

    async fn back_off(&self, attempt: u32) {
        let factor = 1u32 << attempt.min(6);
        let delay = self
            .retry_base_delay
            .saturating_mul(factor)
            .min(MAX_BACKOFF);
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
    }
}

fn is_throttle(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<ShopifyClientError>()
        .map(|error| matches!(error, ShopifyClientError::Throttled { .. }))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    struct ScriptedTransport {
        responses: Mutex<Vec<TransportResponse>>,
        calls: AtomicUsize,
        urls: Mutex<Vec<String>>,
        access_tokens: Mutex<Vec<Option<String>>>,
    }

    impl ScriptedTransport {
        fn new(responses: Vec<(u16, &str)>) -> Arc<Self> {
            Arc::new(Self {
                responses: Mutex::new(
                    responses
                        .into_iter()
                        .map(|(status, body)| TransportResponse {
                            status,
                            body: body.to_string(),
                        })
                        .collect(),
                ),
                calls: AtomicUsize::new(0),
                urls: Mutex::new(Vec::new()),
                access_tokens: Mutex::new(Vec::new()),
            })
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn urls(&self) -> Vec<String> {
            self.urls.lock().expect("urls").clone()
        }

        fn access_tokens(&self) -> Vec<Option<String>> {
            self.access_tokens.lock().expect("access tokens").clone()
        }
    }

    #[async_trait]
    impl HttpTransport for ScriptedTransport {
        async fn send(&self, request: TransportRequest) -> anyhow::Result<TransportResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.access_tokens
                .lock()
                .expect("access tokens")
                .push(request.access_token.clone());
            self.urls.lock().expect("urls").push(request.url);
            let mut queue = self.responses.lock().expect("responses");
            if queue.is_empty() {
                anyhow::bail!("scripted transport ran out of responses");
            }
            Ok(queue.remove(0))
        }
    }

    fn config() -> ShopifyClientConfig {
        ShopifyClientConfig::new("brand.myshopify.com", "shpat_example")
    }

    #[test]
    fn the_endpoint_is_graphql_and_https_only() {
        let url = config().graphql_url().expect("url");
        assert_eq!(
            url,
            "https://brand.myshopify.com/admin/api/2026-01/graphql.json"
        );
        assert!(!url.contains("products.json"));
        assert_eq!(
            config().token_exchange_url().expect("url"),
            "https://brand.myshopify.com/admin/oauth/access_token"
        );
    }

    #[test]
    fn unsafe_domains_are_refused() {
        for raw in [
            "",
            "  ",
            "brand.example.com",
            "myshopify.com",
            "https://brand.myshopify.com",
            "brand.myshopify.com/admin",
            "brand.myshopify.com:443",
            "user@brand.myshopify.com",
            "-brand.myshopify.com",
            "brand-.myshopify.com",
            "bra nd.myshopify.com",
        ] {
            assert!(
                validate_shop_domain(raw).is_err(),
                "{raw:?} must be refused"
            );
        }
        assert_eq!(
            validate_shop_domain("  Brand.MyShopify.com ").expect("accepted"),
            "brand.myshopify.com"
        );
    }

    #[test]
    fn a_loopback_base_url_requires_the_opt_in() {
        std::env::remove_var(LOOPBACK_ENV);
        assert!(config()
            .with_base_url("http://127.0.0.1:9000")
            .graphql_url()
            .is_err());
        assert!(config()
            .with_base_url("https://evil.example.com")
            .graphql_url()
            .is_err());
        std::env::set_var(LOOPBACK_ENV, "1");
        assert_eq!(
            config()
                .with_base_url("http://127.0.0.1:9000/")
                .graphql_url()
                .expect("loopback"),
            "http://127.0.0.1:9000/admin/api/2026-01/graphql.json"
        );
        std::env::remove_var(LOOPBACK_ENV);
    }

    #[test]
    fn the_token_never_appears_in_debug_output() {
        let rendered = format!("{:?}", config());
        assert!(rendered.contains("[REDACTED]"));
        assert!(!rendered.contains("shpat_example"));
    }

    #[test]
    fn graphql_auth_uses_the_shopify_header_without_authorization() {
        let request = build_request(
            &reqwest::Client::new(),
            TransportRequest {
                method: "POST",
                url: config().graphql_url().expect("url"),
                content_type: GRAPHQL_CONTENT_TYPE,
                access_token: Some("shpat_example".to_string()),
                body: "{}".to_string(),
            },
        )
        .expect("request");
        assert_eq!(
            request
                .headers()
                .get(ACCESS_TOKEN_HEADER)
                .and_then(|value| value.to_str().ok()),
            Some("shpat_example")
        );
        assert!(!request
            .headers()
            .contains_key(reqwest::header::AUTHORIZATION));
    }

    #[tokio::test]
    async fn execute_value_passes_the_access_token_to_the_transport() {
        let transport = ScriptedTransport::new(vec![(200, r#"{"data":{"ok":true}}"#)]);
        let client =
            ShopifyClient::with_transport(config(), transport.clone(), Duration::from_millis(0))
                .expect("client");
        client
            .execute_value("{ shop { name } }", json!({}))
            .await
            .expect("data");
        assert_eq!(
            transport.access_tokens(),
            vec![Some("shpat_example".to_string())]
        );
    }

    #[tokio::test]
    async fn a_throttled_response_is_retried_then_succeeds() {
        let transport = ScriptedTransport::new(vec![
            (
                200,
                r#"{"errors":[{"message":"throttled","extensions":{"code":"THROTTLED"}}],
                    "extensions":{"cost":{"requestedQueryCost":10,
                    "throttleStatus":{"currentlyAvailable":0,"restoreRate":50}}}}"#,
            ),
            (200, r#"{"data":{"shop":{"name":"Brand"}}}"#),
        ]);
        let client =
            ShopifyClient::with_transport(config(), transport.clone(), Duration::from_millis(0))
                .expect("client");
        let data: Value = client
            .execute_value("{ shop { name } }", json!({}))
            .await
            .expect("second attempt succeeds");
        assert_eq!(data["shop"]["name"], "Brand");
        assert_eq!(transport.calls(), 2);
        assert_eq!(
            transport.urls(),
            vec!["https://brand.myshopify.com/admin/api/2026-01/graphql.json".to_string(); 2],
            "every retry targets the graphql endpoint"
        );
    }

    #[tokio::test]
    async fn a_429_is_retried_and_exhaustion_is_reported() {
        let transport =
            ScriptedTransport::new(vec![(429, "{}"), (429, "{}"), (429, "{}"), (429, "{}")]);
        let client =
            ShopifyClient::with_transport(config(), transport.clone(), Duration::from_millis(0))
                .expect("client");
        let error = client
            .execute_value("{ shop { name } }", json!({}))
            .await
            .expect_err("throttled");
        assert!(error.to_string().contains("throttled"));
        assert_eq!(transport.calls(), (MAX_RETRIES + 1) as usize);
    }

    #[tokio::test]
    async fn graphql_errors_and_upstream_statuses_fail_without_the_token() {
        let transport = ScriptedTransport::new(vec![
            (
                200,
                r#"{"errors":[{"message":"Field 'bogus' doesn't exist"}]}"#,
            ),
            (500, "{}"),
        ]);
        let client =
            ShopifyClient::with_transport(config(), transport.clone(), Duration::from_millis(0))
                .expect("client");
        let error = client
            .execute_value("{ bogus }", json!({}))
            .await
            .expect_err("graphql error");
        assert!(error.to_string().contains("doesn't exist"));
        assert!(!error.to_string().contains("shpat_example"));

        let error = client
            .execute_value("{ shop { name } }", json!({}))
            .await
            .expect_err("upstream status");
        assert!(error.to_string().contains("500"));
    }

    #[tokio::test]
    async fn a_low_cost_budget_still_returns_the_data() {
        let transport = ScriptedTransport::new(vec![(
            200,
            r#"{"data":{"shop":{"name":"Brand"}},
                "extensions":{"cost":{"requestedQueryCost":5,
                "throttleStatus":{"currentlyAvailable":12,"restoreRate":50}}}}"#,
        )]);
        let client = ShopifyClient::with_transport(config(), transport, Duration::from_millis(0))
            .expect("client");
        let data: Value = client
            .execute_value("{ shop { name } }", json!({}))
            .await
            .expect("data");
        assert_eq!(data["shop"]["name"], "Brand");
    }

    #[test]
    fn an_empty_token_is_refused() {
        let transport = ScriptedTransport::new(vec![]);
        let bad = ShopifyClientConfig::new("brand.myshopify.com", "   ");
        assert!(
            ShopifyClient::with_transport(bad, transport, Duration::from_millis(0)).is_err(),
            "a blank token must not build a client"
        );
    }
}
