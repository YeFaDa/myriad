//! Configuration loading (`~/.config/myriad/config.toml`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use myriad_wire::Provider;
use myriad_wire::providers::{Anthropic, OpenAiCompat};
use serde::Deserialize;

/// Provider protocol family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    /// OpenAI chat-completions protocol (OpenAI, DeepSeek, local servers).
    OpenAi,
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
}

impl ProviderConfig {
    /// Instantiate the streaming provider described by this entry.
    pub fn build(&self) -> anyhow::Result<Box<dyn Provider>> {
        let api_key = self.api_key()?;
        Ok(match self.kind {
            ProviderKind::OpenAi => Box::new(OpenAiCompat::new(&self.base_url, api_key)),
            ProviderKind::Anthropic => Box::new(Anthropic::new(&self.base_url, api_key)),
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
}

/// Root configuration document.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    pub agent: AgentConfig,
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
"#;
        let config: Config = toml::from_str(text).unwrap();
        assert_eq!(config.providers.len(), 2);
        assert_eq!(config.providers["deepseek"].kind, ProviderKind::OpenAi);
        assert_eq!(config.providers["anthropic"].kind, ProviderKind::Anthropic);
        let (name, provider) = config.selected_provider().unwrap();
        assert_eq!(name, "deepseek");
        assert_eq!(provider.model, "deepseek-chat");
    }

    #[test]
    fn missing_file_yields_empty_config() {
        let config = Config::load("/nonexistent/myriad/config.toml").unwrap();
        assert!(config.providers.is_empty());
        assert!(config.selected_provider().is_err());
    }
}
