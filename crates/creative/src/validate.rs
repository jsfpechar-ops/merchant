//! Upload validation: format, resolution per target placement and file size
//! (`docs/AGENTIC.md` §4 step 1).
//!
//! Decoding is local and deterministic: no AI provider, no network, no `ort` runtime required.

use crate::crop::PlacementFormat;
use image::ImageDecoder;
use serde::{Deserialize, Serialize};

/// Hard upload cap. Bigger files are rejected before any decode work happens.
pub const MAX_UPLOAD_BYTES: usize = 5 * 1024 * 1024;
/// Smallest accepted source, in pixels: below this every hero crop would be an upscale.
pub const MIN_SOURCE_WIDTH: u32 = 600;
pub const MIN_SOURCE_HEIGHT: u32 = 600;
/// Largest accepted source, in pixels: protects memory during decoding.
pub const MAX_SOURCE_EDGE: u32 = 8_000;
/// Ceiling on what one decode may allocate, so a file that passes the edge check still cannot
/// exhaust the process while its pixels are materialised.
pub const MAX_DECODE_ALLOC_BYTES: u64 = 128 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageFormat {
    Png,
    Jpeg,
    Webp,
}

impl ImageFormat {
    pub fn content_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
        }
    }

    pub fn from_magic(bytes: &[u8]) -> Option<Self> {
        match image::guess_format(bytes).ok()? {
            image::ImageFormat::Png => Some(Self::Png),
            image::ImageFormat::Jpeg => Some(Self::Jpeg),
            image::ImageFormat::WebP => Some(Self::Webp),
            _ => None,
        }
    }
}

/// A decoded source image: dimensions plus a downscaled luma plane for saliency.
#[derive(Debug, Clone)]
pub struct DecodedImage {
    pub format: ImageFormat,
    pub width: u32,
    pub height: u32,
    /// Luma plane, `width / luma_block` by `height / luma_block`, used by [`crate::saliency`].
    pub luma: Vec<u8>,
    pub luma_width: u32,
    pub luma_height: u32,
    pub luma_block: u32,
}

impl DecodedImage {
    pub fn aspect_is_landscape(&self) -> bool {
        self.width >= self.height
    }

    pub fn pixel_count(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ImageError {
    #[error("the upload is larger than {MAX_UPLOAD_BYTES} bytes")]
    TooLarge,
    #[error("the upload is empty")]
    Empty,
    #[error("unsupported image format; only PNG, JPEG and WebP are accepted")]
    UnsupportedFormat,
    #[error("the image could not be decoded: {0}")]
    Decode(String),
    #[error("the image is {width}x{height}; at least {MIN_SOURCE_WIDTH}x{MIN_SOURCE_HEIGHT} is required")]
    TooSmall { width: u32, height: u32 },
    #[error("the image is {width}x{height}; the longest edge may be {MAX_SOURCE_EDGE}")]
    TooBig { width: u32, height: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationReport {
    pub format: ImageFormat,
    pub width: u32,
    pub height: u32,
    pub bytes: usize,
    /// Formats the source is large enough for without upscaling.
    pub native_formats: Vec<String>,
    /// Formats that would need an upscale, with a warning the owner sees.
    pub upscale_warnings: Vec<String>,
}

/// Decoder bounds: a bomb is refused on its header, before a pixel buffer exists.
fn source_limits() -> image::Limits {
    let mut limits = image::Limits::no_limits();
    limits.max_image_width = Some(MAX_SOURCE_EDGE);
    limits.max_image_height = Some(MAX_SOURCE_EDGE);
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    limits
}

/// The edges a header claims, read with the edge limits lifted: used only to name the dimensions
/// in [`ImageError::TooBig`] after the bounded decoder already refused the file.
fn claimed_dimensions(bytes: &[u8]) -> (u32, u32) {
    let reader = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format();
    let Ok(mut reader) = reader else {
        return (0, 0);
    };
    let mut limits = image::Limits::no_limits();
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    reader.limits(limits);
    match reader.into_decoder() {
        Ok(decoder) => decoder.dimensions(),
        Err(_) => (0, 0),
    }
}

/// Decodes and validates an upload for the given target placements.
pub fn validate_upload(
    bytes: &[u8],
    targets: &[PlacementFormat],
) -> Result<(DecodedImage, ValidationReport), ImageError> {
    if bytes.is_empty() {
        return Err(ImageError::Empty);
    }
    if bytes.len() > MAX_UPLOAD_BYTES {
        return Err(ImageError::TooLarge);
    }
    let format = ImageFormat::from_magic(bytes).ok_or(ImageError::UnsupportedFormat)?;
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| ImageError::Decode(error.to_string()))?;
    reader.limits(source_limits());
    let decoder = match reader.into_decoder() {
        Ok(decoder) => decoder,
        Err(image::ImageError::Limits(_)) => {
            let (width, height) = claimed_dimensions(bytes);
            return Err(ImageError::TooBig { width, height });
        }
        Err(error) => return Err(ImageError::Decode(error.to_string())),
    };
    let (width, height) = decoder.dimensions();
    if width == 0 || height == 0 {
        return Err(ImageError::Decode("zero dimensions".to_string()));
    }
    if width < MIN_SOURCE_WIDTH || height < MIN_SOURCE_HEIGHT {
        return Err(ImageError::TooSmall { width, height });
    }
    if width > MAX_SOURCE_EDGE || height > MAX_SOURCE_EDGE {
        return Err(ImageError::TooBig { width, height });
    }
    let decoded = image::DynamicImage::from_decoder(decoder)
        .map_err(|error| ImageError::Decode(error.to_string()))?;

    let luma_block = (width.min(height) / 64).max(1);
    let luma_width = (width / luma_block).max(1);
    let luma_height = (height / luma_block).max(1);
    let luma_image = decoded.to_luma8();
    let mut luma = vec![0_u8; (luma_width * luma_height) as usize];
    for cell_y in 0..luma_height {
        for cell_x in 0..luma_width {
            let x = (cell_x * luma_block).min(width - 1);
            let y = (cell_y * luma_block).min(height - 1);
            luma[(cell_y * luma_width + cell_x) as usize] = luma_image.get_pixel(x, y).0[0];
        }
    }

    let mut native_formats = Vec::new();
    let mut upscale_warnings = Vec::new();
    for target in targets {
        if target.fits_without_upscale(width, height) {
            native_formats.push(target.label().to_string());
        } else {
            upscale_warnings.push(format!(
                "{} would be upscaled from {width}x{height}",
                target.label()
            ));
        }
    }

    let report = ValidationReport {
        format,
        width,
        height,
        bytes: bytes.len(),
        native_formats,
        upscale_warnings,
    };
    Ok((
        DecodedImage {
            format,
            width,
            height,
            luma,
            luma_width,
            luma_height,
            luma_block,
        },
        report,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::png_with_bright_block;

    /// Bitwise CRC-32 (ISO-HDLC), the checksum every PNG chunk carries.
    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for byte in bytes {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    fn push_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let mut crc_input = Vec::with_capacity(kind.len() + data.len());
        crc_input.extend_from_slice(kind);
        crc_input.extend_from_slice(data);
        out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
    }

    /// A PNG whose header claims `width` x `height` and whose `IDAT` holds two bytes: enough for a
    /// decoder to report the edges, and nothing it could ever allocate pixels from.
    fn png_header_claiming(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Vec::from([0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]);
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
        push_chunk(&mut bytes, b"IHDR", &ihdr);
        push_chunk(&mut bytes, b"IDAT", &[0x78, 0x01]);
        push_chunk(&mut bytes, b"IEND", &[]);
        bytes
    }

    #[test]
    fn text_uploads_are_rejected_before_decoding() {
        let error = validate_upload(b"<html>not an image</html>", &PlacementFormat::ALL)
            .expect_err("html is not an image");
        assert!(matches!(error, ImageError::UnsupportedFormat));
    }

    #[test]
    fn gif_uploads_are_rejected_before_decoding() {
        let gif = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff";
        let error = validate_upload(gif, &PlacementFormat::ALL).expect_err("gif is not allowed");
        assert!(matches!(error, ImageError::UnsupportedFormat));
    }

    #[test]
    fn a_decompression_bomb_is_rejected_on_its_header() {
        let bomb = png_header_claiming(20_000, 20_000);
        let error = validate_upload(&bomb, &PlacementFormat::ALL).expect_err("bomb");
        assert!(
            matches!(
                error,
                ImageError::TooBig {
                    width: 20_000,
                    height: 20_000
                }
            ),
            "{error}"
        );
    }

    #[test]
    fn empty_and_oversized_uploads_are_rejected() {
        assert!(matches!(
            validate_upload(&[], &PlacementFormat::ALL).expect_err("empty"),
            ImageError::Empty
        ));
        let oversized = vec![0_u8; MAX_UPLOAD_BYTES + 1];
        assert!(matches!(
            validate_upload(&oversized, &PlacementFormat::ALL).expect_err("too large"),
            ImageError::TooLarge
        ));
    }

    #[test]
    fn a_valid_png_reports_native_and_upscaled_targets() {
        let bytes = png_with_bright_block(1_200, 1_200, 700, 200, 300, 200);
        let (image, report) = validate_upload(&bytes, &PlacementFormat::ALL).expect("valid png");
        assert_eq!(image.format, ImageFormat::Png);
        assert_eq!((image.width, image.height), (1_200, 1_200));
        assert_eq!(report.width, 1_200);
        assert!(report.native_formats.contains(&"tile_1x1".to_string()));
        assert!(!image.luma.is_empty());
    }

    #[test]
    fn tiny_images_cannot_fill_a_hero_slot() {
        let bytes = png_with_bright_block(320, 200, 40, 40, 100, 80);
        let error = validate_upload(&bytes, &PlacementFormat::ALL).expect_err("too small");
        assert!(matches!(error, ImageError::TooSmall { .. }));
    }
}
