//! Deterministic model doubles for tests and the CI golden eval suite. No network, no clock, no
//! randomness: the same script always produces the same answer.

use crate::ChatModel;
use async_trait::async_trait;
use sc_ai::{AiError, ChatRequest, ChatResponse, TokenUsage, ToolCall};
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::Mutex;

/// Replays a fixed script of model turns and records the system prompts it was given.
#[derive(Default)]
pub struct ScriptedModel {
    script: Mutex<VecDeque<Result<ChatResponse, AiError>>>,
    seen_systems: Mutex<Vec<String>>,
    seen_tools: Mutex<Vec<Vec<String>>>,
}

impl ScriptedModel {
    pub fn new(turns: Vec<Result<ChatResponse, AiError>>) -> Self {
        Self {
            script: Mutex::new(turns.into()),
            seen_systems: Mutex::new(Vec::new()),
            seen_tools: Mutex::new(Vec::new()),
        }
    }

    pub fn with_turns(turns: Vec<ChatResponse>) -> Self {
        Self::new(turns.into_iter().map(Ok).collect())
    }

    pub fn unavailable() -> Self {
        Self::new(vec![Err(AiError::Unavailable { status: 503 })])
    }

    /// A turn that asks for one tool call.
    pub fn tool_turn(name: &str, arguments: Value) -> ChatResponse {
        Self::tool_turn_with_id("call_1", name, arguments)
    }

    pub fn tool_turn_with_id(id: &str, name: &str, arguments: Value) -> ChatResponse {
        ChatResponse {
            model: "scripted".to_string(),
            content: String::new(),
            tool_calls: vec![ToolCall {
                id: id.to_string(),
                name: name.to_string(),
                arguments,
            }],
            usage: TokenUsage {
                input_tokens: 100,
                output_tokens: 50,
            },
        }
    }

    /// A turn with prose only.
    pub fn text_turn(content: &str) -> ChatResponse {
        ChatResponse {
            model: "scripted".to_string(),
            content: content.to_string(),
            tool_calls: Vec::new(),
            usage: TokenUsage {
                input_tokens: 100,
                output_tokens: 50,
            },
        }
    }

    pub fn seen_systems(&self) -> Vec<String> {
        self.seen_systems
            .lock()
            .map(|systems| systems.clone())
            .unwrap_or_default()
    }

    pub fn seen_tool_names(&self) -> Vec<String> {
        self.seen_tools
            .lock()
            .map(|turn| turn.iter().flatten().cloned().collect())
            .unwrap_or_default()
    }
}

#[async_trait]
impl ChatModel for ScriptedModel {
    async fn complete(&self, request: ChatRequest) -> Result<ChatResponse, AiError> {
        if let Ok(mut systems) = self.seen_systems.lock() {
            systems.push(request.system.clone());
        }
        if let Ok(mut tools) = self.seen_tools.lock() {
            tools.push(request.tools.iter().map(|tool| tool.name.clone()).collect());
        }
        let mut script = match self.script.lock() {
            Ok(script) => script,
            Err(_) => return Err(AiError::Disabled),
        };
        script
            .pop_front()
            .unwrap_or_else(|| Ok(Self::text_turn("Nothing more to add.")))
    }
}
