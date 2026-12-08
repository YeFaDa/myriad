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
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use myriad_wire::Provider;
use serde::{Deserialize, Serialize};

use crate::agent::{Agent, AgentEvent, TurnOutcome};
use crate::control::{ENTER_PLAN_MODE, EXIT_PLAN_MODE, EnterPlanMode, ExitPlanMode};

/// Parsed model specification: `model`, `model:effort`, `provider/model`, or `provider/model:effort`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSpec {
    pub provider: Option<String>,
    pub model: String,
    pub reasoning_effort: Option<String>,
}

impl ModelSpec {
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        let trimmed = raw.trim();
        anyhow::ensure!(!trimmed.is_empty(), "model specification cannot be empty");

        let (provider, rest) = match trimmed.split_once('/') {
            Some((p, r)) if !p.trim().is_empty() && !r.trim().is_empty() => {
                (Some(p.trim().to_string()), r.trim())
            }
            Some(_) => anyhow::bail!(
                "invalid model spec `{raw}` (expected `model[:effort]` or `provider/model[:effort]`)"
            ),
            None => (None, trimmed),
        };

        let (model, reasoning_effort) = match rest.rsplit_once(':') {
            Some((m, eff))
                if !m.trim().is_empty()
                    && matches!(
                        eff.trim().to_ascii_lowercase().as_str(),
                        "off" | "low" | "medium" | "high" | "max"
                    ) =>
            {
                (m.trim().to_string(), Some(eff.trim().to_ascii_lowercase()))
            }
            _ => (rest.to_string(), None),
        };

        anyhow::ensure!(!model.is_empty(), "model id cannot be empty in `{raw}`");
        Ok(Self {
            provider,
            model,
            reasoning_effort,
        })
    }
}

impl fmt::Display for ModelSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(provider) = &self.provider {
            write!(f, "{provider}/")?;
        }
        write!(f, "{}", self.model)?;
        if let Some(effort) = &self.reasoning_effort {
            write!(f, ":{effort}")?;
        }
        Ok(())
    }
}

/// Persisted `/orch` dual-model configuration (`~/.config/myriad/orchestrator.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SavedOrchConfig {
    pub enabled: bool,
    pub planner: Option<String>,
    pub executor: Option<String>,
}

impl SavedOrchConfig {
    pub fn default_path() -> PathBuf {
        crate::config::Config::default_path()
            .parent()
            .map(|dir| dir.join("orchestrator.json"))
            .unwrap_or_else(|| PathBuf::from(".myriad/orchestrator.json"))
    }

    pub fn load_default() -> Self {
        Self::load(&Self::default_path())
    }

    pub fn save_default(&self) -> anyhow::Result<()> {
        self.save(&Self::default_path())
    }

    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let body = serde_json::to_string_pretty(self)?;
        std::fs::write(path, format!("{body}\n"))?;
        Ok(())
    }
}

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

/// Provider + model + thinking effort pair used by one mode.
#[derive(Clone)]
pub struct ModelSlot {
    pub provider: Arc<dyn Provider>,
    pub model: String,
    pub reasoning_effort: Option<String>,
}

impl ModelSlot {
    pub fn new(provider: Arc<dyn Provider>, model: impl Into<String>) -> Self {
        Self {
            provider,
            model: model.into(),
            reasoning_effort: None,
        }
    }

    pub fn with_effort(mut self, effort: Option<String>) -> Self {
        self.reasoning_effort = effort;
        self
    }

    pub fn display_label(&self) -> String {
        match &self.reasoning_effort {
            Some(eff) => format!("{}:{eff}", self.model),
            None => self.model.clone(),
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
            read_only_tools: vec![
                "Read".into(),
                "Grep".into(),
                "Glob".into(),
                "web_search".into(),
                "web_fetch".into(),
                "Subagent".into(),
                "Swarm".into(),
            ],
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

/// Drives an [`Agent`] through normal single-model mode or Plan <-> Execute dual-model phases.
pub struct Orchestrator {
    agent: Agent,
    enabled: bool,
    mode: Mode,
    guardrails: Guardrails,
    planner: ModelSlot,
    executor: ModelSlot,
    steps: usize,
    consecutive_failures: usize,
    switch_count: usize,
    last_plan: Option<String>,
    pending_review_reason: Option<String>,
    pending_review_note: Option<String>,
    last_handoff: Option<Mode>,
    plan_mode_flag: Arc<AtomicBool>,
    active_slot: Arc<RwLock<ModelSlot>>,
}

impl Orchestrator {
    pub fn new(mut agent: Agent, guardrails: Guardrails) -> Self {
        agent.tools_mut().push(Box::new(EnterPlanMode));
        agent.tools_mut().push(Box::new(ExitPlanMode));
        let slot = ModelSlot::new(agent.provider().clone(), agent.model())
            .with_effort(agent.reasoning_effort().map(str::to_string));
        let active_slot = Arc::new(RwLock::new(slot.clone()));
        let mut orchestrator = Self {
            agent,
            enabled: true,
            mode: Mode::Execute,
            guardrails,
            planner: slot.clone(),
            executor: slot,
            steps: 0,
            consecutive_failures: 0,
            switch_count: 0,
            last_plan: None,
            pending_review_reason: None,
            pending_review_note: None,
            last_handoff: None,
            plan_mode_flag: Arc::new(AtomicBool::new(false)),
            active_slot,
        };
        orchestrator.apply_mode();
        orchestrator
    }

    /// Enable or disable dual-model orchestration (`false` = normal single-model Agent).
    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self.apply_mode();
        self
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if enabled {
            self.steps = 0;
            self.consecutive_failures = 0;
        }
        self.apply_mode();
    }

    /// Shared flag indicating whether read-only Plan mode is currently enforced.
    pub fn plan_mode_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.plan_mode_flag)
    }

    /// Shared handle to the currently active [`ModelSlot`] (tracks model switches
    /// and Plan ↔ Execute role swaps in real time).
    pub fn active_slot(&self) -> Arc<RwLock<ModelSlot>> {
        Arc::clone(&self.active_slot)
    }

    /// Update the active model slot: in single-model mode updates the agent
    /// directly; in `/orch` dual-model mode updates the currently active role
    /// (`planner` in Plan mode, `executor` in Execute mode).
    pub fn set_active_slot(&mut self, slot: ModelSlot) {
        if self.enabled {
            match self.mode {
                Mode::Plan => self.planner = slot,
                Mode::Execute => self.executor = slot,
            }
            self.apply_mode();
        } else {
            self.agent.set_provider(slot.provider.clone());
            self.agent.set_model(slot.model.clone());
            self.agent
                .set_reasoning_effort(slot.reasoning_effort.clone());
            *self.active_slot.write().unwrap() = slot;
        }
    }

    /// Use different models for planning and execution (shared session).
    pub fn with_roles(mut self, planner: ModelSlot, executor: ModelSlot) -> Self {
        self.planner = planner;
        self.executor = executor;
        self.apply_mode();
        self
    }

    pub fn planner_slot(&self) -> &ModelSlot {
        &self.planner
    }

    pub fn executor_slot(&self) -> &ModelSlot {
        &self.executor
    }

    pub fn set_planner(&mut self, planner: ModelSlot) {
        self.planner = planner;
        self.apply_mode();
    }

    pub fn set_executor(&mut self, executor: ModelSlot) {
        self.executor = executor;
        self.apply_mode();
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

    pub fn switch_count(&self) -> usize {
        self.switch_count
    }

    pub fn last_plan(&self) -> Option<&str> {
        self.last_plan.as_deref()
    }

    /// Consume the mode handoff requested by the most recent `turn()`, if any.
    pub fn take_last_handoff(&mut self) -> Option<Mode> {
        self.last_handoff.take()
    }

    pub fn agent(&self) -> &Agent {
        &self.agent
    }

    pub fn agent_mut(&mut self) -> &mut Agent {
        &mut self.agent
    }

    /// Replace the underlying session tree and restore per-session `/orch` state.
    pub fn replace_session(&mut self, session: crate::session::SessionTree) {
        let meta = session.meta().clone();
        self.agent.replace_session(session);
        self.enabled = meta.orch_enabled;
        self.mode = if self.enabled {
            Mode::Plan
        } else if meta.mode.as_deref() == Some("plan") {
            Mode::Plan
        } else {
            Mode::Execute
        };
        self.last_plan = None;
        self.pending_review_reason = None;
        self.pending_review_note = None;
        self.steps = 0;
        self.consecutive_failures = 0;
        self.last_handoff = None;
        self.apply_mode();
        if !self.enabled {
            let slot = ModelSlot::new(self.agent.provider().clone(), self.agent.model())
                .with_effort(self.agent.reasoning_effort().map(str::to_string));
            *self.active_slot.write().unwrap() = slot;
        }
    }

    /// Persist current per-session orchestrator, model, agent, and swarm flags.
    pub fn sync_session_meta(
        &mut self,
        agent_name: Option<&str>,
        swarm_active: Option<bool>,
    ) -> anyhow::Result<()> {
        let orch_enabled = self.enabled;
        let planner = Some(self.planner.display_label());
        let executor = Some(self.executor.display_label());
        let model = Some(self.agent.model().to_string());
        let mode = Some(self.mode.to_string());
        let agent_owned = agent_name.map(str::to_string);
        self.agent.session_mut().update_meta(|meta| {
            meta.orch_enabled = orch_enabled;
            meta.planner = planner;
            meta.executor = executor;
            meta.model = model;
            meta.mode = mode;
            if let Some(name) = agent_owned {
                meta.agent = Some(name);
            }
            if let Some(swarm) = swarm_active {
                meta.swarm_active = swarm;
            }
        })
    }

    pub fn status_report(&self) -> String {
        let phase = if self.enabled {
            self.mode.to_string()
        } else {
            "agent (off)".to_string()
        };
        format!(
            "Orchestrator ({} | phase: {phase})\n\
             - Planner:  {}\n\
             - Executor: {}\n\
             - Switches: {} | Execute steps: {}/{} | Consecutive failures: {}/{}\n\
             Commands: /orch on | off | planner <spec> | executor <spec> | models <p> <e> | status | <goal>",
            if self.enabled { "enabled" } else { "disabled" },
            self.planner.display_label(),
            self.executor.display_label(),
            self.switch_count,
            self.steps,
            self.guardrails.max_steps,
            self.consecutive_failures,
            self.guardrails.max_consecutive_failures,
        )
    }

    /// Switch mode, swap model and enforce the matching tool policy.
    pub fn set_mode(&mut self, mode: Mode) {
        if self.mode != mode {
            self.switch_count += 1;
        }
        self.mode = mode;
        self.apply_mode();
    }

    fn apply_mode(&mut self) {
        if !self.enabled {
            match self.mode {
                Mode::Plan => {
                    self.plan_mode_flag.store(true, Ordering::SeqCst);
                    self.agent
                        .set_allowlist(Some(self.guardrails.read_only_tools.clone()));
                }
                Mode::Execute => {
                    self.plan_mode_flag.store(false, Ordering::SeqCst);
                    self.agent.set_allowlist(None);
                }
            }
            self.agent.set_denylist(Some(vec![
                ENTER_PLAN_MODE.to_string(),
                EXIT_PLAN_MODE.to_string(),
            ]));
            self.agent.set_turn_suffix(None);
            return;
        }

        match self.mode {
            Mode::Plan => {
                self.plan_mode_flag.store(true, Ordering::SeqCst);
                let mut allowed = self.guardrails.read_only_tools.clone();
                allowed.push(EXIT_PLAN_MODE.to_string());
                self.agent.set_provider(self.planner.provider.clone());
                self.agent.set_model(self.planner.model.clone());
                self.agent
                    .set_reasoning_effort(self.planner.reasoning_effort.clone());
                *self.active_slot.write().unwrap() = self.planner.clone();
                self.agent.set_allowlist(Some(allowed));
                self.agent.set_denylist(None);

                let mut suffix = format!(
                    "<orchestrator_plan_mode executor=\"{}\">\n\
                     You are the planning model in a two-model vertical orchestrator. Plan mode is active (write tools are disabled; Swarm runs read-only scouts/hunters only).\n\n\
                     Match planning depth to the request:\n\
                     - Pure questions or explanations: answer directly in text and stay in plan mode.\n\
                     - Small, obvious follow-ups: skip deep research and hand off immediately with a 1-2 sentence plan via `exit_plan_mode`.\n\
                     - Multi-file or non-trivial tasks: investigate read-only first (you may dispatch `Subagent` or read-only `Swarm` scouts in parallel), settle ambiguities, write an exact step-by-step plan naming target files, symbols, concrete edits, verification commands, and a short `Re-plan if:` list, then call `exit_plan_mode`.\n\n\
                     Be concrete enough that the execution model never has to guess.\n\
                     </orchestrator_plan_mode>",
                    self.executor.display_label()
                );
                if let Some(reason) = &self.pending_review_reason {
                    suffix.push_str(&format!(
                        "\n\n<plan_review reason=\"{reason}\">\n\
                         Execution paused and returned to you for review. Inspect what was already completed and call `exit_plan_mode` with an updated continuation plan (do not redo completed work)."
                    ));
                    if let Some(note) = &self.pending_review_note {
                        suffix.push_str(&format!("\nReport:\n{note}"));
                    }
                    suffix.push_str("\n</plan_review>");
                }
                self.agent.set_turn_suffix(Some(suffix));
            }
            Mode::Execute => {
                self.plan_mode_flag.store(false, Ordering::SeqCst);
                self.agent.set_provider(self.executor.provider.clone());
                self.agent.set_model(self.executor.model.clone());
                self.agent
                    .set_reasoning_effort(self.executor.reasoning_effort.clone());
                *self.active_slot.write().unwrap() = self.executor.clone();
                self.agent.set_allowlist(None);
                self.agent
                    .set_denylist(Some(vec![EXIT_PLAN_MODE.to_string()]));
                let plan = self
                    .last_plan
                    .as_deref()
                    .unwrap_or("(No explicit plan recorded; carry out the user request carefully.)");
                let suffix = format!(
                    "<orchestrator_execute_mode planner=\"{}\">\n\
                     Plan mode is off: you are the execution model. Carry out the plan below in order, verify each check it specifies, and report exact observed outputs. You may use `Swarm` in full worktree mode for parallel implementation/verification when warranted.\n\n\
                     Rules:\n\
                     - Handle small deviations (moved paths, missing imports, single-test retries) yourself without re-planning.\n\
                     - Hand back immediately via `enter_plan_mode` — do not improvise a third workaround — if:\n\
                       1. Any verification step fails twice;\n\
                       2. Something the plan assumed is missing or behaves differently;\n\
                       3. You need a design decision the plan did not make; or\n\
                       4. Any `Re-plan if:` trigger appears.\n\n\
                     <plan>\n{plan}\n</plan>\n\
                     </orchestrator_execute_mode>",
                    self.planner.display_label()
                );
                self.agent.set_turn_suffix(Some(suffix));
            }
        }
    }

    /// Run one turn in the current mode, enforcing every guardrail when enabled.
    pub async fn turn(
        &mut self,
        input: impl Into<String>,
        mut on_event: impl FnMut(AgentEvent),
    ) -> Result<TurnOutcome, OrchestratorError> {
        self.last_handoff = None;
        if !self.enabled {
            return self
                .agent
                .run_turn(input, on_event)
                .await
                .map_err(OrchestratorError::Agent);
        }

        if self.mode == Mode::Execute && self.steps >= self.guardrails.max_steps {
            self.pending_review_reason = Some("step_limit".into());
            self.pending_review_note = Some(format!(
                "Execute step budget ({}) exhausted.",
                self.guardrails.max_steps
            ));
            self.set_mode(Mode::Plan);
            return Err(OrchestratorError::StepLimit {
                max: self.guardrails.max_steps,
            });
        }

        let mut tool_steps = 0usize;
        let mut tool_failures = 0usize;
        let mut pending_mode: Option<Mode> = None;
        let mut pending_plan: Option<String> = None;
        let mut pending_reason: Option<String> = None;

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
                            pending_reason = Some(result.content.clone());
                        }
                    }
                    on_event(event);
                })
                .await
        };

        if self.mode == Mode::Execute {
            self.steps += tool_steps.max(1);
        } else {
            // Consumed any pending review on this Plan turn.
            self.pending_review_reason = None;
            self.pending_review_note = None;
        }

        if let Some(mode) = pending_mode {
            if let Some(plan) = pending_plan {
                self.last_plan = Some(plan);
            }
            if mode == Mode::Execute {
                self.steps = 0;
                self.pending_review_reason = None;
                self.pending_review_note = None;
            } else {
                self.pending_review_reason = Some("executor_requested".into());
                self.pending_review_note = pending_reason;
            }
            self.last_handoff = Some(mode);
            self.set_mode(mode);
        }

        match result {
            Ok(outcome) => {
                if tool_failures >= self.guardrails.max_consecutive_failures
                    && self.mode == Mode::Execute
                {
                    self.consecutive_failures = tool_failures;
                    self.pending_review_reason = Some("consecutive_failures".into());
                    self.pending_review_note = Some(format!(
                        "{tool_failures} consecutive tool failures occurred during execution."
                    ));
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
                    self.pending_review_reason = Some("consecutive_failures".into());
                    self.pending_review_note = Some(error.to_string());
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
        self.pending_review_reason = None;
        self.pending_review_note = None;
        self.set_mode(Mode::Execute);
    }

    /// Ensure every new user message in `/orch` mode starts on the Planner model,
    /// clearing any stale `<plan_review>` except an immediate post-interrupt review.
    pub fn begin_user_turn(&mut self) {
        if !self.enabled {
            return;
        }
        if self.pending_review_reason.as_deref() != Some("user_interrupt") {
            self.pending_review_reason = None;
            self.pending_review_note = None;
        }
        self.mode = Mode::Plan;
        self.apply_mode();
    }

    /// Immediately return to Planner when the user interrupts an in-flight turn.
    pub fn on_user_interrupt(&mut self) {
        if !self.enabled {
            return;
        }
        if self.mode == Mode::Execute {
            self.pending_review_reason = Some("user_interrupt".into());
            self.pending_review_note = Some(
                "The user interrupted execution mid-turn. Inspect what was already completed, address the user's new message, and either answer directly or hand off an updated continuation plan via `exit_plan_mode`.".into(),
            );
        }
        self.set_mode(Mode::Plan);
    }

    /// Return idle `/orch` state back to Planner after execution completes so
    /// subsequent messages never land on the cheaper Executor model.
    pub fn finish_user_turn(&mut self) {
        if self.enabled && self.mode == Mode::Execute {
            self.mode = Mode::Plan;
            self.apply_mode();
        }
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

    #[test]
    fn parses_model_specs_with_provider_and_effort() {
        let a = ModelSpec::parse("deepseek-reasoner:high").unwrap();
        assert_eq!(a.provider, None);
        assert_eq!(a.model, "deepseek-reasoner");
        assert_eq!(a.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(a.to_string(), "deepseek-reasoner:high");

        let b = ModelSpec::parse("opencode-go/claude-sonnet-4-5:medium").unwrap();
        assert_eq!(b.provider.as_deref(), Some("opencode-go"));
        assert_eq!(b.model, "claude-sonnet-4-5");
        assert_eq!(b.reasoning_effort.as_deref(), Some("medium"));
    }

    #[test]
    fn saved_orch_config_roundtrips_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("orchestrator.json");
        let cfg = SavedOrchConfig {
            enabled: true,
            planner: Some("deepseek/deepseek-reasoner:high".into()),
            executor: Some("opencode-go/deepseek-v4.1-flash:low".into()),
        };
        cfg.save(&path).unwrap();
        assert_eq!(SavedOrchConfig::load(&path), cfg);
    }

    #[tokio::test]
    async fn disabled_orchestrator_acts_as_normal_agent_and_hides_control_tools() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(ScriptedProvider::new("normal", vec![text_round("ok")]));
        let agent = Agent::new(
            provider.clone(),
            ToolRegistry::core(),
            ToolContext::new(dir.path()),
            AgentOptions::new("normal-model"),
        );
        let mut orchestrator = Orchestrator::new(agent, Guardrails::default()).with_enabled(false);
        assert!(!orchestrator.plan_mode_flag().load(Ordering::SeqCst));
        orchestrator.turn("hello", |_| {}).await.unwrap();
        let advertised = provider.advertised_tools();
        assert!(!advertised.contains(&ENTER_PLAN_MODE.to_string()));
        assert!(!advertised.contains(&EXIT_PLAN_MODE.to_string()));
    }

    #[tokio::test]
    async fn disabled_orchestrator_supports_plan_read_only_without_model_swap_or_handoff_tools() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(ScriptedProvider::new("single", vec![text_round("planned")]));
        let mut agent = Agent::new(
            provider.clone(),
            ToolRegistry::core(),
            ToolContext::new(dir.path()),
            AgentOptions::new("my-active-model"),
        );
        agent.set_system("Custom Agent Prompt");
        let mut orchestrator = Orchestrator::new(agent, Guardrails::default())
            .with_enabled(false)
            .with_roles(
                ModelSlot::new(provider.clone(), "other-planner"),
                ModelSlot::new(provider.clone(), "other-executor"),
            );

        orchestrator.set_mode(Mode::Plan);
        assert!(orchestrator.plan_mode_flag().load(Ordering::SeqCst));
        assert_eq!(orchestrator.agent().model(), "my-active-model");

        orchestrator.turn("inspect", |_| {}).await.unwrap();
        let req = provider.requests.lock().unwrap().pop().unwrap();
        let tools: Vec<String> = req.tools.into_iter().map(|t| t.name).collect();
        assert!(tools.contains(&"Read".to_string()));
        assert!(tools.contains(&"web_search".to_string()));
        assert!(tools.contains(&"web_fetch".to_string()));
        assert!(!tools.contains(&"Edit".to_string()));
        assert!(!tools.contains(&"apply_patch".to_string()));
        assert!(!tools.contains(&"Bash".to_string()));
        assert!(!tools.contains(&EXIT_PLAN_MODE.to_string()));
        assert_eq!(req.system.as_deref(), Some("Custom Agent Prompt"));
    }

    #[test]
    fn set_active_slot_updates_live_slot_and_active_orch_role() {
        let dir = tempfile::tempdir().unwrap();
        let p_init = Arc::new(ScriptedProvider::new("p0", vec![]));
        let p_alt = Arc::new(ScriptedProvider::new("p1", vec![]));
        let agent = Agent::new(
            p_init.clone(),
            ToolRegistry::core(),
            ToolContext::new(dir.path()),
            AgentOptions::new("m0"),
        );
        let mut orch = Orchestrator::new(agent, Guardrails::default()).with_enabled(false);
        let live = orch.active_slot();
        assert_eq!(live.read().unwrap().model, "m0");

        orch.set_active_slot(ModelSlot::new(p_alt.clone(), "m-single").with_effort(Some("high".into())));
        assert_eq!(orch.agent().model(), "m-single");
        assert_eq!(live.read().unwrap().model, "m-single");
        assert_eq!(live.read().unwrap().reasoning_effort.as_deref(), Some("high"));

        orch.set_enabled(true);
        orch.set_planner(ModelSlot::new(p_init.clone(), "planner-a"));
        orch.set_executor(ModelSlot::new(p_init.clone(), "exec-a"));
        orch.set_mode(Mode::Plan);
        assert_eq!(live.read().unwrap().model, "planner-a");

        orch.set_active_slot(ModelSlot::new(p_alt.clone(), "planner-b").with_effort(Some("medium".into())));
        assert_eq!(orch.planner_slot().model, "planner-b");
        assert_eq!(live.read().unwrap().model, "planner-b");

        orch.set_mode(Mode::Execute);
        assert_eq!(live.read().unwrap().model, "exec-a");
        orch.set_mode(Mode::Plan);
        assert_eq!(live.read().unwrap().model, "planner-b");
    }

    #[tokio::test]
    async fn orch_user_turn_and_interrupt_always_land_on_planner() {
        let dir = tempfile::tempdir().unwrap();
        let planner_prov = Arc::new(ScriptedProvider::new(
            "planner",
            vec![
                // Turn 1: planner hands off to executor (tool_call + post-tool text)
                tool_round("c1", EXIT_PLAN_MODE, r#"{"plan":"edit main.rs"}"#),
                text_round("handing off"),
                // Turn 2: next user message starts on planner again
                text_round("planner answered directly"),
                // Turn 3: after user_interrupt, planner sees <plan_review reason="user_interrupt">
                text_round("handled interrupt"),
                // Turn 4: stale interrupt review is cleared
                text_round("clean turn"),
            ],
        ));
        let executor_prov = Arc::new(ScriptedProvider::new(
            "executor",
            vec![text_round("executor finished")],
        ));

        let agent = Agent::new(
            planner_prov.clone(),
            ToolRegistry::core(),
            ToolContext::new(dir.path()),
            AgentOptions::new("planner-m"),
        );
        let mut orch = Orchestrator::new(agent, Guardrails::default()).with_roles(
            ModelSlot::new(planner_prov.clone(), "planner-m"),
            ModelSlot::new(executor_prov.clone(), "executor-m"),
        );

        // Turn 1: user message -> Planner -> exit_plan_mode -> Executor -> finish_user_turn
        orch.begin_user_turn();
        assert_eq!(orch.mode(), Mode::Plan);
        assert_eq!(orch.agent().model(), "planner-m");
        orch.turn("implement X", |_| {}).await.unwrap();
        assert_eq!(orch.take_last_handoff(), Some(Mode::Execute));
        assert_eq!(orch.agent().model(), "executor-m");
        orch.turn("execute", |_| {}).await.unwrap();
        orch.finish_user_turn();
        assert_eq!(orch.mode(), Mode::Plan);
        assert_eq!(orch.agent().model(), "planner-m");

        // Turn 2: next user message hits Planner, NOT Executor
        orch.begin_user_turn();
        let out2 = orch.turn("why did you do that?", |_| {}).await.unwrap();
        assert_eq!(out2.text, "planner answered directly");
        assert_eq!(executor_prov.requests.lock().unwrap().len(), 1);

        // Simulate mid-execution interrupt -> must return to Planner with user_interrupt review
        orch.set_mode(Mode::Execute);
        assert_eq!(orch.agent().model(), "executor-m");
        orch.on_user_interrupt();
        assert_eq!(orch.mode(), Mode::Plan);
        assert_eq!(orch.agent().model(), "planner-m");

        orch.begin_user_turn();
        orch.turn("stop and check tests instead", |_| {}).await.unwrap();
        {
            let reqs = planner_prov.requests.lock().unwrap();
            let sys = reqs.last().unwrap().system.as_deref().unwrap();
            assert!(sys.contains("reason=\"user_interrupt\""), "{sys}");
        }

        // Subsequent turn clears the consumed user_interrupt review
        orch.begin_user_turn();
        orch.turn("next question", |_| {}).await.unwrap();
        {
            let reqs = planner_prov.requests.lock().unwrap();
            let sys = reqs.last().unwrap().system.as_deref().unwrap();
            assert!(!sys.contains("<plan_review"), "{sys}");
        }
    }
}
