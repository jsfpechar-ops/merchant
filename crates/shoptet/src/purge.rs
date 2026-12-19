//! Cloudflare cache purge for the published `/s/{shop}.json` and `/v/{shop}.json` artifacts.
//!
//! Publishing is only useful once shoppers stop seeing the previous setup, so every publish purges
//! both exact URLs and the `shop-{id}` cache tag (`docs/TRAFFIC-QUALITY.md` Part 1). Two rules keep
//! this safe to run on every publish: the API token is never logged (a manual `Debug` redacts it),
//! and a missing zone id or token turns the whole step into a logged no-op instead of a publish
//! failure, so local development and CI publish without Cloudflare credentials.

use anyhow::Context;
use sc_core::ad_rules::validate_safe_href;
use serde::Serialize;
use std::fmt;
use std::time::Duration;

pub const ZONE_ID_ENV: &str = "CLOUDFLARE_ZONE_ID";
pub const API_TOKEN_ENV: &str = "CLOUDFLARE_API_TOKEN";
pub const CDN_BASE_URL_ENV: &str = "CDN_PUBLIC_BASE_URL";
/// Cache tags are a Cloudflare Enterprise feature. On Free/Pro/Business a request carrying `tags`
/// is rejected and the purge silently never happens, so tags are opt-in.
pub const PURGE_TAGS_ENV: &str = "CLOUDFLARE_PURGE_TAGS";

pub const CLOUDFLARE_API_BASE_URL: &str = "https://api.cloudflare.com";
pub const PURGE_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
pub const PURGE_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
pub const CACHE_TAG_PREFIX: &str = "shop-";

/// The Cloudflare endpoint that purges one zone's cache.
pub fn purge_endpoint(zone_id: &str) -> String {
    format!("/client/v4/zones/{zone_id}/purge_cache")
}

/// Cache tag every artifact of one shop carries: `shop-{shop_id}`.
pub fn cache_tag(shop_id: i64) -> String {
    format!("{CACHE_TAG_PREFIX}{shop_id}")
}

/// The exact artifact URLs a publish has to invalidate.
pub fn purge_urls(cdn_base_url: &str, shop_id: i64) -> Vec<String> {
    let base = cdn_base_url.trim_end_matches('/');
    vec![
        format!("{base}/s/{shop_id}.json"),
        format!("{base}/v/{shop_id}.json"),
    ]
}

/// The JSON body Cloudflare receives.
///
/// Empty vectors are omitted rather than sent as `[]`, so a non-Enterprise plan gets exactly
/// `{"files": [...]}` and a tag-less deployment exactly `{"tags": [...]}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PurgeRequest {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

/// `true`/`false` from [`PURGE_TAGS_ENV`], or `None` when it is unset or unrecognised.
pub fn purge_tags_from_env() -> Option<bool> {
    let raw = std::env::var(PURGE_TAGS_ENV).ok()?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PurgeOutcome {
    /// Cloudflare is not configured for this deployment; nothing was sent.
    Disabled,
    Purged {
        files: Vec<String>,
        tag: String,
    },
}

/// A purge client; `Debug` never prints the API token.
pub struct CloudflarePurger {
    api_base_url: String,
    zone_id: Option<String>,
    api_token: Option<String>,
    cdn_base_url: Option<String>,
    purge_tags: bool,
    client: reqwest::Client,
}

impl fmt::Debug for CloudflarePurger {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CloudflarePurger")
            .field("api_base_url", &self.api_base_url)
            .field("zone_id", &self.zone_id)
            .field("api_token", &self.api_token.as_ref().map(|_| "[REDACTED]"))
            .field("cdn_base_url", &self.cdn_base_url)
            .field("purge_tags", &self.purge_tags)
            .finish()
    }
}

fn require_https(name: &str, url: &str) -> anyhow::Result<String> {
    let trimmed = url.trim().trim_end_matches('/');
    validate_safe_href(trimmed).with_context(|| format!("{name} must be a safe https URL"))?;
    if !trimmed.starts_with("https://") {
        anyhow::bail!("{name} must be an https URL");
    }
    Ok(trimmed.to_string())
}

fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

impl CloudflarePurger {
    /// A purger that never calls Cloudflare (no credentials configured).
    pub fn disabled() -> Self {
        Self {
            api_base_url: CLOUDFLARE_API_BASE_URL.to_string(),
            zone_id: None,
            api_token: None,
            cdn_base_url: None,
            purge_tags: true,
            client: reqwest::Client::new(),
        }
    }

    /// Builds a purger from `CLOUDFLARE_ZONE_ID`, `CLOUDFLARE_API_TOKEN` and `CDN_PUBLIC_BASE_URL`.
    ///
    /// Unset credentials are not an error: they disable purging, which is what development and CI
    /// run with.
    pub fn from_env() -> anyhow::Result<Self> {
        let zone_id = non_empty(std::env::var(ZONE_ID_ENV).ok());
        let api_token = non_empty(std::env::var(API_TOKEN_ENV).ok());
        let cdn_base_url = non_empty(std::env::var(CDN_BASE_URL_ENV).ok());
        Self::new(zone_id, api_token, cdn_base_url)
    }

    pub fn new(
        zone_id: Option<String>,
        api_token: Option<String>,
        cdn_base_url: Option<String>,
    ) -> anyhow::Result<Self> {
        let cdn_base_url = match non_empty(cdn_base_url) {
            Some(url) => Some(require_https(CDN_BASE_URL_ENV, &url)?),
            None => None,
        };
        // Tag purges need an Enterprise plan, so an unset switch means "exact URLs only" for every
        // deployment that publishes to a CDN. A deployment without a CDN base has nothing but the
        // tag to purge, which keeps the tag path exercised in development.
        let purge_tags = purge_tags_from_env().unwrap_or(cdn_base_url.is_none());
        Self::with_api_base(
            CLOUDFLARE_API_BASE_URL,
            zone_id,
            api_token,
            cdn_base_url,
            purge_tags,
        )
    }

    /// A purger pointed at a scripted loopback server; scripted local tests only.
    pub fn for_loopback(
        zone_id: impl Into<String>,
        api_token: impl Into<String>,
        cdn_base_url: impl Into<String>,
        api_base_url: impl Into<String>,
    ) -> anyhow::Result<Self> {
        let api_base_url = api_base_url.into();
        if !crate::client::is_loopback_http(&api_base_url) {
            anyhow::bail!("the loopback purger needs an http://127.0.0.1 or http://localhost URL");
        }
        let cdn_base_url = cdn_base_url.into();
        let cdn_base_url = if crate::client::is_loopback_http(&cdn_base_url) {
            cdn_base_url.trim_end_matches('/').to_string()
        } else {
            require_https(CDN_BASE_URL_ENV, &cdn_base_url)?
        };
        // Scripted tests assert the tagged request, which is the Enterprise shape.
        Self::with_api_base(
            &api_base_url,
            Some(zone_id.into()),
            Some(api_token.into()),
            Some(cdn_base_url),
            true,
        )
    }

    fn with_api_base(
        api_base_url: &str,
        zone_id: Option<String>,
        api_token: Option<String>,
        cdn_base_url: Option<String>,
        purge_tags: bool,
    ) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .connect_timeout(PURGE_CONNECT_TIMEOUT)
            .timeout(PURGE_REQUEST_TIMEOUT)
            .build()
            .context("build the Cloudflare purge HTTP client")?;
        Ok(Self {
            api_base_url: api_base_url.trim_end_matches('/').to_string(),
            zone_id: non_empty(zone_id),
            api_token: non_empty(api_token),
            cdn_base_url,
            purge_tags,
            client,
        })
    }

    pub fn is_enabled(&self) -> bool {
        self.zone_id.is_some() && self.api_token.is_some()
    }

    pub fn cdn_base_url(&self) -> Option<&str> {
        self.cdn_base_url.as_deref()
    }

    /// `true` when this purger may ask Cloudflare to purge by cache tag.
    pub fn purge_tags(&self) -> bool {
        self.purge_tags
    }

    /// The request body this purger would send for one shop.
    pub fn request_for(&self, shop_id: i64) -> PurgeRequest {
        PurgeRequest {
            files: self
                .cdn_base_url
                .as_deref()
                .map(|base| purge_urls(base, shop_id))
                .unwrap_or_default(),
            tags: if self.purge_tags {
                vec![cache_tag(shop_id)]
            } else {
                Vec::new()
            },
        }
    }

    /// Purges the shop's setup and version files plus its cache tag.
    pub async fn purge_shop(&self, shop_id: i64) -> anyhow::Result<PurgeOutcome> {
        let (Some(zone_id), Some(api_token)) = (self.zone_id.as_deref(), self.api_token.as_deref())
        else {
            tracing::debug!(
                shop_id,
                "cloudflare purge disabled: no zone id or api token"
            );
            return Ok(PurgeOutcome::Disabled);
        };
        if self.cdn_base_url.is_none() {
            tracing::warn!(
                shop_id,
                "{CDN_BASE_URL_ENV} is unset: purging the {} cache tag only",
                cache_tag(shop_id)
            );
        }
        if !self.purge_tags {
            tracing::debug!(
                shop_id,
                "{PURGE_TAGS_ENV} is off: purging exact URLs only (cache tags need Enterprise)"
            );
        }
        let request = self.request_for(shop_id);
        let url = format!("{}{}", self.api_base_url, purge_endpoint(zone_id));
        let response = self
            .client
            .post(&url)
            .bearer_auth(api_token)
            .json(&request)
            .send()
            .await
            .context("call the Cloudflare purge endpoint")?;
        let status = response.status();
        if !status.is_success() {
            anyhow::bail!("the Cloudflare purge endpoint returned HTTP {status}");
        }
        if let Ok(body) = response.json::<serde_json::Value>().await {
            if body.get("success").and_then(serde_json::Value::as_bool) == Some(false) {
                anyhow::bail!("the Cloudflare purge endpoint reported success=false");
            }
        }
        tracing::info!(
            shop_id,
            files = request.files.len(),
            tag = %cache_tag(shop_id),
            "purged the shop artifacts from the Cloudflare cache"
        );
        Ok(PurgeOutcome::Purged {
            files: request.files,
            tag: cache_tag(shop_id),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread::JoinHandle;

    const TOKEN: &str = "cloudflare-api-token-do-not-leak";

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
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn loopback_purger(port: u16) -> CloudflarePurger {
        let base = format!("http://127.0.0.1:{port}");
        CloudflarePurger::for_loopback("zone-9", TOKEN, &base, &base).expect("loopback purger")
    }

    fn request_body(request: &str) -> serde_json::Value {
        let (_, body) = request.split_once("\r\n\r\n").expect("request body");
        serde_json::from_str(body).expect("purge request JSON")
    }

    #[test]
    fn purge_urls_and_cache_tags_follow_the_artifact_layout() {
        assert_eq!(
            purge_urls("https://cdn.merchant.example.eu/", 41),
            vec![
                "https://cdn.merchant.example.eu/s/41.json",
                "https://cdn.merchant.example.eu/v/41.json",
            ]
        );
        assert_eq!(cache_tag(41), "shop-41");
        assert_eq!(
            purge_endpoint("zone-9"),
            "/client/v4/zones/zone-9/purge_cache"
        );
    }

    #[test]
    fn an_unconfigured_purger_builds_the_tag_only_request() {
        let purger = CloudflarePurger::disabled();
        assert!(!purger.is_enabled());
        assert_eq!(purger.cdn_base_url(), None);
        assert_eq!(
            purger.request_for(41),
            PurgeRequest {
                files: Vec::new(),
                tags: vec!["shop-41".to_string()],
            }
        );

        let zones_only = CloudflarePurger::new(
            Some("zone-9".to_string()),
            None,
            Some("https://cdn.merchant.example.eu".to_string()),
        )
        .expect("purger");
        assert!(!zones_only.is_enabled());
        assert_eq!(
            zones_only.request_for(41).files,
            vec![
                "https://cdn.merchant.example.eu/s/41.json".to_string(),
                "https://cdn.merchant.example.eu/v/41.json".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn an_unconfigured_purger_never_touches_the_network() {
        let zones_only = CloudflarePurger::new(
            Some("zone-9".to_string()),
            None,
            Some("https://cdn.merchant.example.eu".to_string()),
        )
        .expect("purger");
        assert_eq!(
            zones_only.purge_shop(41).await.expect("disabled purge"),
            PurgeOutcome::Disabled
        );
        assert_eq!(
            CloudflarePurger::disabled()
                .purge_shop(41)
                .await
                .expect("disabled purge"),
            PurgeOutcome::Disabled
        );
    }

    #[test]
    fn an_insecure_cdn_base_url_is_rejected() {
        assert!(CloudflarePurger::new(
            Some("zone-9".to_string()),
            Some(TOKEN.to_string()),
            Some("http://cdn.merchant.example.eu".to_string()),
        )
        .is_err());
        assert!(CloudflarePurger::new(
            Some("zone-9".to_string()),
            Some(TOKEN.to_string()),
            Some("javascript:alert(1)".to_string()),
        )
        .is_err());
        assert!(
            CloudflarePurger::for_loopback(TOKEN, TOKEN, "http://evil.com", "http://evil.com")
                .is_err()
        );
    }

    #[test]
    fn a_non_enterprise_purge_sends_files_without_tags() {
        let purger = CloudflarePurger::with_api_base(
            CLOUDFLARE_API_BASE_URL,
            Some("zone-9".to_string()),
            Some(TOKEN.to_string()),
            Some("https://cdn.example.eu".to_string()),
            false,
        )
        .expect("purger");
        assert!(!purger.purge_tags());
        let body = serde_json::to_value(purger.request_for(41)).expect("serialize the purge body");
        assert_eq!(
            body,
            serde_json::json!({
                "files": [
                    "https://cdn.example.eu/s/41.json",
                    "https://cdn.example.eu/v/41.json",
                ],
            }),
            "Free/Pro/Business plans reject the Enterprise-only tags field"
        );
        assert!(body.get("tags").is_none());

        let loopback_shape = CloudflarePurger::for_loopback(
            "zone-9",
            TOKEN,
            "https://cdn.example.eu",
            "http://127.0.0.1:1",
        )
        .expect("loopback purger");
        assert!(
            loopback_shape.purge_tags(),
            "the loopback purger keeps asserting both files and tags"
        );
        let tagged = serde_json::to_value(loopback_shape.request_for(41)).expect("serialize");
        assert_eq!(tagged["tags"], serde_json::json!(["shop-41"]));

        let without_cdn =
            CloudflarePurger::new(Some("zone-9".to_string()), Some(TOKEN.to_string()), None)
                .expect("purger");
        assert!(
            without_cdn.purge_tags(),
            "with no CDN base the cache tag is the only way to purge"
        );
    }

    #[test]
    fn the_purge_tags_switch_is_parsed_explicitly() {
        std::env::remove_var(PURGE_TAGS_ENV);
        assert_eq!(purge_tags_from_env(), None);
        for (raw, expected) in [("true", true), ("1", true), ("off", false), ("0", false)] {
            std::env::set_var(PURGE_TAGS_ENV, raw);
            assert_eq!(purge_tags_from_env(), Some(expected), "{raw}");
        }
        std::env::set_var(PURGE_TAGS_ENV, "maybe");
        assert_eq!(purge_tags_from_env(), None);
        std::env::remove_var(PURGE_TAGS_ENV);
    }

    #[test]
    fn debug_output_redacts_the_api_token() {
        let purger = CloudflarePurger::new(
            Some("zone-9".to_string()),
            Some(TOKEN.to_string()),
            Some("https://cdn.merchant.example.eu".to_string()),
        )
        .expect("purger");
        let rendered = format!("{purger:?}");
        assert!(!rendered.contains(TOKEN), "{rendered}");
        assert!(rendered.contains("[REDACTED]"));
    }

    #[tokio::test]
    async fn purging_sends_the_exact_urls_and_the_shop_cache_tag() {
        let (port, handle) = scripted_server(vec![ok_json(r#"{"success":true}"#)]);
        let purger = loopback_purger(port);

        let outcome = purger.purge_shop(41).await.expect("purge");
        let base = format!("http://127.0.0.1:{port}");
        assert_eq!(
            outcome,
            PurgeOutcome::Purged {
                files: vec![format!("{base}/s/41.json"), format!("{base}/v/41.json")],
                tag: "shop-41".to_string(),
            }
        );

        let requests = handle.join().expect("server thread");
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert!(request.starts_with("POST /client/v4/zones/zone-9/purge_cache HTTP/1.1"));
        assert!(request.contains(&format!("authorization: Bearer {TOKEN}")));
        assert_eq!(
            request_body(request),
            serde_json::json!({
                "files": [format!("{base}/s/41.json"), format!("{base}/v/41.json")],
                "tags": ["shop-41"],
            })
        );
    }

    #[tokio::test]
    async fn a_failing_purge_endpoint_is_reported_without_the_token() {
        let (port, handle) = scripted_server(vec![
            "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
        ]);
        let purger = loopback_purger(port);
        let error = purger.purge_shop(41).await.expect_err("forbidden purge");
        assert!(format!("{error}").contains("403"));
        assert!(!format!("{error}").contains(TOKEN));
        let requests = handle.join().expect("server thread");
        assert_eq!(requests.len(), 1);
    }

    #[tokio::test]
    async fn a_purge_without_a_cdn_base_sends_the_cache_tag_only() {
        let (port, handle) = scripted_server(vec![ok_json(r#"{"success":true}"#)]);
        let base = format!("http://127.0.0.1:{port}");
        let api_only = CloudflarePurger::with_api_base(
            &base,
            Some("zone-9".to_string()),
            Some(TOKEN.to_string()),
            None,
            true,
        )
        .expect("purger without a CDN base");
        assert!(api_only.purge_shop(7).await.is_ok());
        let requests = handle.join().expect("server thread");
        assert_eq!(
            request_body(&requests[0]),
            serde_json::json!({ "tags": ["shop-7"] }),
            "an empty file list is omitted instead of sent as []"
        );
    }

    #[tokio::test]
    async fn a_200_response_with_success_false_is_treated_as_a_purge_failure() {
        let (port, handle) = scripted_server(vec![ok_json(r#"{"success":false,"errors":[]}"#)]);
        let purger = loopback_purger(port);
        let error = purger
            .purge_shop(41)
            .await
            .expect_err("success=false must fail");
        assert!(format!("{error}").contains("success=false"));
        assert!(!format!("{error}").contains(TOKEN));
        assert_eq!(handle.join().expect("server thread").len(), 1);
    }
}
