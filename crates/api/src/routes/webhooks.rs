//! Inbound platform webhooks (`POST /v1/webhooks/shoptet`, `POST /v1/webhooks/shopify`).
//!
//! Both platforms authenticate with an HMAC header rather than a session cookie, so these routes
//! bypass [`crate::auth`] entirely and verify the digest before anything else happens. The tenant
//! is resolved through the `SECURITY DEFINER` `sc_resolve_shop_webhook_target` helper *before* any
//! tenant-scoped transaction: with `FORCE ROW LEVEL SECURITY` a direct `shops` read would return
//! nothing.

use crate::{ApiError, ApiResult, AppState};
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use sc_core::limits::CATALOG_BURST_DEBOUNCE;
use sc_core::{Shop, TenantId};
use sc_db::repos::privacy as db_privacy;
use sc_db::repos::{orders, products, shops};
use sc_shopify::orders::{cancelled_order_id, ShopifyOrder};
use sc_shopify::privacy as shopify_privacy;
use sc_shopify::webhooks::{
    classify_topic, decode_base64_signature, ShopifyEvent, ShopifyProduct, HMAC_HEADER,
    SHOP_DOMAIN_HEADER, TOPIC_HEADER,
};
use sc_shoptet::client::ShoptetClientConfig;
use sc_shoptet::webhooks::{
    signature_is_well_formed, verify_shoptet_signature, ShoptetEvent, ShoptetWebhook,
    SIGNATURE_HEADER,
};
use serde_json::{json, Value};

pub const SHOPTET_BODY_LIMIT: usize = 64 * 1024;
pub const SHOPIFY_BODY_LIMIT: usize = 256 * 1024;
/// GDPR payloads carry a customer id and two order-id arrays, never a document: 64 KiB is generous.
pub const SHOPIFY_PRIVACY_BODY_LIMIT: usize = 64 * 1024;

fn accepted() -> Response {
    (StatusCode::OK, Json(json!({ "status": "accepted" }))).into_response()
}

fn ignored() -> Response {
    (StatusCode::OK, Json(json!({ "status": "ignored" }))).into_response()
}

fn unauthorized() -> ApiError {
    ApiError::new(StatusCode::UNAUTHORIZED, "invalid webhook signature")
}

fn misrouted_privacy() -> ApiError {
    ApiError::bad_request("privacy webhooks must use the privacy endpoint")
}

fn shopify_stock_delta(event: &ShopifyEvent, product: &ShopifyProduct) -> Option<bool> {
    match event {
        ShopifyEvent::ProductUpdate => Some(product.in_stock()),
        ShopifyEvent::ProductDelete => Some(false),
        _ => None,
    }
}

pub async fn shoptet_webhook(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let signature_header = headers
        .get(SIGNATURE_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    // Shoptet signs with a 40-char hex HMAC-SHA1 digest. A header that is not even the right shape
    // is refused before any database work and before any HMAC is computed.
    if !signature_is_well_formed(signature_header) {
        return Err(unauthorized());
    }

    if body.len() > SHOPTET_BODY_LIMIT {
        return Err(ApiError::bad_request("webhook body is too large"));
    }
    let hook: ShoptetWebhook = serde_json::from_slice(&body)
        .map_err(|_| ApiError::bad_request("malformed webhook payload"))?;

    let target = products::resolve_webhook_target(&state.pool, "shoptet", &hook.eshop_id)
        .await
        .map_err(|error| ApiError::internal("resolve shoptet webhook target", error))?
        .ok_or_else(|| ApiError::not_found("unknown eshop id"))?;

    let encrypted_key = target
        .encrypted_hmac_key
        .as_deref()
        .ok_or_else(unauthorized)?;
    let secret = sc_db::crypto::decrypt_with_env_key(encrypted_key)
        .map_err(|error| ApiError::internal("decrypt shoptet webhook key", error))?;
    if !verify_shoptet_signature(&secret, &body, signature_header) {
        return Err(unauthorized());
    }

    let tenant_id = TenantId(target.tenant_id);
    let bucket_secs = CATALOG_BURST_DEBOUNCE.as_secs() as i64;
    let ext_id = hook.product_ext_id();
    match hook.classify() {
        ShoptetEvent::Ignored => Ok(ignored()),
        ShoptetEvent::JobFinished => {
            let job_id = hook.event_instance.trim().to_string();
            if job_id.is_empty() {
                return Ok(ignored());
            }
            // P1-04: the deduplicated job row is persisted *before* the 200 is returned,
            // so a restart between the acknowledgement and the download can no longer
            // lose a finished snapshot. sc-workers claims queued rows on its sweep and
            // applies them with bounded retries; a Shoptet redelivery of the same
            // webhook hits the UNIQUE (tenant_id, shop_id, job_id) key and no-ops.
            let inserted = sc_shoptet::snapshot::enqueue_snapshot_job(
                &state.pool,
                tenant_id,
                target.shop_id,
                &job_id,
            )
            .await
            .map_err(|error| ApiError::internal("enqueue the Shoptet snapshot job", error))?;
            if inserted {
                tracing::info!(%job_id, shop_id = target.shop_id, "enqueued a Shoptet snapshot job");
            }
            Ok(accepted())
        }
        ShoptetEvent::StockMovement | ShoptetEvent::StockMassMovement => {
            let movements = hook.stock_movements();
            if movements.is_empty() {
                // A thin delivery names the SKU but not the level; the level is re-read from the
                // catalogue later instead of being guessed from the event name.
                products::enqueue_price_refresh(
                    &state.pool,
                    tenant_id,
                    target.shop_id,
                    &ext_id,
                    bucket_secs,
                )
                .await
                .map_err(|error| ApiError::internal("enqueue shoptet price refresh", error))?;
                return Ok(accepted());
            }
            sc_shoptet::snapshot::apply_sku_stock_deltas(
                &state.pool,
                tenant_id,
                target.shop_id,
                &movements,
                bucket_secs,
            )
            .await
            .map_err(|error| ApiError::internal("apply shoptet stock movements", error))?;
            Ok(accepted())
        }
        ShoptetEvent::SoldOut | ShoptetEvent::InStock => {
            products::apply_webhook_stock_delta(
                &state.pool,
                tenant_id,
                target.shop_id,
                &ext_id,
                hook.classify() == ShoptetEvent::InStock,
                bucket_secs,
            )
            .await
            .map_err(|error| ApiError::internal("apply shoptet stock delta", error))?;
            Ok(accepted())
        }
        ShoptetEvent::AddonUninstall => {
            crate::routes::connectors::uninstall(&state, tenant_id, target.shop_id).await?;
            Ok(accepted())
        }
        ShoptetEvent::ProductChanged => {
            if apply_inline_product(&state, &target, tenant_id, &hook).await? {
                return Ok(accepted());
            }
            products::enqueue_price_refresh(
                &state.pool,
                tenant_id,
                target.shop_id,
                &ext_id,
                bucket_secs,
            )
            .await
            .map_err(|error| ApiError::internal("enqueue shoptet price refresh", error))?;
            Ok(accepted())
        }
        ShoptetEvent::OrderCreate => {
            let payload = match hook.payload() {
                Some(inline) => {
                    sc_shoptet::orders::sanitised_order(&sc_shoptet::orders::order_object(inline))
                }
                None => {
                    let raw: Value = serde_json::from_slice(&body)
                        .map_err(|_| ApiError::bad_request("malformed order payload"))?;
                    sc_shoptet::orders::sanitised_order(&raw)
                }
            };
            let shop = shops::get_shop(&state.pool, tenant_id, target.shop_id)
                .await
                .map_err(|error| ApiError::internal("load the ordering shop", error))?
                .ok_or_else(|| ApiError::not_found("shop not found"))?;

            // `order:update` is the same delivery as `order:create`; it only reverses an attribution
            // once the order reaches a cancelled/storno state.
            if sc_shoptet::orders::order_is_cancelled(&payload) {
                let external_id = sc_shoptet::orders::order_code(&payload, &hook.event_instance)
                    .ok_or_else(|| ApiError::bad_request("malformed order payload"))?;
                orders::reverse_verified_order(
                    &state.pool,
                    tenant_id,
                    target.shop_id,
                    &external_id,
                    None,
                )
                .await
                .map_err(|error| ApiError::internal("reverse the order attribution", error))?;
                return Ok(accepted());
            }

            let parsed = match sc_shoptet::orders::parse_order(&payload, &shop.currency) {
                Ok(parsed) => parsed,
                Err(_) => {
                    // A `sendPayload`-less delivery carries only the order code, so the order is
                    // re-read from the API before it is attributed.
                    let hydrated = hydrate_thin_order(
                        &state,
                        tenant_id,
                        target.shop_id,
                        &payload,
                        &hook.event_instance,
                    )
                    .await?;
                    sc_shoptet::orders::parse_order(
                        &sc_shoptet::orders::sanitised_order(&hydrated),
                        &shop.currency,
                    )
                    .map_err(|_| ApiError::bad_request("malformed order payload"))?
                }
            };
            orders::upsert_verified_order(
                &state.pool,
                tenant_id,
                &orders::VerifiedOrderInput::new(
                    target.shop_id,
                    &parsed.external_id,
                    parsed.revenue_minor,
                    &parsed.currency,
                    parsed.items_json(),
                    parsed.ordered_at,
                ),
            )
            .await
            .map_err(|error| ApiError::internal("ingest the verified order", error))?;
            Ok(accepted())
        }
        ShoptetEvent::OrderReversed => {
            let payload: Value = serde_json::from_slice(&body)
                .map_err(|_| ApiError::bad_request("malformed order payload"))?;
            let payload = sc_shoptet::orders::sanitised_order(&payload);
            let external_id = sc_shoptet::orders::order_external_id(&payload)
                .ok_or_else(|| ApiError::bad_request("malformed order payload"))?;
            orders::reverse_verified_order(
                &state.pool,
                tenant_id,
                target.shop_id,
                &external_id,
                None,
            )
            .await
            .map_err(|error| ApiError::internal("reverse the order attribution", error))?;
            Ok(accepted())
        }
    }
}

/// Applies a `product:create` / `product:update` delivery that arrived with `sendPayload: "full"`.
///
/// Returns `false` when the payload is absent or unusable, so the caller falls back to the coalesced
/// refresh signal instead of losing the change.
async fn apply_inline_product(
    state: &AppState,
    target: &products::WebhookTarget,
    tenant_id: TenantId,
    hook: &ShoptetWebhook,
) -> ApiResult<bool> {
    let Some(payload) = hook.product_payload() else {
        return Ok(false);
    };
    let Ok(Some(product)) = sc_shoptet::snapshot::parse_product(payload, &target.currency) else {
        return Ok(false);
    };
    let shop = platform_shop(state, tenant_id, target.shop_id).await?;
    let lang = products::get_catalog_feed(&state.pool, tenant_id, target.shop_id)
        .await
        .map_err(|error| ApiError::internal("load the Shoptet catalog feed", error))?
        .map(|feed| feed.lang)
        .unwrap_or_else(|| "cs".to_string());
    sc_shoptet::snapshot::apply_snapshot_products(&state.pool, &shop, &lang, &[product], false)
        .await
        .map_err(|error| ApiError::internal("apply a Shoptet product webhook", error))?;
    Ok(true)
}

/// The platform-neutral view of a stored shop row, which the connector helpers work with.
async fn platform_shop(state: &AppState, tenant_id: TenantId, shop_id: i64) -> ApiResult<Shop> {
    let row = shops::get_shop(&state.pool, tenant_id, shop_id)
        .await
        .map_err(|error| ApiError::internal("load the shop", error))?
        .ok_or_else(|| ApiError::not_found("shop not found"))?;
    let platform = sc_db::repos::outbox::parse_platform(&row.platform)
        .map_err(|error| ApiError::internal("parse the shop platform", error))?;
    Ok(Shop {
        id: row.id,
        tenant_id: TenantId(row.tenant_id),
        platform,
        time_zone: row.time_zone,
        currency: row.currency,
    })
}

pub async fn shopify_webhook(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let signature_header = headers
        .get(HMAC_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let provided = decode_base64_signature(signature_header).ok_or_else(unauthorized)?;

    if body.len() > SHOPIFY_BODY_LIMIT {
        return Err(ApiError::bad_request("webhook body is too large"));
    }

    // HMAC first, topic second: an ignored topic must never be a free pass for an unauthenticated
    // caller, and no attacker-controlled JSON is parsed before the digest matches.
    let shop_domain = headers
        .get(SHOP_DOMAIN_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .trim()
        .to_string();
    if shop_domain.is_empty() {
        return Err(ApiError::bad_request("missing shop domain header"));
    }

    let target = products::resolve_webhook_target(&state.pool, "shopify", &shop_domain)
        .await
        .map_err(|error| ApiError::internal("resolve shopify webhook target", error))?
        .ok_or_else(|| ApiError::not_found("unknown shop domain"))?;

    let encrypted_key = target
        .encrypted_hmac_key
        .as_deref()
        .ok_or_else(unauthorized)?;
    let secret = sc_db::crypto::decrypt_with_env_key(encrypted_key)
        .map_err(|error| ApiError::internal("decrypt shopify webhook key", error))?;
    if !verify_shopify_signature(&secret, &body, provided) {
        return Err(unauthorized());
    }

    let topic = headers
        .get(TOPIC_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let tenant_id = TenantId(target.tenant_id);
    match classify_topic(topic) {
        // `inventory_levels/update` carries no product id: answering here keeps it at 0 GraphQL
        // points and leaves stock changes to `products/update`.
        ShopifyEvent::Ignored => Ok(ignored()),
        ShopifyEvent::Privacy(_) => Err(misrouted_privacy()),
        event @ (ShopifyEvent::ProductUpdate | ShopifyEvent::ProductDelete) => {
            let product: ShopifyProduct = serde_json::from_slice(&body)
                .map_err(|_| ApiError::bad_request("malformed webhook payload"))?;
            let in_stock = shopify_stock_delta(&event, &product)
                .ok_or_else(|| ApiError::bad_request("malformed webhook payload"))?;
            products::apply_webhook_stock_delta(
                &state.pool,
                tenant_id,
                target.shop_id,
                &product.id,
                in_stock,
                CATALOG_BURST_DEBOUNCE.as_secs() as i64,
            )
            .await
            .map_err(|error| ApiError::internal("apply shopify stock delta", error))?;
            Ok(accepted())
        }
        ShopifyEvent::OrderCreate => {
            let payload: Value = serde_json::from_slice(&body)
                .map_err(|_| ApiError::bad_request("malformed order payload"))?;
            let order = ShopifyOrder::parse(&payload, &target.currency)
                .map_err(|_| ApiError::bad_request("malformed order payload"))?;
            orders::upsert_verified_order(
                &state.pool,
                tenant_id,
                &orders::VerifiedOrderInput::new(
                    target.shop_id,
                    &order.external_id,
                    order.revenue_minor,
                    &order.currency,
                    order.items_json.clone(),
                    order.ordered_at.unwrap_or_else(chrono::Utc::now),
                ),
            )
            .await
            .map_err(|error| ApiError::internal("ingest the verified order", error))?;
            Ok(accepted())
        }
        ShopifyEvent::OrderCancelled => {
            let payload: Value = serde_json::from_slice(&body)
                .map_err(|_| ApiError::bad_request("malformed order payload"))?;
            let external_id = cancelled_order_id(&payload)
                .map_err(|_| ApiError::bad_request("malformed order payload"))?;
            orders::reverse_verified_order(
                &state.pool,
                tenant_id,
                target.shop_id,
                &external_id,
                None,
            )
            .await
            .map_err(|error| ApiError::internal("reverse the order attribution", error))?;
            Ok(accepted())
        }
    }
}

/// `POST /v1/webhooks/shopify/privacy`: the three mandatory GDPR topics.
///
/// Verification is the first statement and uses the app-level client secret, so Shopify's review
/// harness (which posts a broken HMAC to each topic) gets `401` before any database work. The
/// payload is parsed for `shop_domain`, `shop_id` and `data_request.id` only; the `customer`
/// object and the order-id arrays are dropped by serde and never logged.
pub async fn shopify_privacy_webhook(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let app = state.config.shopify.clone().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "the Shopify connector is not configured on this deployment",
        )
    })?;
    if body.len() > SHOPIFY_PRIVACY_BODY_LIMIT {
        return Err(ApiError::too_large("privacy webhook body is too large"));
    }
    let signature = headers
        .get(shopify_privacy::HMAC_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if !shopify_privacy::verify(app.secret(), &body, signature) {
        return Err(unauthorized());
    }

    let topic = headers
        .get(shopify_privacy::TOPIC_HEADER)
        .and_then(|value| value.to_str().ok())
        .and_then(shopify_privacy::GdprTopic::from_header)
        .ok_or_else(|| ApiError::bad_request("unknown privacy topic"))?;
    let payload = shopify_privacy::GdprPayload::parse(&body)
        .map_err(|_| ApiError::bad_request("malformed privacy payload"))?;
    let header_domain = headers
        .get(shopify_privacy::SHOP_DOMAIN_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let Some(domain) = payload.resolved_domain(header_domain) else {
        return Err(ApiError::bad_request(
            "the privacy payload has no shop domain",
        ));
    };

    let target = products::resolve_webhook_target(&state.pool, "shopify", &domain)
        .await
        .map_err(|error| ApiError::internal("resolve shopify privacy target", error))?;
    let Some(target) = target else {
        // Shopify retries for 48 hours after an uninstall; a shop we no longer know about holds no
        // personal data of ours, so the request is answered rather than refused.
        tracing::info!(%domain, topic = topic.as_str(), "privacy request for an unknown shop");
        return Ok(accepted());
    };

    let tenant_id = TenantId(target.tenant_id);
    db_privacy::record_data_request(
        &state.pool,
        tenant_id,
        Some(target.shop_id),
        topic.request_type(),
        db_privacy::COMPLETED,
    )
    .await
    .map_err(|error| ApiError::internal("record the privacy request", error))?;

    if topic.wipes_install() {
        crate::routes::shopify::redact_shop(&state, tenant_id, target.shop_id).await?;
    }
    Ok(accepted())
}

/// Re-reads a thin `order:create` payload from the Shoptet API.
///
/// Shoptet can deliver only the envelope plus the order code in `eventInstance`, so the order is
/// fetched with the short-lived API token the shared token manager mints (never the durable
/// add-on token) and scrubbed of shopper personal data (`email`, `phone`, `customer`,
/// `billingAddress`, `deliveryAddress`) before anything is stored.
async fn hydrate_thin_order(
    state: &AppState,
    tenant_id: TenantId,
    shop_id: i64,
    payload: &Value,
    event_instance: &str,
) -> ApiResult<Value> {
    let code = sc_shoptet::orders::order_code(payload, event_instance)
        .ok_or_else(|| ApiError::bad_request("malformed order payload"))?;
    // Hydration is best effort: without Shoptet credentials or a stored token the thin payload stays
    // a `400`, exactly as it behaved before, instead of turning into a connector error.
    if ShoptetClientConfig::from_env().is_err() {
        return Err(ApiError::bad_request("malformed order payload"));
    }
    let manager = crate::routes::connectors::shoptet_token_manager(state)?;
    let hydrated = manager
        .call_api(tenant_id, shop_id, |client, api_token| {
            let code = code.clone();
            async move { client.fetch_order(&api_token, &code).await }
        })
        .await;
    let mut order = match hydrated {
        Ok(Some(order)) => order,
        Ok(None) => return Err(ApiError::bad_request("malformed order payload")),
        Err(error) if sc_shoptet::client::is_reconnect_required(&error) => {
            return Err(ApiError::bad_request("malformed order payload"));
        }
        Err(error) => {
            tracing::warn!(shop_id, %error, "could not hydrate a thin Shoptet order webhook");
            return Err(ApiError::new(
                StatusCode::BAD_GATEWAY,
                "shoptet order lookup failed",
            ));
        }
    };
    sc_shoptet::orders::strip_shopper_pii(&mut order);
    Ok(order)
}

fn verify_shopify_signature(secret: &[u8], body: &[u8], provided: [u8; 32]) -> bool {
    sc_shopify::webhooks::verify_signature(secret, body, provided)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_body_limits_match_the_brief() {
        const { assert!(SHOPTET_BODY_LIMIT == 65_536) };
        const { assert!(SHOPIFY_PRIVACY_BODY_LIMIT == 65_536) };
        const { assert!(SHOPIFY_BODY_LIMIT == 262_144) };
    }

    #[test]
    fn the_privacy_route_is_separate_from_the_store_webhook() {
        assert_eq!(
            shopify_privacy::PRIVACY_PATH,
            "/v1/webhooks/shopify/privacy"
        );
        assert_ne!(
            shopify_privacy::PRIVACY_PATH,
            sc_shopify::webhooks::WEBHOOK_PATH
        );
    }

    #[test]
    fn a_malformed_signature_is_refused_before_any_database_work() {
        assert!(!signature_is_well_formed(""));
        assert!(!signature_is_well_formed("not-hex"));
        assert!(!signature_is_well_formed(&"a".repeat(39)));
        assert!(signature_is_well_formed(&"a".repeat(40)));
    }

    #[test]
    fn product_update_uses_inventory_and_delete_marks_out_of_stock() {
        let sold_out: ShopifyProduct = serde_json::from_value(json!({
            "id": "3",
            "status": "active",
            "variants": [{"inventory_quantity": 0, "inventory_policy": "deny"}]
        }))
        .expect("product");
        assert_eq!(
            shopify_stock_delta(&ShopifyEvent::ProductUpdate, &sold_out),
            Some(false)
        );
        assert_eq!(
            shopify_stock_delta(&ShopifyEvent::ProductDelete, &sold_out),
            Some(false)
        );

        let available: ShopifyProduct = serde_json::from_value(json!({
            "id": "3",
            "status": "active",
            "variants": [{"inventory_quantity": 1, "inventory_policy": "deny"}]
        }))
        .expect("product");
        assert_eq!(
            shopify_stock_delta(&ShopifyEvent::ProductUpdate, &available),
            Some(true)
        );
        assert_eq!(
            shopify_stock_delta(&ShopifyEvent::OrderCreate, &available),
            None
        );
    }

    #[test]
    fn misrouted_privacy_is_a_bad_request() {
        assert_eq!(misrouted_privacy().status, StatusCode::BAD_REQUEST);
        assert_eq!(
            classify_topic("shop/redact"),
            ShopifyEvent::Privacy(shopify_privacy::GdprTopic::ShopRedact)
        );
    }

    #[test]
    fn a_thin_order_payload_is_recognised_as_needing_hydration() {
        let thin = json!({
            "eshopId": 519812,
            "event": "order:create",
            "eventCreated": "2026-12-17T10:15:30+0100",
            "eventInstance": "2026007788",
        });
        assert!(
            sc_shoptet::orders::parse_order(&thin, "CZK").is_err(),
            "the thin envelope carries no items or total"
        );
        assert_eq!(
            sc_shoptet::orders::order_code(&thin, "2026007788").as_deref(),
            Some("2026007788")
        );

        let hydrated = json!({
            "code": "2026007788",
            "currency": "CZK",
            "totalPrice": "119,50",
            "email": "shopper@example.cz",
            "items": [{ "code": "SKU-1", "quantity": 1, "price": "119,50" }],
        });
        let parsed = sc_shoptet::orders::parse_order(&hydrated, "CZK").expect("hydrated order");
        assert_eq!(parsed.revenue_minor, 11_950);
    }
}
