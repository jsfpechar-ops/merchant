//! Shopify OAuth install/callback and App Bridge session-token verification.
//!
//! Three rules shape this module. The install `state` is sealed with an AEAD-free envelope
//! (base64url payload plus a constant-time HMAC-SHA256 tag) and compared against the cookie before
//! the database is read, so a forged callback costs one comparison. The OAuth callback HMAC is
//! verified in constant time over the sorted raw query and its timestamp is restricted to a
//! ten-minute replay window. Session tokens from App Bridge are verified as HS256 JWTs: the
//! algorithm is pinned, the signature is compared in constant time, and `iss`/`aud`/`exp`/`nbf`
//! are enforced against the shop and supplied clock.

use anyhow::Context;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use subtle::ConstantTimeEq;

use crate::client::{
    validate_shop_domain, HttpTransport, ShopifyClientConfig, TransportRequest, TransportResponse,
    FORM_CONTENT_TYPE,
};

pub const INSTALL_PATH: &str = "/connectors/shopify/install";
pub const CALLBACK_PATH: &str = "/connectors/shopify/callback";
pub const INSTALL_COOKIE: &str = "sc_shopify_install";
pub const STATE_TTL_SECONDS: i64 = 600;
pub const CALLBACK_MAX_AGE_SECONDS: i64 = 600;
pub const JWT_CLOCK_SKEW_SECONDS: i64 = 10;
/// The Book keeps `read_products` for the catalog sync and `read_orders` for verified orders;
/// anything wider would fail app review for no benefit.
pub const SCOPES: &str = "read_products,read_orders";
pub const HMAC_PARAM: &str = "hmac";
pub const SIGNATURE_PARAM: &str = "signature";

pub const API_KEY_ENV: &str = "SHOPIFY_API_KEY";
pub const API_SECRET_ENV: &str = "SHOPIFY_API_SECRET";
pub const API_VERSION_ENV: &str = "SHOPIFY_API_VERSION";
pub const REDIRECT_URI_ENV: &str = "SHOPIFY_REDIRECT_URI";

/// The app-level Shopify credentials. `Debug` redacts the secret so a `?config` in a log macro
/// cannot leak it, and the struct is absent (`None`) when the app is not configured at all.
#[derive(Clone, PartialEq, Eq)]
pub struct ShopifyAppConfig {
    pub api_key: String,
    pub api_secret: String,
    pub api_version: String,
    pub redirect_uri: String,
}

impl std::fmt::Debug for ShopifyAppConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ShopifyAppConfig")
            .field("api_key", &self.api_key)
            .field("api_secret", &"[REDACTED]")
            .field("api_version", &self.api_version)
            .field("redirect_uri", &self.redirect_uri)
            .finish()
    }
}

impl ShopifyAppConfig {
    pub fn from_env() -> anyhow::Result<Self> {
        let read = |name: &str| -> anyhow::Result<String> {
            std::env::var(name)
                .map(|value| value.trim().to_string())
                .ok()
                .filter(|value| !value.is_empty())
                .with_context(|| format!("{name} must be set"))
        };
        let api_version = std::env::var(API_VERSION_ENV)
            .map(|value| value.trim().to_string())
            .ok()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| crate::client::DEFAULT_API_VERSION.to_string());
        Ok(Self {
            api_key: read(API_KEY_ENV)?,
            api_secret: read(API_SECRET_ENV)?,
            api_version,
            redirect_uri: read(REDIRECT_URI_ENV)?,
        })
    }

    pub fn secret(&self) -> &[u8] {
        self.api_secret.as_bytes()
    }

    pub fn client_config(&self, shop_domain: &str, access_token: &str) -> ShopifyClientConfig {
        ShopifyClientConfig::new(shop_domain, access_token).with_api_version(&self.api_version)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallBinding {
    pub tenant_id: i64,
    pub shop_id: i64,
    pub issued_at: i64,
}

#[derive(Serialize, Deserialize)]
struct StateEnvelope {
    t: i64,
    s: i64,
    i: i64,
}

pub fn percent_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// Decodes `%XX` escapes and `+` (the form-encoded space), which is what Shopify hashes.
pub fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or_default();
                match u8::from_str_radix(hex, 16) {
                    Ok(byte) => {
                        out.push(byte);
                        index += 3;
                    }
                    Err(_) => {
                        out.push(b'%');
                        index += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            other => {
                out.push(other);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

/// Splits `a=1&b=2` into decoded pairs, preserving duplicates.
pub fn parse_query(raw: &str) -> Vec<(String, String)> {
    raw.split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((key, value)) => (percent_decode(key), percent_decode(value)),
            None => (percent_decode(pair), String::new()),
        })
        .collect()
}

pub fn authorize_url(
    shop_domain: &str,
    api_key: &str,
    scopes: &str,
    redirect_uri: &str,
    state: &str,
) -> anyhow::Result<String> {
    let domain = validate_shop_domain(shop_domain)?;
    if api_key.trim().is_empty() {
        anyhow::bail!("SHOPIFY_API_KEY must be set");
    }
    if redirect_uri.trim().is_empty() {
        anyhow::bail!("SHOPIFY_REDIRECT_URI must be set");
    }
    Ok(format!(
        "https://{domain}/admin/oauth/authorize?client_id={}&scope={}&redirect_uri={}&state={}",
        percent_encode(api_key.trim()),
        percent_encode(scopes),
        percent_encode(redirect_uri.trim()),
        percent_encode(state),
    ))
}

/// Shopify's OAuth callback digest: drop `hmac`/`signature`, sort the decoded pairs by key, join
/// `key=value` with `&`, and HMAC-SHA256 the result with the app secret.
pub fn callback_hmac_message(pairs: &[(String, String)]) -> String {
    let mut kept = pairs
        .iter()
        .filter(|(key, _)| key != HMAC_PARAM && key != SIGNATURE_PARAM)
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect::<Vec<_>>();
    kept.sort_by(|left, right| left.0.cmp(&right.0));
    kept.iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join("&")
}

pub fn verify_callback_hmac(secret: &[u8], pairs: &[(String, String)], provided: &str) -> bool {
    let message = callback_hmac_message(pairs);
    sc_core::hmac::verify_hex_hmac_sha256(secret, message.as_bytes(), provided)
}

pub fn callback_hmac_message_raw(raw_query: &str) -> String {
    let mut kept = raw_query
        .trim_start_matches('?')
        .split('&')
        .filter(|segment| !segment.is_empty())
        .filter(|segment| {
            let key = segment.split_once('=').map_or(*segment, |(key, _)| key);
            key != HMAC_PARAM && key != SIGNATURE_PARAM
        })
        .collect::<Vec<_>>();
    kept.sort();
    kept.join("&")
}

pub fn verify_callback_hmac_raw(
    secret: &[u8],
    raw_query: &str,
    provided_hmac: &str,
    now: DateTime<Utc>,
) -> bool {
    let message = callback_hmac_message_raw(raw_query);
    if !sc_core::hmac::verify_hex_hmac_sha256(secret, message.as_bytes(), provided_hmac) {
        return false;
    }
    let timestamp = parse_query(raw_query.trim_start_matches('?'))
        .iter()
        .find(|(key, _)| key == "timestamp")
        .and_then(|(_, value)| value.parse::<i64>().ok());
    let Some(timestamp) = timestamp else {
        return false;
    };
    now.timestamp().abs_diff(timestamp) <= CALLBACK_MAX_AGE_SECONDS as u64
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OauthCallback {
    pub shop_domain: String,
    pub code: String,
    pub state: String,
    pub hmac: String,
}

pub fn parse_callback(pairs: &[(String, String)]) -> anyhow::Result<OauthCallback> {
    let read = |name: &str| -> Option<String> {
        pairs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.trim().to_string())
            .filter(|value| !value.is_empty())
    };
    let shop_domain = read("shop").context("the OAuth callback is missing shop")?;
    let code = read("code").context("the OAuth callback is missing code")?;
    let state = read("state").context("the OAuth callback is missing state")?;
    let hmac = read(HMAC_PARAM).context("the OAuth callback is missing hmac")?;
    Ok(OauthCallback {
        shop_domain: validate_shop_domain(&shop_domain)?,
        code,
        state,
        hmac,
    })
}

pub fn seal_install_state(key: &[u8; 32], binding: &InstallBinding) -> anyhow::Result<String> {
    let envelope = StateEnvelope {
        t: binding.tenant_id,
        s: binding.shop_id,
        i: binding.issued_at,
    };
    let payload = serde_json::to_vec(&envelope).context("encode the shopify install state")?;
    let encoded = URL_SAFE_NO_PAD.encode(&payload);
    let tag = sc_core::hmac::sign_hmac_sha256(key, encoded.as_bytes())
        .context("sign the shopify install state")?;
    Ok(format!("{encoded}.{}", sc_core::hmac::to_hex(&tag)))
}

pub fn open_install_state(
    key: &[u8; 32],
    sealed: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<InstallBinding> {
    let (encoded, tag) = sealed
        .trim()
        .split_once('.')
        .context("the shopify install state is malformed")?;
    if !sc_core::hmac::verify_hex_hmac_sha256(key, encoded.as_bytes(), tag) {
        anyhow::bail!("the shopify install state signature does not match");
    }
    let payload = URL_SAFE_NO_PAD
        .decode(encoded)
        .context("decode the shopify install state")?;
    let envelope: StateEnvelope =
        serde_json::from_slice(&payload).context("parse the shopify install state")?;
    let age = now.timestamp() - envelope.i;
    if !(-STATE_TTL_SECONDS..=STATE_TTL_SECONDS).contains(&age) {
        anyhow::bail!("the shopify install state is expired");
    }
    Ok(InstallBinding {
        tenant_id: envelope.t,
        shop_id: envelope.s,
        issued_at: envelope.i,
    })
}

pub fn state_matches(sealed: &str, provided: &str) -> bool {
    sealed
        .trim()
        .as_bytes()
        .ct_eq(provided.trim().as_bytes())
        .into()
}

pub fn install_cookie(value: &str, secure: bool) -> String {
    let secure = if secure { "; Secure" } else { "" };
    format!(
        "{INSTALL_COOKIE}={value}; Path=/; HttpOnly; SameSite=Lax; Max-Age={STATE_TTL_SECONDS}{secure}"
    )
}

pub fn cleared_install_cookie(secure: bool) -> String {
    let secure = if secure { "; Secure" } else { "" };
    format!("{INSTALL_COOKIE}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0{secure}")
}

pub fn install_state_from_cookie(raw_cookie: &str) -> Option<String> {
    raw_cookie
        .split(';')
        .filter_map(|pair| pair.split_once('='))
        .find(|(name, _)| name.trim() == INSTALL_COOKIE)
        .map(|(_, value)| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessToken {
    pub access_token: String,
    pub scopes: Vec<String>,
}

impl AccessToken {
    /// The token is never printed; only its presence and scope set are.
    pub fn redacted(&self) -> String {
        format!("[REDACTED] ({} scopes)", self.scopes.len())
    }
}

#[derive(Debug, Deserialize)]
struct AccessTokenResponse {
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    scope: String,
}

/// `POST /admin/oauth/access_token`: the documented grant endpoint, deliberately outside
/// `/admin/api/` because it is not a REST Admin resource.
pub async fn exchange_code(
    transport: &Arc<dyn HttpTransport>,
    config: &ShopifyClientConfig,
    api_key: &str,
    api_secret: &str,
    code: &str,
) -> anyhow::Result<AccessToken> {
    if api_key.trim().is_empty() || api_secret.trim().is_empty() {
        anyhow::bail!("SHOPIFY_API_KEY and SHOPIFY_API_SECRET must be set");
    }
    if code.trim().is_empty() {
        anyhow::bail!("the OAuth callback code is empty");
    }
    let request = TransportRequest {
        method: "POST",
        url: config.token_exchange_url()?,
        content_type: FORM_CONTENT_TYPE,
        access_token: None,
        body: percent_encode_pairs(&[
            ("client_id", api_key.trim()),
            ("client_secret", api_secret.trim()),
            ("code", code.trim()),
        ]),
    };
    let response: TransportResponse = transport
        .send(request)
        .await
        .context("exchange the shopify authorisation code")?;
    if response.status != 200 {
        anyhow::bail!(
            "shopify refused the code exchange with status {}",
            response.status
        );
    }
    let parsed: AccessTokenResponse =
        serde_json::from_str(&response.body).context("parse the shopify access token response")?;
    if parsed.access_token.trim().is_empty() {
        anyhow::bail!("shopify returned an empty access token");
    }
    Ok(AccessToken {
        access_token: parsed.access_token.trim().to_string(),
        scopes: parsed
            .scope
            .split(',')
            .map(str::trim)
            .filter(|scope| !scope.is_empty())
            .map(str::to_string)
            .collect(),
    })
}

fn percent_encode_pairs(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| format!("{}={}", percent_encode(key), percent_encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SessionTokenError {
    #[error("the session token is malformed")]
    Malformed,
    #[error("the session token algorithm is not HS256")]
    UnsupportedAlgorithm,
    #[error("the session token signature does not match")]
    BadSignature,
    #[error("the session token is expired")]
    Expired,
    #[error("the session token is not valid yet")]
    NotYetValid,
    #[error("the session token audience does not match this app")]
    WrongAudience,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum Audience {
    Text(String),
    List(Vec<String>),
}

impl Audience {
    pub fn contains(&self, expected: &str) -> bool {
        match self {
            Audience::Text(value) => value == expected,
            Audience::List(values) => values.iter().any(|value| value == expected),
        }
    }
}

impl Default for Audience {
    fn default() -> Self {
        Audience::List(Vec::new())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct SessionTokenClaims {
    #[serde(default)]
    pub iss: Option<String>,
    #[serde(default)]
    pub dest: String,
    #[serde(default)]
    pub aud: Audience,
    #[serde(default)]
    pub sub: Option<String>,
    #[serde(default)]
    pub exp: i64,
    #[serde(default)]
    pub nbf: Option<i64>,
    #[serde(default)]
    pub iat: Option<i64>,
    #[serde(default)]
    pub sid: Option<String>,
}

impl SessionTokenClaims {
    /// `dest` is an origin (`https://shop.myshopify.com`); the shop domain is what the admin API
    /// and the webhook headers use.
    pub fn shop_domain(&self) -> Option<String> {
        let raw = self.dest.trim();
        let without_scheme = raw
            .strip_prefix("https://")
            .or_else(|| raw.strip_prefix("http://"))
            .unwrap_or(raw);
        validate_shop_domain(without_scheme.trim_end_matches('/')).ok()
    }
}

#[derive(Debug, Deserialize)]
struct SessionTokenHeader {
    #[serde(default)]
    alg: String,
    #[serde(default)]
    typ: Option<String>,
}

fn issuer_matches_shop(claims: &SessionTokenClaims) -> bool {
    let Some(shop_domain) = claims.shop_domain() else {
        return false;
    };
    let Some(raw_issuer) = claims
        .iss
        .as_deref()
        .map(str::trim)
        .filter(|iss| !iss.is_empty())
    else {
        return false;
    };
    let Ok(issuer) = reqwest::Url::parse(raw_issuer) else {
        return false;
    };
    issuer.scheme() == "https"
        && issuer
            .host_str()
            .map(|host| host.eq_ignore_ascii_case(&shop_domain))
            .unwrap_or(false)
        && issuer.port().is_none()
        && issuer.path() == "/admin"
        && issuer.query().is_none()
        && issuer.fragment().is_none()
        && issuer.username().is_empty()
        && issuer.password().is_none()
}

/// Verifies an App Bridge session token: HS256 only, constant-time signature, matching
/// `iss`/`aud`, and `exp`/`nbf` enforced against `now` with a bounded clock skew.
pub fn verify_session_token(
    secret: &[u8],
    token: &str,
    expected_aud: &str,
    now: DateTime<Utc>,
) -> Result<SessionTokenClaims, SessionTokenError> {
    let parts = token.trim().split('.').collect::<Vec<_>>();
    if parts.len() != 3 || parts.iter().any(|part| part.is_empty()) {
        return Err(SessionTokenError::Malformed);
    }
    let header: SessionTokenHeader = URL_SAFE_NO_PAD
        .decode(parts[0])
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .ok_or(SessionTokenError::Malformed)?;
    if !header.alg.trim().eq_ignore_ascii_case("HS256") {
        return Err(SessionTokenError::UnsupportedAlgorithm);
    }
    if let Some(typ) = header.typ.as_deref() {
        if !typ.trim().eq_ignore_ascii_case("JWT") {
            return Err(SessionTokenError::Malformed);
        }
    }
    let signature = URL_SAFE_NO_PAD
        .decode(parts[2])
        .map_err(|_| SessionTokenError::BadSignature)?;
    let signing_input = format!("{}.{}", parts[0], parts[1]);
    let expected = sc_core::hmac::sign_hmac_sha256(secret, signing_input.as_bytes())
        .ok_or(SessionTokenError::BadSignature)?;
    if signature.len() != expected.len()
        || !bool::from(signature.as_slice().ct_eq(expected.as_slice()))
    {
        return Err(SessionTokenError::BadSignature);
    }

    let claims: SessionTokenClaims = URL_SAFE_NO_PAD
        .decode(parts[1])
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .ok_or(SessionTokenError::Malformed)?;

    if expected_aud.trim().is_empty() || !claims.aud.contains(expected_aud.trim()) {
        return Err(SessionTokenError::WrongAudience);
    }
    if claims.exp.saturating_add(JWT_CLOCK_SKEW_SECONDS) <= now.timestamp() {
        return Err(SessionTokenError::Expired);
    }
    if let Some(nbf) = claims.nbf {
        if nbf.saturating_sub(JWT_CLOCK_SKEW_SECONDS) > now.timestamp() {
            return Err(SessionTokenError::NotYetValid);
        }
    }
    if !issuer_matches_shop(&claims) {
        return Err(SessionTokenError::Malformed);
    }
    Ok(claims)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration as ChronoDuration;
    use serde_json::json;

    const SECRET: &[u8] = b"shopify-app-secret";
    const KEY: [u8; 32] = [7u8; 32];

    fn now() -> DateTime<Utc> {
        DateTime::from_timestamp(1_767_225_600, 0).expect("now")
    }

    fn sign_session_token(secret: &[u8], claims: serde_json::Value) -> String {
        let header = URL_SAFE_NO_PAD.encode(json!({ "alg": "HS256", "typ": "JWT" }).to_string());
        let payload = URL_SAFE_NO_PAD.encode(claims.to_string());
        let input = format!("{header}.{payload}");
        let tag = sc_core::hmac::sign_hmac_sha256(secret, input.as_bytes()).expect("sign");
        format!("{input}.{}", URL_SAFE_NO_PAD.encode(tag))
    }

    fn sign_raw_callback(raw_query: &str) -> String {
        let message = callback_hmac_message_raw(raw_query);
        sc_core::hmac::to_hex(
            &sc_core::hmac::sign_hmac_sha256(SECRET, message.as_bytes()).expect("sign"),
        )
    }

    fn valid_session_claims() -> serde_json::Value {
        json!({
            "iss": "https://brand.myshopify.com/admin",
            "dest": "https://brand.myshopify.com",
            "aud": "app-key",
            "exp": now().timestamp() + 60,
            "nbf": now().timestamp() - 60
        })
    }

    #[test]
    fn the_authorize_url_carries_the_state_and_scopes() {
        let url = authorize_url(
            "brand.myshopify.com",
            "key-1",
            SCOPES,
            "https://app.example.com/cb",
            "sealed.state",
        )
        .expect("url");
        assert!(url.starts_with("https://brand.myshopify.com/admin/oauth/authorize?"));
        assert!(url.contains("client_id=key-1"));
        assert!(url.contains("scope=read_products%2Cread_orders"));
        assert!(url.contains("redirect_uri=https%3A%2F%2Fapp.example.com%2Fcb"));
        assert!(url.contains("state=sealed.state"));
        assert!(!url.contains("graphql"));
        assert!(authorize_url("evil.example.com", "k", SCOPES, "https://a/cb", "s").is_err());
    }

    #[test]
    fn the_callback_hmac_covers_sorted_percent_decoded_pairs() {
        let pairs = parse_query("shop=brand.myshopify.com&code=abc%20123&state=s1&hmac=deadbeef");
        assert_eq!(
            callback_hmac_message(&pairs),
            "code=abc 123&shop=brand.myshopify.com&state=s1"
        );
        let digest = sc_core::hmac::to_hex(
            &sc_core::hmac::sign_hmac_sha256(SECRET, callback_hmac_message(&pairs).as_bytes())
                .expect("sign"),
        );
        assert!(verify_callback_hmac(SECRET, &pairs, &digest));
        assert!(!verify_callback_hmac(SECRET, &pairs, "0000"));
        assert!(!verify_callback_hmac(b"other", &pairs, &digest));
    }

    #[test]
    fn the_raw_callback_hmac_preserves_encoding_and_enforces_the_replay_window() {
        let unsigned = format!(
            "host=YnJhbmQ%3D&shop=brand.myshopify.com&state=s1&timestamp={}&code=c1",
            now().timestamp()
        );
        let digest = sign_raw_callback(&unsigned);
        let raw = format!("?{unsigned}&hmac={digest}&signature=ignored");
        assert_eq!(
            callback_hmac_message_raw(&raw),
            format!(
                "code=c1&host=YnJhbmQ%3D&shop=brand.myshopify.com&state=s1&timestamp={}",
                now().timestamp()
            )
        );
        assert!(verify_callback_hmac_raw(SECRET, &raw, &digest, now()));
        assert!(!verify_callback_hmac_raw(b"other", &raw, &digest, now()));
        assert_eq!(
            callback_hmac_message_raw("?b=two+words&a=%3D&hmac=x&signature=y"),
            "a=%3D&b=two+words"
        );

        for timestamp in [
            now().timestamp() - CALLBACK_MAX_AGE_SECONDS - 1,
            now().timestamp() + CALLBACK_MAX_AGE_SECONDS + 1,
        ] {
            let expired = format!(
                "host=YnJhbmQ%3D&shop=brand.myshopify.com&state=s1&timestamp={timestamp}&code=c1"
            );
            let digest = sign_raw_callback(&expired);
            assert!(!verify_callback_hmac_raw(SECRET, &expired, &digest, now()));
        }

        let missing = "host=YnJhbmQ%3D&shop=brand.myshopify.com&state=s1&code=c1";
        let digest = sign_raw_callback(missing);
        assert!(!verify_callback_hmac_raw(SECRET, missing, &digest, now()));
        let malformed = "shop=brand.myshopify.com&state=s1&timestamp=not-a-number&code=c1";
        let digest = sign_raw_callback(malformed);
        assert!(!verify_callback_hmac_raw(SECRET, malformed, &digest, now()));
    }

    #[test]
    fn a_callback_parses_only_known_fields_and_a_valid_domain() {
        let pairs = parse_query("shop=brand.myshopify.com&code=abc&state=s1&hmac=ab");
        let callback = parse_callback(&pairs).expect("callback");
        assert_eq!(callback.shop_domain, "brand.myshopify.com");
        assert_eq!(callback.code, "abc");
        assert_eq!(callback.state, "s1");
        let hostile = parse_query("shop=brand.example.com&code=abc&state=s1&hmac=ab");
        assert!(parse_callback(&hostile).is_err());
        assert!(parse_callback(&parse_query("shop=brand.myshopify.com&hmac=ab")).is_err());
    }

    #[test]
    fn the_install_state_round_trips_and_rejects_tampering() {
        let binding = InstallBinding {
            tenant_id: 4,
            shop_id: 9,
            issued_at: now().timestamp(),
        };
        let sealed = seal_install_state(&KEY, &binding).expect("seal");
        assert_eq!(
            open_install_state(&KEY, &sealed, now()).expect("open"),
            binding
        );
        assert!(open_install_state(&[9u8; 32], &sealed, now()).is_err());

        let mut tampered = sealed.clone();
        tampered.push('0');
        assert!(open_install_state(&KEY, &tampered, now()).is_err());

        let stale = now() + ChronoDuration::seconds(STATE_TTL_SECONDS + 1);
        assert!(open_install_state(&KEY, &sealed, stale).is_err());
    }

    #[test]
    fn the_state_cookie_is_httponly_and_scoped() {
        let cookie = install_cookie("sealed", true);
        assert!(cookie.contains("HttpOnly"));
        assert!(cookie.contains("SameSite=Lax"));
        assert!(cookie.contains("Secure"));
        assert!(cookie.contains("Path=/"));
        assert!(!install_cookie("sealed", false).contains("Secure"));
        assert!(cleared_install_cookie(false).contains("Max-Age=0"));
        assert_eq!(
            install_state_from_cookie("a=1; sc_shopify_install=sealed ; b=2").as_deref(),
            Some("sealed")
        );
        assert_eq!(install_state_from_cookie("a=1"), None);
        assert!(state_matches("sealed", "sealed"));
        assert!(!state_matches("sealed", "sealed2"));
    }

    #[test]
    fn a_valid_session_token_yields_the_shop_domain() {
        let token = sign_session_token(
            SECRET,
            json!({
                "iss": "https://brand.myshopify.com/admin",
                "dest": "https://brand.myshopify.com",
                "aud": "app-key",
                "sub": "42",
                "exp": now().timestamp() + 60,
                "nbf": now().timestamp() - 60,
                "iat": now().timestamp() - 60,
                "jti": "j-1",
                "sid": "s-1"
            }),
        );
        let claims = verify_session_token(SECRET, &token, "app-key", now()).expect("valid");
        assert_eq!(claims.shop_domain().as_deref(), Some("brand.myshopify.com"));
        assert!(claims.aud.contains("app-key"));
    }

    #[test]
    fn an_expired_token_is_a_hard_rejection() {
        let token = sign_session_token(
            SECRET,
            json!({
                "dest": "https://brand.myshopify.com",
                "aud": "app-key",
                "exp": now().timestamp() - JWT_CLOCK_SKEW_SECONDS
            }),
        );
        assert_eq!(
            verify_session_token(SECRET, &token, "app-key", now()),
            Err(SessionTokenError::Expired)
        );
        let future = sign_session_token(
            SECRET,
            json!({
                "dest": "https://brand.myshopify.com",
                "aud": "app-key",
                "exp": now().timestamp() + 600,
                "nbf": now().timestamp() + 60
            }),
        );
        assert_eq!(
            verify_session_token(SECRET, &future, "app-key", now()),
            Err(SessionTokenError::NotYetValid)
        );
    }

    #[test]
    fn session_token_audience_issuer_and_clock_skew_are_enforced() {
        let valid = sign_session_token(SECRET, valid_session_claims());
        assert_eq!(
            verify_session_token(SECRET, &valid, "  ", now()),
            Err(SessionTokenError::WrongAudience)
        );

        let mut bad_issuer = valid_session_claims();
        bad_issuer["iss"] = json!("https://other.myshopify.com/admin");
        let bad_issuer = sign_session_token(SECRET, bad_issuer);
        assert_eq!(
            verify_session_token(SECRET, &bad_issuer, "app-key", now()),
            Err(SessionTokenError::Malformed)
        );

        let mut missing_issuer = valid_session_claims();
        missing_issuer
            .as_object_mut()
            .expect("claims object")
            .remove("iss");
        let missing_issuer = sign_session_token(SECRET, missing_issuer);
        assert_eq!(
            verify_session_token(SECRET, &missing_issuer, "app-key", now()),
            Err(SessionTokenError::Malformed)
        );

        let mut within_skew = valid_session_claims();
        within_skew["nbf"] = json!(now().timestamp() + 5);
        within_skew["exp"] = json!(now().timestamp() - 5);
        let within_skew = sign_session_token(SECRET, within_skew);
        assert!(verify_session_token(SECRET, &within_skew, "app-key", now()).is_ok());

        let mut beyond_skew = valid_session_claims();
        beyond_skew["nbf"] = json!(now().timestamp() + JWT_CLOCK_SKEW_SECONDS + 1);
        let beyond_skew = sign_session_token(SECRET, beyond_skew);
        assert_eq!(
            verify_session_token(SECRET, &beyond_skew, "app-key", now()),
            Err(SessionTokenError::NotYetValid)
        );

        let mut case_insensitive = valid_session_claims();
        case_insensitive["iss"] = json!("https://BRAND.MYSHOPIFY.COM/admin");
        case_insensitive["dest"] = json!("https://Brand.MyShopify.com");
        let case_insensitive = sign_session_token(SECRET, case_insensitive);
        assert!(verify_session_token(SECRET, &case_insensitive, "app-key", now()).is_ok());
    }

    #[test]
    fn tampered_signatures_and_wrong_audiences_are_refused() {
        let token = sign_session_token(
            SECRET,
            json!({
                "dest": "https://brand.myshopify.com",
                "aud": "app-key",
                "exp": now().timestamp() + 60
            }),
        );
        assert_eq!(
            verify_session_token(b"another-secret", &token, "app-key", now()),
            Err(SessionTokenError::BadSignature)
        );
        assert_eq!(
            verify_session_token(SECRET, &token, "other-key", now()),
            Err(SessionTokenError::WrongAudience)
        );
        let mut parts = token.split('.').map(str::to_string).collect::<Vec<_>>();
        parts[1] = URL_SAFE_NO_PAD.encode(
            json!({ "dest": "https://evil.myshopify.com", "aud": "app-key",
                    "exp": now().timestamp() + 60 })
            .to_string(),
        );
        assert_eq!(
            verify_session_token(SECRET, &parts.join("."), "app-key", now()),
            Err(SessionTokenError::BadSignature)
        );
    }

    #[test]
    fn only_hs256_is_accepted() {
        let header = URL_SAFE_NO_PAD.encode(json!({ "alg": "none", "typ": "JWT" }).to_string());
        let payload = URL_SAFE_NO_PAD.encode(
            json!({ "dest": "https://brand.myshopify.com", "exp": now().timestamp() + 60 })
                .to_string(),
        );
        assert_eq!(
            verify_session_token(SECRET, &format!("{header}.{payload}.sig"), "", now()),
            Err(SessionTokenError::UnsupportedAlgorithm)
        );
        assert_eq!(
            verify_session_token(SECRET, "not-a-jwt", "", now()),
            Err(SessionTokenError::Malformed)
        );
    }

    #[test]
    fn a_token_dest_must_be_a_myshopify_domain() {
        let claims = SessionTokenClaims {
            dest: "https://evil.example.com".to_string(),
            ..SessionTokenClaims::default()
        };
        assert_eq!(claims.shop_domain(), None);
        let claims = SessionTokenClaims {
            dest: "https://Brand.MyShopify.com/".to_string(),
            ..SessionTokenClaims::default()
        };
        assert_eq!(claims.shop_domain().as_deref(), Some("brand.myshopify.com"));
    }

    #[test]
    fn an_access_token_redacts_itself() {
        let token = AccessToken {
            access_token: "shpat_secret".to_string(),
            scopes: vec!["read_products".to_string()],
        };
        assert!(token.redacted().contains("REDACTED"));
        assert!(!token.redacted().contains("shpat_secret"));
    }
}
