//! Adapter that runs a real [`Agent`](myriad_core::agent::Agent) as a swarm
//! worker: kill cancels the in-flight turn, steer is applied at turn
//! boundaries (drained between turns).

use anyhow::bail;
use myriad_core::agent::{Agent, AgentEvent};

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
            let log_handle = log.clone();
            let turn = self.agent.run_turn(prompt, move |event| {
                if let AgentEvent::TextDelta(text) = event {
                    log_handle.push(text);
                }
            });
            let outcome = tokio::select! {
                result = turn => result?,
                _ = kill.changed() => bail!("worker killed"),
            };
            let last_text = outcome.text;

            let mut next = None;
            while let Ok(envelope) = mailbox.try_recv() {
                if envelope.kind == MessageKind::Steer {
                    next = Some(envelope.content);
                }
            }
            match next {
                Some(instruction) => prompt = format!("Steering instruction: {instruction}"),
                None => return Ok(last_text),
            }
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
}
