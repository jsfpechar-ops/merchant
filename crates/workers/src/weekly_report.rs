//! Weekly merchant summary email (`04g`).
//!
//! The builder is pure: it turns one week of measured numbers into a `WeeklyShopSummary`, renders a
//! text and an HTML body with integer money and escaped merchant text, and hands the result to a
//! [`Mailer`]. Nothing here holds a Postgres transaction while the mailer is on the wire, and the
//! Resend key never leaves the HTTP client.

use anyhow::Context;
use async_trait::async_trait;
use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc};
use clickhouse::Client;
use sc_core::money::format_money_minor;
use sc_core::TenantId;
use sc_db::repos::shops::ShopRow;
use serde::Deserialize;
use sqlx::PgPool;
use std::time::Duration as StdDuration;
use tokio::sync::watch;

/// Days covered by one merchant summary.
pub const WEEKLY_REPORT_DAYS: i64 = 7;

/// Mailer used whenever `RESEND_API_KEY` is unset: a durable local outbox, never a network call.
pub const DEFAULT_MAIL_OUTBOX_DIR: &str = "./data/outbox/mail";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WeeklyShopSummary {
    pub tenant_id: TenantId,
    pub shop_id: i64,
    pub period_start: NaiveDate,
    pub period_end: NaiveDate,
    pub valid_viewables: i64,
    pub confirmed_clicks: i64,
    pub attributed_orders: i64,
    pub attributed_revenue_minor: i64,
    pub currency: String,
    pub out_of_stock_swaps: i64,
    pub broken_placements: Vec<i64>,
}

impl WeeklyShopSummary {
    /// Viewable-to-click rate in whole basis points, integer math only.
    pub fn ctr_bp(&self) -> i64 {
        if self.valid_viewables <= 0 {
            return 0;
        }
        self.confirmed_clicks.saturating_mul(10_000) / self.valid_viewables
    }

    pub fn revenue_display(&self) -> String {
        format_money_minor(self.attributed_revenue_minor, &self.currency)
    }
}

#[async_trait]
pub trait Mailer: Send + Sync {
    async fn send(
        &self,
        to: &str,
        subject: &str,
        text_body: &str,
        html_body: &str,
    ) -> anyhow::Result<()>;
}

/// Resend HTTP adapter. Timeouts are explicit so a slow provider never wedges the worker.
pub struct ResendMailer {
    client: reqwest::Client,
    api_key: String,
    from: String,
}

impl ResendMailer {
    pub const CONNECT_TIMEOUT: StdDuration = StdDuration::from_secs(3);
    pub const REQUEST_TIMEOUT: StdDuration = StdDuration::from_secs(5);
    pub const ENDPOINT: &'static str = "https://api.resend.com/emails";

    pub fn new(api_key: impl Into<String>, from: impl Into<String>) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .connect_timeout(Self::CONNECT_TIMEOUT)
            .timeout(Self::REQUEST_TIMEOUT)
            .build()
            .context("build the Resend HTTP client")?;
        Ok(Self {
            client,
            api_key: api_key.into(),
            from: from.into(),
        })
    }
}

#[async_trait]
impl Mailer for ResendMailer {
    async fn send(
        &self,
        to: &str,
        subject: &str,
        text_body: &str,
        html_body: &str,
    ) -> anyhow::Result<()> {
        let payload = serde_json::json!({
            "from": self.from,
            "to": [to],
            "subject": subject,
            "text": text_body,
            "html": html_body,
        });
        let response = self
            .client
            .post(Self::ENDPOINT)
            .bearer_auth(&self.api_key)
            .json(&payload)
            .send()
            .await
            .context("send the weekly summary through Resend")?;
        if !response.status().is_success() {
            anyhow::bail!(
                "Resend rejected the weekly summary with {}",
                response.status()
            );
        }
        Ok(())
    }
}

/// Development mailer: writes one `.eml` file per message and nothing else.
pub struct LocalDevMailer {
    dir: std::path::PathBuf,
}

impl LocalDevMailer {
    pub fn new(dir: impl Into<std::path::PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &std::path::Path {
        &self.dir
    }
}

#[async_trait]
impl Mailer for LocalDevMailer {
    async fn send(
        &self,
        to: &str,
        subject: &str,
        text_body: &str,
        html_body: &str,
    ) -> anyhow::Result<()> {
        tokio::fs::create_dir_all(&self.dir)
            .await
            .context("create the mail outbox directory")?;
        let stamp = Utc::now().format("%Y%m%dT%H%M%S%.3fZ");
        let safe_to: String = to
            .chars()
            .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '_' })
            .collect();
        let path = self.dir.join(format!("{stamp}-{safe_to}.eml"));
        let message = format!(
            "To: {to}\r\nSubject: {subject}\r\nContent-Type: multipart/alternative; boundary=sc\r\n\r\n\
             --sc\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{text_body}\r\n\
             --sc\r\nContent-Type: text/html; charset=utf-8\r\n\r\n{html_body}\r\n--sc--\r\n"
        );
        tokio::fs::write(&path, message)
            .await
            .context("write the development mail file")?;
        Ok(())
    }
}

/// Escapes merchant-controlled text so it can never become markup in the HTML body.
pub fn escape_html(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

/// The half-open seven-day window ending at the last complete local day.
pub fn weekly_period(now: DateTime<Utc>) -> (DateTime<Utc>, DateTime<Utc>, NaiveDate, NaiveDate) {
    let today = now.date_naive();
    let end = today - Duration::days(1);
    let start = end - Duration::days(WEEKLY_REPORT_DAYS - 1);
    let from = DateTime::<Utc>::from_naive_utc_and_offset(
        start.and_hms_opt(0, 0, 0).unwrap_or_default(),
        Utc,
    );
    let to = from + Duration::days(WEEKLY_REPORT_DAYS);
    (from, to, start, end)
}

pub fn shop_label(shop: &ShopRow) -> String {
    format!("{} ({})", shop.external_id, shop.platform)
}

fn placement_list(placements: &[i64]) -> String {
    if placements.is_empty() {
        return "none".to_string();
    }
    placements
        .iter()
        .map(|id| id.to_string())
        .collect::<Vec<String>>()
        .join(", ")
}

pub fn render_text(summary: &WeeklyShopSummary, label: &str) -> String {
    format!(
        "Weekly summary for {label}\n\
         Period: {} to {}\n\n\
         Viewable impressions: {}\n\
         Confirmed clicks: {} ({} bp of viewables)\n\
         Attributed orders: {}\n\
         Attributed revenue: {}\n\
         Out-of-stock swaps: {}\n\
         Placements needing attention: {}\n",
        summary.period_start,
        summary.period_end,
        summary.valid_viewables,
        summary.confirmed_clicks,
        summary.ctr_bp(),
        summary.attributed_orders,
        summary.revenue_display(),
        summary.out_of_stock_swaps,
        placement_list(&summary.broken_placements),
    )
}

pub fn render_html(summary: &WeeklyShopSummary, label: &str) -> String {
    format!(
        "<!doctype html><html lang=\"en\"><body>\
         <h1>Weekly summary for {label}</h1>\
         <p>Period: {start} to {end}</p>\
         <table cellpadding=\"6\"><tbody>\
         <tr><th align=\"left\">Viewable impressions</th><td>{viewables}</td></tr>\
         <tr><th align=\"left\">Confirmed clicks</th><td>{clicks} ({bp} bp of viewables)</td></tr>\
         <tr><th align=\"left\">Attributed orders</th><td>{orders}</td></tr>\
         <tr><th align=\"left\">Attributed revenue</th><td>{revenue}</td></tr>\
         <tr><th align=\"left\">Out-of-stock swaps</th><td>{swaps}</td></tr>\
         <tr><th align=\"left\">Placements needing attention</th><td>{broken}</td></tr>\
         </tbody></table></body></html>",
        label = escape_html(label),
        start = summary.period_start,
        end = summary.period_end,
        viewables = summary.valid_viewables,
        clicks = summary.confirmed_clicks,
        bp = summary.ctr_bp(),
        orders = summary.attributed_orders,
        revenue = escape_html(&summary.revenue_display()),
        swaps = summary.out_of_stock_swaps,
        broken = escape_html(&placement_list(&summary.broken_placements)),
    )
}

pub fn subject_for(summary: &WeeklyShopSummary, label: &str) -> String {
    format!(
        "Your week in ads: {} viewable impressions for {}",
        summary.valid_viewables, label
    )
}

#[derive(Debug, Clone, Deserialize, clickhouse::Row)]
pub struct WeeklyTotals {
    pub valid_viewables: u64,
    pub confirmed_clicks: u64,
    pub attributed_orders: u64,
    pub attributed_revenue_minor: i64,
    pub out_of_stock_swaps: u64,
}

#[derive(Debug, Clone, Copy, Deserialize, clickhouse::Row)]
struct WeeklyEventCounts {
    valid_viewables: u64,
    out_of_stock_swaps: u64,
}

#[derive(Debug, Clone, Copy, Deserialize, clickhouse::Row)]
struct WeeklyConfirmedClicks {
    confirmed_clicks: u64,
}

#[derive(Debug, Clone, Copy, Deserialize, clickhouse::Row)]
struct WeeklyAttribution {
    attributed_orders: u64,
    attributed_revenue_minor: i64,
}

/// Measured totals for one shop and one period. `tenant_id` is binding #1, always.
///
/// Each number comes from the table that owns it: viewables and out-of-stock swaps from
/// `events FINAL` on the server-clock `event_time` (never the browser-supplied clock, which a bot
/// can shift), confirmed clicks from the `confirmed_clicks` overlay, and orders plus revenue from
/// the `click_7d` attribution model with reversals excluded.
pub async fn weekly_totals(
    client: &Client,
    tenant_id: TenantId,
    shop_id: i64,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> anyhow::Result<WeeklyTotals> {
    let tenant = u64::try_from(tenant_id.as_i64()).context("tenant id must be positive")?;
    let shop = u64::try_from(shop_id).context("shop id must be positive")?;
    let from_text = from.format("%Y-%m-%d %H:%M:%S").to_string();
    let to_text = to.format("%Y-%m-%d %H:%M:%S").to_string();

    let counts = client
        .query(
            "SELECT \
               uniqExactIf(impression_id, event_type = 'viewable' AND traffic_class = 'valid') AS valid_viewables, \
               countIf(event_type = 'error' AND product_id != '') AS out_of_stock_swaps \
             FROM events FINAL \
             WHERE tenant_id = ? AND shop_id = ? \
               AND event_time >= toDateTime64(?, 3, 'UTC') \
               AND event_time < toDateTime64(?, 3, 'UTC')",
        )
        .bind(tenant)
        .bind(shop)
        .bind(from_text.as_str())
        .bind(to_text.as_str())
        .with_setting("max_execution_time", "10")
        .with_setting("max_rows_to_read", "10000000")
        .fetch_one::<WeeklyEventCounts>()
        .await
        .context("query ClickHouse for the weekly event counts")?;

    let clicks = client
        .query(
            "SELECT uniqExact(click_event_id) AS confirmed_clicks \
             FROM confirmed_clicks FINAL \
             WHERE tenant_id = ? AND shop_id = ? \
               AND click_time >= toDateTime64(?, 3, 'UTC') \
               AND click_time < toDateTime64(?, 3, 'UTC')",
        )
        .bind(tenant)
        .bind(shop)
        .bind(from_text.as_str())
        .bind(to_text.as_str())
        .with_setting("max_execution_time", "10")
        .with_setting("max_rows_to_read", "10000000")
        .fetch_one::<WeeklyConfirmedClicks>()
        .await
        .context("query ClickHouse for the weekly confirmed clicks")?;

    let attribution = client
        .query(
            "SELECT uniqExact(order_id) AS attributed_orders, \
               sum(revenue_minor) AS attributed_revenue_minor \
             FROM attributed_orders FINAL \
             WHERE tenant_id = ? AND shop_id = ? \
               AND model = 'click_7d' AND reversed = 0 \
               AND ordered_at >= toDateTime64(?, 3, 'UTC') \
               AND ordered_at < toDateTime64(?, 3, 'UTC')",
        )
        .bind(tenant)
        .bind(shop)
        .bind(from_text.as_str())
        .bind(to_text.as_str())
        .with_setting("max_execution_time", "10")
        .with_setting("max_rows_to_read", "10000000")
        .fetch_one::<WeeklyAttribution>()
        .await
        .context("query ClickHouse for the weekly attribution")?;

    Ok(WeeklyTotals {
        valid_viewables: counts.valid_viewables,
        confirmed_clicks: clicks.confirmed_clicks,
        attributed_orders: attribution.attributed_orders,
        attributed_revenue_minor: attribution.attributed_revenue_minor,
        out_of_stock_swaps: counts.out_of_stock_swaps,
    })
}

/// The tenant's owner/admin addresses. Read inside a tenant transaction, so RLS applies.
pub async fn recipients(pool: &PgPool, tenant_id: TenantId) -> anyhow::Result<Vec<String>> {
    let mut tx = sc_db::begin_tenant_tx(pool, tenant_id).await?;
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT DISTINCT u.email FROM memberships m \
         JOIN users u ON u.id = m.user_id \
         WHERE m.tenant_id = $1 AND m.role IN ('owner', 'admin') ORDER BY u.email",
    )
    .bind(tenant_id.as_i64())
    .fetch_all(&mut *tx)
    .await
    .context("load weekly summary recipients")?;
    tx.commit().await.context("commit recipient read")?;
    Ok(rows.into_iter().map(|row| row.0).collect())
}

/// Builds one shop's summary from measured totals plus the slot-health findings.
pub fn build_summary(
    shop: &ShopRow,
    from: NaiveDate,
    to: NaiveDate,
    totals: &WeeklyTotals,
    broken_placements: Vec<i64>,
) -> WeeklyShopSummary {
    WeeklyShopSummary {
        tenant_id: TenantId(shop.tenant_id),
        shop_id: shop.id,
        period_start: from,
        period_end: to,
        valid_viewables: i64::try_from(totals.valid_viewables).unwrap_or(i64::MAX),
        confirmed_clicks: i64::try_from(totals.confirmed_clicks).unwrap_or(i64::MAX),
        attributed_orders: i64::try_from(totals.attributed_orders).unwrap_or(i64::MAX),
        attributed_revenue_minor: totals.attributed_revenue_minor,
        currency: shop.currency.clone(),
        out_of_stock_swaps: i64::try_from(totals.out_of_stock_swaps).unwrap_or(i64::MAX),
        broken_placements,
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WeeklyReportTick {
    pub shops: usize,
    pub sent: usize,
    pub skipped: usize,
}

/// `audit_log.action` of the marker that makes a period's summary idempotent.
pub const WEEKLY_REPORT_AUDIT_ACTION: &str = "weekly_report.sent";

/// Detail stamped on the audit marker; `detail->>'period_end'` is the idempotency key.
pub fn weekly_report_audit_detail(period_end: NaiveDate) -> serde_json::Value {
    serde_json::json!({
        "period_end": period_end.to_string(),
        "period_days": WEEKLY_REPORT_DAYS,
    })
}

/// Remembers which `(shop, period_end)` summaries this process already sent.
///
/// The durable half of the guarantee is the `audit_log` marker; this guard closes the window in
/// which a second tick fires before the first marker is visible to it.
#[derive(Debug, Default)]
pub struct WeeklySendGuard {
    sent: std::collections::BTreeSet<(i64, NaiveDate)>,
}

impl WeeklySendGuard {
    pub fn should_send(&mut self, shop_id: i64, period_end: NaiveDate) -> bool {
        !self.sent.contains(&(shop_id, period_end))
    }

    pub fn mark_sent(&mut self, shop_id: i64, period_end: NaiveDate) {
        self.sent.insert((shop_id, period_end));
    }
}

/// Whether an earlier run already recorded this shop's summary for `period_end`.
async fn weekly_report_already_sent(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    period_end: NaiveDate,
) -> anyhow::Result<bool> {
    let mut tx = sc_db::begin_tenant_tx(pool, tenant_id).await?;
    let found: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM audit_log \
         WHERE tenant_id = $1 AND shop_id = $2 AND action = $3 \
           AND detail->>'period_end' = $4 LIMIT 1",
    )
    .bind(tenant_id.as_i64())
    .bind(shop_id)
    .bind(WEEKLY_REPORT_AUDIT_ACTION)
    .bind(period_end.to_string())
    .fetch_optional(&mut *tx)
    .await
    .context("read the weekly summary audit marker")?;
    tx.commit().await.context("commit the weekly marker read")?;
    Ok(found.is_some())
}

/// Records the marker that stops a restart from emailing the same week twice.
async fn record_weekly_report_sent(
    pool: &PgPool,
    tenant_id: TenantId,
    shop_id: i64,
    period_end: NaiveDate,
) -> anyhow::Result<()> {
    let mut tx = sc_db::begin_tenant_tx(pool, tenant_id).await?;
    sc_db::repos::audit::record_audit_event(
        &mut tx,
        tenant_id,
        Some(shop_id),
        "sc-workers",
        WEEKLY_REPORT_AUDIT_ACTION,
        &weekly_report_audit_detail(period_end),
    )
    .await?;
    tx.commit().await.context("commit the weekly marker")?;
    Ok(())
}

/// Sends the weekly summary to every shop, once per period. Broken placements come from the latest
/// slot-health run, so the email agrees with the dashboard.
pub async fn weekly_report_tick(
    pool: &PgPool,
    client: &Client,
    mailer: &dyn Mailer,
    health: &crate::slot_health::SlotHealthSnapshot,
    guard: &mut WeeklySendGuard,
    now: DateTime<Utc>,
) -> anyhow::Result<WeeklyReportTick> {
    let (from, to, period_start, period_end) = weekly_period(now);
    let shops = crate::slot_health::active_shops(pool).await?;
    let mut tick = WeeklyReportTick::default();

    for shop in shops {
        tick.shops += 1;
        let tenant_id = TenantId(shop.tenant_id);
        if !guard.should_send(shop.id, period_end) {
            tick.skipped += 1;
            continue;
        }
        match weekly_report_already_sent(pool, tenant_id, shop.id, period_end).await {
            Ok(true) => {
                guard.mark_sent(shop.id, period_end);
                tick.skipped += 1;
                continue;
            }
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(shop_id = shop.id, %error, "weekly summary marker read failed");
                tick.skipped += 1;
                continue;
            }
        }
        let totals = match weekly_totals(client, tenant_id, shop.id, from, to).await {
            Ok(totals) => totals,
            Err(error) => {
                tracing::warn!(shop_id = shop.id, %error, "weekly summary query failed");
                tick.skipped += 1;
                continue;
            }
        };
        let summary = build_summary(
            &shop,
            period_start,
            period_end,
            &totals,
            health.broken_placement_ids(shop.id),
        );
        let label = shop_label(&shop);
        let addresses = match recipients(pool, tenant_id).await {
            Ok(addresses) => addresses,
            Err(error) => {
                tracing::warn!(shop_id = shop.id, %error, "weekly summary recipients failed");
                tick.skipped += 1;
                continue;
            }
        };
        if addresses.is_empty() {
            tick.skipped += 1;
            continue;
        }

        let subject = subject_for(&summary, &label);
        let text = render_text(&summary, &label);
        let html = render_html(&summary, &label);
        let mut delivered = 0_usize;
        for address in addresses {
            match mailer.send(&address, &subject, &text, &html).await {
                Ok(()) => {
                    delivered += 1;
                    tick.sent += 1;
                }
                Err(error) => {
                    tracing::warn!(shop_id = shop.id, %error, "weekly summary delivery failed");
                    tick.skipped += 1;
                }
            }
        }
        if delivered > 0 {
            record_weekly_report_sent(pool, tenant_id, shop.id, period_end).await?;
            guard.mark_sent(shop.id, period_end);
        }
    }
    Ok(tick)
}

pub async fn run_weekly_report_loop(
    pool: PgPool,
    client: Client,
    mailer: std::sync::Arc<dyn Mailer>,
    health: std::sync::Arc<tokio::sync::RwLock<crate::slot_health::SlotHealthSnapshot>>,
    interval: StdDuration,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // `interval` fires immediately: consume that startup tick so a restarted worker does not email
    // every merchant the moment it boots.
    ticker.tick().await;
    let mut guard = WeeklySendGuard::default();
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                let broken = health.read().await;
                match weekly_report_tick(
                    &pool,
                    &client,
                    mailer.as_ref(),
                    &broken,
                    &mut guard,
                    Utc::now(),
                )
                .await
                {
                    Ok(tick) => tracing::info!(
                        shops = tick.shops,
                        sent = tick.sent,
                        skipped = tick.skipped,
                        week = Utc::now().iso_week().week(),
                        "weekly merchant summary run complete"
                    ),
                    Err(error) => tracing::warn!(%error, "weekly merchant summary run failed"),
                }
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary() -> WeeklyShopSummary {
        WeeklyShopSummary {
            tenant_id: TenantId(7),
            shop_id: 42,
            period_start: NaiveDate::from_ymd_opt(2025, 5, 1).expect("date"),
            period_end: NaiveDate::from_ymd_opt(2025, 5, 7).expect("date"),
            valid_viewables: 10_000,
            confirmed_clicks: 250,
            attributed_orders: 12,
            attributed_revenue_minor: 123_450,
            currency: "CZK".to_string(),
            out_of_stock_swaps: 3,
            broken_placements: vec![9],
        }
    }

    fn shop() -> ShopRow {
        ShopRow {
            id: 42,
            tenant_id: 7,
            platform: "shoptet".to_string(),
            external_id: "<Shop & Co>".to_string(),
            time_zone: "Europe/Prague".to_string(),
            currency: "CZK".to_string(),
            kill_switch: false,
        }
    }

    #[test]
    fn money_is_formatted_from_integer_minor_units() {
        let rendered = render_text(&summary(), &shop_label(&shop()));
        assert!(rendered.contains("1234,50 CZK"), "{rendered}");
        assert!(rendered.contains("Placements needing attention: 9"));
    }

    #[test]
    fn merchant_text_is_escaped_in_the_html_body() {
        let html = render_html(&summary(), &shop_label(&shop()));
        assert!(html.contains("&lt;Shop &amp; Co&gt;"), "{html}");
        assert!(!html.contains("<Shop & Co>"));
    }

    #[test]
    fn the_click_through_rate_is_integer_basis_points() {
        assert_eq!(summary().ctr_bp(), 250);
        let mut empty = summary();
        empty.valid_viewables = 0;
        assert_eq!(empty.ctr_bp(), 0);
        empty.valid_viewables = 3;
        empty.confirmed_clicks = 1;
        assert_eq!(empty.ctr_bp(), 3_333);
    }

    #[test]
    fn the_period_is_the_last_seven_complete_days() {
        let now = DateTime::<Utc>::from_naive_utc_and_offset(
            NaiveDate::from_ymd_opt(2025, 5, 8)
                .and_then(|date| date.and_hms_opt(9, 30, 0))
                .expect("date"),
            Utc,
        );
        let (from, to, start, end) = weekly_period(now);
        assert_eq!(start, NaiveDate::from_ymd_opt(2025, 5, 1).expect("date"));
        assert_eq!(end, NaiveDate::from_ymd_opt(2025, 5, 7).expect("date"));
        assert_eq!((to - from).num_days(), WEEKLY_REPORT_DAYS);
    }

    #[tokio::test]
    async fn the_development_mailer_writes_a_file_and_never_uses_the_network() {
        let dir = std::env::temp_dir().join(format!("sc-mail-{}", uuid::Uuid::new_v4()));
        let mailer = LocalDevMailer::new(dir.clone());
        mailer
            .send(
                "owner@example.eu",
                &subject_for(&summary(), "shop"),
                &render_text(&summary(), "shop"),
                &render_html(&summary(), "shop"),
            )
            .await
            .expect("dev mailer");
        let entries = std::fs::read_dir(&dir).expect("outbox").count();
        assert_eq!(entries, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_resend_client_keeps_its_documented_timeouts() {
        assert_eq!(ResendMailer::CONNECT_TIMEOUT, StdDuration::from_secs(3));
        assert_eq!(ResendMailer::REQUEST_TIMEOUT, StdDuration::from_secs(5));
        assert_eq!(ResendMailer::ENDPOINT, "https://api.resend.com/emails");
        assert!(ResendMailer::new("re_test", "ads@example.eu").is_ok());
    }

    #[test]
    fn a_second_run_of_the_same_period_sends_no_duplicate_email() {
        let period_end = NaiveDate::from_ymd_opt(2025, 5, 7).expect("date");
        let mut guard = WeeklySendGuard::default();
        assert!(guard.should_send(42, period_end));
        guard.mark_sent(42, period_end);
        assert!(
            !guard.should_send(42, period_end),
            "two ticks of the same period send one email"
        );
        assert!(
            guard.should_send(43, period_end),
            "another shop is another email"
        );
        assert!(
            guard.should_send(42, period_end + Duration::days(7)),
            "the next week is a new period"
        );
    }

    #[test]
    fn the_audit_marker_carries_the_period_end() {
        let period_end = NaiveDate::from_ymd_opt(2025, 5, 7).expect("date");
        let detail = weekly_report_audit_detail(period_end);
        assert_eq!(WEEKLY_REPORT_AUDIT_ACTION, "weekly_report.sent");
        assert_eq!(
            detail.get("period_end").and_then(|value| value.as_str()),
            Some("2025-05-07"),
            "detail->>'period_end' is the idempotency key"
        );
    }
}
