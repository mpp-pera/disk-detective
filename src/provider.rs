//! Picks the right adapter for a model. The model's name decides.

use anyhow::Result;

use crate::claude::ClaudeConversation;
use crate::gemini::GeminiConversation;
use crate::model::{Conversation, Effort, Input, Reply, ToolSpec};

pub enum AnyConversation {
    Claude(Box<ClaudeConversation>),
    Gemini(Box<GeminiConversation>),
}

pub fn connect(
    model: &str,
    system_prompt: &str,
    tools: Vec<ToolSpec>,
    effort: Effort,
) -> Result<AnyConversation> {
    Ok(if is_gemini(model) {
        let conversation = GeminiConversation::new(model, system_prompt, tools, effort)?;
        AnyConversation::Gemini(Box::new(conversation))
    } else {
        let conversation = ClaudeConversation::new(model, system_prompt, tools, effort)?;
        AnyConversation::Claude(Box::new(conversation))
    })
}

/// A cheap model from the same provider, so that one API key is enough.
pub fn cheap_model(decider: &str) -> &'static str {
    if is_gemini(decider) {
        "gemini-3.5-flash-lite"
    } else {
        "claude-haiku-5-5"
    }
}

fn is_gemini(model: &str) -> bool {
    model.starts_with("gemini-")
}

impl Conversation for AnyConversation {
    async fn send(&mut self, input: Input) -> Result<Reply> {
        match self {
            Self::Claude(conversation) => conversation.send(input).await,
            Self::Gemini(conversation) => conversation.send(input).await,
        }
    }
}
