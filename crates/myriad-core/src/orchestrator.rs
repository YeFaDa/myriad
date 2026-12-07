//! Vertical orchestrator: Plan <-> Execute dual mode with hard guardrails.
//!
//! Modes:
//! - [`Mode::Plan`]: read-only investigation; write tools are hidden from the
//!   schema *and* rejected at dispatch.
//! - [`Mode::Execute`]: full tool access, bounded by the step budget.
//!
//! Guardrails are enforced in code, never by prompt text:
//! 1. execute steps (tool steps, not chat turns) are capped;
//! 2. consecutive tool or turn failures force a return to Plan mode;
//! 3. Plan mode is read-only at both schema and dispatch layers.
//!
//! The planner and executor may be different providers/models; both share
//! one session tree, so handoff keeps the full conversation.

use std::fmt;
use std::sync::Arc;

use myriad_wire::Provider;

use crate::agent::{Agent, AgentEvent, TurnOutcome};
use crate::control::{ENTER_PLAN_MODE, EXIT_PLAN_MODE, EnterPlanMode, ExitPlanMode};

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

/// Provider + model pair used by one mode.
#[derive(Clone)]
pub struct ModelSlot {
    pub provider: Arc<dyn Provider>,
    pub model: String,
}

impl ModelSlot {
    pub fn new(provider: Arc<dyn Provider>, model: impl Into<String>) -> Self {
        Self {
            provider,
            model: model.into(),
        }
    }
}

/// Hard limits enforced by the orchestrator.
#[derive(Debug, Clone)]
pub struct Guardrails {
    /// Maximum execute tool steps per plan.
    pub max_steps: usize,
    /// Consecutive failures (tool-level or turn-level) before Plan mode.
    pub max_consecutive_failures: usize,
    /// Tools allowed in Plan mode (control tools are added automatically).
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
    planner: ModelSlot,
    executor: ModelSlot,
    steps: usize,
    consecutive_failures: usize,
    last_plan: Option<String>,
}

impl Orchestrator {
    pub fn new(mut agent: Agent, guardrails: Guardrails) -> Self {
        agent.tools_mut().push(Box::new(EnterPlanMode));
        agent.tools_mut().push(Box::new(ExitPlanMode));
        let slot = ModelSlot::new(agent.provider().clone(), agent.model());
        let mut orchestrator = Self {
            agent,
            mode: Mode::Execute,
            guardrails,
            planner: slot.clone(),
            executor: slot,
            steps: 0,
            consecutive_failures: 0,
            last_plan: None,
        };
        orchestrator.apply_mode();
        orchestrator
    }

    /// Use different models for planning and execution (shared session).
    pub fn with_roles(mut self, planner: ModelSlot, executor: ModelSlot) -> Self {
        self.planner = planner;
        self.executor = executor;
        self.apply_mode();
        self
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

    pub fn last_plan(&self) -> Option<&str> {
        self.last_plan.as_deref()
    }

    pub fn agent(&self) -> &Agent {
        &self.agent
    }

    pub fn agent_mut(&mut self) -> &mut Agent {
        &mut self.agent
    }

    /// Switch mode, swap model and enforce the matching tool policy.
    pub fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
        self.apply_mode();
    }

    fn apply_mode(&mut self) {
        match self.mode {
            Mode::Plan => {
                let mut allowed = self.guardrails.read_only_tools.clone();
                allowed.push(EXIT_PLAN_MODE.to_string());
                self.agent.set_provider(self.planner.provider.clone());
                self.agent.set_model(self.planner.model.clone());
                self.agent.set_allowlist(Some(allowed));
            }
            Mode::Execute => {
                self.agent.set_provider(self.executor.provider.clone());
                self.agent.set_model(self.executor.model.clone());
                self.agent.set_allowlist(None);
            }
        }
    }

    /// Run one turn in the current mode, enforcing every guardrail.
    pub async fn turn(
        &mut self,
        input: impl Into<String>,
        mut on_event: impl FnMut(AgentEvent),
    ) -> Result<TurnOutcome, OrchestratorError> {
        if self.mode == Mode::Execute && self.steps >= self.guardrails.max_steps {
            self.set_mode(Mode::Plan);
            return Err(OrchestratorError::StepLimit {
                max: self.guardrails.max_steps,
            });
        }

        let mut tool_steps = 0usize;
        let mut tool_failures = 0usize;
        let mut pending_mode: Option<Mode> = None;
        let mut pending_plan: Option<String> = None;

        let result = {
            let agent = &mut self.agent;
            agent
                .run_turn(input, |event| {
                    if let AgentEvent::ToolCallFinished { name, result, .. } = &event {
                        tool_steps += 1;
                        if result.is_error {
                            tool_failures += 1;
                        } else {
                            tool_failures = 0;
                        }
                        if name == EXIT_PLAN_MODE {
                            pending_mode = Some(Mode::Execute);
                            pending_plan = Some(result.content.clone());
                        } else if name == ENTER_PLAN_MODE {
                            pending_mode = Some(Mode::Plan);
                        }
                    }
                    on_event(event);
                })
                .await
        };

        if self.mode == Mode::Execute {
            self.steps += tool_steps.max(1);
        }

        if let Some(mode) = pending_mode {
            if let Some(plan) = pending_plan {
                self.last_plan = Some(plan);
            }
            if mode == Mode::Execute {
                self.steps = 0;
            }
            self.set_mode(mode);
        }

        match result {
            Ok(outcome) => {
                if tool_failures >= self.guardrails.max_consecutive_failures
                    && self.mode == Mode::Execute
                {
                    self.consecutive_failures = tool_failures;
                    self.set_mode(Mode::Plan);
                    return Err(OrchestratorError::FailureLimit {
                        failures: tool_failures,
                        last: "consecutive tool failures".to_string(),
                    });
                }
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
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use myriad_tools::{ToolContext, ToolRegistry};
    use myriad_wire::{
        ChatRequest, EventStream, Provider, Result as WireResult, StopReason, StreamEvent, Usage,
        WireError,
    };

    use super::*;
    use crate::agent::AgentOptions;

    /// Records requests and replays scripted events.
    struct ScriptedProvider {
        scripts: Mutex<VecDeque<Vec<StreamEvent>>>,
        requests: Mutex<Vec<ChatRequest>>,
        name: &'static str,
    }

    impl ScriptedProvider {
        fn new(name: &'static str, scripts: Vec<Vec<StreamEvent>>) -> Self {
            Self {
                scripts: Mutex::new(scripts.into()),
                requests: Mutex::new(Vec::new()),
                name,
            }
        }

        fn advertised_tools(&self) -> Vec<String> {
            self.requests
                .lock()
                .unwrap()
                .last()
                .map(|request| request.tools.iter().map(|tool| tool.name.clone()).collect())
                .unwrap_or_default()
        }
    }

    #[async_trait]
    impl Provider for ScriptedProvider {
        fn name(&self) -> &str {
            self.name
        }

        async fn stream(&self, request: ChatRequest) -> WireResult<EventStream> {
            self.requests.lock().unwrap().push(request);
            let events = self.scripts.lock().unwrap().pop_front().unwrap_or_default();
            Ok(Box::pin(futures_util::stream::iter(
                events.into_iter().map(Ok),
            )))
        }
    }

    struct FailingProvider;

    #[async_trait]
    impl Provider for FailingProvider {
        fn name(&self) -> &str {
            "failing"
        }

        async fn stream(&self, _request: ChatRequest) -> WireResult<EventStream> {
            Err(WireError::Provider("boom".into()))
        }
    }

    fn orchestrator_with(
        provider: Arc<dyn Provider>,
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
                stop_reason: StopReason::ToolUse,
                usage: Usage::default(),
            },
        ]
    }

    fn text_round(text: &str) -> Vec<StreamEvent> {
        vec![
            StreamEvent::TextDelta { text: text.into() },
            StreamEvent::Done {
                stop_reason: StopReason::EndTurn,
                usage: Usage::default(),
            },
        ]
    }

    #[tokio::test]
    async fn plan_mode_hides_and_blocks_write_tools() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(ScriptedProvider::new(
            "scripted",
            vec![
                tool_round("c1", "Write", "{\"path\":\"secret.txt\",\"content\":\"x\"}"),
                text_round("done"),
            ],
        ));
        let mut orchestrator =
            orchestrator_with(provider.clone(), dir.path(), Guardrails::default());
        orchestrator.plan("make a plan", |_| {}).await.unwrap();

        assert!(!dir.path().join("secret.txt").exists());
        let advertised = provider.advertised_tools();
        assert!(
            !advertised.iter().any(|tool| tool == "Write"),
            "{advertised:?}"
        );
        assert!(advertised.iter().any(|tool| tool == EXIT_PLAN_MODE));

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
    async fn tool_failures_trigger_guardrail_and_count_steps() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(ScriptedProvider::new(
            "scripted",
            vec![
                vec![
                    tool_round("c1", "Bash", "{\"command\":\"exit 1\"}"),
                    tool_round("c2", "Bash", "{\"command\":\"exit 1\"}"),
                    text_round("done"),
                ]
                .into_iter()
                .flatten()
                .collect(),
            ],
        ));
        let guardrails = Guardrails {
            max_steps: 10,
            ..Guardrails::default()
        };
        let mut orchestrator = orchestrator_with(provider, dir.path(), guardrails);

        let error = orchestrator
            .turn("run failing tools", |_| {})
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            OrchestratorError::FailureLimit { failures: 2, .. }
        ));
        assert_eq!(orchestrator.mode(), Mode::Plan);
        assert_eq!(orchestrator.steps(), 2, "steps count tool calls, not turns");
    }

    #[tokio::test]
    async fn failure_guardrail_falls_back_to_plan() {
        let dir = tempfile::tempdir().unwrap();
        let mut orchestrator =
            orchestrator_with(Arc::new(FailingProvider), dir.path(), Guardrails::default());
        assert!(orchestrator.turn("first", |_| {}).await.is_err());
        assert_eq!(orchestrator.mode(), Mode::Execute);
        let error = orchestrator.turn("second", |_| {}).await.unwrap_err();
        assert!(matches!(error, OrchestratorError::FailureLimit { .. }));
        assert_eq!(orchestrator.mode(), Mode::Plan);
    }

    #[tokio::test]
    async fn step_guardrail_caps_execute_steps() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(ScriptedProvider::new(
            "scripted",
            vec![text_round("a"), text_round("b")],
        ));
        let guardrails = Guardrails {
            max_steps: 1,
            ..Guardrails::default()
        };
        let mut orchestrator = orchestrator_with(provider, dir.path(), guardrails);
        orchestrator.turn("one", |_| {}).await.unwrap();
        let error = orchestrator.turn("two", |_| {}).await.unwrap_err();
        assert!(matches!(error, OrchestratorError::StepLimit { max: 1 }));
        assert_eq!(orchestrator.mode(), Mode::Plan);

        orchestrator.approve_plan();
        assert_eq!(orchestrator.mode(), Mode::Execute);
        assert_eq!(orchestrator.steps(), 0);
    }

    #[tokio::test]
    async fn handoff_switches_mode_and_model_in_same_session() {
        let dir = tempfile::tempdir().unwrap();
        let planner = Arc::new(ScriptedProvider::new(
            "planner",
            vec![
                tool_round("c1", "exit_plan_mode", "{\"plan\":\"write a.txt\"}"),
                text_round("plan ready"),
            ],
        ));
        let executor = Arc::new(ScriptedProvider::new(
            "executor",
            vec![text_round("executed")],
        ));

        let agent = Agent::new(
            planner.clone(),
            ToolRegistry::core(),
            ToolContext::new(dir.path()),
            AgentOptions::new("planner-model"),
        );
        let mut orchestrator = Orchestrator::new(agent, Guardrails::default()).with_roles(
            ModelSlot::new(planner.clone(), "planner-model"),
            ModelSlot::new(executor.clone(), "executor-model"),
        );

        orchestrator.plan("plan it", |_| {}).await.unwrap();
        assert_eq!(orchestrator.mode(), Mode::Execute, "exit_plan_mode handoff");
        assert!(orchestrator.last_plan().unwrap().contains("write a.txt"));
        assert_eq!(orchestrator.agent().model(), "executor-model");

        let outcome = orchestrator.turn("do it", |_| {}).await.unwrap();
        assert_eq!(outcome.text, "executed");
        assert_eq!(executor.requests.lock().unwrap().len(), 1);
        assert_eq!(planner.requests.lock().unwrap().len(), 2);
    }
}
