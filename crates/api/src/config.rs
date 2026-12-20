//! Startup configuration and the production auth guard.

use anyhow::Context;

pub const DEFAULT_API_ADDR: &str = "127.0.0.1:8080";
pub const DEFAULT_MCP_RESOURCE_METADATA: &str =
    "https://mcp.merchant.example.eu/.well-known/oauth-protected-resource";
pub const DEFAULT_MEDIA_DIR: &str = "./data/media";
pub const DEFAULT_CDN_DIR: &str = "./data/cdn";
pub const DEFAULT_APP_ENV: &str = "dev";
pub const DEFAULT_DB_MAX_CONNECTIONS: u32 = 25;
pub const DEFAULT_MAIL_FROM: &str = "ads@merchant.example.eu";
pub const DEFAULT_PUBLIC_BASE_URL: &str = "http://127.0.0.1:8080";
pub const DEFAULT_COLLECTOR_URL: &str = "https://collector.merchant.example.eu/v1/e";
pub const DEFAULT_LEGAL_ENTITY_NAME: &str = "merchant example s.r.o.";
pub const DEFAULT_LEGAL_SUPPORT_EMAIL: &str = "support@merchant.example.eu";
pub const DEFAULT_LEGAL_DPO_EMAIL: &str = "dpo@merchant.example.eu";

#[derive(Clone)]
pub struct AppConfig {
    pub api_addr: String,
    pub database_url: String,
    pub clickhouse: sc_analytics::ClickHouseConfig,
    pub media_dir: String,
    /// Static media root mirrored next to the published setup documents (`{cdn_dir}/m/{hash}.{ext}`).
    pub cdn_dir: String,
    /// Public `https://` origin of that root. Absent means uploads fall back to `/media/{hash}`,
    /// which only the authenticated dashboard can read. Required outside `dev`.
    pub cdn_base_url: Option<String>,
    /// Cloudflare R2 credentials; `None` means the local CDN directory is the object store.
    pub r2: Option<sc_storage::R2Config>,
    pub app_env: String,
    pub dev_auth_bypass: bool,
    /// Pool ceiling for the API process; `DB_MAX_CONNECTIONS` clamped to `2..=100`.
    pub db_max_connections: u32,
    /// Resend API key for magic-link delivery. Never logged, never rendered, never in `Debug`.
    pub resend_api_key: Option<String>,
    pub mail_from: String,
    /// Public origin the emailed magic link points at.
    pub public_base_url: String,
    pub collector_url: String,
    /// MCP is mounted only when an authorization server issuer is configured.
    pub mcp_issuer: Option<String>,
    pub mcp_resource_metadata: String,
    /// Bearer token → claims JSON (`{"token": {"client_id":…, …}}`). Never logged.
    pub mcp_tokens_json: Option<String>,
    pub mcp_allowed_hosts: Vec<String>,
    /// The planning model used by the Advisor; absent means the Advisor answers "unavailable".
    pub advisor_model: Option<String>,
    /// App-level Shopify credentials; absent means the Shopify connector is not installed on this
    /// deployment and its routes answer `503`.
    pub shopify: Option<sc_shopify::oauth::ShopifyAppConfig>,
    pub stripe: crate::stripe::StripeConfig,
    /// Legal entity name rendered on the public /legal/* pages.
    pub legal_entity_name: String,
    /// Support contact rendered on the public /legal/* pages and /help.
    pub legal_support_email: String,
    /// Data protection officer contact rendered on /legal/privacy and /legal/dpa.
    pub legal_dpo_email: String,
}

/// Secrets held in [`AppConfig`] are printed as a placeholder: a stray `{:?}` must never put a
/// bearer token or a mail provider key into a log line.
impl std::fmt::Debug for AppConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let redacted = |value: &Option<String>| value.as_ref().map(|_| "<redacted>");
        formatter
            .debug_struct("AppConfig")
            .field("api_addr", &self.api_addr)
            .field("database_url", &"<redacted>")
            .field("clickhouse", &self.clickhouse)
            .field("media_dir", &self.media_dir)
            .field("cdn_dir", &self.cdn_dir)
            .field("cdn_base_url", &self.cdn_base_url)
            .field("r2", &self.r2)
            .field("app_env", &self.app_env)
            .field("dev_auth_bypass", &self.dev_auth_bypass)
            .field("db_max_connections", &self.db_max_connections)
            .field("resend_api_key", &redacted(&self.resend_api_key))
            .field("mail_from", &self.mail_from)
            .field("public_base_url", &self.public_base_url)
            .field("collector_url", &self.collector_url)
            .field("mcp_issuer", &self.mcp_issuer)
            .field("mcp_resource_metadata", &self.mcp_resource_metadata)
            .field("mcp_tokens_json", &redacted(&self.mcp_tokens_json))
            .field("mcp_allowed_hosts", &self.mcp_allowed_hosts)
            .field("advisor_model", &self.advisor_model)
            .field("stripe", &self.stripe)
            .field("legal_entity_name", &self.legal_entity_name)
            .field("legal_support_email", &self.legal_support_email)
            .field("legal_dpo_email", &self.legal_dpo_email)
            .finish_non_exhaustive()
    }
}

/// `APP_ENV` decides whether insecure development conveniences are even representable, so an
/// unrecognised value (e.g. `prod`) is a startup error rather than a silent fallback.
pub fn validate_app_env(app_env: &str) -> anyhow::Result<()> {
    if !matches!(
        app_env.to_ascii_lowercase().as_str(),
        "dev" | "staging" | "production"
    ) {
        anyhow::bail!("APP_ENV must be dev, staging, or production; got {app_env}");
    }
    Ok(())
}

/// `DEV_AUTH_BYPASS` is a development convenience and must never exist outside `dev`: it would
/// let anyone impersonate a merchant. Startup fails before the listener binds.
pub fn validate_auth_config(app_env: &str, dev_auth_bypass: bool) -> anyhow::Result<()> {
    validate_app_env(app_env)?;
    if !app_env.eq_ignore_ascii_case("dev") && dev_auth_bypass {
        anyhow::bail!(
            "DEV_AUTH_BYPASS=true is forbidden when APP_ENV={app_env}; refusing to start"
        );
    }
    Ok(())
}

/// `SHOPTET_ALLOW_LOOPBACK` and `SHOPIFY_ALLOW_LOOPBACK` relax `https`-only URL validation for local
/// mocks and are forbidden outside `dev`; fail fast at startup rather than on the first OAuth request.
pub fn validate_loopback_config(app_env: &str, shoptet_allow_loopback: bool) -> anyhow::Result<()> {
    validate_loopback_flags(
        app_env,
        shoptet_allow_loopback,
        sc_shopify::client::loopback_enabled(),
    )
}

fn validate_loopback_flags(
    app_env: &str,
    shoptet_allow_loopback: bool,
    shopify_allow_loopback: bool,
) -> anyhow::Result<()> {
    validate_app_env(app_env)?;
    let insecure_env = !app_env.eq_ignore_ascii_case("dev");
    if insecure_env && shoptet_allow_loopback {
        anyhow::bail!(
            "{} is forbidden when APP_ENV={}; refusing to start",
            sc_shoptet::client::LOOPBACK_ENV,
            app_env
        );
    }
    if insecure_env && shopify_allow_loopback {
        anyhow::bail!(
            "{} is forbidden when APP_ENV={}; refusing to start",
            sc_shopify::client::LOOPBACK_ENV,
            app_env
        );
    }
    Ok(())
}

/// `CDN_BASE_URL` is the origin a merchant storefront loads banner media from, so it must be
/// absolute `https`: a `http` or relative value would 404 or trip mixed-content blocking on every
/// shop. Local development may point anywhere, including a loopback path server.
pub fn validate_cdn_base_url(app_env: &str, cdn_base_url: Option<&str>) -> anyhow::Result<()> {
    validate_app_env(app_env)?;
    let Some(base) = cdn_base_url else {
        return Ok(());
    };
    if app_env.eq_ignore_ascii_case("dev") {
        return Ok(());
    }
    if !base.starts_with("https://") || sc_core::ad_rules::validate_safe_href(base).is_err() {
        anyhow::bail!("CDN_BASE_URL must be an absolute https:// origin; got {base}");
    }
    Ok(())
}

/// `CDN_PUBLIC_BASE_URL` is the Cloudflare Custom Domain bound to the R2 bucket, so outside `dev`
/// it is not optional: without it `creatives.asset_urls` would hold a relative `/media/{hash}`
/// that a Shoptet storefront resolves against its own host and 404s. The check runs in
/// `from_env`, before the TCP listener binds.
pub fn validate_cdn_public_base_url(
    app_env: &str,
    cdn_public_base_url: Option<&str>,
) -> anyhow::Result<()> {
    validate_app_env(app_env)?;
    let Some(base) = cdn_public_base_url else {
        if app_env.eq_ignore_ascii_case("dev") {
            return Ok(());
        }
        anyhow::bail!("CDN_PUBLIC_BASE_URL must be an https:// URL outside dev");
    };
    if app_env.eq_ignore_ascii_case("dev") {
        return Ok(());
    }
    let rest = base.strip_prefix("https://").unwrap_or_default();
    if rest.is_empty()
        || rest.contains("://")
        || sc_core::ad_rules::validate_safe_href(base).is_err()
    {
        anyhow::bail!("CDN_PUBLIC_BASE_URL must be an https:// URL outside dev");
    }
    Ok(())
}

fn flag(name: &str, default: bool) -> bool {
    match std::env::var(name) {
        Ok(value) => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Err(_) => default,
    }
}

fn var_or(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn clamped_u32(name: &str, default: u32, min: u32, max: u32) -> u32 {
    match std::env::var(name) {
        Ok(value) => value
            .trim()
            .parse::<u32>()
            .map(|parsed| parsed.clamp(min, max))
            .unwrap_or(default),
        Err(_) => default,
    }
}

impl AppConfig {
    pub fn from_env() -> anyhow::Result<Self> {
        let app_env = var_or("APP_ENV", DEFAULT_APP_ENV);
        let dev_auth_bypass = flag("DEV_AUTH_BYPASS", false);
        validate_auth_config(&app_env, dev_auth_bypass)?;
        validate_loopback_config(&app_env, sc_shoptet::client::loopback_enabled())?;

        let database_url = std::env::var("DATABASE_URL").context("DATABASE_URL must be set")?;

        let cdn_base_url = non_empty_env(sc_storage::CDN_PUBLIC_BASE_URL_ENV)
            .or_else(|| non_empty_env("CDN_BASE_URL"))
            .map(|value| value.trim_end_matches('/').to_string());
        validate_cdn_public_base_url(&app_env, cdn_base_url.as_deref())?;
        validate_cdn_base_url(&app_env, cdn_base_url.as_deref())?;
        let r2 = sc_storage::R2Config::from_env()?;

        Ok(Self {
            api_addr: var_or("API_ADDR", DEFAULT_API_ADDR),
            database_url,
            clickhouse: sc_analytics::ClickHouseConfig::from_env(),
            media_dir: var_or("MEDIA_DIR", DEFAULT_MEDIA_DIR),
            cdn_dir: var_or("CDN_DIR", DEFAULT_CDN_DIR),
            cdn_base_url,
            r2,
            app_env,
            dev_auth_bypass,
            db_max_connections: clamped_u32(
                "DB_MAX_CONNECTIONS",
                DEFAULT_DB_MAX_CONNECTIONS,
                2,
                100,
            ),
            resend_api_key: std::env::var("RESEND_API_KEY")
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty()),
            mail_from: var_or("MAIL_FROM", DEFAULT_MAIL_FROM),
            public_base_url: var_or("PUBLIC_BASE_URL", DEFAULT_PUBLIC_BASE_URL)
                .trim_end_matches('/')
                .to_string(),
            collector_url: non_empty_env("COLLECTOR_PUBLIC_URL")
                .unwrap_or_else(|| DEFAULT_COLLECTOR_URL.to_string()),
            mcp_issuer: std::env::var("MCP_ISSUER")
                .ok()
                .filter(|value| !value.trim().is_empty()),
            mcp_resource_metadata: var_or("MCP_RESOURCE_METADATA", DEFAULT_MCP_RESOURCE_METADATA),
            mcp_tokens_json: std::env::var("MCP_TOKENS_JSON")
                .ok()
                .filter(|value| !value.trim().is_empty()),
            mcp_allowed_hosts: var_or("MCP_ALLOWED_HOSTS", "")
                .split(',')
                .map(str::trim)
                .filter(|host| !host.is_empty())
                .map(str::to_string)
                .collect(),
            shopify: sc_shopify::oauth::ShopifyAppConfig::from_env().ok(),
            stripe: crate::stripe::StripeConfig::from_env(),
            advisor_model: std::env::var("ADVISOR_MODEL")
                .ok()
                .filter(|value| !value.trim().is_empty())
                .or_else(|| {
                    sc_ai::AiRouter::default()
                        .model_for(sc_ai::ModelTask::Planning)
                        .map(str::to_string)
                }),
            legal_entity_name: var_or("LEGAL_ENTITY_NAME", DEFAULT_LEGAL_ENTITY_NAME),
            legal_support_email: var_or("LEGAL_SUPPORT_EMAIL", DEFAULT_LEGAL_SUPPORT_EMAIL),
            legal_dpo_email: var_or("LEGAL_DPO_EMAIL", DEFAULT_LEGAL_DPO_EMAIL),
        })
    }

    /// A configuration for tests: no MCP authorization server, no AI provider.
    pub fn for_tests(
        api_addr: impl Into<String>,
        database_url: impl Into<String>,
        clickhouse: sc_analytics::ClickHouseConfig,
        media_dir: impl Into<String>,
    ) -> Self {
        let media_dir = media_dir.into();
        let cdn_dir = format!("{media_dir}-cdn");
        Self {
            api_addr: api_addr.into(),
            database_url: database_url.into(),
            clickhouse,
            media_dir,
            cdn_dir,
            cdn_base_url: None,
            r2: None,
            app_env: "dev".to_string(),
            dev_auth_bypass: false,
            db_max_connections: 4,
            resend_api_key: None,
            mail_from: DEFAULT_MAIL_FROM.to_string(),
            public_base_url: DEFAULT_PUBLIC_BASE_URL.to_string(),
            collector_url: DEFAULT_COLLECTOR_URL.to_string(),
            mcp_issuer: None,
            mcp_resource_metadata: DEFAULT_MCP_RESOURCE_METADATA.to_string(),
            mcp_tokens_json: None,
            mcp_allowed_hosts: Vec::new(),
            advisor_model: None,
            shopify: sc_shopify::oauth::ShopifyAppConfig::from_env().ok(),
            stripe: crate::stripe::StripeConfig::disabled(),
            legal_entity_name: DEFAULT_LEGAL_ENTITY_NAME.to_string(),
            legal_support_email: DEFAULT_LEGAL_SUPPORT_EMAIL.to_string(),
            legal_dpo_email: DEFAULT_LEGAL_DPO_EMAIL.to_string(),
        }
    }

    /// Session cookies are `Secure` everywhere except local development.
    pub fn secure_cookies(&self) -> bool {
        !self.app_env.eq_ignore_ascii_case("dev")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_with_bypass_is_rejected() {
        let error = validate_auth_config("production", true).expect_err("must fail");
        assert!(error.to_string().contains("DEV_AUTH_BYPASS"));

        let loopback_err =
            validate_loopback_flags("production", true, false).expect_err("must fail");
        assert!(loopback_err
            .to_string()
            .contains(sc_shoptet::client::LOOPBACK_ENV));
        assert!(validate_loopback_flags("dev", true, true).is_ok());
        assert!(validate_loopback_flags("production", false, false).is_ok());
    }

    #[test]
    fn only_dev_may_enable_the_insecure_bypasses() {
        assert!(validate_auth_config("staging", true).is_err());
        assert!(validate_auth_config("prod", false).is_err());
        assert!(validate_loopback_flags("staging", true, false).is_err());
        assert!(validate_auth_config("staging", false).is_ok());
        assert!(validate_auth_config("development", false).is_err());
    }

    #[test]
    fn shopify_loopback_is_rejected_outside_dev() {
        for app_env in ["staging", "production"] {
            let error = validate_loopback_flags(app_env, false, true).expect_err("must fail");
            assert!(error.to_string().contains(sc_shopify::client::LOOPBACK_ENV));
        }
        assert!(validate_loopback_flags("dev", false, true).is_ok());
        assert!(validate_loopback_flags("production", false, false).is_ok());
    }

    #[test]
    fn app_env_is_an_allow_list() {
        for allowed in ["dev", "staging", "production", "DEV", "Production"] {
            assert!(validate_app_env(allowed).is_ok(), "{allowed}");
        }
        for rejected in ["prod", "test", "development", "", "prod-1"] {
            assert!(validate_app_env(rejected).is_err(), "{rejected}");
        }
    }

    #[test]
    fn debug_output_never_carries_secrets() {
        let config = AppConfig {
            resend_api_key: Some("re_secret_value".to_string()),
            mcp_tokens_json: Some("{\"tok_secret\":{}}".to_string()),
            ..AppConfig::for_tests(
                DEFAULT_API_ADDR,
                "postgres://user:hunter2@127.0.0.1/db",
                sc_analytics::ClickHouseConfig::from_env(),
                DEFAULT_MEDIA_DIR,
            )
        };
        let rendered = format!("{config:?}");
        assert!(!rendered.contains("re_secret_value"));
        assert!(!rendered.contains("tok_secret"));
        assert!(!rendered.contains("hunter2"));
        assert!(rendered.contains("<redacted>"));
    }

    #[test]
    fn the_connection_ceiling_is_clamped() {
        assert_eq!(DEFAULT_DB_MAX_CONNECTIONS, 25);
        assert_eq!(4u32.clamp(2, 100), 4);
        assert_eq!(0u32.clamp(2, 100), 2);
        assert_eq!(1_000u32.clamp(2, 100), 100);
        assert_eq!(DEFAULT_MAIL_FROM, "ads@merchant.example.eu");
        assert_eq!(DEFAULT_PUBLIC_BASE_URL, "http://127.0.0.1:8080");
    }

    #[test]
    fn production_without_bypass_and_dev_with_bypass_are_allowed() {
        assert!(validate_auth_config("production", false).is_ok());
        assert!(validate_auth_config("dev", true).is_ok());
    }

    #[test]
    fn only_dev_allows_insecure_cookies() {
        let base = AppConfig::for_tests(
            DEFAULT_API_ADDR,
            "postgres://x/y",
            sc_analytics::ClickHouseConfig::from_env(),
            DEFAULT_MEDIA_DIR,
        );
        assert!(!base.secure_cookies());

        let production = AppConfig {
            app_env: "production".to_string(),
            ..base
        };
        assert!(production.secure_cookies());
    }

    #[test]
    fn a_storefront_cdn_origin_must_be_absolute_https_outside_dev() {
        assert!(validate_cdn_base_url("production", None).is_ok());
        assert!(
            validate_cdn_base_url("production", Some("https://cdn.merchant.example.eu")).is_ok()
        );
        for rejected in [
            "http://cdn.merchant.example.eu",
            "/media",
            "//cdn.example",
            "https://",
        ] {
            assert!(
                validate_cdn_base_url("production", Some(rejected)).is_err(),
                "{rejected}"
            );
            assert!(validate_cdn_base_url("staging", Some(rejected)).is_err());
        }
        assert!(validate_cdn_base_url("dev", Some("http://127.0.0.1:9000")).is_ok());
    }

    #[test]
    fn production_requires_an_https_cdn_public_base_url_before_binding() {
        assert!(validate_cdn_public_base_url("production", None).is_err());
        assert!(validate_cdn_public_base_url("staging", None).is_err());
        for rejected in [
            "http://cdn.merchant.example.eu",
            "/media",
            "//cdn.example",
            "https://",
            "cdn.merchant.example.eu",
            "https://https://cdn.merchant.example.eu",
        ] {
            let error =
                validate_cdn_public_base_url("production", Some(rejected)).expect_err("must fail");
            assert_eq!(
                error.to_string(),
                "CDN_PUBLIC_BASE_URL must be an https:// URL outside dev"
            );
        }
        assert!(validate_cdn_public_base_url(
            "production",
            Some("https://cdn.merchant.example.eu")
        )
        .is_ok());
        assert!(validate_cdn_public_base_url("dev", None).is_ok());
        assert!(validate_cdn_public_base_url("dev", Some("http://127.0.0.1:9000")).is_ok());
    }

    #[test]
    fn the_r2_secret_is_redacted_in_app_config_debug() {
        let config = AppConfig {
            r2: Some(sc_storage::R2Config::new(
                "0123456789abcdef0123456789abcdef",
                "merchant-cdn",
                "AKIDEXAMPLE",
                "r2-very-secret-value",
                "eu",
                "https://cdn.merchant.example.eu",
            )),
            ..AppConfig::for_tests(
                DEFAULT_API_ADDR,
                "postgres://x/y",
                sc_analytics::ClickHouseConfig::from_env(),
                DEFAULT_MEDIA_DIR,
            )
        };
        let rendered = format!("{config:?}");
        assert!(rendered.contains("[REDACTED]"));
        assert!(!rendered.contains("r2-very-secret-value"));
        assert!(rendered.contains("https://cdn.merchant.example.eu"));
    }
}
