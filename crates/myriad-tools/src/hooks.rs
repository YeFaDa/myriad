//! `PreToolUse` hooks: external policy checks before a tool runs.
//!
//! The hook is a shell command receiving `MYRIAD_TOOL_NAME` and
//! `MYRIAD_TOOL_INPUT`; a non-zero exit blocks the call and its output is
//! returned to the model as the error reason.

use std::process::Command;

use serde_json::Value;

/// Hook configuration.
#[derive(Debug, Clone, Default)]
pub struct Hooks {
    /// Shell command run before every tool invocation.
    pub pre_tool_use: Option<String>,
}

/// Outcome of a hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookDecision {
    Allow,
    Deny(String),
}

impl Hooks {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_pre_tool_use(mut self, command: impl Into<String>) -> Self {
        self.pre_tool_use = Some(command.into());
        self
    }

    /// Run the configured hook (if any) for `tool` + `input`.
    pub fn run_pre_tool_use(&self, tool: &str, input: &Value) -> HookDecision {
        let Some(command) = &self.pre_tool_use else {
            return HookDecision::Allow;
        };
        let output = Command::new("bash")
            .arg("-c")
            .arg(command)
            .env("MYRIAD_TOOL_NAME", tool)
            .env("MYRIAD_TOOL_INPUT", input.to_string())
            .output();
        match output {
            Ok(output) if output.status.success() => HookDecision::Allow,
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);
                HookDecision::Deny(
                    format!("{}{}", stdout.trim(), stderr.trim())
                        .trim()
                        .to_string(),
                )
            }
            Err(error) => HookDecision::Deny(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn allows_without_hook() {
        let hooks = Hooks::new();
        assert_eq!(
            hooks.run_pre_tool_use("Bash", &json!({})),
            HookDecision::Allow
        );
    }

    #[test]
    fn blocks_based_on_tool_name() {
        let hooks = Hooks::new().with_pre_tool_use(
            "test \"$MYRIAD_TOOL_NAME\" != Bash || { echo bash is forbidden; exit 1; }",
        );
        assert_eq!(
            hooks.run_pre_tool_use("Read", &json!({})),
            HookDecision::Allow
        );
        match hooks.run_pre_tool_use("Bash", &json!({"command": "ls"})) {
            HookDecision::Deny(reason) => assert!(reason.contains("bash is forbidden"), "{reason}"),
            other => panic!("unexpected {other:?}"),
        }
    }
}
