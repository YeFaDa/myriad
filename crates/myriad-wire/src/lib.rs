//! L1 wire layer for Myriad.
//!
//! Provides multi-provider LLM streaming clients, reasoning/tool-call
//! adaptation, rate limiting, backoff, and cost-budget circuit breaking.

pub mod error;
pub mod protocol;
pub mod provider;
pub mod providers;
pub mod resilience;
pub mod sse;

pub use error::{Result, WireError};
pub use protocol::{
    ContentBlock, Message, Role, StopReason, StreamEvent, ToolCall, ToolResult, ToolSpec, Usage,
};
pub use provider::{ChatRequest, EventStream, Provider};
pub use resilience::{Budget, Resilience, RetryPolicy, TokenBucket};

pub const CRATE_NAME: &str = "myriad-wire";
