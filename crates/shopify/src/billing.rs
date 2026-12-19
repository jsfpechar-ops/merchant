//! Shopify GraphQL Billing API helpers: `appSubscriptionCreate` and `appSubscriptionCancel`.
//!
//! Prices are integer minor units end to end. The GraphQL `MoneyInput.amount` field wants a decimal
//! *string*, so it is rendered with integer arithmetic ([`amount_decimal`]) and never through a
//! float; a negative or overflowing price is a hard error rather than a silently rounded
//! subscription. Nothing here calls the REST Billing API, which Shopify has retired for new apps.

use anyhow::Context;
use sc_core::money::currency_decimals;
use serde_json::{json, Value};

use crate::client::ShopifyClient;

pub const CREATE_SUBSCRIPTION_MUTATION: &str = r#"
mutation AppSubscriptionCreate(
  $name: String!
  $returnUrl: URL!
  $lineItems: [AppSubscriptionLineItemInput!]!
  $trialDays: Int
  $test: Boolean
) {
  appSubscriptionCreate(
    name: $name
    returnUrl: $returnUrl
    lineItems: $lineItems
    trialDays: $trialDays
    test: $test
  ) {
    confirmationUrl
    appSubscription {
      id
      status
    }
    userErrors {
      field
      message
    }
  }
}
"#;

pub const CANCEL_SUBSCRIPTION_MUTATION: &str = r#"
mutation AppSubscriptionCancel($id: ID!) {
  appSubscriptionCancel(id: $id) {
    appSubscription {
      id
      status
    }
    userErrors {
      field
      message
    }
  }
}
"#;

pub const ACTIVE_SUBSCRIPTIONS_QUERY: &str = r#"
query ActiveSubscriptions {
  currentAppInstallation {
    activeSubscriptions {
      id
      name
      status
      test
    }
  }
}
"#;

/// One subscription as reported by `currentAppInstallation.activeSubscriptions`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveSubscription {
    pub id: String,
    pub name: String,
    pub status: String,
    pub test: bool,
}

/// Returns the shop's active subscription only when it is genuinely billable in this
/// environment: the status must be `ACTIVE`, a test charge is accepted only when `allow_test`
/// is set, and an `expected_id` filter must match exactly. Anything else returns `Ok(None)` so
/// callers fail closed instead of billing on a pending, cancelled or test subscription.
pub async fn verify_active_subscription(
    client: &ShopifyClient,
    expected_id: Option<&str>,
    allow_test: bool,
) -> anyhow::Result<Option<ActiveSubscription>> {
    let data = client
        .execute_value(ACTIVE_SUBSCRIPTIONS_QUERY, json!({}))
        .await
        .context("read the shopify active subscriptions")?;
    let subscriptions = data
        .pointer("/currentAppInstallation/activeSubscriptions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    for raw in &subscriptions {
        let sub = ActiveSubscription {
            id: raw
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            name: raw
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            status: raw
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            test: raw.get("test").and_then(Value::as_bool).unwrap_or(false),
        };
        if !sub.status.eq_ignore_ascii_case("ACTIVE") {
            continue;
        }
        if sub.test && !allow_test {
            continue;
        }
        if expected_id.is_some_and(|id| sub.id != id) {
            continue;
        }
        return Ok(Some(sub));
    }
    Ok(None)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BillingInterval {
    Every30Days,
    Annual,
}

impl BillingInterval {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Every30Days => "EVERY_30_DAYS",
            Self::Annual => "ANNUAL",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscriptionPlan {
    pub name: String,
    pub amount_minor: i64,
    pub currency: String,
    pub interval: BillingInterval,
    pub trial_days: i64,
    pub test: bool,
}

impl SubscriptionPlan {
    pub fn new(
        name: impl Into<String>,
        amount_minor: i64,
        currency: impl Into<String>,
        interval: BillingInterval,
    ) -> Self {
        Self {
            name: name.into(),
            amount_minor,
            currency: currency.into(),
            interval,
            trial_days: 0,
            test: false,
        }
    }

    pub fn with_trial_days(mut self, trial_days: i64) -> Self {
        self.trial_days = trial_days;
        self
    }

    pub fn with_test_charges(mut self, test: bool) -> Self {
        self.test = test;
        self
    }

    fn validate(&self) -> anyhow::Result<()> {
        if self.name.trim().is_empty() {
            anyhow::bail!("a subscription plan needs a name");
        }
        if self.amount_minor <= 0 {
            anyhow::bail!("a subscription plan needs a positive amount in minor units");
        }
        let currency = self.currency.trim().to_ascii_uppercase();
        if currency.len() != 3 || !currency.chars().all(|c| c.is_ascii_alphabetic()) {
            anyhow::bail!("a subscription plan needs an ISO-4217 currency");
        }
        if !(0..=3650).contains(&self.trial_days) {
            anyhow::bail!("a trial must be between 0 and 3650 days");
        }
        Ok(())
    }
}

/// Renders integer minor units as the decimal string `MoneyInput.amount` expects, without floats.
pub fn amount_decimal(minor: i64, currency: &str) -> anyhow::Result<String> {
    if minor <= 0 {
        anyhow::bail!("a shopify charge amount must be positive minor units");
    }
    let decimals = currency_decimals(currency);
    let scale = 10i64.pow(u32::from(decimals));
    let whole = minor / scale;
    let fraction = minor % scale;
    if decimals == 0 {
        Ok(whole.to_string())
    } else {
        Ok(format!(
            "{whole}.{fraction:0width$}",
            width = usize::from(decimals)
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscriptionCreated {
    pub subscription_id: String,
    pub confirmation_url: String,
    pub status: String,
}

pub fn create_subscription_variables(
    plan: &SubscriptionPlan,
    return_url: &str,
) -> anyhow::Result<Value> {
    plan.validate()?;
    if !return_url.trim().starts_with("https://") {
        anyhow::bail!("a subscription return url must be https");
    }
    Ok(json!({
        "name": plan.name.trim(),
        "returnUrl": return_url.trim(),
        "lineItems": [{
            "plan": {
                "appRecurringPricingDetails": {
                    "price": {
                        "amount": amount_decimal(plan.amount_minor, &plan.currency)?,
                        "currencyCode": plan.currency.trim().to_ascii_uppercase()
                    },
                    "interval": plan.interval.as_str()
                }
            }
        }],
        "trialDays": plan.trial_days,
        "test": plan.test
    }))
}

fn user_errors(payload: &Value) -> Vec<String> {
    payload
        .get("userErrors")
        .and_then(Value::as_array)
        .map(|errors| {
            errors
                .iter()
                .filter_map(|error| error.get("message"))
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

pub fn parse_subscription_created(data: &Value) -> anyhow::Result<SubscriptionCreated> {
    let payload = data
        .get("appSubscriptionCreate")
        .context("shopify returned no appSubscriptionCreate payload")?;
    let errors = user_errors(payload);
    if !errors.is_empty() {
        anyhow::bail!("shopify rejected the subscription: {}", errors.join("; "));
    }
    let confirmation_url = payload
        .get("confirmationUrl")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if !confirmation_url.starts_with("https://") {
        anyhow::bail!("shopify returned no https confirmation url");
    }
    let subscription = payload
        .get("appSubscription")
        .context("shopify returned no appSubscription")?;
    let subscription_id = subscription
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .context("shopify returned no subscription id")?
        .to_string();
    let status = subscription
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("PENDING")
        .to_string();
    Ok(SubscriptionCreated {
        subscription_id,
        confirmation_url,
        status,
    })
}

pub async fn create_subscription(
    client: &ShopifyClient,
    plan: &SubscriptionPlan,
    return_url: &str,
) -> anyhow::Result<SubscriptionCreated> {
    let variables = create_subscription_variables(plan, return_url)?;
    let data = client
        .execute_value(CREATE_SUBSCRIPTION_MUTATION, variables)
        .await
        .context("create the shopify app subscription")?;
    parse_subscription_created(&data)
}

pub async fn cancel_subscription(
    client: &ShopifyClient,
    subscription_id: &str,
) -> anyhow::Result<()> {
    let id = subscription_id.trim();
    if !id.starts_with("gid://shopify/AppSubscription/") {
        anyhow::bail!("a subscription id must be a shopify gid");
    }
    let data = client
        .execute_value(CANCEL_SUBSCRIPTION_MUTATION, json!({ "id": id }))
        .await
        .context("cancel the shopify app subscription")?;
    let payload = data
        .get("appSubscriptionCancel")
        .context("shopify returned no appSubscriptionCancel payload")?;
    let errors = user_errors(payload);
    if !errors.is_empty() {
        anyhow::bail!("shopify rejected the cancellation: {}", errors.join("; "));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amounts_render_from_integer_minor_units() {
        assert_eq!(amount_decimal(4_990, "EUR").expect("amount"), "49.90");
        assert_eq!(amount_decimal(1_000, "EUR").expect("amount"), "10.00");
        assert_eq!(amount_decimal(5, "EUR").expect("amount"), "0.05");
        assert_eq!(amount_decimal(199_900, "EUR").expect("amount"), "1999.00");
        assert_eq!(amount_decimal(1_299, "JPY").expect("amount"), "1299");
        assert_eq!(amount_decimal(1_234, "KWD").expect("amount"), "1.234");
        assert_eq!(amount_decimal(5, "KWD").expect("amount"), "0.005");
        assert!(amount_decimal(0, "EUR").is_err());
        assert!(amount_decimal(-1, "EUR").is_err());
    }

    #[test]
    fn the_mutation_variables_use_the_decimal_string_and_interval() {
        let plan = SubscriptionPlan::new("Growth", 99_900, "eur", BillingInterval::Annual)
            .with_trial_days(14)
            .with_test_charges(true);
        let variables =
            create_subscription_variables(&plan, "https://app.example.com/billing/return")
                .expect("variables");
        let pricing = &variables["lineItems"][0]["plan"]["appRecurringPricingDetails"];
        assert_eq!(pricing["price"]["amount"], "999.00");
        assert_eq!(pricing["price"]["currencyCode"], "EUR");
        assert_eq!(pricing["interval"], "ANNUAL");
        assert_eq!(variables["trialDays"], 14);
        assert_eq!(variables["test"], true);
        assert_eq!(variables["name"], "Growth");

        let yen_plan = SubscriptionPlan::new("Yen", 99_900, "JPY", BillingInterval::Every30Days);
        let yen_variables =
            create_subscription_variables(&yen_plan, "https://app.example.com/billing/return")
                .expect("variables");
        let yen_pricing =
            &yen_variables["lineItems"][0]["plan"]["appRecurringPricingDetails"]["price"];
        assert_eq!(yen_pricing["amount"], "99900");
        assert_eq!(yen_pricing["currencyCode"], "JPY");
    }

    #[test]
    fn invalid_plans_and_return_urls_are_refused() {
        let plan = SubscriptionPlan::new("", 100, "EUR", BillingInterval::Every30Days);
        assert!(create_subscription_variables(&plan, "https://app.example.com/r").is_err());

        let plan = SubscriptionPlan::new("Growth", 0, "EUR", BillingInterval::Every30Days);
        assert!(create_subscription_variables(&plan, "https://app.example.com/r").is_err());

        let plan = SubscriptionPlan::new("Growth", 100, "EURO", BillingInterval::Every30Days);
        assert!(create_subscription_variables(&plan, "https://app.example.com/r").is_err());

        let plan = SubscriptionPlan::new("Growth", 100, "EUR", BillingInterval::Every30Days);
        assert!(create_subscription_variables(&plan, "http://app.example.com/r").is_err());
        assert!(
            create_subscription_variables(&plan, "https://app.example.com/r").is_ok(),
            "the same plan is fine with an https return url"
        );
    }

    #[test]
    fn a_created_subscription_yields_its_confirmation_url() {
        let data = json!({
            "appSubscriptionCreate": {
                "confirmationUrl": "https://brand.myshopify.com/admin/charges/1/confirm",
                "appSubscription": {
                    "id": "gid://shopify/AppSubscription/1029266952",
                    "status": "PENDING"
                },
                "userErrors": []
            }
        });
        let created = parse_subscription_created(&data).expect("created");
        assert_eq!(created.status, "PENDING");
        assert_eq!(
            created.subscription_id,
            "gid://shopify/AppSubscription/1029266952"
        );
        assert!(created.confirmation_url.contains("/confirm"));
    }

    #[test]
    fn user_errors_and_missing_fields_are_reported() {
        let data = json!({
            "appSubscriptionCreate": {
                "confirmationUrl": null,
                "appSubscription": null,
                "userErrors": [{ "field": ["lineItems"], "message": "Price is invalid" }]
            }
        });
        let error = parse_subscription_created(&data).expect_err("user error");
        assert!(error.to_string().contains("Price is invalid"));

        let broken = json!({ "appSubscriptionCreate": {
            "confirmationUrl": "http://insecure.example.com/x",
            "appSubscription": { "id": "gid://shopify/AppSubscription/1", "status": "PENDING" },
            "userErrors": []
        }});
        assert!(parse_subscription_created(&broken).is_err());
        assert!(parse_subscription_created(&json!({})).is_err());
    }

    fn subscription_client(subscriptions: Value) -> ShopifyClient {
        use crate::client::{
            HttpTransport, ShopifyClientConfig, TransportRequest, TransportResponse,
        };
        use async_trait::async_trait;
        use std::sync::Arc;

        struct FakeTransport {
            body: String,
        }
        #[async_trait]
        impl HttpTransport for FakeTransport {
            async fn send(&self, _req: TransportRequest) -> anyhow::Result<TransportResponse> {
                Ok(TransportResponse {
                    status: 200,
                    body: self.body.clone(),
                })
            }
        }

        let body = serde_json::to_string(&json!({
            "data": { "currentAppInstallation": { "activeSubscriptions": subscriptions } }
        }))
        .expect("json");
        let cfg = ShopifyClientConfig::new("brand.myshopify.com", "shpat_test");
        ShopifyClient::with_transport(
            cfg,
            Arc::new(FakeTransport { body }),
            std::time::Duration::from_millis(0),
        )
        .expect("client")
    }

    #[tokio::test]
    async fn an_active_subscription_is_returned() {
        let client = subscription_client(json!([{
            "id": "gid://shopify/AppSubscription/1",
            "name": "Growth",
            "status": "ACTIVE",
            "test": false
        }]));
        let sub = verify_active_subscription(&client, None, false)
            .await
            .expect("query")
            .expect("active subscription");
        assert_eq!(sub.id, "gid://shopify/AppSubscription/1");
        assert_eq!(sub.name, "Growth");
    }

    #[tokio::test]
    async fn a_test_subscription_is_refused_in_production() {
        // Mandatory Test Matrix: test: true with allow_test: false returns Ok(None).
        let client = subscription_client(json!([{
            "id": "gid://shopify/AppSubscription/2",
            "name": "Growth Test",
            "status": "ACTIVE",
            "test": true
        }]));
        assert_eq!(
            verify_active_subscription(&client, None, false)
                .await
                .expect("query"),
            None
        );
        assert!(
            verify_active_subscription(&client, None, true)
                .await
                .expect("query")
                .is_some(),
            "allow_test admits the same subscription"
        );
    }

    #[tokio::test]
    async fn pending_declined_and_mismatched_subscriptions_are_refused() {
        let client = subscription_client(json!([
            {
                "id": "gid://shopify/AppSubscription/3",
                "name": "Pending",
                "status": "PENDING",
                "test": false
            },
            {
                "id": "gid://shopify/AppSubscription/4",
                "name": "Declined",
                "status": "DECLINED",
                "test": false
            }
        ]));
        assert_eq!(
            verify_active_subscription(&client, None, false)
                .await
                .expect("query"),
            None,
            "no ACTIVE subscription means Ok(None)"
        );

        let client = subscription_client(json!([{
            "id": "gid://shopify/AppSubscription/5",
            "name": "Growth",
            "status": "ACTIVE",
            "test": false
        }]));
        assert_eq!(
            verify_active_subscription(&client, Some("gid://shopify/AppSubscription/999"), false)
                .await
                .expect("query"),
            None,
            "an expected_id that does not match fails closed"
        );
        assert!(verify_active_subscription(
            &client,
            Some("gid://shopify/AppSubscription/5"),
            false
        )
        .await
        .expect("query")
        .is_some());

        let empty = subscription_client(json!([]));
        assert_eq!(
            verify_active_subscription(&empty, None, false)
                .await
                .expect("query"),
            None
        );
    }
}
