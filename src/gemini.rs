//! The only file that knows about the Gemini API. Google has no official Rust
//! SDK, so this sends plain JSON over HTTP to the `generateContent` endpoint.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::{Client, redirect};
use serde_json::{Value, json};

use crate::model::{Action, Conversation, Effort, Input, Reply, ToolCall, ToolResult, ToolSpec};
use crate::status;

const API_URL: &str = "https://generativelanguage.googleapis.com";
/// Includes the model's thinking.
const MAX_OUTPUT_TOKENS: i64 = 16_000;
const TIMEOUT: Duration = Duration::from_secs(600);
/// Limits per minute clear up within this. A daily limit doesn't, so give up.
const MAX_DELAY: Duration = Duration::from_secs(60);
const MAX_TRIES: u32 = 5;

pub struct GeminiConversation {
    client: Client,
    url: String,
    api_key: String,
    /// Settings plus every message so far. The API has no memory of its own,
    /// so the whole conversation is sent on every call.
    request: Value,
    /// The tool calls in the latest reply. Gemini wants the tool's name with
    /// each result, and our `ToolResult` only has the call's id.
    pending: Vec<PendingCall>,
}

struct PendingCall {
    call: ToolCall,
    /// Gemini may leave the id out. Then we make one up for our own use, and
    /// must not send it back.
    id_is_ours: bool,
}

impl GeminiConversation {
    pub fn new(
        model: &str,
        system_prompt: &str,
        tools: Vec<ToolSpec>,
        effort: Effort,
    ) -> Result<Self> {
        let api_key = std::env::var("AOS_GEMINI_KEY")
            .context("could not set up the Gemini client: AOS_GEMINI_KEY is not set")?;
        Self::with_url(API_URL, api_key, model, system_prompt, tools, effort)
    }

    fn with_url(
        api_url: &str,
        api_key: String,
        model: &str,
        system_prompt: &str,
        tools: Vec<ToolSpec>,
        effort: Effort,
    ) -> Result<Self> {
        let thinking_level = match effort {
            Effort::Low => "LOW",
            Effort::Medium => "MEDIUM",
        };
        let client = Client::builder()
            .timeout(TIMEOUT)
            // A redirect could carry the API key to another host.
            .redirect(redirect::Policy::none())
            .build()
            .context("could not set up the Gemini client")?;

        let mut request = json!({
            "systemInstruction": {"parts": [{"text": system_prompt}]},
            "contents": [],
            "generationConfig": {
                "maxOutputTokens": MAX_OUTPUT_TOKENS,
                "thinkingConfig": {"thinkingLevel": thinking_level},
            },
        });
        if !tools.is_empty() {
            let declarations: Vec<Value> = tools
                .into_iter()
                .map(|tool| {
                    json!({
                        "name": tool.name,
                        "description": tool.description,
                        "parametersJsonSchema": tool.input_schema,
                    })
                })
                .collect();
            request["tools"] = json!([{"functionDeclarations": declarations}]);
        }

        Ok(Self {
            client,
            url: format!("{api_url}/v1beta/models/{model}:generateContent"),
            api_key,
            request,
            pending: Vec::new(),
        })
    }

    fn add_message(&mut self, message: Value) {
        self.request["contents"]
            .as_array_mut()
            .expect("contents is created as an array")
            .push(message);
    }

    fn tool_result_part(&self, result: ToolResult) -> Result<Value> {
        let pending = self
            .pending
            .iter()
            .find(|pending| pending.call.id == result.call_id)
            .with_context(|| format!("no tool call has the id {}", result.call_id))?;
        let key = if result.is_error { "error" } else { "output" };
        let mut response = json!({
            "name": pending.call.name,
            "response": {key: result.content},
        });
        if !pending.id_is_ours {
            response["id"] = json!(result.call_id);
        }
        Ok(json!({"functionResponse": response}))
    }

    async fn call_api(&self) -> Result<Value> {
        let mut tries = 1;
        loop {
            let response = self
                .client
                .post(&self.url)
                .header("x-goog-api-key", &self.api_key)
                .json(&self.request)
                .send()
                .await
                .context("the call to Gemini failed")?;
            let status = response.status();
            let body = response
                .text()
                .await
                .context("could not read Gemini's reply")?;
            if status.is_success() {
                return serde_json::from_str(&body).context("Gemini's reply was not valid JSON");
            }

            let error = serde_json::from_str::<Value>(&body).unwrap_or_default();
            match retry_delay(status.as_u16(), &error, tries) {
                Some(delay) if tries < MAX_TRIES && delay <= MAX_DELAY => {
                    let seconds = delay.as_secs();
                    status::detail(format!("[gemini] {status}, trying again in {seconds} s"));
                    status::update(format!("Gemini is busy, trying again in {seconds} s"));
                    tokio::time::sleep(delay).await;
                    tries += 1;
                }
                _ => {
                    let message = error["error"]["message"].as_str().unwrap_or(&body);
                    bail!("the call to Gemini failed: {status}: {}", message.trim());
                }
            }
        }
    }
}

/// How long to wait before trying again, or None if that won't help.
fn retry_delay(status: u16, error: &Value, tries: u32) -> Option<Duration> {
    match status {
        // Over a limit. Google says when to come back, in the form "11s".
        429 => error["error"]["details"]
            .as_array()?
            .iter()
            .find_map(|detail| detail["retryDelay"].as_str())
            .and_then(|delay| delay.strip_suffix('s')?.parse().ok())
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok()),
        500 | 503 => Some(Duration::from_secs(2_u64.pow(tries))),
        _ => None,
    }
}

impl Conversation for GeminiConversation {
    async fn send(&mut self, input: Input) -> Result<Reply> {
        let parts = match input {
            Input::Question(text) => vec![json!({"text": text})],
            Input::ToolResults(results) => results
                .into_iter()
                .map(|result| self.tool_result_part(result))
                .collect::<Result<_>>()?,
        };
        self.add_message(json!({"role": "user", "parts": parts}));

        let mut reply = self.call_api().await?;

        if let Some(reason) = reply["promptFeedback"]["blockReason"].as_str() {
            bail!("Gemini blocked the prompt: {reason}");
        }
        let candidate = &mut reply["candidates"][0];
        // For example the reply was refused or cut off. Any tool call in it
        // may be incomplete, so don't act on it.
        if candidate["finishReason"] != "STOP" {
            bail!(
                "the model stopped unexpectedly: {} {}",
                candidate["finishReason"],
                candidate["finishMessage"].as_str().unwrap_or_default()
            );
        }
        let content = candidate["content"].take();

        let (calls, text) = read_parts(&content)?;
        // Unlike Claude, Gemini gives the same stop reason for tool calls and
        // answers, so look at what the reply contains.
        let action = if !calls.is_empty() {
            Action::CallTools(calls.iter().map(|pending| pending.call.clone()).collect())
        } else if !text.is_empty() {
            Action::Answer(text)
        } else {
            bail!("the model sent an empty reply");
        };
        self.pending = calls;

        // Sent back exactly as received: it holds thought signatures, which
        // the API checks.
        self.add_message(content);

        let usage = &reply["usageMetadata"];
        let tokens = |field: &str| usage[field].as_i64().unwrap_or(0);
        Ok(Reply {
            action,
            input_tokens: tokens("promptTokenCount"),
            // Thinking is counted separately, but is output too.
            output_tokens: tokens("candidatesTokenCount") + tokens("thoughtsTokenCount"),
        })
    }
}

/// Splits a reply into its tool calls and its text, leaving out any thoughts.
fn read_parts(content: &Value) -> Result<(Vec<PendingCall>, String)> {
    let mut calls = Vec::new();
    let mut text = String::new();
    for part in content["parts"].as_array().into_iter().flatten() {
        if part["thought"] == true {
            continue;
        }
        if let Some(words) = part["text"].as_str() {
            text.push_str(words);
        }
        if let Some(call) = part.get("functionCall") {
            let id = call["id"].as_str().filter(|id| !id.is_empty());
            calls.push(PendingCall {
                id_is_ours: id.is_none(),
                call: ToolCall {
                    id: id.map_or_else(|| format!("local_{}", calls.len()), str::to_string),
                    name: call["name"]
                        .as_str()
                        .context("Gemini sent a tool call without a name")?
                        .to_string(),
                    // Left out when the tool takes no input.
                    input: call.get("args").cloned().unwrap_or_else(|| json!({})),
                },
            });
        }
    }
    Ok((calls, text))
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::thread::{self, JoinHandle};

    use super::*;

    /// A pretend Gemini on this machine. Sends the replies in order, then
    /// returns the headers and body of each request it got.
    fn fake_api(replies: Vec<(u16, Value)>) -> (String, JoinHandle<Vec<(String, Value)>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let mut requests = Vec::new();
            for (status, reply) in replies {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream);
                let mut head = String::new();
                while !head.ends_with("\r\n\r\n") {
                    assert_ne!(reader.read_line(&mut head).unwrap(), 0);
                }
                let head = head.to_lowercase();
                let length = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .unwrap()
                    .parse()
                    .unwrap();
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                requests.push((head, serde_json::from_slice(&body).unwrap()));

                let reply = reply.to_string();
                write!(
                    reader.get_mut(),
                    "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                    reply.len()
                )
                .unwrap();
            }
            requests
        });
        (url, server)
    }

    fn conversation(url: &str) -> GeminiConversation {
        let tool = ToolSpec {
            name: "disk_overview",
            description: "Disk space",
            input_schema: json!({"type": "object", "properties": {}}),
        };
        GeminiConversation::with_url(
            url,
            "secret".into(),
            "test-model",
            "Be brief.",
            vec![tool],
            Effort::Low,
        )
        .unwrap()
    }

    fn reply(parts: Value) -> (u16, Value) {
        let body = json!({
            "candidates": [{
                "content": {"role": "model", "parts": parts},
                "finishReason": "STOP",
            }],
            "usageMetadata": {
                "promptTokenCount": 10,
                "candidatesTokenCount": 3,
                "thoughtsTokenCount": 4,
            },
        });
        (200, body)
    }

    async fn error_from(status: u16, body: Value) -> String {
        let (url, _server) = fake_api(vec![(status, body)]);
        let result = conversation(&url).send(Input::Question("?".into())).await;
        format!("{:#}", result.err().expect("should fail"))
    }

    #[tokio::test]
    async fn sends_the_whole_conversation_with_the_tool_results() {
        // One call with an id, and one without an id or args.
        let call_parts = json!([
            {"text": "Let me think", "thought": true},
            {
                "functionCall": {"id": "call_1", "name": "disk_overview", "args": {"a": 1}},
                "thoughtSignature": "sig",
            },
            {"functionCall": {"name": "disk_overview"}},
        ]);
        let answer_parts = json!([
            {"text": "Hmm", "thought": true},
            {"text": "Half "},
            {"text": "full.", "thoughtSignature": "sig2"},
        ]);
        let (url, server) = fake_api(vec![reply(call_parts.clone()), reply(answer_parts)]);
        let mut conversation = conversation(&url);

        let first = conversation
            .send(Input::Question("How full?".into()))
            .await
            .unwrap();
        assert_eq!((first.input_tokens, first.output_tokens), (10, 7));
        let Action::CallTools(calls) = first.action else {
            panic!("expected tool calls");
        };
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].input, json!({"a": 1}));
        assert_eq!(calls[1].input, json!({}));

        let results = calls
            .iter()
            .zip([("50%", false), ("denied", true)])
            .map(|(call, (content, is_error))| ToolResult {
                call_id: call.id.clone(),
                content: content.into(),
                is_error,
            })
            .collect();
        let second = conversation
            .send(Input::ToolResults(results))
            .await
            .unwrap();
        assert_eq!(second.action, Action::Answer("Half full.".into()));

        let requests = server.join().unwrap();
        let (head, body) = &requests[1];
        assert!(head.starts_with("post /v1beta/models/test-model:generatecontent "));
        assert!(head.contains("x-goog-api-key: secret"));
        assert_eq!(
            body["tools"][0]["functionDeclarations"][0]["name"],
            "disk_overview"
        );
        assert_eq!(
            body["contents"],
            json!([
                {"role": "user", "parts": [{"text": "How full?"}]},
                {"role": "model", "parts": call_parts},
                {"role": "user", "parts": [
                    {"functionResponse": {
                        "id": "call_1",
                        "name": "disk_overview",
                        "response": {"output": "50%"},
                    }},
                    {"functionResponse": {
                        "name": "disk_overview",
                        "response": {"error": "denied"},
                    }},
                ]},
            ])
        );
    }

    #[tokio::test]
    async fn a_cut_off_reply_is_an_error() {
        let (_, mut body) = reply(json!([{"text": "The disk is"}]));
        body["candidates"][0]["finishReason"] = json!("MAX_TOKENS");
        assert!(error_from(200, body).await.contains("MAX_TOKENS"));
    }

    #[tokio::test]
    async fn a_blocked_prompt_is_an_error() {
        let body = json!({"promptFeedback": {"blockReason": "SAFETY"}});
        assert!(error_from(200, body).await.contains("SAFETY"));
    }

    #[tokio::test]
    async fn an_empty_reply_is_an_error() {
        let (status, body) = reply(json!([]));
        assert!(error_from(status, body).await.contains("empty"));
    }

    #[tokio::test]
    async fn an_api_error_shows_its_message() {
        let error = error_from(429, json!({"error": {"message": "Quota exceeded"}})).await;
        assert!(error.contains("429") && error.contains("Quota exceeded"));
    }

    #[tokio::test]
    async fn waits_and_tries_again_when_told_to() {
        let busy = json!({"error": {"details": [{"retryDelay": "0.01s"}]}});
        let (url, server) = fake_api(vec![(429, busy), reply(json!([{"text": "Hi"}]))]);
        let answer = conversation(&url).send(Input::Question("?".into())).await;
        assert_eq!(answer.unwrap().action, Action::Answer("Hi".into()));
        let requests = server.join().unwrap();
        assert_eq!(requests[0].1, requests[1].1);
    }

    #[test]
    fn only_retries_what_may_pass() {
        let daily = json!({"error": {"details": [{"retryDelay": "84013s"}]}});
        assert!(retry_delay(429, &daily, 1).unwrap() > MAX_DELAY);
        assert_eq!(
            retry_delay(503, &json!({}), 2),
            Some(Duration::from_secs(4))
        );
        assert_eq!(retry_delay(400, &json!({}), 1), None);
    }
}
