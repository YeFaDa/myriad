//! Branching, append-only JSONL session tree.
//!
//! Every message is a node with an optional parent. The cursor marks the
//! active leaf; appending from a cursor that is not a leaf starts a new
//! branch (fork). The file is append-only: node lines plus cursor markers,
//! so a session can be replayed, rewound and resumed after a crash.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use fs2::FileExt;
use myriad_tools::FileBackup;
use myriad_wire::{ContentBlock, Message, Role, Usage};
use serde::{Deserialize, Serialize};

use crate::compaction::CompactionIndex;

static SESSION_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Per-session metadata persisted in the JSONL log.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMeta {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub created_at_ms: u64,
    #[serde(default)]
    pub updated_at_ms: u64,
    #[serde(default)]
    pub agent: Option<String>,
    /// Standalone selection, retained independently of planner/executor roles.
    /// Per-request model and effort overrides are recorded on assistant nodes.
    #[serde(default)]
    pub model: Option<crate::orchestrator::ModelSpec>,
    #[serde(default)]
    pub orch_enabled: bool,
    #[serde(default)]
    pub planner: Option<crate::orchestrator::ModelSpec>,
    #[serde(default)]
    pub executor: Option<crate::orchestrator::ModelSpec>,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub swarm_active: bool,
    /// Workspace directory this session was started in (absent for ephemeral runs).
    #[serde(default)]
    pub workspace: Option<String>,
    /// Parent session that spawned this one (subagent → main agent link).
    #[serde(default)]
    pub parent: Option<String>,
    /// Set when a child-agent turn has reached a terminal state. This lets a
    /// fresh tool instance distinguish a persisted completed child from one
    /// that is still running outside its in-memory registry.
    #[serde(default)]
    pub completed_at_ms: Option<u64>,
    /// Deferred extension tools discovered via `ToolSearch` on this session,
    /// persisted in discovery order so `/resume` keeps the tool schema cache intact.
    #[serde(default)]
    pub discovered_tools: Vec<String>,
}

/// Lightweight summary of a persisted session for UIs and `/resume`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: String,
    pub path: PathBuf,
    pub title: String,
    pub preview: String,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub message_count: usize,
    pub node_count: usize,
    pub agent: Option<String>,
    pub model: Option<crate::orchestrator::ModelSpec>,
    pub orch_enabled: bool,
    pub planner: Option<crate::orchestrator::ModelSpec>,
    pub executor: Option<crate::orchestrator::ModelSpec>,
    pub mode: Option<String>,
    pub swarm_active: bool,
    pub workspace: Option<String>,
}

/// One stored message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Node {
    pub id: String,
    pub parent: Option<String>,
    pub timestamp_ms: u64,
    pub message: Message,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<crate::orchestrator::ModelSpec>,
}

/// Per-turn workspace snapshot linked to a user message node.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnCheckpoint {
    pub user_node_id: String,
    pub timestamp_ms: u64,
    #[serde(default)]
    pub git_tree: Option<String>,
    #[serde(default)]
    pub files: Vec<FileBackup>,
    /// Provider usage for the completed turn, when it reached a model round.
    #[serde(default)]
    pub usage: Option<Usage>,
    /// Provider-stream duration used for the historical tok/s footer.
    #[serde(default)]
    pub elapsed_ms: u64,
}

/// Summary of one user turn along the active branch (for `/fork` & `/revert` pickers).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnView {
    pub node_id: String,
    pub parent_id: Option<String>,
    #[serde(default)]
    pub reply_node_id: Option<String>,
    pub index: usize,
    pub prompt: String,
    pub timestamp_ms: u64,
    #[serde(default)]
    pub context: TurnContext,
    pub files_changed: usize,
    pub has_git_tree: bool,
}

/// Successful file operations on this branch, not an inventory of model memory.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnContext {
    pub files: Vec<String>,
    pub suggestion: Option<(String, String)>,
}

impl TurnContext {
    fn push_file(&mut self, verb: &str, raw_path: &str) {
        let path: String = raw_path
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(240)
            .collect();
        if path.is_empty() {
            return;
        }
        let entry = format!("{verb}  {path}");
        self.files.retain(|s| s != &entry);
        self.files.insert(0, entry);
        self.files.truncate(8);
    }

    fn record(&mut self, call: &myriad_wire::ToolCall) {
        match call.name.as_str() {
            "Read" | "Edit" | "Write" => {
                if let Some(path) = call.arguments["path"].as_str() {
                    self.push_file(&call.name, path);
                }
            }
            "apply_patch" => {
                if let Some(patch) = call.arguments["patch"]
                    .as_str()
                    .or_else(|| call.arguments["input"].as_str())
                {
                    for line in patch.lines() {
                        if let Some(p) = line.strip_prefix("*** Update File:") {
                            self.push_file("Edit", p);
                        } else if let Some(p) = line.strip_prefix("*** Add File:") {
                            self.push_file("Write", p);
                        } else if let Some(p) = line.strip_prefix("*** Delete File:") {
                            self.push_file("Delete", p);
                        } else if let Some(p) = line.strip_prefix("*** Move to:") {
                            self.push_file("Edit", p);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn suggest(&mut self, edited: bool, failed: bool) {
        let (label, prompt) = if failed {
            (
                "Check failure",
                "Explain the last failed tool call and suggest a safe next step without retrying it.",
            )
        } else if edited {
            (
                "Verify changes",
                "Run the relevant tests for these changes and report any failures or gaps. Do not edit files.",
            )
        } else if !self.files.is_empty() {
            (
                "Trace usage",
                "Trace how the files we just inspected are used. Include the relevant call sites and do not edit files.",
            )
        } else {
            return;
        };
        self.suggestion = Some((label.into(), prompt.into()));
    }
}

/// A line of the session log.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum LogEntry {
    Node {
        id: String,
        parent: Option<String>,
        timestamp_ms: u64,
        message: Message,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<crate::orchestrator::ModelSpec>,
    },
    /// Moves the active cursor (fork, rewind, or `id: null` to reset).
    Cursor { id: Option<String> },
    /// Updates session-level metadata (title, agent, /orch, /swarm).
    Meta { meta: Box<SessionMeta> },
    /// Records workspace file/git checkpoint before a user turn.
    Checkpoint { checkpoint: TurnCheckpoint },
    /// Positional folds apply to this cursor and its linear descendants only.
    Compaction {
        cursor: Option<String>,
        index: CompactionIndex,
    },
}

/// A persistent conversation tree.
pub struct SessionTree {
    nodes: BTreeMap<String, Node>,
    checkpoints: BTreeMap<String, TurnCheckpoint>,
    compaction: CompactionIndex,
    cursor: Option<String>,
    file: Option<File>,
    path: Option<PathBuf>,
    meta: SessionMeta,
    meta_dirty: bool,
    seq: u64,
}

impl SessionTree {
    /// Ephemeral tree (tests, one-shot runs).
    pub fn in_memory() -> Self {
        let now = now_ms();
        Self {
            nodes: BTreeMap::new(),
            checkpoints: BTreeMap::new(),
            compaction: CompactionIndex::new(),
            cursor: None,
            file: None,
            path: None,
            meta: SessionMeta {
                created_at_ms: now,
                updated_at_ms: now,
                ..SessionMeta::default()
            },
            meta_dirty: false,
            seq: 0,
        }
    }

    /// Open (or prepare for lazy creation) a session file, replaying it when present.
    pub fn open(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        Self::open_inner(path.as_ref(), false)
    }

    /// Open an existing session file read-only without opening a write handle.
    pub fn open_readonly(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        Self::open_inner(path.as_ref(), true)
    }

    fn open_inner(path: &Path, readonly: bool) -> anyhow::Result<Self> {
        let path = path.to_path_buf();
        let mut nodes = BTreeMap::new();
        let mut checkpoints = BTreeMap::new();
        let mut compaction = CompactionIndex::new();
        // Replay in order: the last node, cursor, or meta marker wins.
        let mut cursor: Option<String> = None;
        let mut meta = SessionMeta::default();
        let mut earliest_ms: Option<u64> = None;
        let mut latest_ms: Option<u64> = None;
        let stem_id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();

        if path.exists() {
            let mut lock_file = OpenOptions::new()
                .read(true)
                .append(!readonly)
                .open(&path)?;
            if readonly {
                FileExt::lock_shared(&lock_file)?;
            } else {
                FileExt::lock_exclusive(&lock_file)?;
            }
            let mut bytes = Vec::new();
            lock_file
                .read_to_end(&mut bytes)
                .with_context(|| format!("reading session `{}`", path.display()))?;
            // Repair only an unterminated suffix. Never remove complete records,
            // including unknown future log variants. Readers leave disk untouched.
            if !bytes.is_empty() && !bytes.ends_with(b"\n") {
                let start = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
                if serde_json::from_slice::<serde_json::Value>(&bytes[start..])
                    .is_err_and(|e| e.is_eof())
                {
                    bytes.truncate(start);
                    if !readonly {
                        lock_file.set_len(start as u64)?;
                    }
                } else if !readonly {
                    lock_file.write_all(b"\n")?;
                }
            }
            FileExt::unlock(&lock_file)?;
            let content = String::from_utf8(bytes)?;
            let lines: Vec<&str> = content.lines().collect();
            for (index, line) in lines.iter().enumerate() {
                if line.trim().is_empty() {
                    continue;
                }
                let entry = match serde_json::from_str::<LogEntry>(line) {
                    Ok(entry) => entry,
                    // A crash mid-write can leave a partial final line.
                    Err(_) if index + 1 == lines.len() => {
                        eprintln!("warning: ignoring truncated final session line");
                        break;
                    }
                    Err(error) => {
                        return Err(error).with_context(|| format!("corrupt session line: {line}"));
                    }
                };
                match entry {
                    LogEntry::Node {
                        id,
                        parent,
                        timestamp_ms,
                        message,
                        model,
                    } => {
                        if parent != cursor {
                            compaction = CompactionIndex::new();
                        }
                        cursor = Some(id.clone());
                        earliest_ms = Some(
                            earliest_ms
                                .map(|prev| prev.min(timestamp_ms))
                                .unwrap_or(timestamp_ms),
                        );
                        latest_ms = Some(
                            latest_ms
                                .map(|prev| prev.max(timestamp_ms))
                                .unwrap_or(timestamp_ms),
                        );
                        if meta.title.is_empty()
                            && message.role == Role::User
                            && let Some(title) = extract_user_title(&message)
                        {
                            meta.title = title;
                        }
                        nodes.insert(
                            id.clone(),
                            Node {
                                id,
                                parent,
                                timestamp_ms,
                                message,
                                model,
                            },
                        );
                    }
                    LogEntry::Cursor { id } => {
                        cursor = id;
                        compaction = CompactionIndex::new();
                    }
                    LogEntry::Compaction { cursor: at, index } => {
                        if at == cursor {
                            compaction = index;
                        }
                    }
                    LogEntry::Meta { meta: next_meta } => meta = *next_meta,
                    LogEntry::Checkpoint { checkpoint } => {
                        checkpoints.insert(checkpoint.user_node_id.clone(), checkpoint);
                    }
                }
            }
            if meta.id.is_empty() {
                meta.id = stem_id;
            }
            if meta.created_at_ms == 0 {
                meta.created_at_ms = earliest_ms.unwrap_or_else(now_ms);
            }
            if meta.updated_at_ms == 0 {
                meta.updated_at_ms = latest_ms.unwrap_or(meta.created_at_ms);
            }
            let file = if readonly {
                None
            } else {
                Some(OpenOptions::new().create(true).append(true).open(&path)?)
            };
            Ok(Self {
                nodes,
                checkpoints,
                compaction,
                cursor,
                file,
                path: Some(path),
                meta,
                meta_dirty: false,
                seq: 0,
            })
        } else {
            let now = now_ms();
            meta.id = stem_id;
            meta.created_at_ms = now;
            meta.updated_at_ms = now;
            Ok(Self {
                nodes,
                checkpoints,
                compaction,
                cursor,
                file: None,
                path: Some(path),
                meta,
                meta_dirty: false,
                seq: 0,
            })
        }
    }

    pub fn saved_compaction(&self) -> &CompactionIndex {
        &self.compaction
    }

    pub(crate) fn save_compaction(&mut self, index: &CompactionIndex) -> anyhow::Result<()> {
        if &self.compaction != index {
            self.write_entry(&LogEntry::Compaction {
                cursor: self.cursor.clone(),
                index: index.clone(),
            })?;
            self.compaction = index.clone();
        }
        Ok(())
    }

    pub fn id(&self) -> &str {
        &self.meta.id
    }

    pub fn meta(&self) -> &SessionMeta {
        &self.meta
    }

    pub fn update_meta(&mut self, f: impl FnOnce(&mut SessionMeta)) -> anyhow::Result<()> {
        f(&mut self.meta);
        let should_flush = self.file.is_some()
            || !self.nodes.is_empty()
            || self.path.as_ref().is_some_and(|p| p.exists());
        if should_flush {
            self.write_entry(&LogEntry::Meta {
                meta: Box::new(self.meta.clone()),
            })?;
            self.meta_dirty = false;
        } else {
            self.meta_dirty = true;
        }
        Ok(())
    }

    /// Persist pending meta now, creating the session file if needed.
    /// Lazy trees (no nodes, no file yet) otherwise keep meta only in
    /// memory — callers that discard the tree right after creation (e.g.
    /// the daemon's `session.create`) must flush or the session vanishes.
    pub fn flush_meta(&mut self) -> anyhow::Result<()> {
        if self.meta_dirty {
            self.write_entry(&LogEntry::Meta {
                meta: Box::new(self.meta.clone()),
            })?;
            self.meta_dirty = false;
        }
        Ok(())
    }

    pub fn summary(&self) -> SessionSummary {
        let title = if self.meta.title.is_empty() {
            self.meta.id.clone()
        } else {
            self.meta.title.clone()
        };
        let history = self.active_history();
        let preview = history
            .iter()
            .rev()
            .find_map(extract_message_preview)
            .unwrap_or_default();
        SessionSummary {
            id: self.meta.id.clone(),
            path: self.path.clone().unwrap_or_default(),
            title,
            preview,
            created_at_ms: self.meta.created_at_ms,
            updated_at_ms: self.meta.updated_at_ms,
            message_count: history.len(),
            node_count: self.nodes.len(),
            agent: self.meta.agent.clone(),
            model: self.meta.model.clone(),
            orch_enabled: self.meta.orch_enabled,
            planner: self.meta.planner.clone(),
            executor: self.meta.executor.clone(),
            mode: self.meta.mode.clone(),
            swarm_active: self.meta.swarm_active,
            workspace: self.meta.workspace.clone(),
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn cursor(&self) -> Option<&str> {
        self.cursor.as_deref()
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn node(&self, id: &str) -> Option<&Node> {
        self.nodes.get(id)
    }

    /// Children of `parent` (or roots when `None`), oldest first.
    pub fn children_of(&self, parent: Option<&str>) -> Vec<&Node> {
        let mut children: Vec<&Node> = self
            .nodes
            .values()
            .filter(|node| node.parent.as_deref() == parent)
            .collect();
        children.sort_by_key(|node| node.timestamp_ms);
        children
    }

    /// Messages from the root to the cursor.
    pub fn active_history(&self) -> Vec<Message> {
        let mut messages = Vec::new();
        let mut current = self.cursor.clone();
        while let Some(id) = current {
            let Some(node) = self.nodes.get(&id) else {
                break;
            };
            messages.push(node.message.clone());
            current = node.parent.clone();
        }
        messages.reverse();
        messages
    }

    /// A crash can leave the assistant's calls durable but the corresponding
    /// result batch absent. Close the protocol gap without repeating effects.
    pub fn reconcile_pending_calls(&mut self) -> anyhow::Result<usize> {
        let Some(node) = self.cursor().and_then(|id| self.node(id)) else {
            return Ok(0);
        };
        if node.message.role != Role::Assistant {
            return Ok(0);
        }
        let results:Vec<_>=node.message.content.iter().filter_map(|block|{
            let ContentBlock::ToolCall(call)=block else{return None};
            Some(ContentBlock::ToolResult(myriad_wire::ToolResult{
                tool_call_id:call.id.clone(),is_error:true,
                content:"Interrupted before durable result. Effects unknown. Inspect state before retrying. Do not repeat external actions without confirmation.".into()
            }))
        }).collect();
        let count = results.len();
        if count > 0 {
            self.append(Message::new(Role::Tool, results))?;
        }
        Ok(count)
    }

    /// Append a message as a child of the cursor and advance it.
    pub fn append(&mut self, message: Message) -> anyhow::Result<String> {
        self.append_with_model(message, None)
    }

    /// Append a message together with the model/effort specification that produced it.
    pub fn append_with_model(
        &mut self,
        message: Message,
        model: Option<crate::orchestrator::ModelSpec>,
    ) -> anyhow::Result<String> {
        let id = self.next_id();
        let parent = self.cursor.clone();
        let timestamp_ms = now_ms();
        if self.meta.created_at_ms == 0 {
            self.meta.created_at_ms = timestamp_ms;
        }
        self.meta.updated_at_ms = timestamp_ms;
        if message.role == Role::User
            && self.meta.title.is_empty()
            && let Some(title) = extract_user_title(&message)
        {
            self.meta.title = title;
            self.meta_dirty = true;
        }
        let node = Node {
            id: id.clone(),
            parent: parent.clone(),
            timestamp_ms,
            message,
            model: model.clone(),
        };
        self.nodes.insert(id.clone(), node.clone());
        self.cursor = Some(id.clone());
        self.write_entry(&LogEntry::Node {
            id: id.clone(),
            parent,
            timestamp_ms,
            message: node.message,
            model,
        })?;
        if self.meta_dirty {
            self.write_entry(&LogEntry::Meta {
                meta: Box::new(self.meta.clone()),
            })?;
            self.meta_dirty = false;
        }
        Ok(id)
    }

    /// Record or update a turn checkpoint linked to `checkpoint.user_node_id`.
    pub fn record_checkpoint(&mut self, checkpoint: TurnCheckpoint) -> anyhow::Result<()> {
        self.checkpoints
            .insert(checkpoint.user_node_id.clone(), checkpoint.clone());
        self.write_entry(&LogEntry::Checkpoint { checkpoint })
    }

    pub fn checkpoint_for(&self, user_node_id: &str) -> Option<&TurnCheckpoint> {
        self.checkpoints.get(user_node_id)
    }

    /// Node IDs along the active branch from root to cursor.
    pub fn active_node_ids(&self) -> Vec<String> {
        let mut ids = Vec::new();
        let mut current = self.cursor.clone();
        while let Some(id) = current {
            let Some(node) = self.nodes.get(&id) else {
                break;
            };
            ids.push(id);
            current = node.parent.clone();
        }
        ids.reverse();
        ids
    }

    /// User turns along the active branch (oldest first, 1-based index).
    pub fn user_turns(&self) -> Vec<TurnView> {
        let ids = self.active_node_ids();
        let mut turns: Vec<TurnView> = Vec::new();
        let mut pending = BTreeMap::new();
        let mut edited = false;
        let mut failed = false;
        let mut prev_id: Option<String> = None;
        for id in &ids {
            let Some(node) = self.nodes.get(id) else {
                prev_id = Some(id.clone());
                continue;
            };
            if node.message.role == Role::User
                && let Some(prompt) = extract_user_title(&node.message)
            {
                if let Some(last_turn) = turns.last_mut() {
                    last_turn.reply_node_id = prev_id.clone();
                    last_turn.context.suggest(edited, failed);
                }
                pending.clear();
                edited = false;
                failed = false;
                let ckpt = self.checkpoints.get(id);
                turns.push(TurnView {
                    node_id: id.clone(),
                    parent_id: node.parent.clone(),
                    reply_node_id: None,
                    index: turns.len() + 1,
                    prompt,
                    timestamp_ms: node.timestamp_ms,
                    context: TurnContext::default(),
                    files_changed: ckpt.map(|c| c.files.len()).unwrap_or(0),
                    has_git_tree: ckpt.and_then(|c| c.git_tree.as_ref()).is_some(),
                });
            } else if let Some(turn) = turns.last_mut() {
                for block in &node.message.content {
                    match block {
                        ContentBlock::ToolCall(call) => {
                            pending.insert(call.id.as_str(), call);
                        }
                        ContentBlock::ToolResult(result) => {
                            if let Some(call) = pending.remove(result.tool_call_id.as_str()) {
                                failed = result.is_error;
                                if !failed {
                                    edited |= matches!(
                                        call.name.as_str(),
                                        "Edit" | "Write" | "apply_patch"
                                    );
                                    turn.context.record(call);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            prev_id = Some(id.clone());
        }
        if let Some(last_turn) = turns.last_mut() {
            last_turn.context.suggest(edited, failed);
            last_turn.reply_node_id = ids.last().cloned();
        }
        turns
    }

    /// Rewind the active cursor to `Some(node_id)` or `None` (root).
    pub fn rewind_to(&mut self, cursor: Option<&str>) -> anyhow::Result<()> {
        match cursor {
            Some(id) => self.fork_to(id),
            None => self.clear(),
        }
    }

    /// Move the cursor to an existing node; the next append forks a branch.
    pub fn fork_to(&mut self, id: &str) -> anyhow::Result<()> {
        anyhow::ensure!(self.nodes.contains_key(id), "unknown session node `{id}`");
        self.cursor = Some(id.to_string());
        self.compaction = CompactionIndex::new();
        self.write_entry(&LogEntry::Cursor {
            id: Some(id.to_string()),
        })
    }

    /// Reset the cursor; the next append starts a new root.
    pub fn clear(&mut self) -> anyhow::Result<()> {
        self.cursor = None;
        self.compaction = CompactionIndex::new();
        self.write_entry(&LogEntry::Cursor { id: None })
    }

    fn next_id(&mut self) -> String {
        let id = format!("{:x}-{:04x}", now_nanos(), self.seq);
        self.seq += 1;
        id
    }

    fn write_entry(&mut self, entry: &LogEntry) -> anyhow::Result<()> {
        if self.file.is_none()
            && let Some(path) = &self.path
        {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            self.file = Some(OpenOptions::new().create(true).append(true).open(path)?);
        }
        if let Some(file) = &mut self.file {
            FileExt::lock_exclusive(file)?;
            let result = (|| {
                serde_json::to_writer(&mut *file, entry)?;
                file.write_all(b"\n")?;
                file.flush()?;
                Ok::<(), anyhow::Error>(())
            })();
            let unlock_result = FileExt::unlock(file);
            result?;
            unlock_result?;
        }
        Ok(())
    }
}

/// Root directory for Myriad's global state.
///
/// `$MYRIAD_HOME` wins when set, otherwise `~/.myriad`, falling back to
/// `<temp>/myriad` when no home directory is available.
pub fn default_home() -> PathBuf {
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

/// Create a fresh scratch workspace under the system temp directory.
///
/// Used when the user does not pass `--workspace`: the agent still gets a
/// writable sandbox for artifacts/checkpoints, but nothing is written into the
/// directory Myriad was launched from.
pub fn ephemeral_workspace() -> PathBuf {
    let stamp = now_ms();
    let nanos = now_nanos();
    let pid = std::process::id();
    let seq = SESSION_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    // pid + atomic counter + nanosecond stamp keep concurrent processes in
    // the same millisecond from colliding on one scratch directory.
    let dir = std::env::temp_dir().join(format!("myriad-{stamp}-{nanos}-{pid}-{seq:04x}"));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Session repository, normally rooted at `~/.myriad/sessions`.
#[derive(Debug, Clone)]
pub struct SessionStore {
    dir: PathBuf,
}

impl SessionStore {
    /// Global store at `$MYRIAD_HOME/sessions` (default `~/.myriad/sessions`).
    pub fn global() -> Self {
        Self::new(default_home().join("sessions"))
    }

    /// Workspace-scoped store (`<workspace>/.myriad/sessions`), for tests and
    /// explicit callers that want an isolated directory.
    pub fn for_workspace(workspace: impl AsRef<Path>) -> Self {
        Self::new(workspace.as_ref().join(".myriad/sessions"))
    }

    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn path_for(&self, id: &str) -> anyhow::Result<PathBuf> {
        let trimmed = id.trim();
        anyhow::ensure!(
            !trimmed.is_empty()
                && !trimmed.contains('/')
                && !trimmed.contains('\\')
                && !trimmed.contains(".."),
            "invalid session id `{id}`"
        );
        Ok(self.dir.join(format!("{trimmed}.jsonl")))
    }

    /// Create a lazy new session (written to disk on first message append).
    pub fn new_session(&self) -> anyhow::Result<SessionTree> {
        let seq = SESSION_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        // The timestamp is only cosmetic; pid + nanoseconds + a process-local
        // sequence keeps concurrent processes from selecting the same file in
        // the same millisecond.
        let id = format!(
            "session-{:x}-{:x}-{seq:04x}",
            now_nanos(),
            std::process::id()
        );
        let path = self.path_for(&id)?;
        let mut tree = SessionTree::open(path)?;
        tree.meta.id = id;
        Ok(tree)
    }

    /// Create a lazy new session tagged with the workspace it belongs to.
    pub fn new_session_in(&self, workspace: Option<&Path>) -> anyhow::Result<SessionTree> {
        let mut tree = self.new_session()?;
        if let Some(workspace) = workspace {
            let workspace = normalized_workspace_path(workspace).display().to_string();
            tree.update_meta(|meta| meta.workspace = Some(workspace))?;
        }
        Ok(tree)
    }

    /// Open an existing persisted session by id.
    pub fn open(&self, id: &str) -> anyhow::Result<SessionTree> {
        let path = self.path_for(id)?;
        anyhow::ensure!(path.exists(), "session `{id}` not found");
        SessionTree::open(path)
    }

    /// Open an existing session read-only (no write handle is taken).
    pub fn open_readonly(&self, id: &str) -> anyhow::Result<SessionTree> {
        let path = self.path_for(id)?;
        anyhow::ensure!(path.exists(), "session `{id}` not found");
        SessionTree::open_readonly(path)
    }

    /// Open a session and require it to belong to `workspace`.
    ///
    /// `None` is the ephemeral workspace. Sessions written by older versions
    /// without workspace metadata are treated as ephemeral.
    pub fn open_for_workspace(
        &self,
        id: &str,
        workspace: Option<&Path>,
    ) -> anyhow::Result<SessionTree> {
        let tree = self.open(id)?;
        anyhow::ensure!(
            tree.meta().parent.is_none(),
            "open child `{id}` through its parent"
        );
        anyhow::ensure!(
            session_workspace_matches(tree.meta().workspace.as_deref(), workspace),
            "session `{id}` belongs to a different workspace"
        );
        Ok(tree)
    }

    /// List persisted sessions sorted by most recently updated first.
    pub fn list(&self) -> anyhow::Result<Vec<SessionSummary>> {
        self.list_matching(|_| true)
    }

    /// List all top-level sessions (excluding child subagent sessions) across
    /// every workspace and standalone session.
    pub fn list_top_level(&self) -> anyhow::Result<Vec<SessionSummary>> {
        self.list_matching(|meta| meta.parent.is_none())
    }

    /// List child subagent sessions belonging to `parent_id`, most recently
    /// updated first, paired with their metadata (`completed_at_ms`, `agent`, `model`).
    pub fn list_children_with_meta(
        &self,
        parent_id: &str,
    ) -> anyhow::Result<Vec<(SessionSummary, SessionMeta)>> {
        let mut out = Vec::new();
        if self.dir.exists() {
            for entry in std::fs::read_dir(&self.dir)? {
                let Ok(entry) = entry else {
                    continue;
                };
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                    continue;
                }
                let Ok(tree) = SessionTree::open_readonly(&path) else {
                    continue;
                };
                if tree.meta().parent.as_deref() == Some(parent_id) {
                    out.push((tree.summary(), tree.meta().clone()));
                }
            }
        }
        out.sort_by(|a, b| {
            b.0.updated_at_ms
                .cmp(&a.0.updated_at_ms)
                .then_with(|| b.0.id.cmp(&a.0.id))
        });
        Ok(out)
    }

    fn list_matching(
        &self,
        include: impl Fn(&SessionMeta) -> bool,
    ) -> anyhow::Result<Vec<SessionSummary>> {
        let mut summaries = Vec::new();
        if self.dir.exists() {
            for entry in std::fs::read_dir(&self.dir)? {
                let Ok(entry) = entry else {
                    continue;
                };
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                    continue;
                }
                let Ok(tree) = SessionTree::open_readonly(&path) else {
                    continue;
                };
                if include(tree.meta()) {
                    summaries.push(tree.summary());
                }
            }
        }
        summaries.sort_by(|a, b| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| b.id.cmp(&a.id))
        });
        Ok(summaries)
    }

    /// List sessions belonging to one workspace.
    ///
    /// Session files remain in the single global store, but callers only see
    /// the branch that applies to their current tool workspace. `None` means
    /// the ephemeral workspace.
    pub fn list_for_workspace(
        &self,
        workspace: Option<&Path>,
    ) -> anyhow::Result<Vec<SessionSummary>> {
        self.list_matching(|meta| {
            meta.parent.is_none() && session_workspace_matches(meta.workspace.as_deref(), workspace)
        })
    }

    pub fn latest(&self) -> anyhow::Result<Option<SessionSummary>> {
        Ok(self.list()?.into_iter().next())
    }

    pub fn latest_for_workspace(
        &self,
        workspace: Option<&Path>,
    ) -> anyhow::Result<Option<SessionSummary>> {
        Ok(self.list_for_workspace(workspace)?.into_iter().next())
    }

    pub fn delete(&self, id: &str) -> anyhow::Result<bool> {
        let mut targets = BTreeSet::from([id.to_string()]);
        if self.dir.exists() {
            let mut children: Vec<(String, Option<String>)> = Vec::new();
            for entry in std::fs::read_dir(&self.dir)? {
                let Ok(entry) = entry else {
                    continue;
                };
                let path = entry.path();
                if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
                    continue;
                }
                if let Ok(tree) = SessionTree::open_readonly(&path) {
                    children.push((tree.id().to_string(), tree.meta().parent.clone()));
                }
            }
            loop {
                let before = targets.len();
                for (candidate, parent) in &children {
                    if parent
                        .as_deref()
                        .is_some_and(|parent| targets.contains(parent))
                    {
                        targets.insert(candidate.clone());
                    }
                }
                if targets.len() == before {
                    break;
                }
            }
        }
        let mut deleted = false;
        for target in targets {
            let path = self.path_for(&target)?;
            if path.exists() {
                std::fs::remove_file(path)?;
                deleted = true;
            }
            if self.dir == default_home().join("sessions") {
                let _ = std::fs::remove_dir_all(default_home().join("artifacts").join(&target));
            }
        }
        Ok(deleted)
    }

    pub fn rename(&self, id: &str, title: &str) -> anyhow::Result<SessionSummary> {
        let mut tree = self.open(id)?;
        let clean = title.trim().to_string();
        tree.update_meta(|meta| meta.title = clean)?;
        Ok(tree.summary())
    }

    /// Clone `source` (up to `up_to_node_id`, or current cursor) into an independent new session.
    pub fn fork_clone(
        &self,
        source: &SessionTree,
        up_to_node_id: Option<&str>,
        title_override: Option<&str>,
    ) -> anyhow::Result<SessionTree> {
        let leaf = match up_to_node_id {
            Some(id) => {
                anyhow::ensure!(source.node(id).is_some(), "unknown session node `{id}`");
                Some(id.to_string())
            }
            None => source.cursor().map(str::to_string),
        };

        self.clone_branch(source, leaf, title_override)
    }

    /// Copy the history preceding a question. Never rewind the workspace or replay tools.
    pub fn fork_before_turn(
        &self,
        source: &SessionTree,
        node_id: &str,
    ) -> anyhow::Result<(SessionTree, String)> {
        let turn = source
            .user_turns()
            .into_iter()
            .find(|turn| turn.node_id == node_id)
            .context("select a question on the active branch")?;
        let node = source
            .node(node_id)
            .context("question no longer available")?;
        let prompt = node
            .message
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        anyhow::ensure!(!prompt.trim().is_empty(), "retry requires a text prompt");
        let forked = self.clone_branch(source, turn.parent_id, None)?;
        Ok((forked, prompt))
    }

    fn clone_branch(
        &self,
        source: &SessionTree,
        leaf: Option<String>,
        title_override: Option<&str>,
    ) -> anyhow::Result<SessionTree> {
        let mut chain = Vec::new();
        let mut current = leaf;
        while let Some(id) = current {
            let Some(node) = source.node(&id) else {
                break;
            };
            chain.push(node.clone());
            current = node.parent.clone();
        }
        chain.reverse();

        let mut forked = self.new_session()?;
        let src_meta = source.meta().clone();
        let base_title = if !src_meta.title.is_empty() {
            src_meta.title.clone()
        } else {
            source.summary().title
        };
        let new_title = match title_override.map(str::trim).filter(|s| !s.is_empty()) {
            Some(t) => t.to_string(),
            None if base_title.ends_with(" (fork)") => base_title,
            None => format!("{base_title} (fork)"),
        };
        forked.update_meta(|m| {
            m.title = new_title;
            m.agent = src_meta.agent;
            m.model = src_meta.model;
            m.orch_enabled = src_meta.orch_enabled;
            m.planner = src_meta.planner;
            m.executor = src_meta.executor;
            m.mode = src_meta.mode;
            m.swarm_active = false;
            m.workspace = src_meta.workspace;
            m.discovered_tools = src_meta.discovered_tools;
        })?;

        for node in chain {
            let new_id = forked.append_with_model(node.message, node.model)?;
            if let Some(ckpt) = source.checkpoint_for(&node.id) {
                let mut cloned_ckpt = ckpt.clone();
                cloned_ckpt.user_node_id = new_id;
                forked.record_checkpoint(cloned_ckpt)?;
            }
        }
        Ok(forked)
    }
}

fn normalized_workspace_path(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn session_workspace_matches(recorded: Option<&str>, current: Option<&Path>) -> bool {
    match (recorded.filter(|s| !s.trim().is_empty()), current) {
        (None, None) => true,
        (Some(recorded), Some(current)) => {
            normalized_workspace_path(Path::new(recorded)) == normalized_workspace_path(current)
        }
        _ => false,
    }
}

fn extract_user_title(message: &Message) -> Option<String> {
    let mut text = String::new();
    for block in &message.content {
        if let ContentBlock::Text(chunk) = block {
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(chunk);
        }
    }
    let mut trimmed = text.trim();
    if trimmed.starts_with("<background_subagent_result") {
        return None;
    }
    if trimmed.is_empty()
        && message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::Image { .. }))
    {
        return Some("[image]".into());
    }
    if let Some(rest) = trimmed.strip_prefix("/plan ") {
        trimmed = rest.trim();
    }
    if trimmed.starts_with("<myriad_swarm_command")
        && let Some(idx) = trimmed.find("Goal:")
    {
        let after = &trimmed[idx + 5..];
        trimmed = after.lines().next().unwrap_or("").trim();
    }
    let clean = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.is_empty() {
        return None;
    }
    if clean.chars().count() <= 72 {
        Some(clean)
    } else {
        let head: String = clean.chars().take(71).collect();
        Some(format!("{head}…"))
    }
}

fn extract_message_preview(message: &Message) -> Option<String> {
    let mut text = String::new();
    for block in &message.content {
        if let ContentBlock::Text(chunk) = block {
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(chunk);
        }
    }
    let clean = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.is_empty() {
        return None;
    }
    if clean.chars().count() <= 120 {
        Some(clean)
    } else {
        let head: String = clean.chars().take(119).collect();
        Some(format!("{head}…"))
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::orchestrator::ModelSpec;
    use myriad_wire::Message;

    #[test]
    fn branching_keeps_old_branch() {
        let mut tree = SessionTree::in_memory();
        let root = tree.append(Message::user("first")).unwrap();
        tree.append(Message::assistant(vec![myriad_wire::ContentBlock::text(
            "answer",
        )]))
        .unwrap();
        assert_eq!(tree.active_history().len(), 2);

        tree.fork_to(&root).unwrap();
        tree.append(Message::user("second")).unwrap();
        let history = tree.active_history();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0], Message::user("first"));
        assert_eq!(history[1], Message::user("second"));
        // old branch still exists: root has two children
        assert_eq!(tree.children_of(Some(&root)).len(), 2);
        assert_eq!(tree.len(), 3);
    }

    #[test]
    fn persists_and_reloads_active_branch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions/s1.jsonl");
        let mut tree = SessionTree::open(&path).unwrap();
        let root = tree.append(Message::user("first")).unwrap();
        tree.append(Message::user("second")).unwrap();
        tree.fork_to(&root).unwrap();
        tree.append(Message::user("branch")).unwrap();
        drop(tree);

        let reopened = SessionTree::open(&path).unwrap();
        let history = reopened.active_history();
        assert_eq!(history.len(), 2);
        assert_eq!(history[1], Message::user("branch"));
        assert_eq!(reopened.len(), 3);
    }

    #[test]
    fn tolerates_truncated_final_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut tree = SessionTree::open(&path).unwrap();
        tree.append(Message::user("hi")).unwrap();
        drop(tree);
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(b"{\"type\":\"no").unwrap();
        drop(file);

        let before = std::fs::read(&path).unwrap();
        assert_eq!(SessionTree::open_readonly(&path).unwrap().len(), 1);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let mut reopened = SessionTree::open(&path).unwrap();
        assert_eq!(reopened.active_history().len(), 1);
        reopened.append(Message::user("next")).unwrap();
        drop(reopened);
        assert_eq!(SessionTree::open(&path).unwrap().len(), 2);
    }

    #[test]
    fn clear_resets_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut tree = SessionTree::open(&path).unwrap();
        tree.append(Message::user("hi")).unwrap();
        tree.clear().unwrap();
        assert!(tree.active_history().is_empty());
        drop(tree);

        let reopened = SessionTree::open(&path).unwrap();
        assert!(reopened.active_history().is_empty());
    }

    #[test]
    fn lazy_session_skips_disk_until_first_write() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let mut tree = store.new_session().unwrap();
        let path = tree.path().unwrap().to_path_buf();
        assert!(!path.exists());
        tree.update_meta(|m| m.orch_enabled = true).unwrap();
        assert!(!path.exists());
        tree.append(Message::user("hello world")).unwrap();
        assert!(path.exists());
    }

    #[test]
    fn session_store_list_rename_delete() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let mut s1 = store.new_session().unwrap();
        let id1 = s1.id().to_string();
        s1.append(Message::user("first task")).unwrap();
        let mut s2 = store.new_session().unwrap();
        let id2 = s2.id().to_string();
        s2.append(Message::user("second task")).unwrap();

        let list = store.list().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, id2);
        assert_eq!(list[1].id, id1);

        let renamed = store.rename(&id1, "Custom Auth Review").unwrap();
        assert_eq!(renamed.title, "Custom Auth Review");
        assert!(store.delete(&id2).unwrap());
        assert!(!store.delete(&id2).unwrap());
        let after = store.list().unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].title, "Custom Auth Review");
    }

    #[test]
    fn meta_persists_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let mut tree = store.new_session().unwrap();
        let id = tree.id().to_string();
        tree.update_meta(|m| {
            m.orch_enabled = true;
            m.planner = Some(ModelSpec::new("claude-opus-4-6"));
            m.executor = Some(ModelSpec::new("deepseek-chat"));
            m.swarm_active = true;
        })
        .unwrap();
        tree.append(Message::user("/plan audit auth")).unwrap();
        drop(tree);

        let reopened = store.open(&id).unwrap();
        assert!(reopened.meta().orch_enabled);
        assert_eq!(
            reopened.meta().planner.as_ref().map(|s| s.model.as_str()),
            Some("claude-opus-4-6")
        );
        assert_eq!(
            reopened.meta().executor.as_ref().map(|s| s.model.as_str()),
            Some("deepseek-chat")
        );
        assert!(reopened.meta().swarm_active);
        assert_eq!(reopened.meta().title, "audit auth");
    }

    #[test]
    fn legacy_jsonl_synthesizes_title() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy-1.jsonl");
        let legacy_node = r#"{"type":"node","id":"n1","parent":null,"timestamp_ms":1000,"message":{"role":"user","content":[{"type":"text","text":"Fix the bug in parser"}]}}"#;
        std::fs::write(&path, format!("{legacy_node}\n")).unwrap();

        let tree = SessionTree::open_readonly(&path).unwrap();
        let summary = tree.summary();
        assert_eq!(summary.id, "legacy-1");
        assert_eq!(summary.title, "Fix the bug in parser");
        assert_eq!(summary.created_at_ms, 1000);
    }

    #[test]
    fn fork_clone_creates_independent_session_up_to_node() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let mut src = store.new_session().unwrap();
        src.update_meta(|m| {
            m.orch_enabled = true;
            m.planner = Some(ModelSpec::new("claude-opus-4-6"));
        })
        .unwrap();
        let u1 = src.append(Message::user("first turn")).unwrap();
        src.append(Message::assistant(vec![ContentBlock::text("reply 1")]))
            .unwrap();
        let u2 = src.append(Message::user("second turn\n保留原文")).unwrap();

        let forked = store.fork_clone(&src, Some(&u1), None).unwrap();
        assert_ne!(forked.id(), src.id());
        assert_eq!(forked.active_history().len(), 1);
        assert!(forked.meta().orch_enabled);
        assert_eq!(forked.meta().title, "first turn (fork)");
        assert_eq!(store.list().unwrap().len(), 2);

        let (empty, first) = store.fork_before_turn(&src, &u1).unwrap();
        assert!(empty.active_history().is_empty());
        assert_eq!(first, "first turn");
        let (before, prompt) = store.fork_before_turn(&src, &u2).unwrap();
        assert_eq!(before.active_history().len(), 2);
        assert_eq!(prompt, "second turn\n保留原文");
        assert_eq!(src.active_history().len(), 3);
        assert!(store.fork_before_turn(&src, "missing").is_err());
    }

    #[test]
    fn workspace_is_recorded_in_meta_and_summary() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let workspace = dir.path().join("project");
        let mut tree = store.new_session_in(Some(&workspace)).unwrap();
        let id = tree.id().to_string();
        tree.append(Message::user("do work")).unwrap();
        drop(tree);

        let summary = store
            .list()
            .unwrap()
            .into_iter()
            .find(|s| s.id == id)
            .unwrap();
        assert_eq!(
            summary.workspace.as_deref(),
            Some(workspace.display().to_string().as_str())
        );
        let reopened = store.open(&id).unwrap();
        assert_eq!(reopened.meta().workspace, summary.workspace);
    }

    #[test]
    fn ephemeral_workspaces_are_unique_and_carry_the_pid() {
        let first = ephemeral_workspace();
        let second = ephemeral_workspace();
        assert_ne!(first, second);
        let pid = std::process::id().to_string();
        for dir in [&first, &second] {
            let name = dir.file_name().unwrap().to_str().unwrap();
            assert!(name.starts_with("myriad-"), "{name}");
            assert!(name.contains(&pid), "{name} must contain pid {pid}");
            assert!(dir.is_dir());
        }
    }

    #[test]
    fn global_store_is_under_myriad_home() {
        let store = SessionStore::global();
        assert_eq!(store.dir(), default_home().join("sessions"));
    }

    #[test]
    fn workspace_session_is_flushed_and_scoped() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let workspace = dir.path().join("project");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut tree = store.new_session_in(Some(&workspace)).unwrap();
        let id = tree.id().to_string();
        tree.flush_meta().unwrap();
        assert!(store.path_for(&id).unwrap().exists());
        assert_eq!(store.list().unwrap().len(), 1);
        assert_eq!(store.list_for_workspace(Some(&workspace)).unwrap().len(), 1);
        assert!(store.list_for_workspace(None).unwrap().is_empty());
        assert!(store.open_for_workspace(&id, Some(&workspace)).is_ok());
        assert!(store.open_for_workspace(&id, None).is_err());

        let mut child = store.new_session().unwrap();
        child
            .update_meta(|meta| meta.parent = Some(id.clone()))
            .unwrap();
        child.append(Message::user("follow up")).unwrap();
        assert_eq!(store.list().unwrap().len(), 2);
        assert!(store.latest_for_workspace(None).unwrap().is_none());
        assert!(store.open_for_workspace(child.id(), None).is_err());
        assert!(store.open_readonly(child.id()).is_ok());
    }

    #[test]
    fn checkpoints_persist_and_expose_user_turns() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let mut tree = store.new_session().unwrap();
        let sid = tree.id().to_string();
        let u1 = tree.append(Message::user("edit main.rs")).unwrap();
        tree.record_checkpoint(TurnCheckpoint {
            user_node_id: u1.clone(),
            timestamp_ms: 1234,
            git_tree: Some("deadbeef".into()),
            files: vec![FileBackup {
                rel_path: "src/main.rs".into(),
                backup: None,
            }],
            ..TurnCheckpoint::default()
        })
        .unwrap();
        drop(tree);

        let reopened = store.open(&sid).unwrap();
        let turns = reopened.user_turns();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].index, 1);
        assert_eq!(turns[0].prompt, "edit main.rs");
        assert_eq!(turns[0].files_changed, 1);
        assert!(turns[0].has_git_tree);
    }
}

#[test]
fn turn_context_tracks_successful_files_and_resets_at_turn_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let mut tree = SessionTree::open(&dir.path().join("session.jsonl")).unwrap();
    for (name, failed) in [("Read", false), ("Write", true), ("Edit", false)] {
        tree.append(Message::user("question")).unwrap();
        tree.append(Message::assistant(vec![ContentBlock::ToolCall(
            myriad_wire::ToolCall {
                id: "same".into(),
                name: name.into(),
                arguments: serde_json::json!({"path": "src/main.rs"}),
            },
        )]))
        .unwrap();
        tree.append(Message::new(
            Role::Tool,
            vec![ContentBlock::ToolResult(myriad_wire::ToolResult {
                tool_call_id: "same".into(),
                is_error: failed,
                content: String::new(),
            })],
        ))
        .unwrap();
    }
    tree.append(Message::user("patch it")).unwrap();
    tree.append(Message::assistant(vec![ContentBlock::ToolCall(
        myriad_wire::ToolCall {
            id: "p1".into(),
            name: "apply_patch".into(),
            arguments: serde_json::json!({
                "patch": "*** Begin Patch\n*** Update File: src/lib.rs\n*** Add File: src/new.rs\n*** End Patch"
            }),
        },
    )]))
    .unwrap();
    tree.append(Message::new(
        Role::Tool,
        vec![ContentBlock::ToolResult(myriad_wire::ToolResult {
            tool_call_id: "p1".into(),
            is_error: false,
            content: String::new(),
        })],
    ))
    .unwrap();
    tree.append(Message::user(
        "<background_subagent_result>internal</background_subagent_result>",
    ))
    .unwrap();
    let turns = tree.user_turns();
    assert_eq!(turns.len(), 4);
    assert_eq!(turns[0].context.files, ["Read  src/main.rs"]);
    assert!(turns[1].context.files.is_empty());
    assert_eq!(
        turns[1].context.suggestion.as_ref().unwrap().0,
        "Check failure"
    );
    assert_eq!(turns[2].context.files, ["Edit  src/main.rs"]);
    assert_eq!(
        turns[2].context.suggestion.as_ref().unwrap().0,
        "Verify changes"
    );
    assert_eq!(
        turns[3].context.files,
        ["Write  src/new.rs", "Edit  src/lib.rs"]
    );
    assert_eq!(
        turns[3].context.suggestion.as_ref().unwrap().0,
        "Verify changes"
    );
}

#[test]
fn pending_tools_reconcile_once_across_reopens() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let mut tree = SessionTree::open(&path).unwrap();
    tree.append(Message::assistant(
        ["one", "two"]
            .into_iter()
            .map(|id| {
                ContentBlock::ToolCall(myriad_wire::ToolCall {
                    id: id.into(),
                    name: "Write".into(),
                    arguments: serde_json::json!({}),
                })
            })
            .collect(),
    ))
    .unwrap();
    drop(tree);
    let mut tree = SessionTree::open(&path).unwrap();
    assert_eq!(tree.reconcile_pending_calls().unwrap(), 2);
    drop(tree);
    let mut tree = SessionTree::open(&path).unwrap();
    assert_eq!(tree.reconcile_pending_calls().unwrap(), 0);
    assert_eq!(tree.active_history().len(), 2);
}
