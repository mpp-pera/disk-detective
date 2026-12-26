//! The only file that uses the Anthropic SDK. If the SDK changes, this is the
//! file to edit.

use anthropic::Client;
use anthropic::types::messages::{
    ContentBlock, EffortLevel, MessageCreateParams, MessageParam, OutputConfig, StopReason,
    ThinkingConfigAdaptive, Tool, ToolInputSchema, ToolResultBlockParam,
};
use anyhow::{Context, Result, bail};

use crate::model::{Action, Conversation, Effort, Input, Reply, ToolCall, ToolSpec};

const MAX_OUTPUT_TOKENS: i64 = 16_000;

pub struct ClaudeConversation {
    client: Client,
    /// Settings plus every message so far. The API has no memory of its own,
    /// so the whole conversation is sent on every call.
    params: MessageCreateParams,
}

impl ClaudeConversation {
    pub fn new(
        model: &str,
        system_prompt: &str,
        tools: Vec<ToolSpec>,
        effort: Effort,
    ) -> Result<Self> {
        let client = Client::from_env().context("could not set up the Claude client")?;
        Self::with_client(client, model, system_prompt, tools, effort)
    }

    fn with_client(
        client: Client,
        model: &str,
        system_prompt: &str,
        tools: Vec<ToolSpec>,
        effort: Effort,
    ) -> Result<Self> {
        let effort = match effort {
            Effort::Low => EffortLevel::Low,
            Effort::Medium => EffortLevel::Medium,
        };
        let no_messages: [MessageParam; 0] = [];
        let mut params = MessageCreateParams::new(model, no_messages, MAX_OUTPUT_TOKENS)
            .system(system_prompt)
            .thinking(ThinkingConfigAdaptive::new())
            .output_config(OutputConfig::new().effort(effort));
        for tool in tools {
            let schema = ToolInputSchema::try_from(tool.input_schema)
                .with_context(|| format!("bad input schema for tool {}", tool.name))?;
            params = params.add_tool(Tool::new(tool.name, schema).description(tool.description));
        }
        Ok(Self { client, params })
    }
}

impl Conversation for ClaudeConversation {
    async fn send(&mut self, input: Input) -> Result<Reply> {
        let message = match input {
            Input::Question(text) => MessageParam::user(text),
            Input::ToolResults(results) => {
                let blocks: Vec<_> = results
                    .into_iter()
                    .map(|result| {
                        ToolResultBlockParam::new(result.call_id)
                            .content(result.content)
                            .is_error(result.is_error)
                    })
                    .collect();
                MessageParam::user(blocks)
            }
        };
        self.params = self.params.clone().add_message(message);

        let mut reply = self
            .client
            .messages()
            .create(&self.params)
            .await
            .context("the call to Claude failed")?;

        let action = match &reply.stop_reason {
            Some(StopReason::ToolUse) => Action::CallTools(
                reply
                    .tool_uses()
                    .map(|call| ToolCall {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        input: call.input.clone(),
                    })
                    .collect(),
            ),
            Some(StopReason::EndTurn) => Action::Answer(reply.text()),
            // For example the reply was refused or cut off. Any tool call in it
            // may be incomplete, so don't act on it.
            other => bail!("the model stopped unexpectedly: {other:?}"),
        };
        let (input_tokens, output_tokens) = (reply.usage.input_tokens, reply.usage.output_tokens);

        // The API rejects empty text blocks when the reply is sent back.
        reply
            .content
            .retain(|block| !matches!(block, ContentBlock::Text(text) if text.text.is_empty()));
        self.params = self.params.clone().add_message(reply);

        Ok(Reply {
            action,
            input_tokens,
            output_tokens,
        })
    }
}

#[cfg(test)]
mod tests {
    use anthropic::transport::mock::MockHttpClient;
    use anthropic::types::messages::{Message, ToolUseBlockParam};
    use serde_json::json;

    use super::*;
    use crate::model::ToolResult;

    fn conversation(api: &MockHttpClient) -> ClaudeConversation {
        let tool = ToolSpec {
            name: "disk_overview",
            description: "Disk space",
            input_schema: json!({"type": "object", "properties": {}}),
        };
        ClaudeConversation::with_client(
            api.client(),
            "test-model",
            "Be brief.",
            vec![tool],
            Effort::Low,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn sends_the_whole_conversation_with_the_tool_result() {
        let api = MockHttpClient::new();
        let call = ToolUseBlockParam::builder()
            .id("call_1")
            .name("disk_overview")
            .input(json!({}))
            .build();
        api.push_message(Message::mock([call]));
        api.push_message(Message::mock("Half full."));
        let mut conversation = conversation(&api);

        let first = conversation
            .send(Input::Question("How full?".into()))
            .await
            .unwrap();
        assert_eq!(
            first.action,
            Action::CallTools(vec![ToolCall {
                id: "call_1".into(),
                name: "disk_overview".into(),
                input: json!({}),
            }])
        );

        let second = conversation
            .send(Input::ToolResults(vec![ToolResult {
                call_id: "call_1".into(),
                content: "50%".into(),
                is_error: true,
            }]))
            .await
            .unwrap();
        assert_eq!(second.action, Action::Answer("Half full.".into()));

        let request = api.last_request().json();
        assert_eq!(request["model"], "test-model");
        assert_eq!(request["tools"][0]["name"], "disk_overview");
        let messages = request["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3); // question, tool call, tool result
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[2]["content"][0]["tool_use_id"], "call_1");
        assert_eq!(messages[2]["content"][0]["is_error"], true);
    }

    #[tokio::test]
    async fn a_cut_off_reply_is_an_error() {
        let api = MockHttpClient::new();
        let mut cut_off = Message::mock("The disk is");
        cut_off.stop_reason = Some(StopReason::MaxTokens);
        api.push_message(cut_off);

        let result = conversation(&api).send(Input::Question("?".into())).await;
        assert!(result.is_err());
    }
}
