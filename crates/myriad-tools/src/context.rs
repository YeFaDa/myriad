//! Execution context shared by every tool invocation.

use std::path::{Component, Path, PathBuf};

use crate::checkpoint::CheckpointStore;
use crate::hooks::Hooks;
use crate::sandbox::SandboxPolicy;

/// Per-run context: workspace root plus checkpoint storage.
#[derive(Debug, Clone)]
pub struct ToolContext {
    root: PathBuf,
    checkpoints: CheckpointStore,
    hooks: Hooks,
    sandbox: Option<SandboxPolicy>,
}

impl ToolContext {
    /// Create a context rooted at `root` with checkpoints under `.myriad/checkpoints`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let checkpoints = CheckpointStore::new(root.join(".myriad/checkpoints"));
        Self {
            root,
            checkpoints,
            hooks: Hooks::new(),
            sandbox: None,
        }
    }

    /// Attach `PreToolUse` hooks.
    pub fn with_hooks(mut self, hooks: Hooks) -> Self {
        self.hooks = hooks;
        self
    }

    pub fn hooks(&self) -> &Hooks {
        &self.hooks
    }

    /// Attach an OS sandbox policy (applied to Bash children).
    pub fn with_sandbox(mut self, sandbox: SandboxPolicy) -> Self {
        self.sandbox = Some(sandbox);
        self
    }

    pub fn sandbox(&self) -> Option<&SandboxPolicy> {
        self.sandbox.as_ref()
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn checkpoints(&self) -> &CheckpointStore {
        &self.checkpoints
    }

    /// Resolve `path` against the workspace root, rejecting escapes outside it.
    pub fn resolve(&self, path: impl AsRef<Path>) -> anyhow::Result<PathBuf> {
        let path = path.as_ref();
        let joined = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        };
        let normalized = normalize(&joined);
        if !normalized.starts_with(normalize(&self.root)) {
            anyhow::bail!(
                "path `{}` escapes the workspace root `{}`",
                joined.display(),
                self.root.display()
            );
        }
        Ok(normalized)
    }

    /// Resolve and display a path relative to the workspace root when possible.
    pub fn display(&self, path: &Path) -> String {
        path.strip_prefix(&self.root)
            .unwrap_or(path)
            .display()
            .to_string()
    }
}

/// Lexically normalise a path (resolve `.` and `..` without touching the filesystem).
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_relative_paths() {
        let ctx = ToolContext::new("/tmp/ws");
        assert_eq!(
            ctx.resolve("a/b.txt").unwrap(),
            PathBuf::from("/tmp/ws/a/b.txt")
        );
    }

    #[test]
    fn rejects_escaping_paths() {
        let ctx = ToolContext::new("/tmp/ws");
        assert!(ctx.resolve("../etc/passwd").is_err());
        assert!(ctx.resolve("a/../../etc").is_err());
    }
}
