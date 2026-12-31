//! Publish history, publish requests and rollback.

use crate::auth::AuthContext;
use crate::forms::{parse_required_i64, PublishQuery, ShopIdForm};
use crate::routes::{nav, record_audit, require_merchant, require_write, shops_for};
use crate::templates::{PublishTableRow, PublishesTemplate};
use crate::{render, ApiError, ApiResult, AppState};
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::Form;
use sc_db::repos::{publishes, shops};
use serde_json::json;

pub async fn page(
    State(state): State<AppState>,
    ctx: AuthContext,
    Query(query): Query<PublishQuery>,
) -> ApiResult<Response> {
    require_merchant(&ctx)?;
    let shop_rows = shops_for(&state, ctx.tenant_id).await?;

    let requested = query
        .shop_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| value.parse::<i64>())
        .transpose()
        .map_err(|_| ApiError::bad_request("shop_id must be an integer"))?;

    let shop_id = requested.or_else(|| shop_rows.first().map(|shop| shop.id));

    let rows = match shop_id {
        Some(shop_id) => {
            shops::get_shop(&state.pool, ctx.tenant_id, shop_id)
                .await
                .map_err(|error| ApiError::internal("load shop", error))?
                .ok_or_else(|| ApiError::not_found("shop not found"))?;
            publishes::list_publishes(&state.pool, ctx.tenant_id, shop_id)
                .await
                .map_err(|error| ApiError::internal("list publishes", error))?
        }
        None => Vec::new(),
    };

    render(PublishesTemplate {
        nav: nav(&ctx, &shop_rows, "publishes"),
        rows: publish_table_rows(&rows, ctx.can_write()),
        shops: crate::routes::shop_options(&shop_rows, shop_id),
        selected_shop: shop_id.map(|id| id.to_string()).unwrap_or_default(),
        error: String::new(),
    })
}

/// A rollback is only offered for a `live` publish of a session that may write: the state machine
/// refuses the event from every other state, so rendering the button elsewhere would be a dead end.
fn publish_table_rows(rows: &[publishes::PublishRow], can_write: bool) -> Vec<PublishTableRow> {
    rows.iter()
        .map(|row| PublishTableRow {
            id: row.id,
            version: row.version,
            state: row.state.clone(),
            state_version: row.state_version,
            can_rollback: can_write && row.state == "live",
        })
        .collect()
}

pub async fn request_publish_for_shop(
    State(state): State<AppState>,
    ctx: AuthContext,
    Path(shop_id): Path<i64>,
) -> ApiResult<Response> {
    request_publish_for(&state, &ctx, shop_id, "dashboard").await?;
    Ok(Redirect::to(&format!("/publishes?shop_id={shop_id}")).into_response())
}

pub async fn publish_from_form(
    State(state): State<AppState>,
    ctx: AuthContext,
    Form(form): Form<ShopIdForm>,
) -> ApiResult<Response> {
    let shop_id =
        parse_required_i64(form.shop_id.as_deref(), "shop_id").map_err(ApiError::bad_request)?;
    request_publish_for(&state, &ctx, shop_id, "dashboard").await?;
    Ok(Redirect::to(&format!("/publishes?shop_id={shop_id}")).into_response())
}

/// The compile request every publish path enqueues, so a dashboard publish and a guided first-banner
/// publish carry the same shop settings into the worker.
pub(crate) fn publish_request_payload(shop: &shops::ShopRow, reason: &str) -> serde_json::Value {
    json!({
        "schema": 3,
        "reason": reason,
        "shop_id": shop.id,
        "platform": shop.platform,
        "currency": shop.currency,
        "time_zone": shop.time_zone,
        "kill": shop.kill_switch,
    })
}

/// Enqueues a compile request. The `sc-workers` outbox dispatcher consumes it and drives
/// `compile_and_publish`, so the dashboard never blocks on a CDN push.
pub(crate) async fn request_publish_for(
    state: &AppState,
    ctx: &AuthContext,
    shop_id: i64,
    reason: &str,
) -> ApiResult<(i64, i64)> {
    require_write(ctx)?;

    let shop = shops::get_shop(&state.pool, ctx.tenant_id, shop_id)
        .await
        .map_err(|error| ApiError::internal("load shop", error))?
        .ok_or_else(|| ApiError::not_found("shop not found"))?;

    let request = publish_request_payload(&shop, reason);

    crate::actions::gate(
        state,
        ctx,
        crate::actions::DashboardAction::RequestPublish,
        Some(shop_id),
        json!({ "shop_id": shop_id, "reason": reason }),
    )
    .await?;

    let (publish_id, version) =
        publishes::request_publish(&state.pool, ctx.tenant_id, shop_id, &request, &ctx.role)
            .await
            .map_err(|error| ApiError::internal("request publish", error))?;

    record_audit(
        state,
        ctx,
        Some(shop_id),
        "publish.requested",
        &json!({
            "publish_id": publish_id,
            "version": version,
            "reason": reason,
        }),
    )
    .await?;

    Ok((publish_id, version))
}

pub async fn rollback(
    State(state): State<AppState>,
    ctx: AuthContext,
    Path(publish_id): Path<i64>,
) -> ApiResult<Response> {
    require_write(&ctx)?;

    let mut tx = sc_db::begin_tenant_tx(&state.pool, ctx.tenant_id)
        .await
        .map_err(|error| ApiError::internal("begin rollback lookup", error))?;
    let shop_id: Option<i64> =
        sqlx::query_scalar("SELECT shop_id FROM publishes WHERE tenant_id = $1 AND id = $2")
            .bind(ctx.tenant_id.as_i64())
            .bind(publish_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| ApiError::internal("load publish shop", error))?;
    tx.commit()
        .await
        .map_err(|error| ApiError::internal("commit rollback lookup", error))?;

    let shop_id = shop_id.ok_or_else(|| ApiError::not_found("publish not found"))?;

    crate::actions::gate(
        &state,
        &ctx,
        crate::actions::DashboardAction::RollbackPublish,
        Some(shop_id),
        json!({ "shop_id": shop_id, "publish_id": publish_id }),
    )
    .await?;

    // Per docs/RUNTIME-PROTOCOL.md §5.3, rolling back a live publish records the rollback and
    // enqueues the next monotonic version in one transaction, so workers can never publish from a
    // half-applied rollback.
    let (shop_id, new_publish_id, new_version) = publishes::rollback_and_republish(
        &state.pool,
        ctx.tenant_id,
        publish_id,
        &ctx.audit_actor(),
    )
    .await
    .map_err(|_| ApiError::not_found("publish not found or not live"))?;

    record_audit(
        &state,
        &ctx,
        Some(shop_id),
        "publish.rolled_back",
        &json!({
            "publish_id": publish_id,
            "shop_id": shop_id,
            "state": "rolled_back",
            "new_publish_id": new_publish_id,
            "new_version": new_version,
        }),
    )
    .await?;

    Ok(Redirect::to(&format!("/publishes?shop_id={shop_id}")).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use askama::Template;
    use sc_core::state_machines::{PublishEvent, PublishState};

    #[test]
    fn only_a_live_publish_can_be_rolled_back() {
        assert_eq!(
            PublishState::Live.transition(PublishEvent::Rollback),
            Ok(PublishState::RolledBack)
        );
        assert!(PublishState::Requested
            .transition(PublishEvent::Rollback)
            .is_err());
        assert!(PublishState::Invalid
            .transition(PublishEvent::Rollback)
            .is_err());
    }

    #[test]
    fn requested_publishes_are_not_terminal_before_pushing() {
        assert!(!PublishState::Requested.is_terminal());
        assert!(PublishState::RolledBack.is_terminal());
    }

    fn row(id: i64, state: &str) -> publishes::PublishRow {
        publishes::PublishRow {
            id,
            tenant_id: 1,
            shop_id: 2,
            version: id,
            state: state.to_string(),
            state_version: 1,
        }
    }

    #[test]
    fn only_a_live_publish_offers_the_rollback_form() {
        let rows = publish_table_rows(
            &[
                row(1, "live"),
                row(2, "requested"),
                row(3, "superseded"),
                row(4, "rolled_back"),
            ],
            true,
        );
        assert!(rows[0].can_rollback);
        assert!(!rows[1].can_rollback);
        assert!(!rows[2].can_rollback);
        assert!(!rows[3].can_rollback);
    }

    #[test]
    fn a_read_only_session_never_offers_a_rollback_form() {
        let rows = publish_table_rows(&[row(1, "live")], false);
        assert!(!rows[0].can_rollback);
        assert_eq!(rows[0].version, 1);
        assert_eq!(rows[0].state_version, 1);
    }

    #[test]
    fn an_empty_publish_page_renders_no_broken_publish_action() {
        let template = PublishesTemplate {
            nav: crate::templates::Nav {
                tenant_id: 7,
                role: "owner".to_string(),
                kill_switch: false,
                active: "publishes".to_string(),
                embed_url: String::new(),
            },
            rows: Vec::new(),
            shops: Vec::new(),
            selected_shop: String::new(),
            error: String::new(),
        };
        let html = template.render().expect("render publishes page");
        assert!(
            !html.contains("/shops//publish"),
            "a tenant with no shops must not get a broken publish action"
        );
        assert!(html.contains("No publishes yet."));
    }

    #[test]
    fn a_selected_shop_renders_the_publish_action() {
        let template = PublishesTemplate {
            nav: crate::templates::Nav {
                tenant_id: 7,
                role: "owner".to_string(),
                kill_switch: false,
                active: "publishes".to_string(),
                embed_url: String::new(),
            },
            rows: publish_table_rows(&[row(9, "live")], true),
            shops: Vec::new(),
            selected_shop: "9".to_string(),
            error: String::new(),
        };
        let html = template.render().expect("render publishes page");
        assert!(html.contains("/shops/9/publish"));
        assert!(html.contains("/publishes/9/rollback"));
        assert!(html.contains("Rollback"));
    }
}
