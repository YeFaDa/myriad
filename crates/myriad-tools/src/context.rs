//! Execution context shared by every tool invocation.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, RwLock};

use serde_json::Value;
use tokio::sync::mpsc::Sender;

use crate::approval::ApprovalPolicy;
use crate::checkpoint::CheckpointStore;
use crate::hooks::Hooks;
use crate::sandbox::SandboxPolicy;

#[derive(Debug, Clone, Copy, Default, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Sensitivity {
    Conservative,
    #[default]
    Balanced,
    Aggressive,
}

/// Inherited policy only. Each agent owns its independent detection state.
#[derive(Debug, Clone, Copy, serde::Deserialize)]
#[serde(default)]
pub struct WatchdogConfig {
    pub enabled: bool,
    pub sensitivity: Sensitivity,
    pub max_recoveries: u8,
    pub reduce_effort: bool,
}

impl Default for WatchdogConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            sensitivity: Sensitivity::Balanced,
            max_recoveries: 2,
            reduce_effort: true,
        }
    }
}

/// Progress emitted by a tool while it runs, e.g. a nested subagent turn.
///
/// `source` identifies the child (its session id), `label` is the human role,
/// and `event` is a serialised UI event the frontend can render as-is.
#[derive(Debug, Clone)]
pub struct ToolProgress {
    pub tool: String,
    pub source: String,
    pub label: String,
    pub event: Value,
}

/// Tracks files and directories outside the workspace that the agent has
/// read or inspected during the current session ("read-before-write").
#[derive(Debug, Default)]
struct ReadAccess {
    files: HashSet<PathBuf>,
    dirs: HashSet<PathBuf>,
}

/// Per-run context: workspace root plus checkpoint storage.
#[derive(Debug, Clone)]
pub struct ToolContext {
    pub watchdog: WatchdogConfig,
    pub budget: Arc<crate::budget::Budget>,
    root: PathBuf,
    checkpoints: CheckpointStore,
    hooks: Hooks,
    sandbox: Option<SandboxPolicy>,
    progress: Option<Sender<ToolProgress>>,
    session_id: Option<String>,
    artifact_root: Option<PathBuf>,
    scratch_dir: Option<PathBuf>,
    confine_reads: bool,
    read_access: Arc<RwLock<ReadAccess>>,
    active_tool_id: Option<String>,
    approval: Option<ApprovalPolicy>,
    model: Option<String>,
    reasoning_effort: Option<String>,
}

/// Root for Myriad's global state (`$MYRIAD_HOME`, else `~/.myriad`, else `<temp>/myriad`).
///
/// Kept in sync with `myriad_core::session::default_home`; this crate sits below
/// core in the dependency graph so it cannot call it directly.
fn default_data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("MYRIAD_HOME") {
        let dir = PathBuf::from(dir);
        if !dir.as_os_str().is_empty() {
            return dir;
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        if !home.as_os_str().is_empty() {
            return home.join(".myriad");
        }
    }
    std::env::temp_dir().join("myriad")
}

impl ToolContext {
    /// Create a context rooted at `root` with checkpoints under the global
    /// `~/.myriad/checkpoints` directory (never inside the workspace).
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let checkpoints = CheckpointStore::new(default_data_dir().join("checkpoints"));
        // Default bounded progress channel (capacity 64). No receiver is
        // attached by default — the agent loop installs a real one per turn
        // via `with_progress`/`set_progress`; until then `emit_progress`
        // drops events (closed/full) instead of buffering without bound.
        let (progress_tx, progress_rx) = tokio::sync::mpsc::channel(64);
        drop(progress_rx);
        Self {
            watchdog: Default::default(),
            budget: Default::default(),
            root,
            checkpoints,
            hooks: Hooks::new(),
            sandbox: None,
            progress: Some(progress_tx),
            session_id: None,
            artifact_root: None,
            scratch_dir: None,
            confine_reads: false,
            read_access: Arc::new(RwLock::new(ReadAccess::default())),
            active_tool_id: None,
            approval: None,
            model: None,
            reasoning_effort: None,
        }
    }

    /// Session id of the agent that owns this context, when known.
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    /// Record the owning agent's session id (set by the agent on construction).
    pub fn set_session_id(&mut self, session_id: Option<String>) {
        self.session_id = session_id;
    }

    /// Builder form of [`Self::set_session_id`].
    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    /// Model/effort of the owning agent, kept in sync by the agent loop so
    /// tools (Subagent/Swarm) inherit the *current* selection, not the
    /// snapshot captured when the tool registry was built.
    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }
    pub fn reasoning_effort(&self) -> Option<&str> {
        self.reasoning_effort.as_deref()
    }
    pub fn set_model(&mut self, model: Option<String>) {
        self.model = model;
    }
    pub fn set_reasoning_effort(&mut self, effort: Option<String>) {
        self.reasoning_effort = effort;
    }

    /// Attach a channel that tools can use to report incremental progress
    /// (e.g. a subagent forwarding its child turn events to the UI).
    pub fn with_progress(mut self, progress: Sender<ToolProgress>) -> Self {
        self.progress = Some(progress);
        self
    }

    /// Replace the progress channel (installed per turn by the agent loop).
    pub fn set_progress(&mut self, progress: Option<Sender<ToolProgress>>) {
        self.progress = progress;
    }

    pub fn progress(&self) -> Option<&Sender<ToolProgress>> {
        self.progress.as_ref()
    }

    /// Send one progress event when a channel is attached. Never blocks:
    /// a full or closed channel simply drops the event (slow consumer or
    /// the turn was cancelled).
    pub fn emit_progress(&self, progress: ToolProgress) {
        if let Some(sender) = &self.progress {
            let _ = sender.try_send(progress);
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

    /// Rebind the workspace root (e.g. when switching projects/sessions in Web).
    pub fn set_root(&mut self, root: impl Into<PathBuf>) {
        let old_root = std::mem::replace(&mut self.root, root.into());
        if let Some(sandbox) = &mut self.sandbox
            && sandbox.mode == crate::sandbox::SandboxMode::WorkspaceWrite
        {
            let mut replaced = false;
            for entry in &mut sandbox.writable_roots {
                if *entry == old_root {
                    *entry = self.root.clone();
                    replaced = true;
                }
            }
            if !replaced
                && !sandbox
                    .writable_roots
                    .iter()
                    .any(|entry| *entry == self.root)
            {
                sandbox.writable_roots.push(self.root.clone());
            }
        }
    }

    pub fn checkpoints(&self) -> &CheckpointStore {
        &self.checkpoints
    }

    /// Clone-friendly override used by child agents that must not share the
    /// parent's active-turn checkpoint state.
    pub fn with_checkpoints(mut self, checkpoints: CheckpointStore) -> Self {
        self.checkpoints = checkpoints;
        self
    }

    /// Allow read-only tools to read globally externalized artifacts.
    pub fn with_artifact_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.artifact_root = Some(root.into());
        self
    }

    pub fn artifact_root(&self) -> Option<&Path> {
        self.artifact_root.as_deref()
    }

    /// Replace the artifact root (in-place form of [`Self::with_artifact_root`],
    /// used when the owning agent switches session identity).
    pub fn set_artifact_root(&mut self, root: Option<PathBuf>) {
        self.artifact_root = root;
    }

    /// Id of the currently executing tool call (used to correlate live
    /// streaming `ToolProgress` chunks such as `Bash` output).
    pub fn with_active_tool_id(mut self, id: impl Into<String>) -> Self {
        self.active_tool_id = Some(id.into());
        self
    }

    pub fn set_active_tool_id(&mut self, id: Option<String>) {
        self.active_tool_id = id;
    }

    pub fn active_tool_id(&self) -> Option<&str> {
        self.active_tool_id.as_deref()
    }

    /// Attach an optional high-risk command approval policy.
    pub fn with_approval(mut self, policy: ApprovalPolicy) -> Self {
        self.approval = Some(policy);
        self
    }

    pub fn approval(&self) -> Option<&ApprovalPolicy> {
        self.approval.as_ref()
    }

    /// Attach a per-session `/tmp` scratch directory for temporary scripts and
    /// intermediate outputs. Both reads and writes are allowed here.
    pub fn with_scratch_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.scratch_dir = Some(dir.into());
        self
    }

    pub fn set_scratch_dir(&mut self, dir: Option<PathBuf>) {
        self.scratch_dir = dir;
    }

    pub fn scratch_dir(&self) -> Option<&Path> {
        self.scratch_dir.as_deref()
    }

    /// Confine read-only tools (`Read`, `Glob`, `Grep`) to the workspace,
    /// artifact root, and scratch directory. By default reads can inspect
    /// other directories while writes remain confined.
    pub fn with_confined_reads(mut self, confined: bool) -> Self {
        self.confine_reads = confined;
        self
    }

    pub fn set_confined_reads(&mut self, confined: bool) {
        self.confine_reads = confined;
    }

    pub fn reads_confined(&self) -> bool {
        self.confine_reads
    }

    /// Record that `path` was read (e.g. via `Read`), unlocking writes/edits
    /// to that file for the remainder of the session.
    pub fn record_read_file(&self, path: &Path) {
        let mut access = self
            .read_access
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        access.files.insert(normalize(path));
        if let Ok(canon) = path.canonicalize() {
            access.files.insert(canon);
        }
    }

    /// Record that directory `path` was inspected (e.g. via `Glob` or
    /// `Grep`), unlocking writes/edits under that directory for the remainder
    /// of the session. Filesystem root `/` is ignored.
    pub fn record_read_dir(&self, path: &Path) {
        let norm = normalize(path);
        let canon = path.canonicalize().ok();
        if norm == Path::new("/") || canon.as_deref() == Some(Path::new("/")) {
            return;
        }
        let mut access = self
            .read_access
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        access.dirs.insert(norm);
        if let Some(canon) = canon {
            access.dirs.insert(canon);
        }
    }

    /// Clear all recorded read-before-write unlocks (e.g. on session switch).
    pub fn clear_read_access(&self) {
        let mut access = self
            .read_access
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        access.files.clear();
        access.dirs.clear();
    }

    /// Existing directories and files unlocked via reads, used to extend
    /// `SandboxMode::WorkspaceWrite` Landlock writable roots in `Bash`.
    pub fn read_write_roots(&self) -> Vec<PathBuf> {
        let access = self
            .read_access
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut out = Vec::new();
        for path in access.dirs.iter().chain(access.files.iter()) {
            if path.exists() && !out.iter().any(|existing| existing == path) {
                out.push(path.clone());
            }
        }
        out
    }

    /// Resolve `path` for a read-only tool (`Read`, `Glob`, `Grep`).
    ///
    /// By default (`confine_reads == false`), read-only tools can inspect any
    /// directory (including `~` and external folders), matching `SandboxPolicy`
    /// read-everywhere semantics while writes remain confined. When
    /// `confine_reads` is enabled, reads are restricted to the workspace,
    /// artifact root, and scratch directory.
    pub fn resolve_read(&self, path: impl AsRef<Path>) -> anyhow::Result<PathBuf> {
        let path = expand_tilde(path.as_ref());
        let joined = if path.is_absolute() {
            path
        } else {
            self.root.join(path)
        };
        let normalized = normalize(&joined);

        if !self.confine_reads {
            return Ok(normalized);
        }

        // Symlink-aware check: when the candidate exists, canonicalize it
        // (resolving every symlink component) and compare component-wise
        // against the canonicalized allowed roots. A symlink inside the
        // workspace that points outside therefore fails here even though
        // its lexical form is inside. `Path::starts_with` is component-wise.
        if let Ok(canonical) = joined.canonicalize() {
            let mut canonical_roots: Vec<PathBuf> = Vec::new();
            if let Ok(root) = self.root.canonicalize() {
                canonical_roots.push(root);
            }
            if let Some(root) = &self.artifact_root
                && let Ok(root) = root.canonicalize()
            {
                canonical_roots.push(root);
            }
            if let Some(root) = &self.scratch_dir
                && let Ok(root) = root.canonicalize()
            {
                canonical_roots.push(root);
            }
            if !canonical_roots.is_empty() {
                if canonical_roots
                    .iter()
                    .any(|root| canonical.starts_with(root))
                {
                    return Ok(normalized);
                }
                anyhow::bail!(
                    "path `{}` escapes the workspace root `{}` and artifact root",
                    joined.display(),
                    self.root.display()
                );
            }
            // No allowed root could be canonicalized (e.g. it does not
            // exist yet); fall through to the lexical check below.
        }

        // Non-existent candidate (or no canonicalizable root): lexical
        // normalized check.
        if normalized.starts_with(normalize(&self.root)) {
            return Ok(normalized);
        }
        if let Some(root) = &self.artifact_root
            && normalized.starts_with(normalize(root))
        {
            return Ok(normalized);
        }
        if let Some(root) = &self.scratch_dir
            && normalized.starts_with(normalize(root))
        {
            return Ok(normalized);
        }
        anyhow::bail!(
            "path `{}` escapes the workspace root `{}` and artifact root",
            joined.display(),
            self.root.display()
        )
    }

    /// Resolve `path` for write/edit tools against the workspace root, the
    /// session scratch directory, and any file or directory previously read in
    /// this session ("read-before-write"), rejecting escapes outside.
    pub fn resolve(&self, path: impl AsRef<Path>) -> anyhow::Result<PathBuf> {
        let path = expand_tilde(path.as_ref());
        let joined = if path.is_absolute() {
            path
        } else {
            self.root.join(path)
        };
        let normalized = normalize(&joined);
        let mut allowed_dirs: Vec<PathBuf> = vec![normalize(&self.root)];
        if let Some(scratch) = self.scratch_dir.as_deref() {
            allowed_dirs.push(normalize(scratch));
        }
        let access = self
            .read_access
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let lexical_ok = allowed_dirs.iter().any(|root| normalized.starts_with(root))
            || access.files.contains(&normalized)
            || access.dirs.iter().any(|dir| normalized.starts_with(dir));
        if !lexical_ok {
            anyhow::bail!(
                "path `{}` escapes the workspace root `{}` (read the file or inspect its directory with Read/Glob/Grep first)",
                joined.display(),
                self.root.display()
            );
        }

        let mut canonical_dirs: Vec<PathBuf> = Vec::new();
        if let Ok(root) = self.root.canonicalize() {
            canonical_dirs.push(root);
        }
        if let Some(scratch) = self.scratch_dir.as_deref()
            && let Ok(root) = scratch.canonicalize()
        {
            canonical_dirs.push(root);
        }
        for dir in &access.dirs {
            if let Ok(canon_dir) = dir.canonicalize() {
                canonical_dirs.push(canon_dir);
            }
        }

        if joined.exists()
            && let Ok(canon) = joined.canonicalize()
        {
            if (!canonical_dirs.is_empty() || !access.files.is_empty())
                && !access.files.contains(&canon)
                && !canonical_dirs.iter().any(|dir| canon.starts_with(dir))
            {
                anyhow::bail!(
                    "path `{}` escapes the workspace root `{}` (read the file or inspect its directory with Read/Glob/Grep first)",
                    joined.display(),
                    self.root.display()
                );
            }
        } else if let Some(existing_ancestor) = joined.ancestors().find(|p| p.exists())
            && let Ok(canonical_ancestor) = existing_ancestor.canonicalize()
            && !canonical_dirs.is_empty()
            && !canonical_dirs
                .iter()
                .any(|dir| canonical_ancestor.starts_with(dir))
        {
            anyhow::bail!(
                "path `{}` escapes the workspace root `{}` (read the file or inspect its directory with Read/Glob/Grep first)",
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

/// Expand a leading `~` or `~/` against `$HOME` (if set and non-empty).
fn expand_tilde(path: &Path) -> PathBuf {
    let Some(raw) = path.to_str() else {
        return path.to_path_buf();
    };
    if raw == "~"
        && let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty())
    {
        return PathBuf::from(home);
    }
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty())
    {
        return PathBuf::from(home).join(rest);
    }
    path.to_path_buf()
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
    use std::fs;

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

    #[test]
    fn reads_allow_artifacts_but_writes_stay_inside_the_workspace() {
        let ctx = ToolContext::new("/tmp/ws")
            .with_artifact_root("/tmp/artifacts")
            .with_confined_reads(true);
        assert_eq!(
            ctx.resolve_read("/tmp/artifacts/out.txt").unwrap(),
            PathBuf::from("/tmp/artifacts/out.txt")
        );
        assert!(ctx.resolve("/tmp/artifacts/out.txt").is_err());
        assert!(ctx.resolve_read("/etc/passwd").is_err());
    }

    #[test]
    fn default_reads_allow_outside_and_tilde_while_writes_stay_confined() {
        let ctx = ToolContext::new("/tmp/ws");
        assert_eq!(
            ctx.resolve_read("/etc/passwd").unwrap(),
            PathBuf::from("/etc/passwd")
        );
        assert_eq!(
            ctx.resolve_read("../outside/file.txt").unwrap(),
            PathBuf::from("/tmp/outside/file.txt")
        );
        if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            assert_eq!(
                ctx.resolve_read("~/notes.txt").unwrap(),
                PathBuf::from(home).join("notes.txt")
            );
        }
        assert!(ctx.resolve("../outside/file.txt").is_err());
        assert!(ctx.resolve("/etc/passwd").is_err());
    }

    #[test]
    fn writes_allow_scratch_dir_but_reject_other_outside_paths() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let scratch = dir.path().join("scratch");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&scratch).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let ctx = ToolContext::new(&ws).with_scratch_dir(&scratch);
        assert_eq!(
            ctx.resolve(scratch.join("probe.py")).unwrap(),
            scratch.join("probe.py")
        );
        assert!(ctx.resolve(outside.join("nope.txt")).is_err());
    }

    #[test]
    fn set_root_updates_workspace_write_sandbox_root() {
        let mut ctx = ToolContext::new("/tmp/old_ws").with_sandbox(
            crate::sandbox::SandboxPolicy::workspace_write("/tmp/old_ws"),
        );
        ctx.set_root("/tmp/new_ws");
        let sandbox = ctx.sandbox().unwrap();
        assert_eq!(sandbox.writable_roots, vec![PathBuf::from("/tmp/new_ws")]);
    }

    #[test]
    fn read_file_and_read_dir_unlock_writes_for_those_paths_only() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let outside = dir.path().join("outside");
        let sibling_dir = dir.path().join("sibling_dir");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&sibling_dir).unwrap();
        let target_file = outside.join("target.txt");
        let sibling_file = outside.join("sibling.txt");
        fs::write(&target_file, "hi").unwrap();
        fs::write(&sibling_file, "stay locked").unwrap();

        let ctx = ToolContext::new(&ws);
        assert!(ctx.resolve(&target_file).is_err());

        ctx.record_read_file(&target_file);
        assert_eq!(ctx.resolve(&target_file).unwrap(), target_file);
        assert!(
            ctx.resolve(&sibling_file).is_err(),
            "reading one file must not unlock sibling files"
        );

        ctx.record_read_dir(&outside);
        assert_eq!(ctx.resolve(&sibling_file).unwrap(), sibling_file);
        let new_file = outside.join("created.txt");
        assert_eq!(ctx.resolve(&new_file).unwrap(), new_file);
        assert!(
            ctx.resolve(sibling_dir.join("locked.txt")).is_err(),
            "sibling directory must stay locked"
        );

        ctx.record_read_dir(Path::new("/"));
        assert!(
            ctx.resolve("/etc/passwd").is_err(),
            "recording '/' must never unlock the whole filesystem"
        );
    }

    #[test]
    fn child_checkpoint_state_is_independent_from_the_parent() {
        let dir = tempfile::tempdir().unwrap();
        // Inject a tempdir CheckpointStore explicitly: `ToolContext::new`
        // would otherwise point at the real `~/.myriad/checkpoints`.
        let parent = ToolContext::new(dir.path())
            .with_checkpoints(CheckpointStore::new(dir.path().join("parent-ckpt")));
        parent.checkpoints().begin_turn(dir.path());
        let file = dir.path().join("a.txt");
        fs::write(&file, "v1").unwrap();
        parent.checkpoints().save(&file).unwrap();

        let child = parent
            .clone()
            .with_checkpoints(CheckpointStore::new(dir.path().join("child")));
        child.checkpoints().begin_turn(dir.path());
        child.checkpoints().finish_turn();

        let parent_files = parent.checkpoints().finish_turn();
        assert_eq!(
            parent_files.len(),
            1,
            "child finish must not clear parent backups"
        );
        assert_eq!(parent_files[0].rel_path, "a.txt");
        assert!(
            parent_files[0]
                .backup
                .as_ref()
                .is_none_or(|p| p.starts_with(dir.path())),
            "backup must be under the tempdir, not ~/.myriad: {:?}",
            parent_files[0].backup
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_read_rejects_symlink_escape() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let outside_file = outside.join("secret.txt");
        fs::write(&outside_file, "secret").unwrap();
        let inside_file = ws.join("inside.txt");
        fs::write(&inside_file, "inside").unwrap();
        symlink(&outside_file, ws.join("escape.txt")).unwrap();
        symlink(&inside_file, ws.join("alias.txt")).unwrap();
        symlink(&outside, ws.join("escape-dir")).unwrap();

        let ctx = ToolContext::new(&ws).with_confined_reads(true);
        // Direct and via symlinked directory: both escape after canonicalization.
        assert!(ctx.resolve_read("escape.txt").is_err());
        assert!(ctx.resolve_read("escape-dir/secret.txt").is_err());
        assert!(ctx.resolve_read(&outside_file).is_err());
        // Legitimate in-workspace paths (including an internal symlink) pass.
        assert!(ctx.resolve_read("inside.txt").is_ok());
        assert!(ctx.resolve_read("alias.txt").is_ok());
        // Non-existent candidate falls back to the lexical check.
        assert!(ctx.resolve_read("not-created-yet.txt").is_ok());
        assert!(ctx.resolve_read("../outside/secret.txt").is_err());
    }

    #[test]
    fn emit_progress_drops_events_when_the_bounded_channel_is_full() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(2);
        let ctx = ToolContext::new("/tmp/ws").with_progress(tx);
        let event = |n: usize| ToolProgress {
            tool: "Bash".into(),
            source: "test".into(),
            label: "test".into(),
            event: serde_json::json!({"n": n}),
        };
        // try_send semantics: emitting past capacity must not block or panic.
        ctx.emit_progress(event(1));
        ctx.emit_progress(event(2));
        ctx.emit_progress(event(3));
        assert_eq!(rx.try_recv().unwrap().event["n"], 1);
        assert_eq!(rx.try_recv().unwrap().event["n"], 2);
        assert!(rx.try_recv().is_err(), "third event must have been dropped");
    }

    #[test]
    fn default_context_has_a_bounded_progress_sender_and_emit_is_a_no_op() {
        let ctx = ToolContext::new("/tmp/ws");
        assert!(ctx.progress().is_some());
        // Receiver was dropped in `new`, so this drops on closed instead of
        // panicking or blocking.
        ctx.emit_progress(ToolProgress {
            tool: "Bash".into(),
            source: "test".into(),
            label: "test".into(),
            event: serde_json::Value::Null,
        });
        let mut ctx = ToolContext::new("/tmp/ws");
        ctx.set_progress(None);
        assert!(ctx.progress().is_none());
        ctx.emit_progress(ToolProgress {
            tool: "Bash".into(),
            source: "test".into(),
            label: "test".into(),
            event: serde_json::Value::Null,
        });
    }
}
