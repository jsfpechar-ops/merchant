//! A provider-agnostic HTTP implementation of [`AiProvider`] for any OpenAI-compatible endpoint
//! hosted in the EU (`docs/AGENTIC.md` §8).
//!
//! The base URL and key come from the environment only. `5xx`, `429` and timeouts degrade the
//! feature: they never fail a storefront request.

use crate::{
    AiError, AiProvider, ChatRequest, ChatResponse, ChatRole, TokenUsage, ToolCall, VisionRequest,
    VisionResponse,
};
use async_trait::async_trait;
use serde_json::{json, Value};

/// Environment variable naming the OpenAI-compatible base URL (for example an EU Bedrock or Vertex
/// gateway).
pub const BASE_URL_ENV: &str = "AI_BASE_URL";
/// Environment variable holding the provider key. Never logged, never stored.
pub const API_KEY_ENV: &str = "AI_API_KEY";

pub struct OpenAiCompatibleProvider {
    base_url: String,
    api_key: String,
    http: reqwest::Client,
}

impl OpenAiCompatibleProvider {
    pub fn new(base_url: impl Into<String>, api_key: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            api_key: api_key.into(),
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .unwrap_or_default(),
        }
    }

    /// Builds the provider from the environment, or `None` when AI is not configured.
    pub fn from_env() -> Option<Self> {
        let base_url = std::env::var(BASE_URL_ENV).ok()?;
        let api_key = std::env::var(API_KEY_ENV).ok()?;
        if base_url.trim().is_empty() || api_key.trim().is_empty() {
            return None;
        }
        Some(Self::new(base_url, api_key))
    }

    fn messages(request: &ChatRequest) -> Vec<Value> {
        let mut messages = vec![json!({ "role": "system", "content": request.system })];
        for message in &request.messages {
            match message.role {
                ChatRole::System => {
                    messages.push(json!({ "role": "system", "content": message.content }))
                }
                ChatRole::User => {
                    messages.push(json!({ "role": "user", "content": message.content }))
                }
                ChatRole::Assistant => {
                    messages.push(json!({ "role": "assistant", "content": message.content }))
                }
                ChatRole::Tool => messages.push(json!({
                    "role": "tool",
                    "tool_call_id": message.tool_call_id.clone().unwrap_or_default(),
                    "content": message.content,
                })),
            }
        }
        messages
    }

    async fn post(&self, path: &str, body: &Value) -> Result<Value, AiError> {
        let response = self
            .http
            .post(format!("{}{}", self.base_url, path))
            .bearer_auth(&self.api_key)
            .json(body)
            .send()
            .await
            .map_err(|_| AiError::Unavailable { status: 0 })?;
        let status = response.status();
        if status.is_server_error() || status.as_u16() == 429 {
            return Err(AiError::Unavailable {
                status: status.as_u16(),
            });
        }
        if !status.is_success() {
            return Err(AiError::InvalidResponse(format!(
                "provider answered {}",
                status.as_u16()
            )));
        }
        response
            .json::<Value>()
            .await
            .map_err(|error| AiError::InvalidResponse(error.to_string()))
    }
}

fn usage_of(value: &Value) -> TokenUsage {
    TokenUsage {
        input_tokens: value
            .get("prompt_tokens")
            .and_then(Value::as_u64)
            .and_then(|tokens| u32::try_from(tokens).ok())
            .unwrap_or(0),
        output_tokens: value
            .get("completion_tokens")
            .and_then(Value::as_u64)
            .and_then(|tokens| u32::try_from(tokens).ok())
            .unwrap_or(0),
    }
}

#[async_trait]
impl AiProvider for OpenAiCompatibleProvider {
    fn name(&self) -> &str {
        "openai-compatible"
    }

    async fn chat(&self, request: &ChatRequest) -> Result<ChatResponse, AiError> {
        let mut body = json!({
            "model": request.model,
            "messages": Self::messages(request),
            "max_tokens": request.max_output_tokens,
            "temperature": 0,
        });
        if !request.tools.is_empty() {
            let tools: Vec<Value> = request
                .tools
                .iter()
                .map(|tool| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": tool.name,
                            "description": tool.description,
                            "parameters": tool.input_schema,
                        }
                    })
                })
                .collect();
            body["tools"] = Value::Array(tools);
        }

        let response = self.post("/chat/completions", &body).await?;
        let message = response
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first())
            .and_then(|choice| choice.get("message"))
            .ok_or_else(|| {
                AiError::InvalidResponse("no choices in the provider response".to_string())
            })?;

        let content = message
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let tool_calls = message
            .get("tool_calls")
            .and_then(Value::as_array)
            .map(|calls| {
                calls
                    .iter()
                    .filter_map(|call| {
                        let function = call.get("function")?;
                        let arguments = function
                            .get("arguments")
                            .and_then(Value::as_str)
                            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                            .unwrap_or(Value::Null);
                        Some(ToolCall {
                            id: call
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or("call")
                                .to_string(),
                            name: function.get("name")?.as_str()?.to_string(),
                            arguments,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        Ok(ChatResponse {
            model: request.model.clone(),
            content,
            tool_calls,
            usage: usage_of(response.get("usage").unwrap_or(&Value::Null)),
        })
    }

    async fn vision(&self, request: &VisionRequest) -> Result<VisionResponse, AiError> {
        use base64::Engine as _;
        let encoded = base64::engine::general_purpose::STANDARD.encode(&request.image);
        let body = json!({
            "model": request.model,
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "text", "text": request.prompt },
                    { "type": "image_url", "image_url": { "url": format!("data:image/png;base64,{encoded}") } }
                ]
            }],
            "max_tokens": 512,
            "temperature": 0,
        });
        let response = self.post("/chat/completions", &body).await?;
        let answer = response
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first())
            .and_then(|choice| choice.get("message"))
            .and_then(|message| message.get("content"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        Ok(VisionResponse {
            model: request.model.clone(),
            answer,
            usage: usage_of(response.get("usage").unwrap_or(&Value::Null)),
        })
    }

    async fn embed(&self, model: &str, inputs: &[String]) -> Result<Vec<Vec<f32>>, AiError> {
        let response = self
            .post("/embeddings", &json!({ "model": model, "input": inputs }))
            .await?;
        let embeddings = response
            .get("data")
            .and_then(Value::as_array)
            .ok_or_else(|| AiError::InvalidResponse("no embeddings in the response".to_string()))?;
        Ok(embeddings
            .iter()
            .map(|embedding| {
                embedding
                    .get("embedding")
                    .and_then(Value::as_array)
                    .map(|values| {
                        values
                            .iter()
                            .filter_map(|value| value.as_f64().map(|value| value as f32))
                            .collect()
                    })
                    .unwrap_or_default()
            })
            .collect())
    }
}
