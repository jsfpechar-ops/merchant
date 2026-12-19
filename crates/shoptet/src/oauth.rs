//! Shoptet OAuth install flow: CSRF state sealing, the install cookie, token refresh and the
//! short-lived API token lifecycle.
//!
//! The `state` parameter travels through Shoptet and back, so it must be both unforgeable and
//! bound to the `(tenant_id, shop_id)` that started the install. It is therefore sealed with the
//! process `TOKEN_ENCRYPTION_KEY` (AES-256-GCM, so tampering is a decryption failure) and compared
//! against the `HttpOnly` cookie in constant time before any code is exchanged.
//!
//! Two credentials exist per install and never mix. The **durable add-on token** (from
//! `POST /api/oauth/token`) is stored encrypted in `connector_installs.encrypted_token` and is
//! sent, as a Bearer credential, to exactly one origin: the shop's own OAuth server
//! (`GET https://<eshop>/action/OAuthServer/getAccessToken`). The **short-lived API token** it
//! mints (30 minutes) is what every `api.myshoptet.com` call carries in `Shoptet-Access-Token`;
//! it is cached encrypted next to the OAuth server URL it was minted against
//! (`crates/db/migrations/0020_shoptet_token_lifecycle.sql`) and reused until near expiry.
//! [`ShoptetTokenManager`] owns that lifecycle: expiry-aware reuse, single-flight renewal, one
//! renewal on `401`, and the process-wide per-token concurrency bound from
//! [`crate::client::acquire_token_slot`].

use crate::client::{
    is_unauthorized, OAuthToken, ShoptetClient, ShoptetError, EXPIRY_SAFETY_SECONDS,
};
use anyhow::Context;
use chrono::{DateTime, Utc};
use sc_core::TenantId;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use subtle::ConstantTimeEq;
use tokio::sync::Mutex;

pub const CSRF_COOKIE: &str = "sc_shoptet_oauth_state";
pub const CSRF_COOKIE_PATH: &str = "/connectors/shoptet";
pub const CSRF_TTL_SECONDS: i64 = 600;

pub const STATE_VERSION: &str = "v1";

/// The `sendPayload` value that makes a delivery carry the complete entity.
pub const SEND_PAYLOAD_FULL: &str = "full";

pub const JOB_FINISHED_EVENT: &str = "job:finished";
pub const UNINSTALL_EVENT: &str = "addon:uninstall";

/// One row of the `POST /api/webhooks` registration batch.
///
/// `send_payload` is `Some("full")` exactly where Shoptet supports it: a full delivery lets the
/// webhook route apply the change inline instead of spending a second API call, which is what keeps
/// the acknowledgement inside Shoptet's 4-second budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WebhookSpec {
    pub event: &'static str,
    pub send_payload: Option<&'static str>,
}

/// The eleven official Shoptet events the installer registers.
///
/// `job:finished` **must** stay first: Shoptet answers `GET /api/products/snapshot` with `403`
/// unless that event is active for the shop, so the async snapshot flow depends on it being part of
/// the very first batch. `stock:soldOut` / `stock:inStock` never existed and must never appear here;
/// real stock changes arrive as `stock:movement` and `stock:massMovement`.
pub const WEBHOOK_SPECS: [WebhookSpec; 11] = [
    WebhookSpec {
        event: JOB_FINISHED_EVENT,
        send_payload: None,
    },
    WebhookSpec {
        event: "product:create",
        send_payload: Some(SEND_PAYLOAD_FULL),
    },
    WebhookSpec {
        event: "product:update",
        send_payload: Some(SEND_PAYLOAD_FULL),
    },
    WebhookSpec {
        event: "product:massUpdate",
        send_payload: None,
    },
    WebhookSpec {
        event: "product:delete",
        send_payload: None,
    },
    WebhookSpec {
        event: "product:massDelete",
        send_payload: None,
    },
    WebhookSpec {
        event: "stock:movement",
        send_payload: Some(SEND_PAYLOAD_FULL),
    },
    WebhookSpec {
        event: "stock:massMovement",
        send_payload: Some(SEND_PAYLOAD_FULL),
    },
    WebhookSpec {
        event: "order:create",
        send_payload: Some(SEND_PAYLOAD_FULL),
    },
    WebhookSpec {
        event: "order:update",
        send_payload: Some(SEND_PAYLOAD_FULL),
    },
    WebhookSpec {
        event: UNINSTALL_EVENT,
        send_payload: None,
    },
];

/// The registered event names, in registration order (`job:finished` first).
pub fn webhook_events() -> Vec<&'static str> {
    WEBHOOK_SPECS.iter().map(|spec| spec.event).collect()
}

/// Shoptet's own XML product export, recorded so the legacy `feed.rs` reader still has a URL when
/// the snapshot flow is unavailable (offline shops, local fixtures).
pub fn catalog_feed_url(shop_domain: &str) -> anyhow::Result<String> {
    let domain = shop_domain.trim().trim_end_matches('/');
    if domain.is_empty() || domain.contains('/') || domain.contains(' ') {
        anyhow::bail!("a Shoptet shop domain must be a bare host name");
    }
    let url = format!("https://{domain}/export/products.xml");
    sc_core::ad_rules::validate_safe_href(&url)?;
    Ok(url)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstallBinding {
    pub tenant_id: i64,
    pub shop_id: i64,
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn decode_hex(raw: &str) -> anyhow::Result<Vec<u8>> {
    let text = raw.trim();
    if text.is_empty() || !text.len().is_multiple_of(2) {
        anyhow::bail!("the OAuth state token is not valid hex");
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(text.len() / 2);
    for pair in bytes.chunks(2) {
        let hi = (pair[0] as char)
            .to_digit(16)
            .ok_or_else(|| anyhow::anyhow!("the OAuth state token is not valid hex"))?;
        let lo = (pair[1] as char)
            .to_digit(16)
            .ok_or_else(|| anyhow::anyhow!("the OAuth state token is not valid hex"))?;
        out.push(((hi << 4) | lo) as u8);
    }
    Ok(out)
}

/// Seals `(tenant_id, shop_id)` with the process key; the result is cookie-safe hex.
pub fn seal_install_state(key: &[u8; 32], binding: InstallBinding) -> anyhow::Result<String> {
    if binding.tenant_id <= 0 || binding.shop_id <= 0 {
        anyhow::bail!("an OAuth install must be bound to a tenant and a shop");
    }
    let issued_at = Utc::now().timestamp();
    let plaintext = format!(
        "{STATE_VERSION}:{}:{}:{issued_at}",
        binding.tenant_id, binding.shop_id
    );
    let envelope = sc_db::crypto::encrypt_secret(key, plaintext.as_bytes())
        .context("seal the Shoptet OAuth state")?;
    Ok(encode_hex(&envelope))
}

/// Reverses [`seal_install_state`] and rejects a state older than [`CSRF_TTL_SECONDS`].
pub fn open_install_state(
    key: &[u8; 32],
    state: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<InstallBinding> {
    let envelope = decode_hex(state)?;
    let plaintext = sc_db::crypto::decrypt_secret(key, &envelope)
        .context("the Shoptet OAuth state was not issued by this server")?;
    let text = String::from_utf8(plaintext).context("the Shoptet OAuth state is not UTF-8")?;
    let mut parts = text.split(':');
    let version = parts.next().unwrap_or_default();
    if version != STATE_VERSION {
        anyhow::bail!("unsupported Shoptet OAuth state version `{version}`");
    }
    let tenant_id = parts
        .next()
        .and_then(|value| value.parse::<i64>().ok())
        .ok_or_else(|| anyhow::anyhow!("the Shoptet OAuth state has no tenant"))?;
    let shop_id = parts
        .next()
        .and_then(|value| value.parse::<i64>().ok())
        .ok_or_else(|| anyhow::anyhow!("the Shoptet OAuth state has no shop"))?;
    let issued_at = parts
        .next()
        .and_then(|value| value.parse::<i64>().ok())
        .ok_or_else(|| anyhow::anyhow!("the Shoptet OAuth state has no timestamp"))?;
    if parts.next().is_some() {
        anyhow::bail!("the Shoptet OAuth state has trailing data");
    }
    if (now.timestamp() - issued_at).abs() > CSRF_TTL_SECONDS {
        anyhow::bail!("the Shoptet OAuth state has expired");
    }
    Ok(InstallBinding { tenant_id, shop_id })
}

/// Constant-time comparison of the `state` query parameter with the cookie that issued it.
pub fn state_matches(cookie: &str, provided: &str) -> bool {
    let expected = cookie.trim().as_bytes();
    let actual = provided.trim().as_bytes();
    if expected.is_empty() || expected.len() != actual.len() {
        return false;
    }
    expected.ct_eq(actual).into()
}

pub fn install_cookie(value: &str, secure: bool) -> String {
    let mut cookie = format!(
        "{CSRF_COOKIE}={value}; Path={CSRF_COOKIE_PATH}; HttpOnly; SameSite=Lax; \
         Max-Age={CSRF_TTL_SECONDS}"
    );
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

pub fn cleared_install_cookie(secure: bool) -> String {
    let mut cookie =
        format!("{CSRF_COOKIE}=; Path={CSRF_COOKIE_PATH}; HttpOnly; SameSite=Lax; Max-Age=0");
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

/// Reads the sealed state cookie back out of a `Cookie` header value.
pub fn install_state_from_cookie(raw_cookie_header: &str) -> Option<String> {
    raw_cookie_header.split(';').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        if name.trim() != CSRF_COOKIE {
            return None;
        }
        let value = value.trim();
        if value.is_empty() {
            None
        } else {
            Some(value.to_string())
        }
    })
}

/// Derives the webhook endpoint from the registered redirect URI's origin, so the API needs no
/// extra public-base-URL setting and the two can never disagree about the host.
pub fn webhook_callback_url(redirect_uri: &str) -> anyhow::Result<String> {
    let trimmed = redirect_uri.trim();
    let (scheme, rest) = match trimmed.strip_prefix("https://") {
        Some(rest) => ("https", rest),
        None if crate::client::loopback_enabled() && crate::client::is_loopback_http(trimmed) => {
            ("http", trimmed.strip_prefix("http://").unwrap_or(trimmed))
        }
        None => anyhow::bail!("the Shoptet redirect URI must use https"),
    };
    let authority = rest
        .split(['/', '?', '#'])
        .next()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow::anyhow!("the Shoptet redirect URI has no host"))?;
    Ok(format!(
        "{scheme}://{authority}{}",
        crate::webhooks::WEBHOOK_PATH
    ))
}

/// Stores the encrypted `signatureKey` that `POST /api/webhooks/renew-signature-key` returned.
///
/// It lives in `catalog_feeds.encrypted_hmac_key`, the one tenant-scoped secret column the webhook
/// route already reads before it verifies a signature. The row is created when the shop has none,
/// because a fresh Shoptet install has no feed row yet and a webhook that cannot find its key would
/// answer `401` forever.
pub async fn store_encrypted_signature_key(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    shop_domain: &str,
    encrypted: &[u8],
) -> anyhow::Result<()> {
    if encrypted.is_empty() {
        anyhow::bail!("the encrypted Shoptet signature key must not be empty");
    }
    let feed_url = catalog_feed_url(shop_domain)?;
    let mut tx = sc_db::begin_tenant_tx(pool, tenant_id).await?;
    sqlx::query(
        "INSERT INTO catalog_feeds (shop_id, tenant_id, feed_url, lang, feed_format, \
         encrypted_hmac_key) \
         VALUES ($1, $2, $3, 'cs', 'shoptet', $4) \
         ON CONFLICT (shop_id) DO UPDATE SET \
           encrypted_hmac_key = EXCLUDED.encrypted_hmac_key, updated_at = NOW()",
    )
    .bind(shop_id)
    .bind(tenant_id.as_i64())
    .bind(&feed_url)
    .bind(encrypted)
    .execute(&mut *tx)
    .await
    .context("store the Shoptet webhook signature key")?;
    tx.commit()
        .await
        .context("commit the Shoptet webhook signature key")?;
    Ok(())
}

/// The decrypted credential record of one Shoptet install. Plaintext exists only inside the
/// process between the store and the outbound call; the Postgres store encrypts every secret
/// column at rest and never logs it.
#[derive(Debug, Clone, Default)]
pub(crate) struct InstallCredentials {
    /// The durable add-on token. Never sent to `api.myshoptet.com`.
    pub durable_addon_token: Option<String>,
    /// The OAuth server URL the durable token is exchanged at (`https://<eshop>`).
    pub oauth_server_url: Option<String>,
    /// The cached short-lived API token and the (already safety-margined) expiry minted with it.
    pub cached_api_token: Option<String>,
    pub cached_api_token_expires_at: Option<DateTime<Utc>>,
}

/// Persistence seam for the install credentials, so the token lifecycle is testable without a
/// live Postgres. The production implementation encrypts every secret with the process
/// `TOKEN_ENCRYPTION_KEY`.
#[async_trait::async_trait]
pub(crate) trait InstallCredentialStore: Send + Sync {
    /// `Ok(None)` when the shop never installed the add-on.
    async fn load(
        &self,
        tenant_id: TenantId,
        shop_id: i64,
    ) -> anyhow::Result<Option<InstallCredentials>>;
    async fn save_api_token(
        &self,
        tenant_id: TenantId,
        shop_id: i64,
        token: &str,
        expires_at: DateTime<Utc>,
    ) -> anyhow::Result<()>;
    /// Clears the cached API token only when it still matches `expected_token`, so a late `401`
    /// for an older token never wipes a renewal another task just stored.
    async fn clear_api_token(
        &self,
        tenant_id: TenantId,
        shop_id: i64,
        expected_token: &str,
    ) -> anyhow::Result<()>;
    async fn clear_api_token_unconditionally(
        &self,
        tenant_id: TenantId,
        shop_id: i64,
    ) -> anyhow::Result<()>;
    async fn save_oauth_server_url(
        &self,
        tenant_id: TenantId,
        shop_id: i64,
        url: &str,
    ) -> anyhow::Result<()>;
    /// The shop's first stored domain, the fallback OAuth server host for installs that predate
    /// the `oauth_server_url` column.
    async fn primary_shop_domain(
        &self,
        tenant_id: TenantId,
        shop_id: i64,
    ) -> anyhow::Result<Option<String>>;
}

#[derive(Debug, sqlx::FromRow)]
struct CredentialRow {
    encrypted_token: Option<Vec<u8>>,
    oauth_server_url: Option<String>,
    encrypted_api_token: Option<Vec<u8>>,
    api_token_expires_at: Option<DateTime<Utc>>,
}

fn decrypt_credential(encrypted: &[u8]) -> anyhow::Result<String> {
    let plaintext =
        sc_db::crypto::decrypt_with_env_key(encrypted).context("decrypt a Shoptet credential")?;
    let token = String::from_utf8(plaintext).context("a Shoptet credential is not UTF-8")?;
    let trimmed = token.trim();
    if trimmed.is_empty() {
        anyhow::bail!("a stored Shoptet credential was empty");
    }
    Ok(trimmed.to_string())
}

/// The production store: tenant-scoped transactions, runtime-bound parameters, and every secret
/// column AEAD-encrypted with the process key.
pub(crate) struct PostgresCredentialStore {
    pool: PgPool,
}

#[async_trait::async_trait]
impl InstallCredentialStore for PostgresCredentialStore {
    async fn load(
        &self,
        tenant_id: TenantId,
        shop_id: i64,
    ) -> anyhow::Result<Option<InstallCredentials>> {
        let mut tx = sc_db::begin_tenant_tx(&self.pool, tenant_id).await?;
        let row = sqlx::query_as::<_, CredentialRow>(
            "SELECT encrypted_token, oauth_server_url, encrypted_api_token, api_token_expires_at \
             FROM connector_installs \
             WHERE tenant_id = $1 AND shop_id = $2 AND platform = 'shoptet'",
        )
        .bind(tenant_id.as_i64())
        .bind(shop_id)
        .fetch_optional(&mut *tx)
        .await
        .context("load the Shoptet install credentials")?;
        tx.commit()
            .await
            .context("commit the Shoptet credential read")?;
        let Some(row) = row else {
            return Ok(None);
        };
        Ok(Some(InstallCredentials {
            durable_addon_token: row
                .encrypted_token
                .as_deref()
                .map(decrypt_credential)
                .transpose()?,
            oauth_server_url: row.oauth_server_url,
            cached_api_token: row
                .encrypted_api_token
                .as_deref()
                .map(decrypt_credential)
                .transpose()?,
            cached_api_token_expires_at: row.api_token_expires_at,
        }))
    }

    async fn save_api_token(
        &self,
        tenant_id: TenantId,
        shop_id: i64,
        token: &str,
        expires_at: DateTime<Utc>,
    ) -> anyhow::Result<()> {
        let encrypted = sc_db::crypto::encrypt_with_env_key(token.as_bytes())
            .context("encrypt the Shoptet API token")?;
        let mut tx = sc_db::begin_tenant_tx(&self.pool, tenant_id).await?;
        sqlx::query(
            "UPDATE connector_installs SET encrypted_api_token = $3, api_token_expires_at = $4 \
             WHERE tenant_id = $1 AND shop_id = $2 AND platform = 'shoptet'",
        )
        .bind(tenant_id.as_i64())
        .bind(shop_id)
        .bind(encrypted)
        .bind(expires_at)
        .execute(&mut *tx)
        .await
        .context("cache the Shoptet API token")?;
        tx.commit()
            .await
            .context("commit the Shoptet API token cache")?;
        Ok(())
    }

    async fn clear_api_token(
        &self,
        tenant_id: TenantId,
        shop_id: i64,
        expected_token: &str,
    ) -> anyhow::Result<()> {
        let mut tx = sc_db::begin_tenant_tx(&self.pool, tenant_id).await?;
        let stored: Option<Vec<u8>> = sqlx::query_scalar(
            "SELECT encrypted_api_token FROM connector_installs \
             WHERE tenant_id = $1 AND shop_id = $2 AND platform = 'shoptet' FOR UPDATE",
        )
        .bind(tenant_id.as_i64())
        .bind(shop_id)
        .fetch_optional(&mut *tx)
        .await
        .context("lock the cached Shoptet API token")?
        .flatten();
        if let Some(encrypted) = stored {
            let still_current = decrypt_credential(&encrypted)
                .map(|token| token == expected_token)
                .unwrap_or(false);
            if still_current {
                sqlx::query(
                    "UPDATE connector_installs SET encrypted_api_token = NULL, \
                     api_token_expires_at = NULL \
                     WHERE tenant_id = $1 AND shop_id = $2 AND platform = 'shoptet'",
                )
                .bind(tenant_id.as_i64())
                .bind(shop_id)
                .execute(&mut *tx)
                .await
                .context("clear the rejected Shoptet API token")?;
            }
        }
        tx.commit()
            .await
            .context("commit the Shoptet API token clearance")?;
        Ok(())
    }

    async fn clear_api_token_unconditionally(
        &self,
        tenant_id: TenantId,
        shop_id: i64,
    ) -> anyhow::Result<()> {
        let mut tx = sc_db::begin_tenant_tx(&self.pool, tenant_id).await?;
        sqlx::query(
            "UPDATE connector_installs SET encrypted_api_token = NULL, api_token_expires_at = NULL \
             WHERE tenant_id = $1 AND shop_id = $2 AND platform = 'shoptet'",
        )
        .bind(tenant_id.as_i64())
        .bind(shop_id)
        .execute(&mut *tx)
        .await
        .context("wipe the cached Shoptet API token")?;
        tx.commit()
            .await
            .context("commit the Shoptet API token wipe")?;
        Ok(())
    }

    async fn save_oauth_server_url(
        &self,
        tenant_id: TenantId,
        shop_id: i64,
        url: &str,
    ) -> anyhow::Result<()> {
        let mut tx = sc_db::begin_tenant_tx(&self.pool, tenant_id).await?;
        let affected = sqlx::query(
            "UPDATE connector_installs SET oauth_server_url = $3 \
             WHERE tenant_id = $1 AND shop_id = $2 AND platform = 'shoptet'",
        )
        .bind(tenant_id.as_i64())
        .bind(shop_id)
        .bind(url)
        .execute(&mut *tx)
        .await
        .context("store the Shoptet OAuth server URL")?
        .rows_affected();
        if affected == 0 {
            anyhow::bail!("no Shoptet install row for shop {shop_id}");
        }
        tx.commit()
            .await
            .context("commit the Shoptet OAuth server URL")?;
        Ok(())
    }

    async fn primary_shop_domain(
        &self,
        tenant_id: TenantId,
        shop_id: i64,
    ) -> anyhow::Result<Option<String>> {
        let mut tx = sc_db::begin_tenant_tx(&self.pool, tenant_id).await?;
        let domain: Option<String> = sqlx::query_scalar(
            "SELECT domain FROM shop_domains WHERE tenant_id = $1 AND shop_id = $2 \
             ORDER BY id LIMIT 1",
        )
        .bind(tenant_id.as_i64())
        .bind(shop_id)
        .fetch_optional(&mut *tx)
        .await
        .context("load the Shoptet shop domain")?;
        tx.commit()
            .await
            .context("commit the Shoptet shop domain read")?;
        Ok(domain)
    }
}

/// Stores the partner-verified OAuth server URL of one install. Called when the install starts
/// (merchant-supplied e-shop domain) and again from the callback with the authoritative domain
/// Shoptet returned in the shop info.
pub async fn store_oauth_server_url(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    oauth_server_url: &str,
) -> anyhow::Result<()> {
    let url = crate::client::require_oauth_server_url(oauth_server_url)?;
    PostgresCredentialStore { pool: pool.clone() }
        .save_oauth_server_url(tenant_id, shop_id, &url)
        .await
}

/// Forgets the cached short-lived API token of an install during uninstall teardown. The durable
/// credential itself is wiped by the install state machine.
pub async fn wipe_cached_api_token(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
) -> anyhow::Result<()> {
    PostgresCredentialStore { pool: pool.clone() }
        .clear_api_token_unconditionally(tenant_id, shop_id)
        .await
}

/// In-memory credential store for the scripted tests: no Postgres, no crypto, and counters that
/// assert how often the persistent cache was written or cleared.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct MemoryCredentialStore {
    credentials: std::sync::Mutex<HashMap<(i64, i64), InstallCredentials>>,
    shop_domains: std::sync::Mutex<HashMap<(i64, i64), String>>,
    pub save_calls: std::sync::Mutex<usize>,
    pub clear_calls: std::sync::Mutex<usize>,
}

#[cfg(test)]
impl MemoryCredentialStore {
    pub(crate) fn seed(&self, tenant_id: i64, shop_id: i64, credentials: InstallCredentials) {
        let mut rows = self.credentials.lock().expect("lock credentials");
        rows.insert((tenant_id, shop_id), credentials);
    }
}

#[cfg(test)]
#[async_trait::async_trait]
impl InstallCredentialStore for MemoryCredentialStore {
    async fn load(
        &self,
        tenant_id: TenantId,
        shop_id: i64,
    ) -> anyhow::Result<Option<InstallCredentials>> {
        let rows = self.credentials.lock().expect("lock credentials");
        Ok(rows.get(&(tenant_id.as_i64(), shop_id)).cloned())
    }

    async fn save_api_token(
        &self,
        tenant_id: TenantId,
        shop_id: i64,
        token: &str,
        expires_at: DateTime<Utc>,
    ) -> anyhow::Result<()> {
        *self.save_calls.lock().expect("lock counter") += 1;
        let mut rows = self.credentials.lock().expect("lock credentials");
        if let Some(row) = rows.get_mut(&(tenant_id.as_i64(), shop_id)) {
            row.cached_api_token = Some(token.to_string());
            row.cached_api_token_expires_at = Some(expires_at);
        }
        Ok(())
    }

    async fn clear_api_token(
        &self,
        tenant_id: TenantId,
        shop_id: i64,
        expected_token: &str,
    ) -> anyhow::Result<()> {
        *self.clear_calls.lock().expect("lock counter") += 1;
        let mut rows = self.credentials.lock().expect("lock credentials");
        if let Some(row) = rows.get_mut(&(tenant_id.as_i64(), shop_id)) {
            if row.cached_api_token.as_deref() == Some(expected_token) {
                row.cached_api_token = None;
                row.cached_api_token_expires_at = None;
            }
        }
        Ok(())
    }

    async fn clear_api_token_unconditionally(
        &self,
        tenant_id: TenantId,
        shop_id: i64,
    ) -> anyhow::Result<()> {
        let mut rows = self.credentials.lock().expect("lock credentials");
        if let Some(row) = rows.get_mut(&(tenant_id.as_i64(), shop_id)) {
            row.cached_api_token = None;
            row.cached_api_token_expires_at = None;
        }
        Ok(())
    }

    async fn save_oauth_server_url(
        &self,
        tenant_id: TenantId,
        shop_id: i64,
        url: &str,
    ) -> anyhow::Result<()> {
        let mut rows = self.credentials.lock().expect("lock credentials");
        if let Some(row) = rows.get_mut(&(tenant_id.as_i64(), shop_id)) {
            row.oauth_server_url = Some(url.to_string());
        }
        Ok(())
    }

    async fn primary_shop_domain(
        &self,
        tenant_id: TenantId,
        shop_id: i64,
    ) -> anyhow::Result<Option<String>> {
        let domains = self.shop_domains.lock().expect("lock domains");
        Ok(domains.get(&(tenant_id.as_i64(), shop_id)).cloned())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct InstallKey {
    tenant_id: i64,
    shop_id: i64,
}

#[derive(Debug, Clone)]
struct CachedApiToken {
    token: String,
    /// The expiry minted with the token (already safety-margined once); reuse additionally
    /// requires a full safety window on top of it.
    expires_at: DateTime<Utc>,
}

/// Process-wide single-flight locks, one per install. API routes build a fresh manager per
/// request, so the renewal mutex lives outside any single manager: concurrent requests and
/// tasks share one exchange instead of each minting their own token.
static RENEWAL_LOCKS: LazyLock<Mutex<HashMap<InstallKey, Arc<Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

async fn renewal_lock(key: InstallKey) -> Arc<Mutex<()>> {
    let mut locks = RENEWAL_LOCKS.lock().await;
    locks
        .entry(key)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// Resolves the OAuth server URL a durable token is exchanged at: the stored partner-verified
/// URL first, then the shop's stored domain (installs that predate the column), and an explicit
/// reconnect error when neither exists. The exchange call re-validates the URL before use.
fn resolve_oauth_server_url(
    stored: Option<&str>,
    shop_domain: Option<String>,
) -> anyhow::Result<String> {
    if let Some(url) = stored.map(str::trim).filter(|url| !url.is_empty()) {
        return Ok(url.to_string());
    }
    match shop_domain {
        Some(domain) => crate::client::oauth_server_url_for_domain(&domain),
        None => Err(ShoptetError::ReconnectRequired.into()),
    }
}

/// The shared Shoptet token lifecycle: every `api.myshoptet.com` call in the connector goes
/// through this manager, so the short-lived token is reused until near expiry, renewed under a
/// single flight, renewed at most once on `401`, and every call runs under the process-wide
/// per-token concurrency bound. The durable add-on token never leaves the OAuth server.
#[derive(Clone)]
pub struct ShoptetTokenManager {
    client: Arc<ShoptetClient>,
    store: Arc<dyn InstallCredentialStore>,
    cache: Arc<Mutex<HashMap<InstallKey, CachedApiToken>>>,
}

impl ShoptetTokenManager {
    pub fn new(pool: PgPool, client: ShoptetClient) -> Self {
        Self {
            client: Arc::new(client),
            store: Arc::new(PostgresCredentialStore { pool }),
            cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_store(
        store: Arc<dyn InstallCredentialStore>,
        client: ShoptetClient,
    ) -> Self {
        Self {
            client: Arc::new(client),
            store,
            cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn client(&self) -> &Arc<ShoptetClient> {
        &self.client
    }

    /// Returns a usable short-lived API token for the install, minting one through
    /// `exchange_addon_token` when nothing valid is cached.
    ///
    /// `Ok(None)` means the shop never installed the add-on; an install whose durable credential
    /// is gone, underivable or rejected fails with [`ShoptetError::ReconnectRequired`] so the
    /// merchant gets an explicit reconnect instead of a silent failure.
    pub async fn api_token(
        &self,
        tenant_id: TenantId,
        shop_id: i64,
    ) -> anyhow::Result<Option<String>> {
        let key = InstallKey {
            tenant_id: tenant_id.as_i64(),
            shop_id,
        };
        if let Some(token) = self.fresh_cached_token(key, tenant_id, shop_id).await? {
            return Ok(Some(token));
        }
        let lock = renewal_lock(key).await;
        let _guard = lock.lock().await;
        // Double-checked: the task that held the flight before us may have just renewed.
        if let Some(token) = self.fresh_cached_token(key, tenant_id, shop_id).await? {
            return Ok(Some(token));
        }
        self.renew(key, tenant_id, shop_id).await
    }

    /// The in-memory cache, then the encrypted database cache, each honoured only while the token
    /// stays outside the expiry safety window on top of the margin already subtracted at mint
    /// time, so a long request never carries a nearly-expired credential.
    /// `Ok(None)` when nothing usable is cached.
    async fn fresh_cached_token(
        &self,
        key: InstallKey,
        tenant_id: TenantId,
        shop_id: i64,
    ) -> anyhow::Result<Option<String>> {
        let reuse_before = Utc::now() + chrono::Duration::seconds(EXPIRY_SAFETY_SECONDS);
        {
            let cache = self.cache.lock().await;
            if let Some(cached) = cache.get(&key) {
                if cached.expires_at > reuse_before {
                    return Ok(Some(cached.token.clone()));
                }
            }
        }
        let Some(credentials) = self.store.load(tenant_id, shop_id).await? else {
            return Ok(None);
        };
        if let (Some(token), Some(expires_at)) = (
            credentials.cached_api_token,
            credentials.cached_api_token_expires_at,
        ) {
            if expires_at > reuse_before {
                self.remember(key, token.clone(), expires_at).await;
                return Ok(Some(token));
            }
        }
        Ok(None)
    }

    async fn remember(&self, key: InstallKey, token: String, expires_at: DateTime<Utc>) {
        let mut cache = self.cache.lock().await;
        cache.insert(key, CachedApiToken { token, expires_at });
    }

    /// Mints a fresh short-lived token from the durable add-on credential. Runs under the
    /// per-install flight lock; a rejected exchange means the add-on must be reconnected.
    async fn renew(
        &self,
        key: InstallKey,
        tenant_id: TenantId,
        shop_id: i64,
    ) -> anyhow::Result<Option<String>> {
        let Some(credentials) = self.store.load(tenant_id, shop_id).await? else {
            return Ok(None);
        };
        let Some(durable_token) = credentials.durable_addon_token.as_deref() else {
            return Err(ShoptetError::ReconnectRequired.into());
        };
        let server_url = resolve_oauth_server_url(
            credentials.oauth_server_url.as_deref(),
            self.store.primary_shop_domain(tenant_id, shop_id).await?,
        )?;
        let minted = match self
            .client
            .exchange_addon_token_at(&server_url, durable_token)
            .await
        {
            Ok(token) => token,
            Err(error)
                if matches!(
                    error.downcast_ref::<ShoptetError>(),
                    Some(ShoptetError::Upstream { status: 401 | 403 })
                ) =>
            {
                tracing::warn!(
                    shop_id,
                    "the Shoptet OAuth server rejected the add-on token; reconnect required"
                );
                return Err(ShoptetError::ReconnectRequired.into());
            }
            Err(error) => return Err(error),
        };
        // The persistent cache is an optimisation across processes and requests; a hiccup there
        // must not fail an otherwise valid call, so it is best-effort and never logs the token.
        if let Err(error) = self
            .store
            .save_api_token(tenant_id, shop_id, &minted.access_token, minted.expires_at)
            .await
        {
            tracing::warn!(shop_id, %error, "could not cache the minted Shoptet API token");
        }
        self.remember(key, minted.access_token.clone(), minted.expires_at)
            .await;
        Ok(Some(minted.access_token))
    }

    /// Drops the token a `401` rejected — only where it is still the stored one, so a late `401`
    /// never wipes a renewal another task just completed. Best-effort by design.
    pub async fn invalidate(&self, tenant_id: TenantId, shop_id: i64, rejected_token: &str) {
        let key = InstallKey {
            tenant_id: tenant_id.as_i64(),
            shop_id,
        };
        {
            let mut cache = self.cache.lock().await;
            if cache
                .get(&key)
                .is_some_and(|cached| cached.token == rejected_token)
            {
                cache.remove(&key);
            }
        }
        if let Err(error) = self
            .store
            .clear_api_token(tenant_id, shop_id, rejected_token)
            .await
        {
            tracing::warn!(shop_id, %error, "could not clear the rejected Shoptet API token");
        }
    }

    /// Runs one authenticated `api.myshoptet.com` call with the short-lived token, renewing it at
    /// most once when the API answers `401`. `Ok(None)` means the shop has no usable install.
    pub async fn call_api<T, F, Fut>(
        &self,
        tenant_id: TenantId,
        shop_id: i64,
        call: F,
    ) -> anyhow::Result<Option<T>>
    where
        T: Send,
        F: Fn(Arc<ShoptetClient>, String) -> Fut + Send,
        Fut: std::future::Future<Output = anyhow::Result<T>> + Send,
    {
        let Some(token) = self.api_token(tenant_id, shop_id).await? else {
            return Ok(None);
        };
        let client = Arc::clone(&self.client);
        match call(Arc::clone(&client), token.clone()).await {
            Ok(value) => Ok(Some(value)),
            Err(error) if is_unauthorized(&error) => {
                tracing::info!(
                    shop_id,
                    "the Shoptet API rejected the cached token; renewing it once"
                );
                self.invalidate(tenant_id, shop_id, &token).await;
                let Some(fresh) = self.api_token(tenant_id, shop_id).await? else {
                    return Ok(None);
                };
                call(client, fresh).await.map(Some)
            }
            Err(error) => Err(error),
        }
    }
}

impl ShoptetClient {
    /// Exchanges a stored refresh token for a new access token. The plaintext refresh token only
    /// ever exists in memory between decryption and this call.
    pub async fn refresh_access_token(&self, refresh_token: &str) -> anyhow::Result<OAuthToken> {
        let refresh_token = refresh_token.trim();
        if refresh_token.is_empty() {
            anyhow::bail!("a refresh token is required");
        }
        let form = format!(
            "grant_type=refresh_token&refresh_token={}&client_id={}&client_secret={}",
            crate::client::encode_query_value(refresh_token),
            crate::client::encode_query_value(self.config().client_id.trim()),
            crate::client::encode_query_value(self.config().client_secret.trim())
        );
        self.token_request(form).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn key() -> [u8; 32] {
        let mut key = [3u8; 32];
        key[0] = 9;
        key
    }

    #[test]
    fn the_registration_batch_matches_shoptets_spec() {
        assert_eq!(WEBHOOK_SPECS.len(), 11);
        assert_eq!(
            WEBHOOK_SPECS[0].event, JOB_FINISHED_EVENT,
            "job:finished must be registered first or /api/products/snapshot answers 403"
        );
        assert!(WEBHOOK_SPECS
            .iter()
            .any(|spec| spec.event == UNINSTALL_EVENT));

        let full: Vec<&str> = WEBHOOK_SPECS
            .iter()
            .filter(|spec| spec.send_payload == Some(SEND_PAYLOAD_FULL))
            .map(|spec| spec.event)
            .collect();
        assert_eq!(
            full,
            vec![
                "product:create",
                "product:update",
                "stock:movement",
                "stock:massMovement",
                "order:create",
                "order:update",
            ],
            "product, stock and order deliveries all carry the full entity"
        );

        let events = webhook_events();
        assert_eq!(events.len(), 11);
        assert!(
            !events
                .iter()
                .any(|event| *event == "stock:soldOut" || *event == "stock:inStock"),
            "Shoptet has no such events, so they must never be registered"
        );
        let mut sorted = events.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), events.len(), "no duplicated webhook event");
    }

    #[test]
    fn the_legacy_xml_export_url_is_derived_from_the_shop_domain() {
        assert_eq!(
            catalog_feed_url("shop.example.cz").expect("feed url"),
            "https://shop.example.cz/export/products.xml"
        );
        assert_eq!(
            catalog_feed_url(" shop.example.cz/ ").expect("feed url"),
            "https://shop.example.cz/export/products.xml"
        );
        assert!(catalog_feed_url("").is_err());
        assert!(catalog_feed_url("shop.example.cz/other").is_err());
    }

    #[test]
    fn sealed_state_round_trips_and_is_bound_to_tenant_and_shop() {
        let binding = InstallBinding {
            tenant_id: 11,
            shop_id: 22,
        };
        let sealed = seal_install_state(&key(), binding).expect("seal");
        assert!(sealed.chars().all(|ch| ch.is_ascii_hexdigit()));
        assert_eq!(
            open_install_state(&key(), &sealed, Utc::now()).ok(),
            Some(binding)
        );

        let mut other_key = key();
        other_key[1] = 4;
        assert!(open_install_state(&other_key, &sealed, Utc::now()).is_err());
        assert!(open_install_state(&key(), "", Utc::now()).is_err());
        assert!(open_install_state(&key(), "zz", Utc::now()).is_err());
        assert!(seal_install_state(
            &key(),
            InstallBinding {
                tenant_id: 0,
                shop_id: 1
            }
        )
        .is_err());
    }

    #[test]
    fn stale_or_tampered_state_is_rejected() {
        let sealed = seal_install_state(
            &key(),
            InstallBinding {
                tenant_id: 1,
                shop_id: 2,
            },
        )
        .expect("seal");
        let later = Utc::now() + Duration::seconds(CSRF_TTL_SECONDS + 5);
        assert!(open_install_state(&key(), &sealed, later).is_err());

        let mut tampered = sealed.clone();
        let last = tampered.pop().unwrap_or('0');
        tampered.push(if last == '0' { '1' } else { '0' });
        assert!(open_install_state(&key(), &tampered, Utc::now()).is_err());
    }

    #[test]
    fn state_comparison_is_exact_and_empty_safe() {
        assert!(state_matches("abc", "abc"));
        assert!(state_matches(" abc ", "abc"));
        assert!(!state_matches("abc", "abd"));
        assert!(!state_matches("abc", "abcd"));
        assert!(!state_matches("", ""));
        assert!(!state_matches("abc", ""));
    }

    #[test]
    fn cookies_are_http_only_same_site_lax_and_scoped() {
        let cookie = install_cookie("deadbeef", true);
        assert!(cookie.contains("HttpOnly"));
        assert!(cookie.contains("SameSite=Lax"));
        assert!(cookie.contains(&format!("Path={CSRF_COOKIE_PATH}")));
        assert!(cookie.contains(&format!("Max-Age={CSRF_TTL_SECONDS}")));
        assert!(cookie.contains("; Secure"));
        assert!(!install_cookie("deadbeef", false).contains("Secure"));
        assert!(cleared_install_cookie(true).contains("Max-Age=0"));
    }

    #[test]
    fn the_state_cookie_is_found_among_others() {
        assert_eq!(
            install_state_from_cookie("a=1; sc_shoptet_oauth_state=abc; b=2").as_deref(),
            Some("abc")
        );
        assert_eq!(install_state_from_cookie("a=1"), None);
        assert_eq!(install_state_from_cookie("sc_shoptet_oauth_state="), None);
    }

    #[test]
    fn the_webhook_callback_is_derived_from_the_redirect_origin() {
        assert_eq!(
            webhook_callback_url("https://admin.example.cz/connectors/shoptet/callback")
                .expect("callback"),
            "https://admin.example.cz/v1/webhooks/shoptet"
        );
        assert_eq!(
            webhook_callback_url("https://admin.example.cz:8443/cb").expect("callback"),
            "https://admin.example.cz:8443/v1/webhooks/shoptet"
        );
        assert!(webhook_callback_url("http://admin.example.cz/cb").is_err());
        assert!(webhook_callback_url("https:///cb").is_err());
    }

    #[tokio::test]
    async fn an_empty_signature_key_is_refused_before_the_database_is_touched() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(50))
            .connect_lazy("postgres://user:pass@127.0.0.1:1/db")
            .expect("lazy pool");
        let error = store_encrypted_signature_key(&pool, TenantId(1), 2, "shop.example.cz", &[])
            .await
            .expect_err("an empty key is refused");
        assert!(format!("{error}").contains("must not be empty"));
    }

    const DURABLE: &str = "durable-addon-token-do-not-leak";
    const SHOP_BODY: &str = r#"{"eshopId":"42","domain":"shop.example.cz","currency":"CZK","timeZone":"Europe/Prague"}"#;

    fn scripted_server(responses: Vec<String>) -> (u16, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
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

    fn loopback_client(api_port: u16) -> ShoptetClient {
        let base = format!("http://127.0.0.1:{api_port}");
        ShoptetClient::for_loopback(
            crate::client::ShoptetClientConfig {
                api_base_url: base.clone(),
                oauth_base_url: base,
                client_id: "client-id".to_string(),
                client_secret: "client-secret".to_string(),
                redirect_uri: "https://admin.example.cz/connectors/shoptet/callback".to_string(),
            },
            std::time::Duration::from_secs(2),
            std::time::Duration::from_secs(5),
        )
        .expect("loopback client")
    }

    fn seeded_store(oauth_port: u16) -> Arc<MemoryCredentialStore> {
        let store = Arc::new(MemoryCredentialStore::default());
        store.seed(
            1,
            7,
            InstallCredentials {
                durable_addon_token: Some(DURABLE.to_string()),
                oauth_server_url: Some(format!("http://127.0.0.1:{oauth_port}")),
                ..Default::default()
            },
        );
        store
    }

    #[tokio::test]
    async fn repeated_calls_reuse_the_minted_token_until_near_expiry() {
        const SHORT: &str = "short-lived-api-token";
        let (oauth_port, oauth_server) = scripted_server(vec![ok_json(
            r#"{"access_token":"short-lived-api-token","expires_in":1800}"#,
        )]);
        let (api_port, api_server) = scripted_server(vec![ok_json(SHOP_BODY), ok_json(SHOP_BODY)]);
        let store = seeded_store(oauth_port);
        let manager = ShoptetTokenManager::with_store(store.clone(), loopback_client(api_port));

        for _ in 0..2 {
            let info = manager
                .call_api(TenantId(1), 7, |client, token| async move {
                    client.fetch_shop_info(&token).await
                })
                .await
                .expect("call succeeds")
                .expect("a token exists");
            assert_eq!(info.eshop_id, "42");
        }

        let oauth_requests = oauth_server.join().expect("oauth thread");
        assert_eq!(oauth_requests.len(), 1, "two calls share one exchange");
        assert!(oauth_requests[0].starts_with("GET /action/OAuthServer/getAccessToken "));
        let exchange = oauth_requests[0].to_ascii_lowercase();
        assert!(
            exchange.contains(&format!(
                "authorization: bearer {}",
                DURABLE.to_ascii_lowercase()
            )),
            "the durable token is the Bearer credential of the OAuth server only: {exchange}"
        );
        assert!(!exchange.contains("shoptet-access-token"));

        let api_requests = api_server.join().expect("api thread");
        assert_eq!(api_requests.len(), 2);
        for request in &api_requests {
            let lower = request.to_ascii_lowercase();
            assert!(
                lower.contains(&format!(
                    "shoptet-access-token: {}",
                    SHORT.to_ascii_lowercase()
                )),
                "api.myshoptet.com takes the short-lived token: {lower}"
            );
            assert!(
                !lower.contains("authorization: bearer"),
                "the API host never receives a Bearer credential: {lower}"
            );
            assert!(
                !lower.contains(&DURABLE.to_ascii_lowercase()),
                "the durable token never reaches the API host: {lower}"
            );
        }
        assert_eq!(
            *store.save_calls.lock().expect("lock counter"),
            1,
            "the minted token is cached once"
        );
    }

    #[tokio::test]
    async fn a_fresh_manager_reuses_the_cached_token_without_an_exchange() {
        let (oauth_port, oauth_server) = scripted_server(vec![ok_json(
            r#"{"access_token":"cached-token","expires_in":1800}"#,
        )]);
        let store = seeded_store(oauth_port);
        let first = ShoptetTokenManager::with_store(store.clone(), loopback_client(9));
        let minted = first
            .api_token(TenantId(1), 7)
            .await
            .expect("mint")
            .expect("a token");
        assert_eq!(minted, "cached-token");

        // A new manager (a new request, another process) starts with an empty memory cache.
        let second = ShoptetTokenManager::with_store(store.clone(), loopback_client(9));
        let reused = second
            .api_token(TenantId(1), 7)
            .await
            .expect("reuse")
            .expect("a token");
        assert_eq!(reused, "cached-token");
        assert_eq!(
            oauth_server.join().expect("oauth thread").len(),
            1,
            "the cached token is reused across managers without a second exchange"
        );
    }

    #[tokio::test]
    async fn a_token_near_expiry_is_renewed() {
        let (oauth_port, oauth_server) = scripted_server(vec![ok_json(
            r#"{"access_token":"fresh-token","expires_in":1800}"#,
        )]);
        let store = Arc::new(MemoryCredentialStore::default());
        store.seed(
            1,
            7,
            InstallCredentials {
                durable_addon_token: Some(DURABLE.to_string()),
                oauth_server_url: Some(format!("http://127.0.0.1:{oauth_port}")),
                cached_api_token: Some("expiring-token".to_string()),
                cached_api_token_expires_at: Some(Utc::now() + Duration::seconds(30)),
            },
        );
        let manager = ShoptetTokenManager::with_store(store, loopback_client(9));
        let token = manager
            .api_token(TenantId(1), 7)
            .await
            .expect("renew")
            .expect("a token");
        assert_eq!(token, "fresh-token");
        assert_eq!(oauth_server.join().expect("oauth thread").len(), 1);
    }

    #[tokio::test]
    async fn a_401_renews_the_token_exactly_once() {
        let (oauth_port, oauth_server) = scripted_server(vec![
            ok_json(r#"{"access_token":"token-a","expires_in":1800}"#),
            ok_json(r#"{"access_token":"token-b","expires_in":1800}"#),
        ]);
        let (api_port, api_server) = scripted_server(vec![
            with_headers("401 Unauthorized", "{}", ""),
            ok_json(SHOP_BODY),
            ok_json(SHOP_BODY),
        ]);
        let store = seeded_store(oauth_port);
        let manager = ShoptetTokenManager::with_store(store.clone(), loopback_client(api_port));

        for _ in 0..2 {
            let info = manager
                .call_api(TenantId(1), 7, |client, token| async move {
                    client.fetch_shop_info(&token).await
                })
                .await
                .expect("call succeeds after one renewal")
                .expect("a token exists");
            assert_eq!(info.eshop_id, "42");
        }

        assert_eq!(
            oauth_server.join().expect("oauth thread").len(),
            2,
            "one initial mint and exactly one renewal"
        );
        let api_requests = api_server.join().expect("api thread");
        assert_eq!(api_requests.len(), 3);
        let header = |request: &str| request.to_ascii_lowercase();
        assert!(header(&api_requests[0]).contains("shoptet-access-token: token-a"));
        assert!(header(&api_requests[1]).contains("shoptet-access-token: token-b"));
        assert!(
            header(&api_requests[2]).contains("shoptet-access-token: token-b"),
            "the renewed token is reused, not renewed again: {}",
            header(&api_requests[2])
        );
        assert_eq!(*store.clear_calls.lock().expect("lock counter"), 1);
    }

    #[tokio::test]
    async fn simultaneous_calls_share_one_renewal() {
        let (oauth_port, oauth_server) = scripted_server(vec![ok_json(
            r#"{"access_token":"shared-token","expires_in":1800}"#,
        )]);
        let store = seeded_store(oauth_port);
        let manager = Arc::new(ShoptetTokenManager::with_store(store, loopback_client(9)));

        let mut tasks = Vec::new();
        for _ in 0..8 {
            let manager = Arc::clone(&manager);
            tasks.push(tokio::spawn(async move {
                manager.api_token(TenantId(1), 7).await
            }));
        }
        for task in tasks {
            let token = task
                .await
                .expect("join")
                .expect("token resolves")
                .expect("a token exists");
            assert_eq!(token, "shared-token");
        }
        assert_eq!(
            oauth_server.join().expect("oauth thread").len(),
            1,
            "eight concurrent callers share a single exchange"
        );
    }

    #[tokio::test]
    async fn no_install_row_yields_no_token() {
        let store = Arc::new(MemoryCredentialStore::default());
        let manager = ShoptetTokenManager::with_store(store, loopback_client(9));
        assert_eq!(
            manager.api_token(TenantId(1), 7).await.expect("no install"),
            None
        );
    }

    #[tokio::test]
    async fn an_install_without_a_durable_token_reports_reconnect() {
        let store = Arc::new(MemoryCredentialStore::default());
        store.seed(1, 7, InstallCredentials::default());
        let manager = ShoptetTokenManager::with_store(store, loopback_client(9));
        let error = manager
            .api_token(TenantId(1), 7)
            .await
            .expect_err("reconnect required");
        assert!(crate::client::is_reconnect_required(&error));
        assert!(!format!("{error}").contains(DURABLE));
    }

    #[tokio::test]
    async fn an_install_without_any_oauth_server_url_reports_reconnect() {
        let store = Arc::new(MemoryCredentialStore::default());
        store.seed(
            1,
            7,
            InstallCredentials {
                durable_addon_token: Some(DURABLE.to_string()),
                ..Default::default()
            },
        );
        let manager = ShoptetTokenManager::with_store(store, loopback_client(9));
        let error = manager
            .api_token(TenantId(1), 7)
            .await
            .expect_err("reconnect required");
        assert!(crate::client::is_reconnect_required(&error));
    }

    #[tokio::test]
    async fn a_rejected_exchange_reports_reconnect() {
        let (oauth_port, oauth_server) =
            scripted_server(vec![with_headers("401 Unauthorized", "{}", "")]);
        let store = seeded_store(oauth_port);
        let manager = ShoptetTokenManager::with_store(store, loopback_client(9));
        let error = manager
            .api_token(TenantId(1), 7)
            .await
            .expect_err("reconnect required");
        assert!(crate::client::is_reconnect_required(&error));
        drop(oauth_server.join());
    }

    #[test]
    fn the_oauth_server_url_resolution_prefers_the_stored_url_then_the_shop_domain() {
        assert_eq!(
            resolve_oauth_server_url(Some("https://shop.example.cz"), None)
                .ok()
                .as_deref(),
            Some("https://shop.example.cz")
        );
        assert_eq!(
            resolve_oauth_server_url(None, Some("shop.example.cz".to_string()))
                .ok()
                .as_deref(),
            Some("https://shop.example.cz"),
            "installs that predate the column fall back to the shop domain"
        );
        assert_eq!(
            resolve_oauth_server_url(Some("  "), Some("shop.example.cz".to_string()))
                .ok()
                .as_deref(),
            Some("https://shop.example.cz"),
            "a blank stored URL falls back to the domain"
        );
        assert!(
            resolve_oauth_server_url(None, Some("shop.example.cz/other".to_string())).is_err(),
            "a domain that is not a bare host name is refused"
        );
        assert!(
            crate::client::is_reconnect_required(
                &resolve_oauth_server_url(None, None).expect_err("reconnect")
            ),
            "no URL and no domain means an explicit reconnect"
        );
    }
}
