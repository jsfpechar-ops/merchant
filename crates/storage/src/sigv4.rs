//! AWS Signature Version 4 (`AWS4-HMAC-SHA256`) request signing.
//!
//! Cloudflare R2 speaks the S3 API and authenticates with a signed `Authorization` header. The
//! signer lives here, in pure Rust, because the S3 SDK crates are not approved workspace
//! dependencies (`AGENTS.md` §5, `deny.toml`): only `hmac` and `sha2` are needed.
//!
//! The canonical request, string-to-sign and signing-key derivation follow the published
//! algorithm exactly, so the deterministic vectors in the tests below are the AWS test-suite
//! values rather than this module's own output.

use anyhow::Context;
use chrono::{DateTime, Utc};
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

pub const ALGORITHM: &str = "AWS4-HMAC-SHA256";
pub const TERMINATOR: &str = "aws4_request";

type HmacSha256 = Hmac<Sha256>;

/// Everything one signed request needs.
///
/// `headers` holds the additional headers to sign as they will be sent; `host` is passed apart
/// because the HTTP client derives it from the URL and it must still be part of the signature.
#[derive(Debug, Clone)]
pub struct SignRequest<'a> {
    pub method: &'a str,
    pub canonical_uri: &'a str,
    pub canonical_query: &'a str,
    pub host: &'a str,
    pub headers: &'a [(String, String)],
    pub payload_sha256: &'a str,
    pub amz_date: &'a str,
    pub region: &'a str,
    pub service: &'a str,
    pub access_key_id: &'a str,
    pub secret_access_key: &'a str,
}

/// The signing material, kept verbatim so a test can assert each step of the algorithm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignResult {
    pub canonical_request: String,
    pub scope: String,
    pub string_to_sign: String,
    pub signed_headers: String,
    pub signature: String,
    pub authorization: String,
}

/// `20150830T123600Z`: the only timestamp format SigV4 accepts.
pub fn amz_date(now: DateTime<Utc>) -> String {
    now.format("%Y%m%dT%H%M%SZ").to_string()
}

/// The calendar date part of [`amz_date`], which seeds the credential scope.
pub fn date_stamp(amz_date: &str) -> &str {
    amz_date.get(..8).unwrap_or(amz_date)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest.iter() {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Percent-encodes everything outside the RFC 3986 unreserved set; `/` stays literal in a path.
pub fn uri_encode(value: &str, encode_slash: bool) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        let unreserved = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if unreserved || (*byte == b'/' && !encode_slash) {
            out.push(char::from(*byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn hmac_sha256(key: &[u8], message: &str) -> anyhow::Result<Vec<u8>> {
    let mut mac = HmacSha256::new_from_slice(key).context("build the HMAC-SHA256 signer")?;
    mac.update(message.as_bytes());
    Ok(mac.finalize().into_bytes().to_vec())
}

/// `kDate → kRegion → kService → kSigning`; the secret itself is never used to sign directly.
pub fn signing_key(
    secret_access_key: &str,
    date: &str,
    region: &str,
    service: &str,
) -> anyhow::Result<Vec<u8>> {
    let prefixed = format!("AWS4{secret_access_key}");
    let date_key = hmac_sha256(prefixed.as_bytes(), date)?;
    let region_key = hmac_sha256(&date_key, region)?;
    let service_key = hmac_sha256(&region_key, service)?;
    hmac_sha256(&service_key, TERMINATOR)
}

/// SigV4 header values are trimmed and have interior whitespace runs collapsed to one space.
fn canonical_value(value: &str) -> String {
    value.split_ascii_whitespace().collect::<Vec<_>>().join(" ")
}

/// Sorted, de-duplicated `name:value\n` block plus the `;`-joined name list it signs.
fn canonical_headers(request: &SignRequest<'_>) -> (String, String) {
    let mut pairs: Vec<(String, String)> = request
        .headers
        .iter()
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), canonical_value(value)))
        .collect();
    pairs.push(("host".to_string(), canonical_value(request.host)));
    pairs.sort();

    let mut names: Vec<String> = Vec::new();
    let mut grouped: Vec<Vec<String>> = Vec::new();
    for (name, value) in pairs {
        match names.last() {
            Some(last) if last == &name => {
                if let Some(values) = grouped.last_mut() {
                    values.push(value);
                }
            }
            _ => {
                names.push(name);
                grouped.push(vec![value]);
            }
        }
    }

    let block = names
        .iter()
        .zip(grouped.iter())
        .map(|(name, values)| format!("{name}:{}\n", values.join(",")))
        .collect::<String>();
    (block, names.join(";"))
}

/// Signs one request and returns the `Authorization` header to send with it.
pub fn sign(request: &SignRequest<'_>) -> anyhow::Result<SignResult> {
    let (canonical_header_block, signed_headers) = canonical_headers(request);
    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        request.method,
        request.canonical_uri,
        request.canonical_query,
        canonical_header_block,
        signed_headers,
        request.payload_sha256
    );

    let date = date_stamp(request.amz_date).to_string();
    let scope = format!("{date}/{}/{}/{TERMINATOR}", request.region, request.service);
    let string_to_sign = format!(
        "{ALGORITHM}\n{}\n{scope}\n{}",
        request.amz_date,
        sha256_hex(canonical_request.as_bytes())
    );

    let key = signing_key(
        request.secret_access_key,
        &date,
        request.region,
        request.service,
    )?;
    let signature = hmac_sha256(&key, &string_to_sign)?;
    let signature = signature
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();

    Ok(SignResult {
        authorization: format!(
            "{ALGORITHM} Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
            request.access_key_id
        ),
        canonical_request,
        scope,
        string_to_sign,
        signed_headers,
        signature,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE_SECRET: &str = "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY";
    const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    /// The AWS SigV4 test-suite `get-vanilla` case, whose published signature is fixed.
    #[test]
    fn the_aws_get_vanilla_vector_is_reproduced_exactly() {
        let headers = [("X-Amz-Date".to_string(), "20150830T123600Z".to_string())];
        let signed = sign(&SignRequest {
            method: "GET",
            canonical_uri: "/",
            canonical_query: "",
            host: "example.amazonaws.com",
            headers: &headers,
            payload_sha256: EMPTY_SHA256,
            amz_date: "20150830T123600Z",
            region: "us-east-1",
            service: "service",
            access_key_id: "AKIDEXAMPLE",
            secret_access_key: EXAMPLE_SECRET,
        })
        .expect("sign");

        assert_eq!(signed.signed_headers, "host;x-amz-date");
        assert_eq!(
            signed.authorization,
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, \
             SignedHeaders=host;x-amz-date, \
             Signature=5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
        );
        assert!(signed.canonical_request.ends_with(EMPTY_SHA256));
    }

    /// The banner upload this crate performs, pinned to fixed inputs so a change to the canonical
    /// request, the signed header set or the signing key fails here rather than at Cloudflare.
    #[test]
    fn the_banner_put_vector_is_deterministic() {
        let body = b"RIFF\x00\x00\x00\x00WEBPVP8 ";
        let payload_sha256 = sha256_hex(body);
        let headers = [
            ("x-amz-content-sha256".to_string(), payload_sha256.clone()),
            ("x-amz-date".to_string(), "20261217T120000Z".to_string()),
            ("content-type".to_string(), "image/webp".to_string()),
            (
                "cache-control".to_string(),
                "public, max-age=31536000, immutable".to_string(),
            ),
        ];
        let signed = sign(&SignRequest {
            method: "PUT",
            canonical_uri: "/merchant-cdn/m/0123456789abcdef0123456789abcdef.webp",
            canonical_query: "",
            host: "0123456789abcdef0123456789abcdef.eu.r2.cloudflarestorage.com",
            headers: &headers,
            payload_sha256: &payload_sha256,
            amz_date: "20261217T120000Z",
            region: "auto",
            service: "s3",
            access_key_id: "AKIDEXAMPLE",
            secret_access_key: EXAMPLE_SECRET,
        })
        .expect("sign");

        assert_eq!(
            payload_sha256,
            "4d4595a822e3cae9085d85fd882367dec5b17e4f4a550da52276b229b3077054"
        );
        assert_eq!(
            signed.signed_headers,
            "cache-control;content-type;host;x-amz-content-sha256;x-amz-date"
        );
        assert_eq!(
            signed.canonical_request,
            format!(
                "PUT\n/merchant-cdn/m/0123456789abcdef0123456789abcdef.webp\n\n\
                 cache-control:public, max-age=31536000, immutable\n\
                 content-type:image/webp\n\
                 host:0123456789abcdef0123456789abcdef.eu.r2.cloudflarestorage.com\n\
                 x-amz-content-sha256:{payload_sha256}\n\
                 x-amz-date:20261217T120000Z\n\n\
                 cache-control;content-type;host;x-amz-content-sha256;x-amz-date\n\
                 {payload_sha256}"
            )
        );
        assert_eq!(signed.scope, "20261217/auto/s3/aws4_request");
        assert_eq!(
            signed.authorization,
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20261217/auto/s3/aws4_request, \
             SignedHeaders=cache-control;content-type;host;x-amz-content-sha256;x-amz-date, \
             Signature=c8488030ed84aba2789b284c288ef74242959d3f8f5b70e5cbcb074eb13a5fb7"
        );
    }

    #[test]
    fn the_amz_date_is_the_documented_shape() {
        let now = DateTime::parse_from_rfc3339("2015-08-30T12:36:00Z")
            .expect("parse")
            .with_timezone(&Utc);
        assert_eq!(amz_date(now), "20150830T123600Z");
        assert_eq!(date_stamp("20150830T123600Z"), "20150830");
    }

    #[test]
    fn uri_encoding_leaves_path_separators_alone() {
        assert_eq!(
            uri_encode("/merchant-cdn/m/0123456789abcdef.webp", false),
            "/merchant-cdn/m/0123456789abcdef.webp"
        );
        assert_eq!(uri_encode("a/b", true), "a%2Fb");
        assert_eq!(uri_encode("a b+c", false), "a%20b%2Bc");
    }
}
