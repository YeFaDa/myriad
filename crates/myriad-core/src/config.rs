//! Configuration loading (`~/.config/myriad/config.toml`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use myriad_wire::Provider;
use myriad_wire::providers::{Anthropic, OpenAiCompat, Responses};
use myriad_wire::resilience::{Budget, Resilience, TokenBucket};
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
    /// Extra static headers (e.g. `x-opencode-session`).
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
        let api_key = self.api_key()?;
        Ok(match self.kind {
            ProviderKind::OpenAi => {
                let mut provider =
                    OpenAiCompat::new(&self.base_url, api_key).with_resilience(resilience);
                for (name, value) in &self.headers {
                    provider = provider.with_header(name.clone(), value.clone());
                }
                Box::new(provider)
            }
            ProviderKind::Responses => {
                let mut provider =
                    Responses::new(&self.base_url, api_key).with_resilience(resilience);
                for (name, value) in &self.headers {
                    provider = provider.with_header(name.clone(), value.clone());
                }
                Box::new(provider)
            }
            ProviderKind::Anthropic => {
                let mut provider =
                    Anthropic::new(&self.base_url, api_key).with_resilience(resilience);
                for (name, value) in &self.headers {
                    provider = provider.with_header(name.clone(), value.clone());
                }
                Box::new(provider)
            }
        })
    }

    /// Read the API key from the configured environment variable.
    pub fn api_key(&self) -> anyhow::Result<String> {
        std::env::var(&self.api_key_env).map_err(|_| {
            anyhow::anyhow!(
                "missing API key: set the `{}` environment variable",
                self.api_key_env
            )
        })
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

/// Root configuration document.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    pub agent: AgentConfig,
    pub limits: LimitsConfig,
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
    fn missing_file_yields_empty_config() {
        let config = Config::load("/nonexistent/myriad/config.toml").unwrap();
        assert!(config.providers.is_empty());
        assert!(config.selected_provider().is_err());
    }
}
