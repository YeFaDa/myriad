//! L1 wire layer for Myriad.
//!
//! Provides multi-provider LLM streaming clients, reasoning/tool-call
//! adaptation, rate limiting, backoff, and cost-budget circuit breaking.

pub mod error;
pub mod models;
pub mod protocol;
pub mod provider;
pub mod providers;
pub mod resilience;
pub mod sse;

pub use error::{Result, WireError};
pub use models::{
    CatalogAuth, ModelInfo, fetch_models, normalize_reasoning_effort, normalize_reasoning_efforts,
    validate_effort_against_levels, validate_reasoning_effort,
};
pub use protocol::{
    ContentBlock, Message, Role, StopReason, StreamEvent, ToolCall, ToolResult, ToolSpec, Usage,
};
pub use provider::{
    ChatRequest, EventStream, Provider, attribution_headers, is_opencode_go_base_url,
};
pub use resilience::{Budget, Resilience, RetryPolicy, TokenBucket};

pub const CRATE_NAME: &str = "myriad-wire";
