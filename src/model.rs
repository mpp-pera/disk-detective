//! Our own words for talking to a model. Nothing here knows about any SDK.

use anyhow::Result;
use serde_json::Value;

/// Tells the model that a tool exists, when to use it and what input it takes.
pub struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    /// JSON Schema for the tool's input.
    pub input_schema: Value,
}

/// The model asking us to run a tool.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub input: Value,
}

/// Our answer to one `ToolCall`. Failures go back to the model too.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolResult {
    pub call_id: String,
    pub content: String,
    pub is_error: bool,
}

/// How hard the model should think. More costs more tokens.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Effort {
    Low,
    Medium,
}

/// What we send to the model.
#[derive(Clone, Debug, PartialEq)]
pub enum Input {
    Question(String),
    ToolResults(Vec<ToolResult>),
}

/// What the model wants to happen next.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    CallTools(Vec<ToolCall>),
    Answer(String),
}

pub struct Reply {
    pub action: Action,
    pub input_tokens: i64,
    pub output_tokens: i64,
}

/// A conversation with a model. The implementation remembers earlier messages,
/// so callers send only what is new.
pub trait Conversation {
    async fn send(&mut self, input: Input) -> Result<Reply>;
}
