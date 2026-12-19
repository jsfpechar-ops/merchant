//! Shared AES-256-GCM secret encryption for platform tokens and webhook keys.
//!
//! Stored format is `12-byte random nonce || ciphertext||tag`, so `catalog_feeds.encrypted_hmac_key`
//! and `connector_installs.encrypted_token` share one envelope. The key comes from
//! `TOKEN_ENCRYPTION_KEY` (64 hex characters = 32 bytes) and never appears in code.

use aes_gcm::aead::{Aead, AeadCore, KeyInit, OsRng};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use anyhow::Context;

pub const KEY_HEX_LEN: usize = 64;
pub const NONCE_LEN: usize = 12;
pub const ENV_KEY: &str = "TOKEN_ENCRYPTION_KEY";

fn decode_hex(raw: &str) -> anyhow::Result<Vec<u8>> {
    let text = raw.trim();
    if !text.len().is_multiple_of(2) {
        anyhow::bail!("hex value has an odd number of digits");
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(text.len() / 2);
    for pair in bytes.chunks(2) {
        let hi = (pair[0] as char)
            .to_digit(16)
            .ok_or_else(|| anyhow::anyhow!("hex value contains a non-hex character"))?;
        let lo = (pair[1] as char)
            .to_digit(16)
            .ok_or_else(|| anyhow::anyhow!("hex value contains a non-hex character"))?;
        out.push(((hi << 4) | lo) as u8);
    }
    Ok(out)
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Parses the 64-hex-character key from the environment.
pub fn encryption_key_from_env() -> anyhow::Result<[u8; 32]> {
    let raw = std::env::var(ENV_KEY)
        .with_context(|| format!("{ENV_KEY} must be set to 64 hex characters (32 bytes)"))?;
    parse_key_hex(&raw)
}

pub fn parse_key_hex(raw: &str) -> anyhow::Result<[u8; 32]> {
    if raw.trim().len() != KEY_HEX_LEN {
        anyhow::bail!("{ENV_KEY} must be exactly {KEY_HEX_LEN} hex characters (32 bytes)");
    }
    let bytes = decode_hex(raw)?;
    let mut key = [0u8; 32];
    key.copy_from_slice(&bytes);
    Ok(key)
}

pub fn key_to_hex(key: &[u8; 32]) -> String {
    encode_hex(key)
}

/// Encrypts with a fresh random nonce; the nonce is prepended to the returned bytes.
pub fn encrypt_secret(key: &[u8; 32], plaintext: &[u8]) -> anyhow::Result<Vec<u8>> {
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
    let ciphertext = cipher
        .encrypt(&nonce, plaintext)
        .map_err(|_| anyhow::anyhow!("AES-256-GCM encryption failed"))?;

    let mut out = Vec::with_capacity(NONCE_LEN + ciphertext.len());
    out.extend_from_slice(nonce.as_slice());
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

/// Reverses [`encrypt_secret`]; a wrong key or a tampered envelope is a hard error.
pub fn decrypt_secret(key: &[u8; 32], envelope: &[u8]) -> anyhow::Result<Vec<u8>> {
    if envelope.len() <= NONCE_LEN {
        anyhow::bail!("encrypted value is too short to contain a nonce");
    }
    let (nonce_bytes, ciphertext) = envelope.split_at(NONCE_LEN);
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    let nonce = Nonce::from_slice(nonce_bytes);
    cipher
        .decrypt(nonce, ciphertext)
        .map_err(|_| anyhow::anyhow!("AES-256-GCM decryption failed"))
}

/// Decrypts an envelope with the process `TOKEN_ENCRYPTION_KEY` (webhook handlers).
pub fn decrypt_with_env_key(envelope: &[u8]) -> anyhow::Result<Vec<u8>> {
    let key = encryption_key_from_env()?;
    decrypt_secret(&key, envelope)
}

/// Encrypts a plaintext with the process `TOKEN_ENCRYPTION_KEY` (connector setup scripts).
pub fn encrypt_with_env_key(plaintext: &[u8]) -> anyhow::Result<Vec<u8>> {
    let key = encryption_key_from_env()?;
    encrypt_secret(&key, plaintext)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_key() -> [u8; 32] {
        let mut key = [7u8; 32];
        key[0] = 1;
        key
    }

    #[test]
    fn round_trips_and_never_repeats_a_nonce() {
        let secret = b"shoptet-webhook-key";
        let first = encrypt_secret(&sample_key(), secret).expect("encrypt");
        let second = encrypt_secret(&sample_key(), secret).expect("encrypt");
        assert_ne!(first, second, "a fresh nonce is used per encryption");
        assert_eq!(
            first.len(),
            NONCE_LEN + secret.len() + 16,
            "nonce + ciphertext + tag"
        );
        assert_eq!(
            decrypt_secret(&sample_key(), &first).expect("decrypt"),
            secret
        );
        assert_eq!(
            decrypt_secret(&sample_key(), &second).expect("decrypt"),
            secret
        );
    }

    #[test]
    fn a_wrong_key_or_tampered_envelope_fails() {
        let envelope = encrypt_secret(&sample_key(), b"secret").expect("encrypt");
        let mut other = sample_key();
        other[1] = 9;
        assert!(decrypt_secret(&other, &envelope).is_err());

        let mut tampered = envelope.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x01;
        assert!(decrypt_secret(&sample_key(), &tampered).is_err());
        assert!(decrypt_secret(&sample_key(), b"short").is_err());
    }

    #[test]
    fn the_key_must_be_32_hex_bytes() {
        let expected = sample_key();
        let hex = key_to_hex(&expected);
        assert_eq!(hex.len(), KEY_HEX_LEN);
        assert_eq!(parse_key_hex(&hex).expect("parse"), expected);
        assert_eq!(
            parse_key_hex(&hex.to_uppercase()).expect("case-insensitive"),
            expected
        );
        assert!(parse_key_hex("zz").is_err());
        assert!(parse_key_hex(&hex[..62]).is_err());
    }
}
