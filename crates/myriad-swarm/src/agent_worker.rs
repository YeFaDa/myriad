//! Adapter that runs a real [`Agent`](myriad_core::agent::Agent) as a swarm
//! worker: steer interrupts even while waiting for the first provider token.

use anyhow::bail;
use myriad_core::agent::{Agent, AgentEvent};
use tokio::sync::watch;

use crate::mailbox::MessageKind;
use crate::runtime::WorkerContext;

/// Drives one agent inside a worker context.
pub struct AgentWorker {
    pub agent: Agent,
}

impl AgentWorker {
    pub fn new(agent: Agent) -> Self {
        Self { agent }
    }

    /// Run `prompt`, then keep consuming steering instructions until the
    /// mailbox is quiet. A kill signal drops the in-flight turn future.
    pub async fn run(
        mut self,
        ctx: WorkerContext,
        prompt: impl Into<String>,
    ) -> anyhow::Result<String> {
        let WorkerContext {
            mut mailbox,
            mut kill,
            mut pause,
            model,
            log,
            ..
        } = ctx;
        let mut prompt = prompt.into();

        loop {
            // Pause guard: wait for resume or kill before each turn.
            while *pause.borrow() {
                tokio::select! {
                    _ = pause.changed() => {}
                    _ = kill.changed() => bail!("worker killed"),
                }
            }
            // Model hot-swap: applied between turns.
            let requested_model = model.borrow().clone();
            if !requested_model.is_empty() && requested_model != self.agent.model() {
                self.agent.set_model(requested_model);
            }
            let (cancel_tx, cancel_rx) = watch::channel(0u64);
            self.agent.set_cancel(Some(cancel_rx));
            let log_handle = log.clone();
            let turn = self.agent.run_turn(prompt, move |event| {
                if let AgentEvent::TextDelta(text) = event {
                    log_handle.push(text);
                }
            });
            tokio::pin!(turn);
            let mut inbox_messages = Vec::new();
            let outcome = loop {
                tokio::select! {
                    biased;
                    _ = kill.changed() => bail!("worker killed"),
                    result = &mut turn => break result?,
                    Some(envelope) = mailbox.recv() => {
                        inbox_messages.push(envelope);
                        cancel_tx.send_modify(|n| *n = n.wrapping_add(1));
                    }
                }
            };
            let last_text = outcome.text;

            while let Ok(envelope) = mailbox.try_recv() {
                inbox_messages.push(envelope);
            }
            let mut next = Vec::new();
            for envelope in inbox_messages {
                if matches!(envelope.kind, MessageKind::Steer | MessageKind::Message) {
                    next.push(envelope.content);
                }
            }
            if next.is_empty() {
                if let myriad_wire::StopReason::Other(reason) = &outcome.stop_reason
                    && reason != "interrupted"
                {
                    log.push(format!("[stopped early: {reason}]\n"));
                    bail!("worker stopped early: {reason}");
                }
                return Ok(last_text);
            }
            prompt = format!("Steering instruction: {}", next.join("\n"));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use myriad_core::agent::AgentOptions;
    use myriad_tools::{ToolContext, ToolRegistry};
    use myriad_wire::{
        ChatRequest, EventStream, Provider, Result as WireResult, StreamEvent, Usage,
    };
    use tokio::sync::watch;

    use super::*;
    use crate::mailbox::Mailbox;
    use crate::worktree::Worktree;

    struct Scripted {
        scripts: Mutex<VecDeque<Vec<StreamEvent>>>,
        requests: Mutex<Vec<ChatRequest>>,
    }

    struct BlockingSteerProvider {
        started: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    }

    #[async_trait]
    impl Provider for BlockingSteerProvider {
        fn name(&self) -> &str {
            "blocking-steer"
        }

        async fn stream(&self, _request: ChatRequest) -> WireResult<EventStream> {
            let started = self.started.lock().unwrap().take();
            if let Some(tx) = started {
                tx.send(()).unwrap();
                std::future::pending().await
            } else {
                Ok(Box::pin(futures_util::stream::iter(
                    text("steered").into_iter().map(Ok),
                )))
            }
        }
    }

    #[async_trait]
    impl Provider for Scripted {
        fn name(&self) -> &str {
            "scripted"
        }
        async fn stream(&self, request: ChatRequest) -> WireResult<EventStream> {
            self.requests.lock().unwrap().push(request);
            let events = self.scripts.lock().unwrap().pop_front().unwrap_or_default();
            Ok(Box::pin(futures_util::stream::iter(
                events.into_iter().map(Ok),
            )))
        }
    }

    fn text(text: &str) -> Vec<StreamEvent> {
        vec![
            StreamEvent::TextDelta { text: text.into() },
            StreamEvent::Done {
                stop_reason: myriad_wire::StopReason::EndTurn,
                usage: Usage::default(),
            },
        ]
    }

    #[tokio::test]
    async fn agent_runs_and_applies_steer_between_turns() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(Scripted {
            scripts: Mutex::new(vec![text("first"), text("second")].into()),
            requests: Mutex::new(Vec::new()),
        });
        let agent = Agent::new(
            provider.clone(),
            ToolRegistry::core(),
            ToolContext::new(dir.path()),
            AgentOptions::new("test-model"),
        );
        let mailbox = Mailbox::new();
        let inbox = mailbox.register("worker-1");
        mailbox.set_parent("worker-1", "lead");
        mailbox.steer("worker-1", "lead", "be brief");
        let (_kill_tx, kill_rx) = watch::channel(false);
        let (_pause_tx, pause_rx) = watch::channel(false);
        let (_model_tx, model_rx) = watch::channel(String::new());
        let ctx = WorkerContext {
            task_id: "t".into(),
            worktree: Worktree {
                path: dir.path().to_path_buf(),
                branch: "w".into(),
            },
            mailbox: inbox,
            kill: kill_rx,
            pause: pause_rx,
            model: model_rx,
            log: crate::runtime::WorkerLog::default(),
        };

        let result = AgentWorker::new(agent).run(ctx, "start").await.unwrap();
        assert_eq!(result, "second");
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let second = format!("{:?}", requests[1].messages);
        assert!(
            second.contains("Steering instruction: be brief"),
            "{second}"
        );
    }

    #[tokio::test]
    async fn steer_interrupts_the_in_flight_turn() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let provider = Arc::new(BlockingSteerProvider {
            started: Mutex::new(Some(tx)),
        });
        let agent = Agent::new(
            provider,
            ToolRegistry::core(),
            ToolContext::new(dir.path()),
            AgentOptions::new("test-model"),
        );
        let mailbox = Mailbox::new();
        let inbox = mailbox.register("worker-1");
        mailbox.set_parent("worker-1", "lead");
        let (_kill_tx, kill_rx) = watch::channel(false);
        let (_pause_tx, pause_rx) = watch::channel(false);
        let (_model_tx, model_rx) = watch::channel(String::new());
        let ctx = WorkerContext {
            task_id: "t".into(),
            worktree: Worktree {
                path: dir.path().to_path_buf(),
                branch: "w".into(),
            },
            mailbox: inbox,
            kill: kill_rx,
            pause: pause_rx,
            model: model_rx,
            log: crate::runtime::WorkerLog::default(),
        };

        let task = tokio::spawn(AgentWorker::new(agent).run(ctx, "start"));
        rx.await.unwrap();
        assert_eq!(mailbox.steer("worker-1", "lead", "change direction"), 1);
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(3), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            "steered"
        );
    }
}
