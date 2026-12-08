//! Branching, append-only JSONL session tree.
//!
//! Every message is a node with an optional parent. The cursor marks the
//! active leaf; appending from a cursor that is not a leaf starts a new
//! branch (fork). The file is append-only: node lines plus cursor markers,
//! so a session can be replayed, rewound and resumed after a crash.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use myriad_tools::FileBackup;
use myriad_wire::{ContentBlock, Message, Role};
use serde::{Deserialize, Serialize};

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
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub orch_enabled: bool,
    #[serde(default)]
    pub planner: Option<String>,
    #[serde(default)]
    pub executor: Option<String>,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub swarm_active: bool,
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
    pub model: Option<String>,
    pub orch_enabled: bool,
    pub planner: Option<String>,
    pub executor: Option<String>,
    pub mode: Option<String>,
    pub swarm_active: bool,
}

/// One stored message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Node {
    pub id: String,
    pub parent: Option<String>,
    pub timestamp_ms: u64,
    pub message: Message,
}

/// Per-turn workspace snapshot linked to a user message node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnCheckpoint {
    pub user_node_id: String,
    pub timestamp_ms: u64,
    #[serde(default)]
    pub git_tree: Option<String>,
    #[serde(default)]
    pub files: Vec<FileBackup>,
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
    pub files_changed: usize,
    pub has_git_tree: bool,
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
    },
    /// Moves the active cursor (fork, rewind, or `id: null` to reset).
    Cursor { id: Option<String> },
    /// Updates session-level metadata (title, agent, /orch, /swarm).
    Meta { meta: SessionMeta },
    /// Records workspace file/git checkpoint before a user turn.
    Checkpoint { checkpoint: TurnCheckpoint },
}

/// A persistent conversation tree.
pub struct SessionTree {
    nodes: BTreeMap<String, Node>,
    checkpoints: BTreeMap<String, TurnCheckpoint>,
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
            let content = std::fs::read_to_string(&path)?;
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
                    } => {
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
                            },
                        );
                    }
                    LogEntry::Cursor { id } => cursor = id,
                    LogEntry::Meta { meta: next_meta } => meta = next_meta,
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
                cursor,
                file: None,
                path: Some(path),
                meta,
                meta_dirty: false,
                seq: 0,
            })
        }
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
                meta: self.meta.clone(),
            })?;
            self.meta_dirty = false;
        } else {
            self.meta_dirty = true;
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

    /// Append a message as a child of the cursor and advance it.
    pub fn append(&mut self, message: Message) -> anyhow::Result<String> {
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
        };
        self.nodes.insert(id.clone(), node.clone());
        self.cursor = Some(id.clone());
        self.write_entry(&LogEntry::Node {
            id: id.clone(),
            parent,
            timestamp_ms,
            message: node.message,
        })?;
        if self.meta_dirty {
            self.write_entry(&LogEntry::Meta {
                meta: self.meta.clone(),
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
                }
                let ckpt = self.checkpoints.get(id);
                turns.push(TurnView {
                    node_id: id.clone(),
                    parent_id: node.parent.clone(),
                    reply_node_id: None,
                    index: turns.len() + 1,
                    prompt,
                    timestamp_ms: node.timestamp_ms,
                    files_changed: ckpt.map(|c| c.files.len()).unwrap_or(0),
                    has_git_tree: ckpt.and_then(|c| c.git_tree.as_ref()).is_some(),
                });
            }
            prev_id = Some(id.clone());
        }
        if let Some(last_turn) = turns.last_mut() {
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
        self.write_entry(&LogEntry::Cursor {
            id: Some(id.to_string()),
        })
    }

    /// Reset the cursor; the next append starts a new root.
    pub fn clear(&mut self) -> anyhow::Result<()> {
        self.cursor = None;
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
            serde_json::to_writer(&mut *file, entry)?;
            file.write_all(b"\n")?;
            file.flush()?;
        }
        Ok(())
    }
}

/// Workspace-scoped session repository (`<workspace>/.myriad/sessions`).
#[derive(Debug, Clone)]
pub struct SessionStore {
    dir: PathBuf,
}

impl SessionStore {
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
        let stamp = now_ms();
        let seq = SESSION_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let id = format!("session-{stamp}-{seq:04x}");
        let path = self.path_for(&id)?;
        let mut tree = SessionTree::open(path)?;
        tree.meta.id = id;
        Ok(tree)
    }

    /// Open an existing persisted session by id.
    pub fn open(&self, id: &str) -> anyhow::Result<SessionTree> {
        let path = self.path_for(id)?;
        anyhow::ensure!(path.exists(), "session `{id}` not found");
        SessionTree::open(path)
    }

    /// List persisted sessions sorted by most recently updated first.
    pub fn list(&self) -> anyhow::Result<Vec<SessionSummary>> {
        if !self.dir.exists() {
            return Ok(Vec::new());
        }
        let mut summaries = Vec::new();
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
            if tree.is_empty() && tree.meta().title.is_empty() {
                continue;
            }
            summaries.push(tree.summary());
        }
        summaries.sort_by(|a, b| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| b.id.cmp(&a.id))
        });
        Ok(summaries)
    }

    pub fn latest(&self) -> anyhow::Result<Option<SessionSummary>> {
        Ok(self.list()?.into_iter().next())
    }

    pub fn delete(&self, id: &str) -> anyhow::Result<bool> {
        let path = self.path_for(id)?;
        if !path.exists() {
            return Ok(false);
        }
        std::fs::remove_file(path)?;
        Ok(true)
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
        })?;

        for node in chain {
            let new_id = forked.append(node.message)?;
            if let Some(ckpt) = source.checkpoint_for(&node.id) {
                let mut cloned_ckpt = ckpt.clone();
                cloned_ckpt.user_node_id = new_id;
                forked.record_checkpoint(cloned_ckpt)?;
            }
        }
        Ok(forked)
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

        let reopened = SessionTree::open(&path).unwrap();
        assert_eq!(reopened.active_history().len(), 1);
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
        let store = SessionStore::for_workspace(dir.path());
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
        let store = SessionStore::for_workspace(dir.path());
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
        let store = SessionStore::for_workspace(dir.path());
        let mut tree = store.new_session().unwrap();
        let id = tree.id().to_string();
        tree.update_meta(|m| {
            m.orch_enabled = true;
            m.planner = Some("claude-opus-4-6".into());
            m.executor = Some("deepseek-chat".into());
            m.swarm_active = true;
        })
        .unwrap();
        tree.append(Message::user("/plan audit auth")).unwrap();
        drop(tree);

        let reopened = store.open(&id).unwrap();
        assert!(reopened.meta().orch_enabled);
        assert_eq!(reopened.meta().planner.as_deref(), Some("claude-opus-4-6"));
        assert_eq!(reopened.meta().executor.as_deref(), Some("deepseek-chat"));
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
        let store = SessionStore::for_workspace(dir.path());
        let mut src = store.new_session().unwrap();
        src.update_meta(|m| {
            m.orch_enabled = true;
            m.planner = Some("claude-opus-4-6".into());
        })
        .unwrap();
        let u1 = src.append(Message::user("first turn")).unwrap();
        src.append(Message::assistant(vec![ContentBlock::text("reply 1")]))
            .unwrap();
        let _u2 = src.append(Message::user("second turn")).unwrap();

        let forked = store.fork_clone(&src, Some(&u1), None).unwrap();
        assert_ne!(forked.id(), src.id());
        assert_eq!(forked.active_history().len(), 1);
        assert!(forked.meta().orch_enabled);
        assert_eq!(forked.meta().title, "first turn (fork)");
        assert_eq!(store.list().unwrap().len(), 2);
    }

    #[test]
    fn checkpoints_persist_and_expose_user_turns() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::for_workspace(dir.path());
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
