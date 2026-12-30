//! OpenAI Responses API backend (`/v1/responses`).
//!
//! Used by gateways whose chat-completions layer cannot round-trip tool
//! history. Tool calls become `function_call` items and results become
//! `function_call_output` items.

use std::collections::HashMap;

use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::error::{Result, WireError};
use crate::protocol::{ContentBlock, Role, StopReason, StreamEvent, Usage};
use crate::provider::{ChatRequest, EventStream, Provider};
use crate::resilience::Resilience;
use crate::sse::SseDecoder;

/// Responses-API provider.
#[derive(Debug, Clone)]
pub struct Responses {
    base_url: String,
    api_key: String,
    client: reqwest::Client,
    resilience: Resilience,
    extra_headers: Vec<(String, String)>,
}

impl Responses {
    pub fn new(base_url: impl Into<String>, api_key: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            api_key: api_key.into(),
            client: reqwest::Client::new(),
            resilience: Resilience::new(),
            extra_headers: Vec::new(),
        }
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_headers.push((name.into(), value.into()));
        self
    }

    pub fn with_resilience(mut self, resilience: Resilience) -> Self {
        self.resilience = resilience;
        self
    }

    fn endpoint(&self) -> String {
        format!("{}/responses", self.base_url.trim_end_matches('/'))
    }
}

#[async_trait]
impl Provider for Responses {
    fn name(&self) -> &str {
        "responses"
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

        Ok(decode_stream(
            response.bytes_stream(),
            self.resilience.clone(),
        ))
    }
}

fn decode_stream(
    mut bytes: impl futures_util::Stream<Item = reqwest::Result<bytes::Bytes>> + Send + Unpin + 'static,
    resilience: Resilience,
) -> EventStream {
    Box::pin(async_stream::try_stream! {
        let mut decoder = SseDecoder::new();
        let mut state = ResponsesState::default();
        'stream: while let Some(chunk) = bytes.next().await {
            let chunk = chunk?;
            for event in decoder.feed(&chunk) {
                if event.data.trim() == "[DONE]" {
                    break 'stream;
                }
                let value: Value = serde_json::from_str(&event.data)?;
                let kind = value.get("type").and_then(Value::as_str);
                if matches!(kind, Some("error" | "response.failed")) {
                    Err(WireError::Provider(value.to_string()))?;
                }
                for ev in state.handle(&value) {
                    yield ev;
                }
                if matches!(kind, Some("response.completed" | "response.incomplete")) {
                    break 'stream;
                }
            }
        }
        if let Some(event) = super::complete_thinking(&mut state.thinking) {
            yield event;
        }
        resilience.record_usage(&state.usage);
        yield state.finish();
    })
}

/// Build the Responses API request body.
pub fn build_body(request: &ChatRequest) -> Value {
    let mut input: Vec<Value> = Vec::new();

    for message in &request.messages {
        match message.role {
            Role::System => {
                let text = concat_text(&message.content);
                if !text.is_empty() {
                    input.push(json!({ "role": "system", "content": text }));
                }
            }
            Role::User => {
                let has_image = message
                    .content
                    .iter()
                    .any(|b| matches!(b, ContentBlock::Image { .. }));
                if has_image {
                    let parts: Vec<Value> = message
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::Text(text) if !text.is_empty() => {
                                Some(json!({ "type": "input_text", "text": text }))
                            }
                            ContentBlock::Image { media_type, data } => Some(json!({
                                "type": "input_image",
                                "image_url": format!("data:{media_type};base64,{data}"),
                            })),
                            _ => None,
                        })
                        .collect();
                    if !parts.is_empty() {
                        input.push(json!({ "role": "user", "content": parts }));
                    }
                } else {
                    let text = concat_text(&message.content);
                    if !text.is_empty() {
                        input.push(json!({ "role": "user", "content": text }));
                    }
                }
                for result in tool_results(&message.content) {
                    input.push(function_output(result));
                }
            }
            Role::Assistant => {
                let text = concat_text(&message.content);
                if !text.is_empty() {
                    input.push(json!({ "role": "assistant", "content": text }));
                }
                for block in &message.content {
                    if let ContentBlock::ToolCall(call) = block {
                        input.push(json!({
                            "type": "function_call",
                            "call_id": call.id,
                            "name": call.name,
                            "arguments": call.arguments.to_string(),
                        }));
                    }
                }
            }
            Role::Tool => {
                for result in tool_results(&message.content) {
                    input.push(function_output(result));
                }
            }
        }
    }

    let mut body = json!({
        "model": request.model,
        "input": input,
        "stream": true,
    });
    if let Some(system) = &request.system {
        body["instructions"] = json!(system);
    }
    if let Some(sid) = request.session_id.as_deref().filter(|s| !s.trim().is_empty()) {
        body["prompt_cache_key"] = json!(sid);
    }
    if let Some(max_tokens) = request.max_tokens {
        body["max_output_tokens"] = json!(max_tokens);
    }
    if let Some(temperature) = request.temperature {
        body["temperature"] = json!(temperature);
    }
    if let Some(effort) = &request.reasoning_effort {
        let effort = effort.trim().to_ascii_lowercase();
        // Responses accepts the effort but has no `summary` request option in
        // the Go wire mapping. Keep this protocol's shape separate from Chat.
        if effort != "off" && crate::normalize_reasoning_effort(&effort).is_some() {
            body["reasoning"] = json!({ "effort": effort });
        }
    }
    if !request.tools.is_empty() {
        if request.answer_only {
            body["tool_choice"] = json!("none");
        }
        body["tools"] = Value::Array(
            request
                .tools
                .iter()
                .map(|tool| {
                    json!({
                        "type": "function",
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.input_schema,
                    })
                })
                .collect(),
        );
    }
    body
}

fn function_output(result: &crate::protocol::ToolResult) -> Value {
    json!({
        "type": "function_call_output",
        "call_id": result.tool_call_id,
        "output": result.content,
    })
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

fn tool_results(content: &[ContentBlock]) -> Vec<&crate::protocol::ToolResult> {
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolResult(result) => Some(result),
            _ => None,
        })
        .collect()
}

/// Streaming accumulator for Responses events.
#[derive(Debug, Default)]
pub struct ResponsesState {
    call_ids: HashMap<String, String>,
    usage: Usage,
    thinking: String,
    incomplete: Option<StopReason>,
    saw_tool: bool,
}

impl ResponsesState {
    pub fn handle(&mut self, value: &Value) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        match value.get("type").and_then(Value::as_str) {
            Some("response.output_text.delta") => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                    events.push(StreamEvent::TextDelta {
                        text: delta.to_string(),
                    });
                }
            }
            Some("response.reasoning_summary_text.delta")
            | Some("response.reasoning_text.delta") => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    self.thinking.push_str(delta);
                    events.push(StreamEvent::ThinkingDelta {
                        text: delta.to_string(),
                    });
                }
            }
            Some("response.reasoning_summary_text.done")
            | Some("response.reasoning_text.done") => {
                if self.thinking.is_empty()
                    && let Some(text) = value.get("text").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    self.thinking.push_str(text);
                    events.push(StreamEvent::ThinkingDelta {
                        text: text.to_string(),
                    });
                }
            }
            Some("response.output_item.done") => {
                if value["item"]["type"] == "reasoning" {
                    if self.thinking.is_empty()
                        && let Some(summary) = value["item"]["summary"].as_array()
                    {
                        for part in summary {
                            if let Some(text) = part.get("text").and_then(Value::as_str)
                                && !text.is_empty()
                            {
                                self.thinking.push_str(text);
                                events.push(StreamEvent::ThinkingDelta {
                                    text: text.to_string(),
                                });
                            }
                        }
                    }
                    if let Some(event) = super::complete_thinking(&mut self.thinking) {
                        events.push(event);
                    }
                }
            }
            Some("response.output_item.added") => {
                if let Some(item) = value.get("item")
                    && item.get("type").and_then(Value::as_str) == Some("function_call")
                {
                    let call_id = item
                        .get("call_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let item_id = item
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    self.call_ids.insert(item_id, call_id.clone());
                    self.saw_tool = true;
                    events.push(StreamEvent::ToolCallStart { id: call_id, name });
                }
            }
            Some("response.function_call_arguments.delta") => {
                let item_id = value
                    .get("item_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let id = self.call_ids.get(item_id).cloned().unwrap_or_default();
                if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                    events.push(StreamEvent::ToolCallDelta {
                        id,
                        arguments_delta: delta.to_string(),
                    });
                }
            }
            Some("response.completed" | "response.incomplete") => {
                if value["type"] == "response.incomplete" {
                    let reason = value
                        .pointer("/response/incomplete_details/reason")
                        .and_then(Value::as_str)
                        .unwrap_or("incomplete");
                    self.incomplete = Some(match reason {
                        "max_output_tokens" => StopReason::MaxTokens,
                        other => StopReason::Other(other.to_string()),
                    });
                }
                if let Some(response) = value.get("response") {
                    if let Some(usage) = response.get("usage") {
                        if let Some(tokens) = usage.get("input_tokens").and_then(Value::as_u64) {
                            self.usage.input_tokens = tokens;
                        }
                        if let Some(tokens) = usage.get("output_tokens").and_then(Value::as_u64) {
                            self.usage.output_tokens = tokens;
                        }
                        if let Some(tokens) = usage
                            .pointer("/input_tokens_details/cached_tokens")
                            .and_then(Value::as_u64)
                        {
                            self.usage.cache_read_tokens = tokens;
                        }
                        if let Some(tokens) = usage
                            .pointer("/output_tokens_details/reasoning_tokens")
                            .and_then(Value::as_u64)
                        {
                            self.usage.reasoning_tokens = tokens;
                        }
                    }
                    if let Some(output) = response.get("output").and_then(Value::as_array)
                        && output.iter().any(|item| {
                            item.get("type").and_then(Value::as_str) == Some("function_call")
                        })
                    {
                        self.saw_tool = true;
                    }
                }
            }
            _ => {}
        }
        events
    }

    pub fn finish(&mut self) -> StreamEvent {
        StreamEvent::Done {
            stop_reason: self.incomplete.take().unwrap_or(if self.saw_tool {
                StopReason::ToolUse
            } else {
                StopReason::EndTurn
            }),
            usage: std::mem::take(&mut self.usage),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Message, ToolCall, ToolResult, ToolSpec};

    #[test]
    fn builds_function_call_items() {
        let request = ChatRequest {
            model: "m".into(),
            system: Some("sys".into()),
            messages: vec![
                Message::user("read"),
                Message::assistant(vec![ContentBlock::ToolCall(ToolCall {
                    id: "call_1".into(),
                    name: "Read".into(),
                    arguments: json!({"path": "a.txt"}),
                })]),
                Message::new(
                    Role::Tool,
                    vec![ContentBlock::ToolResult(ToolResult {
                        tool_call_id: "call_1".into(),
                        content: "hello".into(),
                        is_error: false,
                    })],
                ),
            ],
            tools: vec![ToolSpec {
                name: "Read".into(),
                description: "read".into(),
                input_schema: json!({"type": "object"}),
            }],
            max_tokens: Some(100),
            temperature: None,
            reasoning_effort: Some("medium".into()),
            session_id: None,
            answer_only: false,
            cache_ttl: None,
        };
        let body = build_body(&request);
        assert_eq!(body["instructions"], "sys");
        assert_eq!(body["input"][1]["type"], "function_call");
        assert_eq!(body["input"][1]["call_id"], "call_1");
        assert_eq!(body["input"][2]["type"], "function_call_output");
        assert_eq!(body["input"][2]["output"], "hello");
        assert_eq!(body["tools"][0]["name"], "Read");
        assert_eq!(body["reasoning"]["effort"], "medium");
        assert!(body["reasoning"].get("summary").is_none());
        assert!(body.get("include").is_none());
    }

    #[tokio::test]
    async fn terminal_sse_delivers_thinking_usage_and_budget_once() {
        for (kind, reason) in [
            ("response.completed", StopReason::EndTurn),
            ("response.incomplete", StopReason::MaxTokens),
        ] {
            let resilience = Resilience::new().with_budget(crate::Budget::new(50));
            let terminal = json!({"type": kind, "response": {
                "incomplete_details": {"reason":"max_output_tokens"},
                "usage":{"input_tokens":12, "output_tokens":3, "input_tokens_details":{"cached_tokens":7}}
            }});
            let data = format!(
                "data: {{\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"plan\"}}\n\n\
                 data: {terminal}\n\ndata: [DONE]\n\n"
            );
            let chunks = futures_util::stream::iter([Ok(bytes::Bytes::from(data))]);
            let mut stream = decode_stream(chunks, resilience.clone());
            assert!(
                matches!(stream.next().await, Some(Ok(StreamEvent::ThinkingDelta { text })) if text == "plan")
            );
            assert!(
                matches!(stream.next().await, Some(Ok(StreamEvent::ThinkingBlockComplete { text, .. })) if text == "plan")
            );
            assert_eq!(
                stream.next().await.unwrap().unwrap(),
                StreamEvent::Done {
                    stop_reason: reason,
                    usage: Usage {
                        input_tokens: 12,
                        output_tokens: 3,
                        cache_read_tokens: 7,
                        cache_write_tokens: 0,
                        reasoning_tokens: 0,
                    },
                }
            );
            assert!(stream.next().await.is_none());
            assert_eq!(resilience.budget.unwrap().lock().unwrap().spent(), 15);
        }
    }

    #[test]
    fn parses_stream_events() {
        let mut state = ResponsesState::default();
        let events = [
            json!({"type":"response.output_item.added","item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"Read"}}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"path\":"}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"\"a\"}"}),
            json!({"type":"response.output_text.delta","delta":"done"}),
            json!({"type":"response.completed","response":{"usage":{"input_tokens":10,"output_tokens":3,"input_tokens_details":{"cached_tokens":6}},"output":[{"type":"function_call"}]}}),
        ];
        let mut out = Vec::new();
        for event in &events {
            out.extend(state.handle(event));
        }
        assert!(
            matches!(&out[0], StreamEvent::ToolCallStart { id, name } if id == "call_1" && name == "Read")
        );
        assert!(
            matches!(&out[1], StreamEvent::ToolCallDelta { arguments_delta, .. } if arguments_delta == "{\"path\":")
        );
        assert!(matches!(&out[3], StreamEvent::TextDelta { text } if text == "done"));
        match state.finish() {
            StreamEvent::Done { stop_reason, usage } => {
                assert_eq!(stop_reason, StopReason::ToolUse);
                assert_eq!(usage.total(), 13);
                assert_eq!(usage.cache_read_tokens, 6);
            }
            other => panic!("unexpected {other:?}"),
        }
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
                body.get("reasoning").is_none(),
                "effort `{effort}` must not be sent: {body}"
            );
        }
        // Catalog-advertised `none` is a real level here, not a sentinel.
        let request = ChatRequest {
            reasoning_effort: Some("none".into()),
            ..ChatRequest::default()
        };
        let body = build_body(&request);
        assert_eq!(body["reasoning"]["effort"], "none");
        assert!(body["reasoning"].get("summary").is_none());
        assert!(body.get("include").is_none());
    }

    #[test]
    fn parses_reasoning_tokens_and_done_summary_fallback() {
        let mut state = ResponsesState::default();
        let events = [
            json!({
                "type": "response.output_item.done",
                "item": {
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "summarized plan"}]
                }
            }),
            json!({
                "type": "response.completed",
                "response": {
                    "usage": {
                        "input_tokens": 10,
                        "output_tokens": 20,
                        "output_tokens_details": {"reasoning_tokens": 14}
                    }
                }
            }),
        ];
        let mut out = Vec::new();
        for ev in &events {
            out.extend(state.handle(ev));
        }
        assert!(matches!(&out[0], StreamEvent::ThinkingDelta { text } if text == "summarized plan"));
        assert!(matches!(&out[1], StreamEvent::ThinkingBlockComplete { text, .. } if text == "summarized plan"));
        match state.finish() {
            StreamEvent::Done { usage, .. } => assert_eq!(usage.reasoning_tokens, 14),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn passes_prompt_cache_key_and_input_images() {
        let request = ChatRequest {
            model: "gpt-5".into(),
            session_id: Some("sess-cache-1".into()),
            messages: vec![Message::user_blocks(vec![
                ContentBlock::text("check"),
                ContentBlock::image("image/jpeg", "AQID"),
            ])],
            ..ChatRequest::default()
        };
        let body = build_body(&request);
        assert_eq!(body["prompt_cache_key"], "sess-cache-1");
        let content = body["input"][0]["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "input_text");
        assert_eq!(content[1]["type"], "input_image");
        assert_eq!(content[1]["image_url"], "data:image/jpeg;base64,AQID");
    }
}
