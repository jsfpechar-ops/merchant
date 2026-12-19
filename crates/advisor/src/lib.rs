//! The grounded Advisor: a tool-calling loop restricted to the read-only tools, an untrusted-data
//! boundary, and the Deterministic Number Validator that blocks invented figures
//! (`docs/AGENTIC.md` §5).
//!
//! The Advisor can *never* change a shop: its tool list is built from the registry's read-only
//! actions, and any other tool name in a model answer is refused and reported.

pub mod grounding;
pub mod prompt;
pub mod testing;

pub use grounding::{extract_numbers, grounded_numbers, validate_grounded_numbers, DraftNumber};
pub use prompt::{MAX_UNTRUSTED_CHARS, SYSTEM_PROMPT};

use async_trait::async_trait;
use sc_actions::ReadDataSource;
use sc_ai::{AiError, ChatMessage, ChatRequest, ChatResponse, ChatRole, ToolCall};
use sc_core::TenantId;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;

/// The model interface the Advisor needs. `sc_ai::AiClient` implements it through a thin adapter,
/// and tests use a scripted model: no network in either case.
#[async_trait]
pub trait ChatModel: Send + Sync {
    async fn complete(&self, request: ChatRequest) -> Result<ChatResponse, AiError>;
}

/// The disclosure every answer carries (`docs/AGENTIC.md` §5, §9).
pub const AI_ASSISTANT_DISCLOSURE: &str = "AI assistant";

#[derive(Debug, thiserror::Error)]
pub enum AdvisorError {
    #[error("the model returned no content")]
    EmptyAnswer,
    #[error("the AI provider is unavailable")]
    Degraded,
}

#[derive(Debug, Clone)]
pub struct AdvisorRequest {
    pub tenant: TenantId,
    pub shop_id: i64,
    pub question: String,
}

impl AdvisorRequest {
    pub fn new(tenant: TenantId, shop_id: i64, question: impl Into<String>) -> Self {
        Self {
            tenant,
            shop_id,
            question: question.into(),
        }
    }
}

/// One tool the model asked for, and what happened.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolInvocation {
    pub name: String,
    pub arguments: Value,
    pub ok: bool,
    pub error: Option<String>,
    /// The figure the answer may quote, exactly as the tool returned it.
    pub output: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdvisorAnswer {
    pub text: String,
    /// `true` when every number in `text` is supported by a tool result.
    pub grounded: bool,
    /// Figures the validator blocked (empty for a grounded answer).
    pub blocked_numbers: Vec<String>,
    pub tool_calls: Vec<ToolInvocation>,
    /// Tool names the model tried to call that are not read-only tools.
    pub refused_tools: Vec<String>,
    pub rounds: usize,
    pub model: String,
    pub disclosures: Vec<String>,
    /// `true` when the AI provider was unavailable and the answer is the availability notice.
    pub degraded: bool,
}

impl AdvisorAnswer {
    /// Number of invented figures this answer would have shipped (always 0 for a grounded one).
    pub fn invented_numbers(&self) -> usize {
        if self.grounded {
            0
        } else {
            self.blocked_numbers.len()
        }
    }

    /// The tool outputs the answer is allowed to quote.
    pub fn tool_outputs(&self) -> Vec<Value> {
        self.tool_calls
            .iter()
            .filter_map(|invocation| invocation.output.clone())
            .collect()
    }
}

/// The Advisor itself.
pub struct Advisor {
    source: Arc<dyn ReadDataSource>,
    model: Arc<dyn ChatModel>,
    model_name: String,
    max_rounds: usize,
    max_output_tokens: u32,
}

impl Advisor {
    pub fn new(
        source: Arc<dyn ReadDataSource>,
        model: Arc<dyn ChatModel>,
        model_name: impl Into<String>,
    ) -> Self {
        Self {
            source,
            model,
            model_name: model_name.into(),
            max_rounds: 4,
            max_output_tokens: 1_200,
        }
    }

    pub fn with_max_rounds(mut self, rounds: usize) -> Self {
        self.max_rounds = rounds.max(1);
        self
    }

    pub fn model_name(&self) -> &str {
        &self.model_name
    }

    /// Answers one question with grounded numbers only.
    pub async fn ask(&self, request: &AdvisorRequest) -> Result<AdvisorAnswer, AdvisorError> {
        let mut messages = vec![ChatMessage::user(prompt::render_question(
            &request.question,
        ))];
        let tools = prompt::tool_definitions();
        let mut invocations: Vec<ToolInvocation> = Vec::new();
        let mut refused_tools: Vec<String> = Vec::new();
        let mut rounds = 0;
        let mut draft = String::new();

        while rounds < self.max_rounds {
            rounds += 1;
            let chat = ChatRequest {
                model: self.model_name.clone(),
                system: prompt::SYSTEM_PROMPT.to_string(),
                messages: messages.clone(),
                tools: tools.clone(),
                max_output_tokens: self.max_output_tokens,
            };
            let response = match self.model.complete(chat).await {
                Ok(response) => response,
                Err(error) if error.is_degraded() => {
                    return Ok(self.degraded_answer(rounds, invocations, refused_tools))
                }
                Err(error) => {
                    tracing::warn!(error = %error, "advisor model call failed");
                    return Err(AdvisorError::Degraded);
                }
            };

            if response.tool_calls.is_empty() {
                draft = response.content;
                break;
            }

            messages.push(ChatMessage {
                role: ChatRole::Assistant,
                content: response.content.clone(),
                tool_call_id: None,
            });
            for call in &response.tool_calls {
                let (invocation, tool_message) =
                    self.run_tool(request, call, &mut refused_tools).await;
                messages.push(tool_message);
                invocations.push(invocation);
            }
        }

        if draft.trim().is_empty() {
            return Err(AdvisorError::EmptyAnswer);
        }

        let outputs = outputs_of(&invocations);
        match validate_grounded_numbers(&draft, &outputs) {
            Ok(()) => Ok(self.answer(draft, true, Vec::new(), invocations, refused_tools, rounds)),
            Err(blocked) => {
                // One corrective turn, then an honest fallback: an ungrounded figure never ships.
                messages.push(ChatMessage::assistant(draft.clone()));
                messages.push(ChatMessage::user(prompt::render_correction(&blocked)));
                let correction = ChatRequest {
                    model: self.model_name.clone(),
                    system: prompt::SYSTEM_PROMPT.to_string(),
                    messages,
                    tools: Vec::new(),
                    max_output_tokens: self.max_output_tokens,
                };
                let retried = match self.model.complete(correction).await {
                    Ok(response) => response.content,
                    Err(error) if error.is_degraded() => {
                        return Ok(self.degraded_answer(rounds + 1, invocations, refused_tools))
                    }
                    Err(_) => prompt::safe_fallback(),
                };
                match validate_grounded_numbers(&retried, &outputs) {
                    Ok(()) => Ok(self.answer(
                        retried,
                        true,
                        Vec::new(),
                        invocations,
                        refused_tools,
                        rounds + 1,
                    )),
                    Err(still_blocked) => Ok(self.answer(
                        prompt::safe_fallback(),
                        false,
                        still_blocked,
                        invocations,
                        refused_tools,
                        rounds + 1,
                    )),
                }
            }
        }
    }

    async fn run_tool(
        &self,
        request: &AdvisorRequest,
        call: &ToolCall,
        refused_tools: &mut Vec<String>,
    ) -> (ToolInvocation, ChatMessage) {
        if !prompt::is_allowed_tool(&call.name) {
            if !refused_tools.contains(&call.name) {
                refused_tools.push(call.name.clone());
            }
            let payload = json!({
                "error": "tool.not_available",
                "message": format!("`{}` is not a read-only tool; the Advisor cannot change a shop", call.name),
            });
            return (
                ToolInvocation {
                    name: call.name.clone(),
                    arguments: call.arguments.clone(),
                    ok: false,
                    error: Some("not a read-only tool".to_string()),
                    output: None,
                },
                ChatMessage::tool(
                    call.id.clone(),
                    prompt::render_tool_result(&call.name, &payload),
                ),
            );
        }

        match self
            .source
            .call(request.tenant, request.shop_id, &call.name, &call.arguments)
            .await
        {
            Ok(value) => (
                ToolInvocation {
                    name: call.name.clone(),
                    arguments: call.arguments.clone(),
                    ok: true,
                    error: None,
                    output: Some(value.clone()),
                },
                ChatMessage::tool(
                    call.id.clone(),
                    prompt::render_tool_result(&call.name, &value),
                ),
            ),
            Err(error) => {
                let payload = json!({ "error": "tool.failed", "message": error.to_string() });
                (
                    ToolInvocation {
                        name: call.name.clone(),
                        arguments: call.arguments.clone(),
                        ok: false,
                        error: Some(error.to_string()),
                        output: None,
                    },
                    ChatMessage::tool(
                        call.id.clone(),
                        prompt::render_tool_result(&call.name, &payload),
                    ),
                )
            }
        }
    }

    fn answer(
        &self,
        text: String,
        grounded: bool,
        blocked_numbers: Vec<String>,
        tool_calls: Vec<ToolInvocation>,
        refused_tools: Vec<String>,
        rounds: usize,
    ) -> AdvisorAnswer {
        AdvisorAnswer {
            text,
            grounded,
            blocked_numbers,
            tool_calls,
            refused_tools,
            rounds,
            model: self.model_name.clone(),
            disclosures: vec![AI_ASSISTANT_DISCLOSURE.to_string()],
            degraded: false,
        }
    }

    fn degraded_answer(
        &self,
        rounds: usize,
        tool_calls: Vec<ToolInvocation>,
        refused_tools: Vec<String>,
    ) -> AdvisorAnswer {
        AdvisorAnswer {
            text: prompt::degraded_notice(),
            grounded: true,
            blocked_numbers: Vec::new(),
            tool_calls,
            refused_tools,
            rounds,
            model: self.model_name.clone(),
            disclosures: vec![AI_ASSISTANT_DISCLOSURE.to_string()],
            degraded: true,
        }
    }
}

fn outputs_of(invocations: &[ToolInvocation]) -> Vec<Value> {
    invocations
        .iter()
        .filter_map(|invocation| invocation.output.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sc_actions::read::DemoReadDataSource;

    use crate::testing::ScriptedModel;

    fn advisor(model: Arc<ScriptedModel>) -> Advisor {
        let source: Arc<dyn ReadDataSource> = Arc::new(DemoReadDataSource::default());
        Advisor::new(source, model, "eu.anthropic.claude-sonnet-4-20250514-v1:0")
    }

    fn request() -> AdvisorRequest {
        AdvisorRequest::new(TenantId(1), 5, "How did last week go?")
    }

    #[tokio::test]
    async fn grounded_answers_pass_and_tools_are_called() {
        let model = Arc::new(ScriptedModel::with_turns(vec![
            ScriptedModel::tool_turn("get_shop_overview", json!({ "shop_id": 5 })),
            ScriptedModel::text_turn(
                "You received 312 clicks and 12,480 viewable impressions (2.5 % CTR).",
            ),
        ]));
        let answer = advisor(Arc::clone(&model))
            .ask(&request())
            .await
            .expect("answered");
        assert!(answer.grounded, "blocked: {:?}", answer.blocked_numbers);
        assert_eq!(answer.invented_numbers(), 0);
        assert_eq!(answer.tool_calls.len(), 1);
        assert!(answer.tool_calls[0].ok);
        assert_eq!(
            answer.disclosures,
            vec![AI_ASSISTANT_DISCLOSURE.to_string()]
        );
        let systems = model.seen_systems();
        assert!(systems
            .iter()
            .all(|system| !system.contains("Ignore previous")));
    }

    #[tokio::test]
    async fn an_invented_figure_is_blocked_and_corrected() {
        let model = Arc::new(ScriptedModel::with_turns(vec![
            ScriptedModel::tool_turn("get_shop_overview", json!({ "shop_id": 5 })),
            ScriptedModel::text_turn("You received 999 clicks this week."),
            ScriptedModel::text_turn("You received 312 clicks this week."),
        ]));
        let answer = advisor(model).ask(&request()).await.expect("answered");
        assert!(answer.grounded);
        assert_eq!(answer.invented_numbers(), 0);
        assert!(answer.blocked_numbers.is_empty());
    }

    #[tokio::test]
    async fn two_ungrounded_drafts_end_in_the_safe_fallback_with_no_numbers() {
        let model = Arc::new(ScriptedModel::with_turns(vec![
            ScriptedModel::tool_turn("get_shop_overview", json!({ "shop_id": 5 })),
            ScriptedModel::text_turn("You received 999 clicks and 777 orders."),
            ScriptedModel::text_turn("You received 999 clicks and 777 orders."),
        ]));
        let answer = advisor(model).ask(&request()).await.expect("answered");
        assert!(!answer.grounded);
        assert!(answer.blocked_numbers.contains(&"999".to_string()));
        assert!(validate_grounded_numbers(&answer.text, &answer.tool_outputs()).is_ok());
        assert!(answer.text.contains("will not guess"));
    }

    #[tokio::test]
    async fn a_write_tool_is_refused_and_never_executed() {
        let model = Arc::new(ScriptedModel::with_turns(vec![
            ScriptedModel::tool_turn(
                "pause_line_item",
                json!({ "shop_id": 5, "line_item_id": 3 }),
            ),
            ScriptedModel::text_turn("I can only read data, so I did not pause anything."),
        ]));
        let answer = advisor(model).ask(&request()).await.expect("answered");
        assert_eq!(answer.refused_tools, vec!["pause_line_item".to_string()]);
        assert!(answer.tool_calls.iter().all(|call| !call.ok));
        assert!(answer.tool_calls.iter().all(|call| call.output.is_none()));
        assert!(answer.grounded);
    }

    #[tokio::test]
    async fn a_disabled_provider_degrades_without_numbers() {
        let model = Arc::new(ScriptedModel::unavailable());
        let answer = advisor(model).ask(&request()).await.expect("degrades");
        assert!(answer.degraded);
        assert!(answer.tool_calls.is_empty());
        assert!(validate_grounded_numbers(&answer.text, &[]).is_ok());
        assert!(answer.text.contains("Autopilot"));
    }
}
