//! Anthropic Messages API streaming backend.

use std::collections::HashMap;

use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::error::{Result, WireError};
use crate::protocol::{ContentBlock, Role, StopReason, StreamEvent, Usage};
use crate::provider::{ChatRequest, EventStream, Provider};
use crate::resilience::Resilience;
use crate::sse::SseDecoder;

const ANTHROPIC_VERSION: &str = "2023-06-01";
const DEFAULT_MAX_TOKENS: u32 = 8192;

/// Anthropic Messages provider.
#[derive(Debug, Clone)]
pub struct Anthropic {
    base_url: String,
    api_key: String,
    client: reqwest::Client,
    resilience: Resilience,
    extra_headers: Vec<(String, String)>,
}

impl Anthropic {
    pub fn new(base_url: impl Into<String>, api_key: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            api_key: api_key.into(),
            client: reqwest::Client::new(),
            resilience: Resilience::new(),
            extra_headers: Vec::new(),
        }
    }

    /// Add a static header to every request.
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_headers.push((name.into(), value.into()));
        self
    }

    /// Share rate limiting, retries and budget across providers.
    pub fn with_resilience(mut self, resilience: Resilience) -> Self {
        self.resilience = resilience;
        self
    }

    /// Anthropic's hosted API.
    pub fn hosted(api_key: impl Into<String>) -> Self {
        Self::new("https://api.anthropic.com", api_key)
    }

    fn endpoint(&self) -> String {
        let trimmed = self.base_url.trim_end_matches('/');
        if trimmed.ends_with("/v1") {
            format!("{trimmed}/messages")
        } else {
            format!("{trimmed}/v1/messages")
        }
    }
}

#[async_trait]
impl Provider for Anthropic {
    fn name(&self) -> &str {
        "anthropic"
    }

    async fn stream(&self, request: ChatRequest) -> Result<EventStream> {
        let body = build_body(&request);
        let dynamic_headers =
            crate::provider::attribution_headers(&self.base_url, request.session_id.as_deref());
        let response = self
            .resilience
            .send(|| {
                let mut builder = self
                    .client
                    .post(self.endpoint())
                    .header("x-api-key", &self.api_key)
                    .header("anthropic-version", ANTHROPIC_VERSION)
                    .json(&body);
                for (name, value) in &dynamic_headers {
                    if !self
                        .extra_headers
                        .iter()
                        .any(|(k, _)| k.eq_ignore_ascii_case(name))
                    {
                        builder = builder.header(*name, value.as_str());
                    }
                }
                for (name, value) in &self.extra_headers {
                    builder = builder.header(name.as_str(), value.as_str());
                }
                builder
            })
            .await?;

        let mut bytes = response.bytes_stream();
        let stream = async_stream::try_stream! {
            let mut decoder = SseDecoder::new();
            let mut state = AnthropicState::default();
            while let Some(chunk) = bytes.next().await {
                let chunk = chunk?;
                for event in decoder.feed(&chunk) {
                    let value: Value = serde_json::from_str(&event.data)?;
                    match value.get("type").and_then(Value::as_str) {
                        Some("error") => {
                            Err(WireError::Provider(value.to_string()))?;
                        }
                        Some("message_stop") => {
                            yield state.finish();
                            return;
                        }
                        _ => {
                            for ev in state.handle(&value) {
                                yield ev;
                            }
                        }
                    }
                }
            }
            yield state.finish();
        };
        let resilience = self.resilience.clone();
        let stream = stream.map(move |event| {
            if let Ok(StreamEvent::Done { usage, .. }) = &event {
                resilience.record_usage(usage);
            }
            event
        });
        Ok(Box::pin(stream))
    }
}

/// Build the JSON request body for the Messages API.
///
/// Adjacent messages with the same role are merged: the API rejects
/// consecutive `user` turns (parallel tool results are one user turn).
pub fn build_body(request: &ChatRequest) -> Value {
    let mut raw: Vec<(&'static str, Vec<Value>)> = Vec::new();

    for message in &request.messages {
        match message.role {
            Role::System => {
                let text = concat_text(&message.content);
                if !text.is_empty() {
                    raw.push(("user", vec![json!({ "type": "text", "text": text })]));
                }
            }
            Role::User => {
                let mut blocks = Vec::new();
                let text = concat_text(&message.content);
                if !text.is_empty() {
                    blocks.push(json!({ "type": "text", "text": text }));
                }
                for result in tool_results(&message.content) {
                    blocks.push(json!({
                        "type": "tool_result",
                        "tool_use_id": result.tool_call_id,
                        "content": result.content,
                        "is_error": result.is_error,
                    }));
                }
                if !blocks.is_empty() {
                    raw.push(("user", blocks));
                }
            }
            Role::Assistant => {
                let mut blocks = Vec::new();
                let text = concat_text(&message.content);
                if !text.is_empty() {
                    blocks.push(json!({ "type": "text", "text": text }));
                }
                for block in &message.content {
                    if let ContentBlock::ToolCall(call) = block {
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": call.id,
                            "name": call.name,
                            "input": call.arguments,
                        }));
                    }
                }
                if !blocks.is_empty() {
                    raw.push(("assistant", blocks));
                }
            }
            Role::Tool => {
                let blocks: Vec<Value> = tool_results(&message.content)
                    .into_iter()
                    .map(|result| {
                        json!({
                            "type": "tool_result",
                            "tool_use_id": result.tool_call_id,
                            "content": result.content,
                            "is_error": result.is_error,
                        })
                    })
                    .collect();
                if !blocks.is_empty() {
                    raw.push(("user", blocks));
                }
            }
        }
    }

    let mut merged: Vec<(&'static str, Vec<Value>)> = Vec::new();
    for (role, blocks) in raw {
        if let Some((last_role, last_blocks)) = merged.last_mut()
            && *last_role == role
        {
            if role == "user"
                && blocks
                    .first()
                    .is_some_and(|block| block["type"] == "tool_result")
            {
                // `tool_result` blocks must precede other content.
                let mut combined = blocks;
                combined.append(last_blocks);
                *last_blocks = combined;
            } else {
                last_blocks.extend(blocks);
            }
            continue;
        }
        merged.push((role, blocks));
    }
    let messages: Vec<Value> = merged
        .into_iter()
        .map(|(role, blocks)| json!({ "role": role, "content": blocks }))
        .collect();

    let mut body = json!({
        "model": request.model,
        "messages": messages,
        "max_tokens": request.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
        "stream": true,
    });
    if let Some(system) = &request.system {
        body["system"] = json!(system);
    }
    if let Some(effort) = &request.reasoning_effort
        && !effort.eq_ignore_ascii_case("off")
    {
        let budget = match effort.to_ascii_lowercase().as_str() {
            "low" => 4096u32,
            "medium" => 10240,
            "high" => 24576,
            "max" => 32768,
            _ => 10240,
        };
        body["thinking"] = json!({ "type": "enabled", "budget_tokens": budget });
        let current_max = body["max_tokens"].as_u64().unwrap_or(0) as u32;
        if current_max <= budget {
            body["max_tokens"] = json!(budget + 2048);
        }
    }
    if let Some(temperature) = request.temperature {
        body["temperature"] = json!(temperature);
    }
    if !request.tools.is_empty() {
        body["tools"] = Value::Array(
            request
                .tools
                .iter()
                .map(|tool| {
                    json!({
                        "name": tool.name,
                        "description": tool.description,
                        "input_schema": tool.input_schema,
                    })
                })
                .collect(),
        );
    }
    body
}

fn concat_text(content: &[ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn tool_results(content: &[ContentBlock]) -> Vec<&crate::protocol::ToolResult> {
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolResult(result) => Some(result),
            _ => None,
        })
        .collect()
}

/// Streaming accumulator for Messages API events.
#[derive(Debug, Default)]
pub struct AnthropicState {
    stop_reason: Option<StopReason>,
    usage: Usage,
    tool_ids: HashMap<u64, String>,
}

impl AnthropicState {
    /// Translate one streamed event into zero or more events.
    pub fn handle(&mut self, value: &Value) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        match value.get("type").and_then(Value::as_str) {
            Some("message_start") => {
                if let Some(usage) = value.pointer("/message/usage") {
                    if let Some(tokens) = usage.get("input_tokens").and_then(Value::as_u64) {
                        self.usage.input_tokens = tokens;
                    }
                    if let Some(tokens) = usage.get("output_tokens").and_then(Value::as_u64) {
                        self.usage.output_tokens = tokens;
                    }
                }
            }
            Some("content_block_start") => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0);
                if let Some(block) = value.get("content_block")
                    && block.get("type").and_then(Value::as_str) == Some("tool_use")
                {
                    let id = block.get("id").and_then(Value::as_str).unwrap_or_default();
                    let name = block
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    self.tool_ids.insert(index, id.to_string());
                    events.push(StreamEvent::ToolCallStart {
                        id: id.to_string(),
                        name: name.to_string(),
                    });
                }
            }
            Some("content_block_delta") => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0);
                if let Some(delta) = value.get("delta") {
                    match delta.get("type").and_then(Value::as_str) {
                        Some("text_delta") => {
                            let text = delta
                                .get("text")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            events.push(StreamEvent::TextDelta {
                                text: text.to_string(),
                            });
                        }
                        Some("thinking_delta") => {
                            let text = delta
                                .get("thinking")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            events.push(StreamEvent::ThinkingDelta {
                                text: text.to_string(),
                            });
                        }
                        Some("input_json_delta") => {
                            let id = self.tool_ids.get(&index).cloned().unwrap_or_default();
                            let partial = delta
                                .get("partial_json")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            events.push(StreamEvent::ToolCallDelta {
                                id,
                                arguments_delta: partial.to_string(),
                            });
                        }
                        _ => {}
                    }
                }
            }
            Some("message_delta") => {
                if let Some(reason) = value.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    self.stop_reason = Some(match reason {
                        "tool_use" => StopReason::ToolUse,
                        "end_turn" | "stop_sequence" => StopReason::EndTurn,
                        "max_tokens" => StopReason::MaxTokens,
                        other => StopReason::Other(other.to_string()),
                    });
                }
                if let Some(tokens) = value
                    .pointer("/usage/output_tokens")
                    .and_then(Value::as_u64)
                {
                    self.usage.output_tokens = tokens;
                }
            }
            _ => {}
        }
        events
    }

    /// Terminal event summarising the turn.
    pub fn finish(&mut self) -> StreamEvent {
        StreamEvent::Done {
            stop_reason: self.stop_reason.take().unwrap_or(StopReason::EndTurn),
            usage: std::mem::take(&mut self.usage),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Message, ToolResult};

    #[test]
    fn parses_text_thinking_and_tool_use() {
        let mut state = AnthropicState::default();
        let events = [
            json!({"type":"message_start","message":{"usage":{"input_tokens":12,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hmm"}}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"text"}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"hi"}}),
            json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"tool_1","name":"Read"}}),
            json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}),
            json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"\"a.txt\"}"}}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":7}}),
        ];
        let mut out = Vec::new();
        for event in &events {
            out.extend(state.handle(event));
        }
        assert!(matches!(&out[0], StreamEvent::ThinkingDelta { text } if text == "hmm"));
        assert!(matches!(&out[1], StreamEvent::TextDelta { text } if text == "hi"));
        assert!(
            matches!(&out[2], StreamEvent::ToolCallStart { id, name } if id == "tool_1" && name == "Read")
        );
        assert!(
            matches!(&out[3], StreamEvent::ToolCallDelta { id, arguments_delta } if id == "tool_1" && arguments_delta == "{\"path\":")
        );
        assert!(
            matches!(&out[4], StreamEvent::ToolCallDelta { arguments_delta, .. } if arguments_delta == "\"a.txt\"}")
        );

        match state.finish() {
            StreamEvent::Done { stop_reason, usage } => {
                assert_eq!(stop_reason, StopReason::ToolUse);
                assert_eq!(
                    usage,
                    Usage {
                        input_tokens: 12,
                        output_tokens: 7
                    }
                );
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn builds_messages_with_tool_results() {
        let request = ChatRequest {
            model: "claude-sonnet".into(),
            system: Some("sys".into()),
            messages: vec![
                Message::user("go"),
                Message::assistant(vec![ContentBlock::ToolCall(crate::protocol::ToolCall {
                    id: "tool_1".into(),
                    name: "Bash".into(),
                    arguments: json!({"command":"ls"}),
                })]),
                Message::new(
                    Role::Tool,
                    vec![ContentBlock::ToolResult(ToolResult {
                        tool_call_id: "tool_1".into(),
                        content: "ok".into(),
                        is_error: false,
                    })],
                ),
            ],
            tools: vec![],
            max_tokens: None,
            temperature: Some(0.2),
            reasoning_effort: None,
            session_id: None,
        };
        let body = build_body(&request);
        assert_eq!(body["system"], "sys");
        assert_eq!(body["max_tokens"], DEFAULT_MAX_TOKENS);
        assert_eq!(body["messages"][1]["content"][0]["type"], "tool_use");
        assert_eq!(body["messages"][2]["content"][0]["type"], "tool_result");
        assert_eq!(body["messages"][2]["content"][0]["tool_use_id"], "tool_1");
    }

    #[test]
    fn merges_parallel_tool_results_into_one_user_turn() {
        let request = ChatRequest {
            model: "claude".into(),
            system: None,
            messages: vec![
                Message::user("run two tools"),
                Message::assistant(vec![
                    ContentBlock::ToolCall(crate::protocol::ToolCall {
                        id: "tool_1".into(),
                        name: "Read".into(),
                        arguments: json!({}),
                    }),
                    ContentBlock::ToolCall(crate::protocol::ToolCall {
                        id: "tool_2".into(),
                        name: "Glob".into(),
                        arguments: json!({}),
                    }),
                ]),
                Message::new(
                    Role::Tool,
                    vec![ContentBlock::ToolResult(ToolResult {
                        tool_call_id: "tool_1".into(),
                        content: "a".into(),
                        is_error: false,
                    })],
                ),
                Message::new(
                    Role::Tool,
                    vec![ContentBlock::ToolResult(ToolResult {
                        tool_call_id: "tool_2".into(),
                        content: "b".into(),
                        is_error: false,
                    })],
                ),
            ],
            tools: vec![],
            max_tokens: None,
            temperature: None,
            reasoning_effort: Some("high".into()),
            session_id: None,
        };
        let body = build_body(&request);
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3, "user, assistant, merged tool results");
        assert_eq!(messages[2]["role"], "user");
        assert_eq!(messages[2]["content"].as_array().unwrap().len(), 2);
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["thinking"]["budget_tokens"], 24576);
        assert!(body["max_tokens"].as_u64().unwrap() > 24576);
    }
}
