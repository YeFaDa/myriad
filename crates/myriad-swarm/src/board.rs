//! Swarm Board: monotonic, cursor-based event log for incremental clients.

use std::sync::Mutex;

use serde::{Deserialize, Serialize};

/// One board event with a strictly increasing sequence number.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardEvent {
    pub seq: u64,
    pub kind: String,
    pub task_id: Option<String>,
    pub message: String,
}

/// Append-only in-memory board.
#[derive(Debug, Default)]
pub struct Board {
    events: Mutex<Vec<BoardEvent>>,
}

impl Board {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append an event and return its sequence number.
    pub fn publish(&self, kind: &str, task_id: Option<&str>, message: impl Into<String>) -> u64 {
        let mut events = self.events.lock().unwrap();
        let seq = events.last().map(|event| event.seq + 1).unwrap_or(1);
        events.push(BoardEvent {
            seq,
            kind: kind.to_string(),
            task_id: task_id.map(str::to_string),
            message: message.into(),
        });
        seq
    }

    /// Events strictly after `since` (the attach/resume cursor).
    pub fn delta(&self, since: u64) -> Vec<BoardEvent> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| event.seq > since)
            .cloned()
            .collect()
    }

    pub fn snapshot(&self) -> Vec<BoardEvent> {
        self.events.lock().unwrap().clone()
    }

    pub fn cursor(&self) -> u64 {
        self.events
            .lock()
            .unwrap()
            .last()
            .map(|event| event.seq)
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delta_uses_monotonic_cursor() {
        let board = Board::new();
        assert_eq!(board.publish("task.added", Some("a"), "first"), 1);
        assert_eq!(board.publish("worker.spawned", Some("a"), "worker"), 2);
        assert_eq!(board.cursor(), 2);
        assert_eq!(board.delta(0).len(), 2);
        assert_eq!(board.delta(1).len(), 1);
        assert_eq!(board.delta(2).len(), 0);
    }
}
