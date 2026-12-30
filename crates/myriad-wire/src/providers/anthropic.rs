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
                    .header("anthropic-version", ANTHROPIC_VERSION)
                    .json(&body);
                if crate::is_opencode_go_base_url(&self.base_url) {
                    builder = builder.bearer_auth(&self.api_key);
                } else {
                    builder = builder.header("x-api-key", &self.api_key);
                }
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
                            for ev in state.drain_thinking_blocks() {
                                yield ev;
                            }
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
            for ev in state.drain_thinking_blocks() {
                yield ev;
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

/// Claude family/version parsed from a model id (e.g. `claude-sonnet-4-6` -> (4, 6)).
///
/// Anchored on the family name: the adjacent major[.minor] digits after the
/// family are parsed, so leading numeric prefixes (`v2-`) and trailing date
/// suffixes (`-20251001`) are ignored.
fn claude_version(model: &str) -> Option<(u32, u32)> {
    let m = model.to_ascii_lowercase();
    let families = ["opus", "sonnet", "haiku", "fable", "mythos"];
    let (pos, family) = families
        .iter()
        .filter_map(|f| m.find(f).map(|i| (i, *f)))
        .min_by_key(|(i, _)| *i)?;
    let rest = m[pos + family.len()..].trim_start_matches(['-', '_', '.']);
    fn digit_run(s: &str) -> &str {
        let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
        &s[..end]
    }
    let major_str = digit_run(rest);
    if major_str.is_empty() || major_str.len() > 3 {
        return None;
    }
    let major: u32 = major_str.parse().ok()?;
    let after = rest[major_str.len()..].trim_start_matches(['-', '_', '.']);
    let minor_str = digit_run(after);
    // A long digit run here is a date suffix (e.g. `-20250514`), not a minor.
    let minor: u32 = if minor_str.is_empty() || minor_str.len() > 3 {
        0
    } else {
        minor_str.parse().unwrap_or(0)
    };
    Some((major, minor))
}

fn claude_always_thinking(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    m.contains("fable") || m.contains("mythos")
}

/// Whether `output_config.effort: "xhigh"` is accepted for this model
/// (Opus 4.7+, Sonnet 5+, Haiku 5.5+, Fable/Mythos). Sending it to e.g.
/// Sonnet 4.6 is a 400, so callers omit the field there instead.
fn claude_supports_xhigh(model: &str) -> bool {
    if claude_always_thinking(model) {
        return true;
    }
    let m = model.to_ascii_lowercase();
    let Some((major, minor)) = claude_version(model) else {
        return false;
    };
    if m.contains("opus") {
        major > 4 || (major == 4 && minor >= 7)
    } else if m.contains("sonnet") {
        major >= 5
    } else if m.contains("haiku") {
        major > 5 || (major == 5 && minor >= 5)
    } else {
        false
    }
}

/// Models that reject a non-default `temperature` outright (regardless of
/// thinking state): the same late-generation set as `xhigh` support.
fn claude_rejects_temperature(model: &str) -> bool {
    claude_supports_xhigh(model)
}

/// Newer Claude families take adaptive thinking + `output_config.effort`;
/// older ones take an explicit `budget_tokens` (opencode's per-protocol split).
fn claude_adaptive(model: &str) -> bool {
    if claude_always_thinking(model) {
        return true;
    }
    match claude_version(model) {
        Some((major, minor)) => major > 4 || (major == 4 && minor >= 6),
        None => false,
    }
}

fn model_family(model: &str) -> String {
    model.to_ascii_lowercase()
}

fn is_minimax_adaptive(model: &str) -> bool {
    model_family(model).starts_with("minimax-m3")
}

fn is_minimax_fixed(model: &str) -> bool {
    model_family(model).starts_with("minimax-m2.7")
}

fn is_qwen_toggle(model: &str) -> bool {
    let model = model_family(model);
    model.starts_with("qwen3.7-") || model.starts_with("qwen3.6-")
}

fn is_qwen_effort(model: &str) -> bool {
    let model = model_family(model);
    model.starts_with("qwen3.8-") || model == "qwen4-max"
}

fn is_mimo_toggle(model: &str) -> bool {
    model_family(model).starts_with("mimo-v2.6-")
}

fn is_kimi_manual_toggle(model: &str) -> bool {
    model_family(model).starts_with("kimi-k2.7-code")
}

fn is_kimi_effort_only(model: &str) -> bool {
    model_family(model).starts_with("kimi-k3")
}

fn is_claude_family(model: &str) -> bool {
    model_family(model).contains("claude")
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
                for block in &message.content {
                    match block {
                        ContentBlock::Text(text) if !text.is_empty() => {
                            blocks.push(json!({ "type": "text", "text": text }));
                        }
                        ContentBlock::Image { media_type, data } => {
                            blocks.push(json!({
                                "type": "image",
                                "source": {
                                    "type": "base64",
                                    "media_type": media_type,
                                    "data": data,
                                },
                            }));
                        }
                        _ => {}
                    }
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
                // Emit blocks in their original order: thinking blocks must
                // precede the tool_use they belong to, and reordering
                // (collect-all-thinking-first) corrupts interleaved
                // [thinking, tool, thinking, tool] sequences. Consecutive
                // text blocks merge into one. Signed blocks round-trip
                // verbatim; unsigned `Thinking` and empty-signature blocks
                // are dropped (the API rejects thinking without a
                // signature); redacted blocks pass through untouched.
                let mut blocks: Vec<Value> = Vec::new();
                for block in &message.content {
                    match block {
                        ContentBlock::ThinkingSigned { text, signature }
                            if !signature.is_empty() =>
                        {
                            blocks.push(json!({
                                "type": "thinking",
                                "thinking": text,
                                "signature": signature,
                            }));
                        }
                        ContentBlock::RedactedThinking { data } => {
                            blocks.push(json!({
                                "type": "redacted_thinking",
                                "data": data,
                            }));
                        }
                        ContentBlock::Text(text) if !text.is_empty() => match blocks.last_mut() {
                            Some(last)
                                if last.get("type").and_then(Value::as_str) == Some("text") =>
                            {
                                let merged =
                                    format!("{}{text}", last["text"].as_str().unwrap_or(""));
                                last["text"] = json!(merged);
                            }
                            _ => blocks.push(json!({ "type": "text", "text": text })),
                        },
                        ContentBlock::ToolCall(call) => {
                            blocks.push(json!({
                                "type": "tool_use",
                                "id": call.id,
                                "name": call.name,
                                "input": call.arguments,
                            }));
                        }
                        ContentBlock::GeminiReplay { .. } => {}
                        _ => {}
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
    let mut messages: Vec<Value> = merged
        .into_iter()
        .map(|(role, blocks)| json!({ "role": role, "content": blocks }))
        .collect();

    // Rolling prompt-cache breakpoints on up to the last 2 user turns (never
    // on thinking/redacted_thinking, and placed BEFORE trailing ephemeral
    // `<system-reminder>` blocks so reminders can change freely without
    // busting the cached message prefix). Combined with 1 system + 1 tools
    // marker, total stays within Anthropic's 4-breakpoint cap.
    let cc = cache_control(request.cache_ttl.as_deref());
    let mut message_breakpoints = 0usize;
    for msg in messages.iter_mut().rev() {
        if message_breakpoints >= 2 {
            break;
        }
        if msg.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        if let Some(blocks) = msg.get_mut("content").and_then(Value::as_array_mut) {
            let stable_target = blocks
                .iter()
                .rposition(|block| match block.get("type").and_then(Value::as_str) {
                    Some("tool_result") => true,
                    Some("text") => !block
                        .get("text")
                        .and_then(Value::as_str)
                        .is_some_and(|t| t.trim_start().starts_with("<system-reminder>")),
                    _ => false,
                })
                .or_else(|| {
                    blocks.iter().rposition(|block| {
                        matches!(
                            block.get("type").and_then(Value::as_str),
                            Some("text" | "tool_result")
                        )
                    })
                });
            if let Some(idx) = stable_target {
                blocks[idx]["cache_control"] = cc.clone();
                message_breakpoints += 1;
            }
        }
    }

    let mut body = json!({
        "model": request.model,
        "messages": messages,
        "max_tokens": request.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
        "stream": true,
    });
    if let Some(system) = &request.system
        && !system.is_empty()
    {
        body["system"] = split_system_for_cache(system, request.cache_ttl.as_deref());
    }
    let mut thinking_enabled = false;
    if let Some(raw_effort) = &request.reasoning_effort {
        // Empty string is the no-effort default (same as `None`).
        if !raw_effort.trim().is_empty() {
            let normalized = crate::normalize_reasoning_effort(raw_effort);
            let effort = normalized.as_deref().unwrap_or_default();
            let disabled = matches!(effort, "off" | "none" | "disabled");
            let malformed = normalized.is_none();
            let model = request.model.as_str();
            if is_minimax_fixed(model) {
                // This model has a fixed reasoning mode and rejects controls.
            } else if !malformed && is_minimax_adaptive(model) {
                body["thinking"] = json!({
                    "type": if disabled { "disabled" } else { "adaptive" }
                });
                thinking_enabled = !disabled;
            } else if !malformed && (is_qwen_toggle(model) || is_mimo_toggle(model)) {
                body["thinking"] = json!({
                    "type": if disabled { "disabled" } else { "enabled" }
                });
                thinking_enabled = !disabled;
            } else if !malformed && is_kimi_manual_toggle(model) {
                if !disabled {
                    body["thinking"] = json!({ "type": "enabled" });
                    thinking_enabled = true;
                }
            } else if !malformed && is_qwen_effort(model) {
                if disabled {
                    body["thinking"] = json!({ "type": "disabled" });
                } else {
                    body["thinking"] = json!({ "type": "enabled" });
                    if let Some(mapped) = match effort {
                        "minimal" => Some("low"),
                        "low" | "medium" | "high" | "xhigh" | "max" => Some(effort),
                        _ => None,
                    } {
                        body["output_config"] = json!({ "effort": mapped });
                    }
                    thinking_enabled = true;
                }
            } else if !malformed
                && !is_claude_family(model)
                && matches!(effort, "enabled" | "disabled")
            {
                if disabled {
                    body["thinking"] = json!({ "type": "disabled" });
                } else {
                    body["thinking"] = json!({ "type": "adaptive" });
                    body["output_config"] = json!({ "effort": "high" });
                    thinking_enabled = true;
                }
            } else if !malformed
                && (is_kimi_effort_only(model) || model_family(model).starts_with("gpt-"))
            {
                // Kimi K3 and GPT routed through Anthropic accept effort
                // through output_config without a Claude thinking envelope.
                if !disabled {
                    let mapped = match effort {
                        "minimal" => Some("low"),
                        "low" | "medium" | "high" | "max" => Some(effort),
                        "xhigh" => Some("xhigh"),
                        _ => None,
                    };
                    if let Some(mapped) = mapped {
                        body["output_config"] = json!({ "effort": mapped });
                    }
                }
            } else if !malformed {
                if disabled {
                    if claude_always_thinking(model) {
                        body["thinking"] = json!({ "type": "adaptive", "display": "summarized" });
                        body["output_config"] = json!({ "effort": "low" });
                        thinking_enabled = true;
                    } else if claude_adaptive(model) {
                        body["thinking"] = json!({ "type": "disabled" });
                    }
                } else if claude_adaptive(model) {
                    body["thinking"] = json!({ "type": "adaptive", "display": "summarized" });
                    let mapped = match effort {
                        "minimal" => Some("low"),
                        "low" | "medium" | "high" | "max" => Some(effort),
                        "xhigh" if claude_supports_xhigh(model) => Some("xhigh"),
                        _ => None,
                    };
                    if let Some(mapped) = mapped {
                        body["output_config"] = json!({ "effort": mapped });
                    }
                    thinking_enabled = true;
                } else {
                    let budget = match effort {
                        "minimal" => 1024u32,
                        "low" => 4096,
                        "medium" => 10240,
                        "high" => 24576,
                        "xhigh" => 28672,
                        "max" => 32768,
                        _ => match effort.parse::<u32>() {
                            Ok(0) => 1024,
                            Ok(1) => 2048,
                            Ok(2) => 4096,
                            Ok(3) => 8192,
                            Ok(4) => 16384,
                            Ok(_) => 32768,
                            Err(_) => 10240,
                        },
                    };
                    body["thinking"] = json!({ "type": "enabled", "budget_tokens": budget });
                    let current_max = body["max_tokens"].as_u64().unwrap_or(0) as u32;
                    if current_max <= budget {
                        body["max_tokens"] = json!(budget + 2048);
                    }
                    thinking_enabled = true;
                }
            }
        }
    }
    // Anthropic requires temperature=1 when extended thinking is enabled.
    // Omitting it uses the required default and avoids a provider-side 400.
    // Late-generation models reject non-default temperature outright,
    // thinking or not — never send it there.
    if !thinking_enabled
        && !claude_rejects_temperature(&request.model)
        && let Some(temperature) = request.temperature
    {
        body["temperature"] = json!(temperature);
    }
    if !request.tools.is_empty() {
        if request.answer_only {
            body["tool_choice"] = json!({"type":"none"});
        }
        let mut tools: Vec<Value> = request
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "input_schema": tool.input_schema,
                })
            })
            .collect();
        if let Some(last) = tools.last_mut() {
            last["cache_control"] = cc;
        }
        body["tools"] = Value::Array(tools);
    }
    body
}

fn cache_control(ttl: Option<&str>) -> Value {
    match ttl.map(str::trim) {
        Some("1h") => json!({ "type": "ephemeral", "ttl": "1h" }),
        _ => json!({ "type": "ephemeral" }),
    }
}

/// Split a system prompt at the earliest dynamic suffix so Anthropic caches
/// only the stable prefix (base prompt, role, skills, project rules).
fn split_system_for_cache(system: &str, ttl: Option<&str>) -> Value {
    let cc = cache_control(ttl);
    const BOUNDARIES: &[&str] = &[
        "\n\n## Context\n",
        "\n\n<orchestrator_",
        "\n\n<free_mode>",
        "\n\n<memory>",
        "\n\n<routing>",
        "\n\n<project_memory>",
        "\nProject evidence:",
    ];
    let split_at = BOUNDARIES
        .iter()
        .filter_map(|marker| system.find(marker))
        .min();
    if let Some(idx) = split_at {
        let static_part = &system[..idx];
        let dynamic_part = &system[idx..];
        if !static_part.trim().is_empty() && !dynamic_part.trim().is_empty() {
            return json!([
                {
                    "type": "text",
                    "text": static_part,
                    "cache_control": cc,
                },
                {
                    "type": "text",
                    "text": dynamic_part,
                }
            ]);
        }
    }
    json!([{
        "type": "text",
        "text": system,
        "cache_control": cc,
    }])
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
    // Keep Anthropic's disjoint counters until the last cumulative update.
    usage: Usage,
    tool_ids: HashMap<u64, String>,
    /// Per-block-index thinking accumulators (text, signature). Keyed by
    /// block index so interleaved thinking blocks keep their own signature
    /// pairing instead of being concatenated into one corrupt string.
    thinking_blocks: HashMap<u64, (String, String)>,
}

impl AnthropicState {
    fn update_usage(&mut self, usage: &Value) {
        // Deltas may supply only a subset of the cumulative counters.
        for (name, counter) in [
            ("input_tokens", &mut self.usage.input_tokens),
            ("output_tokens", &mut self.usage.output_tokens),
            ("cache_read_input_tokens", &mut self.usage.cache_read_tokens),
            (
                "cache_creation_input_tokens",
                &mut self.usage.cache_write_tokens,
            ),
        ] {
            if let Some(tokens) = usage.get(name).and_then(Value::as_u64) {
                *counter = tokens;
            }
        }
    }

    /// Translate one streamed event into zero or more events.
    pub fn handle(&mut self, value: &Value) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        match value.get("type").and_then(Value::as_str) {
            Some("message_start") => {
                if let Some(usage) = value.pointer("/message/usage") {
                    self.update_usage(usage);
                }
            }
            Some("content_block_start") => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0);
                if let Some(block) = value.get("content_block") {
                    match block.get("type").and_then(Value::as_str) {
                        Some("tool_use") => {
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
                        Some("thinking") => {
                            let initial = block
                                .get("thinking")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let signature =
                                block["signature"].as_str().unwrap_or_default().to_owned();
                            if !initial.is_empty() {
                                events.push(StreamEvent::ThinkingDelta {
                                    text: initial.clone(),
                                });
                            }
                            if !signature.is_empty() {
                                events.push(StreamEvent::ThinkingSignature {
                                    signature: signature.clone(),
                                });
                            }
                            self.thinking_blocks.insert(index, (initial, signature));
                        }
                        Some("redacted_thinking") => {
                            let data = block
                                .get("data")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            events.push(StreamEvent::RedactedThinking { data });
                        }
                        _ => {}
                    }
                }
            }
            Some("content_block_stop") => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0);
                if let Some((text, signature)) = self.thinking_blocks.remove(&index) {
                    events.push(StreamEvent::ThinkingBlockComplete { text, signature });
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
                            if let Some(slot) = self.thinking_blocks.get_mut(&index) {
                                slot.0.push_str(text);
                            }
                            events.push(StreamEvent::ThinkingDelta {
                                text: text.to_string(),
                            });
                        }
                        Some("signature_delta") => {
                            let signature = delta
                                .get("signature")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            if let Some(slot) = self.thinking_blocks.get_mut(&index) {
                                slot.1.push_str(signature);
                            }
                            if !signature.is_empty() {
                                events.push(StreamEvent::ThinkingSignature {
                                    signature: signature.to_string(),
                                });
                            }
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
                if let Some(usage) = value.get("usage") {
                    self.update_usage(usage);
                }
            }
            _ => {}
        }
        events
    }

    /// Flush any thinking blocks that never saw `content_block_stop`
    /// (truncated streams), in block-index order.
    pub fn drain_thinking_blocks(&mut self) -> Vec<StreamEvent> {
        let mut indices: Vec<u64> = self.thinking_blocks.keys().copied().collect();
        indices.sort_unstable();
        indices
            .into_iter()
            .filter_map(|index| self.thinking_blocks.remove(&index))
            .map(|(text, signature)| StreamEvent::ThinkingBlockComplete { text, signature })
            .collect()
    }

    /// Terminal event summarising the turn.
    pub fn finish(&mut self) -> StreamEvent {
        let mut usage = std::mem::take(&mut self.usage);
        // Normalize the final snapshot to the inclusive prompt size once.
        usage.input_tokens = usage
            .input_tokens
            .saturating_add(usage.cache_read_tokens)
            .saturating_add(usage.cache_write_tokens);
        StreamEvent::Done {
            stop_reason: self.stop_reason.take().unwrap_or(StopReason::EndTurn),
            usage,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Message, ToolResult};

    #[test]
    fn merges_partial_usage_snapshots_without_double_counting() {
        let mut state = AnthropicState::default();
        state.handle(&json!({"type":"message_start","message":{"usage":{
            "input_tokens":1, "cache_read_input_tokens":3, "cache_creation_input_tokens":2
        }}}));
        let update = json!({"type":"message_delta","usage":{
            "input_tokens":4,"cache_read_input_tokens":6,"output_tokens":5
        }});
        state.handle(&update);
        state.handle(&update);
        state.handle(&json!({"type":"message_delta","usage":{"output_tokens":7}}));
        let StreamEvent::Done { usage, .. } = state.finish() else {
            panic!()
        };
        assert_eq!(usage.input_tokens, 12);
        assert_eq!(usage.output_tokens, 7);
        assert_eq!(usage.cache_write_tokens, 2);
        assert_eq!(usage.cache_hit_rate(), Some(0.5));
    }

    #[test]
    fn initial_thinking_and_signature_are_streamed_and_retained() {
        let mut state = AnthropicState::default();
        let start = state.handle(&json!({"type":"content_block_start","index":1,
            "content_block":{"type":"thinking", "thinking":"plan", "signature":"sig"}
        }));
        assert!(matches!(&start[..], [StreamEvent::ThinkingDelta { text },
            StreamEvent::ThinkingSignature { signature }] if text == "plan" && signature == "sig"));
        state.handle(&json!({"type":"content_block_delta","index":1,
            "delta":{"type":"signature_delta","signature":"-end"}
        }));
        let stop = state.handle(&json!({"type":"content_block_stop","index":1}));
        assert!(
            matches!(&stop[..], [StreamEvent::ThinkingBlockComplete { text, signature }]
            if text == "plan" && signature == "sig-end")
        );
        assert!(state.drain_thinking_blocks().is_empty());
    }

    #[test]
    fn parses_text_thinking_and_tool_use() {
        let mut state = AnthropicState::default();
        let events = [
            json!({"type":"message_start","message":{"usage":{"input_tokens":12,"output_tokens":1,"cache_read_input_tokens":5,"cache_creation_input_tokens":3}}}),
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
                        input_tokens: 20,
                        output_tokens: 7,
                        cache_read_tokens: 5,
                        cache_write_tokens: 3,
                        reasoning_tokens: 0,
                    }
                );
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn maps_opencode_go_anthropic_model_effort_shapes() {
        let make = |model: &str, effort: &str| ChatRequest {
            model: model.into(),
            reasoning_effort: Some(effort.into()),
            ..ChatRequest::default()
        };

        let body = build_body(&make("minimax-m3", "enabled"));
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert!(body.get("output_config").is_none());
        let body = build_body(&make("minimax-m3", "disabled"));
        assert_eq!(body["thinking"]["type"], "disabled");

        let body = build_body(&make("minimax-m2.7", "enabled"));
        assert!(body.get("thinking").is_none());
        assert!(body.get("output_config").is_none());

        for model in ["qwen3.7-max", "qwen3.7-plus", "qwen3.7-flash"] {
            let body = build_body(&make(model, "disabled"));
            assert_eq!(body["thinking"]["type"], "disabled", "{model}");
            let body = build_body(&make(model, "enabled"));
            assert_eq!(body["thinking"]["type"], "enabled", "{model}");
            assert!(body["thinking"].get("budget_tokens").is_none(), "{model}");
        }

        for model in ["mimo-v2.6-flash", "mimo-v2.6-pro"] {
            let body = build_body(&make(model, "disabled"));
            assert_eq!(body["thinking"]["type"], "disabled", "{model}");
            let body = build_body(&make(model, "enabled"));
            assert_eq!(body["thinking"]["type"], "enabled", "{model}");
        }

        let body = build_body(&make("qwen3.8-max", "xhigh"));
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["output_config"]["effort"], "xhigh");
        assert!(body["thinking"].get("budget_tokens").is_none());
        let body = build_body(&make("qwen3.8-flash", "medium"));
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["output_config"]["effort"], "medium");

        for (model, effort) in [("kimi-k3", "max"), ("gpt-5.6-sol", "xhigh")] {
            let body = build_body(&make(model, effort));
            assert_eq!(body["output_config"]["effort"], effort);
            assert!(body.get("thinking").is_none());
        }
    }

    #[test]
    fn adaptive_claude_uses_adaptive_thinking_and_output_config_effort() {
        let request = ChatRequest {
            model: "claude-sonnet-4-6".into(),
            system: None,
            messages: vec![Message::user("go")],
            tools: vec![],
            max_tokens: None,
            temperature: Some(0.2),
            reasoning_effort: Some("high".into()),
            session_id: None,
            answer_only: false,
            cache_ttl: None,
        };
        let body = build_body(&request);
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["thinking"]["display"], "summarized");
        assert_eq!(body["output_config"]["effort"], "high");
        assert!(body.get("temperature").is_none());
    }

    #[test]
    fn signed_thinking_blocks_round_trip_verbatim_first() {
        let request = ChatRequest {
            model: "claude-sonnet-4-6".into(),
            system: None,
            messages: vec![
                Message::user("go"),
                Message::assistant(vec![
                    ContentBlock::ThinkingSigned {
                        text: "plan".into(),
                        signature: "sig123".into(),
                    },
                    ContentBlock::text("hi"),
                    ContentBlock::ToolCall(crate::protocol::ToolCall {
                        id: "tool_1".into(),
                        name: "Read".into(),
                        arguments: json!({}),
                    }),
                ]),
            ],
            tools: vec![],
            max_tokens: None,
            temperature: None,
            reasoning_effort: None,
            session_id: None,
            answer_only: false,
            cache_ttl: None,
        };
        let body = build_body(&request);
        let content = &body["messages"][1]["content"];
        assert_eq!(content[0]["type"], "thinking");
        assert_eq!(content[0]["thinking"], "plan");
        assert_eq!(content[0]["signature"], "sig123");
        assert_eq!(content[1]["type"], "text");
        assert_eq!(content[2]["type"], "tool_use");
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
            answer_only: false,
            cache_ttl: None,
        };
        let body = build_body(&request);
        assert_eq!(body["system"][0]["text"], "sys");
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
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
            answer_only: false,
            cache_ttl: None,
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

    #[test]
    fn none_disables_thinking_and_keeps_temperature() {
        let request = ChatRequest {
            reasoning_effort: Some("none".into()),
            temperature: Some(0.7),
            ..ChatRequest::default()
        };
        let body = build_body(&request);
        assert!(body.get("thinking").is_none());
        assert!((body["temperature"].as_f64().unwrap() - 0.7).abs() < 1e-6);
    }

    #[test]
    fn thinking_omits_temperature_to_avoid_provider_rejection() {
        let request = ChatRequest {
            reasoning_effort: Some("high".into()),
            temperature: Some(0.7),
            ..ChatRequest::default()
        };
        let body = build_body(&request);
        assert_eq!(body["thinking"]["type"], "enabled");
        assert!(body.get("temperature").is_none());
    }

    #[test]
    fn claude_version_anchors_on_family() {
        assert_eq!(claude_version("claude-sonnet-4-6"), Some((4, 6)));
        assert_eq!(claude_version("v2-claude-sonnet-4-6"), Some((4, 6)));
        assert_eq!(claude_version("claude-haiku-5-5"), Some((5, 5)));
        assert_eq!(claude_version("claude-sonnet-4.5"), Some((4, 5)));
        assert_eq!(claude_version("claude-sonnet-4.6"), Some((4, 6)));
        assert_eq!(claude_version("claude-sonnet-4-6-20260201"), Some((4, 6)));
        assert_eq!(claude_version("claude-opus-4-5-20251101"), Some((4, 5)));
        assert_eq!(claude_version("gpt-5"), None);
        assert!(!claude_adaptive("claude-sonnet-4.5"));
        assert!(claude_adaptive("claude-sonnet-4.6"));
        assert!(claude_adaptive("v2-claude-sonnet-4-6"));
        assert!(claude_adaptive("claude-haiku-5-5"));
    }

    #[test]
    fn adaptive_malformed_or_unknown_effort_omits_effort_field() {
        // Well-formed unknown level: adaptive thinking at provider default.
        let request = ChatRequest {
            model: "claude-sonnet-4-6".into(),
            reasoning_effort: Some("ultra".into()),
            ..ChatRequest::default()
        };
        let body = build_body(&request);
        assert_eq!(body["thinking"]["type"], "adaptive", "{body}");
        assert!(body.get("output_config").is_none(), "{body}");

        // Malformed effort: no thinking config at all (provider default),
        // never an invented adaptive enable.
        for effort in ["not a level", "low;drop"] {
            let request = ChatRequest {
                model: "claude-sonnet-4-6".into(),
                reasoning_effort: Some(effort.into()),
                ..ChatRequest::default()
            };
            let body = build_body(&request);
            assert!(body.get("thinking").is_none(), "{effort}: {body}");
            assert!(body.get("output_config").is_none(), "{effort}: {body}");
        }
    }

    #[test]
    fn adaptive_effort_vocabulary_and_xhigh_gating() {
        // "minimal" is not an Anthropic effort value; it maps to "low".
        let request = ChatRequest {
            model: "claude-sonnet-4-6".into(),
            reasoning_effort: Some("minimal".into()),
            ..ChatRequest::default()
        };
        let body = build_body(&request);
        assert_eq!(body["output_config"]["effort"], "low", "{body}");

        // "xhigh" is rejected on Sonnet 4.6 (400) but valid on later models.
        for (model, expect_xhigh) in [
            ("claude-sonnet-4-6", false),
            ("claude-sonnet-5", true),
            ("claude-opus-4-7", true),
            ("claude-opus-4-6", false),
            ("claude-haiku-5-5", true),
            ("claude-haiku-4-5", false),
        ] {
            let request = ChatRequest {
                model: model.into(),
                reasoning_effort: Some("xhigh".into()),
                ..ChatRequest::default()
            };
            let body = build_body(&request);
            if expect_xhigh {
                assert_eq!(body["output_config"]["effort"], "xhigh", "{model}: {body}");
            } else {
                assert!(
                    body.get("output_config").is_none(),
                    "{model} must omit xhigh: {body}"
                );
            }
        }
    }

    #[test]
    fn manual_unknown_or_malformed_effort_maps_to_medium_budget() {
        // Well-formed unknown level keeps the historical medium fallback.
        let request = ChatRequest {
            model: "claude-sonnet-4-5".into(),
            reasoning_effort: Some("ultra".into()),
            ..ChatRequest::default()
        };
        let body = build_body(&request);
        assert_eq!(body["thinking"]["type"], "enabled", "{body}");
        assert_eq!(body["thinking"]["budget_tokens"], 10240, "{body}");

        // Malformed effort: no thinking at all (provider default = off for
        // manual models) instead of an invented medium budget.
        for effort in ["not a level", "low;drop"] {
            let request = ChatRequest {
                model: "claude-sonnet-4-5".into(),
                reasoning_effort: Some(effort.into()),
                ..ChatRequest::default()
            };
            let body = build_body(&request);
            assert!(body.get("thinking").is_none(), "{effort}: {body}");
        }
        // Known-level mapping is preserved.
        for (effort, budget) in [
            ("minimal", 1024),
            ("low", 4096),
            ("medium", 10240),
            ("high", 24576),
            ("xhigh", 28672),
            ("max", 32768),
            ("2", 4096),
        ] {
            let request = ChatRequest {
                model: "claude-sonnet-4-5".into(),
                reasoning_effort: Some(effort.into()),
                ..ChatRequest::default()
            };
            let body = build_body(&request);
            assert_eq!(
                body["thinking"]["budget_tokens"], budget,
                "{effort}: {body}"
            );
        }
    }

    #[test]
    fn empty_effort_is_no_effort_default() {
        let request = ChatRequest {
            model: "claude-sonnet-4-6".into(),
            reasoning_effort: Some("  ".into()),
            temperature: Some(0.7),
            ..ChatRequest::default()
        };
        let body = build_body(&request);
        assert!(body.get("thinking").is_none(), "{body}");
        assert!(body.get("output_config").is_none(), "{body}");
        assert!((body["temperature"].as_f64().unwrap() - 0.7).abs() < 1e-6);
    }

    #[test]
    fn off_on_always_thinking_models_maps_to_adaptive_low() {
        // Fable/Mythos cannot disable thinking; omitting the field would
        // leave adaptive on at default effort. Closest reachable: low.
        // Temperature must also be dropped (these models reject it).
        for effort in ["off", "none"] {
            for model in ["claude-fable-5", "claude-mythos-5"] {
                let request = ChatRequest {
                    model: model.into(),
                    reasoning_effort: Some(effort.into()),
                    temperature: Some(0.7),
                    ..ChatRequest::default()
                };
                let body = build_body(&request);
                assert_eq!(
                    body["thinking"]["type"], "adaptive",
                    "{model}/{effort}: {body}"
                );
                assert_eq!(
                    body["output_config"]["effort"], "low",
                    "{model}/{effort}: {body}"
                );
                assert!(
                    body.get("temperature").is_none(),
                    "{model}/{effort}: {body}"
                );
            }
        }
        // Adaptive-but-toggleable models get an explicit disabled.
        let request = ChatRequest {
            model: "claude-sonnet-4-6".into(),
            reasoning_effort: Some("off".into()),
            temperature: Some(0.7),
            ..ChatRequest::default()
        };
        let body = build_body(&request);
        assert_eq!(body["thinking"]["type"], "disabled", "{body}");
        // Sonnet 4.6 still accepts temperature when thinking is disabled.
        assert!(
            (body["temperature"].as_f64().unwrap() - 0.7).abs() < 1e-6,
            "{body}"
        );

        // Late-generation models reject temperature even with thinking off.
        let request = ChatRequest {
            model: "claude-sonnet-5".into(),
            reasoning_effort: Some("none".into()),
            temperature: Some(0.7),
            ..ChatRequest::default()
        };
        let body = build_body(&request);
        assert!(body.get("temperature").is_none(), "{body}");
    }

    #[test]
    fn interleaved_signed_thinking_keeps_original_order() {
        let call = |id: &str| {
            ContentBlock::ToolCall(crate::protocol::ToolCall {
                id: id.into(),
                name: "Read".into(),
                arguments: json!({"path": "a"}),
            })
        };
        let request = ChatRequest {
            model: "claude-sonnet-4-6".into(),
            messages: vec![
                Message::user("go"),
                Message::assistant(vec![
                    ContentBlock::ThinkingSigned {
                        text: "first".into(),
                        signature: "sig-a".into(),
                    },
                    call("c1"),
                    ContentBlock::ThinkingSigned {
                        text: "second".into(),
                        signature: "sig-b".into(),
                    },
                    call("c2"),
                ]),
            ],
            ..ChatRequest::default()
        };
        let body = build_body(&request);
        let types: Vec<&str> = body["messages"][1]["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["type"].as_str().unwrap())
            .collect();
        assert_eq!(types, vec!["thinking", "tool_use", "thinking", "tool_use"]);
    }

    #[test]
    fn empty_signature_dropped_empty_text_signed_kept_and_redacted_passthrough() {
        let request = ChatRequest {
            model: "claude-sonnet-4-6".into(),
            messages: vec![
                Message::user("go"),
                Message::assistant(vec![
                    ContentBlock::ThinkingSigned {
                        text: "unsigned-ish".into(),
                        signature: String::new(),
                    },
                    ContentBlock::ThinkingSigned {
                        text: String::new(),
                        signature: "sig-only".into(),
                    },
                    ContentBlock::RedactedThinking {
                        data: "opaque-blob".into(),
                    },
                    ContentBlock::text("hi"),
                ]),
            ],
            ..ChatRequest::default()
        };
        let body = build_body(&request);
        let content = &body["messages"][1]["content"];
        let types: Vec<&str> = content
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["type"].as_str().unwrap())
            .collect();
        assert_eq!(types, vec!["thinking", "redacted_thinking", "text"]);
        assert_eq!(content[0]["thinking"], "");
        assert_eq!(content[0]["signature"], "sig-only");
        assert_eq!(content[1]["data"], "opaque-blob");
    }

    #[test]
    fn stream_emits_per_block_thinking_completions_and_redacted() {
        let mut state = AnthropicState::default();
        let events = [
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"plan A"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-a"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"t1","name":"Read"}}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"content_block_start","index":2,"content_block":{"type":"redacted_thinking","data":"blob-2"}}),
            json!({"type":"content_block_start","index":3,"content_block":{"type":"thinking"}}),
            json!({"type":"content_block_delta","index":3,"delta":{"type":"signature_delta","signature":"sig-b"}}),
            json!({"type":"content_block_stop","index":3}),
        ];
        let mut out = Vec::new();
        for event in &events {
            out.extend(state.handle(event));
        }
        let completions: Vec<&StreamEvent> = out
            .iter()
            .filter(|ev| matches!(ev, StreamEvent::ThinkingBlockComplete { .. }))
            .collect();
        assert_eq!(completions.len(), 2);
        assert!(
            matches!(completions[0], StreamEvent::ThinkingBlockComplete { text, signature } if text == "plan A" && signature == "sig-a")
        );
        // Empty-text signed block (display: omitted) still completes.
        assert!(
            matches!(completions[1], StreamEvent::ThinkingBlockComplete { text, signature } if text.is_empty() && signature == "sig-b")
        );
        assert!(
            out.iter()
                .any(|ev| matches!(ev, StreamEvent::RedactedThinking { data } if data == "blob-2"))
        );
    }

    #[test]
    fn unsigned_thinking_blocks_are_dropped_signed_kept_first() {
        let request = ChatRequest {
            model: "claude-sonnet-4-6".into(),
            messages: vec![
                Message::user("go"),
                Message::assistant(vec![
                    ContentBlock::Thinking("draft".into()),
                    ContentBlock::ThinkingSigned {
                        text: "plan".into(),
                        signature: "sig123".into(),
                    },
                    ContentBlock::text("hi"),
                ]),
            ],
            ..ChatRequest::default()
        };
        let body = build_body(&request);
        let content = &body["messages"][1]["content"];
        assert_eq!(content.as_array().unwrap().len(), 2, "{content}");
        assert_eq!(content[0]["type"], "thinking");
        assert_eq!(content[0]["thinking"], "plan");
        assert_eq!(content[0]["signature"], "sig123");
        assert_eq!(content[1]["type"], "text");
    }

    #[test]
    fn empty_signature_delta_is_skipped() {
        let mut state = AnthropicState::default();
        let events = state.handle(
            &json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":""}}),
        );
        assert!(events.is_empty());
        let events = state.handle(
            &json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}),
        );
        assert!(
            matches!(&events[..], [StreamEvent::ThinkingSignature { signature }] if signature == "sig")
        );
    }

    #[test]
    fn attaches_ephemeral_cache_control_breakpoints_and_splits_dynamic_suffix() {
        let request = ChatRequest {
            model: "claude-sonnet-4-6".into(),
            system: Some("Static base prompt.\n\n## Context\n\n- Workspace: /tmp/demo".into()),
            messages: vec![
                Message::user("first"),
                Message::assistant(vec![ContentBlock::text("ok")]),
                Message::user("second"),
                Message::assistant(vec![ContentBlock::text("done")]),
                Message::user("third"),
            ],
            tools: vec![
                crate::protocol::ToolSpec {
                    name: "Read".into(),
                    description: "read".into(),
                    input_schema: json!({"type":"object"}),
                },
                crate::protocol::ToolSpec {
                    name: "Grep".into(),
                    description: "grep".into(),
                    input_schema: json!({"type":"object"}),
                },
            ],
            ..ChatRequest::default()
        };
        let body = build_body(&request);
        let sys = body["system"].as_array().unwrap();
        assert_eq!(sys.len(), 2);
        assert_eq!(sys[0]["text"], "Static base prompt.");
        assert_eq!(sys[0]["cache_control"]["type"], "ephemeral");
        assert!(sys[1].get("cache_control").is_none());

        let tools = body["tools"].as_array().unwrap();
        assert!(tools[0].get("cache_control").is_none());
        assert_eq!(tools[1]["cache_control"]["type"], "ephemeral");

        let msgs = body["messages"].as_array().unwrap();
        assert!(msgs[0]["content"][0].get("cache_control").is_none());
        assert_eq!(msgs[2]["content"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(msgs[4]["content"][0]["cache_control"]["type"], "ephemeral");
    }

    #[test]
    fn supports_one_hour_ttl_and_places_breakpoint_before_system_reminder() {
        let request = ChatRequest {
            model: "claude-sonnet-4-6".into(),
            system: Some("Static base prompt.".into()),
            cache_ttl: Some("1h".into()),
            messages: vec![
                Message::user("fix X"),
                Message::user("<system-reminder>\nmode=plan\n</system-reminder>"),
            ],
            tools: vec![crate::protocol::ToolSpec {
                name: "Read".into(),
                description: "read".into(),
                input_schema: json!({"type":"object"}),
            }],
            ..ChatRequest::default()
        };
        let body = build_body(&request);
        assert_eq!(
            body["system"][0]["cache_control"],
            json!({"type":"ephemeral","ttl":"1h"})
        );
        assert_eq!(
            body["tools"][0]["cache_control"],
            json!({"type":"ephemeral","ttl":"1h"})
        );
        let blocks = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(
            blocks[0]["cache_control"],
            json!({"type":"ephemeral","ttl":"1h"})
        );
        assert!(blocks[1].get("cache_control").is_none());
    }

    #[test]
    fn splits_project_memory_and_evidence_from_cached_prefix() {
        for suffix in [
            "\nProject evidence: `cargo test` passed its two most recent runs.",
            "\n\n<project_memory>\n- test-policy\n</project_memory>",
        ] {
            let sys = format!("Static base prompt.{suffix}");
            let parts = split_system_for_cache(&sys, None);
            let arr = parts.as_array().unwrap();
            assert_eq!(arr.len(), 2, "{sys}");
            assert_eq!(arr[0]["text"], "Static base prompt.");
            assert_eq!(arr[0]["cache_control"]["type"], "ephemeral");
            assert!(arr[1].get("cache_control").is_none());
        }
    }

    #[test]
    fn serializes_user_image_blocks() {
        let request = ChatRequest {
            model: "claude-sonnet-4-6".into(),
            messages: vec![Message::user_blocks(vec![
                ContentBlock::text("Look at this"),
                ContentBlock::image("image/png", "YWJj"),
            ])],
            ..ChatRequest::default()
        };
        let body = build_body(&request);
        let blocks = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(blocks[1]["type"], "image");
        assert_eq!(blocks[1]["source"]["type"], "base64");
        assert_eq!(blocks[1]["source"]["media_type"], "image/png");
        assert_eq!(blocks[1]["source"]["data"], "YWJj");
    }
}
