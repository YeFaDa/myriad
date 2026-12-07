//! Dynamic model catalog discovery (`GET /models`).
//!
//! Works with standard OpenAI / Anthropic `/models` endpoints as well as
//! enriched gateways such as OpenCode Zen / Go (`https://opencode.ai/zen/go/v1/models`),
//! capturing `recommended_api`, context/output limits, reasoning efforts,
//! and per-protocol base URLs.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::Result;
use crate::resilience::Resilience;

const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Auth style used when querying `/models`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogAuth {
    /// `Authorization: Bearer <key>` (OpenAI, DeepSeek, OpenCode Go/Zen, ...).
    Bearer,
    /// `x-api-key: <key>` + `anthropic-version` (Anthropic Messages API).
    AnthropicKey,
}

/// One model entry discovered from a provider's `/models` endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owned_by: Option<String>,
    /// Recommended wire protocol (`chat-completions`, `responses`, `messages`, ...).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recommended_api: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_limit: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_limit: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning_efforts: Vec<String>,
    /// Per-protocol base URLs exposed by multi-protocol gateways (e.g. OpenCode Go).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub api_endpoints: BTreeMap<String, String>,
}

/// Build the `/models` URL from a provider `base_url` without duplicating `/v1`.
pub fn models_endpoint(base_url: &str, auth: CatalogAuth) -> String {
    let trimmed = base_url.trim_end_matches('/');
    match auth {
        CatalogAuth::AnthropicKey if !trimmed.ends_with("/v1") => format!("{trimmed}/v1/models"),
        _ => format!("{trimmed}/models"),
    }
}

/// Parse a `/models` JSON payload (`{"data": [...]}` or top-level `[...]`).
pub fn parse_models_response(value: &Value) -> Vec<ModelInfo> {
    let items = value
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| value.as_array());
    let Some(items) = items else {
        return Vec::new();
    };

    items
        .iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_str)?.to_string();
            let name = item
                .get("name")
                .or_else(|| item.get("display_name"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let owned_by = item
                .get("owned_by")
                .and_then(Value::as_str)
                .map(str::to_string);
            let recommended_api = item
                .get("recommended_api")
                .and_then(Value::as_str)
                .map(str::to_string);
            let context_limit = item.pointer("/limit/context").and_then(Value::as_u64);
            let output_limit = item.pointer("/limit/output").and_then(Value::as_u64);
            let reasoning_efforts = item
                .pointer("/capabilities/reasoning/effort")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();

            let mut api_endpoints = BTreeMap::new();
            if let Some(apis) = item.get("api").and_then(Value::as_object) {
                for (proto, spec) in apis {
                    if let Some(url) = spec.get("base_url").and_then(Value::as_str) {
                        api_endpoints.insert(proto.clone(), url.to_string());
                    }
                }
            }

            Some(ModelInfo {
                id,
                name,
                owned_by,
                recommended_api,
                context_limit,
                output_limit,
                reasoning_efforts,
                api_endpoints,
            })
        })
        .collect()
}

/// Fetch the live model list from a provider's `/models` endpoint.
pub async fn fetch_models(
    base_url: &str,
    api_key: &str,
    auth: CatalogAuth,
    extra_headers: &[(String, String)],
    resilience: &Resilience,
) -> Result<Vec<ModelInfo>> {
    let client = reqwest::Client::new();
    let url = models_endpoint(base_url, auth);
    let response = resilience
        .send(|| {
            let mut builder = client.get(&url);
            builder = match auth {
                CatalogAuth::Bearer => builder.bearer_auth(api_key),
                CatalogAuth::AnthropicKey => builder
                    .header("x-api-key", api_key)
                    .header("anthropic-version", ANTHROPIC_VERSION),
            };
            for (name, value) in extra_headers {
                builder = builder.header(name, value);
            }
            builder
        })
        .await?;

    let value: Value = response.json().await?;
    Ok(parse_models_response(&value))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn builds_models_endpoint_without_duplicate_v1() {
        assert_eq!(
            models_endpoint("https://opencode.ai/zen/go/v1/", CatalogAuth::Bearer),
            "https://opencode.ai/zen/go/v1/models"
        );
        assert_eq!(
            models_endpoint("https://api.anthropic.com", CatalogAuth::AnthropicKey),
            "https://api.anthropic.com/v1/models"
        );
        assert_eq!(
            models_endpoint(
                "https://opencode.ai/inference/go/anthropic/v1",
                CatalogAuth::AnthropicKey
            ),
            "https://opencode.ai/inference/go/anthropic/v1/models"
        );
    }

    #[test]
    fn parses_standard_and_opencode_go_catalogs() {
        let payload = json!({
            "object": "list",
            "data": [
                {
                    "id": "deepseek-v4.1-flash",
                    "name": "DeepSeek V4.1 Flash",
                    "owned_by": "opencode",
                    "recommended_api": "chat-completions",
                    "limit": { "context": 1000000, "output": 384000 },
                    "capabilities": {
                        "reasoning": { "supported": true, "effort": ["low", "high", "max"] }
                    },
                    "api": {
                        "chat-completions": {
                            "base_url": "https://opencode.ai/inference/go/openai/v1"
                        }
                    }
                },
                {
                    "id": "gpt-4o",
                    "owned_by": "openai"
                }
            ]
        });

        let models = parse_models_response(&payload);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "deepseek-v4.1-flash");
        assert_eq!(
            models[0].recommended_api.as_deref(),
            Some("chat-completions")
        );
        assert_eq!(models[0].context_limit, Some(1_000_000));
        assert_eq!(models[0].output_limit, Some(384_000));
        assert_eq!(models[0].reasoning_efforts, vec!["low", "high", "max"]);
        assert_eq!(
            models[0]
                .api_endpoints
                .get("chat-completions")
                .map(String::as_str),
            Some("https://opencode.ai/inference/go/openai/v1")
        );
        assert_eq!(models[1].id, "gpt-4o");
        assert!(models[1].recommended_api.is_none());
    }
}
