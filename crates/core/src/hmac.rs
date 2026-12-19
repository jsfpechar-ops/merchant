//! Constant-time HMAC-SHA256 helpers shared by the connector crates.
//!
//! Connectors verify their own header name and body framing, but the cryptography is identical, so
//! it lives here once: a signature comparison that is not constant time is a timing oracle, and a
//! hand-rolled hex decoder is a second place to get that wrong.

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;

/// The 32-byte digest a hexadecimal header carries, or `None` when it is not exactly 64 hex chars.
pub fn decode_hex_32(header: &str) -> Option<[u8; 32]> {
    let text = header.trim();
    if text.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    let bytes = text.as_bytes();
    for index in 0..32 {
        let hi = (bytes[index * 2] as char).to_digit(16)?;
        let lo = (bytes[index * 2 + 1] as char).to_digit(16)?;
        out[index] = ((hi << 4) | lo) as u8;
    }
    Some(out)
}

/// Verifies a hexadecimal HMAC-SHA256 header against the raw body in constant time.
pub fn verify_hex_hmac_sha256(secret: &[u8], body: &[u8], header: &str) -> bool {
    match (decode_hex_32(header), sign_hmac_sha256(secret, body)) {
        (Some(provided), Some(expected)) => provided.as_slice().ct_eq(&expected).into(),
        _ => false,
    }
}

/// The digest an honest sender puts in the header; `None` for an empty key.
pub fn sign_hmac_sha256(secret: &[u8], body: &[u8]) -> Option<[u8; 32]> {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).ok()?;
    mac.update(body);
    Some(mac.finalize().into_bytes().into())
}

/// Lower-case hex of a digest, for diagnostics and tests.
pub fn to_hex(digest: &[u8]) -> String {
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &[u8] = b"web-embed-test-key";
    const BODY: &[u8] = br#"{"shop_id":1}"#;

    #[test]
    fn a_signature_round_trips() {
        let digest = sign_hmac_sha256(KEY, BODY).expect("sign");
        let header = to_hex(&digest);
        assert_eq!(header.len(), 64);
        assert!(verify_hex_hmac_sha256(KEY, BODY, &header));
        assert!(verify_hex_hmac_sha256(KEY, BODY, &format!("  {header}  ")));
    }

    #[test]
    fn a_wrong_key_body_or_header_is_rejected() {
        let header = to_hex(&sign_hmac_sha256(KEY, BODY).expect("sign"));
        assert!(!verify_hex_hmac_sha256(b"other", BODY, &header));
        assert!(!verify_hex_hmac_sha256(KEY, br#"{"shop_id":2}"#, &header));
        assert!(!verify_hex_hmac_sha256(KEY, BODY, ""));
        assert!(!verify_hex_hmac_sha256(KEY, BODY, "not-hex"));
        assert!(!verify_hex_hmac_sha256(KEY, BODY, &"0".repeat(63)));
        assert!(!verify_hex_hmac_sha256(KEY, BODY, &"0".repeat(66)));
    }

    #[test]
    fn decoding_rejects_anything_that_is_not_32_bytes_of_hex() {
        assert!(decode_hex_32(&"a".repeat(64)).is_some());
        assert!(decode_hex_32(&"g".repeat(64)).is_none());
        assert!(decode_hex_32("").is_none());
    }
}
