//! Native Gemini `streamGenerateContent` (Google Generative AI, not Interactions).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::error::{Result, WireError};
use crate::protocol::{ContentBlock, Role, StopReason, StreamEvent, Usage};
use crate::provider::{ChatRequest, EventStream, Provider, attribution_headers};
use crate::resilience::Resilience;
use crate::sse::SseDecoder;

/// The base URL includes the API version, e.g. `/inference/go/google/v1beta`.
#[derive(Clone)]
pub struct Gemini {
    base_url: String,
    api_key: String,
    client: reqwest::Client,
    resilience: Resilience,
    extra_headers: Vec<(String, String)>,
}

impl Gemini {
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

    fn request(&self, request: &ChatRequest) -> Result<reqwest::RequestBuilder> {
        let mut url = reqwest::Url::parse(&self.base_url)
            .map_err(|_| WireError::Provider("invalid Gemini base URL".into()))?;
        let model = request
            .model
            .strip_prefix("models/")
            .unwrap_or(&request.model);
        url.path_segments_mut()
            .map_err(|_| WireError::Provider("invalid Gemini base URL".into()))?
            .pop_if_empty()
            .push("models")
            .push(&format!("{model}:streamGenerateContent"));
        url.query_pairs_mut().append_pair("alt", "sse");
        let mut builder = self.client.post(url).header("accept", "text/event-stream");
        let headers = attribution_headers(&self.base_url, request.session_id.as_deref());
        for (name, value) in headers
            .iter()
            .map(|(k, v)| (*k, v.as_str()))
            .chain([("x-goog-api-key", self.api_key.as_str())])
        {
            if !self
                .extra_headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case(name))
            {
                builder = builder.header(name, value);
            }
        }
        for (name, value) in &self.extra_headers {
            builder = builder.header(name, value);
        }
        Ok(builder.json(&build_body(request)))
    }
}

#[async_trait]
impl Provider for Gemini {
    fn name(&self) -> &str {
        "gemini"
    }

    async fn stream(&self, request: ChatRequest) -> Result<EventStream> {
        let buffered = self.request(&request)?.build()?;
        let response = self
            .resilience
            .send(|| {
                // A successfully built JSON request has a buffered, retryable body.
                reqwest::RequestBuilder::from_parts(
                    self.client.clone(),
                    buffered.try_clone().expect("buffered Gemini request"),
                )
            })
            .await?;
        Ok(decode_stream(
            response.bytes_stream(),
            request.model,
            self.resilience.clone(),
        ))
    }
}

/// Preserve the original part boundaries: a signature can belong to text,
/// an empty text delta, or only the first of several parallel function calls.
fn model_parts<'a>(
    blocks: &'a [ContentBlock],
    model: &str,
    calls: &mut HashMap<&'a str, (&'a str, bool)>,
) -> Vec<Value> {
    let replay = blocks.iter().find_map(|block| match block {
        ContentBlock::GeminiReplay {
            model: source,
            parts,
        } if source == model => Some(parts),
        _ => None,
    });
    let mut wire_calls = replay
        .into_iter()
        .flatten()
        .filter_map(|part| part.get("functionCall"));
    let mut parts = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text(text) if replay.is_none() && !text.is_empty() => {
                parts.push(json!({"text":text}))
            }
            ContentBlock::ToolCall(call) => {
                // Older models omit IDs. Their local correlation IDs must not
                // leak into the corresponding functionResponse on the wire.
                let send_id = wire_calls.next().is_none_or(|fc| fc["id"].is_string());
                calls.insert(&call.id, (&call.name, send_id));
                if replay.is_none() {
                    parts.push(json!({"functionCall":{"id":call.id,"name":call.name,"args":call.arguments}}));
                }
            }
            _ => {}
        }
    }
    replay.cloned().unwrap_or(parts)
}

/// Build a generateContent request. Tool declarations use the native JSON
/// Schema field so arbitrary JSON Schema is not parsed as Google's Schema proto.
pub fn build_body(request: &ChatRequest) -> Value {
    let mut body = json!({});
    let mut system = Vec::new();
    if let Some(text) = &request.system {
        system.push(json!({"text":text}));
    }
    let mut calls = HashMap::new();
    let mut turns: Vec<(&str, Vec<Value>)> = Vec::new();
    for message in &request.messages {
        let (role, parts) = match message.role {
            Role::System => {
                for block in &message.content {
                    if let ContentBlock::Text(text) = block {
                        system.push(json!({"text":text}));
                    }
                }
                continue;
            }
            Role::Assistant => (
                "model",
                model_parts(&message.content, &request.model, &mut calls),
            ),
            Role::User | Role::Tool => {
                let mut parts = Vec::new();
                for block in &message.content {
                    match block {
                        ContentBlock::Text(text) if !text.is_empty() => {
                            parts.push(json!({"text": text}))
                        }
                        ContentBlock::Image { media_type, data } => {
                            parts.push(json!({
                                "inlineData": {
                                    "mimeType": media_type,
                                    "data": data,
                                }
                            }));
                        }
                        ContentBlock::ToolResult(result) => {
                            let Some(&(name, send_id)) = calls.get(result.tool_call_id.as_str())
                            else {
                                // No matching call after history compaction.
                                parts.push(json!({"text":result.content}));
                                continue;
                            };
                            let response = if result.is_error {
                                json!({"error":result.content})
                            } else {
                                json!({"output":result.content})
                            };
                            let mut function = json!({"name":name,"response":response});
                            if send_id {
                                function["id"] = json!(result.tool_call_id);
                            }
                            parts.push(json!({"functionResponse":function}));
                        }
                        _ => {}
                    }
                }
                ("user", parts)
            }
        };
        if parts.is_empty() {
            continue;
        }
        // Parallel results from separate Tool messages form one user turn.
        if let Some((last_role, last_parts)) = turns.last_mut()
            && *last_role == role
        {
            last_parts.extend(parts);
        } else {
            turns.push((role, parts));
        }
    }
    if !system.is_empty() {
        body["systemInstruction"] = json!({"parts":system});
    }
    if !request.tools.is_empty() {
        if request.answer_only {
            body["toolConfig"] = json!({"functionCallingConfig":{"mode":"NONE"}});
        }
        let declarations: Vec<_> = request.tools.iter().map(|tool| json!({
            "name":tool.name, "description":tool.description, "parametersJsonSchema":tool.input_schema
        })).collect();
        body["tools"] = json!([{"functionDeclarations":declarations}]);
    }
    body["contents"] = Value::Array(
        turns
            .into_iter()
            .map(|(role, parts)| json!({"role":role,"parts":parts}))
            .collect(),
    );
    let mut config = json!({});
    if let Some(limit) = request.max_tokens {
        config["maxOutputTokens"] = json!(limit);
    }
    if let Some(temperature) = request.temperature {
        config["temperature"] = json!(temperature);
    }
    if let Some(effort) = request
        .reasoning_effort
        .as_deref()
        .and_then(crate::normalize_reasoning_effort)
    {
        // Argon and Carbon cannot disable thinking or use minimal/xhigh.
        // Never mix thinkingLevel with the deprecated thinkingBudget.
        let level = match effort.as_str() {
            "off" | "none" | "minimal" | "low" => Some("low"),
            "medium" => Some("medium"),
            "xhigh" | "max"
                if request.model.contains("gemini-4-neon")
                    || request.model.contains("gemini-4-hydrogen") =>
            {
                Some("xhigh")
            }
            "high" | "xhigh" | "max" => Some("high"),
            _ => None,
        };
        if let Some(level) = level {
            config["thinkingConfig"] = json!({"thinkingLevel":level,"includeThoughts":true});
        }
    }
    if config != json!({}) {
        body["generationConfig"] = config;
    }
    body
}

fn decode_stream(
    mut bytes: impl futures_util::Stream<Item = reqwest::Result<bytes::Bytes>> + Send + Unpin + 'static,
    model: String,
    resilience: Resilience,
) -> EventStream {
    Box::pin(async_stream::try_stream! {
        let mut decoder = SseDecoder::new();
        let mut state = GeminiState::default();
        'stream: while let Some(chunk) = bytes.next().await {
            for event in decoder.feed(&chunk?) {
                if event.data.trim() == "[DONE]" {
                    break 'stream;
                }
                let value: Value = serde_json::from_str(&event.data)?;
                for ev in state.handle(&value)? {
                    yield ev;
                }
            }
        }
        // Native SSE closes without a [DONE] sentinel. Don't execute tools
        // from a truncated response lacking the candidate's finishReason.
        let stop_reason = state.stop_reason.ok_or(WireError::UnexpectedEof)?;
        if let Some(ev) = super::complete_thinking(&mut state.thinking) {
            yield ev;
        }
        if state.needs_replay {
            yield StreamEvent::GeminiReplay { model, parts: state.parts };
        }
        resilience.record_usage(&state.usage);
        yield StreamEvent::Done { stop_reason, usage: state.usage };
    })
}

#[derive(Default)]
struct GeminiState {
    parts: Vec<Value>,
    needs_replay: bool,
    thinking: String,
    called_tool: bool,
    stop_reason: Option<StopReason>,
    usage: Usage,
}

impl GeminiState {
    fn handle(&mut self, value: &Value) -> Result<Vec<StreamEvent>> {
        if let Some(error) = value.get("error") {
            return Err(WireError::Provider(
                error["message"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| error.to_string()),
            ));
        }
        if let Some(reason) = value["promptFeedback"]["blockReason"].as_str() {
            return Err(WireError::Provider(format!(
                "Gemini blocked prompt: {reason}"
            )));
        }
        if let Some(metadata) = value.get("usageMetadata") {
            // Stream counters are cumulative. Cached tokens are included in
            // promptTokenCount; generated thoughts are billed separately.
            if let Some(prompt) = metadata["promptTokenCount"].as_u64() {
                self.usage.input_tokens = prompt
                    .saturating_add(metadata["toolUsePromptTokenCount"].as_u64().unwrap_or(0));
            }
            if let Some(cached) = metadata["cachedContentTokenCount"].as_u64() {
                self.usage.cache_read_tokens = cached;
            }
            if let Some(thoughts) = metadata["thoughtsTokenCount"].as_u64() {
                self.usage.reasoning_tokens = thoughts;
            }
            if let Some(total) = metadata["totalTokenCount"].as_u64() {
                self.usage.output_tokens = total.saturating_sub(self.usage.input_tokens);
            } else if metadata.get("candidatesTokenCount").is_some()
                || metadata.get("thoughtsTokenCount").is_some()
            {
                self.usage.output_tokens = metadata["candidatesTokenCount"]
                    .as_u64()
                    .unwrap_or(0)
                    .saturating_add(metadata["thoughtsTokenCount"].as_u64().unwrap_or(0));
            }
        }
        let mut events = Vec::new();
        let candidate = &value["candidates"][0];
        for part in candidate["content"]["parts"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let thought = part["thought"] == true;
            if !thought && let Some(ev) = super::complete_thinking(&mut self.thinking) {
                events.push(ev);
            }
            let signed = part["thoughtSignature"].is_string();
            self.needs_replay |= signed;
            if let Some(call) = part.get("functionCall") {
                static NEXT_CALL: AtomicU64 = AtomicU64::new(1);
                let name = call["name"]
                    .as_str()
                    .filter(|name| !name.is_empty())
                    .ok_or_else(|| {
                        WireError::Provider("Gemini functionCall missing name".into())
                    })?;
                let id = match call["id"].as_str() {
                    Some(id) => id.to_owned(),
                    None => {
                        self.needs_replay = true;
                        format!("gemini_call_{}", NEXT_CALL.fetch_add(1, Ordering::Relaxed))
                    }
                };
                let args = match call.get("args") {
                    Some(Value::Object(args)) => serde_json::to_string(args)?,
                    None | Some(Value::Null) => "{}".into(),
                    _ => {
                        return Err(WireError::Provider(
                            "invalid Gemini functionCall arguments".into(),
                        ));
                    }
                };
                events.push(StreamEvent::ToolCallStart {
                    id: id.clone(),
                    name: name.into(),
                });
                events.push(StreamEvent::ToolCallDelta {
                    id,
                    arguments_delta: args,
                });
                self.called_tool = true;
            } else if let Some(text) = part["text"].as_str() {
                if !text.is_empty() {
                    if thought {
                        self.thinking.push_str(text);
                        events.push(StreamEvent::ThinkingDelta { text: text.into() });
                    } else {
                        events.push(StreamEvent::TextDelta { text: text.into() });
                    }
                }
            } else if !signed {
                continue;
            }
            self.parts.push(part.clone());
        }
        if let Some(reason) = candidate["finishReason"].as_str() {
            self.stop_reason = Some(match reason {
                "STOP" if self.called_tool => StopReason::ToolUse,
                "STOP" => StopReason::EndTurn,
                "MAX_TOKENS" => StopReason::MaxTokens,
                "SAFETY"
                | "BLOCKLIST"
                | "PROHIBITED_CONTENT"
                | "RECITATION"
                | "MALFORMED_FUNCTION_CALL"
                | "UNEXPECTED_TOOL_CALL" => {
                    return Err(WireError::Provider(format!("Gemini stopped: {reason}")));
                }
                other => StopReason::Other(other.into()),
            });
        }
        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Message, ToolCall, ToolResult, ToolSpec};
    use futures_util::TryStreamExt;

    const ARGON: &str = "gemini-4-argon";

    #[test]
    fn native_request_uses_versioned_url_and_go_headers() {
        // Build only; no HTTP request is sent.
        let provider = Gemini::new(
            "https://opencode.ai/inference/go/google/v1beta/",
            "test-key",
        )
        .with_header("X-Request-Id", "override");
        let mut request = ChatRequest::new("models/gemini-4-argon");
        request.session_id = Some("sess_example".into());
        let http = provider.request(&request).unwrap().build().unwrap();
        assert_eq!(
            http.url().as_str(),
            "https://opencode.ai/inference/go/google/v1beta/models/gemini-4-argon:streamGenerateContent?alt=sse"
        );
        assert_eq!(http.headers()["x-goog-api-key"], "test-key");
        assert_eq!(http.headers()["x-request-id"], "override");
        assert_eq!(http.headers()["x-opencode-session"], "example");
        assert_eq!(http.headers()["x-session-id"], "example");
    }

    #[test]
    fn argon_efforts_and_tool_schema_are_native() {
        let mut req = ChatRequest::new(ARGON);
        req.system = Some("static".into());
        req.messages.push(Message::user("hello"));
        req.tools.push(ToolSpec {
            name: "Read".into(), description: "Read a file".into(),
            input_schema: json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
        });
        req.max_tokens = Some(65536);
        req.temperature = Some(0.5);
        let body = build_body(&req);
        assert_eq!(body["systemInstruction"]["parts"][0]["text"], "static");
        assert_eq!(
            body["contents"][0],
            json!({"role":"user","parts":[{"text":"hello"}]})
        );
        assert_eq!(
            body["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"],
            req.tools[0].input_schema
        );
        assert_eq!(
            body["generationConfig"],
            json!({"maxOutputTokens":65536,"temperature":0.5})
        );
        for (input, level) in [
            ("low", "low"),
            (" MEDIUM ", "medium"),
            ("high", "high"),
            ("off", "low"),
            ("xhigh", "high"),
        ] {
            req.reasoning_effort = Some(input.into());
            assert_eq!(
                build_body(&req)["generationConfig"]["thinkingConfig"],
                json!({"thinkingLevel":level,"includeThoughts":true})
            );
        }
        req.reasoning_effort = Some("not a level".into());
        assert!(
            build_body(&req)["generationConfig"]
                .get("thinkingConfig")
                .is_none()
        );
    }

    fn mock_stream(frames: &[Value], resilience: Resilience) -> EventStream {
        let data: String = frames
            .iter()
            .map(|v| format!("data: {v}\r\n\r\n"))
            .collect();
        let chunks: Vec<_> = data
            .as_bytes()
            .chunks(7)
            .map(|chunk| Ok(bytes::Bytes::copy_from_slice(chunk)))
            .collect();
        decode_stream(futures_util::stream::iter(chunks), ARGON.into(), resilience)
    }

    fn result(id: &str, error: bool) -> Message {
        Message::new(
            Role::Tool,
            vec![ContentBlock::ToolResult(ToolResult {
                tool_call_id: id.into(),
                content: "result".into(),
                is_error: error,
            })],
        )
    }

    #[tokio::test]
    async fn signed_parallel_calls_and_text_survive_multiple_turns_and_reload() {
        let parts = json!([
            {"text":"任务","thoughtSignature":"signed-text"},
            {"functionCall":{"id":"a","name":"Read","args":{"path":"a"}},"thoughtSignature":"signed-call"},
            {"functionCall":{"id":"b","name":"Read","args":{"path":"b"}}}
        ]);
        let frames = [json!({"candidates":[{"content":{"parts":parts},"finishReason":"STOP"}]})];
        let events = mock_stream(&frames, Resilience::new())
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert!(matches!(
            events.last(),
            Some(StreamEvent::Done {
                stop_reason: StopReason::ToolUse,
                ..
            })
        ));
        let mut blocks = vec![];
        for event in events {
            match event {
                StreamEvent::TextDelta { text } => blocks.push(ContentBlock::Text(text)),
                StreamEvent::ToolCallStart { id, name } => {
                    blocks.push(ContentBlock::ToolCall(ToolCall {
                        id,
                        name,
                        arguments: Value::Null,
                    }))
                }
                StreamEvent::ToolCallDelta {
                    id,
                    arguments_delta,
                } => {
                    let Some(ContentBlock::ToolCall(call)) = blocks.last_mut() else {
                        panic!("missing ToolCallStart")
                    };
                    assert_eq!(call.id, id);
                    call.arguments = serde_json::from_str(&arguments_delta).unwrap();
                }
                StreamEvent::GeminiReplay { model, parts } => {
                    blocks.push(ContentBlock::GeminiReplay { model, parts })
                }
                StreamEvent::Done { .. } => {}
                _ => panic!("unexpected event"),
            }
        }
        let mut request = ChatRequest::new(ARGON);
        request.messages = vec![
            Message::user("read"),
            Message::assistant(blocks),
            result("a", false),
            result("b", true),
        ];
        let body = build_body(&request);
        assert_eq!(body["contents"][1]["parts"], parts);
        assert_eq!(
            body["contents"][2],
            json!({"role":"user","parts":[
                {"functionResponse":{"name":"Read","id":"a","response":{"output":"result"}}},
                {"functionResponse":{"name":"Read","id":"b","response":{"error":"result"}}}
            ]})
        );
        let answer = vec![
            json!({"text":"done"}),
            json!({"text":"","thoughtSignature":"signed-tail"}),
        ];
        let frames = [json!({"candidates":[{"content":{"parts":answer},"finishReason":"STOP"}]})];
        let events = mock_stream(&frames, Resilience::new())
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        let StreamEvent::GeminiReplay {
            model,
            parts: saved,
        } = &events[1]
        else {
            panic!("missing signed text")
        };
        request.messages.push(Message::assistant(vec![
            ContentBlock::text("done"),
            ContentBlock::GeminiReplay {
                model: model.clone(),
                parts: saved.clone(),
            },
        ]));
        request.messages.push(Message::user("next"));
        request.messages =
            serde_json::from_str(&serde_json::to_string(&request.messages).unwrap()).unwrap();
        let body = build_body(&request);
        assert_eq!(body["contents"][1]["parts"], parts);
        assert_eq!(body["contents"][3]["parts"], json!(answer));
        request.model = "gemini-4-carbon".into();
        let other = build_body(&request);
        assert!(!other.to_string().contains("thoughtSignature"));
        assert_eq!(
            other["contents"][1]["parts"][1]["functionCall"],
            parts[1]["functionCall"]
        );
        assert_eq!(other["contents"][3]["parts"], json!([{"text":"done"}]));
    }

    #[tokio::test]
    async fn cumulative_usage_thoughts_cache_and_budget_are_counted_once() {
        let resilience = Resilience::new().with_budget(crate::Budget::new(100));
        let frames = [
            json!({"candidates":[{"content":{"parts":[{"text":"plan","thought":true}]}}],"usageMetadata":{"promptTokenCount":20,"cachedContentTokenCount":4}}),
            json!({"candidates":[{"content":{"parts":[{"text":"answer"}]},"finishReason":"MAX_TOKENS"}]}),
            json!({"usageMetadata":{"promptTokenCount":20,"candidatesTokenCount":5,"thoughtsTokenCount":3,"totalTokenCount":28}}),
        ];
        let events = mock_stream(&frames, resilience.clone())
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(
            events,
            vec![
                StreamEvent::ThinkingDelta {
                    text: "plan".into()
                },
                StreamEvent::ThinkingBlockComplete {
                    text: "plan".into(),
                    signature: String::new()
                },
                StreamEvent::TextDelta {
                    text: "answer".into()
                },
                StreamEvent::Done {
                    stop_reason: StopReason::MaxTokens,
                    usage: Usage {
                        input_tokens: 20,
                        output_tokens: 8,
                        cache_read_tokens: 4,
                        cache_write_tokens: 0,
                        reasoning_tokens: 3,
                    }
                },
            ]
        );
        assert_eq!(resilience.budget.unwrap().lock().unwrap().spent(), 28);
        let mut state = GeminiState::default();
        state.handle(&json!({"usageMetadata":{"promptTokenCount":20,"candidatesTokenCount":5,"thoughtsTokenCount":3}})).unwrap();
        assert_eq!(state.usage.total(), 28);
        assert_eq!(state.usage.reasoning_tokens, 3);
    }

    #[tokio::test]
    async fn errors_and_truncation_never_yield_success() {
        for frame in [
            json!({"error":{"message":"bad request"}}),
            json!({"promptFeedback":{"blockReason":"SAFETY"}}),
            json!({"candidates":[{"finishReason":"MALFORMED_FUNCTION_CALL"}]}),
            json!({"candidates":[{"content":{"parts":[{"functionCall":{"name":"Read"}}]}}]}),
        ] {
            let result = mock_stream(&[frame], Resilience::new())
                .try_collect::<Vec<_>>()
                .await;
            assert!(matches!(
                result,
                Err(WireError::Provider(_) | WireError::UnexpectedEof)
            ));
        }
    }

    #[test]
    fn serializes_user_image_as_inline_data() {
        let request = ChatRequest {
            model: "gemini-2.5-pro".into(),
            messages: vec![Message::user_blocks(vec![
                ContentBlock::text("inspect"),
                ContentBlock::image("image/webp", "AAAA"),
            ])],
            ..ChatRequest::default()
        };
        let body = build_body(&request);
        let parts = body["contents"][0]["parts"].as_array().unwrap();
        assert_eq!(parts[0]["text"], "inspect");
        assert_eq!(parts[1]["inlineData"]["mimeType"], "image/webp");
        assert_eq!(parts[1]["inlineData"]["data"], "AAAA");
    }
}
