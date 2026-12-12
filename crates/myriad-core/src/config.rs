//! Configuration loading (`~/.config/myriad/config.toml`).

use std::collections::BTreeMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use myriad_wire::providers::{Anthropic, OpenAiCompat, Responses};
use myriad_wire::resilience::{Budget, Resilience, TokenBucket};
use myriad_wire::{CatalogAuth, ModelInfo, Provider};
use serde::Deserialize;

/// Provider protocol family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    /// OpenAI chat-completions protocol (OpenAI, DeepSeek, local servers).
    OpenAi,
    /// OpenAI Responses protocol (`/v1/responses`).
    Responses,
    /// Anthropic Messages protocol.
    Anthropic,
}

/// One configured provider endpoint.
#[derive(Debug, Clone, Deserialize)]
pub struct ProviderConfig {
    pub kind: ProviderKind,
    pub base_url: String,
    /// Environment variable holding the API key.
    pub api_key_env: String,
    pub model: String,
    /// Extra static headers sent with every request (optional overrides).
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

impl ProviderConfig {
    /// Instantiate the streaming provider described by this entry.
    pub fn build(&self) -> anyhow::Result<Box<dyn Provider>> {
        self.build_with(Resilience::new())
    }

    /// Build with shared rate limiting, retries and token budget.
    pub fn build_with(&self, resilience: Resilience) -> anyhow::Result<Box<dyn Provider>> {
        self.build_endpoint(self.kind, &self.base_url, resilience)
    }

    /// Resolve the wire protocol and base URL for `model_id` using a live model
    /// catalog (auto-routing `chat-completions`, `responses`, and `messages`).
    pub fn resolve_route(
        &self,
        model_id: &str,
        catalog: &[ModelInfo],
    ) -> anyhow::Result<(ProviderKind, String)> {
        let Some(info) = catalog.iter().find(|m| m.id == model_id) else {
            return Ok((self.kind, self.base_url.clone()));
        };
        let Some(rec) = info.recommended_api.as_deref() else {
            return Ok((self.kind, self.base_url.clone()));
        };
        let kind = match rec {
            "chat-completions" => ProviderKind::OpenAi,
            "responses" => ProviderKind::Responses,
            "messages" => ProviderKind::Anthropic,
            other => anyhow::bail!(
                "model `{model_id}` requires unsupported protocol `{other}` (supported: chat-completions, responses, messages)"
            ),
        };
        let base_url = info
            .api_endpoints
            .get(rec)
            .cloned()
            .unwrap_or_else(|| self.base_url.clone());
        Ok((kind, base_url))
    }

    /// Instantiate a provider auto-routed for `model_id` using `catalog`.
    pub fn build_for_model(
        &self,
        model_id: &str,
        catalog: &[ModelInfo],
        resilience: Resilience,
    ) -> anyhow::Result<(Box<dyn Provider>, ProviderKind, String)> {
        let (kind, base_url) = self.resolve_route(model_id, catalog)?;
        let provider = self.build_endpoint(kind, &base_url, resilience)?;
        Ok((provider, kind, base_url))
    }

    fn build_endpoint(
        &self,
        kind: ProviderKind,
        base_url: &str,
        resilience: Resilience,
    ) -> anyhow::Result<Box<dyn Provider>> {
        let api_key = self.api_key()?;
        Ok(match kind {
            ProviderKind::OpenAi => {
                let mut provider = OpenAiCompat::new(base_url, api_key).with_resilience(resilience);
                for (name, value) in &self.headers {
                    provider = provider.with_header(name.clone(), value.clone());
                }
                Box::new(provider)
            }
            ProviderKind::Responses => {
                let mut provider = Responses::new(base_url, api_key).with_resilience(resilience);
                for (name, value) in &self.headers {
                    provider = provider.with_header(name.clone(), value.clone());
                }
                Box::new(provider)
            }
            ProviderKind::Anthropic => {
                let mut provider = Anthropic::new(base_url, api_key).with_resilience(resilience);
                for (name, value) in &self.headers {
                    provider = provider.with_header(name.clone(), value.clone());
                }
                Box::new(provider)
            }
        })
    }

    /// Read the API key: encrypted local vault first, then environment variable.
    pub fn api_key(&self) -> anyhow::Result<String> {
        let inferred = if self.base_url.contains("opencode.ai") {
            Some("opencode-go")
        } else if self.base_url.contains("deepseek.com") {
            Some("deepseek")
        } else if self.base_url.contains("anthropic.com") {
            Some("anthropic")
        } else {
            None
        };
        self.api_key_for(inferred)
    }

    /// Read the API key for `provider_name`: checks encrypted [`crate::vault::CredentialVault`]
    /// first (by provider name or `api_key_env`), then falls back to `std::env::var`.
    pub fn api_key_for(&self, provider_name: Option<&str>) -> anyhow::Result<String> {
        let vault = crate::vault::CredentialVault::open_default();
        if let Some(name) = provider_name
            && let Ok(Some(key)) = vault.get(name)
        {
            return Ok(key);
        }
        if !self.api_key_env.is_empty()
            && let Ok(Some(key)) = vault.get(&self.api_key_env)
        {
            return Ok(key);
        }
        std::env::var(&self.api_key_env).map_err(|_| {
            let hint = provider_name.unwrap_or(&self.api_key_env);
            anyhow::anyhow!(
                "missing API key for `{hint}`: run `myriad auth set {hint}` (encrypted vault) or set `{}`",
                self.api_key_env
            )
        })
    }

    /// Built-in zero-config provider presets (`opencode-go`, `deepseek`, `anthropic`).
    pub fn preset(name: &str) -> Option<Self> {
        match name {
            "opencode-go" | "opencode" => Some(Self {
                kind: ProviderKind::OpenAi,
                base_url: "https://opencode.ai/zen/go/v1/".into(),
                api_key_env: "OPENCODE_API_KEY".into(),
                model: "deepseek-v4.1-flash".into(),
                headers: BTreeMap::new(),
            }),
            "deepseek" => Some(Self {
                kind: ProviderKind::OpenAi,
                base_url: "https://api.deepseek.com".into(),
                api_key_env: "DEEPSEEK_API_KEY".into(),
                model: "deepseek-chat".into(),
                headers: BTreeMap::new(),
            }),
            "anthropic" => Some(Self {
                kind: ProviderKind::Anthropic,
                base_url: "https://api.anthropic.com".into(),
                api_key_env: "ANTHROPIC_API_KEY".into(),
                model: "claude-sonnet-4-5".into(),
                headers: BTreeMap::new(),
            }),
            _ => None,
        }
    }

    /// Last-known catalog for `{MYRIAD_HOME}/models-cache/<hash>.json`,
    /// written on every successful live fetch. Lets every startup show the
    /// previous session's dynamic effort ladder instantly while a fresh
    /// fetch replaces it in the background.
    pub fn cached_models(&self) -> Vec<ModelInfo> {
        let path = self.catalog_cache_path();
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            // No cache yet is the normal first-run state, not an error.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
            Err(error) => {
                eprintln!(
                    "warning: cannot read model cache {}: {error}",
                    path.display()
                );
                return Vec::new();
            }
        };
        match serde_json::from_str(&text) {
            Ok(models) => models,
            Err(error) => {
                eprintln!(
                    "warning: ignoring corrupt model cache {}: {error}",
                    path.display()
                );
                Vec::new()
            }
        }
    }

    fn catalog_cache_path(&self) -> std::path::PathBuf {
        // Hex hash of the base URL: collision-free across URLs that merely
        // differ in punctuation, and never an empty stem for an empty URL.
        let mut hasher = DefaultHasher::new();
        self.base_url.hash(&mut hasher);
        self.api_key_env.hash(&mut hasher);
        format!("{:?}", self.kind).hash(&mut hasher);
        crate::session::default_home()
            .join("models-cache")
            .join(format!("{:x}.json", hasher.finish()))
    }

    fn store_catalog_cache(&self, models: &[ModelInfo]) {
        static CACHE_TMP_SEQ: AtomicU64 = AtomicU64::new(1);
        let path = self.catalog_cache_path();
        let Some(parent) = path.parent() else {
            return;
        };
        if let Err(error) = std::fs::create_dir_all(parent) {
            eprintln!(
                "warning: cannot create model cache dir {}: {error}",
                parent.display()
            );
            return;
        }
        let text = match serde_json::to_string(models) {
            Ok(text) => text,
            Err(error) => {
                eprintln!("warning: cannot serialize model cache: {error}");
                return;
            }
        };
        // Atomic publish: write a temp file in the same directory, then rename.
        let seq = CACHE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(
            ".{}.tmp-{}-{seq}",
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("models"),
            std::process::id()
        ));
        let write_result = std::fs::write(&tmp, &text).and_then(|()| std::fs::rename(&tmp, &path));
        if let Err(error) = write_result {
            eprintln!(
                "warning: cannot write model cache {}: {error}",
                path.display()
            );
            let _ = std::fs::remove_file(&tmp);
        }
    }

    /// Fetch the live model catalog from this provider's `/models` endpoint.
    /// Every call refreshes from the gateway; on failure the last-known
    /// cached catalog is returned instead of an error when one exists.
    pub async fn fetch_models(&self, resilience: &Resilience) -> anyhow::Result<Vec<ModelInfo>> {
        let api_key = self.api_key()?;
        let auth = match self.kind {
            ProviderKind::Anthropic => CatalogAuth::AnthropicKey,
            ProviderKind::OpenAi | ProviderKind::Responses => CatalogAuth::Bearer,
        };
        let headers: Vec<(String, String)> = self
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        match myriad_wire::fetch_models(&self.base_url, &api_key, auth, &headers, resilience).await
        {
            Ok(models) => {
                self.store_catalog_cache(&models);
                Ok(models)
            }
            Err(error) => {
                eprintln!(
                    "warning: live model fetch failed for {}: {error}",
                    self.base_url
                );
                let cached = self.cached_models();
                if cached.is_empty() {
                    Err(error.into())
                } else {
                    Ok(cached)
                }
            }
        }
    }
}

/// Agent defaults.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    /// Name of the provider entry to use by default.
    pub provider: Option<String>,
    /// Overrides the provider's model.
    pub model: Option<String>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub max_tool_rounds: Option<usize>,
    /// Role profile name loaded from `profiles/<name>.md`.
    pub profile: Option<String>,
}

/// Global resource limits.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct LimitsConfig {
    /// Sustained requests per second (disables limiting when absent).
    pub requests_per_sec: Option<f64>,
    /// Burst capacity (defaults to the rate).
    pub burst: Option<f64>,
    /// Hard token budget for the whole process.
    pub token_budget: Option<u64>,
    /// Retries for 429/503/5xx responses.
    pub max_retries: Option<u32>,
}

impl LimitsConfig {
    /// Build the shared resilience configuration.
    pub fn resilience(&self) -> Resilience {
        let mut resilience = Resilience::new();
        if let Some(rate) = self.requests_per_sec.filter(|rate| *rate > 0.0) {
            resilience = resilience
                .with_limiter(TokenBucket::new(self.burst.unwrap_or(rate.max(1.0)), rate));
        }
        if let Some(budget) = self.token_budget {
            resilience = resilience.with_budget(Budget::new(budget));
        }
        if let Some(retries) = self.max_retries {
            resilience.retry.max_retries = retries;
        }
        resilience
    }
}

/// Sandbox configuration (`[sandbox]`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct SandboxConfig {
    /// `off` (default), `read_only`, or `workspace_write`.
    pub mode: Option<String>,
    /// Extra writable roots in addition to the workspace root.
    #[serde(default)]
    pub writable_roots: Vec<PathBuf>,
}

impl SandboxConfig {
    /// Build a [`myriad_tools::SandboxPolicy`] rooted at `workspace`, or `None` when disabled.
    pub fn policy(&self, workspace: &Path) -> anyhow::Result<Option<myriad_tools::SandboxPolicy>> {
        match self.mode.as_deref().unwrap_or("off") {
            "off" | "none" | "" => Ok(None),
            "read_only" | "readonly" => Ok(Some(myriad_tools::SandboxPolicy::read_only())),
            "workspace_write" | "workspace" => {
                let mut policy = myriad_tools::SandboxPolicy::workspace_write(workspace);
                policy
                    .writable_roots
                    .extend(self.writable_roots.iter().cloned());
                Ok(Some(policy))
            }
            other => anyhow::bail!(
                "unknown sandbox.mode `{other}` (expected: off, read_only, workspace_write)"
            ),
        }
    }
}

/// Hook configuration (`[hooks]`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct HooksConfig {
    /// Shell command executed before every tool call (`MYRIAD_TOOL_NAME`, `MYRIAD_TOOL_INPUT`).
    pub pre_tool_use: Option<String>,
}

impl HooksConfig {
    pub fn hooks(&self) -> myriad_tools::Hooks {
        match &self.pre_tool_use {
            Some(cmd) if !cmd.trim().is_empty() => {
                myriad_tools::Hooks::new().with_pre_tool_use(cmd.clone())
            }
            _ => myriad_tools::Hooks::new(),
        }
    }
}

/// Root configuration document.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    pub agent: AgentConfig,
    pub limits: LimitsConfig,
    pub sandbox: SandboxConfig,
    pub hooks: HooksConfig,
    pub providers: BTreeMap<String, ProviderConfig>,
}

impl Config {
    /// `$MYRIAD_CONFIG`, else `$XDG_CONFIG_HOME/myriad/config.toml`,
    /// else `~/.config/myriad/config.toml`.
    pub fn default_path() -> PathBuf {
        if let Some(path) = std::env::var_os("MYRIAD_CONFIG") {
            return PathBuf::from(path);
        }
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".config")))
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("myriad").join("config.toml")
    }

    /// `$MYRIAD_SOCKET`, else `$XDG_RUNTIME_DIR/myriad/myriadd.sock`,
    /// else `/tmp/myriad/myriadd.sock`.
    pub fn default_socket_path() -> PathBuf {
        if let Ok(path) = std::env::var("MYRIAD_SOCKET")
            && !path.trim().is_empty()
        {
            return PathBuf::from(path);
        }
        if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR")
            && !dir.trim().is_empty()
        {
            return PathBuf::from(dir).join("myriad/myriadd.sock");
        }
        PathBuf::from("/tmp/myriad/myriadd.sock")
    }

    /// `$XDG_STATE_HOME/myriad`, else `$HOME/.local/state/myriad`, else `/tmp/myriad`.
    pub fn default_state_dir() -> PathBuf {
        if let Ok(dir) = std::env::var("XDG_STATE_HOME")
            && !dir.trim().is_empty()
        {
            return PathBuf::from(dir).join("myriad");
        }
        if let Ok(home) = std::env::var("HOME")
            && !home.trim().is_empty()
        {
            return PathBuf::from(home).join(".local/state/myriad");
        }
        PathBuf::from("/tmp/myriad")
    }

    /// `$MYRIAD_DB`, else `<default_state_dir>/myriadd.db`.
    pub fn default_db_path() -> PathBuf {
        if let Ok(path) = std::env::var("MYRIAD_DB")
            && !path.trim().is_empty()
        {
            return PathBuf::from(path);
        }
        Self::default_state_dir().join("myriadd.db")
    }

    /// `<default_state_dir>/myriadd.log`.
    pub fn default_log_path() -> PathBuf {
        Self::default_state_dir().join("myriadd.log")
    }

    /// Load configuration from `path`, using an empty config when absent.
    pub fn load(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let path = path.as_ref();
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(path)?;
        Ok(toml::from_str(&text)?)
    }

    /// Load from the default path.
    pub fn load_default() -> anyhow::Result<Self> {
        Self::load(Self::default_path())
    }

    /// Resolve the provider entry to use: configured default, else the only
    /// entry, else a built-in preset backed by a key in the encrypted vault.
    pub fn selected_provider_or_preset(&self) -> anyhow::Result<(String, ProviderConfig)> {
        if let Ok((name, cfg)) = self.selected_provider() {
            return Ok((name.to_string(), cfg.clone()));
        }
        let vault = crate::vault::CredentialVault::open_default();
        for preset_name in ["opencode-go", "deepseek", "anthropic"] {
            if let Ok(Some(_)) = vault.get(preset_name)
                && let Some(cfg) = ProviderConfig::preset(preset_name)
            {
                return Ok((preset_name.to_string(), cfg));
            }
        }
        anyhow::bail!(
            "no provider configured: run `myriad auth set opencode-go` (or deepseek/anthropic), or configure `{}`",
            Self::default_path().display()
        )
    }

    /// Resolve the provider entry to use: configured default, else the only
    /// entry, else an error.
    pub fn selected_provider(&self) -> anyhow::Result<(&str, &ProviderConfig)> {
        if let Some(name) = &self.agent.provider {
            let provider = self
                .providers
                .get(name)
                .ok_or_else(|| anyhow::anyhow!("provider `{name}` is not configured"))?;
            return Ok((name.as_str(), provider));
        }
        if self.providers.len() == 1 {
            let (name, provider) = self.providers.iter().next().expect("one entry");
            return Ok((name.as_str(), provider));
        }
        anyhow::bail!(
            "no provider selected: set `agent.provider` in the config ({} configured)",
            self.providers.len()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_config_document() {
        let text = r#"
[agent]
provider = "deepseek"
max_tokens = 1024

[providers.deepseek]
kind = "openai"
base_url = "https://api.deepseek.com"
api_key_env = "DEEPSEEK_API_KEY"
model = "deepseek-chat"

[providers.anthropic]
kind = "anthropic"
base_url = "https://api.anthropic.com"
api_key_env = "ANTHROPIC_API_KEY"
model = "claude-sonnet"

[limits]
requests_per_sec = 2.0
burst = 4.0
token_budget = 100000
"#;
        let config: Config = toml::from_str(text).unwrap();
        assert_eq!(config.providers.len(), 2);
        assert_eq!(config.providers["deepseek"].kind, ProviderKind::OpenAi);
        assert_eq!(config.providers["anthropic"].kind, ProviderKind::Anthropic);
        let (name, provider) = config.selected_provider().unwrap();
        assert_eq!(name, "deepseek");
        assert_eq!(provider.model, "deepseek-chat");
        let resilience = config.limits.resilience();
        assert!(resilience.limiter.is_some());
        assert!(resilience.budget.is_some());
    }

    #[test]
    fn catalog_cache_paths_are_hashed_and_distinct() {
        let make = |base_url: &str| ProviderConfig {
            kind: ProviderKind::OpenAi,
            base_url: base_url.to_string(),
            api_key_env: "TEST_KEY".into(),
            model: "m".into(),
            headers: BTreeMap::new(),
        };
        // URLs that sanitize to the same stem under the old scheme differ now.
        let a = make("https://example.com/a-b").catalog_cache_path();
        let b = make("https://example.com/a/b").catalog_cache_path();
        assert_ne!(a, b);
        let mut other_key = make("https://example.com/a-b");
        other_key.api_key_env = "OTHER_KEY".into();
        assert_ne!(
            make("https://example.com/a-b").catalog_cache_path(),
            other_key.catalog_cache_path()
        );
        let empty = make("").catalog_cache_path();
        let name = empty.file_name().unwrap().to_str().unwrap();
        assert_ne!(name, ".json");
        assert!(name.ends_with(".json") && name.len() > ".json".len());
        assert!(
            name[..name.len() - 5]
                .chars()
                .all(|c| c.is_ascii_hexdigit())
        );
    }

    #[test]
    fn missing_file_yields_empty_config() {
        let config = Config::load("/nonexistent/myriad/config.toml").unwrap();
        assert!(config.providers.is_empty());
        assert!(config.selected_provider().is_err());
    }

    #[test]
    fn auto_routes_models_by_recommended_api_and_endpoint() {
        let provider = ProviderConfig {
            kind: ProviderKind::OpenAi,
            base_url: "https://opencode.ai/zen/go/v1".into(),
            api_key_env: "OPENCODE_API_KEY".into(),
            model: "deepseek-v4.1-flash".into(),
            headers: BTreeMap::new(),
        };
        let catalog = vec![
            ModelInfo {
                id: "deepseek-v4.1-flash".into(),
                name: None,
                owned_by: None,
                recommended_api: Some("chat-completions".into()),
                context_limit: Some(1_000_000),
                output_limit: None,
                reasoning_efforts: vec![],
                api_endpoints: BTreeMap::from([(
                    "chat-completions".into(),
                    "https://opencode.ai/inference/go/openai/v1".into(),
                )]),
            },
            ModelInfo {
                id: "gpt-6-luna".into(),
                name: None,
                owned_by: None,
                recommended_api: Some("responses".into()),
                context_limit: Some(1_050_000),
                output_limit: None,
                reasoning_efforts: vec![],
                api_endpoints: BTreeMap::from([(
                    "responses".into(),
                    "https://opencode.ai/inference/go/openai/v1".into(),
                )]),
            },
            ModelInfo {
                id: "claude-haiku-5-5".into(),
                name: None,
                owned_by: None,
                recommended_api: Some("messages".into()),
                context_limit: Some(1_000_000),
                output_limit: None,
                reasoning_efforts: vec![],
                api_endpoints: BTreeMap::from([(
                    "messages".into(),
                    "https://opencode.ai/inference/go/anthropic/v1".into(),
                )]),
            },
            ModelInfo {
                id: "text-embedding-3-small".into(),
                name: None,
                owned_by: None,
                recommended_api: Some("embeddings".into()),
                context_limit: None,
                output_limit: None,
                reasoning_efforts: vec![],
                api_endpoints: BTreeMap::new(),
            },
        ];

        assert_eq!(
            provider
                .resolve_route("deepseek-v4.1-flash", &catalog)
                .unwrap(),
            (
                ProviderKind::OpenAi,
                "https://opencode.ai/inference/go/openai/v1".into()
            )
        );
        assert_eq!(
            provider.resolve_route("gpt-6-luna", &catalog).unwrap(),
            (
                ProviderKind::Responses,
                "https://opencode.ai/inference/go/openai/v1".into()
            )
        );
        assert_eq!(
            provider
                .resolve_route("claude-haiku-5-5", &catalog)
                .unwrap(),
            (
                ProviderKind::Anthropic,
                "https://opencode.ai/inference/go/anthropic/v1".into()
            )
        );
        assert_eq!(
            provider.resolve_route("custom-unlisted", &catalog).unwrap(),
            (ProviderKind::OpenAi, "https://opencode.ai/zen/go/v1".into())
        );
        assert!(
            provider
                .resolve_route("text-embedding-3-small", &catalog)
                .is_err()
        );
    }
}
