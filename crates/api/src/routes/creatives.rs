//! Banner builder: image upload, content-addressed delivery and creative listing.

use crate::auth::AuthContext;
use crate::forms::{parse_required_i64, CreativeQuery};
use crate::media::{self, MAX_UPLOAD_BYTES};
use crate::routes::{nav, record_audit, require_merchant, require_write, shops_for};
use crate::templates::{BannerBuilderTemplate, LineItemOption};
use crate::{render, render_with_status, ApiError, ApiResult, AppState};
use axum::body::Body;
use axum::extract::{Multipart, Path, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use sc_core::ad_rules::validate_safe_href;
use sc_core::state_machines::CreativeEvent;
use sc_db::repos::{creatives, line_items, shops};
use serde_json::json;

/// Generous head-room over the 5 MB image cap so the media bytes themselves decide the limit.
/// Pro mode posts up to three files in one multipart body, so the body limit covers all three.
pub const UPLOAD_BODY_LIMIT: usize = 3 * MAX_UPLOAD_BYTES + 1024 * 1024;

/// The three variants the dual-mode studio produces: Desktop 21:9, Tablet 16:9, Mobile 4:5.
const STUDIO_FORMATS: [sc_creative::PlacementFormat; 3] = [
    sc_creative::PlacementFormat::Hero21x9,
    sc_creative::PlacementFormat::Hero16x9,
    sc_creative::PlacementFormat::Mobile4x5,
];

const CREATIVE_COLUMNS: [&str; 6] = ["ID", "Kind", "Hash", "Href", "Alt text", "State"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StudioMode {
    Simple,
    Pro,
}

/// One uploaded (or cropped) variant: its canonical storefront URL, content hash and kind.
#[derive(Debug, Clone)]
pub(crate) struct StoredVariant {
    pub(crate) url: String,
    pub(crate) hash: String,
    pub(crate) kind: media::ImageKind,
}

/// The three stored variants of one creative plus the focal point simple mode cropped around.
#[derive(Debug, Clone)]
pub(crate) struct StoredVariants {
    pub(crate) desktop: StoredVariant,
    pub(crate) tablet: StoredVariant,
    pub(crate) mobile: StoredVariant,
    pub(crate) focal: Option<(f32, f32)>,
}

pub async fn page(
    State(state): State<AppState>,
    ctx: AuthContext,
    Query(query): Query<CreativeQuery>,
) -> ApiResult<Response> {
    require_merchant(&ctx)?;
    let shops = shops_for(&state, ctx.tenant_id).await?;
    let default_shop = shops.first().map(|shop| shop.id).unwrap_or_default();

    let line_item_rows =
        line_items::list_line_items_for_shop(&state.pool, ctx.tenant_id, default_shop)
            .await
            .map_err(|error| ApiError::internal("list line items", error))?;

    let selected = query
        .line_item_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .and_then(|value| value.parse::<i64>().ok())
        .or_else(|| line_item_rows.first().map(|row| row.id));

    let creative_rows = match selected {
        Some(line_item_id) => {
            creatives::list_creatives_for_line_item(&state.pool, ctx.tenant_id, line_item_id)
                .await
                .map_err(|error| ApiError::internal("list creatives", error))?
        }
        None => Vec::new(),
    };

    // A legacy `?uploaded=<hash>` preview has a single asset, so all three frames show it.
    let uploaded_url = query
        .uploaded
        .as_deref()
        .filter(|hash| media::is_valid_hash(hash))
        .map(|hash| format!("/media/{hash}"))
        .unwrap_or_default();

    render(BannerBuilderTemplate {
        nav: nav(&ctx, &shops, "creatives"),
        error: String::new(),
        line_items: line_item_rows
            .iter()
            .map(|row| LineItemOption {
                id: row.id,
                label: format!("line item {} (tier {})", row.id, row.tier),
            })
            .collect(),
        columns: CREATIVE_COLUMNS
            .iter()
            .map(|value| value.to_string())
            .collect(),
        rows: creative_rows
            .iter()
            .map(|row| {
                vec![
                    row.id.to_string(),
                    row.kind.clone(),
                    row.content_hash.clone(),
                    row.href.clone().unwrap_or_default(),
                    row.alt_text.clone(),
                    row.state.clone(),
                ]
            })
            .collect(),
        uploaded_preview: uploaded_url.clone(),
        uploaded_alt: String::new(),
        uploaded_hash: query.uploaded.unwrap_or_default(),
        uploaded_desktop: uploaded_url.clone(),
        uploaded_tablet: uploaded_url.clone(),
        uploaded_mobile: uploaded_url,
    })
}

pub async fn upload(
    State(state): State<AppState>,
    ctx: AuthContext,
    mut multipart: Multipart,
) -> ApiResult<Response> {
    require_write(&ctx)?;

    let mut line_item_raw: Option<String> = None;
    let mut alt = String::new();
    let mut headline = String::new();
    let mut cta = String::new();
    let mut href = String::new();
    let mut mode_raw: Option<String> = None;
    let mut focal_x_raw: Option<String> = None;
    let mut focal_y_raw: Option<String> = None;
    let mut file: Option<Vec<u8>> = None;
    let mut file_desktop: Option<Vec<u8>> = None;
    let mut file_tablet: Option<Vec<u8>> = None;
    let mut file_mobile: Option<Vec<u8>> = None;

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|error| ApiError::bad_request(format!("invalid upload: {error}")))?
    {
        let name = field.name().unwrap_or_default().to_string();
        match name.as_str() {
            "line_item_id" => {
                line_item_raw =
                    Some(field.text().await.map_err(|error| {
                        ApiError::bad_request(format!("invalid field: {error}"))
                    })?);
            }
            "alt" => {
                alt = field
                    .text()
                    .await
                    .map_err(|error| ApiError::bad_request(format!("invalid field: {error}")))?;
            }
            "headline" => {
                headline = field
                    .text()
                    .await
                    .map_err(|error| ApiError::bad_request(format!("invalid field: {error}")))?;
            }
            "cta" => {
                cta = field
                    .text()
                    .await
                    .map_err(|error| ApiError::bad_request(format!("invalid field: {error}")))?;
            }
            "href" => {
                href = field
                    .text()
                    .await
                    .map_err(|error| ApiError::bad_request(format!("invalid field: {error}")))?;
            }
            "mode" => {
                mode_raw =
                    Some(field.text().await.map_err(|error| {
                        ApiError::bad_request(format!("invalid field: {error}"))
                    })?);
            }
            "focal_x" => {
                focal_x_raw =
                    Some(field.text().await.map_err(|error| {
                        ApiError::bad_request(format!("invalid field: {error}"))
                    })?);
            }
            "focal_y" => {
                focal_y_raw =
                    Some(field.text().await.map_err(|error| {
                        ApiError::bad_request(format!("invalid field: {error}"))
                    })?);
            }
            "file" => {
                let bytes = field
                    .bytes()
                    .await
                    .map_err(|error| ApiError::bad_request(format!("invalid file: {error}")))?;
                file = Some(bytes.to_vec());
            }
            "file_desktop" => {
                let bytes = field
                    .bytes()
                    .await
                    .map_err(|error| ApiError::bad_request(format!("invalid file: {error}")))?;
                file_desktop = Some(bytes.to_vec());
            }
            "file_tablet" => {
                let bytes = field
                    .bytes()
                    .await
                    .map_err(|error| ApiError::bad_request(format!("invalid file: {error}")))?;
                file_tablet = Some(bytes.to_vec());
            }
            "file_mobile" => {
                let bytes = field
                    .bytes()
                    .await
                    .map_err(|error| ApiError::bad_request(format!("invalid file: {error}")))?;
                file_mobile = Some(bytes.to_vec());
            }
            _ => {}
        }
    }

    let line_item_id = parse_required_i64(line_item_raw.as_deref(), "line_item_id")
        .map_err(ApiError::bad_request)?;

    let mode = match mode_raw.as_deref().map(str::trim) {
        None | Some("") | Some("simple") => StudioMode::Simple,
        Some("pro") => StudioMode::Pro,
        Some(other) => {
            return Err(ApiError::bad_request(format!("unknown mode: {other}")));
        }
    };

    let alt = alt.trim().to_string();
    if alt.is_empty() {
        return Err(ApiError::unprocessable(
            "alt text is required for accessibility",
        ));
    }

    let href = href.trim().to_string();
    let href = if href.is_empty() {
        None
    } else {
        validate_safe_href(&href).map_err(|error| ApiError::unprocessable(error.to_string()))?;
        Some(href)
    };

    let shop_id = line_item_shop(&state, &ctx, line_item_id).await?;

    // Run the policy gate before writing bytes to disk or the public CDN root, so a blocked or
    // approval-held upload never leaves unapproved media on disk.
    crate::actions::gate(
        &state,
        &ctx,
        crate::actions::DashboardAction::UploadCreative,
        Some(shop_id),
        json!({ "shop_id": shop_id, "line_item_id": line_item_id, "href": href }),
    )
    .await?;

    // Both modes validate every uploaded file with `sc_creative::validate_upload` inside the
    // store helpers below, before any byte reaches disk or the CDN.
    let media_dir = state.media_dir();
    let stored = match mode {
        StudioMode::Simple => {
            store_simple_variants(
                &media_dir,
                state.store.as_ref(),
                file,
                focal_x_raw.as_deref(),
                focal_y_raw.as_deref(),
            )
            .await?
        }
        StudioMode::Pro => {
            store_pro_variants(
                &media_dir,
                state.store.as_ref(),
                file_desktop,
                file_tablet,
                file_mobile,
            )
            .await?
        }
    };
    let hash = stored.desktop.hash.clone();
    let kind = stored.desktop.kind;

    let creative_id = creatives::create_creative(
        &state.pool,
        ctx.tenant_id,
        &creatives::NewCreative {
            line_item_id,
            kind: "banner_image".to_string(),
            content_hash: hash.clone(),
            asset_urls: creative_asset_urls(&stored, &headline, &cta),
            href,
            alt_text: alt.clone(),
        },
    )
    .await
    .map_err(|error| ApiError::internal("create creative", error))?;

    // Our own banner builder performs the checks itself: `sc_creative::validate_upload` decoded the
    // format and edges above and `validate_safe_href` accepted the link, so it is safe to approve.
    let mut final_state = sc_core::state_machines::CreativeState::Uploaded;
    for event in [
        CreativeEvent::StartProcessing,
        CreativeEvent::ChecksPassed,
        CreativeEvent::Approve,
    ] {
        final_state = creatives::transition_creative_state(
            &state.pool,
            ctx.tenant_id,
            creative_id,
            event,
            &ctx.role,
        )
        .await
        .map_err(|error| ApiError::internal("advance creative state", error))?;
    }
    let state_text = final_state.as_str();

    record_audit(
        &state,
        &ctx,
        Some(shop_id),
        "creative.uploaded",
        &json!({
            "creative_id": creative_id,
            "line_item_id": line_item_id,
            "content_hash": hash,
            "kind": kind.extension(),
            "state": state_text,
        }),
    )
    .await?;

    let shops = shops_for(&state, ctx.tenant_id).await?;
    let line_item_rows = line_items::list_line_items_for_shop(&state.pool, ctx.tenant_id, shop_id)
        .await
        .map_err(|error| ApiError::internal("list line items", error))?;
    let creative_rows =
        creatives::list_creatives_for_line_item(&state.pool, ctx.tenant_id, line_item_id)
            .await
            .map_err(|error| ApiError::internal("list creatives", error))?;

    render_with_status(
        StatusCode::CREATED,
        BannerBuilderTemplate {
            nav: nav(&ctx, &shops, "creatives"),
            error: String::new(),
            line_items: line_item_rows
                .iter()
                .map(|row| LineItemOption {
                    id: row.id,
                    label: format!("line item {} (tier {})", row.id, row.tier),
                })
                .collect(),
            columns: CREATIVE_COLUMNS
                .iter()
                .map(|value| value.to_string())
                .collect(),
            rows: creative_rows
                .iter()
                .map(|row| {
                    vec![
                        row.id.to_string(),
                        row.kind.clone(),
                        row.content_hash.clone(),
                        row.href.clone().unwrap_or_default(),
                        row.alt_text.clone(),
                        row.state.clone(),
                    ]
                })
                .collect(),
            uploaded_preview: format!("/media/{hash}"),
            uploaded_alt: alt,
            uploaded_hash: hash,
            uploaded_desktop: format!("/media/{}", stored.desktop.hash),
            uploaded_tablet: format!("/media/{}", stored.tablet.hash),
            uploaded_mobile: format!("/media/{}", stored.mobile.hash),
        },
    )
}

/// The `asset_urls` document a storefront reads: one immutable CDN URL per breakpoint, the format
/// metadata, and — for simple mode — the focal point the crops were centered on.
fn creative_asset_urls(stored: &StoredVariants, headline: &str, cta: &str) -> serde_json::Value {
    let mut document = json!({
        "desktop": stored.desktop.url,
        "tablet": stored.tablet.url,
        "mobile": stored.mobile.url,
        "content_type": stored.desktop.kind.content_type(),
        "headline": headline,
        "cta": cta,
    });
    if let (Some((focal_x, focal_y)), Some(object)) = (stored.focal, document.as_object_mut()) {
        object.insert("focal_x".to_string(), json!(round4(focal_x)));
        object.insert("focal_y".to_string(), json!(round4(focal_y)));
    }
    document
}

/// Rounds a normalized focal coordinate for stable JSON storage (`0.5`, not `0.50000001`).
fn round4(value: f32) -> f64 {
    (f64::from(value) * 10_000.0).round() / 10_000.0
}

/// Maps the creative pipeline's validation errors onto the upload's HTTP statuses.
fn map_image_error(error: sc_creative::ImageError) -> ApiError {
    match error {
        sc_creative::ImageError::TooLarge => ApiError::too_large(error.to_string()),
        _ => ApiError::bad_request(error.to_string()),
    }
}

/// Parses a normalized focal coordinate from the form. Missing, non-numeric or non-finite values
/// count as unset, so the server falls back to local saliency; valid values are clamped to
/// `0.0..=1.0` here and again inside `crop_around_focal`.
fn parse_unit(raw: Option<&str>) -> Option<f32> {
    raw.and_then(|value| value.trim().parse::<f32>().ok())
        .filter(|value| value.is_finite())
        .map(|value| value.clamp(0.0, 1.0))
}

/// Stores one pro-mode file verbatim: validated first, then written content-addressed with zero
/// re-cropping or re-encoding.
async fn store_verbatim(
    media_dir: &std::path::Path,
    store: &dyn sc_storage::ObjectStore,
    bytes: &[u8],
) -> ApiResult<StoredVariant> {
    sc_creative::validate_upload(bytes, &STUDIO_FORMATS).map_err(map_image_error)?;
    let (kind, hash) = media::store_media(media_dir, bytes)
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    // Storefronts get an absolute CDN URL that never touches this process; without a configured
    // CDN origin (local development) the authenticated media route stands in. The object key is
    // content-addressed, so re-uploading identical bytes performs no second write.
    let url = media::store_banner(store, &hash, kind, bytes)
        .await
        .map_err(|error| ApiError::internal("upload the banner to the CDN", error))?;
    Ok(StoredVariant { url, hash, kind })
}

/// Pro mode: `file_desktop` is required, `file_tablet` / `file_mobile` fall back to the desktop
/// file. Every present file is validated and stored verbatim.
async fn store_pro_variants(
    media_dir: &std::path::Path,
    store: &dyn sc_storage::ObjectStore,
    file_desktop: Option<Vec<u8>>,
    file_tablet: Option<Vec<u8>>,
    file_mobile: Option<Vec<u8>>,
) -> ApiResult<StoredVariants> {
    let desktop_bytes = file_desktop
        .filter(|bytes| !bytes.is_empty())
        .ok_or_else(|| ApiError::bad_request("file_desktop is required in pro mode"))?;
    let desktop = store_verbatim(media_dir, store, &desktop_bytes).await?;
    let tablet = match file_tablet.filter(|bytes| !bytes.is_empty()) {
        Some(bytes) => store_verbatim(media_dir, store, &bytes).await?,
        None => desktop.clone(),
    };
    let mobile = match file_mobile.filter(|bytes| !bytes.is_empty()) {
        Some(bytes) => store_verbatim(media_dir, store, &bytes).await?,
        None => desktop.clone(),
    };
    Ok(StoredVariants {
        desktop,
        tablet,
        mobile,
        focal: None,
    })
}

/// Simple mode: one source image is validated, then cropped around the chosen focal point (or
/// the local saliency focal point when the form leaves it unset) into the three studio variants.
pub(crate) async fn store_simple_variants(
    media_dir: &std::path::Path,
    store: &dyn sc_storage::ObjectStore,
    file: Option<Vec<u8>>,
    focal_x_raw: Option<&str>,
    focal_y_raw: Option<&str>,
) -> ApiResult<StoredVariants> {
    let bytes = file
        .filter(|bytes| !bytes.is_empty())
        .ok_or_else(|| ApiError::bad_request("a file is required"))?;
    // The live validator, not the magic bytes alone: a file that is really a PNG but decodes to a
    // 20 000 x 20 000 bitmap is refused here, before it is stored or becomes a row.
    let (decoded, _report) =
        sc_creative::validate_upload(&bytes, &STUDIO_FORMATS).map_err(map_image_error)?;

    let focal = match (parse_unit(focal_x_raw), parse_unit(focal_y_raw)) {
        (Some(focal_x), Some(focal_y)) => (focal_x, focal_y),
        _ => {
            let saliency = sc_creative::saliency::analyze(&decoded);
            (
                saliency.focal_x as f32 / decoded.width as f32,
                saliency.focal_y as f32 / decoded.height as f32,
            )
        }
    };

    let mut variants: Vec<StoredVariant> = Vec::with_capacity(STUDIO_FORMATS.len());
    for format in STUDIO_FORMATS {
        let rect =
            sc_creative::crop_around_focal(decoded.width, decoded.height, format, focal.0, focal.1);
        let (_format, variant_bytes) =
            sc_creative::render_cropped_variant(&bytes, rect).map_err(map_image_error)?;
        let (kind, hash) = media::store_media(media_dir, &variant_bytes)
            .map_err(|error| ApiError::bad_request(error.to_string()))?;
        let url = media::store_banner(store, &hash, kind, &variant_bytes)
            .await
            .map_err(|error| ApiError::internal("upload the banner to the CDN", error))?;
        variants.push(StoredVariant { url, hash, kind });
    }
    let [desktop, tablet, mobile]: [StoredVariant; 3] = variants.try_into().map_err(|_| {
        ApiError::internal("studio variant count", "expected exactly three variants")
    })?;
    Ok(StoredVariants {
        desktop,
        tablet,
        mobile,
        focal: Some(focal),
    })
}

/// Resolves the shop that owns a line item; a line item from another tenant simply does not
/// exist for this tenant.
async fn line_item_shop(state: &AppState, ctx: &AuthContext, line_item_id: i64) -> ApiResult<i64> {
    let shops = shops_for(state, ctx.tenant_id).await?;
    for shop in &shops {
        let line_items = line_items::list_line_items_for_shop(&state.pool, ctx.tenant_id, shop.id)
            .await
            .map_err(|error| ApiError::internal("list line items", error))?;
        if line_items.iter().any(|row| row.id == line_item_id) {
            return Ok(shop.id);
        }
    }
    Err(ApiError::not_found("line item not found"))
}

pub async fn serve_media(
    State(state): State<AppState>,
    ctx: AuthContext,
    Path(hash): Path<String>,
) -> ApiResult<Response> {
    require_merchant(&ctx)?;
    // Only well-formed content hashes are ever looked up; this also keeps the LIKE patterns
    // below literal, so a wildcard can never widen the ownership check.
    if !media::is_valid_hash(&hash) {
        return Err(ApiError::not_found("media not found"));
    }
    // The bytes are content-addressed, so a hash is guessable from a leaked page: the database
    // decides whether this tenant owns them before anything is read from disk. Besides the
    // creative's primary hash, the per-breakpoint variant hashes inside `asset_urls` (written by
    // the dual-mode studio) belong to the same tenant.
    let mut tx = sc_db::begin_tenant_tx(&state.pool, ctx.tenant_id)
        .await
        .map_err(|error| ApiError::internal("begin media ownership tx", error))?;
    let owned: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM creatives WHERE tenant_id = $1 AND (content_hash = $2 \
         OR asset_urls->>'desktop' LIKE '%' || $2 || '%' \
         OR asset_urls->>'tablet' LIKE '%' || $2 || '%' \
         OR asset_urls->>'mobile' LIKE '%' || $2 || '%') LIMIT 1",
    )
    .bind(ctx.tenant_id.as_i64())
    .bind(&hash)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|error| ApiError::internal("check media ownership", error))?;
    tx.commit()
        .await
        .map_err(|error| ApiError::internal("commit media ownership", error))?;
    if owned.is_none() {
        return Err(ApiError::not_found("media not found"));
    }

    let (kind, bytes) = media::read_media(&state.media_dir(), &hash)
        .map_err(|error| ApiError::internal("read media", error))?
        .ok_or_else(|| ApiError::not_found("media not found"))?;

    let cache = HeaderValue::from_static("private, max-age=3600");
    let mut response = Response::new(Body::from(bytes));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(kind.content_type()),
    );
    response.headers_mut().insert(header::CACHE_CONTROL, cache);
    Ok(response)
}

pub async fn shop_currency(state: &AppState, ctx: &AuthContext, shop_id: i64) -> ApiResult<String> {
    let shop = shops::get_shop(&state.pool, ctx.tenant_id, shop_id)
        .await
        .map_err(|error| ApiError::internal("load shop", error))?
        .ok_or_else(|| ApiError::not_found("shop not found"))?;
    Ok(shop.currency)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sc_core::state_machines::CreativeState;
    use sc_storage::ObjectStore;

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

    fn adler32(bytes: &[u8]) -> u32 {
        let mut a = 1_u32;
        let mut b = 0_u32;
        for byte in bytes {
            a = (a + u32::from(*byte)) % 65_521;
            b = (b + a) % 65_521;
        }
        (b << 16) | a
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

    /// A real, decodable 8-bit grayscale PNG of `width` x `height`, written with uncompressed
    /// deflate blocks so the test needs no image crate. `seed` varies the pixels, and therefore
    /// the content hash, between calls.
    fn test_png(width: u32, height: u32, seed: u8) -> Vec<u8> {
        let mut raw = Vec::with_capacity((width as usize + 1) * height as usize);
        for y in 0..height {
            raw.push(0_u8);
            for x in 0..width {
                raw.push(((x as u8).wrapping_add(y as u8).wrapping_add(seed)) % 251);
            }
        }
        let mut zlib = vec![0x78, 0x01];
        let mut rest = raw.as_slice();
        loop {
            let take = rest.len().min(65_535);
            let last = take == rest.len();
            zlib.push(if last { 1 } else { 0 });
            zlib.extend_from_slice(&(take as u16).to_le_bytes());
            zlib.extend_from_slice(&(!(take as u16)).to_le_bytes());
            zlib.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            if last {
                break;
            }
        }
        zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

        let mut png = Vec::from([0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]);
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 0, 0, 0, 0]);
        push_chunk(&mut png, b"IHDR", &ihdr);
        push_chunk(&mut png, b"IDAT", &zlib);
        push_chunk(&mut png, b"IEND", &[]);
        png
    }

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("sc-api-{tag}-{}", uuid::Uuid::new_v4()))
    }

    #[test]
    fn creative_states_used_by_the_builder_are_publishable() {
        let approved = CreativeState::Uploaded
            .transition(CreativeEvent::StartProcessing)
            .and_then(|state| state.transition(CreativeEvent::ChecksPassed))
            .and_then(|state| state.transition(CreativeEvent::Approve))
            .expect("transition chain");
        assert_eq!(approved, CreativeState::Approved);
        assert!(approved.is_publishable());
    }

    /// The `09p` matrix row: a valid PNG upload against a configured `CDN_PUBLIC_BASE_URL` must
    /// land in `asset_urls` as `https://cdn.merchant.example.eu/m/<32-hex>.png`.
    #[tokio::test]
    async fn a_png_upload_stores_an_absolute_cdn_url_in_the_creative_document() {
        let root = temp_dir("cdn");
        let media_dir = temp_dir("media");
        let store = sc_storage::LocalObjectStore::new(&root, "https://cdn.merchant.example.eu");
        let png = test_png(1200, 900, 7);

        let stored = store_verbatim(&media_dir, &store, &png)
            .await
            .expect("verified upload");
        let variants = StoredVariants {
            desktop: stored.clone(),
            tablet: stored.clone(),
            mobile: stored,
            focal: Some((0.5, 0.4)),
        };
        let document = creative_asset_urls(&variants, "Headline", "Buy");

        let expected = format!(
            "https://cdn.merchant.example.eu/m/{}.png",
            variants.desktop.hash
        );
        assert_eq!(document["desktop"], json!(expected));
        assert_eq!(document["tablet"], json!(expected));
        assert_eq!(document["mobile"], json!(expected));
        assert_eq!(document["content_type"], json!("image/png"));
        assert_eq!(document["headline"], json!("Headline"));
        assert_eq!(document["focal_x"], json!(0.5));
        assert_eq!(document["focal_y"], json!(0.4));

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&media_dir);
    }

    /// `10a` matrix row: separate `file_desktop`, `file_tablet`, `file_mobile` produce three
    /// distinct content-addressed URLs in `asset_urls.{desktop,tablet,mobile}`, stored verbatim
    /// (the bytes on the store are byte-identical to the upload, zero re-cropping).
    #[tokio::test]
    async fn pro_mode_stores_three_distinct_files_verbatim() {
        let root = temp_dir("pro-cdn");
        let media_dir = temp_dir("pro-media");
        let store = sc_storage::LocalObjectStore::new(&root, "https://cdn.merchant.example.eu");
        let desktop_png = test_png(1200, 900, 1);
        let tablet_png = test_png(1200, 900, 2);
        let mobile_png = test_png(1200, 900, 3);

        let variants = store_pro_variants(
            &media_dir,
            &store,
            Some(desktop_png.clone()),
            Some(tablet_png.clone()),
            Some(mobile_png.clone()),
        )
        .await
        .expect("pro upload");

        assert_ne!(variants.desktop.hash, variants.tablet.hash);
        assert_ne!(variants.tablet.hash, variants.mobile.hash);
        assert_ne!(variants.desktop.url, variants.tablet.url);
        assert_ne!(variants.tablet.url, variants.mobile.url);
        assert!(variants.focal.is_none());

        let document = creative_asset_urls(&variants, "Headline", "Buy");
        assert_eq!(document["desktop"], json!(variants.desktop.url));
        assert_eq!(document["tablet"], json!(variants.tablet.url));
        assert_eq!(document["mobile"], json!(variants.mobile.url));
        assert!(
            document.get("focal_x").is_none(),
            "pro mode stores no focal point"
        );

        for (variant, original) in [
            (&variants.desktop, &desktop_png),
            (&variants.tablet, &tablet_png),
            (&variants.mobile, &mobile_png),
        ] {
            let key = media::banner_key(&variant.hash, variant.kind);
            let written = store
                .get_object(&key)
                .await
                .expect("read back")
                .expect("present");
            assert_eq!(written.as_ref(), original.as_slice(), "stored verbatim");
        }

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&media_dir);
    }

    #[tokio::test]
    async fn pro_mode_falls_back_to_the_desktop_file_and_validates_every_input() {
        let root = temp_dir("pro-fallback-cdn");
        let media_dir = temp_dir("pro-fallback-media");
        let store = sc_storage::LocalObjectStore::new(&root, "https://cdn.merchant.example.eu");
        let desktop_png = test_png(1200, 900, 11);

        let variants = store_pro_variants(&media_dir, &store, Some(desktop_png), None, None)
            .await
            .expect("desktop-only pro upload");
        assert_eq!(variants.tablet.url, variants.desktop.url);
        assert_eq!(variants.mobile.url, variants.desktop.url);

        let missing = store_pro_variants(&media_dir, &store, None, None, None).await;
        assert!(missing.is_err(), "file_desktop is required in pro mode");

        let invalid_tablet = store_pro_variants(
            &media_dir,
            &store,
            Some(test_png(1200, 900, 12)),
            Some(b"<html>not an image</html>".to_vec()),
            None,
        )
        .await;
        assert!(
            invalid_tablet.is_err(),
            "file_tablet must pass validate_upload too"
        );

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&media_dir);
    }

    #[tokio::test]
    async fn simple_mode_crops_three_variants_around_the_focal_point() {
        let root = temp_dir("simple-cdn");
        let media_dir = temp_dir("simple-media");
        let store = sc_storage::LocalObjectStore::new(&root, "https://cdn.merchant.example.eu");
        let png = test_png(1200, 900, 21);

        let variants =
            store_simple_variants(&media_dir, &store, Some(png), Some("0.25"), Some("0.75"))
                .await
                .expect("simple upload");
        assert_eq!(variants.focal, Some((0.25, 0.75)));
        assert_ne!(variants.desktop.hash, variants.tablet.hash);
        assert_ne!(variants.tablet.hash, variants.mobile.hash);

        let document = creative_asset_urls(&variants, "Headline", "Buy");
        assert_eq!(document["focal_x"], json!(0.25));
        assert_eq!(document["focal_y"], json!(0.75));
        assert_eq!(document["content_type"], json!("image/png"));

        // Without a form focal point the local saliency focal point is used instead.
        let automatic = store_simple_variants(
            &media_dir,
            &store,
            Some(test_png(1200, 900, 21)),
            None,
            Some(""),
        )
        .await
        .expect("saliency fallback upload");
        let (focal_x, focal_y) = automatic.focal.expect("saliency focal");
        assert!((0.0..=1.0).contains(&focal_x));
        assert!((0.0..=1.0).contains(&focal_y));

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&media_dir);
    }

    #[test]
    fn focal_form_values_are_parsed_clamped_and_safely_defaulted() {
        assert_eq!(parse_unit(None), None);
        assert_eq!(parse_unit(Some("")), None);
        assert_eq!(parse_unit(Some("abc")), None);
        assert_eq!(parse_unit(Some("NaN")), None);
        assert_eq!(parse_unit(Some("inf")), None);
        assert_eq!(parse_unit(Some("0.3")), Some(0.3));
        assert_eq!(parse_unit(Some("2.5")), Some(1.0));
        assert_eq!(parse_unit(Some("-1")), Some(0.0));
        assert_eq!(round4(0.1), 0.1);
        assert_eq!(round4(1.0 / 3.0), 0.3333);
    }

    #[test]
    fn upload_limit_leaves_head_room_above_the_image_cap() {
        const {
            assert!(UPLOAD_BODY_LIMIT > MAX_UPLOAD_BYTES);
            assert!(UPLOAD_BODY_LIMIT >= 3 * MAX_UPLOAD_BYTES);
        }
    }

    #[test]
    fn media_paths_are_only_served_for_valid_content_hashes() {
        assert!(media::is_valid_hash(&"a".repeat(32)));
        assert!(!media::is_valid_hash("../../etc/passwd"));
        assert!(!media::is_valid_hash("short"));
        assert!(!media::is_valid_hash("%"));
    }

    #[test]
    fn unsafe_hrefs_never_reach_a_creative() {
        for href in [
            "javascript:alert(1)",
            "http://x.cz",
            "//x.cz",
            "data:text/html,x",
        ] {
            assert!(validate_safe_href(href).is_err());
        }
    }

    /// `10a` review checklist: the studio template escapes every interpolation; no merchant
    /// data may ever be rendered through the `|safe` filter.
    #[test]
    fn banner_builder_never_disables_askama_escaping() {
        let template = include_str!("../../templates/banner_builder.html");
        assert!(
            !template.contains("|safe"),
            "banner_builder.html must not use the |safe filter"
        );
    }
}
