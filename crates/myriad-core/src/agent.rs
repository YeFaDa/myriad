//! The single-agent turn loop.
mod catalog;

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static SESSION_SEQ: AtomicU64 = AtomicU64::new(1);

fn new_session_id() -> String {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default();
    let seq = SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("myriad-{stamp:x}-{seq:04x}")
}

fn safe_session_subdir(base: std::path::PathBuf, session_id: &str) -> std::path::PathBuf {
    let safe = !session_id.is_empty()
        && session_id != "."
        && session_id != ".."
        && !session_id.contains('/')
        && !session_id.contains('\\');
    if safe { base.join(session_id) } else { base }
}

/// Per-session artifact root for `session_id`. Ids are internal identifiers,
/// but guard against path separators / dot segments so a malformed id can
/// never address artifacts outside the artifacts directory.
fn artifact_root_for(session_id: &str) -> std::path::PathBuf {
    safe_session_subdir(crate::session::default_home().join("artifacts"), session_id)
}

/// Per-session `/tmp` scratch root for temporary scripts and intermediate files.
pub fn scratch_root_for(session_id: &str) -> std::path::PathBuf {
    safe_session_subdir(std::env::temp_dir().join("myriad-scratch"), session_id)
}

/// Whether `path` is a per-session ephemeral workspace created by
/// [`crate::session::ephemeral_workspace`] under the system temp directory.
pub fn is_ephemeral_workspace(path: &std::path::Path) -> bool {
    let temp = std::env::temp_dir();
    let canonical_temp = temp.canonicalize().unwrap_or(temp);
    let canonical_path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    canonical_path.starts_with(&canonical_temp)
        && canonical_path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("myriad-"))
}

fn resolve_scratch_dir(root: &std::path::Path, session_id: &str) -> std::path::PathBuf {
    if is_ephemeral_workspace(root) {
        root.to_path_buf()
    } else {
        scratch_root_for(session_id)
    }
}

use futures_util::StreamExt;
use myriad_tools::registry::ToolResult as LocalToolResult;
use myriad_tools::{CheckpointStore, FileBackup, ToolContext, ToolRegistry};
use myriad_wire::{
    ChatRequest, ContentBlock, Message, Provider, Role, StopReason, StreamEvent, ToolCall,
    ToolResult as WireToolResult, ToolSpec, Usage,
};
use tokio::sync::watch;

use crate::artifacts::ArtifactStore;
use crate::compaction::CompactionIndex;
use crate::session::{SessionTree, TurnCheckpoint};

/// Static options for an [`Agent`].
#[derive(Debug, Clone)]
pub struct AgentOptions {
    pub model: String,
    pub system: String,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub reasoning_effort: Option<String>,
    /// Optional per-turn tool-round cap (`None` = unlimited, guarded by
    /// doom-loop, consecutive-error, and budget/timeout controls).
    pub max_tool_rounds: Option<usize>,
    /// Consecutive identical tool-call batches before tripping the doom-loop
    /// guard (`0` disables).
    pub max_repeated_tool_calls: usize,
    /// Consecutive rounds where every tool call fails (`0` disables).
    pub max_consecutive_error_rounds: usize,
    /// Consecutive identical `(calls, results)` or alternating A-B-A-B
    /// stagnant tool rounds before stopping (`0` disables).
    pub max_stagnant_rounds: usize,
    /// Consecutive empty/no-tool-call continuations before stopping (`0` disables).
    pub max_empty_continuations: usize,
    /// Optional wall-clock limit for an entire turn (`None` = unlimited).
    pub turn_timeout: Option<Duration>,
    pub memory: crate::config::MemoryConfig,
}

impl AgentOptions {
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            system: crate::prompt::CODING_AGENT.to_string(),
            max_tokens: None,
            temperature: None,
            reasoning_effort: None,
            max_tool_rounds: None,
            max_repeated_tool_calls: 3,
            max_consecutive_error_rounds: 6,
            max_stagnant_rounds: 3,
            max_empty_continuations: 3,
            turn_timeout: None,
            memory: Default::default(),
        }
    }
}

/// Incremental notifications emitted during a turn.
#[derive(Debug, Clone)]
pub enum AgentEvent {
    Routing(crate::routing::RouteEvent),
    TextDelta(String),
    ThinkingDelta(String),
    ThinkingRedacted,
    /// Cumulative generation counters at an intermediate tool boundary.
    RoundUsage {
        usage: Usage,
        elapsed_ms: u64,
    },
    ToolCallStarted {
        id: String,
        name: String,
        arguments: serde_json::Value,
    },
    /// Incremental live output chunk streamed while a tool runs.
    ToolOutput {
        id: String,
        chunk: String,
    },
    ToolCallFinished {
        id: String,
        name: String,
        arguments: serde_json::Value,
        result: LocalToolResult,
    },
    /// A nested event forwarded by a child subagent (streamed through the
    /// parent turn so UIs can render the child's text and tool calls live).
    Subagent {
        id: String,
        role: String,
        event: Box<crate::stream::TurnEvent>,
    },
}

/// Result of a completed turn.
#[derive(Debug, Clone)]
pub struct TurnOutcome {
    pub text: String,
    pub usage: Usage,
    pub stop_reason: StopReason,
    /// Model that produced the turn.
    pub model: String,
    /// Normalized reasoning effort sent for the turn, when set.
    pub reasoning_effort: Option<String>,
    /// Cumulative provider-stream duration, excluding tool execution. Used to
    /// derive generation tokens/sec rather than average turn throughput.
    pub elapsed_ms: u64,
}

/// Result of a `/revert` or `/unrevert` operation.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RevertOutcome {
    pub target_node_id: String,
    pub restored_files: Vec<String>,
    pub deleted_files: Vec<String>,
    pub used_git_tree: bool,
    pub prefill_prompt: String,
}

#[derive(Debug, Clone)]
struct UndoSnapshot {
    previous_cursor: Option<String>,
    git_tree: Option<String>,
    files: Vec<FileBackup>,
}

/// A conversational agent bound to one provider, tool set and workspace.
pub struct Agent {
    provider: Arc<dyn Provider>,
    discovered: Vec<String>,
    tools: ToolRegistry,
    ctx: ToolContext,
    options: AgentOptions,
    session_id: String,
    session: SessionTree,
    artifacts: ArtifactStore,
    allowlist: Option<Vec<String>>,
    denylist: Option<Vec<String>>,
    pub(crate) route: Option<crate::routing::Route>,
    turn_suffix: Option<String>,
    last_revert: Option<UndoSnapshot>,
    /// Monotonic interrupt signal shared with the frontend (TUI/CLI driver).
    cancel: Option<watch::Receiver<u64>>,
    /// Reversible folds applied to the outgoing request history.
    compaction: CompactionIndex,
    memory: Option<crate::memory_runtime::MemoryRuntime>,
    /// Model context window in tokens, when the catalog knows it.
    context_limit: Option<u64>,
    /// Live-catalog effort ladder for the current model, when known.
    /// `None` means the catalog has nothing to say (not loaded or model
    /// unlisted), so the selection is retained. `Some(levels)` is
    /// authoritative: selections not in `levels` (including empty `[]`)
    /// are dropped at the storage boundary.
    effort_levels: Option<Vec<String>>,
}

impl Agent {
    pub fn new(
        provider: Arc<dyn Provider>,
        tools: ToolRegistry,
        ctx: ToolContext,
        mut options: AgentOptions,
    ) -> Self {
        // Adopt the caller's session id when one is already known (e.g. a
        // context cloned from the parent agent) so `session_id`, the tool
        // context, and the artifact root all describe the same session;
        // otherwise mint a fresh id. The artifact root is always derived
        // from the final id via `sync_session_identity`'s helper logic.
        let session_id = ctx
            .session_id()
            .map(str::to_string)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(new_session_id);
        let artifacts = ArtifactStore::new(artifact_root_for(&session_id));
        options.reasoning_effort = options
            .reasoning_effort
            .take()
            .and_then(|effort| myriad_wire::normalize_reasoning_effort(&effort));
        let mut ctx = ctx;
        ctx.set_session_id(Some(session_id.clone()));
        ctx.set_model(Some(options.model.clone()));
        ctx.set_reasoning_effort(options.reasoning_effort.clone());
        let scratch = resolve_scratch_dir(ctx.root(), &session_id);
        ctx.set_scratch_dir(Some(scratch));
        ctx = ctx.with_artifact_root(artifacts.root().to_path_buf());
        Self {
            discovered: Default::default(),
            provider,
            tools,
            ctx,
            options,
            session_id,
            session: SessionTree::in_memory(),
            artifacts,
            allowlist: None,
            denylist: None,
            route: None,
            turn_suffix: None,
            last_revert: None,
            cancel: None,
            compaction: CompactionIndex::new(),
            memory: None,
            context_limit: None,
            effort_levels: None,
        }
    }

    pub(crate) fn prefer_serial(&self) -> bool {
        self.memory
            .as_ref()
            .is_some_and(|memory| memory.prefer_serial())
    }

    pub fn inherit_worker_policy(&mut self, parent: &ToolContext) {
        self.ctx.budget = parent.budget.clone();
        self.ctx = self.ctx.clone().with_hooks(parent.hooks().clone());
        if let Some(policy) = parent.approval() {
            self.ctx = self.ctx.clone().with_approval(policy.clone());
        }
    }

    pub fn set_budget(&mut self, budget: Arc<myriad_tools::budget::Budget>) {
        self.ctx.budget = budget;
    }

    pub fn budget(&self) -> Arc<myriad_tools::budget::Budget> {
        self.ctx.budget.clone()
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Keep `session_id`, the tool context, and the artifact store pointing
    /// at the same session. Every entry point that changes the session
    /// identity (construction, `with_session*`, `replace_session`,
    /// `clear_history`) must funnel through here; a stale context id makes
    /// subagent ownership checks and artifact isolation lie.
    fn sync_session_identity(&mut self) {
        self.discovered.clear();
        let root = artifact_root_for(&self.session_id);
        self.artifacts = ArtifactStore::new(root.clone());
        self.ctx.set_session_id(Some(self.session_id.clone()));
        self.ctx.set_artifact_root(Some(root));
        let scratch = resolve_scratch_dir(self.ctx.root(), &self.session_id);
        self.ctx.set_scratch_dir(Some(scratch));
    }

    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = session_id.into();
        self.sync_session_identity();
        self
    }

    /// Restrict which tools may run and are advertised (used by Plan mode).
    pub fn set_allowlist(&mut self, tools: Option<Vec<String>>) {
        self.allowlist = tools;
    }

    /// Hide specific tools from schema and reject at dispatch (e.g. control tools when `/orch` is off).
    pub fn set_denylist(&mut self, tools: Option<Vec<String>>) {
        self.denylist = tools;
    }

    /// Static options and guardrails configured for this agent.
    pub fn options(&self) -> &AgentOptions {
        &self.options
    }

    /// Dynamic suffix appended at the end of the system prompt (preserves static prefix cache).
    pub fn set_turn_suffix(&mut self, suffix: Option<String>) {
        self.turn_suffix = suffix;
    }

    /// Attach (or detach) the interrupt signal consumed by the turn loop.
    ///
    /// The receiver is not drained here: callers mark the current value seen
    /// before starting a turn (e.g. `watch::Receiver::borrow_and_update`), so a
    /// cancellation that arrives between rounds is still observed.
    pub fn set_cancel(&mut self, cancel: Option<watch::Receiver<u64>>) {
        self.cancel = cancel;
    }

    /// Whether an interrupt arrived since the receiver's last seen value.
    fn cancel_requested(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|rx| rx.has_changed().unwrap_or(false))
    }

    /// Reversible compaction state for the active conversation.
    pub fn compaction(&self) -> &CompactionIndex {
        &self.compaction
    }

    pub fn compaction_mut(&mut self) -> &mut CompactionIndex {
        &mut self.compaction
    }

    /// Drop folds; call whenever the active branch changes.
    pub fn reset_compaction(&mut self) {
        self.compaction = CompactionIndex::new();
    }

    pub fn persist_compaction(&mut self) -> anyhow::Result<()> {
        self.session.save_compaction(&self.compaction)
    }

    /// Context window of the active model, when known.
    pub fn context_limit(&self) -> Option<u64> {
        self.context_limit
    }

    pub fn set_context_limit(&mut self, limit: Option<u64>) {
        self.context_limit = limit;
    }

    pub fn reasoning_effort(&self) -> Option<&str> {
        self.options.reasoning_effort.as_deref()
    }

    /// Install the live-catalog ladder for the current model and immediately
    /// re-validate the current selection against it. Frontends set this from
    /// the same catalog entry that provides `context_limit`.
    pub fn set_effort_levels(&mut self, levels: Option<Vec<String>>) {
        self.effort_levels = levels.map(myriad_wire::normalize_reasoning_efforts);
        self.options.reasoning_effort = myriad_wire::validate_effort_against_levels(
            self.options.reasoning_effort.as_deref(),
            self.effort_levels.as_deref(),
        );
        self.ctx
            .set_reasoning_effort(self.options.reasoning_effort.clone());
    }

    pub fn set_reasoning_effort(&mut self, effort: Option<String>) {
        // Storage boundary: with a known catalog ladder, only advertised
        // levels are recorded/displayed/sent. Unknown ladder (catalog not
        // loaded yet or model unlisted) keeps the normalized selection until
        // the ladder arrives and re-validates it in `set_effort_levels`.
        self.options.reasoning_effort = myriad_wire::validate_effort_against_levels(
            effort.as_deref(),
            self.effort_levels.as_deref(),
        );
        self.ctx
            .set_reasoning_effort(self.options.reasoning_effort.clone());
    }

    pub fn set_provider(&mut self, provider: Arc<dyn Provider>) {
        if !Arc::ptr_eq(&self.provider, &provider) {
            self.effort_levels = None;
        }
        self.provider = provider;
    }

    pub fn provider(&self) -> &Arc<dyn Provider> {
        &self.provider
    }

    pub fn model(&self) -> &str {
        &self.options.model
    }

    pub fn set_model(&mut self, model: impl Into<String>) {
        let next = model.into();
        if self.options.model != next {
            self.options.model = next;
            // Clear the previous model's ladder so a subsequent
            // `set_reasoning_effort` for the new model is never validated
            // against stale levels.
            self.effort_levels = None;
            self.set_reasoning_effort(None);
            self.context_limit = None;
            self.ctx.set_model(Some(self.options.model.clone()));
        }
    }

    pub fn set_system(&mut self, system: impl Into<String>) {
        self.options.system = system.into();
    }

    /// Rebind the agent's workspace root and project memory runtime.
    pub fn set_workspace(&mut self, root: impl Into<std::path::PathBuf>) {
        self.ctx.set_root(root);
        let scratch = resolve_scratch_dir(self.ctx.root(), &self.session_id);
        self.ctx.set_scratch_dir(Some(scratch));
        self.bind_memory();
    }

    pub fn scratch_dir(&self) -> Option<&std::path::Path> {
        self.ctx.scratch_dir()
    }

    pub fn tools_mut(&mut self) -> &mut ToolRegistry {
        &mut self.tools
    }

    /// Continue the child directly, using the same ownership, model resolution
    /// and background event delivery as an agent-initiated continuation.
    pub async fn continue_subagent(&self, id: &str, task: &str) -> LocalToolResult {
        if id.trim().is_empty() || task.trim().is_empty() {
            return LocalToolResult::error("subagent id and follow-up are required");
        }
        if !self.tool_allowed("Subagent") {
            return LocalToolResult::error("Subagent is disabled in the current mode");
        }
        self.tools
            .execute(
                &self.ctx,
                "Subagent",
                serde_json::json!({
                    "subagent_id": id, "task": task, "background": true
                }),
            )
            .await
    }

    /// Steer a running background child immediately without waiting for its
    /// current turn to finish. Falls back to `continue_subagent` if idle.
    pub async fn steer_subagent(&self, id: &str, instruction: &str) -> LocalToolResult {
        if id.trim().is_empty() || instruction.trim().is_empty() {
            return LocalToolResult::error("subagent id and steering instruction are required");
        }
        if !self.tool_allowed("Subagent") {
            return LocalToolResult::error("Subagent is disabled in the current mode");
        }
        self.tools
            .execute(
                &self.ctx,
                "Subagent",
                serde_json::json!({
                    "subagent_id": id, "steer": instruction
                }),
            )
            .await
    }

    /// Cancel a running background child immediately.
    pub async fn cancel_subagent(&self, id: &str) -> LocalToolResult {
        if id.trim().is_empty() {
            return LocalToolResult::error("subagent id is required");
        }
        if !self.tool_allowed("Subagent") {
            return LocalToolResult::error("Subagent is disabled in the current mode");
        }
        self.tools
            .execute(
                &self.ctx,
                "Subagent",
                serde_json::json!({
                    "subagent_id": id, "cancel": true
                }),
            )
            .await
    }

    pub(crate) fn git_workspace(&self) -> bool {
        self.ctx.root().join(".git").exists()
    }

    fn tool_allowed(&self, name: &str) -> bool {
        if self.route.as_ref().is_some_and(|r| r.serial) && matches!(name, "Subagent" | "Swarm") {
            return false;
        }
        self.allowlist
            .as_ref()
            .is_none_or(|tools| tools.iter().any(|t| t == name))
            && !self
                .denylist
                .as_ref()
                .is_some_and(|tools| tools.iter().any(|t| t == name))
    }

    fn bind_memory(&mut self) {
        self.memory = crate::memory_runtime::MemoryRuntime::bind(
            &crate::session::default_home(),
            self.session.meta(),
            self.options.memory,
        );
    }

    /// Use a persistent (or pre-populated) session tree.
    pub fn with_session(mut self, session: SessionTree) -> Self {
        if !session.id().is_empty() {
            self.session_id = session.id().to_string();
        }
        self.sync_session_identity();
        self.compaction = session.saved_compaction().clone();
        self.session = session;
        self.bind_memory();
        self
    }

    /// Replace the active session tree (e.g. on `/resume` or `/new`).
    pub fn replace_session(&mut self, session: SessionTree) {
        self.session_id = if session.id().is_empty() {
            new_session_id()
        } else {
            session.id().to_string()
        };
        self.ctx.clear_read_access();
        self.sync_session_identity();
        self.compaction = session.saved_compaction().clone();
        self.session = session;
        self.bind_memory();
        self.last_revert = None;
    }

    pub fn session(&self) -> &SessionTree {
        &self.session
    }

    /// Mutable session tree access (branching / rewinding the cursor).
    pub fn session_mut(&mut self) -> &mut SessionTree {
        &mut self.session
    }

    /// Fork the active branch and drop positional compaction state.
    pub fn fork_to(&mut self, node_id: &str) -> anyhow::Result<()> {
        self.session.fork_to(node_id)?;
        self.reset_compaction();
        Ok(())
    }

    /// Active branch messages, oldest first.
    pub fn history(&self) -> Vec<Message> {
        self.session.active_history()
    }

    pub fn clear_history(&mut self) -> anyhow::Result<()> {
        self.last_revert = None;
        self.ctx.clear_read_access();
        self.reset_compaction();
        self.session.clear()
    }

    pub fn can_unrevert(&self) -> bool {
        self.last_revert.is_some()
    }

    /// Rewind the session to just before `user_node_id` and restore workspace files.
    pub fn revert_to_user_node(&mut self, user_node_id: &str) -> anyhow::Result<RevertOutcome> {
        let active_ids = self.session.active_node_ids();
        let Some(pos) = active_ids.iter().position(|id| id == user_node_id) else {
            anyhow::bail!("node `{user_node_id}` is not on the active branch");
        };
        let node = self
            .session
            .node(user_node_id)
            .ok_or_else(|| anyhow::anyhow!("unknown node `{user_node_id}`"))?
            .clone();
        anyhow::ensure!(
            node.message.role == Role::User,
            "can only revert to a user turn"
        );
        let prefill_prompt = node
            .message
            .content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");

        let mut turns_newest_first: Vec<Vec<FileBackup>> = Vec::new();
        let mut touched_paths: Vec<String> = Vec::new();
        for id in active_ids[pos..].iter().rev() {
            if let Some(ckpt) = self.session.checkpoint_for(id)
                && !ckpt.files.is_empty()
            {
                for f in &ckpt.files {
                    if !touched_paths.contains(&f.rel_path) {
                        touched_paths.push(f.rel_path.clone());
                    }
                }
                turns_newest_first.push(ckpt.files.clone());
            }
        }

        let target_git_tree = self
            .session
            .checkpoint_for(user_node_id)
            .and_then(|c| c.git_tree.clone());

        let undo = UndoSnapshot {
            previous_cursor: self.session.cursor().map(str::to_string),
            git_tree: CheckpointStore::capture_git_tree(
                self.ctx.root(),
                self.ctx.checkpoints().root(),
            ),
            files: self
                .ctx
                .checkpoints()
                .capture_files_state(self.ctx.root(), &touched_paths)?,
        };

        let report = self.ctx.checkpoints().restore_turns(
            self.ctx.root(),
            target_git_tree.as_deref(),
            &turns_newest_first,
        )?;

        self.session.rewind_to(node.parent.as_deref())?;
        self.last_revert = Some(undo);
        self.reset_compaction();

        Ok(RevertOutcome {
            target_node_id: user_node_id.to_string(),
            restored_files: report.restored_files,
            deleted_files: report.deleted_files,
            used_git_tree: report.used_git_tree,
            prefill_prompt,
        })
    }

    /// Restore the conversation and workspace state from the most recent `/revert`.
    pub fn unrevert(&mut self) -> anyhow::Result<RevertOutcome> {
        let undo = self
            .last_revert
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("nothing to unrevert"))?;
        let report = self.ctx.checkpoints().restore_turns(
            self.ctx.root(),
            undo.git_tree.as_deref(),
            std::slice::from_ref(&undo.files),
        )?;
        self.session.rewind_to(undo.previous_cursor.as_deref())?;
        let target_node_id = undo.previous_cursor.clone().unwrap_or_default();
        self.last_revert = None;
        self.reset_compaction();
        Ok(RevertOutcome {
            target_node_id,
            restored_files: report.restored_files,
            deleted_files: report.deleted_files,
            used_git_tree: report.used_git_tree,
            prefill_prompt: String::new(),
        })
    }

    /// Run one user turn, following tool calls until the model stops.
    pub async fn run_turn(
        &mut self,
        input: impl Into<String>,
        on_event: impl FnMut(AgentEvent),
    ) -> anyhow::Result<TurnOutcome> {
        self.run_turn_with_blocks(vec![ContentBlock::text(input)], on_event)
            .await
    }

    /// Run one user turn with arbitrary content blocks (e.g. text + images).
    pub async fn run_turn_with_blocks(
        &mut self,
        blocks: Vec<ContentBlock>,
        mut on_event: impl FnMut(AgentEvent),
    ) -> anyhow::Result<TurnOutcome> {
        self.last_revert = None;
        let input = {
            let text: String = blocks
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::Text(t) => Some(t.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            if !text.trim().is_empty() {
                text
            } else if blocks
                .iter()
                .any(|b| matches!(b, ContentBlock::Image { .. }))
            {
                "[image]".into()
            } else {
                String::new()
            }
        };
        if let Some(memory) = &mut self.memory {
            memory.begin_turn();
        }
        let pre_git_tree =
            CheckpointStore::capture_git_tree(self.ctx.root(), self.ctx.checkpoints().root());
        self.ctx.checkpoints().begin_turn(self.ctx.root());
        self.session.reconcile_pending_calls()?;
        let user_node_id = self.session.append(Message::user_blocks(blocks))?;
        let timestamp_ms = self
            .session
            .node(&user_node_id)
            .map(|n| n.timestamp_ms)
            .unwrap_or(0);
        if pre_git_tree.is_some() {
            let _ = self.session.record_checkpoint(TurnCheckpoint {
                user_node_id: user_node_id.clone(),
                timestamp_ms,
                git_tree: pre_git_tree.clone(),
                files: Vec::new(),
                usage: None,
                elapsed_ms: 0,
            });
        }

        let (progress_tx, mut progress_rx) = tokio::sync::mpsc::channel(64);
        self.ctx.set_model(Some(self.options.model.clone()));
        self.ctx
            .set_reasoning_effort(self.options.reasoning_effort.clone());
        self.ctx.set_progress(Some(progress_tx));
        let res = self.run_turn_loop(&mut on_event, &mut progress_rx).await;
        self.ctx.set_progress(None);
        let files = self.ctx.checkpoints().finish_turn();
        let (usage, elapsed_ms) = match &res {
            Ok(outcome) => (Some(outcome.usage.clone()), outcome.elapsed_ms),
            Err(_) => (None, 0),
        };
        let _ = self.session.record_checkpoint(TurnCheckpoint {
            user_node_id,
            timestamp_ms,
            git_tree: pre_git_tree,
            files,
            usage,
            elapsed_ms,
        });
        self.persist_compaction()?;
        if let Ok(out) = &res
            && out.stop_reason == StopReason::EndTurn
            && self.tool_allowed("memory")
            && self.tool_allowed("Write")
            && let Some(memory) = &mut self.memory
        {
            memory.after_turn(
                &input,
                out,
                self.provider.clone(),
                &self.session_id,
                self.ctx.budget.clone(),
            );
        }
        res
    }

    async fn run_turn_loop(
        &mut self,
        on_event: &mut impl FnMut(AgentEvent),
        progress_rx: &mut tokio::sync::mpsc::Receiver<myriad_tools::context::ToolProgress>,
    ) -> anyhow::Result<TurnOutcome> {
        let mut generation_ms = 0u64;
        let mut rounds = 0;
        let deadline = self
            .options
            .turn_timeout
            .map(|d| tokio::time::Instant::now() + d);
        let deadline = deadline.into_iter().chain(self.ctx.budget.deadline).min();
        let timeout_label = self
            .options
            .turn_timeout
            .map(|d| format!("timeout:{}s", d.as_secs()))
            .unwrap_or_else(|| "timeout".to_string());
        let mut last_round_sig: Option<Vec<(String, String)>> = None;
        let mut repeated_rounds: usize = 0;
        let mut consecutive_error_rounds: usize = 0;
        let mut empty_continuations: usize = 0;
        let mut stagnation_ring: std::collections::VecDeque<(Vec<(String, String)>, u64)> =
            std::collections::VecDeque::with_capacity(6);
        // Keep the last completed round's output so a round-budget / guard stop
        // can return partial work instead of discarding the whole turn.
        let mut last_text = String::new();
        let mut last_usage = Usage::default();
        loop {
            if self.ctx.budget.exhausted() {
                return Ok(TurnOutcome {
                    text: last_text,
                    usage: last_usage,
                    stop_reason: StopReason::Other("shared_budget_exhausted".into()),
                    model: self.options.model.clone(),
                    reasoning_effort: self.options.reasoning_effort.clone(),
                    elapsed_ms: generation_ms,
                });
            }
            rounds += 1;
            if let Some(limit) = self.options.max_tool_rounds
                && rounds > limit
            {
                return Ok(TurnOutcome {
                    text: last_text,
                    usage: last_usage,
                    stop_reason: StopReason::Other(format!("max_tool_rounds:{limit}")),
                    model: self.options.model.clone(),
                    reasoning_effort: self.options.reasoning_effort.clone(),
                    elapsed_ms: generation_ms,
                });
            }
            if deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
                let reason = if self.ctx.budget.exhausted() {
                    "shared_budget_exhausted".into()
                } else {
                    timeout_label.clone()
                };
                return Ok(TurnOutcome {
                    text: last_text,
                    usage: last_usage,
                    stop_reason: StopReason::Other(reason),
                    model: self.options.model.clone(),
                    reasoning_effort: self.options.reasoning_effort.clone(),
                    elapsed_ms: generation_ms,
                });
            }
            // A cancellation that landed between rounds ends the turn before we
            // spend another provider request.
            if rounds > 1 && self.cancel_requested() {
                return Ok(TurnOutcome {
                    text: last_text,
                    usage: last_usage,
                    stop_reason: StopReason::Other("interrupted".into()),
                    model: self.options.model.clone(),
                    reasoning_effort: self.options.reasoning_effort.clone(),
                    elapsed_ms: generation_ms,
                });
            }

            let mut system = match &self.turn_suffix {
                Some(suffix) if !suffix.trim().is_empty() => {
                    format!("{}\n\n{}", self.options.system.trim_end(), suffix.trim())
                }
                _ => self.options.system.clone(),
            };
            if let Some(route) = &self.route {
                system.push_str(&format!("\n\n<routing>{}</routing>", route.guidance()));
            }
            let history = self.session.active_history();
            if self
                .compaction
                .auto_fold(&history, self.context_limit)
                .is_some()
            {
                self.persist_compaction()?;
                if let Some(memory) = &mut self.memory {
                    memory.refresh();
                }
            }
            let memory_writable = self.tool_allowed("Write");
            if self.tool_allowed("memory")
                && let Some(memory) = &self.memory
            {
                memory.append_context(&mut system);
            }
            let request = ChatRequest {
                model: self.options.model.clone(),
                system: Some(system),
                messages: self.compaction.project(&history),
                // Plan mode hides write tools from the schema as well as
                // rejecting them at dispatch time (defence in depth).
                tools: self.request_tools(memory_writable),
                max_tokens: self.options.max_tokens,
                temperature: self.options.temperature,
                reasoning_effort: self.options.reasoning_effort.clone(),
                session_id: Some(self.session_id.clone()),
            };
            let generation_started = Instant::now();
            let mut timed_out_stream = false;
            let stream = tokio::select! {
                _ = wait_for_cancel(&mut self.cancel) => {
                    return Ok(TurnOutcome {
                        text: last_text,
                        usage: last_usage,
                        stop_reason: StopReason::Other("interrupted".into()),
                        model: self.options.model.clone(),
                        reasoning_effort: self.options.reasoning_effort.clone(),
                        elapsed_ms: generation_ms
                            .saturating_add(generation_started.elapsed().as_millis() as u64),
                    });
                }
                _ = sleep_until_deadline(deadline) => {
                    timed_out_stream = true;
                    None
                }
                stream = self.provider.stream(request) => Some(stream?),
            };
            let Some(mut stream) = stream else {
                let _ = timed_out_stream;
                let reason = if self.ctx.budget.exhausted() {
                    "shared_budget_exhausted".into()
                } else {
                    timeout_label.clone()
                };
                return Ok(TurnOutcome {
                    text: last_text,
                    usage: last_usage,
                    stop_reason: StopReason::Other(reason),
                    model: self.options.model.clone(),
                    reasoning_effort: self.options.reasoning_effort.clone(),
                    elapsed_ms: generation_ms
                        .saturating_add(generation_started.elapsed().as_millis() as u64),
                });
            };

            let mut text = String::new();
            // Completed thinking/redacted blocks in stream order, tagged
            // with how many tool calls had started when they completed, so
            // assembly can restore the original interleaving. (Concatenating
            // all deltas/signatures into single strings corrupts signatures
            // when a response has multiple thinking blocks.)
            let mut thinking_blocks: Vec<(usize, ContentBlock)> = Vec::new();
            let mut replay = None;
            let mut pending: Vec<PendingCall> = Vec::new();
            let mut by_id: HashMap<String, usize> = HashMap::new();
            let mut usage = Usage::default();
            let mut stop_reason = StopReason::EndTurn;
            let mut interrupted = false;
            let mut stream_timed_out = false;

            loop {
                if self.cancel_requested() {
                    interrupted = true;
                    break;
                }
                let mut cancelled = false;
                let mut timed_out = false;
                let event = tokio::select! {
                    _ = wait_for_cancel(&mut self.cancel) => {
                        cancelled = true;
                        None
                    }
                    _ = sleep_until_deadline(deadline) => {
                        timed_out = true;
                        None
                    }
                    event = stream.next() => event,
                    Some(progress) = progress_rx.recv() => {
                        forward_progress(progress, on_event);
                        continue;
                    }
                };
                if cancelled {
                    interrupted = true;
                    break;
                }
                if timed_out {
                    stream_timed_out = true;
                    break;
                }
                let Some(event) = event else {
                    break;
                };
                match event? {
                    StreamEvent::TextDelta { text: delta } => {
                        text.push_str(&delta);
                        on_event(AgentEvent::TextDelta(delta));
                    }
                    StreamEvent::ThinkingDelta { text: delta } => {
                        on_event(AgentEvent::ThinkingDelta(delta));
                    }
                    StreamEvent::ThinkingSignature { .. } => {
                        // Pairing now arrives via ThinkingBlockComplete.
                    }
                    StreamEvent::ThinkingBlockComplete {
                        text: block_text,
                        signature,
                    } => {
                        if !block_text.is_empty() || !signature.is_empty() {
                            if block_text.trim().is_empty() && !signature.is_empty() {
                                on_event(AgentEvent::ThinkingRedacted);
                            }
                            let block = if signature.is_empty() {
                                ContentBlock::Thinking(block_text)
                            } else {
                                ContentBlock::ThinkingSigned {
                                    text: block_text,
                                    signature,
                                }
                            };
                            thinking_blocks.push((pending.len(), block));
                        }
                    }
                    StreamEvent::RedactedThinking { data } => {
                        on_event(AgentEvent::ThinkingRedacted);
                        thinking_blocks
                            .push((pending.len(), ContentBlock::RedactedThinking { data }));
                    }
                    StreamEvent::GeminiReplay { model, parts } => {
                        replay = Some(ContentBlock::GeminiReplay { model, parts });
                    }
                    StreamEvent::ToolCallStart { id, name } => {
                        by_id.insert(id.clone(), pending.len());
                        pending.push(PendingCall {
                            id,
                            name,
                            arguments: String::new(),
                        });
                    }
                    StreamEvent::ToolCallDelta {
                        id,
                        arguments_delta,
                    } => {
                        if let Some(index) = by_id.get(&id) {
                            pending[*index].arguments.push_str(&arguments_delta);
                        }
                    }
                    StreamEvent::Done {
                        stop_reason: reason,
                        usage: reported,
                    } => {
                        stop_reason = reason;
                        self.ctx
                            .budget
                            .charge(reported.input_tokens.saturating_add(reported.output_tokens));
                        usage = reported;
                    }
                }
            }

            generation_ms =
                generation_ms.saturating_add(generation_started.elapsed().as_millis() as u64);

            if interrupted {
                // Keep completed thinking blocks and streamed text, but never
                // keep a half-streamed tool call (or a half-streamed thinking
                // block, which has no complete signature to round-trip).
                let mut blocks = Vec::new();
                for (_, block) in thinking_blocks {
                    blocks.push(block);
                }
                if !text.is_empty() {
                    blocks.push(ContentBlock::Text(text.clone()));
                }
                if !blocks.is_empty() {
                    let spec = crate::orchestrator::ModelSpec::new(self.options.model.clone())
                        .with_effort(self.options.reasoning_effort.clone());
                    self.session
                        .append_with_model(Message::assistant(blocks), Some(spec))?;
                }
                // Report cumulative usage across all rounds of this turn:
                // `usage` only holds the interrupted round (already added
                // to `last_usage` on the non-interrupted path below).
                let mut total_usage = last_usage.clone();
                total_usage.input_tokens =
                    total_usage.input_tokens.saturating_add(usage.input_tokens);
                total_usage.output_tokens = total_usage
                    .output_tokens
                    .saturating_add(usage.output_tokens);
                total_usage.cache_read_tokens = total_usage
                    .cache_read_tokens
                    .saturating_add(usage.cache_read_tokens);
                total_usage.cache_write_tokens = total_usage
                    .cache_write_tokens
                    .saturating_add(usage.cache_write_tokens);
                total_usage.reasoning_tokens = total_usage
                    .reasoning_tokens
                    .saturating_add(usage.reasoning_tokens);
                return Ok(TurnOutcome {
                    text,
                    usage: total_usage,
                    stop_reason: StopReason::Other("interrupted".into()),
                    model: self.options.model.clone(),
                    reasoning_effort: self.options.reasoning_effort.clone(),
                    elapsed_ms: generation_ms,
                });
            }
            if stream_timed_out {
                if !text.is_empty() {
                    let turn_spec = crate::orchestrator::ModelSpec::new(self.options.model.clone())
                        .with_effort(self.options.reasoning_effort.clone());
                    let _ = self.session.append_with_model(
                        Message::assistant(vec![ContentBlock::Text(text.clone())]),
                        Some(turn_spec),
                    );
                }
                let reason = if self.ctx.budget.exhausted() {
                    "shared_budget_exhausted".into()
                } else {
                    timeout_label.clone()
                };
                return Ok(TurnOutcome {
                    text: if text.is_empty() { last_text } else { text },
                    usage: last_usage,
                    stop_reason: StopReason::Other(reason),
                    model: self.options.model.clone(),
                    reasoning_effort: self.options.reasoning_effort.clone(),
                    elapsed_ms: generation_ms,
                });
            }

            // Assemble in stream order: completed thinking/redacted blocks
            // tagged with the tool-call count at their completion slot
            // before that call; text (accumulated as one string) stays
            // after the leading thinking blocks, matching the historical
            // [thinking, text, calls...] shape for single-block responses.
            let mut blocks = Vec::new();
            let mut completed = thinking_blocks.into_iter().peekable();
            let pending_len = pending.len();
            if pending_len == 0 {
                while matches!(completed.peek(), Some((pos, _)) if *pos == 0) {
                    blocks.push(completed.next().expect("peeked").1);
                }
                if !text.is_empty() {
                    blocks.push(ContentBlock::Text(text.clone()));
                }
            }

            let mut calls = Vec::new();
            for (call_index, call) in pending.into_iter().enumerate() {
                while matches!(completed.peek(), Some((pos, _)) if *pos == call_index) {
                    blocks.push(completed.next().expect("peeked").1);
                }
                if call_index == 0 && !text.is_empty() {
                    blocks.push(ContentBlock::Text(text.clone()));
                }
                let (arguments, parse_error) = if call.arguments.trim().is_empty() {
                    (serde_json::json!({}), None)
                } else {
                    match serde_json::from_str(&call.arguments) {
                        Ok(value) => (value, None),
                        Err(error) => (
                            serde_json::json!({}),
                            Some(format!("invalid tool arguments: {error}")),
                        ),
                    }
                };
                blocks.push(ContentBlock::ToolCall(ToolCall {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    arguments: arguments.clone(),
                }));
                calls.push(Call {
                    id: call.id,
                    name: call.name,
                    arguments,
                    parse_error,
                });
            }
            // Thinking blocks that completed after the last tool call.
            for (_, block) in completed {
                blocks.push(block);
            }
            blocks.extend(replay);
            let turn_spec = crate::orchestrator::ModelSpec::new(self.options.model.clone())
                .with_effort(self.options.reasoning_effort.clone());
            self.session
                .append_with_model(Message::assistant(blocks), Some(turn_spec))?;
            if !last_text.is_empty() && !text.is_empty() {
                last_text.push('\n');
            }
            last_text.push_str(&text);
            last_usage.input_tokens += usage.input_tokens;
            last_usage.output_tokens += usage.output_tokens;
            last_usage.cache_read_tokens += usage.cache_read_tokens;
            last_usage.cache_write_tokens += usage.cache_write_tokens;
            last_usage.reasoning_tokens += usage.reasoning_tokens;

            if calls.is_empty() {
                if text.trim().is_empty() {
                    empty_continuations += 1;
                    if self.options.max_empty_continuations > 0
                        && empty_continuations >= self.options.max_empty_continuations
                    {
                        return Ok(TurnOutcome {
                            text,
                            usage: last_usage.clone(),
                            stop_reason: StopReason::Other("empty_continuation".into()),
                            model: self.options.model.clone(),
                            reasoning_effort: self.options.reasoning_effort.clone(),
                            elapsed_ms: generation_ms,
                        });
                    }
                }
                return Ok(TurnOutcome {
                    text,
                    // `last_usage` already includes this round (added
                    // above); reporting only `usage` would under-report
                    // every multi-round turn.
                    usage: last_usage.clone(),
                    stop_reason,
                    model: self.options.model.clone(),
                    reasoning_effort: self.options.reasoning_effort.clone(),
                    elapsed_ms: generation_ms,
                });
            }
            empty_continuations = 0;

            on_event(AgentEvent::RoundUsage {
                usage: last_usage.clone(),
                elapsed_ms: generation_ms,
            });
            let round_sig: Vec<(String, String)> = calls
                .iter()
                .map(|c| (c.name.clone(), canonical_json(&c.arguments)))
                .collect();

            // All tool results of this round go into a single message:
            // Anthropic rejects consecutive `user` messages, so parallel
            // tool calls must not produce one message per result.
            // Contiguous batches of eligible read-only tools execute
            // concurrently via `join_all`; mutating / Bash / control tools run
            // sequentially. Results always stay in original call order.
            if self.ctx.budget.exhausted() || !self.ctx.budget.reserve_calls(calls.len() as u64) {
                let results = calls
                    .iter()
                    .map(|call| {
                        ContentBlock::ToolResult(WireToolResult {
                            tool_call_id: call.id.clone(),
                            content: "Shared budget exceeded; batch skipped".into(),
                            is_error: true,
                        })
                    })
                    .collect();
                self.session.append(Message::new(Role::Tool, results))?;
                return Ok(TurnOutcome {
                    text: last_text,
                    usage: last_usage,
                    stop_reason: StopReason::Other("shared_budget_exhausted".into()),
                    model: self.options.model.clone(),
                    reasoning_effort: self.options.reasoning_effort.clone(),
                    elapsed_ms: generation_ms,
                });
            }
            let mut result_blocks = Vec::new();
            let mut tool_interrupted = false;
            let mut tool_timed_out = false;
            let mut idx = 0usize;
            while idx < calls.len() {
                if !tool_interrupted && self.cancel_requested() {
                    tool_interrupted = true;
                }
                if !tool_timed_out && deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
                    tool_timed_out = true;
                }
                if tool_interrupted {
                    result_blocks.push(ContentBlock::ToolResult(WireToolResult {
                        tool_call_id: calls[idx].id.clone(),
                        content: "interrupted by user".into(),
                        is_error: true,
                    }));
                    idx += 1;
                    continue;
                }
                if tool_timed_out {
                    result_blocks.push(ContentBlock::ToolResult(WireToolResult {
                        tool_call_id: calls[idx].id.clone(),
                        content: "timed out".into(),
                        is_error: true,
                    }));
                    idx += 1;
                    continue;
                }

                // Parallel batch for contiguous eligible read-only calls.
                // Apply runtime limits to dispatch without changing cached tool schemas.
                let eligible = |call: &Call| {
                    is_parallel_eligible(call, |n| self.tool_allowed(n))
                        && !self
                            .route
                            .as_ref()
                            .is_some_and(|r| r.blocks_new_worker(&call.name, &call.arguments))
                };
                let batch_end = if eligible(&calls[idx]) {
                    let mut end = idx + 1;
                    while end < calls.len() && eligible(&calls[end]) {
                        end += 1;
                    }
                    end
                } else {
                    idx + 1
                };

                if batch_end - idx >= 2 {
                    let batch = &calls[idx..batch_end];
                    for call in batch {
                        on_event(AgentEvent::ToolCallStarted {
                            id: call.id.clone(),
                            name: call.name.clone(),
                            arguments: call.arguments.clone(),
                        });
                    }
                    let futures: Vec<_> = batch
                        .iter()
                        .map(|call| {
                            let call_ctx = self.ctx.clone().with_active_tool_id(call.id.clone());
                            let name = call.name.clone();
                            let args = call.arguments.clone();
                            let tools = &self.tools;
                            async move { tools.execute(&call_ctx, &name, args).await }
                        })
                        .collect();
                    let exec = futures_util::future::join_all(futures);
                    tokio::pin!(exec);
                    let results = loop {
                        tokio::select! {
                            _ = wait_for_cancel(&mut self.cancel) => {
                                tool_interrupted = true;
                                break vec![LocalToolResult::error("interrupted by user"); batch.len()];
                            }
                            _ = sleep_until_deadline(deadline) => {
                                tool_timed_out = true;
                                break vec![LocalToolResult::error("timed out"); batch.len()];
                            }
                            results = &mut exec => break results,
                            Some(progress) = progress_rx.recv() => {
                                forward_progress(progress, on_event);
                            }
                        }
                    };
                    while let Ok(progress) = progress_rx.try_recv() {
                        forward_progress(progress, on_event);
                    }
                    for (call, result) in batch.iter().zip(results) {
                        on_event(AgentEvent::ToolCallFinished {
                            id: call.id.clone(),
                            name: call.name.clone(),
                            arguments: call.arguments.clone(),
                            result: result.clone(),
                        });
                        let stored = self
                            .artifacts
                            .externalize(&result.content)
                            .unwrap_or_else(|_| result.content.clone());
                        result_blocks.push(ContentBlock::ToolResult(WireToolResult {
                            tool_call_id: call.id.clone(),
                            content: stored,
                            is_error: result.is_error,
                        }));
                    }
                    idx = batch_end;
                    continue;
                }

                let call = &calls[idx];
                let result = match &call.parse_error {
                    Some(error) => LocalToolResult::error(error.clone()),
                    None => {
                        on_event(AgentEvent::ToolCallStarted {
                            id: call.id.clone(),
                            name: call.name.clone(),
                            arguments: call.arguments.clone(),
                        });
                        if self
                            .route
                            .as_ref()
                            .is_some_and(|r| r.blocks_new_worker(&call.name, &call.arguments))
                        {
                            LocalToolResult::error(
                                "Routing switched to lead review. Collect existing work without spawning more workers.",
                            )
                        } else if !self.tool_allowed(&call.name) {
                            LocalToolResult::error(format!(
                                "tool `{}` is disabled in the current mode",
                                call.name
                            ))
                        } else if call.name == "ToolSearch" {
                            self.discover_tools(&call.arguments)
                        } else if call.name == "memory" {
                            self.memory.as_mut().map_or_else(
                                || LocalToolResult::error("project memory is disabled"),
                                |m| m.execute(&call.arguments, memory_writable),
                            )
                        } else if call.name == "context" {
                            self.handle_context_tool(&call.arguments)
                        } else {
                            let call_ctx = self.ctx.clone().with_active_tool_id(call.id.clone());
                            let exec =
                                self.tools
                                    .execute(&call_ctx, &call.name, call.arguments.clone());
                            tokio::pin!(exec);
                            let result = loop {
                                tokio::select! {
                                    _ = wait_for_cancel(&mut self.cancel) => {
                                        tool_interrupted = true;
                                        break LocalToolResult::error("interrupted by user");
                                    }
                                    _ = sleep_until_deadline(deadline) => {
                                        tool_timed_out = true;
                                        break LocalToolResult::error("timed out");
                                    }
                                    result = &mut exec => break result,
                                    Some(progress) = progress_rx.recv() => {
                                        forward_progress(progress, on_event);
                                    }
                                }
                            };
                            // Progress sent just before the tool returned may
                            // still be queued; drain it so no child event is lost.
                            while let Ok(progress) = progress_rx.try_recv() {
                                forward_progress(progress, on_event);
                            }
                            result
                        }
                    }
                };
                if memory_writable
                    && self.tool_allowed("memory")
                    && let Some(memory) = &mut self.memory
                {
                    memory.observe(&call.name, &call.arguments, &result);
                }
                on_event(AgentEvent::ToolCallFinished {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    arguments: call.arguments.clone(),
                    result: result.clone(),
                });
                if !tool_interrupted
                    && !tool_timed_out
                    && call.parse_error.is_none()
                    && matches!(call.name.as_str(), "Bash" | "Swarm")
                    && self.tool_allowed("Write")
                    && self.tool_allowed("Swarm")
                    && self.tools.catalog().any(|(spec, _)| spec.name == "Swarm")
                    && let Some(route) = &mut self.route
                    && route.observe(
                        &call.name,
                        &call.arguments,
                        &result,
                        self.ctx.budget.available_workers(),
                    )
                {
                    on_event(AgentEvent::Routing(
                        route.event("Execute", &self.options.model),
                    ));
                }
                let stored = self
                    .artifacts
                    .externalize(&result.content)
                    .unwrap_or_else(|_| result.content.clone());
                result_blocks.push(ContentBlock::ToolResult(WireToolResult {
                    tool_call_id: call.id.clone(),
                    content: stored,
                    is_error: result.is_error,
                }));
                idx += 1;
            }
            let all_errors = !result_blocks.is_empty()
                && result_blocks
                    .iter()
                    .all(|b| matches!(b, ContentBlock::ToolResult(r) if r.is_error));
            let result_hash = {
                use std::hash::{Hash, Hasher};
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                for block in &result_blocks {
                    if let ContentBlock::ToolResult(r) = block {
                        r.is_error.hash(&mut hasher);
                        r.content.hash(&mut hasher);
                    }
                }
                hasher.finish()
            };
            self.session
                .append(Message::new(Role::Tool, result_blocks))?;
            if tool_interrupted {
                return Ok(TurnOutcome {
                    text: last_text,
                    usage: last_usage,
                    stop_reason: StopReason::Other("interrupted".into()),
                    model: self.options.model.clone(),
                    reasoning_effort: self.options.reasoning_effort.clone(),
                    elapsed_ms: generation_ms,
                });
            }
            if tool_timed_out {
                let reason = if self.ctx.budget.exhausted() {
                    "shared_budget_exhausted".into()
                } else {
                    timeout_label
                };
                return Ok(TurnOutcome {
                    text: last_text,
                    usage: last_usage,
                    stop_reason: StopReason::Other(reason),
                    model: self.options.model.clone(),
                    reasoning_effort: self.options.reasoning_effort.clone(),
                    elapsed_ms: generation_ms,
                });
            }
            if last_round_sig.as_ref() == Some(&round_sig) {
                repeated_rounds += 1;
            } else {
                last_round_sig = Some(round_sig.clone());
                repeated_rounds = 1;
            }
            if self.options.max_repeated_tool_calls > 0
                && repeated_rounds >= self.options.max_repeated_tool_calls
            {
                let first_name = round_sig
                    .first()
                    .map(|(name, _)| name.as_str())
                    .unwrap_or("tool");
                return Ok(TurnOutcome {
                    text: last_text,
                    usage: last_usage,
                    stop_reason: StopReason::Other(format!(
                        "doom_loop: repeated `{first_name}` {repeated_rounds} times"
                    )),
                    model: self.options.model.clone(),
                    reasoning_effort: self.options.reasoning_effort.clone(),
                    elapsed_ms: generation_ms,
                });
            }
            if stagnation_ring.len() == 6 {
                stagnation_ring.pop_front();
            }
            stagnation_ring.push_back((round_sig.clone(), result_hash));
            let alternating_stagnant = stagnation_ring.len() == 6
                && stagnation_ring[0] == stagnation_ring[2]
                && stagnation_ring[2] == stagnation_ring[4]
                && stagnation_ring[1] == stagnation_ring[3]
                && stagnation_ring[3] == stagnation_ring[5]
                && stagnation_ring[0] != stagnation_ring[1];
            let consecutive_stagnant = self.options.max_stagnant_rounds > 0
                && stagnation_ring.len() >= self.options.max_stagnant_rounds
                && stagnation_ring
                    .iter()
                    .rev()
                    .take(self.options.max_stagnant_rounds)
                    .all(|entry| entry == &(round_sig.clone(), result_hash));
            if self.options.max_stagnant_rounds > 0
                && (alternating_stagnant || consecutive_stagnant)
            {
                return Ok(TurnOutcome {
                    text: last_text,
                    usage: last_usage,
                    stop_reason: StopReason::Other("stagnation".into()),
                    model: self.options.model.clone(),
                    reasoning_effort: self.options.reasoning_effort.clone(),
                    elapsed_ms: generation_ms,
                });
            }
            if all_errors {
                consecutive_error_rounds += 1;
            } else {
                consecutive_error_rounds = 0;
            }
            if self.options.max_consecutive_error_rounds > 0
                && consecutive_error_rounds >= self.options.max_consecutive_error_rounds
            {
                return Ok(TurnOutcome {
                    text: last_text,
                    usage: last_usage,
                    stop_reason: StopReason::Other(format!(
                        "consecutive_tool_errors:{consecutive_error_rounds}"
                    )),
                    model: self.options.model.clone(),
                    reasoning_effort: self.options.reasoning_effort.clone(),
                    elapsed_ms: generation_ms,
                });
            }
        }
    }
}

fn canonical_json(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Object(map) => {
            let mut sorted = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k.as_str(), canonical_json(v));
            }
            let inner: Vec<String> = sorted
                .into_iter()
                .map(|(k, v)| format!("{}:{v}", serde_json::to_string(k).unwrap_or_default()))
                .collect();
            format!("{{{}}}", inner.join(","))
        }
        serde_json::Value::Array(arr) => {
            let inner: Vec<String> = arr.iter().map(canonical_json).collect();
            format!("[{}]", inner.join(","))
        }
        other => other.to_string(),
    }
}

async fn sleep_until_deadline(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

/// Resolves when the interrupt signal advances; never resolves without one.
async fn wait_for_cancel(cancel: &mut Option<watch::Receiver<u64>>) {
    let Some(rx) = cancel else {
        return std::future::pending().await;
    };
    match rx.changed().await {
        Ok(()) => {}
        // Sender dropped: no further interrupts can arrive.
        Err(_) => std::future::pending().await,
    }
}

/// Whether `name` is a pure read/exploration tool safe to run concurrently
/// alongside other read-only tools in the same model turn.
fn is_parallel_read_only_tool(name: &str) -> bool {
    matches!(
        name,
        "Read" | "Symbols" | "Grep" | "Glob" | "web_search" | "web_fetch" | "Subagent"
    )
}

fn is_parallel_eligible(call: &Call, allowed: impl Fn(&str) -> bool) -> bool {
    call.parse_error.is_none() && allowed(&call.name) && is_parallel_read_only_tool(&call.name)
}

/// Convert one nested tool progress event into a UI-facing event (`ToolOutput`
/// for streaming stdout/stderr chunks, or `Subagent` for child turns).
fn forward_progress(
    progress: myriad_tools::context::ToolProgress,
    on_event: &mut impl FnMut(AgentEvent),
) {
    if progress.tool != "Subagent"
        && progress
            .event
            .get("type")
            .and_then(serde_json::Value::as_str)
            == Some("tool_output")
        && let Some(chunk) = progress
            .event
            .get("chunk")
            .and_then(serde_json::Value::as_str)
    {
        on_event(AgentEvent::ToolOutput {
            id: progress.source,
            chunk: chunk.to_string(),
        });
        return;
    }
    match serde_json::from_value::<crate::stream::TurnEvent>(progress.event.clone()) {
        Ok(event) => on_event(AgentEvent::Subagent {
            id: progress.source,
            role: progress.label,
            event: Box::new(event),
        }),
        Err(error) => eprintln!(
            "warning: dropping malformed progress event from {} ({}): {error}",
            progress.source, progress.label
        ),
    }
}

struct PendingCall {
    id: String,
    name: String,
    arguments: String,
}

struct Call {
    id: String,
    name: String,
    arguments: serde_json::Value,
    parse_error: Option<String>,
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::time::Duration;

    use async_trait::async_trait;
    use myriad_tools::registry::Tool;
    use myriad_wire::{EventStream, Result as WireResult};
    use serde_json::Value;
    use tokio::sync::Notify;

    use super::*;
    use crate::session::SessionStore;

    /// Provider that replays scripted event sequences and records requests.
    struct ScriptedProvider {
        scripts: Mutex<VecDeque<Vec<StreamEvent>>>,
        requests: Arc<Mutex<Vec<ChatRequest>>>,
    }

    #[async_trait]
    impl Provider for ScriptedProvider {
        fn name(&self) -> &str {
            "scripted"
        }

        async fn stream(&self, request: ChatRequest) -> WireResult<EventStream> {
            self.requests.lock().unwrap().push(request);
            let events = self.scripts.lock().unwrap().pop_front().unwrap_or_default();
            let stream = futures_util::stream::iter(events.into_iter().map(Ok));
            Ok(Box::pin(stream))
        }
    }

    fn agent_with(scripts: Vec<Vec<StreamEvent>>, dir: &std::path::Path) -> Agent {
        agent_with_requests(scripts, dir).0
    }

    fn agent_with_requests(
        scripts: Vec<Vec<StreamEvent>>,
        dir: &std::path::Path,
    ) -> (Agent, Arc<Mutex<Vec<ChatRequest>>>) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let provider = Arc::new(ScriptedProvider {
            scripts: Mutex::new(scripts.into()),
            requests: Arc::clone(&requests),
        });
        (
            Agent::new(
                provider,
                ToolRegistry::core(),
                ToolContext::new(dir),
                AgentOptions::new("test-model"),
            ),
            requests,
        )
    }

    #[tokio::test]
    async fn project_memory_is_scoped_and_only_the_index_enters_the_prompt() {
        use crate::config::MemoryConfig;
        use crate::memory_runtime::MemoryRuntime;
        let home = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut meta = crate::session::SessionMeta::default();
        let config = MemoryConfig {
            enabled: true,
            learn: false,
            extraction: false,
        };
        assert!(MemoryRuntime::bind(home.path(), &meta, config).is_none());
        meta.workspace = Some(dir.path().display().to_string());
        assert!(
            MemoryRuntime::bind(
                home.path(),
                &meta,
                MemoryConfig {
                    enabled: false,
                    ..Default::default()
                },
            )
            .is_none()
        );
        let default_mem = MemoryRuntime::bind(home.path(), &meta, Default::default()).unwrap();
        assert!(default_mem.learning());
        let bind = || MemoryRuntime::bind(home.path(), &meta, config);
        let write = serde_json::json!({"action":"write", "name":"language", "kind":"user", "description":"preferred locale", "body":"private fact body"});
        let mut memory = bind().unwrap();
        assert!(memory.execute(&write, false).is_error);
        assert!(!memory.execute(&write, true).is_error);
        let (mut agent, requests) = agent_with_requests(vec![vec![]], dir.path());
        agent.memory = bind();
        agent.set_allowlist(Some(vec!["memory".into()]));
        agent.run_turn("review", |_| {}).await.unwrap();
        let requests = requests.lock().unwrap();
        let request = &requests[0];
        let system = request.system.as_deref().unwrap();
        assert!(system.contains("preferred locale"));
        assert!(!system.contains("private fact body"));
        assert_eq!(
            request.tools[0].input_schema["properties"]["action"]["enum"],
            serde_json::json!(["index", "read"])
        );
        let mut reopened = bind().unwrap();
        let read = serde_json::json!({"action":"read", "name":"language"});
        assert!(
            reopened
                .execute(&read, false)
                .content
                .contains("private fact body")
        );
        assert!(
            !reopened
                .execute(
                    &serde_json::json!({"action":"forget","name":"language"}),
                    true
                )
                .is_error
        );
        assert!(bind().unwrap().execute(&read, false).is_error);
        meta.parent = Some("other".into());
        assert!(MemoryRuntime::bind(home.path(), &meta, config).is_none());
    }

    #[tokio::test]
    async fn optional_extraction_uses_the_turn_model_without_overwriting_user_facts() {
        let dir = tempfile::tempdir().unwrap();
        let meta = crate::session::SessionMeta {
            workspace: Some("/project".into()),
            ..Default::default()
        };
        let config = crate::config::MemoryConfig {
            enabled: true,
            learn: true,
            extraction: true,
        };
        let fact = serde_json::json!({"name":"language","kind":"user","description":"language","body":"中文"});
        let (mut agent, requests) = agent_with_requests(
            vec![
                vec![StreamEvent::TextDelta {
                    text: "好的".into(),
                }],
                vec![
                    StreamEvent::TextDelta {
                        text: fact.to_string(),
                    },
                    StreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                        usage: Usage::default(),
                    },
                ],
            ],
            dir.path(),
        );
        agent.memory = crate::memory_runtime::MemoryRuntime::bind(dir.path(), &meta, config);
        agent.set_reasoning_effort(Some("high".into()));
        agent.run_turn("请一直用中文回复", |_| {}).await.unwrap();
        let store = crate::memory::ProjectMemory::new(dir.path(), std::path::Path::new("/project"));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while store.read("language").is_err() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        store
            .insert_if_absent("language", "user", "other", "English")
            .unwrap();
        assert!(store.read("language").unwrap().contains("中文"));
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].model, "test-model");
        assert_eq!(requests[1].reasoning_effort.as_deref(), Some("high"));
        assert!(requests[1].tools.is_empty());
    }

    #[test]
    fn with_session_syncs_the_context_session_id() {
        let dir = tempfile::tempdir().unwrap();
        let agent = agent_with(Vec::new(), dir.path());
        let store = SessionStore::new(dir.path().join("sessions"));
        let session = store.new_session().unwrap();
        let id = session.id().to_string();
        let agent = agent.with_session(session);
        assert_eq!(agent.ctx.session_id(), Some(id.as_str()));
    }

    #[test]
    fn discovery_appends_schemas_and_respects_mode_changes() {
        struct Extension;
        #[async_trait]
        impl Tool for Extension {
            fn deferred(&self) -> bool {
                true
            }
            fn spec(&self) -> myriad_tools::ToolSpec {
                myriad_tools::ToolSpec {
                    name: "project__build".into(),
                    description: "Compile".into(),
                    input_schema: serde_json::json!({}),
                }
            }
            async fn run(&self, _: &ToolContext, _: Value) -> LocalToolResult {
                unreachable!()
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let mut agent = agent_with(vec![], dir.path());
        agent.tools_mut().push(Box::new(Extension));
        let initial = agent.request_tools(true);
        assert!(initial.iter().any(|s| s.name == "ToolSearch"));
        assert!(!initial.iter().any(|s| s.name == "project__build"));
        agent.discover_tools(&serde_json::json!({"query":"compile"}));
        let loaded = agent.request_tools(true);
        assert_eq!(&loaded[..initial.len()], initial.as_slice());
        assert_eq!(loaded.last().unwrap().name, "project__build");
        agent.set_allowlist(Some(vec!["Read".into()]));
        assert_eq!(agent.request_tools(false).len(), 1);
    }

    struct SlowTool {
        started: Arc<Notify>,
    }

    #[async_trait]
    impl Tool for SlowTool {
        fn spec(&self) -> myriad_tools::registry::ToolSpec {
            myriad_tools::registry::ToolSpec {
                name: "Slow".into(),
                description: "block until cancelled".into(),
                input_schema: serde_json::json!({ "type": "object" }),
            }
        }

        async fn run(&self, _ctx: &ToolContext, _input: Value) -> LocalToolResult {
            self.started.notify_one();
            tokio::time::sleep(Duration::from_secs(60)).await;
            LocalToolResult::ok("finished")
        }
    }

    #[tokio::test]
    async fn interrupting_a_running_tool_synthesizes_results_and_finalizes_the_turn() {
        let dir = tempfile::tempdir().unwrap();
        let started = Arc::new(Notify::new());
        let mut tools = ToolRegistry::default();
        tools.push(Box::new(SlowTool {
            started: Arc::clone(&started),
        }));
        let provider = Arc::new(ScriptedProvider {
            scripts: Mutex::new(
                vec![vec![
                    StreamEvent::ToolCallStart {
                        id: "slow-1".into(),
                        name: "Slow".into(),
                    },
                    StreamEvent::Done {
                        stop_reason: StopReason::ToolUse,
                        usage: Usage::default(),
                    },
                ]]
                .into(),
            ),
            requests: Arc::new(Mutex::new(Vec::new())),
        });
        let mut agent = Agent::new(
            provider,
            tools,
            ToolContext::new(dir.path()),
            AgentOptions::new("test-model"),
        );
        let (cancel_tx, cancel_rx) = watch::channel(0u64);
        agent.set_cancel(Some(cancel_rx));

        let outcome = {
            let turn = agent.run_turn("go", |_| {});
            tokio::pin!(turn);
            tokio::select! {
                _ = started.notified() => {
                    cancel_tx.send(1).unwrap();
                    turn.await
                }
                outcome = &mut turn => outcome,
            }
            .unwrap()
        };

        assert!(
            matches!(&outcome.stop_reason, StopReason::Other(reason) if reason == "interrupted"),
            "{outcome:?}"
        );
        let history = agent.history();
        assert_eq!(history.len(), 3, "user, assistant tool_call, tool_result");
        match &history[2].content[0] {
            ContentBlock::ToolResult(result) => {
                assert!(result.is_error);
                assert_eq!(result.content, "interrupted by user");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn executes_tool_calls_and_finishes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        let mut agent = agent_with(
            vec![
                vec![
                    StreamEvent::ToolCallStart {
                        id: "call_1".into(),
                        name: "Read".into(),
                    },
                    StreamEvent::ToolCallDelta {
                        id: "call_1".into(),
                        arguments_delta: "{\"path\":\"a.txt\"}".into(),
                    },
                    StreamEvent::Done {
                        stop_reason: StopReason::ToolUse,
                        usage: Usage::default(),
                    },
                ],
                vec![
                    StreamEvent::TextDelta {
                        text: "The file says hello.".into(),
                    },
                    StreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                        usage: Usage {
                            input_tokens: 5,
                            output_tokens: 4,
                            ..Usage::default()
                        },
                    },
                ],
            ],
            dir.path(),
        );

        let mut tool_finished = false;
        let mut usage_events = 0;
        let outcome = agent
            .run_turn("read a.txt", |event| {
                if matches!(event, AgentEvent::RoundUsage { .. }) {
                    usage_events += 1;
                }
                if let AgentEvent::ToolCallFinished { result, .. } = event {
                    tool_finished = !result.is_error;
                }
            })
            .await
            .unwrap();

        assert!(tool_finished);
        assert_eq!(usage_events, 1);
        assert_eq!(outcome.text, "The file says hello.");
        assert_eq!(outcome.usage.total(), 9);
        assert_eq!(outcome.model, "test-model");
        // user, assistant(tool call), tool result, assistant(text)
        assert_eq!(agent.history().len(), 4);
    }

    #[tokio::test]
    async fn default_budget_allows_more_than_sixteen_tool_rounds() {
        let dir = tempfile::tempdir().unwrap();
        let mut scripts: Vec<_> = (0..17)
            .map(|round| {
                let id = format!("call_{round}");
                vec![
                    StreamEvent::ToolCallStart {
                        id: id.clone(),
                        name: "context".into(),
                    },
                    StreamEvent::ToolCallDelta {
                        id,
                        arguments_delta: format!(r#"{{"action":"search","query":"goal-{round}"}}"#),
                    },
                    StreamEvent::Done {
                        stop_reason: StopReason::ToolUse,
                        usage: Usage {
                            output_tokens: 2,
                            ..Usage::default()
                        },
                    },
                ]
            })
            .collect();
        scripts.push(vec![
            StreamEvent::TextDelta {
                text: "finished".into(),
            },
            StreamEvent::Done {
                stop_reason: StopReason::EndTurn,
                usage: Usage::default(),
            },
        ]);
        let mut agent = agent_with(scripts, dir.path());
        let mut rounds = Vec::new();
        let out = agent
            .run_turn("goal", |event| {
                if let AgentEvent::RoundUsage { usage, .. } = event {
                    rounds.push(usage.output_tokens);
                }
            })
            .await
            .unwrap();
        assert_eq!(out.text, "finished");
        assert_eq!(out.stop_reason, StopReason::EndTurn);
        assert_eq!(rounds, (1..=17).map(|i| i * 2).collect::<Vec<u64>>());
        assert_eq!(out.usage.output_tokens, 34);
    }

    #[tokio::test]
    async fn round_budget_stops_gracefully_with_partial_output() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        let mut agent = agent_with(
            vec![vec![
                StreamEvent::TextDelta {
                    text: "working".into(),
                },
                StreamEvent::ToolCallStart {
                    id: "c1".into(),
                    name: "Read".into(),
                },
                StreamEvent::ToolCallDelta {
                    id: "c1".into(),
                    arguments_delta: "{\"path\":\"a.txt\"}".into(),
                },
                StreamEvent::Done {
                    stop_reason: StopReason::ToolUse,
                    usage: Usage::default(),
                },
            ]],
            dir.path(),
        );
        agent.options.max_tool_rounds = Some(1);

        let outcome = agent.run_turn("go", |_| {}).await.unwrap();

        assert_eq!(outcome.text, "working");
        assert_eq!(
            outcome.stop_reason,
            StopReason::Other("max_tool_rounds:1".into())
        );
        // The session stays consistent: no dangling tool call without a result.
        assert_eq!(agent.history().len(), 3);
    }

    #[tokio::test]
    async fn reports_invalid_tool_arguments_as_error_result() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = agent_with(
            vec![
                vec![
                    StreamEvent::ToolCallStart {
                        id: "call_1".into(),
                        name: "Read".into(),
                    },
                    StreamEvent::ToolCallDelta {
                        id: "call_1".into(),
                        arguments_delta: "{oops".into(),
                    },
                    StreamEvent::Done {
                        stop_reason: StopReason::ToolUse,
                        usage: Usage::default(),
                    },
                ],
                vec![StreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                    usage: Usage::default(),
                }],
            ],
            dir.path(),
        );
        let outcome = agent.run_turn("go", |_| {}).await.unwrap();
        assert_eq!(outcome.stop_reason, StopReason::EndTurn);
        let history = agent.history();
        let tool_message = history
            .iter()
            .find(|message| message.role == Role::Tool)
            .expect("tool result");
        match &tool_message.content[0] {
            ContentBlock::ToolResult(result) => assert!(result.is_error),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn revert_and_unrevert_restore_files_and_conversation() {
        check_revert(false).await;
    }

    #[tokio::test]
    async fn git_revert_and_unrevert_also_restore_ignored_tool_edits() {
        check_revert(true).await;
    }

    async fn check_revert(git: bool) {
        let dir = tempfile::tempdir().unwrap();
        if git {
            assert!(
                std::process::Command::new("git")
                    .args(["init", "-q"])
                    .arg(dir.path())
                    .status()
                    .unwrap()
                    .success()
            );
            std::fs::write(dir.path().join(".gitignore"), "note.txt\n").unwrap();
        }
        let target = dir.path().join("note.txt");
        std::fs::write(&target, "before").unwrap();

        let mut agent = agent_with(
            vec![
                vec![
                    StreamEvent::ToolCallStart {
                        id: "c1".into(),
                        name: "Write".into(),
                    },
                    StreamEvent::ToolCallDelta {
                        id: "c1".into(),
                        arguments_delta: serde_json::json!({
                            "path": "note.txt",
                            "content": "after"
                        })
                        .to_string(),
                    },
                    StreamEvent::Done {
                        stop_reason: StopReason::ToolUse,
                        usage: Usage::default(),
                    },
                ],
                vec![
                    StreamEvent::TextDelta {
                        text: "updated".into(),
                    },
                    StreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                        usage: Usage::default(),
                    },
                ],
            ],
            dir.path(),
        );

        agent.run_turn("update note", |_| {}).await.unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "after");
        assert_eq!(agent.history().len(), 4);

        let turn_id = agent.session().user_turns()[0].node_id.clone();
        let reverted = agent.revert_to_user_node(&turn_id).unwrap();
        assert_eq!(reverted.used_git_tree, git);
        assert_eq!(reverted.prefill_prompt, "update note");
        assert_eq!(reverted.restored_files, vec!["note.txt"]);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "before");
        assert!(agent.history().is_empty());
        assert!(agent.can_unrevert());

        let unrev = agent.unrevert().unwrap();
        assert_eq!(unrev.restored_files, vec!["note.txt"]);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "after");
        assert_eq!(agent.history().len(), 4);
        assert!(!agent.can_unrevert());
    }

    /// Completes one tool round, then streams partial text and hangs until the
    /// cancellation signal fires.
    struct InterruptingProvider {
        round: std::sync::atomic::AtomicUsize,
        cancel: watch::Sender<u64>,
    }

    #[async_trait]
    impl Provider for InterruptingProvider {
        fn name(&self) -> &str {
            "interrupting"
        }

        async fn stream(&self, _request: ChatRequest) -> WireResult<EventStream> {
            let round = self.round.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if round == 0 {
                let events = vec![
                    StreamEvent::ToolCallStart {
                        id: "c1".into(),
                        name: "Write".into(),
                    },
                    StreamEvent::ToolCallDelta {
                        id: "c1".into(),
                        arguments_delta: serde_json::json!({
                            "path": "note.txt",
                            "content": "after"
                        })
                        .to_string(),
                    },
                    StreamEvent::Done {
                        stop_reason: StopReason::ToolUse,
                        usage: Usage::default(),
                    },
                ];
                return Ok(Box::pin(futures_util::stream::iter(
                    events.into_iter().map(Ok),
                )));
            }
            let head: Vec<WireResult<StreamEvent>> = vec![Ok(StreamEvent::TextDelta {
                text: "partial".into(),
            })];
            let cancel = self.cancel.clone();
            let tail = futures_util::stream::poll_fn(move |_| {
                let next = cancel.borrow().wrapping_add(1);
                let _ = cancel.send(next);
                std::task::Poll::Pending
            });
            Ok(Box::pin(futures_util::stream::iter(head).chain(tail)))
        }
    }

    #[tokio::test]
    async fn interrupted_turn_is_revertable_and_unrevertable() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("note.txt");
        std::fs::write(&target, "before").unwrap();
        let (cancel_tx, cancel_rx) = watch::channel(0u64);
        let provider = Arc::new(InterruptingProvider {
            round: std::sync::atomic::AtomicUsize::new(0),
            cancel: cancel_tx,
        });
        let mut agent = Agent::new(
            provider,
            ToolRegistry::core(),
            ToolContext::new(dir.path()),
            AgentOptions::new("test-model"),
        );
        agent.set_cancel(Some(cancel_rx));

        let outcome = agent.run_turn("update note", |_| {}).await.unwrap();
        assert_eq!(outcome.stop_reason, StopReason::Other("interrupted".into()));
        assert_eq!(outcome.text, "partial");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "after");

        // The interrupted turn is still fully recorded: user node, completed
        // tool exchange, partial assistant reply, and a checkpoint.
        let history = agent.history();
        assert_eq!(history.len(), 4);
        assert_eq!(history[1].role, Role::Assistant);
        assert_eq!(history[2].role, Role::Tool);
        let turn_id = agent.session().user_turns()[0].node_id.clone();
        assert!(agent.session().checkpoint_for(&turn_id).is_some());

        let reverted = agent.revert_to_user_node(&turn_id).unwrap();
        assert_eq!(reverted.prefill_prompt, "update note");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "before");
        assert!(agent.history().is_empty());

        agent.unrevert().unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "after");
        assert_eq!(agent.history().len(), 4);
    }

    #[tokio::test]
    async fn persisted_fold_survives_resume_but_not_branch_rewind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let mut agent =
            agent_with(vec![vec![]], dir.path()).with_session(SessionTree::open(&path).unwrap());
        let root = agent.session_mut().append(Message::user("old")).unwrap();
        agent.session_mut().append(Message::user("recent")).unwrap();
        let history = agent.history();
        agent
            .compaction_mut()
            .fold(&history, 0, 0, "prior decision")
            .unwrap();
        agent.run_turn("more", |_| {}).await.unwrap();
        let expected = agent.compaction().project(&agent.history());
        let mut resumed =
            agent_with(vec![], dir.path()).with_session(SessionTree::open(&path).unwrap());
        assert_eq!(resumed.compaction().project(&resumed.history()), expected);
        assert_eq!(resumed.compaction().folds().len(), 1);
        resumed.fork_to(&root).unwrap();
        agent.replace_session(SessionTree::open(&path).unwrap());
        assert!(agent.compaction().folds().is_empty());
        assert_eq!(agent.history(), vec![Message::user("old")]);
    }

    #[tokio::test]
    async fn folded_history_is_what_the_provider_receives() {
        let dir = tempfile::tempdir().unwrap();
        let (mut agent, requests) = agent_with_requests(
            vec![vec![StreamEvent::Done {
                stop_reason: StopReason::EndTurn,
                usage: Usage::default(),
            }]],
            dir.path(),
        );
        for i in 0..6 {
            agent
                .session_mut()
                .append(Message::user(format!("message {i}")))
                .unwrap();
        }
        let history = agent.history();
        agent
            .compaction_mut()
            .fold(&history, 0, 3, "earlier work")
            .unwrap();

        let expected = {
            let mut next = agent.history();
            next.push(Message::user("next"));
            agent.compaction().project(&next)
        };
        agent.run_turn("next", |_| {}).await.unwrap();

        let requests = requests.lock().unwrap();
        let sent = requests.last().expect("request recorded");
        assert_eq!(sent.messages, expected);
        // 6 seeded + the new user message, folded down to 1 summary + 3 raw.
        assert_eq!(sent.messages.len(), 4);
    }

    #[tokio::test]
    async fn forwards_nested_tool_progress_as_subagent_events() {
        use myriad_tools::context::ToolProgress;
        use myriad_tools::registry::Tool;

        struct ProgressTool;

        #[async_trait]
        impl Tool for ProgressTool {
            fn spec(&self) -> myriad_tools::registry::ToolSpec {
                myriad_tools::registry::ToolSpec {
                    name: "Progress".into(),
                    description: "emits nested progress".into(),
                    input_schema: serde_json::json!({ "type": "object" }),
                }
            }

            async fn run(&self, ctx: &ToolContext, _input: serde_json::Value) -> LocalToolResult {
                let event = crate::stream::TurnEvent::Text {
                    text: "child says hi".into(),
                };
                ctx.emit_progress(ToolProgress {
                    tool: "Subagent".into(),
                    source: "sub-1".into(),
                    label: "research".into(),
                    event: serde_json::to_value(event).unwrap(),
                });
                LocalToolResult::ok("done")
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let mut agent = agent_with(
            vec![
                vec![
                    StreamEvent::ToolCallStart {
                        id: "c1".into(),
                        name: "Progress".into(),
                    },
                    StreamEvent::ToolCallDelta {
                        id: "c1".into(),
                        arguments_delta: "{}".into(),
                    },
                    StreamEvent::Done {
                        stop_reason: StopReason::ToolUse,
                        usage: Usage::default(),
                    },
                ],
                vec![
                    StreamEvent::TextDelta {
                        text: "parent done".into(),
                    },
                    StreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                        usage: Usage::default(),
                    },
                ],
            ],
            dir.path(),
        );
        agent.tools_mut().push(Box::new(ProgressTool));

        let mut nested = Vec::new();
        agent
            .run_turn("go", |event| {
                if let AgentEvent::Subagent { id, role, event } = event {
                    nested.push((id, role, *event));
                }
            })
            .await
            .unwrap();

        assert_eq!(nested.len(), 1);
        assert_eq!(nested[0].0, "sub-1");
        assert_eq!(nested[0].1, "research");
        assert_eq!(
            nested[0].2,
            crate::stream::TurnEvent::Text {
                text: "child says hi".into()
            }
        );
    }

    fn tool_result_text(history: &[Message]) -> String {
        history
            .iter()
            .find_map(|message| {
                message.content.iter().find_map(|block| match block {
                    ContentBlock::ToolResult(result) => Some(result.content.clone()),
                    _ => None,
                })
            })
            .expect("tool result")
    }

    #[tokio::test]
    async fn denied_fold_context_is_rejected_and_not_advertised() {
        let dir = tempfile::tempdir().unwrap();
        let (mut agent, requests) = agent_with_requests(
            vec![
                vec![
                    StreamEvent::ToolCallStart {
                        id: "c1".into(),
                        name: "context".into(),
                    },
                    StreamEvent::ToolCallDelta {
                        id: "c1".into(),
                        arguments_delta: r#"{"action":"fold","start":0,"end":0,"summary":"x"}"#
                            .into(),
                    },
                    StreamEvent::Done {
                        stop_reason: StopReason::ToolUse,
                        usage: Usage::default(),
                    },
                ],
                vec![StreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                    usage: Usage::default(),
                }],
            ],
            dir.path(),
        );
        agent.set_denylist(Some(vec!["context".into()]));
        agent.run_turn("go", |_| {}).await.unwrap();

        let result = tool_result_text(&agent.history());
        assert!(result.contains("disabled"), "{result}");
        assert!(agent.compaction().folds().is_empty());

        let requests = requests.lock().unwrap();
        let advertised: Vec<&str> = requests[0]
            .tools
            .iter()
            .map(|spec| spec.name.as_str())
            .collect();
        assert!(!advertised.contains(&"context"), "{advertised:?}");
    }

    #[tokio::test]
    async fn allowlist_excluding_unfold_context_rejects_it() {
        let dir = tempfile::tempdir().unwrap();
        let (mut agent, requests) = agent_with_requests(
            vec![
                vec![
                    StreamEvent::ToolCallStart {
                        id: "c1".into(),
                        name: "context".into(),
                    },
                    StreamEvent::ToolCallDelta {
                        id: "c1".into(),
                        arguments_delta: r#"{"action":"unfold","fold_id":"f0001"}"#.into(),
                    },
                    StreamEvent::Done {
                        stop_reason: StopReason::ToolUse,
                        usage: Usage::default(),
                    },
                ],
                vec![StreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                    usage: Usage::default(),
                }],
            ],
            dir.path(),
        );
        agent.session_mut().append(Message::user("seed")).unwrap();
        let history = agent.history();
        let fold_id = agent
            .compaction_mut()
            .fold(&history, 0, 0, "seed summary")
            .unwrap();
        assert_eq!(fold_id, "f0001");
        agent.set_allowlist(Some(vec!["Read".into()]));
        agent.run_turn("go", |_| {}).await.unwrap();

        let result = tool_result_text(&agent.history());
        assert!(result.contains("disabled"), "{result}");
        // The fold survived because unfold was rejected at dispatch.
        assert!(agent.compaction().folds().iter().any(|f| f.active));

        let requests = requests.lock().unwrap();
        let advertised: Vec<&str> = requests[0]
            .tools
            .iter()
            .map(|spec| spec.name.as_str())
            .collect();
        assert!(!advertised.contains(&"context"), "{advertised:?}");
    }

    #[tokio::test]
    async fn fold_context_uses_projected_indices() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = agent_with(
            vec![
                vec![
                    StreamEvent::ToolCallStart {
                        id: "c1".into(),
                        name: "context".into(),
                    },
                    StreamEvent::ToolCallDelta {
                        id: "c1".into(),
                        arguments_delta: r#"{"action":"fold","start":1,"end":2,"summary":"m4-m5"}"#
                            .into(),
                    },
                    StreamEvent::Done {
                        stop_reason: StopReason::ToolUse,
                        usage: Usage::default(),
                    },
                ],
                vec![StreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                    usage: Usage::default(),
                }],
            ],
            dir.path(),
        );
        for i in 0..6 {
            agent
                .session_mut()
                .append(Message::user(format!("message {i}")))
                .unwrap();
        }
        let history = agent.history();
        agent
            .compaction_mut()
            .fold(&history, 0, 3, "earlier work")
            .unwrap();

        agent.run_turn("go", |_| {}).await.unwrap();

        // Projected view at dispatch: [marker(0..=3), m4, m5, "go", tool_call],
        // so projected 1..=2 is raw 4..=5.
        let result = tool_result_text(&agent.history());
        assert!(result.contains("raw 4..=5"), "{result}");
        let new_fold = agent
            .compaction()
            .folds()
            .iter()
            .filter(|f| f.active)
            .find(|f| f.start == 4 && f.end == 5)
            .expect("second fold covers raw 4..=5");
        assert_eq!(new_fold.summary, "m4-m5");
        assert!(
            agent
                .compaction()
                .folds()
                .iter()
                .any(|f| f.active && f.start == 0 && f.end == 3),
            "first fold untouched"
        );
    }

    #[test]
    fn artifact_root_follows_ctx_session_id_at_construction() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(ScriptedProvider {
            scripts: Mutex::new(VecDeque::new()),
            requests: Arc::new(Mutex::new(Vec::new())),
        });
        let mut agent = Agent::new(
            provider.clone(),
            ToolRegistry::core(),
            ToolContext::new(dir.path()).with_session_id("sess-42"),
            AgentOptions::new("test-model"),
        );
        let expected = crate::session::default_home()
            .join("artifacts")
            .join("sess-42");
        assert_eq!(agent.artifacts.root(), expected.as_path());
        assert_eq!(agent.ctx.artifact_root(), Some(expected.as_path()));
        // The agent adopts the context's session id instead of minting a
        // phantom one, so all three identity views agree.
        assert_eq!(agent.session_id(), "sess-42");

        let global = Agent::new(
            provider,
            ToolRegistry::core(),
            ToolContext::new(dir.path()),
            AgentOptions::new("test-model"),
        );
        // With no caller-known id, the minted id still partitions artifacts.
        let expected_global = crate::session::default_home()
            .join("artifacts")
            .join(global.session_id());
        assert_eq!(global.artifacts.root(), expected_global.as_path());
        assert_eq!(global.ctx.artifact_root(), Some(expected_global.as_path()));
        let _ = &mut agent;
    }

    #[test]
    fn replace_and_clear_sync_session_identity() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(ScriptedProvider {
            scripts: Mutex::new(VecDeque::new()),
            requests: Arc::new(Mutex::new(Vec::new())),
        });
        let mut agent = Agent::new(
            provider.clone(),
            ToolRegistry::core(),
            ToolContext::new(dir.path()).with_session_id("sess-a"),
            AgentOptions::new("test-model"),
        );

        let store = crate::session::SessionStore::new(dir.path().join("sessions"));
        let other = store.new_session().unwrap();
        let other_id = other.id().to_string();
        agent.replace_session(other);
        assert_eq!(agent.ctx.session_id(), Some(other_id.as_str()));
        assert_eq!(
            agent.ctx.artifact_root(),
            Some(artifact_root_for(&other_id).as_path())
        );
        assert_eq!(
            agent.artifacts.root(),
            artifact_root_for(&other_id).as_path()
        );

        agent.clear_history().unwrap();
        assert_eq!(agent.session_id(), other_id);
        assert_eq!(agent.ctx.session_id(), Some(agent.session_id()));
        assert_eq!(
            agent.artifacts.root(),
            artifact_root_for(agent.session_id()).as_path()
        );
    }

    #[test]
    fn effort_ladder_validates_against_catalog_presence_and_clears_on_model_switch() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = agent_with(Vec::new(), dir.path());

        // No catalog ladder (`None`) -> selection retained.
        agent.set_reasoning_effort(Some(" HIGH ".into()));
        assert_eq!(agent.reasoning_effort(), Some("high"));
        assert_eq!(agent.ctx.reasoning_effort(), Some("high"));
        assert_eq!(agent.ctx.model(), Some("test-model"));

        // Non-empty ladder drops unsupported level.
        agent.set_effort_levels(Some(vec!["low".into()]));
        assert_eq!(agent.reasoning_effort(), None);
        assert_eq!(agent.ctx.reasoning_effort(), None);

        // Switching to a new model clears the old model's ladder so a
        // subsequent `set_reasoning_effort` for the new model is not wiped out.
        agent.set_model("next-model");
        agent.set_reasoning_effort(Some("xhigh".into()));
        assert_eq!(agent.reasoning_effort(), Some("xhigh"));
        assert_eq!(agent.ctx.model(), Some("next-model"));
        assert_eq!(agent.ctx.reasoning_effort(), Some("xhigh"));

        // Catalog knows the model but advertises no reasoning levels -> drop.
        agent.set_effort_levels(Some(Vec::new()));
        assert_eq!(agent.reasoning_effort(), None);
        assert_eq!(agent.ctx.reasoning_effort(), None);
    }

    #[test]
    fn agent_new_syncs_model_and_normalized_effort_to_tool_context() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(ScriptedProvider {
            scripts: Mutex::new(VecDeque::new()),
            requests: Arc::new(Mutex::new(Vec::new())),
        });
        let mut opts = AgentOptions::new("init-model");
        opts.reasoning_effort = Some(" XHIGH ".into());
        let agent = Agent::new(
            provider,
            ToolRegistry::core(),
            ToolContext::new(dir.path()),
            opts,
        );
        assert_eq!(agent.reasoning_effort(), Some("xhigh"));
        assert_eq!(agent.ctx.model(), Some("init-model"));
        assert_eq!(agent.ctx.reasoning_effort(), Some("xhigh"));
    }

    #[test]
    fn default_agent_options_has_no_hard_round_limit() {
        let opts = AgentOptions::new("test-model");
        assert_eq!(opts.max_tool_rounds, None);
        assert_eq!(opts.max_repeated_tool_calls, 3);
        assert_eq!(opts.max_consecutive_error_rounds, 6);
        assert_eq!(opts.turn_timeout, None);
    }

    #[tokio::test]
    async fn doom_loop_guard_stops_repeated_identical_tool_calls_with_valid_history() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello").unwrap();
        let scripts: Vec<_> = (0..5)
            .map(|i| {
                let id = format!("c{i}");
                vec![
                    StreamEvent::ToolCallStart {
                        id: id.clone(),
                        name: "Read".into(),
                    },
                    StreamEvent::ToolCallDelta {
                        id,
                        arguments_delta: r#"{"path":"a.txt"}"#.into(),
                    },
                    StreamEvent::Done {
                        stop_reason: StopReason::ToolUse,
                        usage: Usage::default(),
                    },
                ]
            })
            .collect();
        let mut agent = agent_with(scripts, dir.path());
        let outcome = agent.run_turn("go", |_| {}).await.unwrap();
        assert_eq!(
            outcome.stop_reason,
            StopReason::Other("doom_loop: repeated `Read` 3 times".into())
        );
        // 1 user + 3*(assistant+tool) = 7 messages, all paired cleanly.
        assert_eq!(agent.history().len(), 7);
    }

    #[tokio::test]
    async fn consecutive_error_guard_stops_all_error_tool_loop() {
        let dir = tempfile::tempdir().unwrap();
        let scripts: Vec<_> = (0..6)
            .map(|i| {
                let id = format!("c{i}");
                vec![
                    StreamEvent::ToolCallStart {
                        id: id.clone(),
                        name: "Read".into(),
                    },
                    StreamEvent::ToolCallDelta {
                        id,
                        // Distinct missing path each round so doom-loop doesn't fire first.
                        arguments_delta: format!(r#"{{"path":"missing-{i}.txt"}}"#),
                    },
                    StreamEvent::Done {
                        stop_reason: StopReason::ToolUse,
                        usage: Usage::default(),
                    },
                ]
            })
            .collect();
        let mut agent = agent_with(scripts, dir.path());
        agent.options.max_consecutive_error_rounds = 4;
        let outcome = agent.run_turn("go", |_| {}).await.unwrap();
        assert_eq!(
            outcome.stop_reason,
            StopReason::Other("consecutive_tool_errors:4".into())
        );
        assert_eq!(agent.history().len(), 9);
    }

    #[tokio::test]
    async fn turn_timeout_stops_gracefully_with_valid_history() {
        struct SlowProvider;
        #[async_trait]
        impl Provider for SlowProvider {
            fn name(&self) -> &str {
                "slow"
            }
            async fn stream(&self, _request: ChatRequest) -> WireResult<EventStream> {
                tokio::time::sleep(Duration::from_millis(200)).await;
                Ok(Box::pin(futures_util::stream::iter(Vec::new())))
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let mut opts = AgentOptions::new("slow-model");
        opts.turn_timeout = Some(Duration::from_millis(20));
        let mut agent = Agent::new(
            Arc::new(SlowProvider),
            ToolRegistry::core(),
            ToolContext::new(dir.path()),
            opts,
        );
        let outcome = agent.run_turn("go", |_| {}).await.unwrap();
        assert_eq!(outcome.stop_reason, StopReason::Other("timeout:0s".into()));
    }

    #[tokio::test]
    async fn alternating_stagnation_guard_stops_ababab_loop() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "alpha").unwrap();
        std::fs::write(dir.path().join("b.txt"), "beta").unwrap();
        let read_a = || {
            vec![
                StreamEvent::ToolCallStart {
                    id: "ca".into(),
                    name: "Read".into(),
                },
                StreamEvent::ToolCallDelta {
                    id: "ca".into(),
                    arguments_delta: r#"{"path":"a.txt"}"#.into(),
                },
                StreamEvent::Done {
                    stop_reason: StopReason::ToolUse,
                    usage: Usage::default(),
                },
            ]
        };
        let read_b = || {
            vec![
                StreamEvent::ToolCallStart {
                    id: "cb".into(),
                    name: "Read".into(),
                },
                StreamEvent::ToolCallDelta {
                    id: "cb".into(),
                    arguments_delta: r#"{"path":"b.txt"}"#.into(),
                },
                StreamEvent::Done {
                    stop_reason: StopReason::ToolUse,
                    usage: Usage::default(),
                },
            ]
        };
        let scripts = vec![
            read_a(),
            read_b(),
            read_a(),
            read_b(),
            read_a(),
            read_b(),
            vec![
                StreamEvent::TextDelta {
                    text: "unreachable".into(),
                },
                StreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                    usage: Usage::default(),
                },
            ],
        ];
        let mut agent = agent_with(scripts, dir.path());
        let outcome = agent.run_turn("go", |_| {}).await.unwrap();
        assert_eq!(outcome.stop_reason, StopReason::Other("stagnation".into()));
    }

    #[tokio::test]
    async fn parallel_read_only_tools_run_concurrently_and_preserve_order() {
        struct BarrierRead {
            barrier: Arc<tokio::sync::Barrier>,
        }

        #[async_trait::async_trait]
        impl myriad_tools::registry::Tool for BarrierRead {
            fn spec(&self) -> myriad_tools::registry::ToolSpec {
                myriad_tools::registry::ToolSpec {
                    name: "Read".into(),
                    description: "barrier read".into(),
                    input_schema: serde_json::json!({ "type": "object" }),
                }
            }

            async fn run(&self, _ctx: &ToolContext, input: serde_json::Value) -> LocalToolResult {
                // If executed sequentially, wait() would deadlock/timeout.
                let _ = tokio::time::timeout(Duration::from_secs(2), self.barrier.wait()).await;
                let tag = input["tag"].as_str().unwrap_or("?");
                LocalToolResult::ok(format!("result:{tag}"))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let mut tools = ToolRegistry::core();
        tools.insert_or_replace(Box::new(BarrierRead { barrier }));
        let provider = Arc::new(ScriptedProvider {
            scripts: std::sync::Mutex::new(std::collections::VecDeque::from([
                vec![
                    StreamEvent::ToolCallStart {
                        id: "c1".into(),
                        name: "Read".into(),
                    },
                    StreamEvent::ToolCallDelta {
                        id: "c1".into(),
                        arguments_delta: r#"{"tag":"first"}"#.into(),
                    },
                    StreamEvent::ToolCallStart {
                        id: "c2".into(),
                        name: "Read".into(),
                    },
                    StreamEvent::ToolCallDelta {
                        id: "c2".into(),
                        arguments_delta: r#"{"tag":"second"}"#.into(),
                    },
                    StreamEvent::Done {
                        stop_reason: StopReason::ToolUse,
                        usage: Usage::default(),
                    },
                ],
                vec![
                    StreamEvent::TextDelta {
                        text: "done".into(),
                    },
                    StreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                        usage: Usage::default(),
                    },
                ],
            ])),
            requests: Arc::new(std::sync::Mutex::new(Vec::new())),
        });
        let mut agent = Agent::new(
            provider,
            tools,
            ToolContext::new(dir.path()),
            AgentOptions::new("test-model"),
        );
        let mut finished_ids = Vec::new();
        let mut finished_contents = Vec::new();
        let outcome = agent
            .run_turn("go", |ev| {
                if let AgentEvent::ToolCallFinished { id, result, .. } = ev {
                    finished_ids.push(id);
                    finished_contents.push(result.content);
                }
            })
            .await
            .unwrap();
        assert_eq!(outcome.stop_reason, StopReason::EndTurn);
        assert_eq!(finished_ids, vec!["c1", "c2"]);
        assert_eq!(finished_contents, vec!["result:first", "result:second"]);
    }
}
