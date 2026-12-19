use anyhow::Context;
use chrono::{DateTime, Utc};
use sc_core::TenantId;
use sqlx::PgPool;

pub const PROVIDERS: [&str; 3] = ["stripe", "shoptet", "shopify"];
pub const STATUSES: [&str; 4] = ["trialing", "active", "past_due", "canceled"];

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct MerchantSubscriptionRow {
    pub id: i64,
    pub tenant_id: i64,
    pub provider: String,
    pub external_customer_id: Option<String>,
    pub external_subscription_id: Option<String>,
    pub plan_code: String,
    pub status: String,
    pub current_period_end: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct MerchantSubscriptionInput {
    pub provider: String,
    pub external_customer_id: Option<String>,
    pub external_subscription_id: Option<String>,
    pub plan_code: String,
    pub status: String,
    pub current_period_end: Option<DateTime<Utc>>,
}

impl MerchantSubscriptionInput {
    pub fn new(
        provider: impl Into<String>,
        plan_code: impl Into<String>,
        status: impl Into<String>,
    ) -> Self {
        Self {
            provider: provider.into(),
            external_customer_id: None,
            external_subscription_id: None,
            plan_code: plan_code.into(),
            status: status.into(),
            current_period_end: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct StripeEventReceipt {
    pub event_id: String,
    pub event_type: String,
    pub event_created: DateTime<Utc>,
}

#[derive(Debug)]
pub enum StripeEventApplyOutcome {
    Applied(MerchantSubscriptionRow),
    Duplicate,
    Stale,
}

#[derive(Debug, sqlx::FromRow)]
struct StripeSubscriptionState {
    id: i64,
    external_customer_id: Option<String>,
    external_subscription_id: Option<String>,
    status: String,
    stripe_last_event_id: Option<String>,
    stripe_last_event_created: Option<DateTime<Utc>>,
}

#[derive(Debug, sqlx::FromRow)]
struct StripeEventRecord {
    tenant_id: i64,
    event_type: String,
    event_created: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StripeEventDecision {
    Apply,
    Stale,
}

pub type SubscriptionRow = MerchantSubscriptionRow;
pub type SubscriptionInput = MerchantSubscriptionInput;

fn normalized(input: &MerchantSubscriptionInput) -> anyhow::Result<MerchantSubscriptionInput> {
    let provider = input.provider.trim().to_ascii_lowercase();
    if !PROVIDERS.contains(&provider.as_str()) {
        anyhow::bail!("unsupported subscription provider {provider}");
    }
    let status = input.status.trim().to_ascii_lowercase();
    if !STATUSES.contains(&status.as_str()) {
        anyhow::bail!("unsupported subscription status {status}");
    }
    let plan_code = input.plan_code.trim();
    if plan_code.is_empty() {
        anyhow::bail!("subscription plan_code is required");
    }
    let external_customer_id = input
        .external_customer_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let external_subscription_id = input
        .external_subscription_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    Ok(MerchantSubscriptionInput {
        provider,
        external_customer_id,
        external_subscription_id,
        plan_code: plan_code.to_string(),
        status,
        current_period_end: input.current_period_end,
    })
}

fn normalized_provider(provider: &str) -> anyhow::Result<String> {
    let provider = provider.trim().to_ascii_lowercase();
    if !PROVIDERS.contains(&provider.as_str()) {
        anyhow::bail!("unsupported subscription provider {provider}");
    }
    Ok(provider)
}

fn normalized_receipt(receipt: &StripeEventReceipt) -> anyhow::Result<StripeEventReceipt> {
    let event_id = receipt.event_id.trim();
    if event_id.is_empty() {
        anyhow::bail!("Stripe event_id is required");
    }
    let event_type = receipt.event_type.trim();
    if event_type.is_empty() {
        anyhow::bail!("Stripe event type is required");
    }
    Ok(StripeEventReceipt {
        event_id: event_id.to_string(),
        event_type: event_type.to_string(),
        event_created: receipt.event_created,
    })
}

fn event_is_stale(receipt: &StripeEventReceipt, current: &StripeSubscriptionState) -> bool {
    let (Some(last_event_id), Some(last_event_created)) = (
        current.stripe_last_event_id.as_deref(),
        current.stripe_last_event_created,
    ) else {
        return false;
    };
    match last_event_created.cmp(&receipt.event_created) {
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Equal => last_event_id >= receipt.event_id.as_str(),
    }
}

fn reconciliation_decision(
    receipt: &StripeEventReceipt,
    input: &MerchantSubscriptionInput,
    current: Option<&StripeSubscriptionState>,
) -> StripeEventDecision {
    let Some(current) = current else {
        return StripeEventDecision::Apply;
    };
    if event_is_stale(receipt, current) {
        return StripeEventDecision::Stale;
    }
    if current.external_customer_id.is_some()
        && input.external_customer_id.is_some()
        && current.external_customer_id != input.external_customer_id
    {
        return StripeEventDecision::Stale;
    }
    let replaces_subscription = current.external_subscription_id.is_some()
        && input.external_subscription_id.is_some()
        && current.external_subscription_id != input.external_subscription_id;
    if replaces_subscription
        && (receipt.event_type != "checkout.session.completed" || current.status != "canceled")
    {
        return StripeEventDecision::Stale;
    }
    if current.status == "canceled" && input.status != "canceled" && !replaces_subscription {
        return StripeEventDecision::Stale;
    }
    StripeEventDecision::Apply
}

pub async fn upsert_subscription(
    pool: &PgPool,
    tenant_id: TenantId,
    input: &MerchantSubscriptionInput,
) -> anyhow::Result<MerchantSubscriptionRow> {
    let input = normalized(input)?;
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let row = sqlx::query_as::<_, MerchantSubscriptionRow>(
        "INSERT INTO merchant_subscriptions \
         (tenant_id, provider, external_customer_id, external_subscription_id, plan_code, status, current_period_end, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, NOW()) \
         ON CONFLICT (tenant_id, provider) DO UPDATE SET \
             external_customer_id = COALESCE(EXCLUDED.external_customer_id, merchant_subscriptions.external_customer_id), \
             external_subscription_id = COALESCE(EXCLUDED.external_subscription_id, merchant_subscriptions.external_subscription_id), \
             plan_code = EXCLUDED.plan_code, \
             status = EXCLUDED.status, \
             current_period_end = COALESCE(EXCLUDED.current_period_end, merchant_subscriptions.current_period_end), \
             updated_at = NOW() \
         RETURNING id, tenant_id, provider, external_customer_id, external_subscription_id, plan_code, status, current_period_end, updated_at",
    )
    .bind(tenant_id.as_i64())
    .bind(&input.provider)
    .bind(&input.external_customer_id)
    .bind(&input.external_subscription_id)
    .bind(&input.plan_code)
    .bind(&input.status)
    .bind(input.current_period_end)
    .fetch_one(&mut *tx)
    .await
    .context("upsert merchant subscription")?;
    tx.commit()
        .await
        .context("commit merchant subscription upsert")?;
    Ok(row)
}

pub async fn apply_stripe_event(
    pool: &PgPool,
    tenant_id: TenantId,
    receipt: &StripeEventReceipt,
    input: &MerchantSubscriptionInput,
) -> anyhow::Result<StripeEventApplyOutcome> {
    let receipt = normalized_receipt(receipt)?;
    let input = normalized(input)?;
    if input.provider != "stripe" {
        anyhow::bail!("Stripe event receipts require the stripe provider");
    }
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let locked_org = sqlx::query_scalar::<_, i64>("SELECT id FROM orgs WHERE id = $1 FOR UPDATE")
        .bind(tenant_id.as_i64())
        .fetch_optional(&mut *tx)
        .await
        .context("lock tenant for Stripe event ordering")?;
    if locked_org.is_none() {
        anyhow::bail!("tenant {} does not exist", tenant_id.as_i64());
    }
    let current = sqlx::query_as::<_, StripeSubscriptionState>(
        "SELECT id, external_customer_id, external_subscription_id, status, \
         stripe_last_event_id, stripe_last_event_created \
         FROM merchant_subscriptions \
         WHERE tenant_id = $1 AND provider = 'stripe' FOR UPDATE",
    )
    .bind(tenant_id.as_i64())
    .fetch_optional(&mut *tx)
    .await
    .context("lock Stripe subscription for event reconciliation")?;
    let decision = reconciliation_decision(&receipt, &input, current.as_ref());
    let reconciled_status = match decision {
        StripeEventDecision::Apply => input.status.as_str(),
        StripeEventDecision::Stale => current
            .as_ref()
            .map(|row| row.status.as_str())
            .unwrap_or(input.status.as_str()),
    };
    let inserted = sqlx::query_scalar::<_, String>(
        "INSERT INTO stripe_webhook_events \
         (event_id, tenant_id, event_type, event_created, applied, reconciled_status) \
         VALUES ($1, $2, $3, $4, $5, $6) \
         ON CONFLICT (event_id) DO NOTHING RETURNING event_id",
    )
    .bind(&receipt.event_id)
    .bind(tenant_id.as_i64())
    .bind(&receipt.event_type)
    .bind(receipt.event_created)
    .bind(decision == StripeEventDecision::Apply)
    .bind(reconciled_status)
    .fetch_optional(&mut *tx)
    .await
    .context("record Stripe webhook event")?;
    if inserted.is_none() {
        let existing = sqlx::query_as::<_, StripeEventRecord>(
            "SELECT tenant_id, event_type, event_created \
             FROM stripe_webhook_events WHERE event_id = $1",
        )
        .bind(&receipt.event_id)
        .fetch_optional(&mut *tx)
        .await
        .context("read duplicate Stripe webhook event")?;
        if let Some(existing) = existing {
            if existing.tenant_id == tenant_id.as_i64()
                && existing.event_type == receipt.event_type
                && existing.event_created == receipt.event_created
            {
                tx.commit()
                    .await
                    .context("commit duplicate Stripe webhook event")?;
                return Ok(StripeEventApplyOutcome::Duplicate);
            }
        }
        anyhow::bail!("Stripe event_id is already bound to a different delivery");
    }
    if decision == StripeEventDecision::Stale {
        tx.commit()
            .await
            .context("commit stale Stripe webhook event")?;
        return Ok(StripeEventApplyOutcome::Stale);
    }
    let row = match current {
        Some(current) => {
            sqlx::query_as::<_, MerchantSubscriptionRow>(
                "UPDATE merchant_subscriptions SET \
                 external_customer_id = COALESCE($3, external_customer_id), \
                 external_subscription_id = COALESCE($4, external_subscription_id), \
                 plan_code = $5, status = $6, \
                 current_period_end = COALESCE($7, current_period_end), \
                 stripe_last_event_id = $8, stripe_last_event_created = $9, updated_at = NOW() \
                 WHERE tenant_id = $1 AND id = $2 AND provider = 'stripe' \
                 AND (stripe_last_event_created IS NULL \
                      OR stripe_last_event_created < $9 \
                      OR (stripe_last_event_created = $9 \
                          AND stripe_last_event_id COLLATE \"C\" < $8)) \
                 RETURNING id, tenant_id, provider, external_customer_id, external_subscription_id, \
                 plan_code, status, current_period_end, updated_at",
            )
            .bind(tenant_id.as_i64())
            .bind(current.id)
            .bind(&input.external_customer_id)
            .bind(&input.external_subscription_id)
            .bind(&input.plan_code)
            .bind(&input.status)
            .bind(input.current_period_end)
            .bind(&receipt.event_id)
            .bind(receipt.event_created)
            .fetch_one(&mut *tx)
            .await
            .context("apply ordered Stripe subscription update")?
        }
        None => {
            sqlx::query_as::<_, MerchantSubscriptionRow>(
                "INSERT INTO merchant_subscriptions \
                 (tenant_id, provider, external_customer_id, external_subscription_id, plan_code, \
                 status, current_period_end, updated_at, stripe_last_event_id, stripe_last_event_created) \
                 VALUES ($1, 'stripe', $2, $3, $4, $5, $6, NOW(), $7, $8) \
                 RETURNING id, tenant_id, provider, external_customer_id, external_subscription_id, \
                 plan_code, status, current_period_end, updated_at",
            )
            .bind(tenant_id.as_i64())
            .bind(&input.external_customer_id)
            .bind(&input.external_subscription_id)
            .bind(&input.plan_code)
            .bind(&input.status)
            .bind(input.current_period_end)
            .bind(&receipt.event_id)
            .bind(receipt.event_created)
            .fetch_one(&mut *tx)
            .await
            .context("insert reconciled Stripe subscription")?
        }
    };
    tx.commit()
        .await
        .context("commit Stripe webhook event and subscription")?;
    Ok(StripeEventApplyOutcome::Applied(row))
}

pub async fn get_subscription(
    pool: &PgPool,
    tenant_id: TenantId,
    provider: &str,
) -> anyhow::Result<Option<MerchantSubscriptionRow>> {
    let provider = normalized_provider(provider)?;
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let row = sqlx::query_as::<_, MerchantSubscriptionRow>(
        "SELECT id, tenant_id, provider, external_customer_id, external_subscription_id, plan_code, status, current_period_end, updated_at \
         FROM merchant_subscriptions WHERE tenant_id = $1 AND provider = $2",
    )
    .bind(tenant_id.as_i64())
    .bind(provider)
    .fetch_optional(&mut *tx)
    .await
    .context("get merchant subscription")?;
    tx.commit()
        .await
        .context("commit merchant subscription read")?;
    Ok(row)
}

pub async fn list_subscriptions(
    pool: &PgPool,
    tenant_id: TenantId,
) -> anyhow::Result<Vec<MerchantSubscriptionRow>> {
    let mut tx = crate::begin_tenant_tx(pool, tenant_id).await?;
    let rows = sqlx::query_as::<_, MerchantSubscriptionRow>(
        "SELECT id, tenant_id, provider, external_customer_id, external_subscription_id, plan_code, status, current_period_end, updated_at \
         FROM merchant_subscriptions WHERE tenant_id = $1 ORDER BY provider",
    )
    .bind(tenant_id.as_i64())
    .fetch_all(&mut *tx)
    .await
    .context("list merchant subscriptions")?;
    tx.commit()
        .await
        .context("commit merchant subscription list")?;
    Ok(rows)
}

pub async fn lookup_by_external_ids(
    pool: &PgPool,
    external_customer_id: Option<&str>,
    external_subscription_id: Option<&str>,
) -> anyhow::Result<Option<MerchantSubscriptionRow>> {
    let customer = external_customer_id
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let subscription = external_subscription_id
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if customer.is_none() && subscription.is_none() {
        return Ok(None);
    }
    let rows = sqlx::query_as::<_, MerchantSubscriptionRow>(
        "SELECT id, tenant_id, provider, external_customer_id, external_subscription_id, plan_code, status, current_period_end, updated_at \
         FROM sc_resolve_stripe_subscription($1, $2)",
    )
    .bind(customer)
    .bind(subscription)
    .fetch_all(pool)
    .await
    .context("resolve Stripe subscription by external ids")?;
    match rows.len() {
        0 => Ok(None),
        1 => Ok(rows.into_iter().next()),
        _ => anyhow::bail!("ambiguous Stripe subscription external ids"),
    }
}

pub async fn upsert_merchant_subscription(
    pool: &PgPool,
    tenant_id: TenantId,
    input: &MerchantSubscriptionInput,
) -> anyhow::Result<MerchantSubscriptionRow> {
    upsert_subscription(pool, tenant_id, input).await
}

pub async fn get_merchant_subscription(
    pool: &PgPool,
    tenant_id: TenantId,
    provider: &str,
) -> anyhow::Result<Option<MerchantSubscriptionRow>> {
    get_subscription(pool, tenant_id, provider).await
}

pub async fn resolve_stripe_subscription(
    pool: &PgPool,
    external_customer_id: Option<&str>,
    external_subscription_id: Option<&str>,
) -> anyhow::Result<Option<MerchantSubscriptionRow>> {
    lookup_by_external_ids(pool, external_customer_id, external_subscription_id).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receipt(event_id: &str, created: i64, event_type: &str) -> StripeEventReceipt {
        StripeEventReceipt {
            event_id: event_id.to_string(),
            event_type: event_type.to_string(),
            event_created: DateTime::from_timestamp(created, 0).expect("valid event time"),
        }
    }

    fn input(status: &str, subscription_id: &str) -> MerchantSubscriptionInput {
        MerchantSubscriptionInput {
            provider: "stripe".to_string(),
            external_customer_id: Some("cus_123".to_string()),
            external_subscription_id: Some(subscription_id.to_string()),
            plan_code: "pro".to_string(),
            status: status.to_string(),
            current_period_end: None,
        }
    }

    fn current(status: &str, event_id: &str, created: i64) -> StripeSubscriptionState {
        StripeSubscriptionState {
            id: 1,
            external_customer_id: Some("cus_123".to_string()),
            external_subscription_id: Some("sub_123".to_string()),
            status: status.to_string(),
            stripe_last_event_id: Some(event_id.to_string()),
            stripe_last_event_created: DateTime::from_timestamp(created, 0),
        }
    }

    #[test]
    fn stale_or_conflicting_events_cannot_replace_reconciled_state() {
        let canceled = current("canceled", "evt_new", 200);
        assert_eq!(
            reconciliation_decision(
                &receipt("evt_old", 100, "customer.subscription.updated"),
                &input("active", "sub_123"),
                Some(&canceled),
            ),
            StripeEventDecision::Stale
        );
        assert_eq!(
            reconciliation_decision(
                &receipt("evt_newer", 300, "customer.subscription.updated"),
                &input("active", "sub_123"),
                Some(&canceled),
            ),
            StripeEventDecision::Stale
        );
        assert_eq!(
            reconciliation_decision(
                &receipt("evt_checkout", 300, "checkout.session.completed"),
                &input("active", "sub_replacement"),
                Some(&canceled),
            ),
            StripeEventDecision::Apply
        );
        let mut wrong_customer = input("active", "sub_replacement");
        wrong_customer.external_customer_id = Some("cus_other".to_string());
        assert_eq!(
            reconciliation_decision(
                &receipt("evt_checkout", 300, "checkout.session.completed"),
                &wrong_customer,
                Some(&canceled),
            ),
            StripeEventDecision::Stale
        );
    }

    #[tokio::test]
    #[ignore = "requires live Postgres with DATABASE_URL set"]
    async fn stripe_event_receipts_deduplicate_and_preserve_newer_state() -> anyhow::Result<()> {
        let pool = crate::connect(&std::env::var("DATABASE_URL")?, 4).await?;
        crate::run_migrations(&pool).await?;
        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let tenant_id = sqlx::query_scalar::<_, i64>(
            "INSERT INTO orgs (name, slug) VALUES ($1, $2) RETURNING id",
        )
        .bind(format!("Stripe receipts {suffix}"))
        .bind(format!("stripe-receipts-{suffix}"))
        .fetch_one(&pool)
        .await?;
        let tenant = TenantId(tenant_id);
        let subscription_id = format!("sub_{suffix}");
        let canceled = receipt(
            &format!("evt_canceled_{suffix}"),
            200,
            "customer.subscription.deleted",
        );
        let applied = apply_stripe_event(
            &pool,
            tenant,
            &canceled,
            &input("canceled", &subscription_id),
        )
        .await?;
        assert!(matches!(applied, StripeEventApplyOutcome::Applied(_)));
        let duplicate = apply_stripe_event(
            &pool,
            tenant,
            &canceled,
            &input("canceled", &subscription_id),
        )
        .await?;
        assert!(matches!(duplicate, StripeEventApplyOutcome::Duplicate));
        let stale = apply_stripe_event(
            &pool,
            tenant,
            &receipt(
                &format!("evt_older_{suffix}"),
                100,
                "customer.subscription.updated",
            ),
            &input("active", &subscription_id),
        )
        .await?;
        assert!(matches!(stale, StripeEventApplyOutcome::Stale));
        let stored = get_subscription(&pool, tenant, "stripe")
            .await?
            .expect("stored subscription");
        assert_eq!(stored.status, "canceled");
        let last_event_id = sqlx::query_scalar::<_, Option<String>>(
            "SELECT stripe_last_event_id FROM merchant_subscriptions WHERE tenant_id = $1",
        )
        .bind(tenant_id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(last_event_id.as_deref(), Some(canceled.event_id.as_str()));
        let event_count = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM stripe_webhook_events WHERE tenant_id = $1",
        )
        .bind(tenant_id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(event_count, 2);
        let applied_count = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM stripe_webhook_events WHERE tenant_id = $1 AND applied",
        )
        .bind(tenant_id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(applied_count, 1);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires live Postgres with DATABASE_URL set"]
    async fn concurrent_first_stripe_events_converge_to_the_newer_state() -> anyhow::Result<()> {
        let pool = crate::connect(&std::env::var("DATABASE_URL")?, 4).await?;
        crate::run_migrations(&pool).await?;
        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let tenant_id = sqlx::query_scalar::<_, i64>(
            "INSERT INTO orgs (name, slug) VALUES ($1, $2) RETURNING id",
        )
        .bind(format!("Stripe concurrent {suffix}"))
        .bind(format!("stripe-concurrent-{suffix}"))
        .fetch_one(&pool)
        .await?;
        let tenant = TenantId(tenant_id);
        let subscription_id = format!("sub_{suffix}");
        let older = receipt(
            &format!("evt_older_{suffix}"),
            100,
            "customer.subscription.updated",
        );
        let newer = receipt(
            &format!("evt_newer_{suffix}"),
            200,
            "customer.subscription.updated",
        );
        let older_input = input("past_due", &subscription_id);
        let newer_input = input("active", &subscription_id);
        let (older_result, newer_result) = tokio::join!(
            apply_stripe_event(&pool, tenant, &older, &older_input),
            apply_stripe_event(&pool, tenant, &newer, &newer_input)
        );
        older_result?;
        newer_result?;
        let stored = get_subscription(&pool, tenant, "stripe")
            .await?
            .expect("stored subscription");
        assert_eq!(stored.status, "active");
        let last_event_id = sqlx::query_scalar::<_, Option<String>>(
            "SELECT stripe_last_event_id FROM merchant_subscriptions WHERE tenant_id = $1",
        )
        .bind(tenant_id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(last_event_id.as_deref(), Some(newer.event_id.as_str()));
        Ok(())
    }
}
