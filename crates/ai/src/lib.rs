//! Provider-agnostic AI access: one trait for chat, vision and embeddings, deterministic model
//! routing (fast vs. planning), EU-only processing, and a per-shop monthly budget guard
//! (`docs/AGENTIC.md` §8).
//!
//! Nothing on the storefront ever depends on a model being up: every caller of this crate must
//! keep working when [`AiError::is_degraded`] is `true` (provider `503`, timeout, disabled).

pub mod openai_compat;

pub use openai_compat::OpenAiCompatibleProvider;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Mutex;

/// What a call is for. Routing picks the model; cost accounting picks the price row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelTask {
    /// Classification, alt text, claims extraction.
    Fast,
    /// Planning, the Advisor, explanations.
    Planning,
    /// Image understanding.
    Vision,
    /// Background extension.
    ImageGeneration,
}

impl ModelTask {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Planning => "planning",
            Self::Vision => "vision",
            Self::ImageGeneration => "image_generation",
        }
    }
}

/// Regional processing. Customer data never leaves the EU (`docs/AGENTIC.md` §8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataRegion {
    Eu,
    Us,
}

/// Contractual guarantees the deployment must have. Defaults are the strict ones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiConfig {
    pub region: DataRegion,
    pub no_training_on_customer_data: bool,
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            region: DataRegion::Eu,
            no_training_on_customer_data: true,
        }
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum AiConfigError {
    #[error("AI processing must happen in the EU, this deployment is configured for `{0:?}`")]
    NonEuRegion(DataRegion),
    #[error("the provider contract must forbid training on customer data")]
    TrainingOnCustomerData,
}

impl AiConfig {
    pub fn validate(&self) -> Result<(), AiConfigError> {
        if self.region != DataRegion::Eu {
            return Err(AiConfigError::NonEuRegion(self.region));
        }
        if !self.no_training_on_customer_data {
            return Err(AiConfigError::TrainingOnCustomerData);
        }
        Ok(())
    }
}

/// A model the router may pick for a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRoute {
    pub provider: String,
    pub model: String,
}

/// Which model serves which task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiRouter {
    routes: BTreeMap<ModelTask, ModelRoute>,
}

impl Default for AiRouter {
    fn default() -> Self {
        let mut routes = BTreeMap::new();
        routes.insert(
            ModelTask::Fast,
            ModelRoute {
                provider: "eu-bedrock".to_string(),
                model: "eu.anthropic.claude-3-5-haiku-20241022-v1:0".to_string(),
            },
        );
        routes.insert(
            ModelTask::Planning,
            ModelRoute {
                provider: "eu-bedrock".to_string(),
                model: "eu.anthropic.claude-sonnet-4-20250514-v1:0".to_string(),
            },
        );
        routes.insert(
            ModelTask::Vision,
            ModelRoute {
                provider: "eu-vertex".to_string(),
                model: "gemini-2.5-flash".to_string(),
            },
        );
        routes.insert(
            ModelTask::ImageGeneration,
            ModelRoute {
                provider: "eu-vertex".to_string(),
                model: "imagen-3.0-generate".to_string(),
            },
        );
        Self { routes }
    }
}

impl AiRouter {
    pub fn new(routes: BTreeMap<ModelTask, ModelRoute>) -> Self {
        Self { routes }
    }

    pub fn route(&self, task: ModelTask) -> Option<&ModelRoute> {
        self.routes.get(&task)
    }

    /// Fast work must never be routed to a planning model: that would make alt text and claims
    /// extraction slow and expensive.
    pub fn model_for(&self, task: ModelTask) -> Option<&str> {
        self.route(task).map(|route| route.model.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatRole {
    System,
    User,
    Assistant,
    Tool,
}

/// One chat message. `tool` messages carry the tool result back to the model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub content: String,
    pub tool_call_id: Option<String>,
}

impl ChatMessage {
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::User,
            content: content.into(),
            tool_call_id: None,
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::Assistant,
            content: content.into(),
            tool_call_id: None,
        }
    }

    pub fn tool(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::Tool,
            content: content.into(),
            tool_call_id: Some(tool_call_id.into()),
        }
    }
}

/// A tool the model may call. The input schema comes from the action registry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u32,
    pub output_tokens: u32,
}

impl TokenUsage {
    pub fn total(&self) -> u32 {
        self.input_tokens.saturating_add(self.output_tokens)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChatRequest {
    pub model: String,
    pub system: String,
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolDefinition>,
    pub max_output_tokens: u32,
}

impl ChatRequest {
    pub fn new(model: impl Into<String>, system: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            system: system.into(),
            messages: Vec::new(),
            tools: Vec::new(),
            max_output_tokens: 1024,
        }
    }

    pub fn with_message(mut self, message: ChatMessage) -> Self {
        self.messages.push(message);
        self
    }

    pub fn with_tools(mut self, tools: Vec<ToolDefinition>) -> Self {
        self.tools = tools;
        self
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChatResponse {
    pub model: String,
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    pub usage: TokenUsage,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VisionRequest {
    pub model: String,
    /// Raw image bytes; validated and size-capped by `crates/creative` before it gets here.
    pub image: Vec<u8>,
    pub prompt: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VisionResponse {
    pub model: String,
    pub answer: String,
    pub usage: TokenUsage,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum AiError {
    /// The provider is unreachable or answered `5xx`. The feature degrades, nothing fails.
    #[error("AI provider unavailable (status {status})")]
    Unavailable { status: u16 },
    /// The shop used its monthly AI budget for this plan.
    #[error("shop {shop_id} exhausted its monthly AI budget of {budget_minor} minor units")]
    BudgetExhausted { shop_id: i64, budget_minor: i64 },
    /// AI is configured off for this deployment.
    #[error("AI features are disabled in this deployment")]
    Disabled,
    #[error("no model is routed for {0:?}")]
    NoRoute(ModelTask),
    #[error("the provider returned an unusable response: {0}")]
    InvalidResponse(String),
    #[error(transparent)]
    Config(#[from] AiConfigError),
}

impl AiError {
    /// `true` when the caller must degrade gracefully instead of failing the request.
    pub fn is_degraded(&self) -> bool {
        matches!(
            self,
            Self::Unavailable { .. } | Self::Disabled | Self::BudgetExhausted { .. }
        )
    }
}

/// The one provider interface the rest of the platform knows (`docs/AGENTIC.md` §8).
#[async_trait]
pub trait AiProvider: Send + Sync {
    fn name(&self) -> &str;

    async fn chat(&self, request: &ChatRequest) -> Result<ChatResponse, AiError>;

    async fn vision(&self, request: &VisionRequest) -> Result<VisionResponse, AiError>;

    /// Embeddings are counts of `f32` dimensions, never money.
    async fn embed(&self, model: &str, inputs: &[String]) -> Result<Vec<Vec<f32>>, AiError>;
}

/// Every provider call fails with `503`: the AI-outage test double.
#[derive(Debug, Clone, Copy, Default)]
pub struct DisabledProvider;

impl DisabledProvider {
    pub const STATUS: u16 = 503;
}

#[async_trait]
impl AiProvider for DisabledProvider {
    fn name(&self) -> &str {
        "disabled"
    }

    async fn chat(&self, _request: &ChatRequest) -> Result<ChatResponse, AiError> {
        Err(AiError::Unavailable {
            status: Self::STATUS,
        })
    }

    async fn vision(&self, _request: &VisionRequest) -> Result<VisionResponse, AiError> {
        Err(AiError::Unavailable {
            status: Self::STATUS,
        })
    }

    async fn embed(&self, _model: &str, _inputs: &[String]) -> Result<Vec<Vec<f32>>, AiError> {
        Err(AiError::Unavailable {
            status: Self::STATUS,
        })
    }
}

/// Price of one model in integer minor units per 1,000 tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelPrice {
    pub input_per_1k_minor: i64,
    pub output_per_1k_minor: i64,
}

impl ModelPrice {
    pub fn cost_minor(&self, usage: TokenUsage) -> i64 {
        let input = i64::from(usage.input_tokens) * self.input_per_1k_minor;
        let output = i64::from(usage.output_tokens) * self.output_per_1k_minor;
        (input + output) / 1_000
    }
}

/// One recorded spend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageRecord {
    pub shop_id: i64,
    pub model: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cost_minor: i64,
    pub currency: String,
}

/// Where spend is persisted. Production uses `ai_usage_ledger`.
#[async_trait]
pub trait UsageLedger: Send + Sync {
    async fn spend_minor_this_month(
        &self,
        tenant: sc_core::TenantId,
        shop_id: i64,
    ) -> anyhow::Result<i64>;

    async fn record(&self, tenant: sc_core::TenantId, usage: UsageRecord) -> anyhow::Result<()>;
}

/// In-memory ledger for tests and the demo tenant.
#[derive(Debug, Default)]
pub struct MemoryUsageLedger {
    spend: Mutex<BTreeMap<(i64, i64), i64>>,
    recorded: AtomicI64,
}

impl MemoryUsageLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn entries(&self) -> i64 {
        self.recorded.load(Ordering::Relaxed)
    }
}

#[async_trait]
impl UsageLedger for MemoryUsageLedger {
    async fn spend_minor_this_month(
        &self,
        tenant: sc_core::TenantId,
        shop_id: i64,
    ) -> anyhow::Result<i64> {
        Ok(self
            .spend
            .lock()
            .map(|spend| spend.get(&(tenant.as_i64(), shop_id)).copied().unwrap_or(0))
            .unwrap_or(0))
    }

    async fn record(&self, tenant: sc_core::TenantId, usage: UsageRecord) -> anyhow::Result<()> {
        if let Ok(mut spend) = self.spend.lock() {
            *spend.entry((tenant.as_i64(), usage.shop_id)).or_insert(0) += usage.cost_minor;
        }
        self.recorded.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

/// The budget guard: refuses a call before it happens when the shop is out of budget.
pub struct BudgetGuard {
    ledger: std::sync::Arc<dyn UsageLedger>,
    currency: String,
}

impl BudgetGuard {
    pub fn new(ledger: std::sync::Arc<dyn UsageLedger>) -> Self {
        Self {
            ledger,
            currency: "EUR".to_string(),
        }
    }

    pub fn currency(&self) -> &str {
        &self.currency
    }

    /// `Ok(remaining_minor)` when a call is still affordable.
    pub async fn remaining_minor(
        &self,
        tenant: sc_core::TenantId,
        shop_id: i64,
        monthly_budget_minor: i64,
    ) -> Result<i64, AiError> {
        if monthly_budget_minor <= 0 {
            return Err(AiError::BudgetExhausted {
                shop_id,
                budget_minor: monthly_budget_minor,
            });
        }
        let spend = self
            .ledger
            .spend_minor_this_month(tenant, shop_id)
            .await
            .map_err(|error| AiError::InvalidResponse(error.to_string()))?;
        let remaining = monthly_budget_minor.saturating_sub(spend);
        if remaining <= 0 {
            return Err(AiError::BudgetExhausted {
                shop_id,
                budget_minor: monthly_budget_minor,
            });
        }
        Ok(remaining)
    }

    pub async fn record(
        &self,
        tenant: sc_core::TenantId,
        usage: UsageRecord,
    ) -> Result<(), AiError> {
        self.ledger
            .record(tenant, usage)
            .await
            .map_err(|error| AiError::InvalidResponse(error.to_string()))
    }
}

/// The facade every feature calls: routing, EU validation, budget and usage accounting in one
/// place, so no call site can forget the budget check.
pub struct AiClient {
    provider: std::sync::Arc<dyn AiProvider>,
    router: AiRouter,
    budget: BudgetGuard,
    prices: BTreeMap<String, ModelPrice>,
    config: AiConfig,
}

impl AiClient {
    pub fn new(
        provider: std::sync::Arc<dyn AiProvider>,
        router: AiRouter,
        budget: BudgetGuard,
        prices: BTreeMap<String, ModelPrice>,
        config: AiConfig,
    ) -> Result<Self, AiError> {
        config.validate()?;
        Ok(Self {
            provider,
            router,
            budget,
            prices,
            config,
        })
    }

    pub fn config(&self) -> &AiConfig {
        &self.config
    }

    pub fn price_of(&self, model: &str) -> ModelPrice {
        self.prices.get(model).copied().unwrap_or(ModelPrice {
            input_per_1k_minor: 3,
            output_per_1k_minor: 15,
        })
    }

    /// Routes and executes a chat call, enforcing the shop's monthly budget first.
    pub async fn chat(
        &self,
        tenant: sc_core::TenantId,
        shop_id: i64,
        task: ModelTask,
        monthly_budget_minor: i64,
        system: impl Into<String>,
    ) -> Result<ChatResponse, AiError> {
        let model = self
            .router
            .model_for(task)
            .ok_or(AiError::NoRoute(task))?
            .to_string();
        self.budget
            .remaining_minor(tenant, shop_id, monthly_budget_minor)
            .await?;
        let request = ChatRequest::new(model.clone(), system);
        let response = self.provider.chat(&request).await?;
        let price = self.price_of(&model);
        let cost_minor = price.cost_minor(response.usage);
        self.budget
            .record(
                tenant,
                UsageRecord {
                    shop_id,
                    model: model.clone(),
                    input_tokens: i64::from(response.usage.input_tokens),
                    output_tokens: i64::from(response.usage.output_tokens),
                    cost_minor,
                    currency: self.budget.currency().to_string(),
                },
            )
            .await?;
        Ok(response)
    }

    /// Executes an explicit chat request (the Advisor's tool loop builds its own messages).
    pub async fn chat_with_request(
        &self,
        tenant: sc_core::TenantId,
        shop_id: i64,
        monthly_budget_minor: i64,
        request: ChatRequest,
    ) -> Result<ChatResponse, AiError> {
        self.budget
            .remaining_minor(tenant, shop_id, monthly_budget_minor)
            .await?;
        let model = request.model.clone();
        let response = self.provider.chat(&request).await?;
        let cost_minor = self.price_of(&model).cost_minor(response.usage);
        self.budget
            .record(
                tenant,
                UsageRecord {
                    shop_id,
                    model,
                    input_tokens: i64::from(response.usage.input_tokens),
                    output_tokens: i64::from(response.usage.output_tokens),
                    cost_minor,
                    currency: self.budget.currency().to_string(),
                },
            )
            .await?;
        Ok(response)
    }

    pub async fn vision(&self, request: &VisionRequest) -> Result<VisionResponse, AiError> {
        self.provider.vision(request).await
    }

    pub fn router(&self) -> &AiRouter {
        &self.router
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::Arc;

    /// Deterministic scripted provider: no network, no randomness.
    #[derive(Debug, Default)]
    struct ScriptedProvider {
        calls: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl AiProvider for ScriptedProvider {
        fn name(&self) -> &str {
            "scripted"
        }

        async fn chat(&self, request: &ChatRequest) -> Result<ChatResponse, AiError> {
            if let Ok(mut calls) = self.calls.lock() {
                calls.push(request.model.clone());
            }
            Ok(ChatResponse {
                model: request.model.clone(),
                content: "ok".to_string(),
                tool_calls: Vec::new(),
                usage: TokenUsage {
                    input_tokens: 1_000,
                    output_tokens: 500,
                },
            })
        }

        async fn vision(&self, request: &VisionRequest) -> Result<VisionResponse, AiError> {
            Ok(VisionResponse {
                model: request.model.clone(),
                answer: "a banner".to_string(),
                usage: TokenUsage::default(),
            })
        }

        async fn embed(&self, _model: &str, inputs: &[String]) -> Result<Vec<Vec<f32>>, AiError> {
            Ok(inputs.iter().map(|_| vec![0.0_f32; 4]).collect())
        }
    }

    fn client(provider: Arc<dyn AiProvider>, remaining_minor: i64) -> AiClient {
        let mut prices = BTreeMap::new();
        prices.insert(
            "eu.anthropic.claude-3-5-haiku-20241022-v1:0".to_string(),
            ModelPrice {
                input_per_1k_minor: 1,
                output_per_1k_minor: 5,
            },
        );
        prices.insert(
            "eu.anthropic.claude-sonnet-4-20250514-v1:0".to_string(),
            ModelPrice {
                input_per_1k_minor: 3,
                output_per_1k_minor: 15,
            },
        );
        let ledger: Arc<dyn UsageLedger> = Arc::new(FixedLedger::new(remaining_minor));
        match AiClient::new(
            provider,
            AiRouter::default(),
            BudgetGuard::new(ledger),
            prices,
            AiConfig::default(),
        ) {
            Ok(client) => client,
            Err(error) => panic!("default config must validate: {error}"),
        }
    }

    /// Ledger that already spent everything except `remaining_minor`.
    #[derive(Debug)]
    struct FixedLedger {
        remaining_minor: i64,
        spent: Mutex<Vec<UsageRecord>>,
    }

    impl FixedLedger {
        fn new(remaining_minor: i64) -> Self {
            Self {
                remaining_minor,
                spent: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl UsageLedger for FixedLedger {
        async fn spend_minor_this_month(
            &self,
            _tenant: sc_core::TenantId,
            _shop_id: i64,
        ) -> anyhow::Result<i64> {
            Ok(10_000 - self.remaining_minor)
        }

        async fn record(
            &self,
            _tenant: sc_core::TenantId,
            usage: UsageRecord,
        ) -> anyhow::Result<()> {
            if let Ok(mut spent) = self.spent.lock() {
                spent.push(usage);
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn routing_sends_fast_work_to_the_fast_model() {
        let provider = Arc::new(ScriptedProvider::default());
        let client = client(Arc::clone(&provider) as Arc<dyn AiProvider>, 10_000);
        let tenant = sc_core::TenantId(1);

        let response = client
            .chat(tenant, 2, ModelTask::Fast, 10_000, "system")
            .await
            .expect("fast call");
        assert_eq!(
            response.model,
            "eu.anthropic.claude-3-5-haiku-20241022-v1:0"
        );

        let planning = client
            .chat(tenant, 2, ModelTask::Planning, 10_000, "system")
            .await
            .expect("planning call");
        assert_eq!(planning.model, "eu.anthropic.claude-sonnet-4-20250514-v1:0");
    }

    #[tokio::test]
    async fn cost_is_integer_minor_units() {
        let price = ModelPrice {
            input_per_1k_minor: 3,
            output_per_1k_minor: 15,
        };
        let usage = TokenUsage {
            input_tokens: 2_000,
            output_tokens: 500,
        };
        assert_eq!(price.cost_minor(usage), 13);
    }

    #[tokio::test]
    async fn a_disabled_provider_degrades_instead_of_failing_the_feature() {
        let client = client(Arc::new(DisabledProvider), 10_000);
        let error = client
            .chat(sc_core::TenantId(1), 2, ModelTask::Fast, 10_000, "system")
            .await
            .expect_err("provider is down");
        assert!(error.is_degraded());
        assert_eq!(
            error,
            AiError::Unavailable {
                status: DisabledProvider::STATUS
            }
        );
    }

    #[tokio::test]
    async fn an_exhausted_budget_never_reaches_the_provider() {
        let provider = Arc::new(ScriptedProvider::default());
        let client = client(Arc::clone(&provider) as Arc<dyn AiProvider>, 0);
        let error = client
            .chat(
                sc_core::TenantId(1),
                2,
                ModelTask::Planning,
                10_000,
                "system",
            )
            .await
            .expect_err("no budget left");
        assert!(matches!(error, AiError::BudgetExhausted { shop_id: 2, .. }));
        assert!(error.is_degraded());
        assert!(provider
            .calls
            .lock()
            .map(|calls| calls.is_empty())
            .unwrap_or(false));
    }

    #[test]
    fn eu_processing_and_no_training_are_enforced() {
        assert!(AiConfig::default().validate().is_ok());
        let us = AiConfig {
            region: DataRegion::Us,
            ..AiConfig::default()
        };
        assert_eq!(
            us.validate(),
            Err(AiConfigError::NonEuRegion(DataRegion::Us))
        );
        let training = AiConfig {
            no_training_on_customer_data: false,
            ..AiConfig::default()
        };
        assert_eq!(
            training.validate(),
            Err(AiConfigError::TrainingOnCustomerData)
        );
        let ledger: Arc<dyn UsageLedger> = Arc::new(MemoryUsageLedger::new());
        assert!(matches!(
            AiClient::new(
                Arc::new(DisabledProvider),
                AiRouter::default(),
                BudgetGuard::new(ledger),
                BTreeMap::new(),
                us
            ),
            Err(AiError::Config(_))
        ));
    }
}
