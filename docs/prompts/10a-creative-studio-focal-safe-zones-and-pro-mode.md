# Brief `10a` — Dual-Mode Creative Studio (Focal-Point Smart Crops, Safe Zones & Pro Multi-Device Upload)

*Paste everything below the line into your implementing AI on a clean branch off `main` (can run in parallel with `10c`; precedes `10b` only for optional `t` tablet image field consumption).*

---

## 1. Explicit Scope Boundary

* **Goal:** Turn `/creatives` (`banner_builder.html`) into a best-in-class **Dual-Mode Creative Studio** that works effortlessly for both non-designers and professional agencies:
  * **Simple Mode (default):** Upload 1 source image → click/drag the **focal point** (`focal_x`, `focal_y` in `0.0..=1.0`) → see live side-by-side previews of **Desktop (`21:9`)**, **Tablet (`16:9`)**, and **Mobile (`4:5`)** with **safe-zone guides** (showing where headline/CTA text sits so faces and logos are never clipped). On submit, `sc-creative` crops and encodes 3 optimized WebP/PNG/JPEG variants (`desktop`, `tablet`, `mobile`) centered on the chosen focal point (falling back to local saliency when unset) and uploads them content-addressed to R2 (`m/{hash}.{ext}`).
  * **Pro / Designer Mode:** One toggle switches to separate file inputs (`file_desktop`, `file_tablet`, `file_mobile`) so agencies/designers can upload exact pixel-crafted artwork per breakpoint, bypassing auto-cropping completely.
* **Allowed files to edit:**
  * `crates/creative/src/crop.rs` *(add `PlacementFormat::TabletHero` `16:9` and `crop_around_focal(width, height, format, focal_x, focal_y)` + `render_cropped_variant(bytes, rect) -> Result<(ImageFormat, Vec<u8>)>` using existing `image` crate)*
  * `crates/creative/src/lib.rs` *(re-export focal crop helpers)*
  * `crates/api/src/routes/creatives.rs` *(accept `mode` = `"simple"|"pro"`, optional `focal_x`/`focal_y`, and optional `file_desktop`/`file_tablet`/`file_mobile`; upload all 3 variants via `media::store_banner`; persist `desktop`, `tablet`, `mobile`, `focal_x`, `focal_y` in `creatives.asset_urls`)*
  * `crates/api/src/templates.rs` *(extend `BannerBuilderTemplate` with `uploaded_tablet`, `uploaded_mobile`, `uploaded_desktop`)*
  * `crates/api/templates/banner_builder.html` *(Dual-Mode Studio UI with interactive focal-point picker, Desktop/Tablet/Mobile safe-zone overlays, and Pro mode toggle)*
  * `crates/api/src/auth.rs` *(if inline studio JS is added, include its exact SHA-256 hash in `CSP` `script-src`, verified by a unit test — never `'unsafe-inline'` for `script-src`!)*
  * `crates/workers/src/publisher.rs` *(emit `"t": tablet_url` alongside `"d"` and `"m"` inside `creative_entry`'s `"img"` object when present)*
* **Explicitly OUT of scope:** Do not add new image-processing crates (use `image` already in `crates/creative/Cargo.toml`). Do not allow SVG/HTML uploads. Do not add Postgres migrations (`creatives.asset_urls` is already `JSONB`).

## 2. Verbatim Contracts & Signatures

### A. Focal-Point Crop & Variant Encoding (`crates/creative/src/crop.rs`)

```rust
/// Computes a crop rectangle centered around normalized `(focal_x, focal_y)` in `0.0..=1.0`,
/// clamped strictly inside `(width, height)` with exact target aspect ratio for `format`.
pub fn crop_around_focal(
    width: u32,
    height: u32,
    format: PlacementFormat,
    focal_x: f32,
    focal_y: f32,
) -> CropRect

/// Crops `bytes` to `rect` using the `image` crate (bounded by `validate_upload` first)
/// and encodes a compact output buffer (WebP or PNG/JPEG matching `crates/api/src/media.rs`).
pub fn render_cropped_variant(bytes: &[u8], rect: CropRect) -> Result<(ImageFormat, Vec<u8>), ImageError>
```

* Add `PlacementFormat::TabletHero` (`16:9`, e.g. `1280×720` target) alongside `HeroDesktop` (`21:9`) and `HeroMobile` (`4:5`).
* When `focal_x` / `focal_y` are out of `0.0..=1.0` or `NaN`, clamp safely to `0.0..=1.0` (default `0.5, 0.5`).

### B. `creatives.asset_urls` & Compiled `img` Contract

* Stored in `creatives.asset_urls` (`JSONB`):
  ```json
  {
    "desktop": "https://cdn.merchant.example.eu/m/<hash-d>.webp",
    "tablet":  "https://cdn.merchant.example.eu/m/<hash-t>.webp",
    "mobile":  "https://cdn.merchant.example.eu/m/<hash-m>.webp",
    "content_type": "image/webp",
    "headline": "Jarní sleva 20 %",
    "cta": "Zobrazit",
    "focal_x": 0.5,
    "focal_y": 0.4
  }
  ```
* Compiled in `crates/workers/src/publisher.rs` (`creative_entry`):
  ```json
  "img": {
    "d": "https://cdn.merchant.example.eu/m/<hash-d>.webp",
    "t": "https://cdn.merchant.example.eu/m/<hash-t>.webp",
    "m": "https://cdn.merchant.example.eu/m/<hash-m>.webp"
  }
  ```
  *(Backwards compatible: when `tablet` is absent on legacy creatives, omit `"t"` or fall back to `"d"`.)*

### C. Dual-Mode Studio UI (`crates/api/templates/banner_builder.html`)

* Mode switch (`Simple — 1 image, auto-crop` vs `Pro — upload exact Desktop / Tablet / Mobile files`).
* Simple Mode:
  * Client-side `FileReader` / `URL.createObjectURL` instant preview before upload.
  * Clicking on the preview image sets hidden `focal_x` and `focal_y` inputs (`0.00`–`1.00`) and updates `object-position` live across **Desktop (`21:9`)**, **Tablet (`16:9`)**, and **Mobile (`4:5`)** preview frames simultaneously.
  * Toggleable **Safe Zone overlay** (`10%` inset dashed border + simulated bottom headline/CTA band) on all 3 preview frames so merchants immediately see if a logo or face is inside the danger zone.
* Pro Mode:
  * Three explicit file inputs: `file_desktop` (required), `file_tablet` (optional — falls back to desktop), `file_mobile` (optional — falls back to desktop). Each uploaded file goes through `sc_creative::validate_upload` and `media::store_banner` verbatim (zero re-cropping!).
* Keep Askama escaping strict (zero `|safe` on any merchant data).

## 3. Critical Traps — Do NOT Do These

* **Do NOT use `'unsafe-inline'` in `script-src`:** If `banner_builder.html` uses an inline `<script>`, compute its exact SHA-256 hash and add `'sha256-...'` to `CSP` in `crates/api/src/auth.rs`, with a unit test verifying the hash matches the template bytes verbatim!
* **Do NOT skip `sc_creative::validate_upload` on Pro-mode `file_tablet` / `file_mobile` inputs:** Every uploaded file must pass the 5 MB + decoded-dimension + magic-byte guard before hitting R2.
* **Do NOT use `.unwrap()` or `.expect()` outside `#[cfg(test)]`.**

## 4. Ordered Implementation Steps with Checkpoints

1. Add `PlacementFormat::TabletHero`, `crop_around_focal`, and `render_cropped_variant` in `crates/creative/src/crop.rs`.
   Checkpoint: `cargo test -p sc-creative`
2. Wire Simple Mode (focal-point 3-variant crop + R2 upload) and Pro Mode (separate desktop/tablet/mobile uploads) into `crates/api/src/routes/creatives.rs`, `templates.rs`, `banner_builder.html`, and `auth.rs` CSP hash.
   Checkpoint: `cargo test -p sc-api`
3. Emit `"t"` in `crates/workers/src/publisher.rs` (`creative_entry`).
   Checkpoint: `cargo test -p sc-workers`
4. Run all four mandatory gates:
   ```sh
   cargo fmt --all --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   cargo deny --all-features check
   ```

## 5. Mandatory Test Matrix

| Test Case | Input / Setup | Expected Output / Status |
| :--- | :--- | :--- |
| Focal-point clamping (`crop.rs`) | `crop_around_focal(2000, 1200, HeroMobile, 0.0, 1.0)` and `(NaN, 2.5)` | `CropRect` stays strictly within `2000×1200`, never panics, preserves `4:5` ratio |
| Variant encoding (`crop.rs`) | Valid `1200×900` PNG → `render_cropped_variant` for `HeroDesktop`, `TabletHero`, `HeroMobile` | 3 valid encoded images with exact cropped aspect ratios |
| Pro mode multi-file (`creatives.rs`) | Separate `file_desktop`, `file_tablet`, `file_mobile` | 3 distinct content-addressed URLs stored in `asset_urls.{desktop,tablet,mobile}` without re-cropping |
| Compiler `"t"` output (`publisher.rs`) | Creative with `desktop`, `tablet`, `mobile` URLs vs legacy creative without `tablet` | Compiled `img` includes `"d"`, `"t"`, `"m"` (legacy omits `"t"` cleanly) |
| CSP hash match (`auth.rs` / `creatives.rs`) | Inline `<script>` in `banner_builder.html` | Computed SHA-256 matches `CSP` header in `crates/api/src/auth.rs` byte-for-byte |

## 6. Orchestrator Review Checklist

- [ ] `crates/creative/src/crop.rs` exports `crop_around_focal` and `render_cropped_variant` with zero `.unwrap()` outside tests.
- [ ] `banner_builder.html` contains zero `|safe` filters and its inline `<script>` SHA-256 is pinned in `CSP`.
- [ ] Pro mode validates every uploaded file (`file_desktop`, `file_tablet`, `file_mobile`) via `sc_creative::validate_upload`.
- [ ] `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, and `cargo deny --all-features check` all exit `0`.
