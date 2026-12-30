//! The provider abstraction every backend implements.

use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures_util::Stream;

use crate::error::Result;
use crate::protocol::{Message, StreamEvent, ToolSpec};

static REQUEST_SEQ: AtomicU64 = AtomicU64::new(1);

/// A fully materialised request for one model turn.
#[derive(Debug, Clone, Default)]
pub struct ChatRequest {
    pub model: String,
    /// Static system prompt (kept stable to protect prompt caching).
    pub system: Option<String>,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    /// Request a text-only conclusion without removing cached tool definitions.
    pub answer_only: bool,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    /// Optional thinking / reasoning effort (`off`, `low`, `medium`, `high`, `max`).
    pub reasoning_effort: Option<String>,
    /// Stable per-session identifier used for gateway affinity & prompt caching.
    pub session_id: Option<String>,
    /// Optional Anthropic prompt-cache TTL (`"5m"` or `"1h"`).
    pub cache_ttl: Option<String>,
}

/// Returns true only for OpenCode Go endpoints (`host=opencode.ai` or `*.opencode.ai`,
/// `path=/zen/go/v1` or routed `/inference/go/...`).
pub fn is_opencode_go_base_url(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url.trim()) else {
        return false;
    };
    let host_ok = url.host_str().is_some_and(|host| {
        host.eq_ignore_ascii_case("opencode.ai")
            || host.to_ascii_lowercase().ends_with(".opencode.ai")
    });
    let path = url.path().trim_end_matches('/').to_ascii_lowercase();
    let path_ok =
        path == "/zen/go/v1" || path == "/inference/go" || path.starts_with("/inference/go/");
    host_ok && path_ok
}

/// Build per-request attribution headers (`x-request-id`, `x-session-id`, and
/// `x-opencode-session` exclusively for OpenCode Go endpoints).
pub fn attribution_headers(
    base_url: &str,
    session_id: Option<&str>,
) -> Vec<(&'static str, String)> {
    let mut headers = Vec::with_capacity(3);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default();
    let seq = REQUEST_SEQ.fetch_add(1, Ordering::Relaxed);
    headers.push(("x-request-id", format!("req-{stamp:x}-{seq:04x}")));

    if let Some(raw) = session_id {
        let normalized = raw
            .strip_prefix("subagent_agent_")
            .or_else(|| raw.strip_prefix("sess_"))
            .unwrap_or(raw)
            .trim();
        if !normalized.is_empty() {
            headers.push(("x-session-id", normalized.to_string()));
            if is_opencode_go_base_url(base_url) {
                headers.push(("x-opencode-session", normalized.to_string()));
            }
        }
    }
    headers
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_opencode_go_base_url_only() {
        assert!(is_opencode_go_base_url("https://opencode.ai/zen/go/v1"));
        assert!(is_opencode_go_base_url("https://opencode.ai/zen/go/v1/"));
        assert!(is_opencode_go_base_url(
            "https://api.opencode.ai/ZEN/GO/V1///"
        ));
        assert!(!is_opencode_go_base_url("https://opencode.ai/zen/v1"));
        assert!(!is_opencode_go_base_url("https://api.deepseek.com/v1"));
        assert!(!is_opencode_go_base_url(
            "https://evil-opencode.ai/zen/go/v1"
        ));
        assert!(!is_opencode_go_base_url("not a url"));
    }

    #[test]
    fn attribution_headers_scope_opencode_session_and_strip_prefixes() {
        let go_headers = attribution_headers("https://opencode.ai/zen/go/v1/", Some("sess_abc123"));
        assert!(go_headers.iter().any(|(k, _)| *k == "x-request-id"));
        assert!(
            go_headers
                .iter()
                .any(|(k, v)| *k == "x-session-id" && v == "abc123")
        );
        assert!(
            go_headers
                .iter()
                .any(|(k, v)| *k == "x-opencode-session" && v == "abc123")
        );

        let subagent_headers = attribution_headers(
            "https://opencode.ai/zen/go/v1",
            Some("subagent_agent_xyz789"),
        );
        assert!(
            subagent_headers
                .iter()
                .any(|(k, v)| *k == "x-opencode-session" && v == "xyz789")
        );

        let other_headers = attribution_headers("https://api.deepseek.com", Some("sess_abc123"));
        assert!(
            other_headers
                .iter()
                .any(|(k, v)| *k == "x-session-id" && v == "abc123")
        );
        assert!(
            !other_headers
                .iter()
                .any(|(k, _)| *k == "x-opencode-session")
        );
    }
}
