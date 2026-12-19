//! Image upload validation, content-addressed storage and the static CDN mirror.
//!
//! Only PNG, JPEG and WebP are accepted, and the decision is made on magic bytes — never on the
//! filename or the declared content type. SVG, HTML and GIF are rejected: the first two because a
//! browser could execute them, the last because storefront banners have no animated slot.

use anyhow::Context;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

pub const MAX_UPLOAD_BYTES: usize = 5 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageKind {
    Png,
    Jpeg,
    WebP,
}

impl ImageKind {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::WebP => "webp",
        }
    }

    pub fn content_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::WebP => "image/webp",
        }
    }
}

const PNG_MAGIC: [u8; 8] = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];

pub fn detect_image(bytes: &[u8]) -> Option<ImageKind> {
    if bytes.len() >= PNG_MAGIC.len() && bytes[..PNG_MAGIC.len()] == PNG_MAGIC {
        return Some(ImageKind::Png);
    }
    if bytes.len() >= 3 && bytes[..3] == [0xFF, 0xD8, 0xFF] {
        return Some(ImageKind::Jpeg);
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(ImageKind::WebP);
    }
    None
}

/// Deterministic content hash used as the immutable media filename.
pub fn content_hash(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(32);
    for byte in digest.iter().take(16) {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

pub fn is_valid_hash(hash: &str) -> bool {
    hash.len() == 32 && hash.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Validates and stores an upload, returning the detected kind and the content hash.
pub fn store_media(dir: &Path, bytes: &[u8]) -> anyhow::Result<(ImageKind, String)> {
    if bytes.is_empty() {
        anyhow::bail!("upload is empty");
    }
    if bytes.len() > MAX_UPLOAD_BYTES {
        anyhow::bail!("upload exceeds the {MAX_UPLOAD_BYTES}-byte limit");
    }
    let kind = detect_image(bytes)
        .ok_or_else(|| anyhow::anyhow!("only PNG, JPEG and WebP images are accepted"))?;
    let hash = content_hash(bytes);
    std::fs::create_dir_all(dir).context("create media directory")?;
    let path = media_path(dir, &hash);
    if !path.exists() {
        let temporary = path.with_extension("tmp");
        std::fs::write(&temporary, bytes).context("write media file")?;
        std::fs::rename(&temporary, &path).context("commit media file")?;
    }
    Ok((kind, hash))
}

pub fn media_path(dir: &Path, hash: &str) -> PathBuf {
    dir.join(format!("{hash}.bin"))
}

pub fn read_media(dir: &Path, hash: &str) -> anyhow::Result<Option<(ImageKind, Vec<u8>)>> {
    if !is_valid_hash(hash) {
        return Ok(None);
    }
    let path = media_path(dir, hash);
    if !path.exists() {
        return Ok(None);
    }
    let bytes = std::fs::read(&path).context("read media file")?;
    match detect_image(&bytes) {
        Some(kind) => Ok(Some((kind, bytes))),
        None => Ok(None),
    }
}

/// The immutable object key of a stored banner: `m/{hash}.{ext}`.
pub fn banner_key(hash: &str, kind: ImageKind) -> String {
    sc_storage::banner_object_key(hash, kind.extension())
}

/// Stores one banner on the CDN and returns the URL a storefront must load.
///
/// The key is content-addressed, so an identical re-upload is a single `HEAD` and costs no Class A
/// write. Behind a configured `CDN_PUBLIC_BASE_URL` the returned URL is absolute `https://` — a
/// relative `/m/...` would be resolved against the merchant's own shop host and 404 there.
pub async fn store_banner(
    store: &dyn sc_storage::ObjectStore,
    hash: &str,
    kind: ImageKind,
    bytes: &[u8],
) -> anyhow::Result<String> {
    if !is_valid_hash(hash) {
        anyhow::bail!("refusing to store an invalid content hash");
    }
    let key = banner_key(hash, kind);
    if !store.head_object(&key).await? {
        store
            .put_object(
                &key,
                bytes::Bytes::copy_from_slice(bytes),
                kind.content_type(),
                sc_storage::CACHE_CONTROL_IMMUTABLE,
            )
            .await?;
    }
    Ok(store.public_url(&key))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52,
    ];

    #[test]
    fn accepts_png_jpeg_and_webp_magic_bytes() {
        assert_eq!(detect_image(PNG), Some(ImageKind::Png));
        assert_eq!(
            detect_image(&[0xFF, 0xD8, 0xFF, 0xE0]),
            Some(ImageKind::Jpeg)
        );
        assert_eq!(detect_image(b"GIF89a...."), None);
        let mut webp = Vec::from(*b"RIFF");
        webp.extend_from_slice(&[0, 0, 0, 0]);
        webp.extend_from_slice(b"WEBPVP8 ");
        assert_eq!(detect_image(&webp), Some(ImageKind::WebP));
    }

    #[test]
    fn rejects_svg_and_html() {
        assert_eq!(
            detect_image(b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>"),
            None
        );
        assert_eq!(detect_image(b"<html><body>x</body></html>"), None);
        assert_eq!(detect_image(b"<?xml version=\"1.0\"?><svg/>"), None);
        assert_eq!(detect_image(b""), None);
    }

    #[test]
    fn content_hash_is_deterministic_and_filename_safe() {
        let first = content_hash(PNG);
        assert_eq!(first, content_hash(PNG));
        assert_eq!(first.len(), 32);
        assert!(is_valid_hash(&first));
        assert!(!is_valid_hash("../etc/passwd"));
        assert!(!is_valid_hash("zzzz"));
        assert_ne!(first, content_hash(&[0xFF, 0xD8, 0xFF]));
    }

    #[test]
    fn store_rejects_svg_and_accepts_png() {
        let dir = std::env::temp_dir().join(format!("sc-media-{}", uuid::Uuid::new_v4()));
        let error = store_media(&dir, b"<svg/>").expect_err("svg must be rejected");
        assert!(error.to_string().contains("PNG, JPEG and WebP"));

        let (kind, hash) = store_media(&dir, PNG).expect("png accepted");
        assert_eq!(kind, ImageKind::Png);
        let read = read_media(&dir, &hash).expect("read").expect("present");
        assert_eq!(read.0, ImageKind::Png);
        assert_eq!(read.1, PNG);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The `09p` matrix row for a Shoptet storefront: with `CDN_PUBLIC_BASE_URL` configured an
    /// upload must store an absolute `https://cdn.../m/<32-hex>.png`, never a relative `/m/...`.
    #[tokio::test]
    async fn a_configured_cdn_yields_an_absolute_https_banner_url() {
        let dir = std::env::temp_dir().join(format!("sc-cdn-{}", uuid::Uuid::new_v4()));
        let store = sc_storage::LocalObjectStore::new(&dir, "https://cdn.merchant.example.eu");
        let hash = content_hash(PNG);

        let url = store_banner(&store, &hash, ImageKind::Png, PNG)
            .await
            .expect("store");
        assert_eq!(url, format!("https://cdn.merchant.example.eu/m/{hash}.png"));
        assert_eq!(hash.len(), 32);
        let key = banner_key(&hash, ImageKind::Png);
        assert_eq!(key, format!("m/{hash}.png"));
        let written = std::fs::read(dir.join("m").join(format!("{hash}.png"))).expect("uploaded");
        assert_eq!(written, PNG);

        // Re-uploading identical bytes is a `HEAD` hit, never a second class A write.
        let again = store_banner(&store, &hash, ImageKind::Png, PNG)
            .await
            .expect("store again");
        assert_eq!(again, url);
        assert!(store_banner(&store, "../escape", ImageKind::Png, PNG)
            .await
            .is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Without a CDN origin the banner is only readable through the authenticated media route,
    /// which is what offline Playwright and integration runs rely on.
    #[tokio::test]
    async fn an_unconfigured_cdn_falls_back_to_the_authenticated_media_route() {
        let dir = std::env::temp_dir().join(format!("sc-cdn-{}", uuid::Uuid::new_v4()));
        let store = sc_storage::LocalObjectStore::new(&dir, "");
        let hash = content_hash(PNG);
        let url = store_banner(&store, &hash, ImageKind::Png, PNG)
            .await
            .expect("store");
        assert_eq!(url, format!("/media/{hash}"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oversized_uploads_are_rejected_before_hashing() {
        let dir = std::env::temp_dir().join(format!("sc-media-{}", uuid::Uuid::new_v4()));
        let mut huge = Vec::from(PNG);
        huge.resize(MAX_UPLOAD_BYTES + 1, 0);
        let error = store_media(&dir, &huge).expect_err("too large");
        assert!(error.to_string().contains("exceeds"));
    }
}
