//! Configuration loading (`~/.config/myriad/config.toml`).

use std::collections::BTreeMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use myriad_wire::providers::{Anthropic, Gemini, OpenAiCompat, Responses};
use myriad_wire::resilience::{Budget, Resilience, TokenBucket};
use myriad_wire::{CatalogAuth, ModelInfo, Provider};
use serde::Deserialize;

use crate::orchestrator::{ModelSlot, ModelSpec, Orchestrator};

/// Provider protocol family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    /// OpenAI chat-completions protocol (OpenAI, DeepSeek, local servers).
    #[serde(alias = "openai-chat-completions", alias = "chat-completions")]
    OpenAi,
    /// OpenAI Responses protocol (`/v1/responses`).
    #[serde(alias = "openai-responses")]
    Responses,
    /// Anthropic Messages protocol.
    #[serde(alias = "anthropic-messages", alias = "messages")]
    Anthropic,
    /// Google Gemini streaming generateContent.
    #[serde(alias = "google-generative-ai", alias = "generate-content")]
    Gemini,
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
            // The shared Go entry point serves multiple protocols. Use the
            // upstream Go templates on cold start, before /models is available.
            if myriad_wire::is_opencode_go_base_url(&self.base_url)
                && self.base_url.trim_end_matches('/').ends_with("/zen/go/v1")
            {
                let kind = match model_id {
                    "gemini-4-argon" => {
                        return Ok((
                            ProviderKind::Gemini,
                            "https://opencode.ai/inference/go/google/v1beta".into(),
                        ));
                    }
                    "gpt-6-luna" | "gpt-5.6-luna" | "grok-4.7" | "grok-4.6" => {
                        ProviderKind::Responses
                    }
                    "claude-haiku-5-5" | "minimax-m3" | "minimax-m2.7" | "minimax-m2.5"
                    | "qwen3.8-max" | "qwen3.8-flash" | "qwen3.7-max" | "qwen3.7-plus"
                    | "qwen3.6-plus" | "qwen4-max" => ProviderKind::Anthropic,
                    _ => self.kind,
                };
                return Ok((kind, self.base_url.clone()));
            }
            return Ok((self.kind, self.base_url.clone()));
        };
        let Some(rec) = info.chat_api() else {
            return Ok((self.kind, self.base_url.clone()));
        };
        let kind = match rec {
            "chat-completions" | "openai-chat-completions" => ProviderKind::OpenAi,
            "responses" | "openai-responses" => ProviderKind::Responses,
            "messages" | "anthropic-messages" => ProviderKind::Anthropic,
            "generate-content" | "google-generative-ai" => ProviderKind::Gemini,
            other => anyhow::bail!(
                "model `{model_id}` requires unsupported protocol `{other}` (supported: chat-completions, responses, messages, generate-content)"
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
            ProviderKind::Gemini => {
                let mut provider = Gemini::new(base_url, api_key).with_resilience(resilience);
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
            ProviderKind::Gemini => CatalogAuth::GoogleKey,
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
    /// Optional Anthropic prompt-cache TTL (`"5m"` or `"1h"`).
    pub cache_ttl: Option<String>,
}

impl AgentConfig {
    pub fn normalized_cache_ttl(&self) -> Option<String> {
        match self.cache_ttl.as_deref().map(str::trim) {
            Some("1h") => Some("1h".into()),
            Some("5m") => Some("5m".into()),
            _ => None,
        }
    }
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

pub(crate) fn parse_env_bool(key: &str) -> Option<bool> {
    match std::env::var(key).ok()?.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Adaptive task routing configuration (`[routing]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct RoutingConfig {
    /// Enable deterministic task routing in single-model Execute mode.
    /// Overridden by `MYRIAD_ADAPTIVE` if set.
    #[serde(default = "default_true")]
    pub adaptive: bool,
}

impl Default for RoutingConfig {
    fn default() -> Self {
        Self { adaptive: true }
    }
}

impl RoutingConfig {
    pub fn adaptive_enabled(&self) -> bool {
        parse_env_bool("MYRIAD_ADAPTIVE").unwrap_or(self.adaptive)
    }
}

/// User-level workspace memory. Extraction may make additional provider calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct MemoryConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Record bounded command/verify outcomes locally (no extra model calls).
    /// Overridden by `MYRIAD_LEARN` if set.
    #[serde(default = "default_true")]
    pub learn: bool,
    /// Optional background model extraction; may incur extra provider charges.
    #[serde(default)]
    pub extraction: bool,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            learn: true,
            extraction: false,
        }
    }
}

impl MemoryConfig {
    pub fn learning_enabled(&self) -> bool {
        self.enabled && parse_env_bool("MYRIAD_LEARN").unwrap_or(self.learn)
    }
}

fn default_max_workers() -> Option<u64> {
    Some(myriad_tools::budget::DEFAULT_MAX_WORKERS)
}

fn default_max_subagents() -> Option<u64> {
    Some(myriad_tools::budget::DEFAULT_MAX_SUBAGENTS)
}

/// Per-turn shared budget configuration (`[budget]`).
/// Overridden by `MYRIAD_MAX_*` environment variables if set.
/// Omitted or `0` means unlimited.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct BudgetConfig {
    #[serde(default = "default_max_workers")]
    pub max_workers: Option<u64>,
    #[serde(default = "default_max_subagents")]
    pub max_subagents: Option<u64>,
    pub max_tool_calls: Option<u64>,
    pub max_tokens: Option<u64>,
    pub max_seconds: Option<u64>,
}

impl Default for BudgetConfig {
    fn default() -> Self {
        Self {
            max_workers: default_max_workers(),
            max_subagents: default_max_subagents(),
            max_tool_calls: None,
            max_tokens: None,
            max_seconds: None,
        }
    }
}

impl BudgetConfig {
    pub fn to_spec(&self) -> myriad_tools::budget::BudgetSpec {
        myriad_tools::budget::BudgetSpec {
            max_workers: self.max_workers,
            max_subagents: self.max_subagents,
            max_tool_calls: self.max_tool_calls,
            max_tokens: self.max_tokens,
            max_seconds: self.max_seconds,
        }
    }
}

/// Swarm verification gate configuration (`[verify]`).
/// Overridden by `MYRIAD_VERIFY_CHECKS` / `MYRIAD_VERIFY_TIMEOUT_SECS` if set.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct VerifyConfig {
    #[serde(default)]
    pub checks: Vec<String>,
    pub timeout_secs: Option<u64>,
}

fn default_true() -> bool {
    true
}

/// One stdio MCP server entry under `[mcp.servers.<name>]`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct McpServerConfig {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

/// MCP server configuration (`[mcp]`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct McpConfig {
    #[serde(default)]
    pub servers: BTreeMap<String, McpServerConfig>,
}

/// One LSP diagnostics server entry under `[lsp.servers.<name>]`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct LspServerConfig {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub language_id: String,
    #[serde(default)]
    pub extensions: Vec<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

/// LSP diagnostics configuration (`[lsp]`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct LspConfig {
    #[serde(default)]
    pub servers: BTreeMap<String, LspServerConfig>,
}

/// High-risk command approval configuration (`[approval]`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ApprovalConfig {
    /// `off` (default), `confirm`, or `block`.
    pub mode: Option<String>,
    /// Additional regex patterns flagged as high-risk for `Bash`.
    #[serde(default)]
    pub extra_patterns: Vec<String>,
}

impl ApprovalConfig {
    pub fn policy(&self) -> anyhow::Result<Option<myriad_tools::ApprovalPolicy>> {
        let mode = match self.mode.as_deref().unwrap_or("off") {
            "off" | "none" | "" => return Ok(None),
            "confirm" => myriad_tools::ApprovalMode::Confirm,
            "block" => myriad_tools::ApprovalMode::Block,
            other => anyhow::bail!(
                "unknown approval.mode `{other}` (expected: off, confirm, block)"
            ),
        };
        Ok(Some(myriad_tools::ApprovalPolicy::new(
            mode,
            &self.extra_patterns,
        )?))
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(default)]
pub struct ReasoningConfig {
    pub watchdog: myriad_tools::context::WatchdogConfig,
}

/// Root configuration document.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    pub reasoning: ReasoningConfig,
    pub agent: AgentConfig,
    pub routing: RoutingConfig,
    pub memory: MemoryConfig,
    pub budget: BudgetConfig,
    pub verify: VerifyConfig,
    pub limits: LimitsConfig,
    pub sandbox: SandboxConfig,
    pub hooks: HooksConfig,
    pub approval: ApprovalConfig,
    pub mcp: McpConfig,
    pub lsp: LspConfig,
    pub providers: BTreeMap<String, ProviderConfig>,
}

impl Config {
    /// Bind model metadata to the account and protocol that supplied it.
    /// Different providers can serve the same id with different capabilities.
    fn model_catalog<'a>(
        &self,
        base: Option<&ProviderConfig>,
        live: &'a [ModelInfo],
        name: Option<&str>,
    ) -> anyhow::Result<(ProviderConfig, std::borrow::Cow<'a, [ModelInfo]>)> {
        let provider = match name {
            Some(name) => self
                .providers
                .get(name)
                .cloned()
                .or_else(|| ProviderConfig::preset(name))
                .ok_or_else(|| anyhow::anyhow!("unknown provider `{name}`"))?,
            None => base
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("no base provider configured"))?,
        };
        let same = base.is_some_and(|b| {
            b.base_url == provider.base_url
                && b.kind == provider.kind
                && b.api_key_env == provider.api_key_env
                && b.headers == provider.headers
        });
        let catalog = if same && !live.is_empty() {
            std::borrow::Cow::Borrowed(live)
        } else {
            std::borrow::Cow::Owned(provider.cached_models())
        };
        Ok((provider, catalog))
    }

    /// An interactive model change follows the target's ordered capabilities.
    /// Restoration and delegated model resolution do not invent a selection.
    pub fn select_model(
        &self,
        base: &ProviderConfig,
        live: &[ModelInfo],
        previous: &ModelSpec,
        mut target: ModelSpec,
        requested: Option<&str>,
    ) -> ModelSpec {
        // The picker transports IDs through the same command path as /model.
        // A gateway may advertise a literal slash in a model ID.
        if target.provider.is_some() {
            let id = target.label();
            if live.iter().any(|m| m.id == id) {
                target = ModelSpec::new(id);
            }
        }
        let same = target.model == previous.model
            && target
                .provider
                .as_ref()
                .is_none_or(|p| previous.provider.as_ref() == Some(p));
        if same && target.provider.is_none() {
            target.provider = previous.provider.clone();
        }
        let level = match requested {
            Some("auto" | "default") => None,
            Some(value) => Some(value.to_owned()),
            None if same => previous.reasoning_effort.clone(),
            None => self
                .model_catalog(Some(base), live, target.provider.as_deref())
                .ok()
                .and_then(
                    |(_, catalog)| match catalog.iter().find(|m| m.id == target.model) {
                        Some(m) => m.default_reasoning_effort(),
                        None => ModelInfo::new(&target.model).default_reasoning_effort(),
                    },
                ),
        };
        target.with_effort(level)
    }

    pub fn resolve_slot(
        &self,
        base: Option<&ProviderConfig>,
        live: &[ModelInfo],
        resilience: &Resilience,
        spec: &ModelSpec,
    ) -> anyhow::Result<ModelSlot> {
        let mut spec = spec.clone().normalized()?;
        let (provider, catalog) = self.model_catalog(base, live, spec.provider.as_deref())?;
        spec.validate_in_catalog(&catalog);
        let info = catalog.iter().find(|m| m.id == spec.model);
        let (backend, _, _) =
            provider.build_for_model(&spec.model, &catalog, resilience.clone())?;
        let name = spec.provider.or_else(|| {
            self.selected_provider()
                .ok()
                .filter(|(_, p)| {
                    p.base_url == provider.base_url
                        && p.api_key_env == provider.api_key_env
                        && p.kind == provider.kind
                })
                .map(|(name, _)| name.to_owned())
        });
        Ok(ModelSlot::new(std::sync::Arc::from(backend), spec.model)
            .with_provider_name(name)
            .with_effort(spec.reasoning_effort)
            .with_effort_levels(info.map(ModelInfo::normalized_reasoning_efforts))
            .with_context_limit(info.and_then(|m| m.context_limit)))
    }

    pub fn apply_catalog(
        &self,
        orch: &mut Orchestrator,
        base: Option<&ProviderConfig>,
        live: &[ModelInfo],
    ) {
        let name = orch.active_slot().read().unwrap().provider_name.clone();
        let Ok((_, catalog)) = self.model_catalog(base, live, name.as_deref()) else {
            return;
        };
        orch.refresh_active_capabilities(&catalog);
    }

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
    fn picker_preserves_literal_catalog_ids_with_slashes() {
        let catalog = [ModelInfo::new("owner/model").with_reasoning_efforts(["low", "high"])];
        let chosen = Config::default().select_model(
            &ProviderConfig::preset("opencode-go").unwrap(),
            &catalog,
            &ModelSpec::new("other"),
            ModelSpec::parse("owner/model").unwrap(),
            Some("low"),
        );
        assert_eq!(chosen.model, "owner/model");
        assert_eq!(chosen.provider, None);
        assert_eq!(chosen.reasoning_effort.as_deref(), Some("low"));
    }

    #[test]
    fn explicit_auto_and_cold_resume_do_not_pick_the_highest_level() {
        let config = Config::default();
        let base = ProviderConfig::preset("opencode-go").unwrap();
        let catalog = [ModelInfo::new("next").with_reasoning_efforts(["low", "high"])];
        let original = ModelSpec::new("current").with_effort(Some("low".into()));
        let select = |from: &ModelSpec, level| {
            config.select_model(&base, &catalog, from, ModelSpec::new("next"), level)
        };
        assert_eq!(
            select(&original, None).reasoning_effort.as_deref(),
            Some("high")
        );
        assert_eq!(select(&original, Some("auto")).reasoning_effort, None);
        let mut stored = select(&original, Some("low"));
        assert_eq!(
            select(&stored, None).reasoning_effort.as_deref(),
            Some("low")
        );
        stored.validate_in_catalog(&[ModelInfo::new("next").with_reasoning_efforts(["max"])]);
        assert_eq!(stored.reasoning_effort, None);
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
    fn go_cold_start_uses_protocol_templates_only_for_go() {
        let provider = ProviderConfig::preset("opencode-go").unwrap();
        for (model, expected) in [
            ("gpt-6-luna", ProviderKind::Responses),
            ("gemini-4-argon", ProviderKind::Gemini),
            ("claude-haiku-5-5", ProviderKind::Anthropic),
            ("glm-5.3", ProviderKind::OpenAi),
        ] {
            assert_eq!(provider.resolve_route(model, &[]).unwrap().0, expected);
        }
        let other = ProviderConfig::preset("deepseek").unwrap();
        assert_eq!(
            other.resolve_route("gemini-4-argon", &[]).unwrap().0,
            ProviderKind::OpenAi
        );
        let cfg: Config = toml::from_str("[memory]\nenabled = true\n").unwrap();
        assert!(cfg.memory.enabled);
        assert!(cfg.memory.learn);
        assert!(!cfg.memory.extraction);
        assert!(Config::default().memory.enabled);
        assert!(Config::default().memory.learn);
        assert!(!Config::default().memory.extraction);
    }

    #[test]
    fn google_go_uses_advertised_generate_content_endpoint() {
        let provider = ProviderConfig::preset("opencode-go").unwrap();
        let mut model = ModelInfo::new("gemini-4-argon");
        model.recommended_api = Some("interactions".into());
        assert!(
            provider
                .resolve_route(&model.id, std::slice::from_ref(&model))
                .is_err()
        );
        let endpoint = "https://opencode.ai/inference/go/google/v1beta";
        model
            .api_endpoints
            .insert("generate-content".into(), endpoint.into());
        assert_eq!(
            provider
                .resolve_route(&model.id, std::slice::from_ref(&model))
                .unwrap(),
            (ProviderKind::Gemini, endpoint.into())
        );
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

    #[test]
    fn runtime_governance_defaults_and_overrides() {
        let cfg: Config = toml::from_str("").unwrap();
        assert!(cfg.routing.adaptive);
        assert!(cfg.memory.enabled);
        assert!(cfg.memory.learn);
        assert!(!cfg.memory.extraction);
        assert_eq!(cfg.budget.max_workers, Some(9));
        assert_eq!(cfg.budget.max_subagents, Some(4));
        assert_eq!(cfg.budget.max_tool_calls, None);
        assert_eq!(cfg.budget.max_tokens, None);
        assert_eq!(cfg.budget.max_seconds, None);
        assert!(cfg.verify.checks.is_empty());
        assert_eq!(cfg.verify.timeout_secs, None);

        let raw = r#"
[routing]
adaptive = false

[memory]
enabled = true
learn = false
extraction = true

[budget]
max_workers = 0
max_subagents = 6
max_tool_calls = 120
max_tokens = 1500000
max_seconds = 900

[verify]
checks = ["cargo fmt --check", "cargo test --workspace"]
timeout_secs = 600
"#;
        let overridden: Config = toml::from_str(raw).unwrap();
        assert!(!overridden.routing.adaptive);
        assert!(overridden.memory.enabled);
        assert!(!overridden.memory.learn);
        assert!(overridden.memory.extraction);
        assert_eq!(overridden.budget.max_workers, Some(0));
        assert_eq!(overridden.budget.max_subagents, Some(6));
        assert_eq!(overridden.budget.max_tool_calls, Some(120));
        assert_eq!(overridden.budget.max_tokens, Some(1_500_000));
        assert_eq!(overridden.budget.max_seconds, Some(900));
        assert_eq!(
            overridden.verify.checks,
            vec!["cargo fmt --check", "cargo test --workspace"]
        );
        assert_eq!(overridden.verify.timeout_secs, Some(600));
    }

    #[test]
    fn parses_mcp_lsp_and_approval_sections() {
        let raw = r#"
[approval]
mode = "block"
extra_patterns = ["terraform\\s+destroy"]

[mcp.servers.fs]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem"]
env = { FOO = "bar" }

[lsp.servers.rust]
command = "rust-analyzer"
language_id = "rust"
extensions = [".rs"]
"#;
        let cfg: Config = toml::from_str(raw).unwrap();
        assert_eq!(
            cfg.approval.policy().unwrap().unwrap().mode(),
            myriad_tools::ApprovalMode::Block
        );
        assert_eq!(cfg.mcp.servers["fs"].command, "npx");
        assert_eq!(cfg.mcp.servers["fs"].env["FOO"], "bar");
        assert!(cfg.mcp.servers["fs"].enabled);
        assert_eq!(cfg.lsp.servers["rust"].language_id, "rust");
        assert_eq!(cfg.lsp.servers["rust"].extensions, vec![".rs"]);
    }
}
