//! Provider-neutral conversation primitives shared by every backend.

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Who produced a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

/// A single block inside a message.
#[derive(Debug, Clone, PartialEq)]
pub enum ContentBlock {
    /// Plain assistant/user text.
    Text(String),
    /// Base64-encoded image attachment (`media_type` e.g. `image/png`).
    Image { media_type: String, data: String },
    /// Model reasoning (DeepSeek `reasoning_content`, Anthropic thinking).
    Thinking(String),
    /// Anthropic thinking block with its provider signature (required to
    /// round-trip thinking blocks verbatim on tool-use turns).
    ThinkingSigned { text: String, signature: String },
    /// Anthropic redacted thinking block: opaque encrypted `data` that must
    /// be returned verbatim on the next turn (no plaintext to show).
    RedactedThinking { data: String },
    /// Signed Gemini parts for exact same-model replay. Never display as text.
    GeminiReplay {
        model: String,
        parts: Vec<serde_json::Value>,
    },
    /// A request from the model to run a tool.
    ToolCall(ToolCall),
    /// The output of a previously requested tool.
    ToolResult(ToolResult),
}

impl ContentBlock {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text(text.into())
    }

    pub fn image(media_type: impl Into<String>, data: impl Into<String>) -> Self {
        Self::Image {
            media_type: media_type.into(),
            data: data.into(),
        }
    }
}

/// A model-issued tool invocation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
}

/// The result of executing a tool call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    pub tool_call_id: String,
    pub content: String,
    pub is_error: bool,
}

/// Tool definition exposed to the model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
}

/// Token accounting reported by a provider.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Prompt tokens served from the provider's cache.
    #[serde(default)]
    pub cache_read_tokens: u64,
    /// Prompt tokens written to the provider's cache.
    #[serde(default)]
    pub cache_write_tokens: u64,
    /// Output tokens spent on model reasoning/thinking, when reported.
    #[serde(default)]
    pub reasoning_tokens: u64,
}

impl Usage {
    pub fn total(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    /// Prompt cache hit rate (`read / input`) when the provider reported any
    /// cache activity.
    ///
    /// Invariant: `input_tokens` is the total prompt size including cache
    /// reads (and writes) — i.e. cache reads, cache writes, and uncached
    /// input. Adapters normalize provider counters into this shape (the
    /// Anthropic adapter sums its disjoint counters) so the formula is
    /// provider-independent. If a caller violates the invariant
    /// (`cache_read_tokens > input_tokens`), the rate is clamped to `1.0`
    /// via `.max()` rather than exceeding 1.
    pub fn cache_hit_rate(&self) -> Option<f64> {
        let hit = self.cache_read_tokens;
        if hit == 0 && self.cache_write_tokens == 0 {
            return None;
        }
        let total = self.input_tokens.max(hit);
        (total > 0).then(|| hit as f64 / total as f64)
    }
}

/// Why the model stopped generating.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    Other(String),
}

/// Incremental events emitted while a completion streams.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    TextDelta {
        text: String,
    },
    ThinkingDelta {
        text: String,
    },
    /// Anthropic `signature_delta` for the open thinking block.
    ThinkingSignature {
        signature: String,
    },
    /// Complete block for history, not an additional display delta. Unsigned
    /// reasoning uses an empty signature. Anthropic signatures must remain
    /// paired with the exact text of their individual blocks.
    ThinkingBlockComplete {
        text: String,
        signature: String,
    },
    /// Anthropic `redacted_thinking` block started; `data` must round-trip
    /// verbatim on the next request.
    RedactedThinking {
        data: String,
    },
    /// The canonical text and tool events are delivered separately.
    GeminiReplay {
        model: String,
        parts: Vec<serde_json::Value>,
    },
    ToolCallStart {
        id: String,
        name: String,
    },
    ToolCallDelta {
        id: String,
        arguments_delta: String,
    },
    Done {
        stop_reason: StopReason,
        usage: Usage,
    },
}

/// One entry of the conversation sent to a provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: Vec<ContentBlock>,
}

impl Message {
    pub fn new(role: Role, content: Vec<ContentBlock>) -> Self {
        Self { role, content }
    }

    pub fn user(text: impl Into<String>) -> Self {
        Self::new(Role::User, vec![ContentBlock::text(text)])
    }

    pub fn user_blocks(content: Vec<ContentBlock>) -> Self {
        Self::new(Role::User, content)
    }

    pub fn assistant(content: Vec<ContentBlock>) -> Self {
        Self::new(Role::Assistant, content)
    }
}

/// Wire representation of [`ContentBlock`] (internally tagged by `type`).
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ContentBlockRepr {
    Text {
        text: String,
    },
    Image {
        media_type: String,
        data: String,
    },
    Thinking {
        text: String,
    },
    ThinkingSigned {
        text: String,
        signature: String,
    },
    RedactedThinking {
        data: String,
    },
    GeminiReplay {
        model: String,
        parts: Vec<serde_json::Value>,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: serde_json::Value,
    },
    ToolResult {
        tool_call_id: String,
        content: String,
        is_error: bool,
    },
}

impl From<&ContentBlock> for ContentBlockRepr {
    fn from(block: &ContentBlock) -> Self {
        match block {
            ContentBlock::Text(text) => Self::Text { text: text.clone() },
            ContentBlock::Image { media_type, data } => Self::Image {
                media_type: media_type.clone(),
                data: data.clone(),
            },
            ContentBlock::Thinking(text) => Self::Thinking { text: text.clone() },
            ContentBlock::ThinkingSigned { text, signature } => Self::ThinkingSigned {
                text: text.clone(),
                signature: signature.clone(),
            },
            ContentBlock::RedactedThinking { data } => {
                Self::RedactedThinking { data: data.clone() }
            }
            ContentBlock::GeminiReplay { model, parts } => Self::GeminiReplay {
                model: model.clone(),
                parts: parts.clone(),
            },
            ContentBlock::ToolCall(call) => Self::ToolCall {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments: call.arguments.clone(),
            },
            ContentBlock::ToolResult(result) => Self::ToolResult {
                tool_call_id: result.tool_call_id.clone(),
                content: result.content.clone(),
                is_error: result.is_error,
            },
        }
    }
}

impl From<ContentBlockRepr> for ContentBlock {
    fn from(repr: ContentBlockRepr) -> Self {
        match repr {
            ContentBlockRepr::Text { text } => Self::Text(text),
            ContentBlockRepr::Image { media_type, data } => Self::Image { media_type, data },
            ContentBlockRepr::Thinking { text } => Self::Thinking(text),
            ContentBlockRepr::ThinkingSigned { text, signature } => {
                ContentBlock::ThinkingSigned { text, signature }
            }
            ContentBlockRepr::RedactedThinking { data } => ContentBlock::RedactedThinking { data },
            ContentBlockRepr::GeminiReplay { model, parts } => Self::GeminiReplay { model, parts },
            ContentBlockRepr::ToolCall {
                id,
                name,
                arguments,
            } => Self::ToolCall(ToolCall {
                id,
                name,
                arguments,
            }),
            ContentBlockRepr::ToolResult {
                tool_call_id,
                content,
                is_error,
            } => Self::ToolResult(ToolResult {
                tool_call_id,
                content,
                is_error,
            }),
        }
    }
}

impl Serialize for ContentBlock {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        ContentBlockRepr::from(self).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ContentBlock {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(ContentBlockRepr::deserialize(deserializer)?.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_roundtrips_through_json() {
        let message = Message::assistant(vec![
            ContentBlock::GeminiReplay {
                model: "gemini-4-argon".into(),
                parts: vec![serde_json::json!({"text":"hi", "thoughtSignature":"opaque"})],
            },
            ContentBlock::Thinking("plan".into()),
            ContentBlock::Image {
                media_type: "image/png".into(),
                data: "iVBORw0KGgo=".into(),
            },
            ContentBlock::Text("hi".into()),
            ContentBlock::ToolCall(ToolCall {
                id: "call_1".into(),
                name: "Read".into(),
                arguments: serde_json::json!({"path": "a.txt"}),
            }),
            ContentBlock::ToolResult(ToolResult {
                tool_call_id: "call_1".into(),
                content: "ok".into(),
                is_error: false,
            }),
        ]);
        let json = serde_json::to_string(&message).unwrap();
        let back: Message = serde_json::from_str(&json).unwrap();
        assert_eq!(message, back);
    }

    #[test]
    fn usage_cache_fields_default_and_roundtrip() {
        let back: Usage = serde_json::from_str(r#"{"input_tokens":10,"output_tokens":2}"#).unwrap();
        assert_eq!(back.cache_read_tokens, 0);
        assert_eq!(back.cache_write_tokens, 0);

        let usage = Usage {
            input_tokens: 10,
            output_tokens: 2,
            cache_read_tokens: 6,
            cache_write_tokens: 2,
            reasoning_tokens: 0,
        };
        let json = serde_json::to_string(&usage).unwrap();
        assert_eq!(serde_json::from_str::<Usage>(&json).unwrap(), usage);
    }

    #[test]
    fn cache_hit_rate_counts_reads_as_hits_and_uncached_or_written_as_misses() {
        assert_eq!(Usage::default().cache_hit_rate(), None);
        // OpenAI style: input includes cached tokens.
        let usage = Usage {
            input_tokens: 10,
            cache_read_tokens: 4,
            ..Usage::default()
        };
        assert_eq!(usage.cache_hit_rate(), Some(0.4));
        // Total prompt includes reads and writes, so 6 hits out of 10.
        let usage = Usage {
            input_tokens: 10,
            cache_read_tokens: 6,
            cache_write_tokens: 2,
            ..Usage::default()
        };
        assert_eq!(usage.cache_hit_rate(), Some(0.6));
        // cache_read > input (invariant violated) clamps to 1.0, never above.
        let usage = Usage {
            input_tokens: 4,
            cache_read_tokens: 10,
            ..Usage::default()
        };
        assert_eq!(usage.cache_hit_rate(), Some(1.0));
        // total() saturates instead of overflowing.
        let usage = Usage {
            input_tokens: u64::MAX,
            output_tokens: 1,
            ..Usage::default()
        };
        assert_eq!(usage.total(), u64::MAX);
    }
}
