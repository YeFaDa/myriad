//! Vertical orchestrator: Plan <-> Execute dual mode with hard guardrails.
//!
//! Modes:
//! - [`Mode::Plan`]: read-only investigation; only whitelisted tools run.
//! - [`Mode::Execute`]: full tool access, bounded by the step budget.
//!
//! Guardrails are enforced in code, never by prompt text:
//! 1. execute steps per plan are capped;
//! 2. consecutive failures force a return to Plan mode;
//! 3. Plan mode is read-only at the tool-dispatch layer.

use std::fmt;

use crate::agent::{Agent, AgentEvent, TurnOutcome};

/// Orchestration mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Plan,
    Execute,
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Mode::Plan => f.write_str("plan"),
            Mode::Execute => f.write_str("execute"),
        }
    }
}

/// Hard limits enforced by the orchestrator.
#[derive(Debug, Clone)]
pub struct Guardrails {
    /// Maximum execute steps per plan.
    pub max_steps: usize,
    /// Consecutive failures before falling back to Plan mode.
    pub max_consecutive_failures: usize,
    /// Tools allowed in Plan mode.
    pub read_only_tools: Vec<String>,
}

impl Default for Guardrails {
    fn default() -> Self {
        Self {
            max_steps: 32,
            max_consecutive_failures: 2,
            read_only_tools: vec!["Read".into(), "Grep".into(), "Glob".into()],
        }
    }
}

/// Errors raised or wrapped by the orchestrator.
#[derive(Debug, thiserror::Error)]
pub enum OrchestratorError {
    #[error("execute step limit reached ({max}); switched back to plan mode")]
    StepLimit { max: usize },
    #[error("consecutive failure limit reached ({failures}); switched back to plan mode: {last}")]
    FailureLimit { failures: usize, last: String },
    #[error(transparent)]
    Agent(#[from] anyhow::Error),
}

/// Drives an [`Agent`] through Plan and Execute phases.
pub struct Orchestrator {
    agent: Agent,
    mode: Mode,
    guardrails: Guardrails,
    steps: usize,
    consecutive_failures: usize,
}

impl Orchestrator {
    pub fn new(agent: Agent, guardrails: Guardrails) -> Self {
        let mut orchestrator = Self {
            agent,
            mode: Mode::Execute,
            guardrails,
            steps: 0,
            consecutive_failures: 0,
        };
        orchestrator.apply_mode();
        orchestrator
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn guardrails(&self) -> &Guardrails {
        &self.guardrails
    }

    pub fn steps(&self) -> usize {
        self.steps
    }

    pub fn consecutive_failures(&self) -> usize {
        self.consecutive_failures
    }

    pub fn agent(&self) -> &Agent {
        &self.agent
    }

    pub fn agent_mut(&mut self) -> &mut Agent {
        &mut self.agent
    }

    /// Switch mode and enforce the matching tool policy.
    pub fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
        self.apply_mode();
    }

    fn apply_mode(&mut self) {
        match self.mode {
            Mode::Plan => self
                .agent
                .set_allowlist(Some(self.guardrails.read_only_tools.clone())),
            Mode::Execute => self.agent.set_allowlist(None),
        }
    }

    /// Run one turn in the current mode, enforcing every guardrail.
    pub async fn turn(
        &mut self,
        input: impl Into<String>,
        on_event: impl FnMut(AgentEvent),
    ) -> Result<TurnOutcome, OrchestratorError> {
        if self.mode == Mode::Execute {
            if self.steps >= self.guardrails.max_steps {
                self.set_mode(Mode::Plan);
                return Err(OrchestratorError::StepLimit {
                    max: self.guardrails.max_steps,
                });
            }
            self.steps += 1;
        }

        match self.agent.run_turn(input, on_event).await {
            Ok(outcome) => {
                self.consecutive_failures = 0;
                Ok(outcome)
            }
            Err(error) => {
                self.consecutive_failures += 1;
                if self.consecutive_failures >= self.guardrails.max_consecutive_failures {
                    self.set_mode(Mode::Plan);
                    Err(OrchestratorError::FailureLimit {
                        failures: self.consecutive_failures,
                        last: error.to_string(),
                    })
                } else {
                    Err(OrchestratorError::Agent(error))
                }
            }
        }
    }

    /// Enter Plan mode and investigate `goal` (read-only tools only).
    pub async fn plan(
        &mut self,
        goal: impl Into<String>,
        on_event: impl FnMut(AgentEvent),
    ) -> Result<TurnOutcome, OrchestratorError> {
        self.set_mode(Mode::Plan);
        self.turn(goal, on_event).await
    }

    /// Approve the current plan and start executing it.
    pub fn approve_plan(&mut self) {
        self.steps = 0;
        self.consecutive_failures = 0;
        self.set_mode(Mode::Execute);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use myriad_tools::{ToolContext, ToolRegistry};
    use myriad_wire::{
        ChatRequest, EventStream, Result as WireResult, StreamEvent, Usage, WireError,
    };

    use super::*;
    use crate::agent::AgentOptions;

    /// Replays scripted events, one script per request.
    struct ScriptedProvider {
        scripts: Mutex<VecDeque<Vec<StreamEvent>>>,
    }

    #[async_trait]
    impl myriad_wire::Provider for ScriptedProvider {
        fn name(&self) -> &str {
            "scripted"
        }

        async fn stream(&self, _request: ChatRequest) -> WireResult<EventStream> {
            let events = self.scripts.lock().unwrap().pop_front().unwrap_or_default();
            Ok(Box::pin(futures_util::stream::iter(
                events.into_iter().map(Ok),
            )))
        }
    }

    /// Always fails, for the failure guardrail.
    struct FailingProvider;

    #[async_trait]
    impl myriad_wire::Provider for FailingProvider {
        fn name(&self) -> &str {
            "failing"
        }

        async fn stream(&self, _request: ChatRequest) -> WireResult<EventStream> {
            Err(WireError::Provider("boom".into()))
        }
    }

    fn orchestrator_with(
        provider: std::sync::Arc<dyn myriad_wire::Provider>,
        dir: &std::path::Path,
        guardrails: Guardrails,
    ) -> Orchestrator {
        let agent = Agent::new(
            provider,
            ToolRegistry::core(),
            ToolContext::new(dir),
            AgentOptions::new("test-model"),
        );
        Orchestrator::new(agent, guardrails)
    }

    fn tool_round(id: &str, name: &str, args: &str) -> Vec<StreamEvent> {
        vec![
            StreamEvent::ToolCallStart {
                id: id.into(),
                name: name.into(),
            },
            StreamEvent::ToolCallDelta {
                id: id.into(),
                arguments_delta: args.into(),
            },
            StreamEvent::Done {
                stop_reason: myriad_wire::StopReason::ToolUse,
                usage: Usage::default(),
            },
        ]
    }

    fn text_round(text: &str) -> Vec<StreamEvent> {
        vec![
            StreamEvent::TextDelta { text: text.into() },
            StreamEvent::Done {
                stop_reason: myriad_wire::StopReason::EndTurn,
                usage: Usage::default(),
            },
        ]
    }

    #[tokio::test]
    async fn plan_mode_blocks_write_tool() {
        let dir = tempfile::tempdir().unwrap();
        let provider = std::sync::Arc::new(ScriptedProvider {
            scripts: Mutex::new(
                vec![
                    tool_round("c1", "Write", "{\"path\":\"secret.txt\",\"content\":\"x\"}"),
                    text_round("done"),
                ]
                .into(),
            ),
        });
        let mut orchestrator = orchestrator_with(provider, dir.path(), Guardrails::default());
        orchestrator.set_mode(Mode::Plan);
        orchestrator.plan("make a plan", |_| {}).await.unwrap();

        assert!(
            !dir.path().join("secret.txt").exists(),
            "plan mode must be read-only"
        );
        let history = orchestrator.agent().history();
        let tool_result = history
            .iter()
            .find_map(|message| {
                message.content.iter().find_map(|block| match block {
                    myriad_wire::ContentBlock::ToolResult(result) => Some(result),
                    _ => None,
                })
            })
            .expect("tool result");
        assert!(tool_result.is_error);
        assert!(
            tool_result.content.contains("disabled"),
            "{}",
            tool_result.content
        );
    }

    #[tokio::test]
    async fn failure_guardrail_falls_back_to_plan() {
        let dir = tempfile::tempdir().unwrap();
        let mut orchestrator = orchestrator_with(
            std::sync::Arc::new(FailingProvider),
            dir.path(),
            Guardrails::default(),
        );
        assert_eq!(orchestrator.mode(), Mode::Execute);
        assert!(orchestrator.turn("first", |_| {}).await.is_err());
        assert_eq!(orchestrator.mode(), Mode::Execute);
        let error = orchestrator.turn("second", |_| {}).await.unwrap_err();
        assert!(matches!(error, OrchestratorError::FailureLimit { .. }));
        assert_eq!(orchestrator.mode(), Mode::Plan);
    }

    #[tokio::test]
    async fn step_guardrail_caps_execute_steps() {
        let dir = tempfile::tempdir().unwrap();
        let provider = std::sync::Arc::new(ScriptedProvider {
            scripts: Mutex::new(vec![text_round("a"), text_round("b")].into()),
        });
        let guardrails = Guardrails {
            max_steps: 1,
            ..Guardrails::default()
        };
        let mut orchestrator = orchestrator_with(provider, dir.path(), guardrails);
        orchestrator.turn("one", |_| {}).await.unwrap();
        let error = orchestrator.turn("two", |_| {}).await.unwrap_err();
        assert!(matches!(error, OrchestratorError::StepLimit { max: 1 }));
        assert_eq!(orchestrator.mode(), Mode::Plan);

        // Approving the plan resets the step budget.
        orchestrator.approve_plan();
        assert_eq!(orchestrator.mode(), Mode::Execute);
        assert_eq!(orchestrator.steps(), 0);
    }
}
