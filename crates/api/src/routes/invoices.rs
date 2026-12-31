//! Sponsor invoices: generation, listing, printable view and CSV export (`05d`).
//!
//! An invoice is written once and never edited (`AGENTS.md` §4). Two isolation rules are enforced
//! in every handler: the tenant comes only from the session cookie, and a `sponsor` session is
//! narrowed to its own `sponsor_id` — the repository applies that filter in SQL, so a foreign
//! invoice is simply absent and answers `404` rather than leaking its existence.

use crate::auth::AuthContext;
use crate::forms::ReportParams;
use crate::routes::{nav, record_audit, require_shop, shops_for};
use crate::templates::{InvoiceLineRow, InvoiceTemplate, InvoicesTemplate};
use crate::{format_money, render, ApiError, ApiResult, AppState};
use axum::body::Body;
use axum::extract::{Form, Path, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use bytes::Bytes;
use chrono::NaiveDate;
use sc_analytics::export::{write_csv_header, write_csv_row, CsvPreset, ExportCell};
use sc_db::repos::billing::{list_ledger_entries_for_period, LedgerRow};
use sc_db::repos::invoices as invoices_repo;
use sc_db::repos::invoices::NewInvoiceLine;
use serde::Deserialize;
use serde_json::json;

/// Longest invoice period the generator accepts, so one request cannot bill several years at once.
pub const MAX_PERIOD_DAYS: i64 = 366;

#[derive(Debug, Clone, Deserialize)]
pub struct InvoiceForm {
    #[serde(default)]
    pub shop_id: Option<String>,
    #[serde(default)]
    pub sponsor_id: Option<String>,
    #[serde(default)]
    pub period_start: Option<String>,
    #[serde(default)]
    pub period_end: Option<String>,
}

/// Invoice generation is `owner`/`admin` only: an `editor` prices campaigns, but only the two
/// accounting roles may issue a bill.
pub fn require_invoice_admin(ctx: &AuthContext) -> ApiResult<()> {
    if matches!(ctx.role.as_str(), "owner" | "admin") {
        Ok(())
    } else {
        Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "only owner and admin may issue invoices",
        ))
    }
}

fn parse_date(raw: Option<&str>, field: &str) -> ApiResult<NaiveDate> {
    let text = raw.map(str::trim).unwrap_or_default();
    if text.is_empty() {
        return Err(ApiError::unprocessable(format!("{field} is required")));
    }
    NaiveDate::parse_from_str(text, "%Y-%m-%d")
        .map_err(|_| ApiError::unprocessable(format!("{field} must be a YYYY-MM-DD date")))
}

fn parse_id(raw: Option<&str>, field: &str) -> ApiResult<i64> {
    crate::forms::parse_required_i64(raw, field).map_err(ApiError::unprocessable)
}

/// Validates the generation form and returns the period it describes.
pub fn parse_period(form: &InvoiceForm) -> ApiResult<(i64, i64, NaiveDate, NaiveDate)> {
    let shop_id = parse_id(form.shop_id.as_deref(), "shop_id")?;
    let sponsor_id = parse_id(form.sponsor_id.as_deref(), "sponsor_id")?;
    let period_start = parse_date(form.period_start.as_deref(), "period_start")?;
    let period_end = parse_date(form.period_end.as_deref(), "period_end")?;
    if period_end < period_start {
        return Err(ApiError::unprocessable(
            "period_end must be on or after period_start",
        ));
    }
    let days = (period_end - period_start).num_days();
    if days > MAX_PERIOD_DAYS {
        return Err(ApiError::unprocessable(
            "an invoice period may not span more than 366 days",
        ));
    }
    Ok((shop_id, sponsor_id, period_start, period_end))
}

pub async fn page(
    State(state): State<AppState>,
    ctx: AuthContext,
    Query(params): Query<crate::routes::traffic_quality::WindowParams>,
) -> ApiResult<Response> {
    let shops = shops_for(&state, ctx.tenant_id).await?;
    let shop_id = match params.shop_id {
        Some(shop_id) => {
            require_shop(&shops, shop_id)?;
            shop_id
        }
        None => shops
            .first()
            .map(|shop| shop.id)
            .ok_or_else(|| ApiError::not_found("no shop yet"))?,
    };

    let invoices =
        invoices_repo::list_invoices(&state.pool, ctx.tenant_id, shop_id, ctx.sponsor_scope())
            .await
            .map_err(|error| ApiError::internal("list invoices", error))?;

    render(InvoicesTemplate {
        nav: nav(&ctx, &shops, "invoices"),
        shop_options: crate::routes::shop_options(&shops, Some(shop_id)),
        shop_id: shop_id.to_string(),
        can_generate: require_invoice_admin(&ctx).is_ok(),
        invoices: invoices
            .iter()
            .map(|invoice| crate::templates::InvoiceRow {
                id: invoice.id.to_string(),
                number: invoice.invoice_number.clone(),
                sponsor_id: invoice.sponsor_id.to_string(),
                period: format!("{} .. {}", invoice.period_start, invoice.period_end),
                subtotal: format_money(invoice.subtotal_minor, invoice.currency.trim()),
                credits: format_money(invoice.credits_minor, invoice.currency.trim()),
                total: format_money(invoice.total_minor, invoice.currency.trim()),
                issued_at: invoice.issued_at.format("%Y-%m-%d %H:%M").to_string(),
            })
            .collect(),
        error: String::new(),
    })
}

pub async fn generate(
    State(state): State<AppState>,
    ctx: AuthContext,
    Form(form): Form<InvoiceForm>,
) -> ApiResult<Response> {
    require_invoice_admin(&ctx)?;
    let shops = shops_for(&state, ctx.tenant_id).await?;
    let (shop_id, sponsor_id, period_start, period_end) = parse_period(&form)?;
    require_shop(&shops, shop_id)?;

    if let Some(existing) =
        find_period_invoice(&state, &ctx, shop_id, sponsor_id, period_start, period_end).await?
    {
        return Ok(Redirect::to(&format!("/invoices/{}", existing.id)).into_response());
    }

    let entries = list_ledger_entries_for_period(
        &state.pool,
        ctx.tenant_id,
        shop_id,
        sponsor_id,
        period_start,
        period_end,
    )
    .await
    .map_err(|error| ApiError::internal("list billing ledger entries for a period", error))?;
    let summary = summarize_period(&entries)?;

    let created = invoices_repo::create_invoice(
        &state.pool,
        ctx.tenant_id,
        &invoices_repo::NewInvoice {
            shop_id,
            sponsor_id,
            invoice_number: invoices_repo::invoice_number(
                shop_id,
                sponsor_id,
                period_start,
                period_end,
            ),
            period_start,
            period_end,
            subtotal_minor: summary.subtotal_minor,
            credits_minor: summary.credits_minor,
            total_minor: summary.total_minor,
            currency: summary.currency.clone(),
            lines: summary.lines,
        },
    )
    .await
    .map_err(|error| ApiError::internal("create the invoice", error))?;

    let invoice_id = match created {
        Some(id) => id,
        None => {
            find_period_invoice(&state, &ctx, shop_id, sponsor_id, period_start, period_end)
                .await?
                .ok_or_else(|| {
                    ApiError::internal("invoice", "the period exists but is not readable")
                })?
                .id
        }
    };

    record_audit(
        &state,
        &ctx,
        Some(shop_id),
        "invoices.generated",
        &json!({
            "invoice_id": invoice_id,
            "sponsor_id": sponsor_id,
            "period_start": period_start.to_string(),
            "period_end": period_end.to_string(),
            "subtotal_minor": summary.subtotal_minor,
            "credits_minor": summary.credits_minor,
            "total_minor": summary.total_minor,
        }),
    )
    .await?;

    Ok(Redirect::to(&format!("/invoices/{invoice_id}")).into_response())
}

async fn find_period_invoice(
    state: &AppState,
    ctx: &AuthContext,
    shop_id: i64,
    sponsor_id: i64,
    period_start: NaiveDate,
    period_end: NaiveDate,
) -> ApiResult<Option<invoices_repo::InvoiceRow>> {
    invoices_repo::get_invoice_for_period(
        &state.pool,
        ctx.tenant_id,
        shop_id,
        sponsor_id,
        period_start,
        period_end,
    )
    .await
    .map_err(|error| ApiError::internal("look up the invoice for a period", error))
}

/// One sponsor-period's invoice content, summed from exactly the ledger entries it was given.
#[derive(Debug, Clone)]
pub struct PeriodSummary {
    pub currency: String,
    pub subtotal_minor: i64,
    pub credits_minor: i64,
    pub total_minor: i64,
    pub lines: Vec<NewInvoiceLine>,
}

/// Sums a period's `charge` and `credit` entries into invoice content.
///
/// The total is floored at zero (`AGENTS.md` §4: an invoice never refunds money). Entries that
/// disagree on currency are refused, because one invoice cannot total two currencies.
pub fn summarize_period(entries: &[LedgerRow]) -> ApiResult<PeriodSummary> {
    let first = entries.first().ok_or_else(|| {
        ApiError::unprocessable("that period has no billing ledger entries for this sponsor")
    })?;
    let currency = first.currency.trim().to_uppercase();

    let mut subtotal_minor: i64 = 0;
    let mut credits_minor: i64 = 0;
    let mut lines = Vec::with_capacity(entries.len());
    for entry in entries {
        if entry.currency.trim().to_uppercase() != currency {
            return Err(ApiError::unprocessable(
                "a sponsor's invoice period must be billed in one currency",
            ));
        }
        let line_kind = match entry.entry_type.as_str() {
            "charge" => {
                subtotal_minor = subtotal_minor
                    .checked_add(entry.amount_minor)
                    .ok_or_else(|| ApiError::internal("sum the period", "amount overflow"))?;
                "usage_charge"
            }
            "credit" => {
                credits_minor = credits_minor
                    .checked_add(entry.amount_minor)
                    .ok_or_else(|| ApiError::internal("sum the period", "amount overflow"))?;
                "credit"
            }
            other => {
                return Err(ApiError::internal(
                    "sum the period",
                    format!("unexpected ledger entry type {other}"),
                ))
            }
        };
        lines.push(NewInvoiceLine {
            line_kind: line_kind.to_string(),
            reference_id: entry.reference_id.clone(),
            description: entry.note.clone(),
            amount_minor: entry.amount_minor,
            currency: currency.clone(),
            campaign_id: entry.campaign_id,
            billing_day: entry.billing_day,
        });
    }

    Ok(PeriodSummary {
        currency,
        subtotal_minor,
        credits_minor,
        total_minor: (subtotal_minor - credits_minor).max(0),
        lines,
    })
}

async fn load_invoice(
    state: &AppState,
    ctx: &AuthContext,
    invoice_id: i64,
) -> ApiResult<(
    invoices_repo::InvoiceRow,
    Vec<invoices_repo::InvoiceLineRow>,
)> {
    let invoice =
        invoices_repo::get_invoice(&state.pool, ctx.tenant_id, invoice_id, ctx.sponsor_scope())
            .await
            .map_err(|error| ApiError::internal("get the invoice", error))?
            .ok_or_else(|| ApiError::not_found("invoice not found"))?;

    let lines = invoices_repo::list_invoice_lines(&state.pool, ctx.tenant_id, invoice_id)
        .await
        .map_err(|error| ApiError::internal("list invoice lines", error))?;
    Ok((invoice, lines))
}

pub async fn detail(
    State(state): State<AppState>,
    ctx: AuthContext,
    Path(invoice_id): Path<i64>,
) -> ApiResult<Response> {
    let shops = shops_for(&state, ctx.tenant_id).await?;
    let (invoice, lines) = load_invoice(&state, &ctx, invoice_id).await?;
    let currency = invoice.currency.trim();

    render(InvoiceTemplate {
        nav: nav(&ctx, &shops, "invoices"),
        invoice_id: invoice.id.to_string(),
        invoice_number: invoice.invoice_number.clone(),
        sponsor_id: invoice.sponsor_id.to_string(),
        period_start: invoice.period_start.to_string(),
        period_end: invoice.period_end.to_string(),
        subtotal: format_money(invoice.subtotal_minor, currency),
        credits: format_money(invoice.credits_minor, currency),
        total: format_money(invoice.total_minor, currency),
        currency: currency.to_string(),
        issued_at: invoice.issued_at.format("%Y-%m-%d %H:%M UTC").to_string(),
        lines: lines
            .iter()
            .map(|line| InvoiceLineRow {
                line_kind: line.line_kind.clone(),
                reference_id: line.reference_id.clone(),
                description: line.description.clone(),
                amount: format_money(line.amount_minor, currency),
            })
            .collect(),
    })
}

pub async fn export(
    State(state): State<AppState>,
    ctx: AuthContext,
    Path(invoice_id): Path<i64>,
    Query(params): Query<ReportParams>,
) -> ApiResult<Response> {
    let preset = CsvPreset::from_slug(params.format.as_deref().unwrap_or("csv_cz_sk"))
        .ok_or_else(|| ApiError::bad_request("format must be csv_cz_sk or csv_rfc"))?;

    let (invoice, lines) = load_invoice(&state, &ctx, invoice_id).await?;
    let currency = invoice.currency.trim().to_string();

    let columns = [
        "invoice_number",
        "sponsor_id",
        "period_start",
        "period_end",
        "line_kind",
        "reference_id",
        "description",
        "amount_minor",
        "currency",
    ]
    .iter()
    .map(|value| value.to_string())
    .collect::<Vec<String>>();

    let mut bytes = Vec::new();
    write_csv_header(&mut bytes, &columns, preset)
        .map_err(|error| ApiError::internal("render the CSV header", error))?;

    let header_cells = |line_kind: &str, reference: &str, description: &str, amount: i64| {
        vec![
            ExportCell::Text(invoice.invoice_number.clone()),
            ExportCell::Int(invoice.sponsor_id),
            ExportCell::Text(invoice.period_start.to_string()),
            ExportCell::Text(invoice.period_end.to_string()),
            ExportCell::Text(line_kind.to_string()),
            ExportCell::Text(reference.to_string()),
            ExportCell::Text(description.to_string()),
            ExportCell::Int(amount),
            ExportCell::Text(currency.clone()),
        ]
    };

    for line in &lines {
        let cells = header_cells(
            &line.line_kind,
            &line.reference_id,
            &line.description,
            line.amount_minor,
        );
        write_csv_row(&mut bytes, &cells, preset)
            .map_err(|error| ApiError::internal("render a CSV row", error))?;
    }
    let total_cells = vec![
        ExportCell::Text(invoice.invoice_number.clone()),
        ExportCell::Int(invoice.sponsor_id),
        ExportCell::Text(invoice.period_start.to_string()),
        ExportCell::Text(invoice.period_end.to_string()),
        ExportCell::Text("total".to_string()),
        ExportCell::Text(String::new()),
        ExportCell::Text("invoice total after credits".to_string()),
        ExportCell::Int(invoice.total_minor),
        ExportCell::Text(currency),
    ];
    write_csv_row(&mut bytes, &total_cells, preset)
        .map_err(|error| ApiError::internal("render the CSV total", error))?;

    let filename = format!("invoice-{}.csv", invoice.invoice_number);
    let disposition = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
        .map_err(|error| ApiError::internal("build the CSV content disposition", error))?;

    Ok((
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/csv; charset=utf-8"),
            ),
            (header::CONTENT_DISPOSITION, disposition),
        ],
        Body::from(Bytes::from(bytes)),
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ledger(
        entry_type: &str,
        amount_minor: i64,
        currency: &str,
        reference_id: &str,
        campaign_id: Option<i64>,
        billing_day: Option<NaiveDate>,
    ) -> LedgerRow {
        LedgerRow {
            id: 1,
            tenant_id: 1,
            shop_id: 2,
            sponsor_id: Some(3),
            campaign_id,
            billing_day,
            entry_type: entry_type.to_string(),
            amount_minor,
            currency: currency.to_string(),
            reference_id: reference_id.to_string(),
            note: format!("note for {reference_id}"),
        }
    }

    fn day(text: &str) -> Option<NaiveDate> {
        Some(NaiveDate::parse_from_str(text, "%Y-%m-%d").expect("date"))
    }

    #[test]
    fn the_period_total_is_charges_minus_credits_summed_from_its_entries() {
        let summary = summarize_period(&[
            ledger(
                "charge",
                10_000,
                "CZK",
                "usage:2-3-c10-2026-12-14",
                Some(10),
                day("2026-12-14"),
            ),
            ledger(
                "charge",
                3_000,
                "CZK",
                "usage:2-3-c11-2026-12-14",
                Some(11),
                day("2026-12-14"),
            ),
            ledger(
                "credit",
                2_000,
                "CZK",
                "late-ivt:2-3-c10-2026-12-14-v1",
                Some(10),
                day("2026-12-14"),
            ),
        ])
        .expect("summary");

        assert_eq!(summary.currency, "CZK");
        assert_eq!(summary.subtotal_minor, 13_000);
        assert_eq!(summary.credits_minor, 2_000);
        assert_eq!(summary.total_minor, 11_000);
        assert_eq!(summary.lines.len(), 3);
        let charge_sum: i64 = summary
            .lines
            .iter()
            .filter(|line| line.line_kind == "usage_charge")
            .map(|line| line.amount_minor)
            .sum();
        let credit_sum: i64 = summary
            .lines
            .iter()
            .filter(|line| line.line_kind == "credit")
            .map(|line| line.amount_minor)
            .sum();
        assert_eq!(charge_sum, summary.subtotal_minor);
        assert_eq!(credit_sum, summary.credits_minor);
    }

    #[test]
    fn a_credit_never_makes_the_period_total_negative() {
        let summary = summarize_period(&[
            ledger(
                "charge",
                100,
                "CZK",
                "usage:2-3-c10-2026-12-14",
                Some(10),
                day("2026-12-14"),
            ),
            ledger(
                "credit",
                450,
                "CZK",
                "late-ivt:2-3-c10-2026-12-14-v1",
                Some(10),
                day("2026-12-14"),
            ),
        ])
        .expect("summary");

        assert_eq!(summary.total_minor, 0);
        assert_eq!(summary.credits_minor, 450, "the credit is still itemised");
    }

    #[test]
    fn legacy_entries_stay_sponsor_level_lines_with_no_campaign_or_day() {
        let summary = summarize_period(&[ledger(
            "charge",
            900,
            " czk ",
            "usage:2-3-2026-12-14",
            None,
            None,
        )])
        .expect("summary");

        assert_eq!(summary.currency, "CZK");
        let line = &summary.lines[0];
        assert_eq!(line.line_kind, "usage_charge");
        assert_eq!(line.campaign_id, None);
        assert_eq!(line.billing_day, None);
        assert_eq!(line.currency, "CZK");
    }

    #[test]
    fn campaign_lines_keep_their_campaign_and_billing_day() {
        let summary = summarize_period(&[ledger(
            "charge",
            900,
            "CZK",
            "usage:2-3-c10-2026-12-14",
            Some(10),
            day("2026-12-14"),
        )])
        .expect("summary");

        assert_eq!(summary.lines[0].campaign_id, Some(10));
        assert_eq!(summary.lines[0].billing_day, day("2026-12-14"));
    }

    #[test]
    fn a_period_that_mixes_currencies_is_refused() {
        let refused = summarize_period(&[
            ledger(
                "charge",
                900,
                "CZK",
                "usage:2-3-c10-2026-12-14",
                Some(10),
                day("2026-12-14"),
            ),
            ledger(
                "charge",
                300,
                "EUR",
                "usage:2-3-c11-2026-12-14",
                Some(11),
                day("2026-12-14"),
            ),
        ])
        .expect_err("mixed currencies");
        assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[test]
    fn an_empty_period_is_unprocessable() {
        let refused = summarize_period(&[]).expect_err("empty period");
        assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    fn form(shop: &str, sponsor: &str, start: &str, end: &str) -> InvoiceForm {
        InvoiceForm {
            shop_id: Some(shop.to_string()),
            sponsor_id: Some(sponsor.to_string()),
            period_start: Some(start.to_string()),
            period_end: Some(end.to_string()),
        }
    }

    #[test]
    fn a_well_formed_period_is_accepted() {
        let (shop, sponsor, start, end) =
            parse_period(&form("2", "3", "2026-12-01", "2026-12-31")).expect("period");
        assert_eq!((shop, sponsor), (2, 3));
        assert_eq!(start.to_string(), "2026-12-01");
        assert_eq!(end.to_string(), "2026-12-31");
    }

    #[test]
    fn a_reversed_or_over_long_period_is_unprocessable() {
        assert_eq!(
            parse_period(&form("2", "3", "2026-12-31", "2026-12-01"))
                .expect_err("reversed")
                .status,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            parse_period(&form("2", "3", "2024-01-01", "2026-12-31"))
                .expect_err("too long")
                .status,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }

    #[test]
    fn missing_or_malformed_ids_and_dates_are_unprocessable() {
        for broken in [
            form("", "3", "2026-12-01", "2026-12-31"),
            form("two", "3", "2026-12-01", "2026-12-31"),
            form("2", "", "2026-12-01", "2026-12-31"),
            form("2", "3", "soon", "2026-12-31"),
            form("2", "3", "2026-12-01", ""),
        ] {
            assert_eq!(
                parse_period(&broken).expect_err("bad input").status,
                StatusCode::UNPROCESSABLE_ENTITY
            );
        }
    }

    #[test]
    fn only_owner_and_admin_may_issue_an_invoice() {
        use sc_core::TenantId;
        for role in ["owner", "admin"] {
            assert!(require_invoice_admin(&AuthContext::new(1, TenantId(1), role, None)).is_ok());
        }
        for role in ["editor", "viewer", "agency", "sponsor"] {
            assert_eq!(
                require_invoice_admin(&AuthContext::new(1, TenantId(1), role, None))
                    .expect_err("denied")
                    .status,
                StatusCode::FORBIDDEN,
                "{role} must not issue an invoice"
            );
        }
    }

    #[test]
    fn a_sponsor_scope_is_taken_from_the_session_and_never_from_the_request() {
        use sc_core::TenantId;
        let sponsor = AuthContext::new(1, TenantId(1), "sponsor", Some(42));
        assert_eq!(sponsor.sponsor_scope(), Some(42));
        for role in ["owner", "admin", "editor", "viewer", "agency"] {
            let merchant = AuthContext::new(1, TenantId(1), role, None);
            assert_eq!(
                merchant.sponsor_scope(),
                None,
                "{role} reads every sponsor of the tenant"
            );
        }
    }
}
