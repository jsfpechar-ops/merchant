//! HTTP routes grouped by dashboard area.

pub mod audit;
pub mod autopilot;
pub mod billing;
pub mod connectors;
pub mod creatives;
pub mod dashboard;
pub mod embed;
pub mod health;
pub mod invoices;
pub mod legal;
pub mod llms;
pub mod orders;
pub mod publishes;
pub mod reports;
pub mod session;
pub mod shopify;
pub mod sponsors;
pub mod traffic_quality;
pub mod webhooks;

use crate::auth::AuthContext;
use crate::templates::{Nav, ShopOption};
use crate::{ApiError, ApiResult, AppState};
use sc_core::TenantId;
use sc_db::repos::shops::{self, ShopRow};
use serde_json::Value;

pub async fn shops_for(state: &AppState, tenant_id: TenantId) -> ApiResult<Vec<ShopRow>> {
    shops::list_shops(&state.pool, tenant_id)
        .await
        .map_err(|error| ApiError::internal("list shops", error))
}

pub fn shop_options(rows: &[ShopRow], selected: Option<i64>) -> Vec<ShopOption> {
    let fallback = rows.first().map(|row| row.id);
    rows.iter()
        .map(|row| ShopOption {
            id: row.id,
            label: format!("{} ({})", row.external_id, row.platform),
            selected: selected.map_or(fallback == Some(row.id), |id| id == row.id),
        })
        .collect()
}

pub fn nav(ctx: &AuthContext, shops: &[ShopRow], active: &str) -> Nav {
    nav_for_shop(ctx, shops, active, shops.first().map(|shop| shop.id))
}

pub fn nav_for_shop(
    ctx: &AuthContext,
    shops: &[ShopRow],
    active: &str,
    shop_id: Option<i64>,
) -> Nav {
    let embed_shop_id = shop_id.or_else(|| shops.first().map(|shop| shop.id));
    Nav {
        tenant_id: ctx.tenant_id.as_i64(),
        role: ctx.role.clone(),
        kill_switch: shops.iter().any(|shop| shop.kill_switch),
        active: active.to_string(),
        embed_url: embed_shop_id.map_or_else(
            || "/placements".to_string(),
            |id| format!("/dashboard/shops/{id}/embed"),
        ),
    }
}

pub fn require_write(ctx: &AuthContext) -> ApiResult<()> {
    if ctx.can_write() {
        Ok(())
    } else {
        Err(ApiError::new(
            axum::http::StatusCode::FORBIDDEN,
            "this role cannot change settings",
        ))
    }
}

/// Merchant screens are for tenant roles only: a sponsor session reads its own proof report and
/// nothing else, so every shop-, placement-, creative- and publish-level page refuses it.
pub fn require_merchant(ctx: &AuthContext) -> ApiResult<()> {
    if ctx.is_merchant() {
        Ok(())
    } else {
        Err(ApiError::new(
            axum::http::StatusCode::FORBIDDEN,
            "this role cannot use the merchant dashboard",
        ))
    }
}

/// Reading the audit trail is open to every merchant role; a sponsor session is refused because a
/// sponsor sees only its own proof report.
pub fn require_audit_read(ctx: &AuthContext) -> ApiResult<()> {
    if ctx.can_read_audit() {
        Ok(())
    } else {
        Err(ApiError::new(
            axum::http::StatusCode::FORBIDDEN,
            "this role cannot read the audit trail",
        ))
    }
}

/// API key management is `owner`/`admin` only (`05b` RBAC matrix).
pub fn require_api_key_admin(ctx: &AuthContext) -> ApiResult<()> {
    if ctx.can_manage_api_keys() {
        Ok(())
    } else {
        Err(ApiError::new(
            axum::http::StatusCode::FORBIDDEN,
            "only owner and admin may manage API keys",
        ))
    }
}

pub fn require_shop(shops: &[ShopRow], shop_id: i64) -> ApiResult<()> {
    if shops.iter().any(|shop| shop.id == shop_id) {
        Ok(())
    } else {
        Err(ApiError::not_found("shop not found"))
    }
}

pub async fn record_audit(
    state: &AppState,
    ctx: &AuthContext,
    shop_id: Option<i64>,
    action: &str,
    detail: &Value,
) -> ApiResult<()> {
    let mut tx = sc_db::begin_tenant_tx(&state.pool, ctx.tenant_id)
        .await
        .map_err(|error| ApiError::internal("begin audit tx", error))?;
    let actor = ctx.audit_actor();
    sc_db::repos::audit::record_audit_event(
        &mut tx,
        ctx.tenant_id,
        shop_id,
        &actor,
        action,
        detail,
    )
    .await
    .map_err(|error| ApiError::internal("record audit event", error))?;
    tx.commit()
        .await
        .map_err(|error| ApiError::internal("commit audit event", error))?;
    Ok(())
}

pub fn split_list(raw: Option<&str>) -> Vec<String> {
    raw.unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shop_options_mark_the_default_selection() {
        let rows = vec![
            ShopRow {
                id: 1,
                tenant_id: 1,
                platform: "shoptet".to_string(),
                external_id: "a".to_string(),
                time_zone: "Europe/Prague".to_string(),
                currency: "CZK".to_string(),
                kill_switch: false,
            },
            ShopRow {
                id: 2,
                tenant_id: 1,
                platform: "shopify".to_string(),
                external_id: "b".to_string(),
                time_zone: "UTC".to_string(),
                currency: "EUR".to_string(),
                kill_switch: true,
            },
        ];

        let options = shop_options(&rows, None);
        assert!(options[0].selected);
        assert!(!options[1].selected);
        assert_eq!(options[1].label, "b (shopify)");

        let explicit = shop_options(&rows, Some(2));
        assert!(!explicit[0].selected);
        assert!(explicit[1].selected);
    }

    #[test]
    fn comma_lists_are_trimmed_and_dropped_when_empty() {
        assert_eq!(
            split_list(Some("home, product ,,")),
            vec!["home", "product"]
        );
        assert!(split_list(None).is_empty());
        assert!(split_list(Some("  ")).is_empty());
    }

    #[test]
    fn a_sponsor_session_is_forbidden_from_every_merchant_screen() {
        let sponsor = AuthContext::new(5, TenantId(1), "sponsor", Some(41));
        let error = require_merchant(&sponsor).expect_err("a sponsor is not a merchant");
        assert_eq!(error.status, axum::http::StatusCode::FORBIDDEN);

        for role in ["owner", "admin", "editor", "viewer", "agency"] {
            assert!(require_merchant(&AuthContext::new(5, TenantId(1), role, None)).is_ok());
        }
    }

    #[test]
    fn a_shop_from_another_tenant_is_not_found() {
        let rows = vec![ShopRow {
            id: 1,
            tenant_id: 1,
            platform: "shoptet".to_string(),
            external_id: "a".to_string(),
            time_zone: "Europe/Prague".to_string(),
            currency: "CZK".to_string(),
            kill_switch: false,
        }];
        assert!(require_shop(&rows, 1).is_ok());
        assert_eq!(
            require_shop(&rows, 2).expect_err("foreign shop").status,
            axum::http::StatusCode::NOT_FOUND
        );
    }
}
