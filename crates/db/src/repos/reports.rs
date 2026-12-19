//! Saved custom reports, their schedules, and scoped Reporting API keys (`05a`).
//!
//! Every read and write is tenant-scoped twice: `TenantId` is passed explicitly, `tenant_id = $1` is
//! the first predicate, and `FORCE ROW LEVEL SECURITY` enforces it again in Postgres. A bearer key is
//! only ever stored as a SHA-256 digest, so a database dump cannot be replayed against the API.

use anyhow::Context;
use chrono::{DateTime, Utc};
use sc_core::TenantId;
use serde_json::Value;
use sqlx::PgPool;

/// The scope a Reporting API key needs to read reports.
pub const REPORTS_READ_SCOPE: &str = "reports:read";

/// Upper bound on a scheduled report's row count, mirroring the interactive export cap.
pub const MAX_SCHEDULED_ROWS: u32 = 10_000;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct SavedReportRow {
    pub id: i64,
    pub tenant_id: i64,
    pub shop_id: Option<i64>,
    pub name: String,
    pub spec_json: Value,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct NewSavedReport<'a> {
    pub shop_id: Option<i64>,
    pub name: &'a str,
    pub spec_json: &'a Value,
    pub created_by: &'a str,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ScheduledReportRow {
    pub id: i64,
    pub tenant_id: i64,
    pub saved_report_id: i64,
    pub cadence: String,
    pub format: String,
    pub destination_kind: String,
    pub destination_cfg: Value,
    pub next_run_at: DateTime<Utc>,
    pub last_run_at: Option<DateTime<Utc>>,
    pub active: bool,
}

#[derive(Debug, Clone)]
pub struct NewScheduledReport<'a> {
    pub saved_report_id: i64,
    pub cadence: &'a str,
    pub format: &'a str,
    pub destination_kind: &'a str,
    pub destination_cfg: &'a Value,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ApiKeyRow {
    pub id: i64,
    pub tenant_id: i64,
    pub name: String,
    pub key_prefix: String,
    pub scopes: Value,
    pub revoked_at: Option<DateTime<Utc>>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct NewApiKey<'a> {
    pub name: &'a str,
    pub key_prefix: &'a str,
    pub token_hash: &'a [u8],
    pub scopes: &'a Value,
}

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct ResolvedApiKey {
    pub id: i64,
    pub tenant_id: i64,
    pub scopes: Value,
}

/// A due schedule plus the report spec it points at, as `sc_due_scheduled_reports` returns it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct DueScheduledReport {
    pub id: i64,
    pub tenant_id: i64,
    pub saved_report_id: i64,
    pub cadence: String,
    pub format: String,
    pub destination_kind: String,
    pub destination_cfg: Value,
    pub spec_json: Value,
}

/// Interval between two runs of a cadence. Calendar months are handled by [`advance_by`], because a
/// `k * 86_400` second month drifts over a year.
pub fn cadence_interval(cadence: &str) -> anyhow::Result<chrono::Duration> {
    match cadence {
        "daily" => Ok(chrono::Duration::days(1)),
        "weekly" => Ok(chrono::Duration::weeks(1)),
        "monthly" => Ok(chrono::Duration::days(30)),
        other => anyhow::bail!("unknown report cadence `{other}`"),
    }
}

/// Advances a schedule by exactly one cadence step, calendar-aware for `monthly`.
pub fn advance_by(from: DateTime<Utc>, cadence: &str) -> anyhow::Result<DateTime<Utc>> {
    let step = cadence_interval(cadence)?;
    if cadence != "monthly" {
        return Ok(from + step);
    }
    let naive = from.naive_utc();
    let (year, month) = if naive.date().month() == 12 {
        (naive.date().year() + 1, 1)
    } else {
        (naive.date().year(), naive.date().month() + 1)
    };
    let day = naive.date().day().min(days_in_month(year, month));
    let date = chrono::NaiveDate::from_ymd_opt(year, month, day)
        .ok_or_else(|| anyhow::anyhow!("monthly cadence produced an invalid date"))?;
    Ok(DateTime::<Utc>::from_naive_utc_and_offset(
        date.and_time(naive.time()),
        Utc,
    ))
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        _ => 30,
    }
}

use chrono::Datelike;

/// Splits a JSONB scope list into a vector of scope strings, ignoring anything that is not a string.
pub fn scopes_from(scopes: &[String]) -> anyhow::Result<Value> {
    for scope in scopes {
        if scope.trim().is_empty() {
            anyhow::bail!("an API key scope must not be empty");
        }
    }
    Ok(Value::from(scopes.to_vec()))
}

/// Whether a stored scope list admits `scope`. An unknown scope never admits anything.
pub fn has_scope(scopes: &Value, scope: &str) -> bool {
    scopes
        .as_array()
        .map(|values| values.iter().any(|value| value.as_str() == Some(scope)))
        .unwrap_or(false)
}

pub async fn create_saved_report(
    pool: &PgPool,
    tenant_id: TenantId,
    report: &NewSavedReport<'_>,
) -> anyhow::Result<SavedReportRow> {
    let name = report.name.trim();
    if name.is_empty() {
        anyhow::bail!("a saved report needs a name");
    }
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let row = sqlx::query_as::<_, SavedReportRow>(
        "INSERT INTO saved_reports (tenant_id, shop_id, name, spec_json, created_by) \
         VALUES ($1, $2, $3, $4, $5) \
         RETURNING id, tenant_id, shop_id, name, spec_json, created_by, created_at, updated_at",
    )
    .bind(tenant_id.as_i64())
    .bind(report.shop_id)
    .bind(name)
    .bind(report.spec_json)
    .bind(report.created_by)
    .fetch_one(&mut *tx)
    .await
    .context("create saved report")?;
    tx.commit().await.context("commit create saved report")?;
    Ok(row)
}

pub async fn list_saved_reports(
    pool: &PgPool,
    tenant_id: TenantId,
) -> anyhow::Result<Vec<SavedReportRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let rows = sqlx::query_as::<_, SavedReportRow>(
        "SELECT id, tenant_id, shop_id, name, spec_json, created_by, created_at, updated_at \
         FROM saved_reports WHERE tenant_id = $1 ORDER BY created_at DESC, id DESC",
    )
    .bind(tenant_id.as_i64())
    .fetch_all(&mut *tx)
    .await
    .context("list saved reports")?;
    tx.commit().await.context("commit list saved reports")?;
    Ok(rows)
}

/// A saved report is only visible to its own tenant, so another tenant's id is a `404`, not a `403`.
pub async fn get_saved_report(
    pool: &PgPool,
    tenant_id: TenantId,
    saved_report_id: i64,
) -> anyhow::Result<Option<SavedReportRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let row = sqlx::query_as::<_, SavedReportRow>(
        "SELECT id, tenant_id, shop_id, name, spec_json, created_by, created_at, updated_at \
         FROM saved_reports WHERE tenant_id = $1 AND id = $2",
    )
    .bind(tenant_id.as_i64())
    .bind(saved_report_id)
    .fetch_optional(&mut *tx)
    .await
    .context("get saved report")?;
    tx.commit().await.context("commit get saved report")?;
    Ok(row)
}

pub async fn create_scheduled_report(
    pool: &PgPool,
    tenant_id: TenantId,
    schedule: &NewScheduledReport<'_>,
) -> anyhow::Result<ScheduledReportRow> {
    if !["daily", "weekly", "monthly"].contains(&schedule.cadence) {
        anyhow::bail!("cadence must be daily, weekly or monthly");
    }
    if !["csv", "xlsx", "parquet"].contains(&schedule.format) {
        anyhow::bail!("format must be csv, xlsx or parquet");
    }
    if !["email", "bucket"].contains(&schedule.destination_kind) {
        anyhow::bail!("destination_kind must be email or bucket");
    }
    let next_run_at = advance_by(Utc::now(), schedule.cadence)?;
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let saved_exists: Option<i64> =
        sqlx::query_scalar("SELECT id FROM saved_reports WHERE tenant_id = $1 AND id = $2")
            .bind(tenant_id.as_i64())
            .bind(schedule.saved_report_id)
            .fetch_optional(&mut *tx)
            .await
            .context("confirm the saved report before scheduling")?;
    if saved_exists.is_none() {
        anyhow::bail!("saved report not found for this tenant");
    }
    let row = sqlx::query_as::<_, ScheduledReportRow>(
        "INSERT INTO scheduled_reports \
         (tenant_id, saved_report_id, cadence, format, destination_kind, destination_cfg, next_run_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7) \
         RETURNING id, tenant_id, saved_report_id, cadence, format, destination_kind, \
                   destination_cfg, next_run_at, last_run_at, active",
    )
    .bind(tenant_id.as_i64())
    .bind(schedule.saved_report_id)
    .bind(schedule.cadence)
    .bind(schedule.format)
    .bind(schedule.destination_kind)
    .bind(schedule.destination_cfg)
    .bind(next_run_at)
    .fetch_one(&mut *tx)
    .await
    .context("create scheduled report")?;
    tx.commit()
        .await
        .context("commit create scheduled report")?;
    Ok(row)
}

pub async fn list_scheduled_reports(
    pool: &PgPool,
    tenant_id: TenantId,
) -> anyhow::Result<Vec<ScheduledReportRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let rows = sqlx::query_as::<_, ScheduledReportRow>(
        "SELECT id, tenant_id, saved_report_id, cadence, format, destination_kind, \
                destination_cfg, next_run_at, last_run_at, active \
         FROM scheduled_reports WHERE tenant_id = $1 ORDER BY next_run_at ASC, id ASC",
    )
    .bind(tenant_id.as_i64())
    .fetch_all(&mut *tx)
    .await
    .context("list scheduled reports")?;
    tx.commit().await.context("commit list scheduled reports")?;
    Ok(rows)
}

/// Marks a schedule as just run and advances it by one cadence step in the same statement.
pub async fn mark_scheduled_report_run(
    pool: &PgPool,
    tenant_id: TenantId,
    schedule_id: i64,
    ran_at: DateTime<Utc>,
    next_run_at: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let updated = sqlx::query(
        "UPDATE scheduled_reports SET last_run_at = $3, next_run_at = $4 \
         WHERE tenant_id = $1 AND id = $2",
    )
    .bind(tenant_id.as_i64())
    .bind(schedule_id)
    .bind(ran_at)
    .bind(next_run_at)
    .execute(&mut *tx)
    .await
    .context("mark scheduled report run")?;
    tx.commit().await.context("commit scheduled report run")?;
    Ok(updated.rows_affected() == 1)
}

pub async fn deactivate_scheduled_report(
    pool: &PgPool,
    tenant_id: TenantId,
    schedule_id: i64,
) -> anyhow::Result<bool> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let updated =
        sqlx::query("UPDATE scheduled_reports SET active = FALSE WHERE tenant_id = $1 AND id = $2")
            .bind(tenant_id.as_i64())
            .bind(schedule_id)
            .execute(&mut *tx)
            .await
            .context("deactivate scheduled report")?;
    tx.commit()
        .await
        .context("commit deactivate scheduled report")?;
    Ok(updated.rows_affected() == 1)
}

pub async fn create_api_key(
    pool: &PgPool,
    tenant_id: TenantId,
    key: &NewApiKey<'_>,
) -> anyhow::Result<ApiKeyRow> {
    if key.token_hash.len() != 32 {
        anyhow::bail!("an API key token hash must be a 32-byte SHA-256 digest");
    }
    if !has_scope(key.scopes, REPORTS_READ_SCOPE) {
        anyhow::bail!("an API key must carry the {REPORTS_READ_SCOPE} scope");
    }
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let row = sqlx::query_as::<_, ApiKeyRow>(
        "INSERT INTO api_keys (tenant_id, name, key_prefix, token_hash, scopes) \
         VALUES ($1, $2, $3, $4, $5) \
         RETURNING id, tenant_id, name, key_prefix, scopes, revoked_at, last_used_at, created_at",
    )
    .bind(tenant_id.as_i64())
    .bind(key.name)
    .bind(key.key_prefix)
    .bind(key.token_hash)
    .bind(key.scopes)
    .fetch_one(&mut *tx)
    .await
    .context("create API key")?;
    tx.commit().await.context("commit create API key")?;
    Ok(row)
}

pub async fn list_api_keys(pool: &PgPool, tenant_id: TenantId) -> anyhow::Result<Vec<ApiKeyRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let rows = sqlx::query_as::<_, ApiKeyRow>(
        "SELECT id, tenant_id, name, key_prefix, scopes, revoked_at, last_used_at, created_at \
         FROM api_keys WHERE tenant_id = $1 ORDER BY created_at DESC, id DESC",
    )
    .bind(tenant_id.as_i64())
    .fetch_all(&mut *tx)
    .await
    .context("list API keys")?;
    tx.commit().await.context("commit list API keys")?;
    Ok(rows)
}

pub async fn revoke_api_key(
    pool: &PgPool,
    tenant_id: TenantId,
    key_id: i64,
) -> anyhow::Result<bool> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let updated = sqlx::query(
        "UPDATE api_keys SET revoked_at = COALESCE(revoked_at, NOW()) \
         WHERE tenant_id = $1 AND id = $2",
    )
    .bind(tenant_id.as_i64())
    .bind(key_id)
    .execute(&mut *tx)
    .await
    .context("revoke API key")?;
    tx.commit().await.context("commit revoke API key")?;
    Ok(updated.rows_affected() == 1)
}

/// Resolves a bearer key before any tenant is known, through the `SECURITY DEFINER` helper. A revoked
/// key resolves to nothing, which the caller reports as `401`.
pub async fn resolve_api_key(
    pool: &PgPool,
    token_hash: &[u8],
) -> anyhow::Result<Option<ResolvedApiKey>> {
    let row = sqlx::query_as::<_, ResolvedApiKey>(
        "SELECT id, tenant_id, scopes FROM sc_resolve_api_key($1)",
    )
    .bind(token_hash)
    .fetch_optional(pool)
    .await
    .context("resolve API key")?;
    Ok(row)
}

/// Stamps `last_used_at`; a failure here must never fail the request.
pub async fn touch_api_key(pool: &PgPool, tenant_id: TenantId, key_id: i64) -> anyhow::Result<()> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    sqlx::query(
        "UPDATE api_keys SET last_used_at = NOW() WHERE tenant_id = $1 AND id = $2 \
         AND (last_used_at IS NULL OR last_used_at < NOW() - INTERVAL '5 minutes')",
    )
    .bind(tenant_id.as_i64())
    .bind(key_id)
    .execute(&mut *tx)
    .await
    .context("touch API key")?;
    tx.commit().await.context("commit touch API key")?;
    Ok(())
}

/// Every schedule that is due, read through the `SECURITY DEFINER` helper because the worker has no
/// tenant of its own.
pub async fn due_scheduled_reports(
    pool: &PgPool,
    limit: i64,
) -> anyhow::Result<Vec<DueScheduledReport>> {
    sqlx::query_as::<_, DueScheduledReport>(
        "SELECT id, tenant_id, saved_report_id, cadence, format, destination_kind, \
                destination_cfg, spec_json FROM sc_due_scheduled_reports($1)",
    )
    .bind(limit)
    .fetch_all(pool)
    .await
    .context("load due scheduled reports")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(year: i32, month: u32, day: u32) -> DateTime<Utc> {
        DateTime::<Utc>::from_naive_utc_and_offset(
            chrono::NaiveDate::from_ymd_opt(year, month, day)
                .and_then(|date| date.and_hms_opt(6, 30, 0))
                .expect("date"),
            Utc,
        )
    }

    #[test]
    fn a_daily_schedule_advances_by_exactly_one_day() {
        let next = advance_by(at(2026, 12, 8), "daily").expect("advance");
        assert_eq!(next, at(2026, 12, 9));
        assert_eq!(next.time(), at(2026, 12, 8).time());
    }

    #[test]
    fn a_weekly_schedule_advances_by_seven_days() {
        assert_eq!(
            advance_by(at(2026, 12, 8), "weekly").expect("advance"),
            at(2026, 12, 15)
        );
    }

    #[test]
    fn a_monthly_schedule_keeps_the_wall_clock_time_across_short_months() {
        assert_eq!(
            advance_by(at(2026, 1, 31), "monthly").expect("advance"),
            at(2026, 2, 28)
        );
        assert_eq!(
            advance_by(at(2026, 12, 31), "monthly").expect("advance"),
            at(2027, 1, 31)
        );
        assert_eq!(
            advance_by(at(2024, 2, 29), "monthly").expect("advance"),
            at(2024, 3, 29)
        );
    }

    #[test]
    fn an_unknown_cadence_is_refused() {
        assert!(advance_by(at(2026, 12, 8), "hourly").is_err());
        assert!(cadence_interval("fortnightly").is_err());
        assert_eq!(
            cadence_interval("daily").expect("interval"),
            chrono::Duration::days(1)
        );
    }

    #[test]
    fn scopes_are_allow_listed_not_pattern_matched() {
        let scopes = scopes_from(&[REPORTS_READ_SCOPE.to_string()]).expect("scopes");
        assert!(has_scope(&scopes, REPORTS_READ_SCOPE));
        assert!(!has_scope(&scopes, "reports:write"));
        assert!(!has_scope(&scopes, "*"));
        assert!(!has_scope(&Value::Null, REPORTS_READ_SCOPE));
        assert!(scopes_from(&[String::new()]).is_err());
    }
}
