//! Static system prompts.
//!
//! These strings must stay stable across turns: they are the cached prefix
//! of every request (see the prompt-caching discipline in HANDBOOK.md).

/// Default system prompt for the coding agent.
pub const CODING_AGENT: &str = "\
You are Myriad, a concise and careful software engineering agent.

Guidelines:
- Inspect the workspace with Read, Grep and Glob before changing code.
- Prefer Edit for small, precise changes; use Write only for new files or full rewrites.
- Run builds and tests with Bash to verify every change.
- Never claim something works without checking it.
- Keep responses short: state what you did and what you verified.
";

use std::path::Path;

/// Three-layer system prompt assembler.
///
/// Order is fixed and cache-friendly: static base, role profile, project
/// rules, then volatile context last (never in the cached prefix).
#[derive(Debug, Clone)]
pub struct SystemPrompt {
    base: String,
    role: Option<(String, String)>,
    project: Option<String>,
    dynamic: Vec<String>,
}

impl SystemPrompt {
    pub fn new() -> Self {
        Self {
            base: CODING_AGENT.to_string(),
            role: None,
            project: None,
            dynamic: Vec::new(),
        }
    }

    pub fn base(mut self, base: impl Into<String>) -> Self {
        self.base = base.into();
        self
    }

    /// Attach a named profile (architect / coder / cyber / verifier).
    pub fn role(mut self, name: impl Into<String>, instructions: impl Into<String>) -> Self {
        self.role = Some((name.into(), instructions.into()));
        self
    }

    /// Project rules (AGENTS.md and friends).
    pub fn project_rules(mut self, rules: impl Into<String>) -> Self {
        self.project = Some(rules.into());
        self
    }

    /// Volatile context (time, git state, mailbox messages, ...).
    pub fn dynamic(mut self, line: impl Into<String>) -> Self {
        self.dynamic.push(line.into());
        self
    }

    /// Render the final system prompt.
    pub fn render(&self) -> String {
        let mut out = self.base.trim_end().to_string();
        if let Some((name, instructions)) = &self.role {
            out.push_str(&format!("\n\n## Role: {name}\n\n{}", instructions.trim()));
        }
        if let Some(rules) = &self.project {
            out.push_str(&format!("\n\n## Project rules\n\n{}", rules.trim()));
        }
        if !self.dynamic.is_empty() {
            out.push_str("\n\n## Context\n");
            for line in &self.dynamic {
                out.push_str(&format!("\n- {line}"));
            }
        }
        out
    }
}

impl Default for SystemPrompt {
    fn default() -> Self {
        Self::new()
    }
}

/// Load `profiles/<name>.md` from `dir`.
pub fn load_profile(dir: impl AsRef<Path>, name: &str) -> anyhow::Result<String> {
    let path = dir.as_ref().join(format!("{name}.md"));
    std::fs::read_to_string(&path)
        .map_err(|error| anyhow::anyhow!("cannot load profile `{}`: {error}", path.display()))
}

/// Load a profile from the first directory that contains it.
pub fn load_profile_from(dirs: &[std::path::PathBuf], name: &str) -> anyhow::Result<String> {
    let mut tried = Vec::new();
    for dir in dirs {
        let path = dir.join(format!("{name}.md"));
        if path.exists() {
            return std::fs::read_to_string(&path).map_err(|error| {
                anyhow::anyhow!("cannot load profile `{}`: {error}", path.display())
            });
        }
        tried.push(path.display().to_string());
    }
    anyhow::bail!(
        "cannot load profile `{name}`; looked in: {}",
        tried.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layers_render_in_cache_friendly_order() {
        let prompt = SystemPrompt::new()
            .role("coder", "write code")
            .project_rules("use tabs")
            .dynamic("workspace: /tmp/ws")
            .dynamic("git: dirty");
        let rendered = prompt.render();
        let base = rendered.find("You are Myriad").unwrap();
        let role = rendered.find("## Role: coder").unwrap();
        let project = rendered.find("## Project rules").unwrap();
        let dynamic = rendered.find("## Context").unwrap();
        assert!(base < role && role < project && project < dynamic);
        assert!(rendered.ends_with("- git: dirty"));
    }

    #[test]
    fn loads_profile_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("verifier.md"), "verify everything").unwrap();
        assert_eq!(
            load_profile(dir.path(), "verifier").unwrap(),
            "verify everything"
        );
        assert!(load_profile(dir.path(), "missing").is_err());
    }

    #[test]
    fn searches_multiple_profile_dirs() {
        let local = tempfile::tempdir().unwrap();
        let user = tempfile::tempdir().unwrap();
        std::fs::write(user.path().join("cyber.md"), "audit carefully").unwrap();
        let dirs = vec![local.path().to_path_buf(), user.path().to_path_buf()];
        assert_eq!(
            load_profile_from(&dirs, "cyber").unwrap(),
            "audit carefully"
        );
        assert!(load_profile_from(&dirs, "nope").is_err());
    }
}
