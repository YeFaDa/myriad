//! Reactive mailbox: asynchronous worker messaging with single-point steer.

use std::collections::HashMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// Kind of mailbox traffic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageKind {
    /// Normal asynchronous message.
    Message,
    /// Interrupt-style steering instruction for one worker.
    Steer,
}

/// One message delivered through the mailbox.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Envelope {
    pub from: String,
    /// `None` broadcasts to every registered worker.
    pub to: Option<String>,
    pub kind: MessageKind,
    pub content: String,
    pub timestamp_ms: u64,
}

/// Registry of worker inboxes.
#[derive(Default)]
pub struct Mailbox {
    inboxes: Mutex<HashMap<String, UnboundedSender<Envelope>>>,
    /// Nuclear family: child -> parent.
    parents: Mutex<HashMap<String, String>>,
}

impl Mailbox {
    pub fn new() -> Self {
        Self::default()
    }

    /// Create (or replace) the inbox for `worker`.
    ///
    /// The inbox is unbounded on purpose: workers drain their mailbox only
    /// between turns, so a bounded channel silently dropped steers issued
    /// during a long turn (`try_send` on a full queue returned 0, which
    /// callers misread as "no such worker"). Senders are the local lead
    /// only, so the queue is bounded in practice by steer count per turn.
    pub fn register(&self, worker: &str) -> UnboundedReceiver<Envelope> {
        let (tx, rx) = unbounded_channel();
        self.inboxes.lock().unwrap().insert(worker.to_string(), tx);
        rx
    }

    pub fn unregister(&self, worker: &str) {
        self.inboxes.lock().unwrap().remove(worker);
        self.parents.lock().unwrap().remove(worker);
    }

    /// Declare `child` as a child of `parent` (nuclear family topology).
    pub fn set_parent(&self, child: &str, parent: &str) {
        self.parents
            .lock()
            .unwrap()
            .insert(child.to_string(), parent.to_string());
    }

    /// Only parent/child and siblings sharing a parent may talk.
    fn allowed(&self, from: &str, to: &str) -> bool {
        if from == to {
            return false;
        }
        let parents = self.parents.lock().unwrap();
        let from_parent = parents.get(from);
        let to_parent = parents.get(to);
        from_parent.is_some_and(|parent| parent == to)
            || to_parent.is_some_and(|parent| parent == from)
            || (from_parent.is_some() && from_parent == to_parent)
    }

    pub fn workers(&self) -> Vec<String> {
        self.inboxes.lock().unwrap().keys().cloned().collect()
    }

    /// Deliver a message; returns how many inboxes accepted it.
    pub fn send(
        &self,
        from: &str,
        to: Option<&str>,
        kind: MessageKind,
        content: impl Into<String>,
    ) -> usize {
        let envelope = Envelope {
            from: from.to_string(),
            to: to.map(str::to_string),
            kind,
            content: content.into(),
            timestamp_ms: now_ms(),
        };
        let inboxes = self.inboxes.lock().unwrap();
        match to {
            Some(worker) => inboxes
                .get(worker)
                .filter(|_| self.allowed(from, worker))
                .and_then(|tx| tx.send(envelope).ok())
                .map(|_| 1)
                .unwrap_or(0),
            None => inboxes
                .iter()
                .filter(|(worker, _)| self.allowed(from, worker))
                .filter(|(_, tx)| tx.send(envelope.clone()).is_ok())
                .count(),
        }
    }

    /// Single-point interrupt: steer exactly one running worker.
    pub fn steer(&self, worker: &str, from: &str, instruction: impl Into<String>) -> usize {
        self.send(from, Some(worker), MessageKind::Steer, instruction)
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn targeted_broadcast_and_steer() {
        let mailbox = Mailbox::new();
        let mut alice = mailbox.register("alice");
        let mut bob = mailbox.register("bob");
        mailbox.set_parent("alice", "lead");
        mailbox.set_parent("bob", "lead");
        let _stranger = mailbox.register("stranger");

        assert_eq!(
            mailbox.send("lead", Some("alice"), MessageKind::Message, "hi"),
            1
        );
        let envelope = alice.recv().await.unwrap();
        assert_eq!(envelope.content, "hi");
        assert!(bob.try_recv().is_err());

        // Broadcast goes to the sender's nuclear family only.
        assert_eq!(mailbox.send("lead", None, MessageKind::Message, "all"), 2);
        assert_eq!(
            mailbox.send("lead", Some("stranger"), MessageKind::Message, "no"),
            0
        );
        assert!(alice.recv().await.is_some());
        assert!(bob.recv().await.is_some());

        assert_eq!(mailbox.steer("bob", "lead", "stop and re-check"), 1);
        let steer = bob.recv().await.unwrap();
        assert_eq!(steer.kind, MessageKind::Steer);
        assert_eq!(steer.content, "stop and re-check");

        mailbox.unregister("bob");
        assert_eq!(mailbox.steer("bob", "lead", "gone"), 0);
    }
}
