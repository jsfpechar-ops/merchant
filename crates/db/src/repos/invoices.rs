//! Immutable sponsor invoices (`05d`).
//!
//! An invoice is written once and never edited (`AGENTS.md` §4): every later correction is a new
//! `billing_ledger` credit. Creation is idempotent through
//! `UNIQUE (shop_id, sponsor_id, period_start, period_end)`, so re-generating a period returns the
//! invoice that already exists instead of duplicating a charge.
//!
//! Every read takes an explicit `sponsor_filter` for a `sponsor` session, so the HTTP layer cannot
//! forget the isolation check: passing `Some(id)` is the only way to be scoped, and it is applied
//! in SQL rather than after the fact.

use anyhow::Context;
use chrono::{DateTime, NaiveDate, Utc};
use sc_core::TenantId;
use sqlx::PgPool;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct InvoiceRow {
    pub id: i64,
    pub tenant_id: i64,
    pub shop_id: i64,
    pub sponsor_id: i64,
    pub invoice_number: String,
    pub period_start: NaiveDate,
    pub period_end: NaiveDate,
    pub subtotal_minor: i64,
    pub credits_minor: i64,
    pub total_minor: i64,
    pub currency: String,
    pub issued_at: DateTime<Utc>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct InvoiceLineRow {
    pub id: i64,
    pub tenant_id: i64,
    pub invoice_id: i64,
    pub line_kind: String,
    pub reference_id: String,
    pub description: String,
    pub amount_minor: i64,
    pub currency: String,
    /// `NULL` for a legacy sponsor-level line.
    pub campaign_id: Option<i64>,
    /// `NULL` for a legacy sponsor-level line.
    pub billing_day: Option<NaiveDate>,
}

#[derive(Debug, Clone)]
pub struct NewInvoiceLine {
    pub line_kind: String,
    pub reference_id: String,
    pub description: String,
    pub amount_minor: i64,
    pub currency: String,
    pub campaign_id: Option<i64>,
    pub billing_day: Option<NaiveDate>,
}

#[derive(Debug, Clone)]
pub struct NewInvoice {
    pub shop_id: i64,
    pub sponsor_id: i64,
    pub invoice_number: String,
    pub period_start: NaiveDate,
    pub period_end: NaiveDate,
    pub subtotal_minor: i64,
    pub credits_minor: i64,
    pub total_minor: i64,
    pub currency: String,
    pub lines: Vec<NewInvoiceLine>,
}

/// Charge and credit totals for one sponsor and period, straight from the append-only ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LedgerPeriodTotals {
    pub subtotal_minor: i64,
    pub credits_minor: i64,
    pub has_entries: bool,
}

impl LedgerPeriodTotals {
    /// `total_minor = (subtotal_minor - credits_minor).max(0)`: a credit never makes an invoice
    /// negative, and money never leaves integer minor units.
    pub fn total_minor(&self) -> i64 {
        (self.subtotal_minor - self.credits_minor).max(0)
    }
}

fn validate_new_invoice(invoice: &NewInvoice) -> anyhow::Result<String> {
    if invoice.period_end < invoice.period_start {
        anyhow::bail!("an invoice period must end on or after it starts");
    }
    if invoice.subtotal_minor < 0 || invoice.credits_minor < 0 || invoice.total_minor < 0 {
        anyhow::bail!("invoice amounts cannot be negative");
    }
    if invoice.invoice_number.trim().is_empty() {
        anyhow::bail!("an invoice number is required");
    }
    let currency = invoice.currency.trim().to_uppercase();
    if currency.len() != 3 || !currency.chars().all(|ch| ch.is_ascii_uppercase()) {
        anyhow::bail!("currency must be a 3-letter ISO-4217 code");
    }
    Ok(currency)
}

/// Sums `charge` and `credit` ledger entries for `(shop, sponsor)` whose billing day falls in
/// `[start, end]`, using the same day rule as `list_ledger_entries_for_period`.
pub async fn ledger_period_totals(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    sponsor_id: i64,
    period_start: NaiveDate,
    period_end: NaiveDate,
) -> anyhow::Result<LedgerPeriodTotals> {
    if period_end < period_start {
        anyhow::bail!("an invoice period must end on or after it starts");
    }
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let row: (i64, i64, i64) = sqlx::query_as(
        "SELECT \
           COALESCE(SUM(amount_minor) FILTER (WHERE entry_type = 'charge'), 0)::BIGINT, \
           COALESCE(SUM(amount_minor) FILTER (WHERE entry_type = 'credit'), 0)::BIGINT, \
           COUNT(*)::BIGINT \
         FROM billing_ledger \
         WHERE tenant_id = $1 AND shop_id = $2 AND sponsor_id = $3 \
           AND entry_type IN ('charge', 'credit') \
           AND COALESCE(billing_day, (created_at AT TIME ZONE 'UTC')::date) >= $4 \
           AND COALESCE(billing_day, (created_at AT TIME ZONE 'UTC')::date) <= $5",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(sponsor_id)
    .bind(period_start)
    .bind(period_end)
    .fetch_one(&mut *tx)
    .await
    .context("sum the billing ledger for an invoice period")?;
    tx.commit().await.context("commit the ledger period sum")?;

    Ok(LedgerPeriodTotals {
        subtotal_minor: row.0,
        credits_minor: row.1,
        has_entries: row.2 > 0,
    })
}

/// The invoice already issued for exactly this sponsor and period, if any.
///
/// An issued invoice is never re-summed: a repeat issue action must return this row, so a credit
/// that arrived later in the ledger cannot change the amount the sponsor was already invoiced.
pub async fn get_invoice_for_period(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    sponsor_id: i64,
    period_start: NaiveDate,
    period_end: NaiveDate,
) -> anyhow::Result<Option<InvoiceRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let row = sqlx::query_as::<_, InvoiceRow>(
        "SELECT id, tenant_id, shop_id, sponsor_id, invoice_number, period_start, period_end, \
         subtotal_minor, credits_minor, total_minor, currency, issued_at \
         FROM invoices \
         WHERE tenant_id = $1 AND shop_id = $2 AND sponsor_id = $3 \
           AND period_start = $4 AND period_end = $5",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(sponsor_id)
    .bind(period_start)
    .bind(period_end)
    .fetch_optional(&mut *tx)
    .await
    .context("look up the invoice for a period")?;
    tx.commit()
        .await
        .context("commit the invoice period lookup")?;
    Ok(row)
}

/// Creates an invoice and its lines atomically.
///
/// Returns `Ok(None)` when the period already has an invoice: `ON CONFLICT DO NOTHING` makes
/// re-generating a period a no-op rather than a second charge.
pub async fn create_invoice(
    pool: &PgPool,
    tenant_id: TenantId,
    invoice: &NewInvoice,
) -> anyhow::Result<Option<i64>> {
    let currency = validate_new_invoice(invoice)?;

    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let inserted: Option<i64> = sqlx::query_scalar(
        "INSERT INTO invoices \
         (tenant_id, shop_id, sponsor_id, invoice_number, period_start, period_end, \
          subtotal_minor, credits_minor, total_minor, currency) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
         ON CONFLICT (shop_id, sponsor_id, period_start, period_end) DO NOTHING RETURNING id",
    )
    .bind(tenant_id.as_i64())
    .bind(invoice.shop_id)
    .bind(invoice.sponsor_id)
    .bind(&invoice.invoice_number)
    .bind(invoice.period_start)
    .bind(invoice.period_end)
    .bind(invoice.subtotal_minor)
    .bind(invoice.credits_minor)
    .bind(invoice.total_minor)
    .bind(&currency)
    .fetch_optional(&mut *tx)
    .await
    .context("insert an immutable invoice")?;

    let Some(invoice_id) = inserted else {
        tx.commit().await.context("commit idempotent invoice")?;
        return Ok(None);
    };

    for line in &invoice.lines {
        sqlx::query(
            "INSERT INTO invoice_lines \
             (tenant_id, invoice_id, line_kind, reference_id, description, amount_minor, currency, \
              campaign_id, billing_day) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
             ON CONFLICT (tenant_id, invoice_id, line_kind, reference_id) DO NOTHING",
        )
        .bind(tenant_id.as_i64())
        .bind(invoice_id)
        .bind(&line.line_kind)
        .bind(&line.reference_id)
        .bind(&line.description)
        .bind(line.amount_minor)
        .bind(line.currency.trim().to_uppercase())
        .bind(line.campaign_id)
        .bind(line.billing_day)
        .execute(&mut *tx)
        .await
        .context("insert an invoice line")?;
    }

    tx.commit().await.context("commit the invoice")?;
    Ok(Some(invoice_id))
}

/// Invoices for one shop, optionally narrowed to a single sponsor (a `sponsor` session).
pub async fn list_invoices(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    sponsor_filter: Option<i64>,
) -> anyhow::Result<Vec<InvoiceRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let rows = sqlx::query_as::<_, InvoiceRow>(
        "SELECT id, tenant_id, shop_id, sponsor_id, invoice_number, period_start, period_end, \
         subtotal_minor, credits_minor, total_minor, currency, issued_at \
         FROM invoices \
         WHERE tenant_id = $1 AND shop_id = $2 AND ($3::BIGINT IS NULL OR sponsor_id = $3) \
         ORDER BY period_start DESC, id DESC",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(sponsor_filter)
    .fetch_all(&mut *tx)
    .await
    .context("list invoices")?;
    tx.commit().await.context("commit list invoices")?;
    Ok(rows)
}

/// One invoice by id, with the sponsor scope applied in SQL so a foreign invoice is simply absent.
pub async fn get_invoice(
    pool: &PgPool,
    tenant_id: TenantId,
    invoice_id: i64,
    sponsor_filter: Option<i64>,
) -> anyhow::Result<Option<InvoiceRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let row = sqlx::query_as::<_, InvoiceRow>(
        "SELECT id, tenant_id, shop_id, sponsor_id, invoice_number, period_start, period_end, \
         subtotal_minor, credits_minor, total_minor, currency, issued_at \
         FROM invoices \
         WHERE tenant_id = $1 AND id = $2 AND ($3::BIGINT IS NULL OR sponsor_id = $3)",
    )
    .bind(tenant_id.as_i64())
    .bind(invoice_id)
    .bind(sponsor_filter)
    .fetch_optional(&mut *tx)
    .await
    .context("get an invoice")?;
    tx.commit().await.context("commit get invoice")?;
    Ok(row)
}

pub async fn list_invoice_lines(
    pool: &PgPool,
    tenant_id: TenantId,
    invoice_id: i64,
) -> anyhow::Result<Vec<InvoiceLineRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let rows = sqlx::query_as::<_, InvoiceLineRow>(
        "SELECT id, tenant_id, invoice_id, line_kind, reference_id, description, amount_minor, \
         currency, campaign_id, billing_day FROM invoice_lines \
         WHERE tenant_id = $1 AND invoice_id = $2 ORDER BY line_kind, id",
    )
    .bind(tenant_id.as_i64())
    .bind(invoice_id)
    .fetch_all(&mut *tx)
    .await
    .context("list invoice lines")?;
    tx.commit().await.context("commit list invoice lines")?;
    Ok(rows)
}

/// Appends one row to the append-only billing-day status log.
#[allow(clippy::too_many_arguments)]
pub async fn record_billing_day_closure(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    sponsor_id: i64,
    billing_day: NaiveDate,
    from_state: &str,
    to_state: &str,
    event: &str,
) -> anyhow::Result<i64> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO billing_day_closures \
         (tenant_id, shop_id, sponsor_id, billing_day, from_state, to_state, event) \
         VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING id",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(sponsor_id)
    .bind(billing_day)
    .bind(from_state)
    .bind(to_state)
    .bind(event)
    .fetch_one(&mut *tx)
    .await
    .context("append a billing-day closure")?;
    tx.commit()
        .await
        .context("commit the billing-day closure")?;
    Ok(id)
}

/// A deterministic, human-readable invoice number: `INV-<shop>-<sponsor>-<start>-<end>`.
pub fn invoice_number(
    shop_id: i64,
    sponsor_id: i64,
    period_start: NaiveDate,
    period_end: NaiveDate,
) -> String {
    format!(
        "INV-{shop_id}-{sponsor_id}-{}-{}",
        period_start.format("%Y%m%d"),
        period_end.format("%Y%m%d")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).expect("date")
    }

    fn invoice() -> NewInvoice {
        NewInvoice {
            shop_id: 2,
            sponsor_id: 3,
            invoice_number: invoice_number(2, 3, date(2026, 12, 1), date(2026, 12, 31)),
            period_start: date(2026, 12, 1),
            period_end: date(2026, 12, 31),
            subtotal_minor: 900,
            credits_minor: 450,
            total_minor: 450,
            currency: "czk".to_string(),
            lines: Vec::new(),
        }
    }

    #[test]
    fn an_invoice_nets_charges_and_credits_in_integer_minor_units() {
        let totals = LedgerPeriodTotals {
            subtotal_minor: 900,
            credits_minor: 450,
            has_entries: true,
        };
        assert_eq!(totals.total_minor(), 450);
    }

    #[test]
    fn credits_larger_than_charges_floor_the_total_at_zero() {
        let totals = LedgerPeriodTotals {
            subtotal_minor: 100,
            credits_minor: 450,
            has_entries: true,
        };
        assert_eq!(
            totals.total_minor(),
            0,
            "an invoice is never negative and never refunds money"
        );
    }

    #[test]
    fn a_reversed_period_is_refused() {
        let mut broken = invoice();
        broken.period_end = date(2026, 11, 1);
        assert!(validate_new_invoice(&broken).is_err());
    }

    #[test]
    fn negative_amounts_and_missing_numbers_are_refused() {
        let mut negative = invoice();
        negative.total_minor = -1;
        assert!(validate_new_invoice(&negative).is_err());

        let mut blank = invoice();
        blank.invoice_number = "  ".to_string();
        assert!(validate_new_invoice(&blank).is_err());

        let mut bad_currency = invoice();
        bad_currency.currency = "CZKX".to_string();
        assert!(validate_new_invoice(&bad_currency).is_err());

        let mut lowercase = invoice();
        lowercase.currency = "eur".to_string();
        assert_eq!(validate_new_invoice(&lowercase).expect("upper"), "EUR");
    }

    #[test]
    fn the_invoice_number_is_deterministic_so_a_retry_collides_instead_of_duplicating() {
        let first = invoice_number(2, 3, date(2026, 12, 1), date(2026, 12, 31));
        let again = invoice_number(2, 3, date(2026, 12, 1), date(2026, 12, 31));
        assert_eq!(first, again);
        assert_eq!(first, "INV-2-3-20261201-20261231");
        assert_ne!(
            first,
            invoice_number(2, 4, date(2026, 12, 1), date(2026, 12, 31))
        );
    }
}
