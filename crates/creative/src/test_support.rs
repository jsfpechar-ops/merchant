//! Deterministic synthetic images for the offline pipeline tests: a flat grey canvas with one
//! bright block, encoded as PNG in memory. No fixtures on disk, no network.

use crate::validate::{validate_upload, DecodedImage};
use crate::PlacementFormat;
use image::{ExtendedColorType, RgbImage};

/// Encodes a grey image of `width` x `height` with a bright block at `(x, y)`.
pub fn png_with_bright_block(
    width: u32,
    height: u32,
    x: u32,
    y: u32,
    block_width: u32,
    block_height: u32,
) -> Vec<u8> {
    let mut canvas = RgbImage::from_pixel(width, height, image::Rgb([32, 32, 32]));
    for pixel_y in y..(y + block_height).min(height) {
        for pixel_x in x..(x + block_width).min(width) {
            canvas.put_pixel(pixel_x, pixel_y, image::Rgb([240, 240, 240]));
        }
    }

    let mut bytes = Vec::new();
    let encoder = image::codecs::png::PngEncoder::new(&mut bytes);
    image::ImageEncoder::write_image(
        encoder,
        canvas.as_raw(),
        width,
        height,
        ExtendedColorType::Rgb8,
    )
    .expect("encode synthetic png");
    bytes
}

/// Decodes a synthetic image through the real validator.
pub fn decode(bytes: &[u8]) -> DecodedImage {
    match validate_upload(bytes, &PlacementFormat::ALL) {
        Ok((image, _report)) => image,
        Err(error) => panic!("synthetic image must validate: {error}"),
    }
}
