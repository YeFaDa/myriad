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

/// Normalize one effort level (trim + lowercase). The live catalog is the
/// only authority: any well-formed single token, name or number, is kept
/// verbatim; empty/whitespace-bearing junk and leading/trailing punctuation
/// are rejected (internal `_`/`-`/`.` are allowed, so `1.5` stays valid).
pub fn normalize_reasoning_effort(effort: &str) -> Option<String> {
    // Pure catalog tokens: names (`ultra`) and numbers (`1`, `2`, `3`) alike.
    let lower = effort.trim().to_ascii_lowercase();
    let valid = !lower.is_empty()
        && lower.len() <= 32
        && lower
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && lower
            .as_bytes()
            .last()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && lower
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.');
    valid.then_some(lower)
}

/// Normalize a catalog list: lowercase, well-formed tokens only,
/// de-duplicated while preserving catalog order (open vocabulary).
pub fn normalize_reasoning_efforts<I, S>(efforts: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut normalized = Vec::new();
    for effort in efforts {
        if let Some(effort) = normalize_reasoning_effort(effort.as_ref())
            && !normalized.contains(&effort)
        {
            normalized.push(effort);
        }
    }
    normalized
}

/// Validate `effort` against an optional model ladder from the live catalog.
///
/// - `advertised == None`: catalog not loaded or model absent from catalog ->
///   retain the normalized effort verbatim.
/// - `advertised == Some(levels)`: model IS listed in the catalog -> retain
///   only when `levels` advertises it (including empty `[]`, which drops any
///   effort to `None`).
pub fn validate_effort_against_levels(
    effort: Option<&str>,
    advertised: Option<&[String]>,
) -> Option<String> {
    let normalized = effort.and_then(normalize_reasoning_effort)?;
    let Some(levels) = advertised else {
        return Some(normalized);
    };
    levels
        .iter()
        .any(|level| normalize_reasoning_effort(level).as_deref() == Some(normalized.as_str()))
        .then_some(normalized)
}

/// Validate `effort` for `model` against `catalog`:
/// - `catalog` empty or `model` not found -> retain normalized effort.
/// - `model` found -> retain only if `model`'s advertised `reasoning_efforts`
///   contains it (empty `reasoning_efforts` drops to `None`).
pub fn validate_reasoning_effort(
    effort: Option<&str>,
    catalog: &[ModelInfo],
    model: &str,
) -> Option<String> {
    if catalog.is_empty() {
        return validate_effort_against_levels(effort, None);
    }
    let Some(info) = catalog.iter().find(|m| m.id == model) else {
        return validate_effort_against_levels(effort, None);
    };
    validate_effort_against_levels(effort, Some(&info.normalized_reasoning_efforts()))
}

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

impl ModelInfo {
    /// Minimal catalog entry (`id` only, no capabilities).
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: None,
            owned_by: None,
            recommended_api: None,
            context_limit: None,
            output_limit: None,
            reasoning_efforts: Vec::new(),
            api_endpoints: BTreeMap::new(),
        }
    }

    /// Attach advertised reasoning levels (normalized on read).
    pub fn with_reasoning_efforts<I, S>(mut self, efforts: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.reasoning_efforts = normalize_reasoning_efforts(efforts);
        self
    }

    /// Canonical levels this model accepts, in catalog order.
    pub fn normalized_reasoning_efforts(&self) -> Vec<String> {
        normalize_reasoning_efforts(&self.reasoning_efforts)
    }

    /// Whether `effort` is one of this model's advertised canonical levels.
    pub fn supports_effort(&self, effort: &str) -> bool {
        normalize_reasoning_effort(effort)
            .is_some_and(|effort| self.normalized_reasoning_efforts().contains(&effort))
    }
}

/// Build the `/models` URL from a provider `base_url` without duplicating `/v1`.
pub fn models_endpoint(base_url: &str, auth: CatalogAuth) -> String {
    let trimmed = base_url.trim_end_matches('/');
    match auth {
        CatalogAuth::AnthropicKey if !trimmed.ends_with("/v1") => format!("{trimmed}/v1/models"),
        _ => format!("{trimmed}/models"),
    }
}

fn disabled(map: &serde_json::Map<String, Value>) -> bool {
    map.get("disabled").and_then(Value::as_bool) == Some(true)
        || map.get("enabled").and_then(Value::as_bool) == Some(false)
        || map.get("supported").and_then(Value::as_bool) == Some(false)
}

fn descriptor_level(map: &serde_json::Map<String, Value>) -> Option<String> {
    // First *scalar* level wins: a non-scalar `id` (object/bool) must not
    // poison the whole descriptor — fall through to name/level/value.
    for key in ["id", "name", "level", "value"] {
        match map.get(key) {
            Some(Value::String(s)) => return Some(s.clone()),
            Some(Value::Number(n)) => return Some(n.to_string()),
            _ => continue,
        }
    }
    None
}

/// Effort strings from one gateway field: plain strings, numbers, arrays of
/// descriptors (`{id|name|level|value}`), or a map `{ "high": { ... } }`
/// where the map key itself names the level (never recursing into arbitrary
/// nested config values like `thinking.type = "enabled"`).
fn effort_strings(value: &Value) -> Vec<String> {
    match value {
        Value::String(s) => vec![s.clone()],
        Value::Number(n) => vec![n.to_string()],
        Value::Array(arr) => arr
            .iter()
            .filter_map(|item| match item {
                Value::String(s) => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                Value::Object(map) if !disabled(map) => descriptor_level(map),
                _ => None,
            })
            .collect(),
        Value::Object(map) if disabled(map) => Vec::new(),
        Value::Object(map) => {
            if let Some(level) = descriptor_level(map) {
                return vec![level];
            }
            map.iter()
                .filter_map(|(key, v)| {
                    let normalized_key = key.trim().to_ascii_lowercase();
                    if matches!(
                        normalized_key.as_str(),
                        "supported"
                            | "enabled"
                            | "disabled"
                            | "type"
                            | "summary"
                            | "mode"
                            | "description"
                    ) {
                        return None;
                    }
                    // `none` is a selectable level on Go (e.g. hy4), unlike `off`.
                    if normalized_key == "off" {
                        return None;
                    }
                    match v {
                        Value::Null | Value::Bool(false) => None,
                        Value::String(s)
                            if matches!(
                                s.trim().to_ascii_lowercase().as_str(),
                                "disabled" | "off" | "none" | "false"
                            ) =>
                        {
                            None
                        }
                        Value::Object(inner) if disabled(inner) => None,
                        Value::Object(inner) => {
                            Some(descriptor_level(inner).unwrap_or_else(|| key.clone()))
                        }
                        _ => Some(key.clone()),
                    }
                })
                .collect()
        }
        _ => Vec::new(),
    }
}

/// Dynamically extract a model's advertised reasoning efforts from whatever
/// shape the gateway used. No invented levels: if the gateway lists none,
/// the model has no effort ladder in Myriad either.
fn extract_reasoning_efforts(item: &Value) -> Vec<String> {
    if item["supports_reasoning"] == false
        || item
            .pointer("/capabilities/reasoning")
            .is_some_and(|value| value == false || value.as_object().is_some_and(disabled))
    {
        return Vec::new();
    }
    const ARRAY_FIELDS: &[&str] = &[
        "/capabilities/reasoning/effort",
        "/capabilities/reasoning/efforts",
        "/capabilities/reasoning/levels",
        "/reasoning/effort",
        "/reasoning/efforts",
        "/capabilities/reasoning_effort",
        "/capabilities/reasoning_efforts",
    ];
    // A primary field that is present (with a level-shaped value) is
    // authoritative — including explicit empty, which must NOT fall
    // through to `variants` and resurrect levels the gateway withdrew
    // (validate_reasoning_effort treats listed-but-empty as "drop").
    // Null/bool placeholders are not level-shaped and are skipped.
    let level_shaped = |v: &Value| {
        matches!(
            v,
            Value::String(_) | Value::Number(_) | Value::Array(_) | Value::Object(_)
        )
    };
    for ptr in ARRAY_FIELDS {
        if let Some(v) = item.pointer(ptr).filter(|v| level_shaped(v)) {
            return normalize_reasoning_efforts(effort_strings(v));
        }
    }
    for key in ["reasoning_efforts", "reasoning_effort", "efforts"] {
        if let Some(v) = item.get(key).filter(|v| level_shaped(v)) {
            return normalize_reasoning_efforts(effort_strings(v));
        }
    }
    // OpenCode-style `variants: [{id: "high"}, ...]` (or a map shape
    // `{"high": {...}}`): keep vocabulary ids only.
    if let Some(variants) = item.get("variants") {
        let levels =
            normalize_reasoning_efforts(effort_strings(variants).into_iter().filter(|s| {
                // Variant ids include non-effort tiers (fast/priority);
                // keep every other well-formed level, future ones included.
                normalize_reasoning_effort(s).is_some()
                    && !matches!(
                        s.trim().to_ascii_lowercase().as_str(),
                        "fast" | "priority" | "default" | "auto" | "standard"
                    )
            }));
        if !levels.is_empty() {
            return levels;
        }
    }
    Vec::new()
}

/// Parse a `/models` response, a bare list, or a Myriad `{"models": [...]}` snapshot.
pub fn parse_models_response(value: &Value) -> Vec<ModelInfo> {
    let items = value
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| value.get("models").and_then(Value::as_array))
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
            let context_limit = item
                .pointer("/limit/context")
                .and_then(Value::as_u64)
                .or_else(|| item.get("context_limit").and_then(Value::as_u64));
            let output_limit = item
                .pointer("/limit/output")
                .and_then(Value::as_u64)
                .or_else(|| item.get("output_limit").and_then(Value::as_u64));
            let reasoning_efforts = extract_reasoning_efforts(item);

            let mut api_endpoints = BTreeMap::new();
            if let Some(apis) = item.get("api_endpoints").and_then(Value::as_object) {
                for (proto, url) in apis {
                    if let Some(url) = url.as_str() {
                        api_endpoints.insert(proto.clone(), url.to_string());
                    }
                }
            }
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
    fn extracts_efforts_from_alternate_gateway_shapes() {
        let v = json!({"data": [
            {"id": "a", "capabilities": {"reasoning": {"supported": true, "efforts": ["LOW", {"id": "high"}]}}},
            {"id": "b", "supports_reasoning": true, "recommended_api": "responses"},
            {"id": "c", "variants": [{"id": "fast"}, {"id": "max"}, {"id": "ultra"}]},
            {"id": "d", "capabilities": {"reasoning": {"supported": false}}, "variants": [{"id":"max"}]},
            {"id": "e", "reasoning_efforts": ["minimal", "high"]},
            {"id": "f", "reasoning_efforts": [1, 2, 3]}
        ]});
        let models = parse_models_response(&v);
        let find = |id: &str| {
            models
                .iter()
                .find(|m| m.id == id)
                .unwrap()
                .reasoning_efforts
                .clone()
        };
        assert_eq!(find("a"), vec!["low", "high"]);
        assert!(
            find("b").is_empty(),
            "no listed levels -> no invented ladder"
        );
        assert_eq!(find("c"), vec!["max", "ultra"]);
        assert!(find("d").is_empty());
        assert_eq!(find("e"), vec!["minimal", "high"]);
        assert_eq!(
            find("f"),
            vec!["1", "2", "3"],
            "numeric ladders pass through"
        );
    }

    #[test]
    fn extracts_efforts_from_map_and_object_shapes() {
        let v = json!({"data": [
            {"id": "g", "variants": {"fast": {}, "max": {}, "ultra": {}}},
            {"id": "h", "reasoning_efforts": {"low": true, "high": {"id": "high"}}},
            {"id": "i", "efforts": {"minimal": {"name": "minimal"}, "xhigh": {}}},
            {"id": "j", "capabilities": {"reasoning": {"effort": {"low": {}, "high": {}}}}},
            {"id": "k", "variants": {"low": {"level": "low"}, "medium": {"value": "medium"}}}
        ]});
        let models = parse_models_response(&v);
        let find = |id: &str| {
            models
                .iter()
                .find(|m| m.id == id)
                .unwrap()
                .reasoning_efforts
                .clone()
        };
        assert_eq!(find("g"), vec!["max", "ultra"]);
        // serde_json maps are key-sorted, so map shapes come back sorted.
        assert_eq!(find("h"), vec!["high", "low"]);
        assert_eq!(find("i"), vec!["minimal", "xhigh"]);
        assert_eq!(find("j"), vec!["high", "low"]);
        assert_eq!(find("k"), vec!["low", "medium"]);
    }

    #[test]
    fn ignores_reasoning_metadata_as_effort_names() {
        let value = json!({"data": [{
            "id": "m",
            "capabilities": {
                "reasoning": {
                    "effort": {
                        "supported": true,
                        "enabled": true,
                        "summary": "auto",
                        "type": "adaptive"
                    }
                }
            }
        }]});
        let models = parse_models_response(&value);
        assert!(models[0].reasoning_efforts.is_empty());
    }

    #[test]
    fn map_variants_ignore_nested_config_values_and_disabled_entries() {
        let v = json!({"data": [
            {"id": "nested", "variants": {
                "low": {"thinking": {"type": "enabled"}, "budget": 4096},
                "high": {"thinking": {"type": "enabled"}, "budget": 16384},
                "max": {"disabled": true}
            }},
            {"id": "bools", "reasoning_efforts": {"low": true, "high": false}}
        ]});
        let models = parse_models_response(&v);
        assert_eq!(models[0].reasoning_efforts, vec!["high", "low"]);
        assert_eq!(models[1].reasoning_efforts, vec!["low"]);
    }

    #[test]
    fn go_snapshot_preserves_routes_and_only_selectable_levels() {
        let payload = json!({"current":"hy4", "models":[
            {"id":"hy4", "recommended_api":"chat-completions",
             "api_endpoints":{"chat-completions":"https://opencode.ai/inference/go/openai/v1"},
             "reasoning_efforts":{"none":true,"high":{},"low":false}},
            {"id":"limited", "variants":[{"id":"low","enabled":false},
                {"id":"medium","disabled":true},{"id":"max"}]},
            {"id":"plain", "reasoning_efforts":{"id":"low","disabled":true}}
        ]});
        let models = parse_models_response(&payload);
        assert_eq!(models.len(), 3);
        assert_eq!(models[0].reasoning_efforts, ["high", "none"]);
        assert_eq!(models[1].reasoning_efforts, ["max"]);
        assert!(models[2].reasoning_efforts.is_empty());
        assert_eq!(
            models[0].api_endpoints["chat-completions"],
            "https://opencode.ai/inference/go/openai/v1"
        );
        assert_eq!(parse_models_response(&json!(models)), models);
    }

    #[test]
    fn explicit_empty_efforts_are_authoritative_over_variants() {
        let v = json!({"data": [
            {"id": "empty", "capabilities": {"reasoning": {"effort": []}}, "variants": [{"id": "max"}]},
            {"id": "null-then-variants", "reasoning_efforts": null, "variants": [{"id": "high"}]}
        ]});
        let models = parse_models_response(&v);
        assert_eq!(models[0].reasoning_efforts, Vec::<String>::new());
        assert_eq!(models[1].reasoning_efforts, vec!["high"]);
    }

    #[test]
    fn map_disabled_expressions_and_nonscalar_descriptor_id() {
        let v = json!({"data": [
            {"id": "m", "reasoning_efforts": {
                "low": {"enabled": false},
                "medium": null,
                "high": {"enabled": true},
                "off": {"budget": 0},
                "max": "disabled"
            }},
            {"id": "d", "reasoning_efforts": [{"id": {"nested": true}, "name": "high"}, {"id": "low"}]}
        ]});
        let models = parse_models_response(&v);
        assert_eq!(models[0].reasoning_efforts, vec!["high"]);
        assert_eq!(models[1].reasoning_efforts, vec!["high", "low"]);
    }

    #[test]
    fn validate_reasoning_effort_respects_catalog_presence() {
        let catalog = vec![
            ModelInfo::new("reasoning").with_reasoning_efforts(["low", "high"]),
            ModelInfo::new("plain"),
        ];
        // Empty catalog or missing model -> retain normalized effort.
        assert_eq!(
            validate_reasoning_effort(Some(" HIGH "), &[], "any").as_deref(),
            Some("high")
        );
        assert_eq!(
            validate_reasoning_effort(Some(" HIGH "), &catalog, "unlisted").as_deref(),
            Some("high")
        );
        // Listed model with ladder -> exact match kept, unadvertised dropped.
        assert_eq!(
            validate_reasoning_effort(Some(" High "), &catalog, "reasoning").as_deref(),
            Some("high")
        );
        assert_eq!(
            validate_reasoning_effort(Some("max"), &catalog, "reasoning"),
            None
        );
        // Listed model with empty ladder -> effort dropped to provider default.
        assert_eq!(
            validate_reasoning_effort(Some("high"), &catalog, "plain"),
            None
        );
    }

    #[test]
    fn open_vocabulary_preserves_future_levels() {
        // A gateway inventing `ultra` tomorrow must flow through untouched.
        assert_eq!(
            normalize_reasoning_effort(" Ultra ").as_deref(),
            Some("ultra")
        );
        assert_eq!(normalize_reasoning_effort("mega"), Some("mega".to_string()));
        assert_eq!(normalize_reasoning_effort("3"), Some("3".to_string()));
        assert_eq!(normalize_reasoning_effort("0"), Some("0".to_string()));
        assert_eq!(normalize_reasoning_effort(""), None);
        assert_eq!(normalize_reasoning_effort("not a level"), None);
        assert_eq!(normalize_reasoning_effort("low; DROP"), None);
        // Trailing/leading punctuation is junk; internal separators are fine.
        assert_eq!(normalize_reasoning_effort("low."), None);
        assert_eq!(normalize_reasoning_effort("low-"), None);
        assert_eq!(normalize_reasoning_effort("-low"), None);
        assert_eq!(normalize_reasoning_effort("_low"), None);
        assert_eq!(normalize_reasoning_effort("1.5"), Some("1.5".to_string()));
        assert_eq!(
            normalize_reasoning_effort("x-high"),
            Some("x-high".to_string())
        );
        assert_eq!(
            normalize_reasoning_efforts(["low", "ultra", "ULTRA", "high"]),
            vec!["low", "ultra", "high"]
        );
        let info = ModelInfo::new("future-model").with_reasoning_efforts(["low", "ultra"]);
        assert!(info.supports_effort("ultra"));
    }

    #[test]
    fn normalizes_effort_vocabulary_and_keeps_gateway_aliases() {
        assert_eq!(
            normalize_reasoning_efforts(["HIGH", "none", "low", "xhigh", "high", "max"]),
            vec!["high", "none", "low", "xhigh", "max"]
        );
        assert_eq!(
            normalize_reasoning_effort(" Minimal ").as_deref(),
            Some("minimal")
        );
        assert_eq!(normalize_reasoning_effort("OFF").as_deref(), Some("off"));
        assert!(normalize_reasoning_effort("medium").is_some());

        let info =
            ModelInfo::new("grok-4.7").with_reasoning_efforts(["low", "medium", "high", "xhigh"]);
        assert_eq!(
            info.reasoning_efforts,
            vec!["low", "medium", "high", "xhigh"]
        );
        assert!(info.supports_effort("high"));
        assert!(info.supports_effort("xhigh"));
    }

    #[test]
    #[ignore = "requires /tmp/live-models.json"]
    fn normalizes_live_catalog_fixture_when_available() {
        use crate::providers::{anthropic, openai, responses};

        let raw = std::fs::read_to_string("/tmp/live-models.json").unwrap();
        let value: Value = serde_json::from_str(&raw).unwrap();
        let models = parse_models_response(&value);
        assert!(!models.is_empty());
        let expected: Vec<ModelInfo> = serde_json::from_value(value["models"].clone()).unwrap();
        assert_eq!(
            models, expected,
            "all routes, limits and effort ladders must survive"
        );

        for model in &models {
            let api = model.recommended_api.as_deref().unwrap();
            assert!(crate::is_opencode_go_base_url(&model.api_endpoints[api]));
            for effort in model
                .reasoning_efforts
                .iter()
                .map(String::as_str)
                .chain(["unlisted"])
            {
                let mut request = crate::ChatRequest::new(&model.id);
                request.reasoning_effort =
                    validate_reasoning_effort(Some(effort), &models, &model.id);
                let selected = (effort != "unlisted").then_some(effort);
                assert_eq!(request.reasoning_effort.as_deref(), selected);
                match api {
                    "chat-completions" => assert_eq!(
                        openai::build_body(&request)["reasoning_effort"].as_str(),
                        selected
                    ),
                    "responses" => assert_eq!(
                        responses::build_body(&request)["reasoning"]["effort"].as_str(),
                        selected
                    ),
                    "messages" => {
                        let body = anthropic::build_body(&request);
                        if model.id.starts_with("qwen") {
                            let budget = selected.map(|level| match level {
                                "low" => 4096,
                                "medium" => 10240,
                                "high" => 24576,
                                "xhigh" => 28672,
                                _ => panic!("unexpected level {level}"),
                            });
                            assert_eq!(body["thinking"]["budget_tokens"].as_u64(), budget);
                        } else {
                            assert_eq!(body["output_config"]["effort"].as_str(), selected);
                        }
                        assert_eq!(body.get("thinking").is_some(), selected.is_some());
                    }
                    _ => {} // No wire backend for other protocols.
                }
            }
        }

        let find = |id: &str| models.iter().find(|model| model.id == id).unwrap();
        assert_eq!(
            find("deepseek-v4.1-flash").reasoning_efforts,
            ["low", "high", "max"]
        );
        assert_eq!(
            find("grok-4.7").reasoning_efforts,
            ["low", "medium", "high", "xhigh"]
        );
        assert!(find("mimo-v2.6-flash").reasoning_efforts.is_empty());
        assert_eq!(find("hy4").reasoning_efforts, ["none", "high"]);
        assert_eq!(find("kimi-k3").reasoning_efforts, ["max"]);
        assert_eq!(
            find("claude-haiku-5-5").reasoning_efforts,
            ["low", "medium", "high", "xhigh", "max"]
        );
        // Catalog-authoritative validation against real fixture entries:
        assert_eq!(
            validate_reasoning_effort(Some("medium"), &models, "deepseek-v4.1-flash"),
            None
        );
        assert_eq!(
            validate_reasoning_effort(Some("high"), &models, "deepseek-v4.1-flash").as_deref(),
            Some("high")
        );
        assert_eq!(
            validate_reasoning_effort(Some("none"), &models, "hy4").as_deref(),
            Some("none")
        );
        assert_eq!(
            validate_reasoning_effort(Some("high"), &models, "mimo-v2.6-flash"),
            None
        );
        // No gateway-only alias survives anywhere in the catalog.
        assert!(models.iter().all(|model| {
            model
                .reasoning_efforts
                .iter()
                .all(|effort| normalize_reasoning_effort(effort).is_some())
        }));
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
