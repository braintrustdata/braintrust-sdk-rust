//! Parsing of OpenAI Chat Completions chunks.
use serde::Deserialize;
use serde_json::Value;

/// OpenAI-style streaming chunk structure for deserialization.
#[derive(Debug, Clone, Deserialize)]
pub(super) struct StreamChunk {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub choices: Vec<StreamChoice>,
    #[serde(default)]
    pub usage: Option<Value>,
}

/// Delta from a streaming chunk.
#[derive(Debug, Clone, Default, Deserialize)]
pub(super) struct StreamDelta {
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub reasoning_content: Option<String>,
    #[serde(default)]
    pub refusal: Option<String>,
    #[serde(default)]
    pub tool_calls: Option<Vec<StreamToolCall>>,
}

/// A partial tool call from a streaming delta.
#[derive(Debug, Clone, Default, Deserialize)]
pub(super) struct StreamToolCall {
    #[serde(default)]
    pub index: Option<usize>,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    #[serde(rename = "type")]
    pub call_type: Option<String>,
    #[serde(default)]
    pub function: Option<StreamFunctionCall>,
}

/// A partial function call from a streaming delta.
#[derive(Debug, Clone, Default, Deserialize)]
pub(super) struct StreamFunctionCall {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub arguments: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct StreamChoice {
    #[serde(default)]
    pub index: usize,
    #[serde(default)]
    pub delta: Option<StreamDelta>,
    #[serde(default)]
    pub finish_reason: Option<String>,
}
