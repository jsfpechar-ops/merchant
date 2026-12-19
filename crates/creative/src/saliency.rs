//! Local, deterministic saliency: no AI provider, no ONNX runtime, no network
//! (`docs/AGENTIC.md` §4 step 4).
//!
//! The map is a gradient energy grid computed on the decoded luma plane. It is deliberately
//! simple and reproducible: the same bytes always produce the same focal point, so smart crops
//! work identically in CI, in a worker with the AI provider down, and in production.

use crate::validate::DecodedImage;
use serde::{Deserialize, Serialize};

/// A rectangle in source pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PixelBox {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl PixelBox {
    pub fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn right(&self) -> u32 {
        self.x.saturating_add(self.width)
    }

    pub fn bottom(&self) -> u32 {
        self.y.saturating_add(self.height)
    }

    pub fn center(&self) -> (u32, u32) {
        (
            self.x.saturating_add(self.width / 2),
            self.y.saturating_add(self.height / 2),
        )
    }
}

/// The result of a saliency analysis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Saliency {
    /// Where the important content is.
    pub subject: PixelBox,
    /// Where the crop should be anchored; the owner may drag it.
    pub focal_x: u32,
    pub focal_y: u32,
    /// Relative energy mass of `subject` versus the whole image, in basis points.
    pub mass_bp: u32,
}

/// Gradient-energy saliency over the decoded luma grid.
pub fn analyze(image: &DecodedImage) -> Saliency {
    let width = image.luma_width;
    let height = image.luma_height;
    if width < 3 || height < 3 {
        return centered(image);
    }

    let mut energy = vec![0_u32; (width * height) as usize];
    let mut total: u64 = 0;
    for y in 1..height - 1 {
        for x in 1..width - 1 {
            let at = |x: u32, y: u32| i32::from(image.luma[(y * width + x) as usize]);
            let dx = (at(x + 1, y) - at(x - 1, y)).unsigned_abs();
            let dy = (at(x, y + 1) - at(x, y - 1)).unsigned_abs();
            let value = dx + dy;
            energy[(y * width + x) as usize] = value;
            total += u64::from(value);
        }
    }

    if total == 0 {
        return centered(image);
    }

    let cells = u64::from(width) * u64::from(height);
    let mean = total / cells.max(1);
    let threshold = (mean * 3 / 2).max(1) as u32;

    let mut min_x = width;
    let mut min_y = height;
    let mut max_x = 0_u32;
    let mut max_y = 0_u32;
    let mut weighted_x: u64 = 0;
    let mut weighted_y: u64 = 0;
    let mut kept: u64 = 0;
    for y in 0..height {
        for x in 0..width {
            let value = energy[(y * width + x) as usize];
            weighted_x += u64::from(value) * u64::from(x);
            weighted_y += u64::from(value) * u64::from(y);
            if value >= threshold {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
                kept += u64::from(value);
            }
        }
    }

    if min_x > max_x || min_y > max_y {
        return centered(image);
    }

    let block = image.luma_block.max(1);
    let subject = PixelBox::new(
        min_x * block,
        min_y * block,
        (max_x - min_x + 1) * block,
        (max_y - min_y + 1) * block,
    );
    let centroid_x = ((weighted_x / total) * u64::from(block)) as u32;
    let centroid_y = ((weighted_y / total) * u64::from(block)) as u32;
    let (center_x, center_y) = subject.center();
    let focal_x = if inside(subject, centroid_x) {
        centroid_x
    } else {
        center_x
    };
    let focal_y = if subject.y <= centroid_y && centroid_y < subject.bottom() {
        centroid_y
    } else {
        center_y
    };

    Saliency {
        subject,
        focal_x: focal_x.min(image.width.saturating_sub(1)),
        focal_y: focal_y.min(image.height.saturating_sub(1)),
        mass_bp: ((kept.saturating_mul(10_000)) / total.max(1)) as u32,
    }
}

fn inside(area: PixelBox, x: u32) -> bool {
    x >= area.x && x < area.right()
}

fn centered(image: &DecodedImage) -> Saliency {
    let width = (image.width / 3).max(1);
    let height = (image.height / 3).max(1);
    Saliency {
        subject: PixelBox::new(
            (image.width - width) / 2,
            (image.height - height) / 2,
            width,
            height,
        ),
        focal_x: image.width / 2,
        focal_y: image.height / 2,
        mass_bp: 0,
    }
}

/// Merges the local saliency box with a vision model's subject box. When the provider is down
/// the caller passes `None` and the local box is used unchanged (`docs/AGENTIC.md` §8).
pub fn cross_check(local: &Saliency, vision: Option<PixelBox>) -> Saliency {
    let Some(vision) = vision else {
        return local.clone();
    };
    let x = local.subject.x.max(vision.x);
    let y = local.subject.y.max(vision.y);
    let right = local.subject.right().min(vision.right());
    let bottom = local.subject.bottom().min(vision.bottom());
    if right <= x || bottom <= y {
        return local.clone();
    }
    let subject = PixelBox::new(x, y, right - x, bottom - y);
    let (center_x, center_y) = subject.center();
    Saliency {
        subject,
        focal_x: center_x,
        focal_y: center_y,
        mass_bp: local.mass_bp,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{decode, png_with_bright_block};

    #[test]
    fn a_bright_block_is_found_where_it_was_drawn() {
        let bytes = png_with_bright_block(1_200, 800, 700, 150, 320, 300);
        let image = decode(&bytes);
        let saliency = analyze(&image);
        assert!(
            saliency.subject.x <= 760 && saliency.subject.right() >= 1_000,
            "subject {:?} should cover the bright block",
            saliency.subject
        );
        assert!(saliency.subject.y <= 170 && saliency.subject.bottom() >= 430);
        assert!(saliency.mass_bp > 0);
    }

    #[test]
    fn a_flat_image_falls_back_to_the_center() {
        let bytes = png_with_bright_block(600, 600, 0, 0, 1, 1);
        let image = decode(&bytes);
        let saliency = analyze(&image);
        assert_eq!(saliency.focal_x, 300);
        assert_eq!(saliency.focal_y, 300);
        assert_eq!(saliency.mass_bp, 0);
    }

    #[test]
    fn cross_check_is_optional_so_the_provider_can_be_down() {
        let bytes = png_with_bright_block(1_200, 800, 700, 150, 320, 300);
        let image = decode(&bytes);
        let local = analyze(&image);
        assert_eq!(cross_check(&local, None), local);
        let narrowed = cross_check(&local, Some(PixelBox::new(740, 380, 40, 40)));
        assert!(narrowed.subject.width <= local.subject.width);
    }
}
