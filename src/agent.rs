//! The agent loop: ask the model, run the tools it asks for, repeat.

use std::io::Write;
use std::time::Instant;

use anyhow::{Result, bail};
use serde_json::json;

use crate::log::Log;
use crate::model::{Action, Conversation, Input, ToolCall, ToolResult};
use crate::{status, tools};

/// Stops a confused model from running, and costing money, forever.
const MAX_STEPS: usize = 20;

pub trait ToolRunner {
    /// A tool that fails is not an error here: the result says so instead.
    async fn run(&mut self, call: &ToolCall, log: &mut Log<impl Write>) -> Result<ToolResult>;
}

pub async fn run(
    conversation: &mut impl Conversation,
    runner: &mut impl ToolRunner,
    question: &str,
    log: &mut Log<impl Write>,
) -> Result<String> {
    log.write("question", json!({"text": question}))?;
    let mut input = Input::Question(question.to_string());
    status::update("Sending your question to the decider");

    for step in 1..=MAX_STEPS {
        let reply = conversation.send(input).await?;
        status::detail(format!(
            "[step {step}] {} tokens in, {} out",
            reply.input_tokens, reply.output_tokens
        ));
        log.count_tokens("decider", &reply);
        let mut entry = json!({
            "step": step,
            "input_tokens": reply.input_tokens,
            "output_tokens": reply.output_tokens,
        });
        match &reply.action {
            Action::Answer(text) => entry["answer"] = json!(text),
            Action::CallTools(calls) => {
                entry["tool_calls"] = calls
                    .iter()
                    .map(|call| json!({"id": call.id, "name": call.name, "input": call.input}))
                    .collect();
            }
        }
        log.write("reply", entry)?;

        match reply.action {
            Action::Answer(text) => return Ok(text),
            Action::CallTools(calls) => {
                let mut results = Vec::new();
                for call in &calls {
                    status::detail(format!("[step {step}] tool: {}({})", call.name, call.input));
                    status::update(tools::describe(call));
                    let started = Instant::now();
                    let result = runner.run(call, log).await?;
                    log.write(
                        "tool_result",
                        json!({
                            "step": step,
                            "call_id": result.call_id,
                            "content": result.content,
                            "is_error": result.is_error,
                            "seconds": started.elapsed().as_secs_f64(),
                        }),
                    )?;
                    results.push(result);
                }
                status::update(match results.len() {
                    1 => "Sending the result to the decider".to_string(),
                    count => format!("Sending {count} results to the decider"),
                });
                input = Input::ToolResults(results);
            }
        }
    }
    bail!("no answer after {MAX_STEPS} steps")
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;
    use crate::model::Reply;

    /// A pretend model that follows a script and records what it was sent.
    struct Script {
        actions: Vec<Action>,
        received: Vec<Input>,
    }

    impl Conversation for Script {
        async fn send(&mut self, input: Input) -> Result<Reply> {
            self.received.push(input);
            // The last action repeats forever.
            let index = self.received.len().min(self.actions.len()) - 1;
            Ok(Reply {
                action: self.actions[index].clone(),
                input_tokens: 0,
                output_tokens: 0,
            })
        }
    }

    fn ask_for_tool() -> Action {
        Action::CallTools(vec![ToolCall {
            id: "a".into(),
            name: "look".into(),
            input: json!({}),
        }])
    }

    struct FakeTools;

    impl ToolRunner for FakeTools {
        async fn run(&mut self, call: &ToolCall, _: &mut Log<impl Write>) -> Result<ToolResult> {
            Ok(ToolResult {
                call_id: call.id.clone(),
                content: "seen".into(),
                is_error: false,
            })
        }
    }

    #[tokio::test]
    async fn passes_tool_results_back_and_returns_the_answer() {
        let mut model = Script {
            actions: vec![ask_for_tool(), Action::Answer("done".into())],
            received: vec![],
        };
        let mut lines = Vec::new();
        let answer = run(
            &mut model,
            &mut FakeTools,
            "hello",
            &mut Log::new(&mut lines),
        )
        .await
        .unwrap();

        assert_eq!(answer, "done");
        assert_eq!(model.received[0], Input::Question("hello".into()));
        let expected = ToolResult {
            call_id: "a".into(),
            content: "seen".into(),
            is_error: false,
        };
        assert_eq!(model.received[1], Input::ToolResults(vec![expected]));

        let log: Vec<Value> = String::from_utf8(lines)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let events: Vec<_> = log.iter().map(|entry| &entry["event"]).collect();
        assert_eq!(events, ["question", "reply", "tool_result", "reply"]);
        assert_eq!(log[1]["tool_calls"][0]["name"], "look");
        assert_eq!(log[2]["content"], "seen");
        assert_eq!(log[3]["answer"], "done");
    }

    #[tokio::test]
    async fn gives_up_after_the_step_limit() {
        let mut model = Script {
            actions: vec![ask_for_tool()],
            received: vec![],
        };
        let mut log = Log::new(std::io::sink());
        let result = run(&mut model, &mut FakeTools, "hello", &mut log).await;
        assert!(result.is_err());
        assert_eq!(model.received.len(), MAX_STEPS);
    }
}
