use anyhow::Context;
use hmac::{Hmac, KeyInit, Mac};
use sc_core::TenantId;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::time::Duration;
use subtle::{Choice, ConstantTimeEq};

pub const STRIPE_API_BASE_URL: &str = "https://api.stripe.com";
pub const STRIPE_CHECKOUT_PATH: &str = "/v1/checkout/sessions";
pub const STRIPE_PORTAL_PATH: &str = "/v1/billing_portal/sessions";
pub const STRIPE_SIGNATURE_HEADER: &str = "Stripe-Signature";
pub const STRIPE_REPLAY_WINDOW_SECS: i64 = 300;
pub const STRIPE_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
pub const STRIPE_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
pub const STRIPE_CHECKOUT_TIME_BUCKET_SECS: i64 = 300;
pub const STRIPE_DISABLED_MESSAGE: &str =
    "Stripe billing is disabled: STRIPE_SECRET_KEY is not configured";
pub const STRIPE_WEBHOOK_DISABLED_MESSAGE: &str =
    "Stripe webhooks are disabled: STRIPE_WEBHOOK_SECRET is not configured";
pub const STRIPE_PRICE_DISABLED_MESSAGE: &str =
    "Stripe billing is disabled: STRIPE_PRICE_ID_PRO is not configured";

#[derive(Clone)]
pub struct StripeConfig {
    pub secret_key: Option<String>,
    pub webhook_secret: Option<String>,
    pub price_id_pro: Option<String>,
    api_base_url: String,
}

impl StripeConfig {
    pub fn from_env() -> Self {
        Self {
            secret_key: non_empty_env("STRIPE_SECRET_KEY"),
            webhook_secret: non_empty_env("STRIPE_WEBHOOK_SECRET"),
            price_id_pro: non_empty_env("STRIPE_PRICE_ID_PRO"),
            api_base_url: STRIPE_API_BASE_URL.to_string(),
        }
    }

    pub fn disabled() -> Self {
        Self {
            secret_key: None,
            webhook_secret: None,
            price_id_pro: None,
            api_base_url: STRIPE_API_BASE_URL.to_string(),
        }
    }

    pub fn new(
        secret_key: Option<String>,
        webhook_secret: Option<String>,
        price_id_pro: Option<String>,
    ) -> Self {
        Self {
            secret_key,
            webhook_secret,
            price_id_pro,
            api_base_url: STRIPE_API_BASE_URL.to_string(),
        }
    }

    fn api_base_url(&self) -> &str {
        &self.api_base_url
    }

    #[cfg(test)]
    fn with_api_base_url(mut self, api_base_url: impl Into<String>) -> Self {
        self.api_base_url = api_base_url.into();
        self
    }

    pub fn is_configured(&self) -> bool {
        self.secret_key().is_some()
    }

    pub fn secret_key(&self) -> Option<&str> {
        non_empty(self.secret_key.as_deref())
    }

    pub fn webhook_secret(&self) -> Option<&str> {
        non_empty(self.webhook_secret.as_deref())
    }

    pub fn price_id_pro(&self) -> Option<&str> {
        non_empty(self.price_id_pro.as_deref())
    }

    pub fn require_secret_key(&self) -> anyhow::Result<&str> {
        self.secret_key().context(STRIPE_DISABLED_MESSAGE)
    }

    pub fn require_webhook_secret(&self) -> anyhow::Result<&str> {
        self.webhook_secret()
            .context(STRIPE_WEBHOOK_DISABLED_MESSAGE)
    }

    pub fn require_price_id_pro(&self) -> anyhow::Result<&str> {
        self.price_id_pro().context(STRIPE_PRICE_DISABLED_MESSAGE)
    }
}

impl std::fmt::Debug for StripeConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let redacted = |value: &Option<String>| value.as_ref().map(|_| "<redacted>");
        formatter
            .debug_struct("StripeConfig")
            .field("secret_key", &redacted(&self.secret_key))
            .field("webhook_secret", &redacted(&self.webhook_secret))
            .field("price_id_pro", &self.price_id_pro)
            .finish()
    }
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

pub fn checkout_time_bucket(timestamp: i64) -> i64 {
    timestamp.div_euclid(STRIPE_CHECKOUT_TIME_BUCKET_SECS)
}

pub fn checkout_idempotency_key(
    tenant_id: TenantId,
    plan_code: &str,
    time_bucket: i64,
) -> anyhow::Result<String> {
    if tenant_id.as_i64() <= 0 {
        anyhow::bail!("tenant_id must be positive");
    }
    let plan_code = plan_code.trim();
    if plan_code.is_empty() {
        anyhow::bail!("plan_code is required");
    }
    if time_bucket < 0 {
        anyhow::bail!("time_bucket must not be negative");
    }
    let mut hasher = Sha256::new();
    hasher.update(b"merchant/stripe-checkout/v1\0");
    hasher.update(tenant_id.as_i64().to_string().as_bytes());
    hasher.update([0]);
    hasher.update(plan_code.as_bytes());
    hasher.update([0]);
    hasher.update(time_bucket.to_string().as_bytes());
    let digest = hasher.finalize();
    Ok(format!(
        "sc-checkout-{}",
        sc_core::hmac::to_hex(digest.as_slice())
    ))
}

pub fn verify_stripe_signature(
    secret: impl AsRef<[u8]>,
    raw_body: impl AsRef<[u8]>,
    header: &str,
    now_unix: i64,
) -> bool {
    let mut timestamp_text: Option<&str> = None;
    let mut timestamp = None;
    let mut signatures = Vec::new();
    for part in header.split(',') {
        let Some((key, value)) = part.trim().split_once('=') else {
            continue;
        };
        match key.trim() {
            "t" => {
                if timestamp_text.is_some() {
                    return false;
                }
                let raw_timestamp = value.trim();
                let Ok(parsed) = raw_timestamp.parse::<i64>() else {
                    return false;
                };
                timestamp_text = Some(raw_timestamp);
                timestamp = Some(parsed);
            }
            "v1" => {
                let Some(signature) = sc_core::hmac::decode_hex_32(value) else {
                    return false;
                };
                signatures.push(signature);
            }
            _ => {}
        }
    }
    let (Some(timestamp_text), Some(timestamp)) = (timestamp_text, timestamp) else {
        return false;
    };
    if signatures.is_empty()
        || timestamp < now_unix.saturating_sub(STRIPE_REPLAY_WINDOW_SECS)
        || timestamp > now_unix.saturating_add(STRIPE_REPLAY_WINDOW_SECS)
    {
        return false;
    }
    let mut mac = match Hmac::<Sha256>::new_from_slice(secret.as_ref()) {
        Ok(mac) => mac,
        Err(_) => return false,
    };
    mac.update(timestamp_text.as_bytes());
    mac.update(b".");
    mac.update(raw_body.as_ref());
    let expected = mac.finalize().into_bytes();
    let mut matches = Choice::from(0u8);
    for signature in signatures {
        matches |= expected.as_slice().ct_eq(signature.as_slice());
    }
    bool::from(matches)
}

fn push_form_encoded(output: &mut String, value: &str) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for byte in value.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                output.push(char::from(*byte));
            }
            b' ' => output.push('+'),
            other => {
                output.push('%');
                output.push(char::from(HEX[usize::from(other >> 4)]));
                output.push(char::from(HEX[usize::from(other & 0x0f)]));
            }
        }
    }
}

fn form_body(fields: &[(&str, &str)]) -> String {
    let mut body = String::new();
    for (index, (key, value)) in fields.iter().enumerate() {
        if index > 0 {
            body.push('&');
        }
        push_form_encoded(&mut body, key);
        body.push('=');
        push_form_encoded(&mut body, value);
    }
    body
}

fn stripe_http_client() -> anyhow::Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(STRIPE_CONNECT_TIMEOUT)
        .timeout(STRIPE_REQUEST_TIMEOUT)
        .build()
        .context("build the Stripe HTTP client")
}

async fn send_stripe_request(request: reqwest::RequestBuilder) -> anyhow::Result<Value> {
    let response = request
        .send()
        .await
        .context("send the Stripe API request")?;
    let status = response.status();
    if !status.is_success() {
        anyhow::bail!("Stripe API returned HTTP {}", status.as_u16());
    }
    response
        .json::<Value>()
        .await
        .context("decode the Stripe API response")
}

async fn post_form(
    config: &StripeConfig,
    api_base_url: &str,
    path: &str,
    idempotency_key: Option<&str>,
    fields: &[(&str, &str)],
) -> anyhow::Result<Value> {
    let secret = config.require_secret_key()?;
    let client = stripe_http_client()?;
    let mut request = client
        .post(format!("{}{}", api_base_url.trim_end_matches('/'), path))
        .bearer_auth(secret)
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        );
    if let Some(idempotency_key) = idempotency_key {
        request = request.header("Idempotency-Key", idempotency_key);
    }
    send_stripe_request(request.body(form_body(fields))).await
}

pub async fn get_subscription(
    config: &StripeConfig,
    subscription_id: &str,
) -> anyhow::Result<Value> {
    let subscription_id = subscription_id.trim();
    if subscription_id.is_empty()
        || !subscription_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        anyhow::bail!("a valid Stripe subscription id is required");
    }
    let secret = config.require_secret_key()?;
    let client = stripe_http_client()?;
    let request = client
        .get(format!(
            "{}/v1/subscriptions/{}",
            config.api_base_url().trim_end_matches('/'),
            subscription_id
        ))
        .bearer_auth(secret);
    send_stripe_request(request).await
}

fn session_url(payload: &Value) -> anyhow::Result<String> {
    let url = payload
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .context("Stripe response did not include a session URL")?;
    let parsed = reqwest::Url::parse(url).context("Stripe returned an invalid session URL")?;
    let loopback = matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "::1"));
    if parsed.scheme() != "https" && !(parsed.scheme() == "http" && loopback) {
        anyhow::bail!("Stripe returned a non-HTTPS session URL");
    }
    Ok(url.to_string())
}

pub async fn create_checkout_session(
    config: &StripeConfig,
    tenant_id: TenantId,
    success_url: &str,
    cancel_url: &str,
    idempotency_key: &str,
) -> anyhow::Result<String> {
    if tenant_id.as_i64() <= 0 {
        anyhow::bail!("tenant_id must be positive");
    }
    if success_url.trim().is_empty() || cancel_url.trim().is_empty() {
        anyhow::bail!("checkout success and cancel URLs are required");
    }
    let idempotency_key = idempotency_key.trim();
    if idempotency_key.is_empty() {
        anyhow::bail!("checkout idempotency key is required");
    }
    let tenant = tenant_id.as_i64().to_string();
    let price = config.require_price_id_pro()?;
    let payload = post_form(
        config,
        config.api_base_url(),
        STRIPE_CHECKOUT_PATH,
        Some(idempotency_key),
        &[
            ("mode", "subscription"),
            ("client_reference_id", tenant.as_str()),
            ("line_items[0][price]", price),
            ("line_items[0][quantity]", "1"),
            ("success_url", success_url),
            ("cancel_url", cancel_url),
            ("subscription_data[metadata][tenant_id]", tenant.as_str()),
            ("subscription_data[metadata][plan_code]", "pro"),
        ],
    )
    .await?;
    session_url(&payload)
}

pub async fn create_portal_session(
    config: &StripeConfig,
    external_customer_id: &str,
    return_url: &str,
) -> anyhow::Result<String> {
    let customer = external_customer_id.trim();
    if customer.is_empty() {
        anyhow::bail!("external_customer_id is required");
    }
    if return_url.trim().is_empty() {
        anyhow::bail!("portal return_url is required");
    }
    let payload = post_form(
        config,
        config.api_base_url(),
        STRIPE_PORTAL_PATH,
        None,
        &[("customer", customer), ("return_url", return_url)],
    )
    .await?;
    session_url(&payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::thread::JoinHandle;

    const SECRET: &[u8] = b"whsec_test_secret";
    const NOW: i64 = 1_767_225_600;

    fn config() -> StripeConfig {
        StripeConfig::new(
            Some("sk-test-secret".to_string()),
            Some("whsec-test-secret".to_string()),
            Some("price_pro_123".to_string()),
        )
    }

    fn signature_header(secret: &[u8], timestamp: i64, body: &[u8]) -> String {
        let mut signed = timestamp.to_string().into_bytes();
        signed.push(b'.');
        signed.extend_from_slice(body);
        let digest = sc_core::hmac::sign_hmac_sha256(secret, &signed).expect("sign body");
        format!(
            "t={timestamp},v1={}",
            sc_core::hmac::to_hex(digest.as_slice())
        )
    }

    #[test]
    fn signature_verification_accepts_valid_and_rejects_tampering_wrong_secret_and_replay() {
        let body = br#"{"id":"evt_123","type":"customer.subscription.updated"}"#;
        let header = signature_header(SECRET, NOW, body);
        assert!(verify_stripe_signature(SECRET, body, &header, NOW));
        assert!(verify_stripe_signature(
            SECRET,
            body,
            &header,
            NOW + STRIPE_REPLAY_WINDOW_SECS
        ));
        assert!(!verify_stripe_signature(SECRET, b"tampered", &header, NOW));
        assert!(!verify_stripe_signature(
            b"wrong-secret",
            body,
            &header,
            NOW
        ));
        assert!(!verify_stripe_signature(
            SECRET,
            body,
            &header,
            NOW + STRIPE_REPLAY_WINDOW_SECS + 1
        ));
        assert!(!verify_stripe_signature(
            SECRET,
            body,
            &header,
            NOW - STRIPE_REPLAY_WINDOW_SECS - 1
        ));
    }

    #[test]
    fn signature_parser_accepts_rotation_and_rejects_malformed_headers() {
        let body = b"payload";
        let valid = signature_header(SECRET, NOW, body);
        let valid_digest = valid.split("v1=").nth(1).expect("digest");
        let wrong = signature_header(b"wrong", NOW, body);
        let wrong_digest = wrong.split("v1=").nth(1).expect("digest");
        let rotated = format!("t={NOW},v1={wrong_digest},v1={valid_digest}");
        assert!(verify_stripe_signature(SECRET, body, &rotated, NOW));
        for malformed in [
            String::new(),
            format!("v1={valid_digest}"),
            format!("t=not-a-time,v1={valid_digest}"),
            format!("t={NOW},v1=abcd"),
            format!("t={NOW},t={NOW},v1={valid_digest}"),
        ] {
            assert!(
                !verify_stripe_signature(SECRET, body, &malformed, NOW),
                "{malformed}"
            );
        }
    }

    #[test]
    fn debug_output_redacts_secret_key_and_webhook_secret() {
        let config = StripeConfig::new(
            Some("sk-live-do-not-leak".to_string()),
            Some("whsec-do-not-leak".to_string()),
            Some("price_pro_visible".to_string()),
        );
        for rendered in [format!("{config:?}"), format!("{config:#?}")] {
            assert!(!rendered.contains("sk-live-do-not-leak"));
            assert!(!rendered.contains("whsec-do-not-leak"));
            assert!(rendered.contains("<redacted>"));
            assert!(rendered.contains("price_pro_visible"));
        }
    }

    #[test]
    fn disabled_configuration_and_timeouts_are_explicit() {
        let disabled = StripeConfig::disabled();
        assert!(!disabled.is_configured());
        assert_eq!(
            disabled
                .require_secret_key()
                .expect_err("disabled")
                .to_string(),
            STRIPE_DISABLED_MESSAGE
        );
        assert_eq!(STRIPE_CONNECT_TIMEOUT, Duration::from_secs(3));
        assert_eq!(STRIPE_REQUEST_TIMEOUT, Duration::from_secs(10));
        assert_eq!(STRIPE_API_BASE_URL, "https://api.stripe.com");
        assert_eq!(STRIPE_REPLAY_WINDOW_SECS, 300);
        assert_eq!(
            form_body(&[("line_items[0][price]", "price pro")]),
            "line_items%5B0%5D%5Bprice%5D=price+pro"
        );
    }

    #[derive(Debug)]
    struct CapturedRequest {
        request_line: String,
        headers: Vec<(String, String)>,
        body: String,
    }

    impl CapturedRequest {
        fn header(&self, name: &str) -> &str {
            self.headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
                .unwrap_or_default()
        }
    }

    fn spawn_mock(response_body: &str) -> (String, JoinHandle<CapturedRequest>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let address = listener.local_addr().expect("loopback address");
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            response_body.len(),
            response_body
        );
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept request");
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
            let mut request_line = String::new();
            reader.read_line(&mut request_line).expect("request line");
            let mut headers = Vec::new();
            let mut content_length = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).expect("header line");
                let line = line.trim_end();
                if line.is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        content_length = value.trim().parse().expect("content length");
                    }
                    headers.push((name.trim().to_string(), value.trim().to_string()));
                }
            }
            let mut body = vec![0u8; content_length];
            reader.read_exact(&mut body).expect("request body");
            stream.write_all(response.as_bytes()).expect("response");
            stream.flush().expect("flush response");
            CapturedRequest {
                request_line: request_line.trim_end().to_string(),
                headers,
                body: String::from_utf8(body).expect("form body is UTF-8"),
            }
        });
        (format!("http://{address}"), handle)
    }

    #[tokio::test]
    async fn checkout_session_posts_subscription_form_to_stripe() {
        let (base, server) = spawn_mock(r#"{"url":"https://checkout.stripe.com/c/session_123"}"#);
        let config = config().with_api_base_url(base);
        let idempotency_key =
            checkout_idempotency_key(TenantId(42), "pro", checkout_time_bucket(NOW))
                .expect("checkout key");
        let url = create_checkout_session(
            &config,
            TenantId(42),
            "https://admin.example/billing?checkout=success",
            "https://admin.example/billing?checkout=canceled",
            &idempotency_key,
        )
        .await
        .expect("checkout session");
        assert_eq!(url, "https://checkout.stripe.com/c/session_123");
        let request = server.join().expect("join mock server");
        assert_eq!(request.request_line, "POST /v1/checkout/sessions HTTP/1.1");
        assert_eq!(request.header("authorization"), "Bearer sk-test-secret");
        assert_eq!(
            request.header("content-type"),
            "application/x-www-form-urlencoded"
        );
        assert_eq!(request.header("idempotency-key"), idempotency_key);
        for expected in [
            "mode=subscription",
            "client_reference_id=42",
            "line_items%5B0%5D%5Bprice%5D=price_pro_123",
            "line_items%5B0%5D%5Bquantity%5D=1",
            "success_url=https%3A%2F%2Fadmin.example%2Fbilling%3Fcheckout%3Dsuccess",
            "cancel_url=https%3A%2F%2Fadmin.example%2Fbilling%3Fcheckout%3Dcanceled",
            "subscription_data%5Bmetadata%5D%5Btenant_id%5D=42",
        ] {
            assert!(request.body.contains(expected), "{} missing", expected);
        }
    }

    #[test]
    fn checkout_idempotency_key_is_deterministic_per_purchase_intent_bucket() {
        let bucket = checkout_time_bucket(NOW);
        let key = checkout_idempotency_key(TenantId(42), "pro", bucket).expect("checkout key");
        assert_eq!(
            key,
            checkout_idempotency_key(TenantId(42), "pro", bucket).expect("same checkout key")
        );
        assert_eq!(key.len(), "sc-checkout-".len() + 64);
        assert_ne!(
            key,
            checkout_idempotency_key(TenantId(42), "pro", bucket + 1).expect("next bucket")
        );
        assert_ne!(
            key,
            checkout_idempotency_key(TenantId(42), "team", bucket).expect("other plan")
        );
        assert_ne!(
            key,
            checkout_idempotency_key(TenantId(43), "pro", bucket).expect("other tenant")
        );
        assert_eq!(checkout_time_bucket(NOW + 299), bucket);
        assert_eq!(checkout_time_bucket(NOW + 300), bucket + 1);
    }

    #[tokio::test]
    async fn portal_session_posts_customer_and_return_url_to_stripe() {
        let (base, server) = spawn_mock(r#"{"url":"https://billing.stripe.com/p/session_123"}"#);
        let config = config().with_api_base_url(base);
        let url = create_portal_session(&config, "cus_123", "https://admin.example/billing")
            .await
            .expect("portal session");
        assert_eq!(url, "https://billing.stripe.com/p/session_123");
        let request = server.join().expect("join mock server");
        assert_eq!(
            request.request_line,
            "POST /v1/billing_portal/sessions HTTP/1.1"
        );
        assert_eq!(request.header("authorization"), "Bearer sk-test-secret");
        assert!(request.body.contains("customer=cus_123"));
        assert!(request
            .body
            .contains("return_url=https%3A%2F%2Fadmin.example%2Fbilling"));
    }

    #[tokio::test]
    async fn subscription_reconciliation_reads_the_current_provider_object() {
        let (base, server) = spawn_mock(
            r#"{"id":"sub_123","customer":"cus_123","status":"past_due","metadata":{"tenant_id":"42"}}"#,
        );
        let config = config().with_api_base_url(base);
        let subscription = get_subscription(&config, "sub_123")
            .await
            .expect("current Stripe subscription");
        assert_eq!(
            subscription.get("status").and_then(Value::as_str),
            Some("past_due")
        );
        let request = server.join().expect("join mock server");
        assert_eq!(
            request.request_line,
            "GET /v1/subscriptions/sub_123 HTTP/1.1"
        );
        assert_eq!(request.header("authorization"), "Bearer sk-test-secret");
        assert!(request.body.is_empty());
        assert!(get_subscription(&config, "sub_123/other").await.is_err());
    }
}
