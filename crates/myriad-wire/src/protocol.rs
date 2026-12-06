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
    /// Model reasoning (DeepSeek `reasoning_content`, Anthropic thinking).
    Thinking(String),
    /// A request from the model to run a tool.
    ToolCall(ToolCall),
    /// The output of a previously requested tool.
    ToolResult(ToolResult),
}

impl ContentBlock {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text(text.into())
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
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl Usage {
    pub fn total(&self) -> u64 {
        self.input_tokens + self.output_tokens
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
    Thinking {
        text: String,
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
            ContentBlock::Thinking(text) => Self::Thinking { text: text.clone() },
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
            ContentBlockRepr::Thinking { text } => Self::Thinking(text),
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
            ContentBlock::Thinking("plan".into()),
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
}
