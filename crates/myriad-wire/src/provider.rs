//! The provider abstraction every backend implements.

use std::pin::Pin;

use async_trait::async_trait;
use futures_util::Stream;

use crate::error::Result;
use crate::protocol::{Message, StreamEvent, ToolSpec};

/// A fully materialised request for one model turn.
#[derive(Debug, Clone, Default)]
pub struct ChatRequest {
    pub model: String,
    /// Static system prompt (kept stable to protect prompt caching).
    pub system: Option<String>,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
}

impl ChatRequest {
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            ..Self::default()
        }
    }
}

/// Stream of incremental events produced by a provider.
pub type EventStream = Pin<Box<dyn Stream<Item = Result<StreamEvent>> + Send>>;

/// A streaming chat-completion backend.
#[async_trait]
pub trait Provider: Send + Sync {
    /// Stable provider identifier (`openai`, `anthropic`, ...).
    fn name(&self) -> &str;

    /// Start a streaming completion.
    async fn stream(&self, request: ChatRequest) -> Result<EventStream>;
}
