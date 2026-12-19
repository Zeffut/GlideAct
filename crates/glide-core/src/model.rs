//! Vendor-neutral chat + tool-calling interface ("System 2", the planner).
//!
//! Implemented by `glide-models` for Anthropic, OpenAI and every
//! OpenAI-compatible server (OpenRouter, Groq, Together, Ollama, vLLM, LM Studio,
//! Gemini's OpenAI endpoint...).

use crate::Result;
use async_trait::async_trait;
use futures::stream::BoxStream;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    Text {
        text: String,
    },
    /// Base64-encoded image.
    Image {
        media_type: String,
        data_b64: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        tool_use_id: String,
        content: String,
        #[serde(default)]
        is_error: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: Role,
    pub content: Vec<ContentPart>,
}

impl ChatMessage {
    pub fn user_text(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: vec![ContentPart::Text { text: text.into() }],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema of the tool input.
    pub input_schema: Value,
}

#[derive(Debug, Clone, Default)]
pub struct ModelRequest {
    pub system: String,
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolSpec>,
    pub max_tokens: u32,
    pub temperature: Option<f32>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    Other(String),
}

/// Streaming events. Providers must emit [`ModelEvent::ToolCall`] as soon as a
/// tool call's arguments are complete — not at the end of the response — so
/// the agent can start executing the first action while the model is still
/// generating the next ones.
#[derive(Debug, Clone, PartialEq)]
pub enum ModelEvent {
    TextDelta(String),
    ToolCall {
        id: String,
        name: String,
        input: Value,
    },
    Done {
        usage: Usage,
        stop_reason: StopReason,
    },
}

#[async_trait]
pub trait LanguageModel: Send + Sync {
    /// Human-readable id, e.g. `anthropic/claude-sonnet-5-5`.
    fn id(&self) -> &str;

    /// Whether images can be sent to this model.
    fn supports_vision(&self) -> bool;

    /// Start a streaming completion.
    async fn stream(&self, req: ModelRequest) -> Result<BoxStream<'static, Result<ModelEvent>>>;

    /// Open the HTTP connection ahead of time (TLS + HTTP/2 handshake) so the
    /// first real request does not pay for it. Called when the hotkey is pressed.
    async fn warm_up(&self) {}
}
