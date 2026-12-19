//! `POST /v1/orders` — generic order ingestion for any website.
//!
//! A signed body is a verified order; an unsigned body from a registered `shop_domains` origin is a
//! *reported* order and is never billed as a verified CPA. A present-but-wrong signature is always a
//! `401`: silently downgrading it would let a broken integration keep collecting value.

use crate::{ApiError, AppState};
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use sc_core::TenantId;
use sc_db::repos::orders;
use sc_web_embed::orders::{
    authorize, store, OrderPayload, OrderRejection, MAX_ORDER_BODY_BYTES, SIGNATURE_HEADER,
};

pub async fn ingest(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let payload = match OrderPayload::parse(&body) {
        Ok(payload) => payload,
        Err(OrderRejection::TooLarge) => {
            return error(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large")
        }
        Err(OrderRejection::TooManyItems) => {
            return error(StatusCode::BAD_REQUEST, "too_many_items")
        }
        Err(_) => return error(StatusCode::BAD_REQUEST, "invalid_request"),
    };

    let target = match orders::resolve_web_embed_order_target(&state.pool, payload.shop_id).await {
        Ok(Some(target)) => target,
        Ok(None) => return error(StatusCode::NOT_FOUND, "unknown_shop"),
        Err(error) => {
            return ApiError::internal("resolve the web embed order target", error).into_response()
        }
    };
    let tenant_id = TenantId(target.tenant_id);

    let signature = header(&headers, SIGNATURE_HEADER);
    let origin = header(&headers, "origin");
    let domain_matches = match origin.as_deref() {
        Some(origin) => {
            match orders::shop_domain_matches(&state.pool, tenant_id, target.shop_id, origin).await
            {
                Ok(matches) => matches,
                Err(error) => {
                    return ApiError::internal("match the order origin", error).into_response()
                }
            }
        }
        None => false,
    };

    let hmac_key = match target.encrypted_hmac_key.as_deref() {
        Some(key) => match sc_db::crypto::decrypt_with_env_key(key) {
            Ok(plain) => Some(plain),
            Err(error) => {
                return ApiError::internal("decrypt the order hmac key", error).into_response()
            }
        },
        None => None,
    };

    let verified = match authorize(
        hmac_key.as_deref(),
        &body,
        signature.as_deref(),
        origin.as_deref(),
        domain_matches,
    ) {
        Ok(verified) => verified,
        Err(OrderRejection::BadSignatureFormat) => {
            return error(StatusCode::UNAUTHORIZED, "invalid_signature")
        }
        Err(_) => return error(StatusCode::FORBIDDEN, "unregistered_origin"),
    };

    match store(&state.pool, tenant_id, target.shop_id, &payload, verified).await {
        Ok(_) => (
            StatusCode::OK,
            Json(serde_json::json!({ "status": "stored", "verified": verified })),
        )
            .into_response(),
        Err(error) => ApiError::internal("store the web embed order", error).into_response(),
    }
}

fn header(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

fn error(status: StatusCode, code: &'static str) -> Response {
    (status, Json(serde_json::json!({ "error": code }))).into_response()
}

/// Body limit for the route registration.
pub const BODY_LIMIT: usize = MAX_ORDER_BODY_BYTES;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_signature_header_name_matches_the_documented_one() {
        assert_eq!(SIGNATURE_HEADER, "X-SC-Signature");
        // Header lookup is case-insensitive through `HeaderMap`, which axum provides.
        let mut headers = HeaderMap::new();
        headers.insert("x-sc-signature", "abc".parse().expect("header"));
        assert_eq!(header(&headers, SIGNATURE_HEADER).as_deref(), Some("abc"));
        assert_eq!(header(&headers, "origin"), None);
    }
}
