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
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use myriad_wire::Message;
use serde::{Deserialize, Serialize};

/// One stored message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Node {
    pub id: String,
    pub parent: Option<String>,
    pub timestamp_ms: u64,
    pub message: Message,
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
}

/// A persistent conversation tree.
pub struct SessionTree {
    nodes: BTreeMap<String, Node>,
    cursor: Option<String>,
    file: Option<File>,
    path: Option<PathBuf>,
    seq: u64,
}

impl SessionTree {
    /// Ephemeral tree (tests, one-shot runs).
    pub fn in_memory() -> Self {
        Self {
            nodes: BTreeMap::new(),
            cursor: None,
            file: None,
            path: None,
            seq: 0,
        }
    }

    /// Open (or create) a session file, replaying it when present.
    pub fn open(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut nodes = BTreeMap::new();
        // Replay in order: the last node or cursor marker wins.
        let mut cursor: Option<String> = None;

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
                }
            }
        }

        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        Ok(Self {
            nodes,
            cursor,
            file: Some(file),
            path: Some(path),
            seq: 0,
        })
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
        Ok(id)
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
        if let Some(file) = &mut self.file {
            serde_json::to_writer(&mut *file, entry)?;
            file.write_all(b"\n")?;
            file.flush()?;
        }
        Ok(())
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
}
