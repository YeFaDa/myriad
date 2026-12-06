//! Error types for the wire layer.

use thiserror::Error;

/// Errors produced by the wire layer.
#[derive(Debug, Error)]
pub enum WireError {
    #[error("http request failed: {0}")]
    Http(#[from] reqwest::Error),

    #[error("invalid response payload: {0}")]
    Json(#[from] serde_json::Error),

    #[error("provider returned an error: {0}")]
    Provider(String),

    #[error("stream ended unexpectedly")]
    UnexpectedEof,

    #[error("unsupported provider: {0}")]
    UnsupportedProvider(String),

    #[error("token budget exhausted: {spent}/{limit} tokens spent")]
    BudgetExceeded { spent: u64, limit: u64 },
}

pub type Result<T> = std::result::Result<T, WireError>;
