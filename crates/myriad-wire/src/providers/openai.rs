//! OpenAI-compatible chat-completions backend.
//!
//! Covers OpenAI, DeepSeek, and any server speaking the same streaming
//! protocol. DeepSeek `reasoning_content` deltas are surfaced as
//! [`StreamEvent::ThinkingDelta`] and echoed back on later turns.

use std::collections::HashMap;

use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::error::{Result, WireError};
use crate::protocol::{ContentBlock, Role, StopReason, StreamEvent, Usage};
use crate::provider::{ChatRequest, EventStream, Provider};
use crate::resilience::Resilience;
use crate::sse::SseDecoder;

/// OpenAI-compatible provider (OpenAI, DeepSeek, local servers).
#[derive(Debug, Clone)]
pub struct OpenAiCompat {
    base_url: String,
    api_key: String,
    client: reqwest::Client,
    resilience: Resilience,
    extra_headers: Vec<(String, String)>,
}

impl OpenAiCompat {
    pub fn new(base_url: impl Into<String>, api_key: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            api_key: api_key.into(),
            client: reqwest::Client::new(),
            resilience: Resilience::new(),
            extra_headers: Vec::new(),
        }
    }

    /// Add a static header (e.g. `x-opencode-session`) to every request.
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_headers.push((name.into(), value.into()));
        self
    }

    /// Share rate limiting, retries and budget across providers.
    pub fn with_resilience(mut self, resilience: Resilience) -> Self {
        self.resilience = resilience;
        self
    }

    /// DeepSeek's hosted API.
    pub fn deepseek(api_key: impl Into<String>) -> Self {
        Self::new("https://api.deepseek.com", api_key)
    }

    fn endpoint(&self) -> String {
        format!("{}/chat/completions", self.base_url.trim_end_matches('/'))
    }
}

#[async_trait]
impl Provider for OpenAiCompat {
    fn name(&self) -> &str {
        "openai"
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
                    .bearer_auth(&self.api_key)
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
            let mut state = OpenAiState::default();
            'stream: while let Some(chunk) = bytes.next().await {
                let chunk = chunk?;
                for event in decoder.feed(&chunk) {
                    if event.data.trim() == "[DONE]" {
                        break 'stream;
                    }
                    let value: Value = serde_json::from_str(&event.data)?;
                    if let Some(error) = value.get("error") {
                        Err(WireError::Provider(error.to_string()))?;
                    }
                    for ev in state.handle(&value) {
                        yield ev;
                    }
                }
            }
            if let Some(event) = super::complete_thinking(&mut state.thinking) {
                yield event;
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

/// Build the JSON request body for a chat completion.
pub fn build_body(request: &ChatRequest) -> Value {
    let mut messages: Vec<Value> = Vec::new();

    if let Some(system) = &request.system {
        messages.push(json!({ "role": "system", "content": system }));
    }

    // DeepSeek only needs `reasoning_content` echoed back inside the current
    // user turn's tool-call loop; older turns are dropped to keep input small.
    // A user-role message containing only tool results is still that turn.
    let last_user = request.messages.iter().rposition(|message| {
        message.role == Role::User
            && message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::Text(text) if !text.is_empty()))
    });

    for (index, message) in request.messages.iter().enumerate() {
        match message.role {
            Role::System => {
                let text = concat_text(&message.content);
                if !text.is_empty() {
                    messages.push(json!({ "role": "system", "content": text }));
                }
            }
            Role::User => {
                let text = concat_text(&message.content);
                if !text.is_empty() {
                    messages.push(json!({ "role": "user", "content": text }));
                }
                for result in tool_results(&message.content) {
                    messages.push(json!({
                        "role": "tool",
                        "tool_call_id": result.tool_call_id,
                        "content": result.content,
                    }));
                }
            }
            Role::Assistant => {
                let text = concat_text(&message.content);
                let reasoning = concat_thinking(&message.content);
                let calls: Vec<Value> = message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::ToolCall(call) => Some(json!({
                            "id": call.id,
                            "type": "function",
                            "function": {
                                "name": call.name,
                                "arguments": call.arguments.to_string(),
                            },
                        })),
                        _ => None,
                    })
                    .collect();

                let mut entry = json!({
                    "role": "assistant",
                    // Some gateways reject `content: null` on assistant
                    // messages carrying tool calls; an empty string is safe.
                    "content": Value::String(text),
                });
                if !reasoning.is_empty() && last_user.is_none_or(|last_user| index > last_user) {
                    entry["reasoning_content"] = Value::String(reasoning);
                }
                if !calls.is_empty() {
                    entry["tool_calls"] = Value::Array(calls);
                }
                messages.push(entry);
            }
            Role::Tool => {
                for result in tool_results(&message.content) {
                    messages.push(json!({
                        "role": "tool",
                        "tool_call_id": result.tool_call_id,
                        "content": result.content,
                    }));
                }
            }
        }
    }

    let mut body = json!({
        "model": request.model,
        "messages": messages,
        "stream": true,
        "stream_options": { "include_usage": true },
    });
    if let Some(max_tokens) = request.max_tokens {
        body["max_tokens"] = json!(max_tokens);
    }
    if let Some(temperature) = request.temperature {
        body["temperature"] = json!(temperature);
    }
    if let Some(effort) = &request.reasoning_effort {
        let effort = effort.trim().to_ascii_lowercase();
        // Kimi K2.7 Code and MiMo V2.5 expose reasoning as a fixed model
        // behavior; OpenCode's catalog still carries an option but its wire
        // adapter intentionally does not send it.
        let model = request.model.to_ascii_lowercase();
        let fixed_effort = model.starts_with("kimi-k2.7-code") || model.starts_with("mimo-v2.5");
        // Only `off` (and empty/normalize-fail) omits the field; a
        // catalog-advertised `none` passes through verbatim.
        if matches!(model.as_str(), "mimo-v2.6-pro" | "mimo-v2.6-flash")
            && matches!(effort.as_str(), "enabled" | "disabled")
        {
            body["thinking"] = json!({"type": effort});
        } else if !fixed_effort
            && effort != "off"
            && crate::normalize_reasoning_effort(&effort).is_some()
        {
            body["reasoning_effort"] = json!(effort);
        }
    }
    if !request.tools.is_empty() {
        body["tools"] = Value::Array(
            request
                .tools
                .iter()
                .map(|tool| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": tool.name,
                            "description": tool.description,
                            "parameters": tool.input_schema,
                        },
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
            ContentBlock::GeminiReplay { .. } => None,
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn concat_thinking(content: &[ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Thinking(text) => Some(text.as_str()),
            ContentBlock::ThinkingSigned { text, .. } => Some(text.as_str()),
            ContentBlock::GeminiReplay { .. } => None,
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

/// Streaming accumulator for OpenAI-style chunks.
#[derive(Debug, Default)]
pub struct OpenAiState {
    stop_reason: Option<StopReason>,
    usage: Usage,
    thinking: String,
    tool_ids: HashMap<u64, String>,
}

impl OpenAiState {
    /// Translate one streamed chunk into zero or more events.
    pub fn handle(&mut self, value: &Value) -> Vec<StreamEvent> {
        let mut events = Vec::new();

        if let Some(usage) = value.get("usage").filter(|usage| !usage.is_null()) {
            if let Some(tokens) = usage.get("prompt_tokens").and_then(Value::as_u64) {
                self.usage.input_tokens = tokens;
            }
            if let Some(tokens) = usage.get("completion_tokens").and_then(Value::as_u64) {
                self.usage.output_tokens = tokens;
            }
            // OpenAI reports cached prompt tokens under prompt_tokens_details;
            // DeepSeek exposes the same figure as prompt_cache_hit_tokens.
            // When both are present, take the larger rather than letting the
            // latter silently override the former.
            let cached = usage
                .pointer("/prompt_tokens_details/cached_tokens")
                .and_then(Value::as_u64);
            let hit = usage.get("prompt_cache_hit_tokens").and_then(Value::as_u64);
            if let Some(tokens) = [cached, hit].into_iter().flatten().max() {
                self.usage.cache_read_tokens = tokens;
            }
        }

        let Some(choices) = value.get("choices").and_then(Value::as_array) else {
            return events;
        };
        for choice in choices {
            if let Some(delta) = choice.get("delta") {
                if let Some(text) = ["reasoning_content", "reasoning"]
                    .iter()
                    .filter_map(|key| delta.get(key).and_then(Value::as_str))
                    .find(|text| !text.is_empty())
                {
                    self.thinking.push_str(text);
                    events.push(StreamEvent::ThinkingDelta {
                        text: text.to_string(),
                    });
                }
                // The agent stores completed blocks, not display deltas. Close
                // the block before the tool it belongs to, including mixed chunks.
                if (delta["content"].as_str().is_some_and(|s| !s.is_empty())
                    || delta["tool_calls"]
                        .as_array()
                        .is_some_and(|a| !a.is_empty()))
                    && let Some(event) = super::complete_thinking(&mut self.thinking)
                {
                    events.push(event);
                }
                if let Some(text) = delta.get("content").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    events.push(StreamEvent::TextDelta {
                        text: text.to_string(),
                    });
                }
                if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                    for call in calls {
                        let index = call.get("index").and_then(Value::as_u64).unwrap_or(0);
                        let id = call.get("id").and_then(Value::as_str);
                        let name = call.pointer("/function/name").and_then(Value::as_str);
                        let arguments = call
                            .pointer("/function/arguments")
                            .and_then(Value::as_str)
                            .unwrap_or("");

                        let entry = self.tool_ids.entry(index).or_default();
                        if let Some(id) = id {
                            *entry = id.to_string();
                        }
                        let call_id = entry.clone();
                        if let Some(name) = name {
                            events.push(StreamEvent::ToolCallStart {
                                id: call_id.clone(),
                                name: name.to_string(),
                            });
                        }
                        if !arguments.is_empty() {
                            events.push(StreamEvent::ToolCallDelta {
                                id: call_id,
                                arguments_delta: arguments.to_string(),
                            });
                        }
                    }
                }
            }

            if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                self.stop_reason = Some(match reason {
                    "tool_calls" | "function_call" => StopReason::ToolUse,
                    "stop" => StopReason::EndTurn,
                    "length" => StopReason::MaxTokens,
                    other => StopReason::Other(other.to_string()),
                });
            }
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
    use crate::protocol::{Message, ToolSpec};

    #[test]
    fn accumulates_text_reasoning_and_tool_calls() {
        let mut state = OpenAiState::default();
        let chunks = [
            json!({"choices":[{"delta":{"reasoning_content":"think "},"index":0}]}),
            json!({"choices":[{"delta":{"content":"hi"},"index":0}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"Read","arguments":"{\"pa"}}]},"index":0}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"th\":\"a\"}"}}]},"index":0}]}),
            json!({"choices":[{"delta":{},"finish_reason":"tool_calls","index":0}]}),
            json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5,"prompt_tokens_details":{"cached_tokens":4}}}),
        ];
        let mut events = Vec::new();
        for chunk in &chunks {
            events.extend(state.handle(chunk));
        }
        assert!(matches!(&events[0], StreamEvent::ThinkingDelta { text } if text == "think "));
        assert!(
            matches!(&events[1], StreamEvent::ThinkingBlockComplete { text, signature } if text == "think " && signature.is_empty())
        );
        assert!(matches!(&events[2], StreamEvent::TextDelta { text } if text == "hi"));
        assert!(
            matches!(&events[3], StreamEvent::ToolCallStart { id, name } if id == "call_1" && name == "Read")
        );
        assert!(
            matches!(&events[4], StreamEvent::ToolCallDelta { arguments_delta, .. } if arguments_delta == "{\"pa")
        );
        assert!(
            matches!(&events[5], StreamEvent::ToolCallDelta { arguments_delta, .. } if arguments_delta == "th\":\"a\"}")
        );

        match state.finish() {
            StreamEvent::Done { stop_reason, usage } => {
                assert_eq!(stop_reason, StopReason::ToolUse);
                assert_eq!(
                    usage,
                    Usage {
                        input_tokens: 10,
                        output_tokens: 5,
                        cache_read_tokens: 4,
                        cache_write_tokens: 0
                    }
                );
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn reasoning_aliases_complete_once_before_a_tool_call() {
        let mut state = OpenAiState::default();
        state.handle(&json!({"choices":[{"delta":{"reasoning":"part "}}]}));
        let events = state.handle(&json!({"choices":[{"delta":{
            "reasoning_content":"two", "reasoning":"two",
            "tool_calls":[{"id":"call_1","function":{"name":"Read"}}]
        }}]}));
        assert!(matches!(&events[..], [
            StreamEvent::ThinkingDelta { .. },
            StreamEvent::ThinkingBlockComplete { text, signature },
            StreamEvent::ToolCallStart { .. }
        ] if text == "part two" && signature.is_empty()));
        assert!(state.thinking.is_empty());
    }

    #[test]
    fn builds_request_with_tool_history() {
        let request = ChatRequest {
            model: "deepseek-chat".into(),
            system: Some("be brief".into()),
            messages: vec![
                Message::user("read a file"),
                Message::assistant(vec![
                    ContentBlock::Thinking("plan".into()),
                    ContentBlock::ToolCall(crate::protocol::ToolCall {
                        id: "call_1".into(),
                        name: "Read".into(),
                        arguments: json!({"path":"a.txt"}),
                    }),
                ]),
                Message::new(
                    Role::Tool,
                    vec![ContentBlock::ToolResult(crate::protocol::ToolResult {
                        tool_call_id: "call_1".into(),
                        content: "hello".into(),
                        is_error: false,
                    })],
                ),
            ],
            tools: vec![ToolSpec {
                name: "Read".into(),
                description: "read".into(),
                input_schema: json!({"type":"object"}),
            }],
            max_tokens: Some(100),
            temperature: None,
            reasoning_effort: Some("high".into()),
            session_id: None,
        };
        let body = build_body(&request);
        assert_eq!(body["messages"].as_array().unwrap().len(), 4);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][2]["reasoning_content"], "plan");
        assert_eq!(body["messages"][3]["role"], "tool");
        assert_eq!(body["tools"][0]["function"]["name"], "Read");
        assert_eq!(body["reasoning_effort"], "high");
        assert_eq!(body["stream"], true);

        let mut user_result = request;
        user_result.messages[2].role = Role::User;
        assert_eq!(build_body(&user_result), body);
    }

    #[test]
    fn drops_reasoning_from_previous_turns() {
        let request = ChatRequest {
            model: "deepseek-reasoner".into(),
            messages: vec![
                Message::user("first"),
                Message::assistant(vec![ContentBlock::Thinking("old plan".into())]),
                Message::user("second"),
                Message::assistant(vec![ContentBlock::Thinking("new plan".into())]),
            ],
            ..ChatRequest::default()
        };
        let body = build_body(&request);
        let messages = body["messages"].as_array().unwrap();
        assert!(messages[1].get("reasoning_content").is_none());
        assert_eq!(messages[3]["reasoning_content"], "new plan");
    }

    #[test]
    fn omits_only_disabled_and_malformed_efforts() {
        for effort in ["off", "", "not a level", "low;drop"] {
            let request = ChatRequest {
                reasoning_effort: Some(effort.into()),
                ..ChatRequest::default()
            };
            let body = build_body(&request);
            assert!(
                body.get("reasoning_effort").is_none(),
                "effort `{effort}` must not be sent: {body}"
            );
        }
        // Catalog-advertised `none` is a real level here, not a sentinel.
        let request = ChatRequest {
            reasoning_effort: Some("none".into()),
            ..ChatRequest::default()
        };
        assert_eq!(build_body(&request)["reasoning_effort"], "none");
    }

    #[test]
    fn mimo_chat_toggle_uses_thinking_type() {
        for model in ["mimo-v2.6-pro", "mimo-v2.6-flash"] {
            for level in ["disabled", "enabled"] {
                let mut request = ChatRequest::new(model);
                request.reasoning_effort = Some(level.into());
                let body = build_body(&request);
                assert_eq!(body["thinking"]["type"], level);
                assert!(body.get("reasoning_effort").is_none());
            }
        }
    }

    #[test]
    fn fixed_effort_models_do_not_receive_reasoning_effort() {
        for model in ["kimi-k2.7-code", "kimi-k2.7-code-highspeed", "mimo-v2.5"] {
            let request = ChatRequest {
                model: model.into(),
                reasoning_effort: Some("enabled".into()),
                ..ChatRequest::default()
            };
            assert!(
                build_body(&request).get("reasoning_effort").is_none(),
                "{model}"
            );
        }

        let request = ChatRequest {
            model: "glm-5.3".into(),
            reasoning_effort: Some("max".into()),
            ..ChatRequest::default()
        };
        assert_eq!(build_body(&request)["reasoning_effort"], "max");
    }

    #[test]
    fn cache_read_takes_max_of_cached_and_hit_tokens() {
        let mut state = OpenAiState::default();
        state.handle(&json!({"choices":[],"usage":{"prompt_tokens":10,"prompt_tokens_details":{"cached_tokens":9},"prompt_cache_hit_tokens":4}}));
        assert_eq!(
            state.finish(),
            StreamEvent::Done {
                stop_reason: StopReason::EndTurn,
                usage: Usage {
                    input_tokens: 10,
                    output_tokens: 0,
                    cache_read_tokens: 9,
                    cache_write_tokens: 0
                },
            }
        );

        let mut state = OpenAiState::default();
        state.handle(&json!({"choices":[],"usage":{"prompt_tokens":10,"prompt_tokens_details":{"cached_tokens":4},"prompt_cache_hit_tokens":9}}));
        match state.finish() {
            StreamEvent::Done { usage, .. } => assert_eq!(usage.cache_read_tokens, 9),
            other => panic!("unexpected {other:?}"),
        }
    }
}
