//! Smart crops for every placement format (`docs/AGENTIC.md` §4 step 4).
//!
//! Aspect ratios are exact and enforced with integer cross-multiplication, crops always stay
//! inside the source, and the focal point plus a safe zone around it are preserved so text is
//! never cut off. Works entirely offline.

use crate::saliency::{PixelBox, Saliency};
use crate::validate::{ImageError, ImageFormat, MAX_DECODE_ALLOC_BYTES, MAX_SOURCE_EDGE};
use image::ImageEncoder;
use serde::{Deserialize, Serialize};

/// Storefront formats that need their own crop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlacementFormat {
    Hero16x9,
    Hero21x9,
    Mobile4x5,
    Strip,
    Skyscraper300x600,
    HalfPage160x600,
    Tile1x1,
}

impl PlacementFormat {
    pub const ALL: [PlacementFormat; 7] = [
        PlacementFormat::Hero16x9,
        PlacementFormat::Hero21x9,
        PlacementFormat::Mobile4x5,
        PlacementFormat::Strip,
        PlacementFormat::Skyscraper300x600,
        PlacementFormat::HalfPage160x600,
        PlacementFormat::Tile1x1,
    ];

    /// `(width, height)` of the aspect ratio, in its lowest exact form.
    pub fn aspect(self) -> (u32, u32) {
        match self {
            Self::Hero16x9 => (16, 9),
            Self::Hero21x9 => (21, 9),
            Self::Mobile4x5 => (4, 5),
            Self::Strip => (8, 1),
            Self::Skyscraper300x600 => (300, 600),
            Self::HalfPage160x600 => (160, 600),
            Self::Tile1x1 => (1, 1),
        }
    }

    /// Rendered size in CSS pixels, used for the upscale check.
    pub fn render_size(self) -> (u32, u32) {
        match self {
            Self::Hero16x9 => (1600, 900),
            Self::Hero21x9 => (1680, 720),
            Self::Mobile4x5 => (800, 1000),
            Self::Strip => (1280, 160),
            Self::Skyscraper300x600 => (300, 600),
            Self::HalfPage160x600 => (160, 600),
            Self::Tile1x1 => (600, 600),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Hero16x9 => "hero_16x9",
            Self::Hero21x9 => "hero_21x9",
            Self::Mobile4x5 => "mobile_4x5",
            Self::Strip => "strip",
            Self::Skyscraper300x600 => "skyscraper_300x600",
            Self::HalfPage160x600 => "half_page_160x600",
            Self::Tile1x1 => "tile_1x1",
        }
    }

    /// `true` when the largest possible crop still covers the rendered size at 1x.
    pub fn fits_without_upscale(self, source_width: u32, source_height: u32) -> bool {
        let (width, height) = self.largest_crop(source_width, source_height);
        let (render_width, render_height) = self.render_size();
        width >= render_width && height >= render_height
    }

    /// The largest crop of this aspect that fits the source.
    ///
    /// The ratio is reduced to its lowest terms and then scaled by one integer factor, so the
    /// crop has the exact aspect ratio for every source size (no rounding, no drift).
    pub fn largest_crop(self, source_width: u32, source_height: u32) -> (u32, u32) {
        if source_width == 0 || source_height == 0 {
            return (0, 0);
        }
        let (aw, ah) = reduce(self.aspect());
        let scale = (source_width / aw).min(source_height / ah);
        if scale == 0 {
            return (0, 0);
        }
        (aw * scale, ah * scale)
    }
}

/// One computed crop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CropRect {
    pub format: PlacementFormat,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub source_width: u32,
    pub source_height: u32,
    /// `true` when the crop is smaller than the rendered slot, so the browser upscales it.
    pub upscaled: bool,
}

impl CropRect {
    pub fn aspect(self) -> (u32, u32) {
        self.format.aspect()
    }

    /// Exact aspect check using integer cross-multiplication, so a 16:9 crop can never be 1.77.
    pub fn has_exact_aspect(&self) -> bool {
        let (aw, ah) = reduce(self.aspect());
        u64::from(self.width) * u64::from(ah) == u64::from(aw) * u64::from(self.height)
    }

    pub fn contains(&self, x: u32, y: u32) -> bool {
        x >= self.x && x < self.x + self.width && y >= self.y && y < self.y + self.height
    }

    pub fn contains_box(&self, area: PixelBox) -> bool {
        area.x >= self.x
            && area.y >= self.y
            && area.right() <= self.x + self.width
            && area.bottom() <= self.y + self.height
    }
}

fn gcd(mut left: u32, mut right: u32) -> u32 {
    while right != 0 {
        let remainder = left % right;
        left = right;
        right = remainder;
    }
    left.max(1)
}

/// Reduces an aspect ratio to its lowest terms, so `21:9` and `7:3` are the same crop.
pub fn reduce((width, height): (u32, u32)) -> (u32, u32) {
    let divisor = gcd(width, height);
    ((width / divisor).max(1), (height / divisor).max(1))
}

/// Safe-zone margin kept around the subject so overlaid HTML text never covers it.
fn safe_margin(width: u32, height: u32) -> u32 {
    (width.min(height) / 20).max(2)
}

/// Computes the crop for one placement: anchored on the focal point, kept clear of the source
/// edges, and shifted when needed so the whole subject stays inside with a safe margin.
pub fn crop_for(
    format: PlacementFormat,
    source_width: u32,
    source_height: u32,
    focal_x: u32,
    focal_y: u32,
    subject: PixelBox,
) -> CropRect {
    let (width, height) = format.largest_crop(source_width, source_height);
    if width == 0 || height == 0 {
        return CropRect {
            format,
            x: 0,
            y: 0,
            width,
            height,
            source_width,
            source_height,
            upscaled: true,
        };
    }

    let max_x = source_width.saturating_sub(width);
    let max_y = source_height.saturating_sub(height);
    let mut x = focal_x.saturating_sub(width / 2).min(max_x);
    let mut y = focal_y.saturating_sub(height / 2).min(max_y);

    let margin = safe_margin(width, height);
    if subject.width + margin * 2 <= width {
        if subject.x < x + margin {
            x = subject.x.saturating_sub(margin);
        }
        if subject.right() + margin > x + width {
            x = subject.right().saturating_add(margin).saturating_sub(width);
        }
    }
    if subject.height + margin * 2 <= height {
        if subject.y < y + margin {
            y = subject.y.saturating_sub(margin);
        }
        if subject.bottom() + margin > y + height {
            y = subject
                .bottom()
                .saturating_add(margin)
                .saturating_sub(height);
        }
    }

    x = x.min(max_x);
    y = y.min(max_y);

    let (render_width, render_height) = format.render_size();
    CropRect {
        format,
        x,
        y,
        width,
        height,
        source_width,
        source_height,
        upscaled: width < render_width || height < render_height,
    }
}

/// Crops for every requested format, computed from one saliency result.
pub fn crops_for_all(
    formats: &[PlacementFormat],
    source_width: u32,
    source_height: u32,
    saliency: &Saliency,
) -> Vec<CropRect> {
    formats
        .iter()
        .map(|format| {
            crop_for(
                *format,
                source_width,
                source_height,
                saliency.focal_x,
                saliency.focal_y,
                saliency.subject,
            )
        })
        .collect()
}

/// Clamps a normalized focal coordinate into `0.0..=1.0`. `NaN` and infinities fall back to the
/// center, so a malformed form field can never panic the crop or push it outside the source.
fn unit(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.5
    }
}

/// Computes a crop rectangle centered around normalized `(focal_x, focal_y)` in `0.0..=1.0`,
/// clamped strictly inside `(width, height)` with exact target aspect ratio for `format`.
pub fn crop_around_focal(
    width: u32,
    height: u32,
    format: PlacementFormat,
    focal_x: f32,
    focal_y: f32,
) -> CropRect {
    let (crop_width, crop_height) = format.largest_crop(width, height);
    if crop_width == 0 || crop_height == 0 {
        return CropRect {
            format,
            x: 0,
            y: 0,
            width: crop_width,
            height: crop_height,
            source_width: width,
            source_height: height,
            upscaled: true,
        };
    }
    let focal_px_x = (unit(focal_x) * width as f32) as u32;
    let focal_px_y = (unit(focal_y) * height as f32) as u32;
    let max_x = width.saturating_sub(crop_width);
    let max_y = height.saturating_sub(crop_height);
    let x = focal_px_x.saturating_sub(crop_width / 2).min(max_x);
    let y = focal_px_y.saturating_sub(crop_height / 2).min(max_y);
    let (render_width, render_height) = format.render_size();
    CropRect {
        format,
        x,
        y,
        width: crop_width,
        height: crop_height,
        source_width: width,
        source_height: height,
        upscaled: crop_width < render_width || crop_height < render_height,
    }
}

/// Crops `bytes` to `rect` using the `image` crate (bounded by `validate_upload` first)
/// and encodes a compact output buffer (WebP or PNG/JPEG matching `crates/api/src/media.rs`).
///
/// The output keeps the source format: a PNG source yields a PNG variant, JPEG yields JPEG and
/// WebP yields lossless WebP, so the returned [`ImageFormat`] always matches the magic bytes
/// `media::detect_image` will see. The decoder carries the same edge and allocation bounds as
/// [`crate::validate::validate_upload`], and a rectangle outside the decoded source is refused
/// rather than panicking the crop.
pub fn render_cropped_variant(
    bytes: &[u8],
    rect: CropRect,
) -> Result<(ImageFormat, Vec<u8>), ImageError> {
    let format = ImageFormat::from_magic(bytes).ok_or(ImageError::UnsupportedFormat)?;
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| ImageError::Decode(error.to_string()))?;
    let mut limits = image::Limits::no_limits();
    limits.max_image_width = Some(MAX_SOURCE_EDGE);
    limits.max_image_height = Some(MAX_SOURCE_EDGE);
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    reader.limits(limits);
    let image = reader
        .decode()
        .map_err(|error| ImageError::Decode(error.to_string()))?;
    if rect.width == 0
        || rect.height == 0
        || rect.x.saturating_add(rect.width) > image.width()
        || rect.y.saturating_add(rect.height) > image.height()
    {
        return Err(ImageError::Decode(format!(
            "crop rectangle {}x{} at {},{} lies outside the {}x{} source",
            rect.width,
            rect.height,
            rect.x,
            rect.y,
            image.width(),
            image.height()
        )));
    }
    let cropped = image.crop_imm(rect.x, rect.y, rect.width, rect.height);
    encode_variant(format, &cropped)
}

fn encode_variant(
    format: ImageFormat,
    image: &image::DynamicImage,
) -> Result<(ImageFormat, Vec<u8>), ImageError> {
    let mut buffer = Vec::new();
    let color: image::ExtendedColorType = image.color().into();
    let result = match format {
        ImageFormat::Png => image::codecs::png::PngEncoder::new(&mut buffer).write_image(
            image.as_bytes(),
            image.width(),
            image.height(),
            color,
        ),
        ImageFormat::Jpeg => image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buffer, 90)
            .write_image(image.as_bytes(), image.width(), image.height(), color),
        ImageFormat::Webp => image::codecs::webp::WebPEncoder::new_lossless(&mut buffer)
            .write_image(image.as_bytes(), image.width(), image.height(), color),
    };
    result.map_err(|error| {
        ImageError::Decode(format!("the cropped variant could not be encoded: {error}"))
    })?;
    Ok((format, buffer))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::saliency::analyze;
    use crate::test_support::{decode, png_with_bright_block};

    #[test]
    fn every_format_has_an_exact_aspect_and_stays_inside_the_source() {
        let bytes = png_with_bright_block(1_600, 1_000, 900, 300, 400, 300);
        let image = decode(&bytes);
        let saliency = analyze(&image);
        let crops = crops_for_all(&PlacementFormat::ALL, image.width, image.height, &saliency);
        assert_eq!(crops.len(), PlacementFormat::ALL.len());

        for crop in crops {
            assert!(
                crop.has_exact_aspect(),
                "{:?} aspect is inexact",
                crop.format
            );
            assert!(crop.x + crop.width <= image.width);
            assert!(crop.y + crop.height <= image.height);
        }
    }

    #[test]
    fn the_focal_point_is_always_inside_the_crop() {
        let bytes = png_with_bright_block(1_600, 1_000, 1_200, 600, 200, 200);
        let image = decode(&bytes);
        let saliency = analyze(&image);
        for format in PlacementFormat::ALL {
            let crop = crop_for(
                format,
                image.width,
                image.height,
                saliency.focal_x,
                saliency.focal_y,
                saliency.subject,
            );
            assert!(
                crop.contains(saliency.focal_x, saliency.focal_y),
                "{:?} lost the focal point",
                format
            );
        }
    }

    #[test]
    fn the_subject_is_kept_with_a_safe_margin_when_it_fits() {
        let bytes = png_with_bright_block(1_600, 1_000, 700, 400, 300, 200);
        let image = decode(&bytes);
        let saliency = analyze(&image);
        let crop = crop_for(
            PlacementFormat::Hero16x9,
            image.width,
            image.height,
            saliency.focal_x,
            saliency.focal_y,
            saliency.subject,
        );
        assert!(
            crop.contains_box(saliency.subject),
            "16:9 crop must keep the subject inside"
        );
    }

    #[test]
    fn upscale_is_reported_per_format_without_floats() {
        let bytes = png_with_bright_block(700, 700, 200, 200, 200, 200);
        let image = decode(&bytes);
        let saliency = analyze(&image);
        let crops = crops_for_all(&PlacementFormat::ALL, image.width, image.height, &saliency);
        let hero = crops
            .iter()
            .find(|crop| crop.format == PlacementFormat::Hero16x9)
            .expect("hero crop");
        assert!(hero.upscaled, "700px source cannot fill a 1600px hero");
    }

    #[test]
    fn aspect_ratios_match_the_documented_formats() {
        assert_eq!(PlacementFormat::Hero16x9.aspect(), (16, 9));
        assert_eq!(PlacementFormat::Hero21x9.aspect(), (21, 9));
        assert_eq!(PlacementFormat::Mobile4x5.aspect(), (4, 5));
        assert_eq!(PlacementFormat::Strip.aspect(), (8, 1));
        assert_eq!(PlacementFormat::Skyscraper300x600.aspect(), (300, 600));
        assert_eq!(PlacementFormat::HalfPage160x600.aspect(), (160, 600));
        assert_eq!(PlacementFormat::Tile1x1.aspect(), (1, 1));
    }

    /// `10a` matrix row: `crop_around_focal(2000, 1200, HeroMobile, 0.0, 1.0)` and `(NaN, 2.5)`
    /// must stay strictly inside 2000x1200, never panic, and preserve the exact 4:5 ratio.
    #[test]
    fn focal_point_is_clamped_and_the_crop_stays_inside_the_source() {
        for (focal_x, focal_y) in [
            (0.0, 1.0),
            (f32::NAN, 2.5),
            (-3.0, f32::INFINITY),
            (1.0, 0.0),
            (0.5, 0.5),
        ] {
            let crop = crop_around_focal(2000, 1200, PlacementFormat::Mobile4x5, focal_x, focal_y);
            assert!(
                crop.has_exact_aspect(),
                "4:5 ratio must hold for ({focal_x}, {focal_y})"
            );
            assert!(
                crop.x + crop.width <= 2000,
                "x overflow for ({focal_x}, {focal_y})"
            );
            assert!(
                crop.y + crop.height <= 1200,
                "y overflow for ({focal_x}, {focal_y})"
            );
            assert_eq!((crop.width, crop.height), (960, 1200));
        }
    }

    #[test]
    fn nan_focal_defaults_to_the_center_and_the_crop_contains_the_focal_point() {
        let nan_crop =
            crop_around_focal(2000, 1200, PlacementFormat::Mobile4x5, f32::NAN, f32::NAN);
        let center_crop = crop_around_focal(2000, 1200, PlacementFormat::Mobile4x5, 0.5, 0.5);
        assert_eq!(nan_crop, center_crop);
        assert!(center_crop.contains(1000, 600));

        let corner = crop_around_focal(2000, 1200, PlacementFormat::Hero21x9, 1.0, 1.0);
        assert!(corner.has_exact_aspect());
        assert_eq!(corner.x + corner.width, 2000);
        assert_eq!(corner.y + corner.height, 1200);
    }

    /// `10a` matrix row: a valid 1200x900 PNG yields three valid encoded images with the exact
    /// cropped aspect ratios for Desktop 21:9, Tablet 16:9 and Mobile 4:5.
    #[test]
    fn render_cropped_variant_encodes_every_studio_format() {
        let bytes = png_with_bright_block(1200, 900, 600, 450, 200, 200);
        for format in [
            PlacementFormat::Hero21x9,
            PlacementFormat::Hero16x9,
            PlacementFormat::Mobile4x5,
        ] {
            let rect = crop_around_focal(1200, 900, format, 0.5, 0.5);
            let (encoded_format, encoded) =
                render_cropped_variant(&bytes, rect).expect("variant encodes");
            assert_eq!(encoded_format, ImageFormat::Png);
            assert_eq!(ImageFormat::from_magic(&encoded), Some(ImageFormat::Png));
            let decoded = image::ImageReader::new(std::io::Cursor::new(&encoded))
                .with_guessed_format()
                .expect("guess format")
                .decode()
                .expect("decode variant");
            assert_eq!(
                (decoded.width(), decoded.height()),
                (rect.width, rect.height)
            );
            let (aspect_width, aspect_height) = reduce(format.aspect());
            assert_eq!(
                u64::from(decoded.width()) * u64::from(aspect_height),
                u64::from(aspect_width) * u64::from(decoded.height()),
                "{format:?} variant must keep the exact aspect ratio"
            );
        }
    }

    #[test]
    fn render_cropped_variant_preserves_jpeg_and_webp_sources() {
        let canvas = image::RgbImage::from_pixel(1200, 900, image::Rgb([200, 100, 50]));
        let dynamic = image::DynamicImage::ImageRgb8(canvas);

        let mut jpeg = std::io::Cursor::new(Vec::new());
        dynamic
            .write_to(&mut jpeg, image::ImageFormat::Jpeg)
            .expect("encode jpeg source");
        let rect = crop_around_focal(1200, 900, PlacementFormat::Hero16x9, 0.5, 0.5);
        let (format, encoded) = render_cropped_variant(jpeg.get_ref(), rect).expect("jpeg variant");
        assert_eq!(format, ImageFormat::Jpeg);
        assert_eq!(ImageFormat::from_magic(&encoded), Some(ImageFormat::Jpeg));

        let mut webp = std::io::Cursor::new(Vec::new());
        dynamic
            .write_to(&mut webp, image::ImageFormat::WebP)
            .expect("encode webp source");
        let (format, encoded) = render_cropped_variant(webp.get_ref(), rect).expect("webp variant");
        assert_eq!(format, ImageFormat::Webp);
        assert_eq!(ImageFormat::from_magic(&encoded), Some(ImageFormat::Webp));
    }

    #[test]
    fn render_cropped_variant_refuses_a_rectangle_outside_the_source() {
        let bytes = png_with_bright_block(1200, 900, 0, 0, 100, 100);
        let outside = CropRect {
            format: PlacementFormat::Hero16x9,
            x: 1100,
            y: 800,
            width: 1200,
            height: 675,
            source_width: 1200,
            source_height: 900,
            upscaled: false,
        };
        assert!(render_cropped_variant(&bytes, outside).is_err());
        assert!(render_cropped_variant(b"not an image", outside).is_err());
    }
}
